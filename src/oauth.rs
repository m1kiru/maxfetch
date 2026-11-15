//! OAuth plumbing: PKCE pairs and a loopback redirect server.
//!
//! The module is self-contained: it depends only on `std`, `tokio`, `sha2`
//! and `base64`, so it can be driven by the `auth login` commands without
//! pulling in the rest of the crate.

use std::io::Read as _;
use std::net::Ipv4Addr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// The RFC 7636 unreserved alphabet, indexed by six bits of the verifier.
const VERIFIER_ALPHABET: &[u8] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-._~";

/// Largest request head the loopback server reads before giving up.
const MAX_HEAD: usize = 8 * 1024;

/// Uppercase hexadecimal digits used by [`percent_encode`].
const HEX_DIGITS: &[u8] = b"0123456789ABCDEF";

/// PKCE pair for the authorization-code flow (RFC 7636).
#[derive(Clone, Debug)]
pub struct Pkce {
    pub verifier: String,
    pub challenge: String,
}

impl Pkce {
    /// A fresh verifier and the matching S256 challenge.
    pub fn generate() -> Pkce {
        let verifier = encode_verifier(&random_bytes());
        let digest = Sha256::digest(verifier.as_bytes());
        let challenge = URL_SAFE_NO_PAD.encode(digest);
        Pkce {
            verifier,
            challenge,
        }
    }
}

/// Encodes 48 random bytes as 64 characters, six bits each.
fn encode_verifier(bytes: &[u8; 48]) -> String {
    let mut verifier = String::with_capacity(64);
    for start in (0..bytes.len()).step_by(3) {
        let value = ((bytes[start] as u32) << 16)
            | ((bytes[start + 1] as u32) << 8)
            | bytes[start + 2] as u32;
        for shift in [18, 12, 6, 0] {
            let index = ((value >> shift) & 0b11_1111) as usize;
            verifier.push(VERIFIER_ALPHABET[index] as char);
        }
    }
    verifier
}

/// 48 bytes from `/dev/urandom`, or a time-and-pid mix when that read fails.
fn random_bytes() -> [u8; 48] {
    let mut buffer = [0u8; 48];
    match std::fs::File::open("/dev/urandom").and_then(|mut file| file.read_exact(&mut buffer)) {
        Ok(()) => buffer,
        Err(_) => fallback_bytes(),
    }
}

/// Deterministic-enough fallback for platforms without `/dev/urandom`.
fn fallback_bytes() -> [u8; 48] {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or(0);
    let mut state = (nanos ^ ((std::process::id() as u64) << 32)) | 1;
    let mut buffer = [0u8; 48];
    for byte in &mut buffer {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        *byte = state as u8;
    }
    buffer
}

/// A one-shot HTTP server that receives an OAuth authorization code.
pub struct LoopbackServer {
    listener: TcpListener,
    port: u16,
    expected_state: Option<String>,
}

impl LoopbackServer {
    /// Binds 127.0.0.1:<port>; port 0 asks the OS for a free one.
    pub fn bind(port: u16) -> anyhow::Result<LoopbackServer> {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port))?;
        listener.set_nonblocking(true)?;
        let listener = TcpListener::from_std(listener)?;
        let port = listener.local_addr()?.port();
        Ok(LoopbackServer {
            listener,
            port,
            expected_state: None,
        })
    }

    /// The port actually bound.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Always `http://127.0.0.1:<port>/callback`.
    pub fn redirect_uri(&self) -> String {
        format!("http://127.0.0.1:{}/callback", self.port)
    }

    /// The `state` the next callback must carry.
    pub fn expect_state(&mut self, state: &str) {
        self.expected_state = Some(state.to_owned());
    }

    /// Serves exactly one matching callback and returns its `code`.
    pub async fn wait_for_code(self, timeout: Duration) -> anyhow::Result<String> {
        let LoopbackServer {
            listener,
            expected_state,
            ..
        } = self;
        match tokio::time::timeout(timeout, serve(listener, expected_state)).await {
            Ok(result) => result,
            Err(_) => anyhow::bail!("время ожидания кода авторизации истекло"),
        }
    }
}

/// The accept loop; runs until a callback carries a usable `code`.
async fn serve(listener: TcpListener, expected_state: Option<String>) -> anyhow::Result<String> {
    loop {
        let (mut stream, _) = listener.accept().await?;
        let head = match read_head(&mut stream).await {
            Ok(Some(head)) => head,
            Ok(None) => {
                let _ = reply(
                    &mut stream,
                    400,
                    "Bad Request",
                    "maxfetch: некорректный запрос",
                )
                .await;
                continue;
            }
            Err(_) => continue,
        };

        let head = String::from_utf8_lossy(&head);
        let request_line = head.split("\r\n").next().unwrap_or_default();
        let mut parts = request_line.split(' ');
        let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
            let _ = reply(
                &mut stream,
                400,
                "Bad Request",
                "maxfetch: некорректный запрос",
            )
            .await;
            continue;
        };
        let (path, query) = match target.split_once('?') {
            Some((path, query)) => (path, query),
            None => (target, ""),
        };
        if method != "GET" || path != "/callback" {
            let _ = reply(
                &mut stream,
                404,
                "Not Found",
                "maxfetch: неизвестный маршрут",
            )
            .await;
            continue;
        }

        let params: Vec<(String, String)> = query
            .split('&')
            .filter(|pair| !pair.is_empty())
            .map(|pair| {
                let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
                (percent_decode(key), percent_decode(value))
            })
            .collect();
        let param = |name: &str| {
            params
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
        };

        let state_matches = expected_state
            .as_deref()
            .is_none_or(|expected| param("state") == Some(expected));
        if !state_matches {
            let _ = reply(
                &mut stream,
                400,
                "Bad Request",
                "maxfetch: параметр state не совпадает",
            )
            .await;
            continue;
        }
        let Some(code) = param("code") else {
            let _ = reply(
                &mut stream,
                400,
                "Bad Request",
                "maxfetch: параметр code отсутствует",
            )
            .await;
            continue;
        };
        let code = code.to_owned();
        reply(
            &mut stream,
            200,
            "OK",
            "maxfetch: авторизация получена, можно закрыть вкладку",
        )
        .await?;
        return Ok(code);
    }
}

/// Reads up to the `\r\n\r\n` separator; `None` means the head exceeded 8 KiB.
async fn read_head(stream: &mut TcpStream) -> std::io::Result<Option<Vec<u8>>> {
    let mut head = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        if head.windows(4).any(|window| window == b"\r\n\r\n") {
            return Ok(Some(head));
        }
        if head.len() >= MAX_HEAD {
            return Ok(None);
        }
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Ok(Some(head));
        }
        head.extend_from_slice(&chunk[..read]);
    }
}

/// Writes a complete HTTP/1.1 reply and closes the connection.
async fn reply(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    body: &str,
) -> std::io::Result<()> {
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         \r\n\
         {body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    stream.flush().await?;
    stream.shutdown().await
}

/// Builds an authorization-code URL with every PKCE parameter.
pub fn authorization_url(
    auth_endpoint: &str,
    client_id: &str,
    redirect_uri: &str,
    scope: &str,
    state: &str,
    pkce: &Pkce,
) -> String {
    let separator = if auth_endpoint.contains('?') {
        '&'
    } else {
        '?'
    };
    let query = form_body(&[
        ("response_type", "code"),
        ("client_id", client_id),
        ("redirect_uri", redirect_uri),
        ("scope", scope),
        ("state", state),
        ("code_challenge", pkce.challenge.as_str()),
        ("code_challenge_method", "S256"),
    ]);
    format!("{auth_endpoint}{separator}{query}")
}

/// Joins pairs into an `application/x-www-form-urlencoded` body.
pub fn form_body(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(key, value)| format!("{}={}", percent_encode(key), percent_encode(value)))
        .collect::<Vec<_>>()
        .join("&")
}

/// Percent-encodes everything except the RFC 3986 unreserved characters.
pub fn percent_encode(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char);
            }
            _ => {
                encoded.push('%');
                encoded.push(HEX_DIGITS[(byte >> 4) as usize] as char);
                encoded.push(HEX_DIGITS[(byte & 0x0f) as usize] as char);
            }
        }
    }
    encoded
}

/// Decodes `%XX` escapes; invalid escapes are kept verbatim.
pub fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok();
            if let Some(byte) = hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
                decoded.push(byte);
                index += 3;
                continue;
            }
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}
