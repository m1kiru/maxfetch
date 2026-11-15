use maxfetch::auth::{LoginOptions, exchange_spotify_code, last_login_url, login_with};
use maxfetch::config::{Credentials, SpotifyCredentials};

#[tokio::test]
async fn a_code_is_exchanged_against_a_local_mock() {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let port = server.server_addr().to_ip().unwrap().port();
    let handle = std::thread::spawn(move || {
        let mut req = server.recv().unwrap();
        let mut body = String::new();
        req.as_reader().read_to_string(&mut body).unwrap();
        assert!(body.contains("grant_type=authorization_code"));
        assert!(body.contains("code=THE_CODE"));
        assert!(body.contains("code_verifier=VERIFIER"));
        let fixture = std::fs::read_to_string(format!(
            "{}/tests/fixtures/spotify/token_exchange.json",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap();
        req.respond(tiny_http::Response::from_string(fixture))
            .unwrap();
    });

    let endpoint = format!("http://127.0.0.1:{port}/api/token");
    let resp = exchange_spotify_code(
        &endpoint,
        "client-id",
        "THE_CODE",
        "http://127.0.0.1:42424/callback",
        "VERIFIER",
    )
    .await
    .unwrap();
    assert_eq!(resp.access_token, "access-after-code");
    assert_eq!(resp.refresh_token.as_deref(), Some("refresh-after-code"));
    handle.join().unwrap();
}

#[tokio::test]
async fn login_spotify_persists_the_refresh_token_with_mode_0600() {
    let token_server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let token_port = token_server.server_addr().to_ip().unwrap().port();
    let token_handle = std::thread::spawn(move || {
        let mut req = token_server.recv().unwrap();
        let mut body = String::new();
        req.as_reader().read_to_string(&mut body).unwrap();
        assert!(body.contains("grant_type=authorization_code"));
        let fixture = std::fs::read_to_string(format!(
            "{}/tests/fixtures/spotify/token_exchange.json",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap();
        req.respond(tiny_http::Response::from_string(fixture))
            .unwrap();
    });

    let dir = tempfile::tempdir().unwrap();
    let creds = Credentials {
        spotify: Some(SpotifyCredentials {
            client_id: "id".into(),
            client_secret: "secret".into(),
            refresh_token: String::new(),
        }),
        ..Credentials::default()
    };

    let login_task = tokio::spawn({
        let dir = dir.path().to_path_buf();
        let token_endpoint = format!("http://127.0.0.1:{token_port}/api/token");
        async move {
            let mut creds = creds.clone();
            let opts = LoginOptions {
                dir,
                token_endpoint: Some(token_endpoint),
                auth_endpoint: None,
                ..LoginOptions::default()
            };
            login_with("spotify", &mut creds, opts).await.map(|_| creds)
        }
    });

    let url = loop {
        if let Some(url) = last_login_url() {
            break url;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    };
    let redirect = maxfetch::oauth::percent_decode(&query_param(&url, "redirect_uri"));
    let state = query_param(&url, "state");
    assert!(url.contains("code_challenge_method=S256"));

    let resp = reqwest::get(&format!("{redirect}?code=THE_CODE&state={state}"))
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);

    let creds = login_task.await.unwrap().unwrap();
    let stored = creds.spotify.unwrap();
    assert!(!stored.refresh_token.is_empty());

    let path = dir.path().join("credentials.toml");
    let mode =
        std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&path).unwrap().permissions())
            & 0o777;
    assert_eq!(mode, 0o600);
    let reloaded = Credentials::load_from(dir.path()).unwrap();
    assert!(
        !reloaded.spotify.unwrap().refresh_token.is_empty(),
        "the redirect token is on disk, not only in memory"
    );

    token_handle.join().unwrap();
}

fn query_param(url: &str, name: &str) -> String {
    let query = url.split_once('?').expect("url has a query").1;
    for pair in query.split('&') {
        if let Some((key, value)) = pair.split_once('=') {
            if key == name {
                return value.to_string();
            }
        }
    }
    panic!("parameter {name} missing in {url}");
}
