use std::io::ErrorKind;
use std::sync::LazyLock;

use regex::Regex;

/// Safe to carry in progress snapshots, even when a request contains credentials.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceIssue {
    Auth,
    Forbidden,
    Network,
    Timeout,
    RateLimit,
    Server,
    Unsupported,
    InvalidResponse,
    Configuration,
    Other,
}

#[derive(Debug)]
struct SourceDetail {
    kind: SourceIssue,
    message: &'static str,
}

impl std::fmt::Display for SourceDetail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message)
    }
}

impl std::error::Error for SourceDetail {}

impl SourceIssue {
    pub(crate) fn with_detail(self, message: &'static str) -> anyhow::Error {
        anyhow::Error::new(SourceDetail {
            kind: self,
            message,
        })
    }

    pub(crate) fn classify(error: &anyhow::Error) -> Self {
        if let Some(detail) = error.downcast_ref::<SourceDetail>() {
            return detail.kind;
        }
        if error.is::<tokio::time::error::Elapsed>() {
            return Self::Timeout;
        }
        if let Some(http) = error.downcast_ref::<reqwest::Error>() {
            if let Some(status) = http.status() {
                return Self::http(status.as_u16());
            }
            if http.is_timeout() {
                return Self::Timeout;
            }
            if http.is_decode() {
                return Self::InvalidResponse;
            }
            if http.is_connect() || http.is_body() || http.is_request() {
                return Self::Network;
            }
        }
        if let Some(io) = error.downcast_ref::<std::io::Error>() {
            match io.kind() {
                ErrorKind::TimedOut => return Self::Timeout,
                ErrorKind::Unsupported => return Self::Unsupported,
                ErrorKind::ConnectionRefused
                | ErrorKind::ConnectionReset
                | ErrorKind::ConnectionAborted
                | ErrorKind::NotConnected
                | ErrorKind::HostUnreachable
                | ErrorKind::NetworkUnreachable => return Self::Network,
                _ => {}
            }
        }
        if error.is::<serde_json::Error>() {
            return Self::InvalidResponse;
        }
        Self::from_message(&format!("{error:#}"))
    }

    fn http(status: u16) -> Self {
        match status {
            401 => Self::Auth,
            403 => Self::Forbidden,
            405 | 501 => Self::Unsupported,
            408 | 504 => Self::Timeout,
            429 => Self::RateLimit,
            500..=599 => Self::Server,
            _ => Self::Other,
        }
    }

    // Some adapters and external tools only expose a formatted status.
    pub(crate) fn from_message(message: &str) -> Self {
        static STATUS: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?:\bhttp(?: error)?|статус(?:ом)?|ответил ошибкой)\s+([45]\d\d)\b")
                .unwrap()
        });
        let text = message.to_lowercase();
        if let Some(status) = STATUS.captures(&text)
            && let Ok(code) = status[1].parse()
        {
            return Self::http(code);
        }
        let has = |items: &[&str]| items.iter().any(|part| text.contains(part));
        if has(&["таймаут", "timed out", "превышено время ожидания"]) {
            Self::Timeout
        } else if has(&["слишком много запросов", "too many requests", "flood_wait"])
        {
            Self::RateLimit
        } else if has(&[
            "нужна авторизация",
            "нет авторизации",
            "не авторизован",
            "требуют авторизации",
            "выполните вход заново",
            "ключ протух",
            "ключи протухли",
            "отклонил логин",
            "client_id rejected",
        ]) {
            Self::Auth
        } else if has(&["не поддержива", "unsupported url"]) {
            Self::Unsupported
        } else if has(&["connection refused", "soulseek connect failed"]) {
            Self::Network
        } else if has(&["не удалось запустить yt-dlp", "для поиска укажите app_id"])
        {
            Self::Configuration
        } else if has(&[
            "непонятный ответ",
            "в ответе каталога нет",
            "в ответе нет треков",
        ]) {
            Self::InvalidResponse
        } else {
            Self::Other
        }
    }

    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::Auth => "auth",
            Self::Forbidden => "forbidden",
            Self::Network => "network",
            Self::Timeout => "timeout",
            Self::RateLimit => "rate_limit",
            Self::Server => "server",
            Self::Unsupported => "unsupported",
            Self::InvalidResponse => "invalid_response",
            Self::Configuration => "configuration",
            Self::Other => "other",
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Auth => "вход",
            Self::Forbidden => "нет доступа",
            Self::Network => "сеть",
            Self::Timeout => "таймаут",
            Self::RateLimit => "лимит",
            Self::Server => "сервер",
            Self::Unsupported => "не поддерж.",
            Self::InvalidResponse => "сбой ответа",
            Self::Configuration => "настройки",
            Self::Other => "ошибка",
        }
    }

    pub(crate) fn hint(self) -> &'static str {
        match self {
            Self::Auth => "нет авторизации, проверьте настройки входа",
            Self::Forbidden => "сервис отказал в доступе, проверьте права аккаунта",
            Self::Network => "сеть недоступна, проверьте соединение",
            Self::Timeout => "таймаут, источник не ответил вовремя",
            Self::RateLimit => "лимит запросов, повторите позже",
            Self::Server => "ошибка сервера, повторите позже",
            Self::Unsupported => "операция не поддерживается этим источником",
            Self::InvalidResponse => "некорректный ответ источника",
            Self::Configuration => "проверьте настройки источника и путь к программе",
            Self::Other => "ошибка источника",
        }
    }

    pub(crate) fn message(self, error: &anyhow::Error) -> String {
        if let Some(detail) = error.downcast_ref::<SourceDetail>() {
            return detail.message.to_owned();
        }
        let detail = format!("{error:#}");
        if matches!(self, Self::Other | Self::Configuration) && !sensitive(&detail) {
            return detail;
        }
        self.hint().to_owned()
    }
}

fn sensitive(detail: &str) -> bool {
    let lower = detail.to_lowercase();
    [
        "http://", "https://", "token", "password", "cookie", "secret", "api_key",
    ]
    .iter()
    .any(|field| lower.contains(field))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unlabelled_numbers_are_not_http_statuses() {
        let error = anyhow::anyhow!("Track 429: take 503, 401 seconds");
        assert_eq!(SourceIssue::classify(&error), SourceIssue::Other);
    }

    #[test]
    fn typed_errors_win_over_the_text_of_the_context() {
        let error = std::io::Error::from(ErrorKind::TimedOut);
        let error = anyhow::Error::new(error).context("HTTP 401 in a track title");
        assert_eq!(SourceIssue::classify(&error), SourceIssue::Timeout);
        let invalid = serde_json::from_str::<serde_json::Value>("{").unwrap_err();
        let issue = SourceIssue::classify(&invalid.into());
        assert_eq!(issue, SourceIssue::InvalidResponse);
    }

    #[test]
    fn soundcloud_keeps_the_stream_reason_without_request_context() {
        use crate::sources::soundcloud::{SoundCloudSource, parse_track};

        let src = SoundCloudSource::without_credentials();
        let input = include_str!("../../tests/fixtures/soundcloud/track_progressive.json");
        let track = parse_track(input).unwrap();
        let release = track.release_from_track();
        for (protocol, kind) in [
            ("progressive", SourceIssue::Auth),
            ("unknown", SourceIssue::Unsupported),
        ] {
            let mut stream = track.transcodings[0].clone();
            stream.protocol = protocol.into();
            let error = src
                .candidates_from_transcodings(&release, &[stream])
                .unwrap_err();
            let reason = error.to_string();
            let wrapped = error.context("request https://example.invalid/?key=private");
            assert_eq!(SourceIssue::classify(&wrapped), kind);
            assert_eq!(kind.message(&wrapped), reason);
        }
    }

    #[test]
    fn unclassified_url_errors_never_repeat_the_request() {
        let error = anyhow::anyhow!("provider returned https://example.invalid/?key=private");
        let issue = SourceIssue::classify(&error);
        assert_eq!(issue.message(&error), "ошибка источника");
    }
}
