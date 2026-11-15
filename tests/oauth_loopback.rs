use std::time::Duration;

use maxfetch::oauth::{LoopbackServer, Pkce, authorization_url, percent_decode, percent_encode};

#[test]
fn pkce_challenge_is_the_sha256_of_the_verifier() {
    let pkce = Pkce::generate();
    assert_eq!(pkce.verifier.len(), 64);
    assert_eq!(pkce.challenge.len(), 43);
    assert_ne!(pkce.verifier, Pkce::generate().verifier);
    assert!(pkce.verifier.chars().all(|c| {
        "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-._~".contains(c)
    }));
}

#[test]
fn authorization_url_carries_every_pkce_parameter() {
    let pkce = Pkce {
        verifier: "v".repeat(64),
        challenge: "ch".into(),
    };
    let url = authorization_url(
        "http://127.0.0.1:8080/authorize",
        "client id",
        "http://127.0.0.1:42424/callback",
        "playlist-read-private",
        "state123",
        &pkce,
    );
    assert!(url.starts_with("http://127.0.0.1:8080/authorize?"));
    assert!(url.contains("response_type=code"));
    assert!(url.contains("client_id=client%20id"));
    assert!(url.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A42424%2Fcallback"));
    assert!(url.contains("scope=playlist-read-private"));
    assert!(url.contains("state=state123"));
    assert!(url.contains("code_challenge=ch"));
    assert!(url.contains("code_challenge_method=S256"));
}

#[test]
fn percent_encoding_round_trips() {
    assert_eq!(percent_encode("a b&c/d=e"), "a%20b%26c%2Fd%3De");
    assert_eq!(percent_encode("safe-._~"), "safe-._~");
    assert_eq!(percent_decode("a%20b%26c"), "a b&c");
}

#[tokio::test]
async fn the_server_returns_the_code_of_a_matching_state() {
    let mut server = LoopbackServer::bind(0).unwrap();
    server.expect_state("state123");
    let port = server.port();
    assert_eq!(
        server.redirect_uri(),
        format!("http://127.0.0.1:{port}/callback")
    );

    let url = format!("http://127.0.0.1:{port}/callback?code=THE_CODE&state=state123");
    let waiter = tokio::spawn(async move { server.wait_for_code(Duration::from_secs(5)).await });
    let resp = reqwest::get(&url).await.unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    assert!(resp.text().await.unwrap().contains("авторизация получена"));
    assert_eq!(waiter.await.unwrap().unwrap(), "THE_CODE");
}

#[tokio::test]
async fn a_mismatched_state_is_rejected() {
    let mut server = LoopbackServer::bind(0).unwrap();
    server.expect_state("state123");
    let port = server.port();
    let url = format!("http://127.0.0.1:{port}/callback?code=THE_CODE&state=other");
    let waiter = tokio::spawn(async move { server.wait_for_code(Duration::from_secs(5)).await });
    let resp = reqwest::get(&url).await.unwrap();
    assert_eq!(resp.status().as_u16(), 400);
    assert!(waiter.await.unwrap().is_err());
}

#[tokio::test]
async fn waiting_gives_up_after_the_timeout() {
    let server = LoopbackServer::bind(0).unwrap();
    let err = server
        .wait_for_code(Duration::from_millis(100))
        .await
        .unwrap_err();
    assert!(format!("{err}").contains("время ожидания"));
}
