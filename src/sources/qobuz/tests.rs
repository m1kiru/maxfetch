use std::collections::HashMap;
use std::thread::JoinHandle;

use serde_json::json;

use super::*;
use crate::config::Config;
use crate::db::Db;
use crate::pipeline::Pipeline;

fn query(text: &str) -> Query {
    Query {
        text: Some(text.into()),
        ..Query::default()
    }
}

fn backend(body: Value) -> (HttpQobuzClient, JoinHandle<reqwest::Url>) {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let base = format!("http://{}", server.server_addr());
    let client = HttpQobuzClient {
        api_base: format!("{base}/"),
        ..HttpQobuzClient::new(3)
    };
    let handle = std::thread::spawn(move || {
        let request = server
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .expect("expected one catalogue request");
        let url = reqwest::Url::parse(&format!("{base}{}", request.url())).unwrap();
        let response = tiny_http::Response::from_string(body.to_string());
        request.respond(response).unwrap();
        url
    });
    (client, handle)
}

fn catalogue(body: Value) -> (QobuzSource, JoinHandle<reqwest::Url>) {
    let (client, handle) = backend(body);
    let creds = QobuzCredentials {
        app_id: "catalogue-app".into(),
        ..QobuzCredentials::default()
    };
    (QobuzSource::new(Box::new(client), Some(creds)), handle)
}

#[tokio::test]
async fn pipeline_searches_the_catalogue_once_and_preserves_versions() {
    let (source, request) = catalogue(json!({"tracks": {"items": [
        {"id": 42, "title": "Огни", "performer": {"name": "Дуэт"},
         "isrc": "GBABC2345678", "track_number": 2, "duration": 180,
         "album": {"title": "Город", "release_date_original": "2024-06-01"}},
        {"id": "42", "title": "Повтор", "performer": {"name": "Дуэт"}},
        {"id": "43", "title": "Огни", "version": "Live", "duration": 180,
         "album": {"artist": {"name": "Дуэт"}, "title": "Город"}},
        {"title": "Без идентификатора"},
        {"id": 44, "title": "  "}
    ]}}));
    let mut config = Config::default();
    config.sources.enabled = vec!["qobuz".into()];
    let db = Db::open_in_memory().unwrap();
    let pipeline = Pipeline::new(config, db, vec![Box::new(source)]);
    let text = "Дуэт & Co + Огни / 100%";
    let groups = pipeline
        .search(&query(&format!("  {text} ")))
        .await
        .unwrap();
    assert_eq!(groups.len(), 2);
    let tracks: HashMap<_, _> = groups
        .iter()
        .map(|g| (g.primary.source_item_id.as_str(), &g.primary))
        .collect();
    let original = tracks["42"];
    assert_eq!(original.source, SourceId::Qobuz);
    assert_eq!(original.title, "Огни");
    assert_eq!(original.artist, "Дуэт");
    assert_eq!(original.isrc.as_deref(), Some("GBABC2345678"));
    assert_eq!(original.album.as_deref(), Some("Город"));
    assert_eq!(original.year, Some(2024));
    assert_eq!(original.duration_sec, Some(180.0));
    assert_eq!(original.track_no, Some(2));
    assert_eq!(tracks["43"].title, "Огни (Live)");
    assert_eq!(tracks["43"].artist, "Дуэт");
    let url = request.join().unwrap();
    assert_eq!(url.path(), "/track/search");
    let params: HashMap<_, _> = url.query_pairs().collect();
    assert_eq!(params.len(), 4);
    assert_eq!(params["app_id"], "catalogue-app");
    assert_eq!(params["query"], text);
    assert_eq!(params["limit"], "50");
    assert_eq!(params["offset"], "0");
}

#[tokio::test]
async fn an_application_id_alone_allows_metadata_but_not_audio() {
    let (source, request) = catalogue(json!({
        "id": 43, "title": "Огни (Live)", "version": "Live", "performer": {"name": "Дуэт"}
    }));
    assert_eq!(source.auth_state(), AuthState::NotNeeded);
    assert!(source.capabilities().metadata_only);
    assert!(!source.capabilities().audio);
    let q = Query {
        items: vec![QueryItem::Track {
            source: SourceId::Qobuz,
            id: "43".into(),
        }],
        ..Query::default()
    };
    let tracks = source.resolve(&q).await.unwrap();
    assert_eq!(tracks.len(), 1);
    assert_eq!(tracks[0].title, "Огни (Live)");
    assert!(source.candidates(&tracks[0]).await.unwrap().is_empty());
    let url = request.join().unwrap();
    assert_eq!(url.path(), "/track/get");
    let params: HashMap<_, _> = url.query_pairs().collect();
    assert_eq!(params.len(), 2);
    assert_eq!(params["app_id"], "catalogue-app");
    assert_eq!(params["track_id"], "43");
}

#[tokio::test]
async fn empty_input_does_not_consume_the_catalogue_request() {
    let (source, request) = catalogue(json!({"tracks": {"items": []}}));
    assert!(source.search(&query("   ")).await.unwrap().is_empty());
    assert!(source.search(&Query::default()).await.unwrap().is_empty());
    assert!(source.search(&query("absent")).await.unwrap().is_empty());
    let url = request.join().unwrap();
    assert!(
        url.query_pairs()
            .any(|(k, v)| k == "query" && v == "absent")
    );
}

#[tokio::test]
async fn malformed_responses_are_not_reported_as_no_matches() {
    for body in [
        json!({"status": "error", "message": "private response"}),
        json!({"tracks": {"items": [{"id": null, "title": "no id"}]}}),
    ] {
        let (source, request) = catalogue(body);
        let error = source.search(&query("Intro")).await.unwrap_err();
        assert!(error.to_string().contains("Qobuz"));
        assert!(!error.to_string().contains("private response"));
        request.join().unwrap();
    }
}

#[tokio::test]
async fn missing_application_id_is_explained_before_search() {
    let client = HttpQobuzClient {
        api_base: "http://127.0.0.1:1/".into(),
        ..HttpQobuzClient::new(1)
    };
    let source = QobuzSource::new(Box::new(client), Some(QobuzCredentials::default()));
    let error = source.search(&query("Intro")).await.unwrap_err();
    assert!(error.to_string().contains("app_id"));
    assert_eq!(source.auth_state(), AuthState::Missing);
}

#[tokio::test]
async fn account_search_uses_only_the_application_id() {
    let (client, request) = backend(json!({"tracks": {"items": [
        {"id": 55, "title": "Intro", "performer": {"name": "Artist"}}
    ]}}));
    let creds = QobuzCredentials {
        app_id: "catalogue-app".into(),
        email: "reader@example.invalid".into(),
        password: "test-only".into(),
        app_secret: "test-only".into(),
    };
    let dir = tempfile::tempdir().unwrap();
    let source = QobuzSource::with_dir(Box::new(client), Some(creds), dir.path());
    assert!(source.capabilities().audio);
    let hits = source.search(&query("Intro")).await.unwrap();
    assert_eq!(hits.len(), 1);
    let url = request.join().unwrap();
    assert_eq!(url.path(), "/track/search");
    let params: HashMap<_, _> = url.query_pairs().collect();
    assert_eq!(params.len(), 4);
    assert_eq!(params["app_id"], "catalogue-app");
    assert_eq!(params["query"], "Intro");
    assert_eq!(params["limit"], "50");
    assert_eq!(params["offset"], "0");
    assert!(source.session.lock().await.is_none());
    assert!(dir.path().read_dir().unwrap().next().is_none());
}
