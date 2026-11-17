use serde::Deserialize;

/// The OAuth2 token endpoint's success body.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct TokenResponse {
    pub access_token: String,
    pub expires_in: u64,
    pub scope: Option<String>,
}

/// A cached access token and the instant it stops being safe to use.
#[derive(Debug, Default)]
pub struct TokenCache {
    token: tokio::sync::Mutex<Option<(String, chrono::DateTime<chrono::Utc>)>>,
}

impl TokenCache {
    pub fn new() -> TokenCache {
        TokenCache::default()
    }

    /// The cached token while `now + refresh_margin_sec < valid_until`,
    /// otherwise the result of `fetch`, stored and returned.
    pub async fn get_or_fetch<F, Fut>(
        &self,
        refresh_margin_sec: u64,
        fetch: F,
    ) -> anyhow::Result<String>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = anyhow::Result<TokenResponse>>,
    {
        {
            let guard = self.token.lock().await;
            if let Some((token, valid_until)) = guard.as_ref()
                && chrono::Utc::now() + chrono::Duration::seconds(refresh_margin_sec as i64)
                    < *valid_until
            {
                return Ok(token.clone());
            }
        }
        let response = fetch().await?;
        let valid_until =
            chrono::Utc::now() + chrono::Duration::seconds(response.expires_in as i64);
        let mut guard = self.token.lock().await;
        *guard = Some((response.access_token.clone(), valid_until));
        Ok(response.access_token)
    }

    /// Drops the cached token; the next `get_or_fetch` fetches again.
    pub fn invalidate(&self) {
        // `lock()` is async but this method is sync. The critical sections in
        // `get_or_fetch` never span an await, so the spin always terminates.
        loop {
            if let Ok(mut guard) = self.token.try_lock() {
                *guard = None;
                return;
            }
            std::thread::yield_now();
        }
    }
}

/// Why a token-endpoint answer was not a token.
#[derive(Debug)]
pub enum OAuthError {
    /// The client pair was rejected (400/401 + `invalid_client`/`invalid_grant`).
    StaleKey,
    /// Anything else: transport, server, malformed answer.
    Network(anyhow::Error),
}

impl std::fmt::Display for OAuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OAuthError::StaleKey => write!(f, "ключ протух"),
            OAuthError::Network(inner) => write!(f, "{inner}"),
        }
    }
}

impl std::error::Error for OAuthError {}

/// Classifies a token-endpoint answer.
pub fn classify_token_failure(status: u16, body: &str) -> OAuthError {
    let lower = body.to_lowercase();
    if matches!(status, 400 | 401)
        && (lower.contains("invalid_client") || lower.contains("invalid_grant"))
    {
        OAuthError::StaleKey
    } else {
        OAuthError::Network(anyhow::anyhow!(
            "токен-эндпоинт ответил HTTP {status}: {body}"
        ))
    }
}
