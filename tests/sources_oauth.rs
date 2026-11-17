use maxfetch::sources::oauth::{OAuthError, TokenCache, TokenResponse, classify_token_failure};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

#[tokio::test]
async fn token_is_fetched_once_and_cached() {
    let calls = Arc::new(AtomicU32::new(0));
    let cache = TokenCache::new();
    for _ in 0..3 {
        let c = calls.clone();
        let token = cache
            .get_or_fetch(60, || async move {
                c.fetch_add(1, Ordering::SeqCst);
                Ok(TokenResponse {
                    access_token: "tok".into(),
                    expires_in: 600,
                    scope: Some("app:external user:anon".into()),
                })
            })
            .await
            .unwrap();
        assert_eq!(token, "tok");
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn invalidate_forces_a_refetch() {
    let calls = Arc::new(AtomicU32::new(0));
    let cache = TokenCache::new();
    let c = calls.clone();
    cache
        .get_or_fetch(60, || async move {
            c.fetch_add(1, Ordering::SeqCst);
            Ok(TokenResponse {
                access_token: "a".into(),
                expires_in: 600,
                scope: None,
            })
        })
        .await
        .unwrap();
    cache.invalidate();
    let c = calls.clone();
    cache
        .get_or_fetch(60, || async move {
            c.fetch_add(1, Ordering::SeqCst);
            Ok(TokenResponse {
                access_token: "b".into(),
                expires_in: 600,
                scope: None,
            })
        })
        .await
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn token_near_expiry_is_refetched() {
    let calls = Arc::new(AtomicU32::new(0));
    let cache = TokenCache::new();
    let c = calls.clone();
    cache
        .get_or_fetch(60, || async move {
            c.fetch_add(1, Ordering::SeqCst);
            Ok(TokenResponse {
                access_token: "a".into(),
                expires_in: 10,
                scope: None,
            })
        })
        .await
        .unwrap();
    let c = calls.clone();
    let token = cache
        .get_or_fetch(60, || async move {
            c.fetch_add(1, Ordering::SeqCst);
            Ok(TokenResponse {
                access_token: "b".into(),
                expires_in: 600,
                scope: None,
            })
        })
        .await
        .unwrap();
    assert_eq!(token, "b");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[test]
fn invalid_client_is_a_stale_key() {
    assert!(matches!(
        classify_token_failure(401, r#"{"error":"invalid_client"}"#),
        OAuthError::StaleKey
    ));
    assert!(matches!(
        classify_token_failure(400, r#"{"error":"invalid_client"}"#),
        OAuthError::StaleKey
    ));
}

#[test]
fn server_error_is_a_network_error() {
    assert!(matches!(
        classify_token_failure(503, "upstream"),
        OAuthError::Network(_)
    ));
}
