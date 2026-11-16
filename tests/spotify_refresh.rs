use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use maxfetch::config::SpotifyCredentials;
use maxfetch::sources::spotify::{
    REAUTH_MESSAGE, RefreshedToken, SpotifyMode, SpotifySource, TokenResponse, apply_refresh,
};

fn fixture(rel: &str) -> String {
    std::fs::read_to_string(format!(
        "{}/tests/fixtures/spotify/{}",
        env!("CARGO_MANIFEST_DIR"),
        rel
    ))
    .unwrap()
}

fn creds() -> SpotifyCredentials {
    SpotifyCredentials {
        client_id: "id".into(),
        client_secret: "secret".into(),
        refresh_token: "old-refresh".into(),
    }
}

fn authorization(request: &tiny_http::Request) -> Option<String> {
    request
        .headers()
        .iter()
        .find(|h| h.field.equiv("Authorization"))
        .map(|h| h.value.as_str().to_string())
}

fn refreshed(creds: SpotifyCredentials, access_token: &str) -> RefreshedToken {
    RefreshedToken {
        creds,
        access_token: access_token.into(),
    }
}

#[test]
fn a_rotated_refresh_token_is_kept() {
    let resp: TokenResponse = serde_json::from_str(&fixture("token_refresh.json")).unwrap();
    let updated = apply_refresh(
        "https://accounts.spotify.com/api/token",
        &creds(),
        move |_url, _body| Ok(resp),
    )
    .unwrap();
    assert_eq!(updated.creds.refresh_token, "rotated-refresh");
    assert_eq!(updated.creds.client_id, "id");
    assert_eq!(updated.access_token, "new-access");
}

#[test]
fn a_refresh_without_rotation_keeps_the_old_token() {
    let resp = TokenResponse {
        access_token: "a".into(),
        expires_in: 3600,
        refresh_token: None,
    };
    let updated = apply_refresh(
        "https://accounts.spotify.com/api/token",
        &creds(),
        move |_u, _b| Ok(resp),
    )
    .unwrap();
    assert_eq!(updated.creds.refresh_token, "old-refresh");
    assert_eq!(updated.access_token, "a");
}

#[test]
fn client_credentials_mode_needs_no_refresh_token() {
    let src = SpotifySource::with_credentials(SpotifyCredentials {
        client_id: "id".into(),
        client_secret: "s".into(),
        refresh_token: String::new(),
    });
    assert_eq!(src.mode(), SpotifyMode::ClientCredentials);
    assert!(src.reauth_hint().is_none());
}

#[tokio::test]
async fn a_revoked_token_falls_back_to_client_credentials() {
    let called = Arc::new(AtomicBool::new(false));
    let src = SpotifySource::with_refresh_hook(
        creds(),
        Box::new({
            let called = called.clone();
            move |_c: &SpotifyCredentials| {
                called.store(true, Ordering::SeqCst);
                anyhow::bail!("400 invalid_grant")
            }
        }),
    );
    let mode = src.refresh_user_token().await.unwrap();
    assert!(called.load(Ordering::SeqCst));
    assert_eq!(mode, SpotifyMode::ClientCredentials);
    assert_eq!(src.reauth_hint().as_deref(), Some(REAUTH_MESSAGE));
    assert!(REAUTH_MESSAGE.contains("нужна повторная авторизация"));
}

#[tokio::test]
async fn a_successful_refresh_stays_in_user_mode() {
    let src = SpotifySource::with_refresh_hook(
        creds(),
        Box::new(|c: &SpotifyCredentials| {
            Ok(refreshed(
                SpotifyCredentials {
                    refresh_token: "rotated".into(),
                    ..c.clone()
                },
                "fresh",
            ))
        }),
    );
    assert_eq!(src.refresh_user_token().await.unwrap(), SpotifyMode::User);
    assert!(src.reauth_hint().is_none());
}

#[tokio::test]
async fn a_transport_error_is_not_mistaken_for_a_revocation() {
    let src = SpotifySource::with_refresh_hook(
        creds(),
        Box::new(|_c: &SpotifyCredentials| anyhow::bail!("connection refused")),
    );
    assert!(src.refresh_user_token().await.is_err());
    assert!(src.reauth_hint().is_none());
}

#[tokio::test]
async fn a_refreshed_token_replaces_the_bearer_for_the_retry() {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let port = server.server_addr().to_ip().unwrap().port();
    let body = fixture("playlist_items.json");
    let handle = std::thread::spawn(move || {
        let first = server.recv().unwrap();
        let first_auth = authorization(&first);
        first.respond(tiny_http::Response::empty(401)).unwrap();
        let second = server.recv().unwrap();
        let retried_auth = authorization(&second);
        second
            .respond(tiny_http::Response::from_string(body))
            .unwrap();
        (first_auth, retried_auth)
    });
    let src = SpotifySource::with_api_base_and_hook(
        creds(),
        &format!("http://127.0.0.1:{port}"),
        "stale",
        Box::new(|c: &SpotifyCredentials| Ok(refreshed(c.clone(), "fresh"))),
    );
    let releases = src
        .playlist_releases("37i9dQZF1DXcBWIGoYBM5M")
        .await
        .unwrap();
    assert_eq!(releases.len(), 1);
    let (first_auth, retried_auth) = handle.join().unwrap();
    assert_eq!(first_auth.as_deref(), Some("Bearer stale"));
    assert_eq!(
        retried_auth.as_deref(),
        Some("Bearer fresh"),
        "the retry after a 401 must carry the refreshed token"
    );
}

#[tokio::test]
async fn an_empty_access_token_is_refreshed_before_the_first_page() {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let port = server.server_addr().to_ip().unwrap().port();
    let body = fixture("playlist_items.json");
    let handle = std::thread::spawn(move || {
        let request = server.recv().unwrap();
        let auth = authorization(&request);
        request
            .respond(tiny_http::Response::from_string(body))
            .unwrap();
        auth
    });
    let src = SpotifySource::with_api_base_and_hook(
        creds(),
        &format!("http://127.0.0.1:{port}"),
        "",
        Box::new(|c: &SpotifyCredentials| Ok(refreshed(c.clone(), "fresh"))),
    );
    let releases = src
        .playlist_releases("37i9dQZF1DXcBWIGoYBM5M")
        .await
        .unwrap();
    assert_eq!(releases.len(), 1, "the first page still loads");
    assert_eq!(
        handle.join().unwrap().as_deref(),
        Some("Bearer fresh"),
        "the empty access token is refreshed before the first page"
    );
}
