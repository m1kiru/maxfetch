use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use futures_util::StreamExt;
use reqwest::header::{ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_RANGE, ETAG, RANGE};
use reqwest::{RequestBuilder, Response, StatusCode};
use sha2::{Digest, Sha256};
use tokio::time::{Instant, timeout_at};

use super::ProgressSink;
use crate::model::{Candidate, Locator, Quality, SourceId};
use crate::queue::partial::{Fingerprint, Part, Slot};
use crate::sources::Source;

// Locators can contain signed URLs. Hash only the source's stable object and format.
fn object(candidate: &Candidate) -> Option<Fingerprint> {
    let id = match (&candidate.source, &candidate.locator) {
        (
            SourceId::Archive,
            Locator::Archive {
                identifier,
                file_name,
            },
        ) if !identifier.is_empty() && !file_name.is_empty() => {
            serde_json::to_string(&(identifier, file_name)).ok()?
        }
        (
            SourceId::Qobuz,
            Locator::Qobuz {
                track_id,
                format_id,
            },
        ) if !track_id.is_empty() => serde_json::to_string(&(track_id, format_id)).ok()?,
        (SourceId::Jamendo, Locator::Jamendo { track_id, .. }) if !track_id.is_empty() => {
            track_id.clone()
        }
        _ => return None,
    };
    let key = serde_json::to_vec(&(candidate.source, id, &candidate.quality)).ok()?;
    Some(Sha256::digest(key).into())
}

fn validator(response: &Response) -> Option<Fingerprint> {
    let mut headers = response.headers().get_all(ETAG).iter();
    let tag = headers.next()?.as_bytes();
    if headers.next().is_some()
        || tag.len() <= 2
        || !tag.starts_with(b"\"")
        || !tag.ends_with(b"\"")
        || tag[1..tag.len() - 1]
            .iter()
            .any(|&byte| byte < 0x21 || byte == b'"' || byte == 0x7f)
    {
        return None;
    }
    Some(Sha256::digest(tag).into())
}

fn identity_encoding(response: &Response) -> bool {
    response
        .headers()
        .get_all(CONTENT_ENCODING)
        .iter()
        .all(|value| value.as_bytes().eq_ignore_ascii_case(b"identity"))
}

fn exact_suffix(response: &Response, part: &Part) -> bool {
    let start = part.offset();
    let total = part.total();
    let expected = format!("bytes {start}-{}/{total}", total - 1);
    let mut ranges = response.headers().get_all(CONTENT_RANGE).iter();
    validator(response) == Some(part.tag())
        && identity_encoding(response)
        && ranges.next().is_some_and(|v| v == expected.as_str())
        && ranges.next().is_none()
        && response.content_length().is_none_or(|n| n == total - start)
}

async fn send(request: RequestBuilder) -> Result<Response> {
    Ok(request.send().await.map_err(reqwest::Error::without_url)?)
}

pub(crate) async fn download(
    slot: Slot<'_>,
    source: &dyn Source,
    candidate: &Candidate,
    dest: &Path,
    sink: &dyn ProgressSink,
) -> Result<Option<Quality>> {
    let Some(key) = object(candidate) else {
        if slot.clear()? || slot.ticket.run > 1 {
            sink.on_restart("для источника нет докачки");
        }
        return source.download_measured(candidate, dest, sink).await;
    };
    let Some(request) = source.http_request(candidate).await? else {
        if slot.clear()? || slot.ticket.run > 1 {
            sink.on_restart("нет прямой ссылки");
        }
        return source.download_measured(candidate, dest, sink).await;
    };
    let request = request.header(ACCEPT_ENCODING, "identity");
    let previous = slot.reopen(key, |reason| sink.on_restart(reason))?;
    let full = if let Some(part) = previous {
        let range = request
            .try_clone()
            .context("не удалось повторить GET")?
            .header(RANGE, format!("bytes={}-", part.offset()));
        let response = send(range).await?;
        match response.status() {
            StatusCode::PARTIAL_CONTENT if exact_suffix(&response, &part) => {
                sink.on_resume(part.offset(), part.total());
                stream(&slot, part, response, dest, sink).await?;
                return Ok(None);
            }
            StatusCode::PARTIAL_CONTENT | StatusCode::RANGE_NOT_SATISFIABLE => {
                let reason = if response.status() == StatusCode::RANGE_NOT_SATISFIABLE {
                    "диапазон недоступен"
                } else if validator(&response) != Some(part.tag()) {
                    "версия не подтверждена"
                } else {
                    "неверный диапазон"
                };
                sink.on_restart(reason);
                drop(response);
                drop(part);
                slot.clear()?;
                send(request).await?
            }
            StatusCode::OK => {
                sink.on_restart(match validator(&response) {
                    Some(tag) if tag != part.tag() => "файл изменился",
                    _ => "сервер вернул весь файл",
                });
                drop(part);
                slot.clear()?;
                response
            }
            _ => response,
        }
    } else {
        send(request).await?
    };
    let full = full
        .error_for_status()
        .map_err(reqwest::Error::without_url)?;
    ensure!(
        full.status() == StatusCode::OK
            && !full.headers().contains_key(CONTENT_RANGE)
            && identity_encoding(&full),
        "ожидался полный файл без преобразования"
    );
    if let (Some(tag), Some(total)) = (validator(&full), full.content_length().filter(|&n| n > 0)) {
        let part = slot.create(key, tag, total)?;
        stream(&slot, part, full, dest, sink).await?;
    } else {
        super::write_response(full, dest, sink).await?;
    }
    Ok(None)
}

// Bound SQLite writes on fast links and publish only bytes already checkpointed.
async fn stream(
    slot: &Slot<'_>,
    mut part: Part,
    response: Response,
    dest: &Path,
    sink: &dyn ProgressSink,
) -> Result<()> {
    const BLOCK: usize = 256 * 1024;
    let mut data = response.bytes_stream();
    let mut block = Vec::with_capacity(BLOCK);
    let total = part.total();
    let mut deadline = Instant::now();
    let save = |part: &mut Part, block: &mut Vec<u8>| -> Result<()> {
        if !block.is_empty() {
            part.append(slot, block)?;
            sink.on_progress(part.offset(), Some(total));
            block.clear();
        }
        Ok(())
    };
    loop {
        let next = if block.is_empty() {
            data.next().await
        } else if let Ok(next) = timeout_at(deadline, data.next()).await {
            next
        } else {
            save(&mut part, &mut block)?;
            continue;
        };
        match next {
            Some(Ok(bytes)) => {
                if block.is_empty() {
                    deadline = Instant::now() + Duration::from_millis(100);
                }
                block.extend_from_slice(&bytes);
                if block.len() >= BLOCK {
                    save(&mut part, &mut block)?;
                }
            }
            end => {
                save(&mut part, &mut block)?;
                if let Some(Err(error)) = end {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::ConnectionReset,
                        error.without_url(),
                    )
                    .into());
                }
                break;
            }
        }
    }
    // A close-delimited 206 can end normally before the advertised range is complete.
    if part.offset() < total {
        return Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionAborted,
            "соединение закрыто до конца диапазона",
        )
        .into());
    }
    part.finish(slot, dest)?;
    sink.on_finished(total);
    Ok(())
}
