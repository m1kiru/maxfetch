//! Offline tests for saving Soulseek extras (covers, lyrics) next to the
//! downloaded audio.
//!
//! The transfer layer sits behind [`Transfer`], so a scripted fake stands in
//! for the peer: the audio attempt follows the script and the extras are
//! written where a real transfer would put them. No client, no socket, no
//! network.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

use maxfetch::fetch::{NoopSink, ProgressSink};
use maxfetch::model::{Container, Quality};
use maxfetch::sources::soulseek::{
    PeerCandidate, PeerExtra, Transfer, download_with_extras, extra_local_name, extras_from_results,
};
use soulseek_rs::{File, SearchResult};
use tempfile::tempdir;

fn flac_peer() -> PeerCandidate {
    PeerCandidate {
        username: "peer42".into(),
        filename: "Music\\Artist - Song.flac".into(),
        size: 1234,
        slots: 2,
        speed: 900,
        quality: Quality {
            lossless: true,
            container: Container::Flac,
            bit_depth: Some(16),
            sample_rate: Some(44_100),
            bitrate_kbps: None,
        },
    }
}

fn extras() -> Vec<PeerExtra> {
    vec![
        PeerExtra {
            username: "peer42".into(),
            remote: "Music\\folder.jpg".into(),
            size: 33,
            local_name: "cover.jpg".into(),
        },
        PeerExtra {
            username: "peer42".into(),
            remote: "Music\\Artist - Song.lrc".into(),
            size: 5,
            local_name: "lyrics.lrc".into(),
        },
    ]
}

/// A scripted transfer: one entry per call, `true` succeeds and writes the
/// file at `dest` (what the real client does after a complete transfer),
/// `false` fails. Every call is recorded in arrival order.
struct Script {
    script: Mutex<Vec<bool>>,
    fetched: Mutex<Vec<String>>,
}

impl Transfer for Script {
    fn fetch(
        &self,
        peer: &PeerCandidate,
        dest: &Path,
        _sink: &dyn ProgressSink,
    ) -> anyhow::Result<u64> {
        self.fetched.lock().unwrap().push(peer.filename.clone());
        let ok = self.script.lock().unwrap().remove(0);
        if ok {
            std::fs::write(dest, b"abc")?;
            Ok(3)
        } else {
            anyhow::bail!("peer {} hung up", peer.username)
        }
    }
}

#[test]
fn extras_saved_alongside_audio_by_extension() {
    let dir = tempdir().unwrap();
    let dest = dir.path().join("Artist - Song.flac");
    let transfer = Script {
        script: Mutex::new(vec![true, true, true]),
        fetched: Mutex::new(Vec::new()),
    };

    let winner =
        download_with_extras(&transfer, &[flac_peer()], &extras(), &dest, &NoopSink).unwrap();

    assert_eq!(winner.username, "peer42");
    assert!(dest.exists(), "the audio is in place");
    let cover = dir.path().join("cover.jpg");
    let lyrics = dir.path().join("lyrics.lrc");
    assert!(cover.exists(), "the cover is saved next to the audio");
    assert!(lyrics.exists(), "the lyrics are saved next to the audio");
    // The extras were fetched from the remote paths the search returned.
    let fetched = transfer.fetched.lock().unwrap();
    assert!(fetched.contains(&"Music\\folder.jpg".to_string()));
    assert!(fetched.contains(&"Music\\Artist - Song.lrc".to_string()));
}

#[test]
fn extras_not_saved_if_audio_fails() {
    let dir = tempdir().unwrap();
    let dest = dir.path().join("Artist - Song.flac");
    let transfer = Script {
        script: Mutex::new(vec![false]),
        fetched: Mutex::new(Vec::new()),
    };

    let result = download_with_extras(&transfer, &[flac_peer()], &extras(), &dest, &NoopSink);

    assert!(result.is_err(), "the audio failure must surface");
    assert!(!dest.exists(), "no audio after a failed transfer");
    assert!(
        !dir.path().join("cover.jpg").exists(),
        "no cover after a failed audio"
    );
    assert!(
        !dir.path().join("lyrics.lrc").exists(),
        "no lyrics after a failed audio"
    );
    // Only the audio attempt ran: the extras were never fetched.
    let fetched = transfer.fetched.lock().unwrap();
    assert_eq!(fetched.len(), 1);
    assert_eq!(fetched[0], "Music\\Artist - Song.flac");
}

#[test]
fn extra_local_name_follows_the_extension_only() {
    assert_eq!(
        extra_local_name("Music\\folder.jpg").as_deref(),
        Some("cover.jpg")
    );
    assert_eq!(extra_local_name("art.PNG").as_deref(), Some("cover.png"));
    assert_eq!(extra_local_name("notes.txt").as_deref(), Some("lyrics.txt"));
    assert_eq!(
        extra_local_name("a\\b\\song.lrc").as_deref(),
        Some("lyrics.lrc")
    );
    assert_eq!(
        extra_local_name("Music\\Artist - Song.flac"),
        None,
        "an audio file is never an extra"
    );
    assert_eq!(extra_local_name("noext"), None);
    assert_eq!(extra_local_name("scene.nfo"), None);
}

#[test]
fn extras_from_results_are_keyed_by_the_audio_file() {
    let mut attribs = HashMap::new();
    attribs.insert(4, 44_100u32);
    attribs.insert(5, 16u32);
    let results = vec![SearchResult {
        token: 7,
        username: "peer42".into(),
        slots: 3,
        speed: 900,
        files: vec![
            File {
                username: "peer42".into(),
                name: "Music\\Artist - Song.flac".into(),
                size: 1234,
                attribs: attribs.clone(),
            },
            File {
                username: "peer42".into(),
                name: "Music\\folder.jpg".into(),
                size: 33,
                attribs: HashMap::new(),
            },
            File {
                username: "peer42".into(),
                name: "Music\\Artist - Song.lrc".into(),
                size: 5,
                attribs: HashMap::new(),
            },
        ],
    }];

    let map = extras_from_results(&results);
    let saved = map
        .get("Music\\Artist - Song.flac")
        .expect("extras are keyed by the audio file of the same result");
    assert_eq!(saved.len(), 2);
    assert!(saved.iter().any(|extra| extra.local_name == "cover.jpg"));
    assert!(saved.iter().any(|extra| extra.local_name == "lyrics.lrc"));
    assert!(saved.iter().all(|extra| extra.username == "peer42"));
    assert!(
        saved
            .iter()
            .all(|extra| extra.remote.starts_with("Music\\"))
    );
}
