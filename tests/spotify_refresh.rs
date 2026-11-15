use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use maxfetch::config::SpotifyCredentials;
use maxfetch::sources::spotify::{
    REAUTH_MESSAGE, SpotifyMode, SpotifySource, TokenResponse, apply_refresh,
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

#[test]
fn a_rotated_refresh_token_is_kept() {
    let resp: TokenResponse = serde_json::from_str(&fixture("token_refresh.json")).unwrap();
    let updated = apply_refresh(
        "https://accounts.spotify.com/api/token",
        &creds(),
        move |_url, _body| Ok(resp),
    )
    .unwrap();
    assert_eq!(updated.refresh_token, "rotated-refresh");
    assert_eq!(updated.client_id, "id");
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
    assert_eq!(updated.refresh_token, "old-refresh");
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
            Ok(SpotifyCredentials {
                refresh_token: "rotated".into(),
                ..c.clone()
            })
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
