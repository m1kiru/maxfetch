//! Internet Archive source: open audio items, no account needed.
//!
//! The source speaks plain `reqwest` to `archive.org`: the advanced-search
//! endpoint answers a text query, the metadata endpoint describes one item,
//! and the download endpoint serves the file itself. Every item the Internet
//! Archive publishes openly is reachable, so the source needs no credentials.
//!
//! The answers are read by pure functions (`parse_search_response`,
//! `release_from_item`, `parse_files`, `pick_best_file`) and the network
//! stays behind the HTTP client, so the tests never touch it.

use std::cmp::Ordering;
use std::path::Path;

use anyhow::{anyhow, bail};
use async_trait::async_trait;
use serde_json::Value;

use crate::config::ArchiveConfig;
use crate::fetch::ProgressSink;
use crate::model::{Candidate, Container, Locator, Quality, Release, SourceId};
use crate::sources::{AuthState, Capabilities, Query, QueryItem, Source};

/// The public Internet Archive endpoints.
const API_BASE: &str = "https://archive.org";
/// Timeout for every Internet Archive request.
const DEFAULT_HTTP_TIMEOUT_SEC: u64 = 60;
/// The mark the Internet Archive puts on the file it holds itself.
const ORIGINAL_MARK: &str = "original";

/// One file of an Internet Archive item.
///
/// The item metadata names the file and describes it in free text: `size` is
/// a byte count, `length` a number of seconds, and `source` tells whether
/// the file is the original of the item or a file derived from it.
#[derive(Clone, Debug, PartialEq)]
pub struct ArchiveFile {
    /// The name of the file, as it is stored in the item.
    pub name: String,
    /// The free-text format label of the file, for example `16-bit FLAC`.
    pub format: String,
    /// The size of the file in bytes, when the item states it.
    pub size: Option<u64>,
    /// The length of the file in seconds, when the item states it.
    pub length: Option<f64>,
    /// The provenance of the file: `original` for the file the item holds,
    /// `derivative` for a file the Internet Archive created itself.
    pub source: Option<String>,
}

/// The Internet Archive source: open audio items, no account needed.
#[derive(Debug)]
pub struct ArchiveSource {
    client: reqwest::Client,
    max_results: usize,
}

impl ArchiveSource {
    /// Builds the source from the configuration.
    ///
    /// The constructor only prepares the HTTP client and reads the settings;
    /// no request is made here, so the source can be listed offline.
    pub fn new(config: &ArchiveConfig) -> Self {
        let client = crate::fetch::http_client(DEFAULT_HTTP_TIMEOUT_SEC).unwrap_or_else(|error| {
            tracing::warn!(error = %error, "archive: http client fell back to defaults");
            reqwest::Client::new()
        });
        ArchiveSource {
            client,
            max_results: config.max_results,
        }
    }

    /// The release of one item.
    async fn item_releases(&self, identifier: &str) -> anyhow::Result<Vec<Release>> {
        let metadata = self.item_metadata(identifier).await?;
        Ok(vec![release_from_item(&metadata, identifier)])
    }

    /// The metadata answer of one item.
    async fn item_metadata(&self, identifier: &str) -> anyhow::Result<Value> {
        let url = metadata_url(identifier);
        let body = self.get_text(&url, "метаданные элемента").await?;
        serde_json::from_str(&body).map_err(|error| {
            tracing::warn!(error = %error, identifier = %identifier, "archive: malformed metadata answer");
            anyhow!("Internet Archive: непонятный ответ метаданных элемента")
        })
    }

    /// Fetches a text answer and checks the status of the response.
    ///
    /// A failing status becomes an error with a readable cause, never a
    /// panic: the pipeline logs it and moves on to the next source.
    async fn get_text(&self, url: &str, what: &str) -> anyhow::Result<String> {
        let response = self.client.get(url).send().await.map_err(|error| {
            tracing::warn!(error = %error, url = %url, "archive: request failed");
            anyhow!("Internet Archive недоступен: запрос не выполнен ({what})")
        })?;
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(status_error(status, what));
        }
        response.text().await.map_err(|error| {
            tracing::warn!(error = %error, url = %url, "archive: answer body unreadable");
            anyhow!("Internet Archive: тело ответа не прочитано ({what})")
        })
    }
}

/// Turns a failing HTTP status into the error the source reports.
///
/// The Internet Archive answers `429` when the caller asks too often and
/// `503` while it is busy; both are errors with a readable cause, so one
/// source never breaks the run.
pub fn status_error(status: u16, what: &str) -> anyhow::Error {
    let reason = match status {
        429 => "слишком много запросов (HTTP 429)".to_string(),
        503 => "сервис временно недоступен (HTTP 503)".to_string(),
        500..=599 => format!("сервис вернул ошибку (HTTP {status})"),
        _ => format!("сервис ответил HTTP {status}"),
    };
    anyhow!("Internet Archive: {what} не удался: {reason}")
}

/// The advanced-search URL for a text query.
///
/// The query is percent-encoded and the search is limited to the audio
/// items; the answer carries the fields the release is built from.
pub fn search_url(text: &str, max_results: usize) -> String {
    format!(
        "{API_BASE}/advancedsearch.php?q={}+AND+mediatype:audio\
&fl[]=identifier&fl[]=title&fl[]=creator&fl[]=date&fl[]=collection\
&rows={max_results}&page=1&output=json",
        encode_segment(text)
    )
}

/// The metadata URL of one item.
pub fn metadata_url(identifier: &str) -> String {
    format!("{API_BASE}/metadata/{}", encode_segment(identifier))
}

/// The download URL of one file of an item.
pub fn download_url(identifier: &str, file_name: &str) -> String {
    format!(
        "{API_BASE}/download/{}/{}",
        encode_segment(identifier),
        encode_segment(file_name)
    )
}

/// The identifier of the item an Internet Archive URL addresses.
///
/// The details page is the canonical address of an item; the download URL
/// carries the identifier as well.
pub fn identifier_from_url(url: &str) -> Option<String> {
    let rest = url.trim().split_once("archive.org")?.1;
    let rest = rest.trim_start_matches('/');
    let rest = rest
        .strip_prefix("details/")
        .or_else(|| rest.strip_prefix("download/"))?;
    let identifier = rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default()
        .trim();
    (!identifier.is_empty()).then(|| identifier.to_string())
}

/// Percent-encodes one URL segment.
///
/// The Internet Archive keeps the original file names, spaces and other
/// special characters included, so every segment is encoded before it goes
/// into the URL.
fn encode_segment(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char);
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

/// Reads the releases out of an advanced-search answer.
///
/// The answer holds the found items under `response.docs`; every item
/// becomes one release, and an item without an identifier is skipped.
pub fn parse_search_response(body: &str) -> anyhow::Result<Vec<Release>> {
    let value: Value = serde_json::from_str(body).map_err(|error| {
        tracing::warn!(error = %error, "archive: malformed search answer");
        anyhow!("Internet Archive: непонятный ответ поиска")
    })?;
    let docs = value
        .get("response")
        .and_then(|response| response.get("docs"))
        .and_then(Value::as_array)
        .ok_or_else(|| {
            tracing::warn!("archive: search answer carries no documents");
            anyhow!("Internet Archive: непонятный ответ поиска")
        })?;
    Ok(docs
        .iter()
        .filter_map(|doc| {
            let identifier = doc.get("identifier")?.as_str()?.trim();
            (!identifier.is_empty()).then(|| release_from_item(doc, identifier))
        })
        .collect())
}

/// Builds the release of one item from its metadata.
///
/// Accepts either the whole metadata answer or the `metadata` object inside
/// it; the title, the creator and the date of the item become the title, the
/// artist and the year of the release.
pub fn release_from_item(metadata: &Value, identifier: &str) -> Release {
    let fields = metadata
        .get("metadata")
        .filter(|value| value.is_object())
        .unwrap_or(metadata);
    Release {
        title: first_string(fields.get("title")).unwrap_or_else(|| identifier.to_string()),
        artist: first_string(fields.get("creator")).unwrap_or_default(),
        // An Internet Archive item is a whole recording, not one track of an
        // album, so the album and the track number stay empty.
        album: None,
        track_no: None,
        duration_sec: None,
        isrc: None,
        year: year_from_value(fields.get("date")),
        source: SourceId::Archive,
        source_item_id: identifier.to_string(),
    }
}

/// Reads the file list of an item.
///
/// Accepts either the whole metadata answer or the `files` array itself; a
/// file without a name is skipped, because it cannot be addressed.
pub fn parse_files(value: &Value) -> Vec<ArchiveFile> {
    let files: &[Value] = match value.get("files").and_then(Value::as_array) {
        Some(files) => files.as_slice(),
        None => value.as_array().map_or(&[], Vec::as_slice),
    };
    files.iter().filter_map(parse_file).collect()
}

/// Reads one file of an item.
fn parse_file(value: &Value) -> Option<ArchiveFile> {
    let name = value.get("name")?.as_str()?.trim().to_string();
    if name.is_empty() {
        return None;
    }
    Some(ArchiveFile {
        name,
        format: value
            .get("format")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string(),
        size: value.get("size").and_then(size_from_value),
        length: value.get("length").and_then(length_from_value),
        source: value
            .get("source")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|source| !source.is_empty())
            .map(str::to_string),
    })
}

/// The byte count of a file, given as a number or as a string.
fn size_from_value(value: &Value) -> Option<u64> {
    match value {
        Value::Number(number) => number
            .as_u64()
            .or_else(|| number.as_f64().map(|size| size.max(0.0) as u64)),
        Value::String(text) => text.trim().parse::<u64>().ok(),
        _ => None,
    }
}

/// The length of a file in seconds, given as a number or as a string.
fn length_from_value(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
}

/// The first non-empty string of a field.
///
/// The Internet Archive puts either one string or a list of strings in the
/// same field, so every caller has to accept both.
fn first_string(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(text)) => {
            let text = text.trim();
            (!text.is_empty()).then(|| text.to_string())
        }
        Some(Value::Array(items)) => items.iter().find_map(|item| first_string(Some(item))),
        _ => None,
    }
}

/// The year out of the date field of an item.
///
/// The field holds a year, a year-month or a full date, sometimes as a list;
/// only a plausible four-digit year is taken, and a value without one leaves
/// the year unknown.
fn year_from_value(value: Option<&Value>) -> Option<i32> {
    match value {
        Some(Value::String(text)) => year_from_text(text),
        Some(Value::Array(items)) => items.iter().find_map(|item| year_from_value(Some(item))),
        _ => None,
    }
}

/// The year out of one date string.
fn year_from_text(text: &str) -> Option<i32> {
    let characters: Vec<char> = text.chars().collect();
    let mut index = 0;
    while index < characters.len() {
        if !characters[index].is_ascii_digit() {
            index += 1;
            continue;
        }
        let start = index;
        while index < characters.len() && characters[index].is_ascii_digit() {
            index += 1;
        }
        let run = index - start;
        // A year is four digits; a full date may carry eight of them.
        if run != 4 && run < 8 {
            continue;
        }
        let year: String = characters[start..start + 4].iter().collect();
        if let Ok(year) = year.parse::<i32>()
            && (1000..=2999).contains(&year)
        {
            return Some(year);
        }
    }
    None
}

/// The best file of an item.
///
/// The Internet Archive keeps the original next to the files it derived from
/// it, so the original lossless file wins over the derived MP3. A file whose
/// provenance is not stated is treated like an original, because only an
/// explicit `derivative` marks a file as derived.
pub fn pick_best_file(files: &[ArchiveFile]) -> Option<ArchiveFile> {
    files
        .iter()
        .filter(|file| container_for_file(file).is_some())
        .max_by(|left, right| compare_files(left, right))
        .cloned()
}

/// Compares two files of an item; the greater one is the better offer.
fn compare_files(left: &ArchiveFile, right: &ArchiveFile) -> Ordering {
    left.rank()
        .cmp(&right.rank())
        .then_with(|| right.name.cmp(&left.name))
}

/// The order in which two files are compared.
///
/// The higher tuple wins: a lossless container first, then the original file
/// over a derived one, then the deeper and the longer file. A value the item
/// does not state is never better than a stated one.
type FileRank = (bool, bool, Option<u8>, Option<u64>, Option<u64>);

impl ArchiveFile {
    /// The order of this file among the files of an item.
    fn rank(&self) -> FileRank {
        (
            container_for_file(self).is_some_and(|container| container.is_lossless()),
            is_original(self),
            format_bit_depth(self),
            length_millis(self),
            self.size,
        )
    }
}

/// The length of a file in milliseconds, so the files can be ordered.
///
/// The length is stated in seconds and may be missing; a length that is not
/// a number cannot be ordered and is treated as unknown.
fn length_millis(file: &ArchiveFile) -> Option<u64> {
    file.length.map(|length| (length.max(0.0) * 1000.0) as u64)
}

/// Whether the file is the original of the item rather than a derived file.
///
/// The Internet Archive marks the files it created itself; a file without the
/// mark keeps an unknown provenance and is treated like an original.
fn is_original(file: &ArchiveFile) -> bool {
    match file.source.as_deref() {
        None => true,
        Some(source) => source.trim().eq_ignore_ascii_case(ORIGINAL_MARK),
    }
}

/// The bit depth the format label of the file mentions.
///
/// The label is a free-text description, so the depth only orders the files
/// of an item: the quality the source claims stays what the core model can
/// back.
fn format_bit_depth(file: &ArchiveFile) -> Option<u8> {
    let label = file.format.to_ascii_lowercase();
    let index = label.find("-bit")?;
    let digits: String = label[..index]
        .chars()
        .rev()
        .take_while(char::is_ascii_digit)
        .collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse::<u8>().ok()
}

/// The container of a file, by its name and then by its format label.
///
/// The Internet Archive names files with a normal extension, but a few items
/// only carry a format label. A file in a container the core model cannot
/// describe is not offered at all.
fn container_for_file(file: &ArchiveFile) -> Option<Container> {
    extension_container(&file.name).or_else(|| format_container(&file.format))
}

/// The container of a file, by its extension.
fn extension_container(name: &str) -> Option<Container> {
    let extension = name
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())?;
    match extension.as_str() {
        "flac" => Some(Container::Flac),
        "wav" | "wave" => Some(Container::Wav),
        "aiff" | "aif" | "aifc" => Some(Container::Aiff),
        "mp3" | "mp2" => Some(Container::Mp3),
        "m4a" | "m4b" | "mp4" | "aac" => Some(Container::M4aAac),
        "opus" => Some(Container::Opus),
        _ => None,
    }
}

/// The container of a file, by its format label.
fn format_container(format: &str) -> Option<Container> {
    let label = format.to_ascii_lowercase();
    if label.contains("flac") {
        Some(Container::Flac)
    } else if label.contains("wav") {
        Some(Container::Wav)
    } else if label.contains("aiff") {
        Some(Container::Aiff)
    } else if label.contains("mp3") {
        Some(Container::Mp3)
    } else if label.contains("mpeg-4 audio") || label.contains("mp4") || label.contains("aac") {
        Some(Container::M4aAac)
    } else if label.contains("opus") {
        Some(Container::Opus)
    } else {
        None
    }
}

/// The quality a file is delivered with.
///
/// The Internet Archive states no bit depth, no sample rate and no bitrate,
/// so only the container is claimed; lossless is exactly what the container
/// says.
pub fn quality_for_file(file: &ArchiveFile) -> Quality {
    let container = container_for_file(file).unwrap_or(Container::Mp3);
    Quality {
        lossless: matches!(
            container,
            Container::Flac | Container::Wav | Container::Aiff
        ),
        container,
        bit_depth: None,
        sample_rate: None,
        bitrate_kbps: None,
    }
}

/// Builds the candidate of a release from the files of its item.
///
/// Returns `None` when the item carries no audio file this source can
/// offer, so an item without audio produces no candidate at all.
pub fn candidate_from_files(release: &Release, files: &[ArchiveFile]) -> Option<Candidate> {
    let file = pick_best_file(files)?;
    let mut release = release.clone();
    if let Some(length) = file.length {
        release.duration_sec = Some(length);
    }
    let identifier = release.source_item_id.clone();
    Some(Candidate {
        source: SourceId::Archive,
        release,
        quality: quality_for_file(&file),
        size_bytes: file.size,
        locator: Locator::Archive {
            identifier,
            file_name: file.name.clone(),
        },
    })
}

/// The identifier of the first archive item the query names.
fn item_identifier(query: &Query) -> Option<String> {
    query.items.iter().find_map(|item| match item {
        QueryItem::Track {
            source: SourceId::Archive,
            id,
        }
        | QueryItem::Album {
            source: SourceId::Archive,
            id,
        } => Some(id.clone()),
        _ => None,
    })
}

#[async_trait]
impl Source for ArchiveSource {
    fn id(&self) -> SourceId {
        SourceId::Archive
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            audio: true,
            metadata_only: false,
            lossless: true,
            needs_auth: false,
        }
    }

    fn auth_state(&self) -> AuthState {
        AuthState::NotNeeded
    }

    fn detail(&self) -> Option<String> {
        Some("без учётной записи: открытые архивы".to_string())
    }

    async fn search(&self, q: &Query) -> anyhow::Result<Vec<Release>> {
        if let Some(url) = q.url.as_deref()
            && let Some(identifier) = identifier_from_url(url)
        {
            return self.item_releases(&identifier).await;
        }
        if let Some(identifier) = item_identifier(q) {
            return self.item_releases(&identifier).await;
        }
        let text = q
            .text
            .as_deref()
            .or(q.url.as_deref())
            .unwrap_or_default()
            .trim();
        if text.is_empty() {
            bail!("пустой поисковый запрос");
        }
        let url = search_url(text, self.max_results);
        let body = self.get_text(&url, "поиск").await?;
        parse_search_response(&body)
    }

    async fn resolve(&self, q: &Query) -> anyhow::Result<Vec<Release>> {
        let mut identifiers = Vec::new();
        if let Some(url) = q.url.as_deref()
            && let Some(identifier) = identifier_from_url(url)
        {
            identifiers.push(identifier);
        }
        if let Some(identifier) = item_identifier(q) {
            identifiers.push(identifier);
        }
        let mut releases = Vec::new();
        for identifier in identifiers {
            releases.extend(self.item_releases(&identifier).await?);
        }
        Ok(releases)
    }

    async fn candidates(&self, release: &Release) -> anyhow::Result<Vec<Candidate>> {
        if release.source_item_id.is_empty() {
            bail!("Internet Archive: у релиза нет идентификатора элемента");
        }
        let metadata = self.item_metadata(&release.source_item_id).await?;
        let files = parse_files(&metadata);
        if files.is_empty() {
            tracing::info!(
                identifier = %release.source_item_id,
                "archive: the item carries no files"
            );
            return Ok(Vec::new());
        }
        let Some(candidate) = candidate_from_files(release, &files) else {
            tracing::info!(
                identifier = %release.source_item_id,
                "archive: the item carries no audio file"
            );
            return Ok(Vec::new());
        };
        Ok(vec![candidate])
    }

    async fn download(
        &self,
        candidate: &Candidate,
        dest: &Path,
        sink: &dyn ProgressSink,
    ) -> anyhow::Result<()> {
        let Locator::Archive {
            identifier,
            file_name,
        } = &candidate.locator
        else {
            bail!("Internet Archive: чужой локатор");
        };
        let url = download_url(identifier, file_name);
        crate::fetch::download_to_file(&self.client, &url, dest, sink).await
    }
}
