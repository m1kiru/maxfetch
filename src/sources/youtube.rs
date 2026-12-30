//! YouTube as a `Source`: playlist/video search over `yt-dlp` and audio download.

use std::path::Path;
use std::time::Duration;

use anyhow::Context;
use async_trait::async_trait;

use crate::config::{DownloadConfig, MediaConfig, YoutubeConfig};
use crate::fetch::ProgressSink;
use crate::model::{Candidate, Locator, Quality, Release, SourceId};
use crate::probe::probe;
use crate::sources::{AuthState, Capabilities, Query, Source};
use crate::youtube::{
    YoutubeTrackMeta, YoutubeVideo, bestaudio_quality, download_audio, finalize, is_playlist_url,
    parse_flat_playlist, parse_video, run_json,
};

/// Splits `<artist> - <title>.<ext>` on the first literal ` - ` separator.
///
/// The extension is dropped first, both sides are trimmed, and an empty side
/// rejects the whole split. This is the only splitter YouTube uses;
/// `soulseek::release_from_filename` keeps its own fallback contract.
pub fn split_artist_title(filename: &str) -> Option<(String, String)> {
    let stem = match filename.rsplit_once('.') {
        Some((stem, _extension)) => stem,
        None => filename,
    };
    let (artist, title) = stem.split_once(" - ")?;
    let artist = artist.trim();
    let title = title.trim();
    if artist.is_empty() || title.is_empty() {
        None
    } else {
        Some((artist.to_string(), title.to_string()))
    }
}

/// Search spellings tried in order until one of them returns hits.
///
/// `yt-dlp` matches the search box literally, so a query carrying format words
/// or a ` - ` separator finds nothing while the plain words do. The original
/// text always comes first, so a clean query costs exactly one call; a query
/// made only of format words keeps the original and never becomes empty.
pub fn query_variants(text: &str) -> Vec<String> {
    let text = text.trim();
    let mut variants: Vec<String> = vec![text.to_string()];
    let stripped = crate::sources::soulseek::strip_format_words(text);
    if !stripped.is_empty() {
        variants.push(stripped);
    }
    if text.contains(" - ") {
        if let Some((artist, title)) = split_artist_title(text) {
            variants.push(format!("{artist} {title}"));
        }
    }
    variants.retain(|variant| !variant.is_empty());
    let mut seen = std::collections::HashSet::new();
    variants.retain(|variant| seen.insert(variant.clone()));
    variants.truncate(3);
    variants
}

/// YouTube as a [`Source`].
#[derive(Clone, Debug)]
pub struct YoutubeSource {
    yt_dlp_path: String,
    ffmpeg_path: String,
    timeout_sec: u64,
    max_search_duration_sec: u64,
}

impl YoutubeSource {
    /// Copies the configured binary paths; nothing is read from disk.
    ///
    /// `download.timeout_sec` bounds every `yt-dlp` call: the binary can hang on
    /// a stalled network read, and an unbounded search would block forever.
    pub fn new(
        config: &YoutubeConfig,
        media: &MediaConfig,
        download: &DownloadConfig,
    ) -> YoutubeSource {
        YoutubeSource {
            yt_dlp_path: config.yt_dlp_path.clone(),
            ffmpeg_path: media.ffmpeg_path.clone(),
            timeout_sec: download.timeout_sec,
            max_search_duration_sec: config.max_search_duration_sec,
        }
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(self.timeout_sec)
    }

    /// Resolves one URL — playlist or single video — into releases.
    async fn releases_for_url(&self, url: &str) -> anyhow::Result<Vec<Release>> {
        if is_playlist_url(url) {
            let json = run_json(
                &self.yt_dlp_path,
                &["-J", "--flat-playlist", url],
                self.timeout(),
            )
            .await?;
            let videos = parse_flat_playlist(&json)?;
            return Ok(videos.iter().map(release_from_video).collect());
        }
        let json = run_json(&self.yt_dlp_path, &["-J", url], self.timeout()).await?;
        Ok(vec![release_from_json(&json)?])
    }
}

#[async_trait]
impl Source for YoutubeSource {
    fn id(&self) -> SourceId {
        SourceId::Youtube
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            audio: true,
            metadata_only: false,
            lossless: false,
            needs_auth: false,
        }
    }

    fn auth_state(&self) -> AuthState {
        AuthState::NotNeeded
    }

    /// Reports an unusable `yt-dlp`, configured path included.
    fn detail(&self) -> Option<String> {
        crate::youtube::binary_status(&self.yt_dlp_path)
    }

    async fn search(&self, q: &Query) -> anyhow::Result<Vec<Release>> {
        let url = q
            .url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty());
        if let Some(url) = url {
            return self.releases_for_url(url).await;
        }
        let text = q
            .text
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| anyhow::anyhow!("пустой поисковый запрос YouTube"))?;
        let mut releases = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for variant in query_variants(text) {
            let query = format!("ytsearch10:{variant}");
            let json = run_json(
                &self.yt_dlp_path,
                &["-J", "--flat-playlist", &query],
                self.timeout(),
            )
            .await?;
            let videos = parse_flat_playlist(&json)?;
            let limit = self.max_search_duration_sec;
            for video in &videos {
                if limit != 0 && video.duration_sec.is_some_and(|secs| secs > limit as f64) {
                    continue;
                }
                if seen.insert(video.video_id.clone()) {
                    releases.push(release_from_video(video));
                }
            }
            if !releases.is_empty() {
                break;
            }
        }
        Ok(releases)
    }

    async fn resolve(&self, q: &Query) -> anyhow::Result<Vec<Release>> {
        let url = q
            .url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty());
        let Some(url) = url else {
            anyhow::bail!("пустая ссылка YouTube");
        };
        self.releases_for_url(url).await
    }

    async fn candidates(&self, release: &Release) -> anyhow::Result<Vec<Candidate>> {
        let url = format!("https://www.youtube.com/watch?v={}", release.source_item_id);
        let json = run_json(&self.yt_dlp_path, &["-J", &url], self.timeout()).await?;
        // `bestaudio_quality` has no `Result` and never fails; an item without
        // usable formats still yields the default lossy quality.
        let quality = bestaudio_quality(&json);
        Ok(vec![Candidate {
            source: SourceId::Youtube,
            release: release.clone(),
            quality,
            // The size is unknown until the format is chosen, so it is not invented.
            size_bytes: None,
            locator: Locator::Youtube {
                url,
                video_id: release.source_item_id.clone(),
            },
        }])
    }

    async fn download(
        &self,
        candidate: &Candidate,
        dest: &Path,
        sink: &dyn ProgressSink,
    ) -> anyhow::Result<()> {
        let Locator::Youtube { url, video_id } = &candidate.locator else {
            anyhow::bail!("кандидат не принадлежит YouTube");
        };

        let work_dir =
            std::env::temp_dir().join(format!("maxfetch-youtube-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&work_dir)
            .map_err(|error| anyhow::anyhow!("creating {}: {error}", work_dir.display()))?;

        let meta = YoutubeTrackMeta {
            title: candidate.release.title.clone(),
            artist: candidate.release.artist.clone(),
            album: candidate.release.album.clone(),
        };

        // `yt-dlp` runs on the async runtime under a hard deadline; `ffmpeg`
        // stays on the blocking pool the same way `SoulseekSource` does it.
        let result = async {
            let downloaded = download_audio(
                &self.yt_dlp_path,
                video_id,
                url,
                &work_dir,
                sink,
                self.timeout(),
            )
            .await?;
            tokio::task::block_in_place(|| {
                finalize(&self.ffmpeg_path, &downloaded, dest, video_id, &meta)
            })
        }
        .await;

        // The work directory is removed on both paths; a cleanup failure must
        // not mask the original outcome.
        let _ = std::fs::remove_dir_all(&work_dir);

        // The cause is inlined with `{:#}`: the wrapper is the only text some
        // callers show, and a bare `with_context` would hide the `yt-dlp`
        // timeout behind "скачивание с YouTube не удалось".
        result.map_err(|err| anyhow::anyhow!("скачивание с YouTube не удалось: {url}: {err:#}"))?;
        Ok(())
    }

    /// Re-probes the remuxed file so the claim describes what is on disk.
    ///
    /// `finalize` only deletes the downloaded WebM, so `dest` still holds the
    /// finished audio. The bitrate `yt-dlp` reported describes the source
    /// container and sits above the remuxed file by its muxing overhead; reading
    /// it back from `dest` removes that systematic gap. A probe failure leaves
    /// the candidate's claim in place rather than inventing one.
    async fn download_measured(
        &self,
        candidate: &Candidate,
        dest: &Path,
        sink: &dyn ProgressSink,
    ) -> anyhow::Result<Option<Quality>> {
        self.download(candidate, dest, sink).await?;
        let probe_input = dest.to_path_buf();
        let probed = tokio::task::spawn_blocking(move || probe(&probe_input))
            .await
            .context("probing the finished youtube file")?;
        Ok(probed.ok().map(|probed| Quality {
            lossless: probed.container.is_lossless(),
            container: probed.container,
            bit_depth: probed.bit_depth,
            sample_rate: probed.sample_rate,
            bitrate_kbps: probed.bitrate_kbps,
        }))
    }
}

/// Maps a flat playlist entry to a [`Release`].
fn release_from_video(video: &YoutubeVideo) -> Release {
    let (artist, title) = match split_artist_title(&video.title) {
        Some((artist, title)) => (artist, title),
        None => ("Unknown Artist".to_string(), video.title.clone()),
    };
    Release {
        title,
        artist,
        album: None,
        track_no: None,
        duration_sec: video.duration_sec,
        isrc: None,
        year: None,
        source: SourceId::Youtube,
        source_item_id: video.video_id.clone(),
    }
}

/// Maps a single `yt-dlp -J` video object to a [`Release`].
fn release_from_json(json: &serde_json::Value) -> anyhow::Result<Release> {
    let meta = parse_video(json)?;
    let video_id = json
        .get("id")
        .and_then(|value| value.as_str())
        .filter(|id| !id.is_empty())
        .ok_or_else(|| anyhow::anyhow!("yt-dlp вернул видео без id"))?;
    Ok(Release {
        title: meta.title,
        artist: meta.artist,
        album: meta.album,
        track_no: None,
        // The private `number` helper of `youtube` is not reachable here.
        duration_sec: json.get("duration").and_then(|value| value.as_f64()),
        isrc: None,
        year: None,
        source: SourceId::Youtube,
        source_item_id: video_id.to_string(),
    })
}
