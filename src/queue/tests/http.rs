use std::io::Write;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio::time::timeout;

use super::*;
use crate::config::JamendoCredentials;
use crate::fetch::ProgressSink;
use crate::model::{Candidate, Container, Locator, Quality};
use crate::pipeline::{Outcome, Pipeline, Round};
use crate::sources::jamendo::JamendoSource;

pub(crate) const CUT: usize = 4096;
pub(crate) const TAG: &str = "\"original\"";
pub(crate) const AUDIO: &[u8] = include_bytes!("../../../tests/fixtures/probe/sine_44100_s16.flac");

#[derive(Default)]
struct Progress {
    received: Mutex<Vec<(u64, Option<u64>)>>,
    ready: Notify,
}

impl ProgressSink for Progress {
    fn on_progress(&self, amount: u64, total: Option<u64>) {
        self.received.lock().unwrap().push((amount, total));
        if amount >= CUT as u64 {
            self.ready.notify_one();
        }
    }

    fn on_finished(&self, _: u64) {}
}

pub(crate) struct Server {
    pub(crate) root: tempfile::TempDir,
    listener: TcpListener,
    track: String,
}

impl Server {
    pub(crate) async fn new() -> Self {
        Self {
            root: tempfile::tempdir().unwrap(),
            listener: TcpListener::bind("127.0.0.1:0").await.unwrap(),
            track: "5".into(),
        }
    }

    fn db(&self) -> Db {
        Db::open(&self.root.path().join("state.db")).unwrap()
    }

    fn open(&self) -> (Pipeline, Ticket) {
        let db = self.db();
        let mut config = Config::default();
        config.library.path = self.root.path().canonicalize().unwrap();
        let jobs = restore(&db, &config).unwrap();
        let id = match jobs.first() {
            Some(job) => job.id,
            None => {
                let candidate = self.candidate("first");
                let batch = [(&candidate.release, QualityPolicy::Best)];
                enqueue(&db, &config.library.path, batch).unwrap()[0]
            }
        };
        let ticket = begin(&db, id).unwrap();
        let source = JamendoSource::new(
            Some(JamendoCredentials {
                client_id: "local-test".into(),
            }),
            &config.jamendo,
        );
        (Pipeline::new(config, db, vec![Box::new(source)]), ticket)
    }

    pub(crate) fn candidate(&self, token: &str) -> Candidate {
        let addr = self.listener.local_addr().unwrap();
        Candidate {
            source: SourceId::Jamendo,
            release: Release {
                source: SourceId::Jamendo,
                source_item_id: self.track.clone(),
                ..release()
            },
            quality: Quality {
                container: Container::Flac,
                lossless: true,
                ..Quality::default()
            },
            size_bytes: None,
            locator: Locator::Jamendo {
                track_id: self.track.clone(),
                url: format!("http://{addr}/track?token={token}"),
            },
        }
    }

    pub(crate) async fn request(&self) -> (TcpStream, String) {
        let (stream, _) = timeout(Duration::from_secs(5), self.listener.accept())
            .await
            .unwrap()
            .unwrap();
        let mut reader = BufReader::new(stream);
        let mut headers = String::new();
        while !headers.ends_with("\r\n\r\n") {
            assert_ne!(reader.read_line(&mut headers).await.unwrap(), 0);
        }
        (reader.into_inner(), headers.to_lowercase())
    }

    async fn interrupt(&self, tag: &str) {
        let (pipeline, ticket) = self.open();
        let candidates = [self.candidate("old-private-link")];
        let sink = Progress::default();
        let round = Round {
            ticket: Some(ticket),
            ..Round::default()
        };
        let serving = async {
            let (mut stream, headers) = self.request().await;
            assert!(!headers.contains("range:"));
            reply(&mut stream, 200, tag, 0, &AUDIO[..CUT]).await;
            sink.ready.notified().await;
        };
        let download = pipeline.download_queued(&candidates, &sink, round);
        tokio::select! {
            result = timeout(Duration::from_secs(5), serving) => {
                result.unwrap();
                assert_eq!(sink.received.lock().unwrap().last().unwrap().0, CUT as u64);
                pipeline.session.close();
            }
            _ = download => panic!("transfer ended before interruption"),
        }
    }

    async fn finish(&self, code: u16, tag: &str, start: usize) -> (String, Progress) {
        let (pipeline, ticket) = self.open();
        let candidates = [self.candidate("fresh-private-link")];
        let sink = Progress::default();
        let round = Round {
            ticket: Some(ticket),
            ..Round::default()
        };
        let serving = async {
            let (mut stream, headers) = self.request().await;
            assert!(headers.contains("token=fresh-private-link"));
            if code == 206 && tag == TAG && start == CUT {
                assert!(headers.contains(&format!("\r\nrange: bytes={CUT}-\r\n")));
                assert!(headers.contains("accept-encoding: identity"));
            }
            reply(&mut stream, code, tag, start, &AUDIO[start..]).await;
            drop(stream);
            if code == 416 || (code == 206 && (start != CUT || tag != TAG)) {
                let (mut fresh, second) = self.request().await;
                assert!(!second.contains("range:"));
                reply(&mut fresh, 200, TAG, 0, AUDIO).await;
            }
            headers
        };
        let download = pipeline.download_queued(&candidates, &sink, round);
        let (headers, outcome) = timeout(Duration::from_secs(5), async {
            tokio::join!(serving, download)
        })
        .await
        .unwrap();
        let Ok(Outcome::Done(result)) = outcome else {
            panic!("missing completed download");
        };
        assert!(result.path.is_file(), "{:?}", result.rejected_reasons);
        assert_eq!(pipeline.db().all_tracks().unwrap().len(), 1);
        (headers, sink)
    }

    pub(crate) fn parts(&self) -> Vec<std::path::PathBuf> {
        fs::read_dir(self.root.path().join(".tmp"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.is_file())
            .collect()
    }
}

pub(crate) async fn reply(
    stream: &mut TcpStream,
    code: u16,
    tag: &str,
    start: usize,
    payload: &[u8],
) {
    let n = AUDIO.len();
    let range = if code == 206 {
        format!("Content-Range: bytes {start}-{}/{n}\r\n", n - 1)
    } else {
        String::new()
    };
    let head = format!(
        "HTTP/1.1 {code} Test\r\n{range}ETag: {tag}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        n - start
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(payload).await.unwrap();
}

#[tokio::test]
async fn reopened_queue_requests_only_the_missing_flac_suffix() {
    let server = Server::new().await;
    server.interrupt(TAG).await;
    let (_, progress) = server.finish(206, TAG, CUT).await;
    let samples = progress.received.lock().unwrap();
    assert_eq!(samples[0], (CUT as u64, Some(AUDIO.len() as u64)));
    assert_eq!(samples.last().unwrap().0, AUDIO.len() as u64);
    assert!(server.parts().is_empty());
}

#[tokio::test]
async fn wrong_range_changed_object_and_416_require_a_fresh_request() {
    for (code, tag, start) in [(206, TAG, CUT + 1), (206, "\"v2\"", CUT), (416, TAG, 0)] {
        let server = Server::new().await;
        server.interrupt(TAG).await;
        let (request, _) = server.finish(code, tag, start).await;
        assert!(request.contains("range: bytes=4096-"));
        assert!(server.parts().is_empty());
    }
}

#[tokio::test]
async fn full_response_replaces_the_prefix_without_a_third_request() {
    let server = Server::new().await;
    server.interrupt(TAG).await;
    let (request, _) = server.finish(200, "\"v2\"", 0).await;
    assert!(request.contains("range: bytes=4096-"));
    assert!(server.parts().is_empty());
}

#[tokio::test]
async fn corrupt_prefix_weak_validator_and_different_track_do_not_resume() {
    for case in ["corrupt", "weak", "other"] {
        let mut server = Server::new().await;
        let tag = if case == "weak" { "W/\"weak\"" } else { TAG };
        server.interrupt(tag).await;
        if case == "corrupt" {
            let mut file = File::options()
                .write(true)
                .open(&server.parts()[0])
                .unwrap();
            file.write_all(b"bad").unwrap();
        } else if case == "other" {
            server.track = "6".into();
        }
        let (request, _) = server.finish(200, TAG, 0).await;
        assert!(!request.contains("range:"));
    }
}

#[tokio::test]
async fn interrupted_suffix_retries_from_second_checkpoint_without_saving_urls() {
    let server = Server::new().await;
    server.interrupt(TAG).await;
    let (pipeline, ticket) = server.open();
    let candidates = [server.candidate("refreshed-private-link")];
    let sink = Progress::default();
    let round = Round {
        ticket: Some(ticket),
        retry: true,
        ..Round::default()
    };
    let serving = async {
        let (mut stream, request) = server.request().await;
        assert!(request.contains("range: bytes=4096-"));
        reply(&mut stream, 206, TAG, CUT, &AUDIO[CUT..2 * CUT]).await;
    };
    let download = pipeline.download_queued(&candidates, &sink, round);
    let ((), result) = tokio::join!(serving, download);
    assert!(matches!(result, Ok(Outcome::Retry(..))));
    let data: String = pipeline
        .db()
        .conn()
        .query_row("SELECT checkpoint FROM download_parts", [], |r| r.get(0))
        .unwrap();
    for secret in ["token", "private-link", "original", "http://"] {
        assert!(!data.contains(secret));
    }
    drop(pipeline);
    let (pipeline, ticket) = server.open();
    let round = Round {
        ticket: Some(ticket),
        ..Round::default()
    };
    let serving = async {
        let (mut stream, request) = server.request().await;
        assert!(request.contains("range: bytes=8192-"));
        reply(&mut stream, 206, TAG, 2 * CUT, &AUDIO[2 * CUT..]).await;
    };
    let download = pipeline.download_queued(&candidates, &sink, round);
    let ((), result) = tokio::join!(serving, download);
    assert!(matches!(result, Ok(Outcome::Done(done)) if done.path.is_file()));
    assert!(server.parts().is_empty());
}

#[tokio::test]
async fn torn_checkpoint_falls_back_without_claiming_untracked_bytes() {
    let server = Server::new().await;
    server.interrupt(TAG).await;
    let original = server.parts().pop().unwrap();
    server
        .db()
        .conn()
        .execute("UPDATE download_parts SET checkpoint = '{'", [])
        .unwrap();
    let (request, _) = server.finish(200, TAG, 0).await;
    assert!(!request.contains("range:"));
    assert_eq!(fs::read(original).unwrap(), AUDIO[..CUT]);
}

#[tokio::test]
async fn restore_finishes_cancellation_without_deleting_a_replacement() {
    for replaced in [false, true] {
        let server = Server::new().await;
        server.interrupt(TAG).await;
        let path = server.parts().pop().unwrap();
        if replaced {
            fs::remove_file(&path).unwrap();
            fs::write(&path, b"somebody else's file").unwrap();
        }
        let db = server.db();
        db.conn()
            .execute("UPDATE download_queue SET state = 'cancelled'", [])
            .unwrap();
        let mut config = Config::default();
        config.library.path = server.root.path().into();
        restore(&db, &config).unwrap();
        if replaced {
            assert_eq!(fs::read(path).unwrap(), b"somebody else's file");
        } else {
            assert!(!path.exists());
        }
        let rows: i64 = db
            .conn()
            .query_row("SELECT count(*) FROM download_parts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 0);
    }
}

#[tokio::test]
async fn short_suffix_without_a_length_is_retryable_not_complete() {
    let server = Server::new().await;
    server.interrupt(TAG).await;
    let (pipeline, ticket) = server.open();
    let candidates = [server.candidate("second")];
    let sink = Progress::default();
    let round = Round {
        ticket: Some(ticket),
        retry: true,
        ..Round::default()
    };
    let serving = async {
        let (mut stream, request) = server.request().await;
        assert!(request.contains("range: bytes=4096-"));
        let total = AUDIO.len();
        let head = format!(
            "HTTP/1.1 206 OK\r\nConnection: close\r\nETag: {TAG}\r\nContent-Range: bytes {CUT}-{}/{total}\r\n\r\n",
            total - 1
        );
        stream.write_all(head.as_bytes()).await.unwrap();
        stream.write_all(&AUDIO[CUT..2 * CUT]).await.unwrap();
    };
    let download = pipeline.download_queued(&candidates, &sink, round);
    let ((), result) = tokio::join!(serving, download);
    assert!(matches!(result, Ok(Outcome::Retry(..))));
    assert_eq!(fs::read(&server.parts()[0]).unwrap(), AUDIO[..2 * CUT]);
    assert!(pipeline.db().all_tracks().unwrap().is_empty());
}

#[tokio::test]
async fn another_job_for_the_same_file_completes_without_a_second_transfer() {
    let server = Server::new().await;
    server.finish(200, TAG, 0).await;
    let db = server.db();
    let candidate = server.candidate("unused");
    let mut config = Config::default();
    config.library.path = server.root.path().canonicalize().unwrap();
    let batch = [(&candidate.release, QualityPolicy::Best)];
    let id = enqueue(&db, &config.library.path, batch).unwrap()[0];
    let round = Round {
        ticket: Some(begin(&db, id).unwrap()),
        ..Round::default()
    };
    let source = JamendoSource::new(
        Some(JamendoCredentials {
            client_id: "local-test".into(),
        }),
        &config.jamendo,
    );
    let pipeline = Pipeline::new(config.clone(), db, vec![Box::new(source)]);
    drop(server.listener);
    let sink = Progress::default();
    let outcome = pipeline.download_queued(&[candidate], &sink, round).await;
    let Ok(Outcome::Done(done)) = outcome else {
        panic!("expected the indexed file");
    };
    assert!(done.path.is_file());
    assert_eq!(done.attempts, 0);
    let jobs = restore(pipeline.db(), &config).unwrap();
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[1].state, "completed");
    assert_eq!(jobs[1].detail, jobs[0].detail);
    let count: i64 = pipeline
        .db()
        .conn()
        .query_row("SELECT count(*) FROM downloads", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 1);
}
