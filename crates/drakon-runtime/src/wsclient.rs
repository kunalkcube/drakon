//! A WebSocket client for the Responses API's WebSocket mode.
//!
//! Text frames of JSON in both directions. The connection honors the usual proxy settings, including `NO_PROXY`,
//! and loopback addresses are never proxied (a local gateway is never reached through the system proxy).

use futures_util::{SinkExt, StreamExt};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;

/// The server did not switch protocols: its HTTP answer.
#[derive(Debug, Clone)]
pub struct HandshakeError {
    pub status: u16,
    pub body: String,
    pub headers: std::collections::BTreeMap<String, String>,
}

impl std::fmt::Display for HandshakeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HTTP {}", self.status)
    }
}

impl std::error::Error for HandshakeError {}

/// The connection ended (a close frame, or the socket went away).
#[derive(Debug, Clone)]
pub struct Closed(pub String);

impl std::fmt::Display for Closed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Closed {}

/// What a WebSocket call can fail with, as the provider layer distinguishes them.
#[derive(Debug)]
pub enum WsError {
    /// The upgrade was refused with an HTTP status.
    Handshake(HandshakeError),
    /// The connection failed or ended.
    Connection(String),
}

impl std::fmt::Display for WsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Handshake(e) => write!(f, "{e}"),
            Self::Connection(e) => f.write_str(e),
        }
    }
}

impl std::error::Error for WsError {}

impl From<Closed> for WsError {
    fn from(closed: Closed) -> Self {
        Self::Connection(closed.0)
    }
}

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

fn split_host_only(host: &str) -> &str {
    match host.rsplit_once(':') {
        Some((before, after)) if !before.ends_with(']') && after.chars().all(|c| c.is_ascii_digit()) => before,
        _ => host,
    }
}

/// The HTTP(S) proxy URL for *host* (which may include `:port`), when configured and not bypassed by `NO_PROXY`.
pub fn proxy_for(scheme: &str, host: &str) -> Option<String> {
    let host_only = split_host_only(host);
    if host_only.is_empty() || crate::providers::loopback(host_only) || bypassed(host) {
        return None;
    }
    let proxies = proxies();
    let http_scheme = if scheme == "wss" || scheme == "https" {
        "https"
    } else {
        "http"
    };
    let proxy = proxies.get(http_scheme).or_else(|| proxies.get("http"));
    proxy
        .filter(|p| p.starts_with("http://") || p.starts_with("https://"))
        .cloned()
}

/// An environment variable under either case (Unix keeps `HTTP_PROXY` and `http_proxy` apart), trimmed.
fn env_upper(name: &str) -> Option<String> {
    let lower = name.to_lowercase();
    let upper = name.to_uppercase();
    for candidate in [lower.as_str(), upper.as_str()] {
        if let Ok(value) = std::env::var(candidate) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// The proxy settings of the environment (`http_proxy` / `https_proxy` / uppercase variants).
pub fn proxies() -> std::collections::BTreeMap<String, String> {
    let mut out = std::collections::BTreeMap::new();
    for scheme in ["http", "https"] {
        if let Some(value) = env_upper(&format!("{scheme}_proxy")) {
            out.insert(scheme.to_string(), value);
        }
    }
    out
}

/// Whether `NO_PROXY` / `no_proxy` names *host* (comma list of DNS suffixes, `*` for all, leading dot ignored,
/// host matched with or without its port).
pub fn bypassed(host: &str) -> bool {
    let Some(no_proxy) = env_upper("no_proxy") else {
        return false;
    };
    let host = host.to_lowercase();
    let hostonly = split_host_only(&host);
    for entry in no_proxy.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        if entry == "*" {
            return true;
        }
        let name = entry.trim_start_matches('.').to_lowercase();
        if hostonly == name || host == name {
            return true;
        }
        let suffix = format!(".{name}");
        if hostonly.ends_with(&suffix) || host.ends_with(&suffix) {
            return true;
        }
    }
    false
}

fn percent_decode_bytes(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

/// One open WebSocket to a Responses API endpoint.
pub struct WebSocket {
    stream: Ws,
}

impl WebSocket {
    /// Connect to *url* (`ws://` or `wss://`) with extra request headers.
    pub async fn connect(url: &str, headers: &[(&str, &str)], timeout: Duration) -> Result<Self, WsError> {
        let parsed = url::Url::parse(url).map_err(|e| WsError::Connection(e.to_string()))?;
        let host = parsed.host_str().unwrap_or_default().to_string();
        let scheme = parsed.scheme().to_string();
        let port = parsed
            .port_or_known_default()
            .unwrap_or(if scheme == "wss" { 443 } else { 80 });
        let host_port = if host.is_empty() {
            String::new()
        } else {
            format!("{host}:{port}")
        };
        if let Some(proxy) = proxy_for(&scheme, &host_port) {
            // An HTTP CONNECT tunnel through the proxy, then the upgrade inside it — all under one timeout.
            let target = host_port;
            let proxy_url = url::Url::parse(&proxy).map_err(|e| WsError::Connection(e.to_string()))?;
            if proxy_url.scheme().eq_ignore_ascii_case("https") {
                return Err(WsError::Connection(
                    "HTTPS proxies (https://) are not supported for WebSocket connections".into(),
                ));
            }
            let proxy_addr = format!(
                "{}:{}",
                proxy_url.host_str().unwrap_or_default(),
                proxy_url.port_or_known_default().unwrap_or(8080)
            );
            let req = request(url, headers)?;
            let stream = tokio::time::timeout(timeout, async {
                let mut raw = TcpStream::connect(&proxy_addr)
                    .await
                    .map_err(|e| WsError::Connection(format!("proxy connect failed: {e}")))?;
                let mut head = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n");
                if !proxy_url.username().is_empty() {
                    use base64::Engine;
                    let mut creds = percent_decode_bytes(proxy_url.username());
                    creds.push(b':');
                    creds.extend_from_slice(&percent_decode_bytes(proxy_url.password().unwrap_or_default()));
                    head.push_str(&format!(
                        "Proxy-Authorization: Basic {}\r\n",
                        base64::engine::general_purpose::STANDARD.encode(&creds)
                    ));
                }
                head.push_str("\r\n");
                raw.write_all(head.as_bytes())
                    .await
                    .map_err(|e| WsError::Connection(e.to_string()))?;
                let mut buf = Vec::new();
                let mut byte = [0u8; 1];
                while !buf.ends_with(b"\r\n\r\n") {
                    let n = raw
                        .read(&mut byte)
                        .await
                        .map_err(|e| WsError::Connection(e.to_string()))?;
                    if n == 0 {
                        return Err(WsError::Connection("the proxy closed during CONNECT".into()));
                    }
                    buf.push(byte[0]);
                    if buf.len() > 65536 {
                        return Err(WsError::Connection("proxy CONNECT response too large".into()));
                    }
                }
                let first = String::from_utf8_lossy(&buf);
                let first = first.lines().next().unwrap_or("").to_string();
                let code: u16 = first
                    .split_whitespace()
                    .nth(1)
                    .and_then(|c| c.parse().ok())
                    .unwrap_or(0);
                if code != 200 {
                    return Err(WsError::Handshake(HandshakeError {
                        status: if code == 0 { 502 } else { code },
                        body: first,
                        headers: Default::default(),
                    }));
                }
                // tungstenite takes it from here over the tunneled stream.
                let (stream, _response) = tokio_tungstenite::client_async_tls_with_config(req, raw, None, None)
                    .await
                    .map_err(map_error)?;
                Ok(stream)
            })
            .await
            .map_err(|_| WsError::Connection(format!("proxy connect timed out ({proxy_addr})")))??;
            return Ok(Self { stream });
        }
        let request = request(url, headers)?;
        let (stream, _response) = tokio::time::timeout(timeout, tokio_tungstenite::connect_async(request))
            .await
            .map_err(|_| WsError::Connection(format!("connect timed out ({url})")))?
            .map_err(map_error)?;
        Ok(Self { stream })
    }

    /// Send one JSON text frame.
    pub async fn send_json(&mut self, value: &serde_json::Value) -> Result<(), Closed> {
        let text = serde_json::to_string(value).map_err(|e| Closed(e.to_string()))?;
        self.stream
            .send(Message::Text(text.into()))
            .await
            .map_err(|e| Closed(e.to_string()))
    }

    /// Read the next JSON message; pings and other non-data frames are handled and skipped.
    pub async fn recv_json(&mut self) -> Result<serde_json::Value, Closed> {
        loop {
            let message = self
                .stream
                .next()
                .await
                .transpose()
                .map_err(|e| Closed(e.to_string()))?;
            let Some(message) = message else {
                return Err(Closed("the connection closed".into()));
            };
            match message {
                Message::Text(text) => {
                    return match serde_json::from_str(&text) {
                        Ok(value) => Ok(value),
                        Err(e) => Err(Closed(format!("invalid JSON from the service ({e})"))),
                    }
                }
                Message::Binary(data) => {
                    return match serde_json::from_slice(&data) {
                        Ok(value) => Ok(value),
                        Err(e) => Err(Closed(format!("invalid JSON from the service ({e})"))),
                    }
                }
                Message::Close(frame) => {
                    let detail = frame
                        .map(|f| format!("closed by the server ({}) {}", u16::from(f.code), f.reason))
                        .unwrap_or_else(|| "the connection closed".into());
                    return Err(Closed(detail.trim().to_string()));
                }
                // Ping and pong are answered by tungstenite; nothing else carries a reply.
                _ => continue,
            }
        }
    }

    /// Close the connection.
    pub async fn close(mut self) {
        let _ = self.stream.close(None).await;
    }
}

fn request(
    url: &str,
    headers: &[(&str, &str)],
) -> Result<tokio_tungstenite::tungstenite::handshake::client::Request, WsError> {
    let mut request = url
        .into_client_request()
        .map_err(|e| WsError::Connection(e.to_string()))?;
    for (name, value) in headers {
        request.headers_mut().insert(
            http::header::HeaderName::from_bytes(name.as_bytes()).map_err(|e| WsError::Connection(e.to_string()))?,
            http::HeaderValue::from_str(value).map_err(|e| WsError::Connection(e.to_string()))?,
        );
    }
    Ok(request)
}

fn map_error(err: tokio_tungstenite::tungstenite::Error) -> WsError {
    use tokio_tungstenite::tungstenite::Error;
    match err {
        Error::Http(response) => {
            let status = response.status().as_u16();
            let headers = response
                .headers()
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or_default().to_string()))
                .collect();
            let body = response
                .body()
                .as_ref()
                .map(|b| String::from_utf8_lossy(b).into_owned())
                .unwrap_or_default();
            WsError::Handshake(HandshakeError { status, body, headers })
        }
        other => WsError::Connection(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_is_never_proxied() {
        let _guard = env_lock();
        std::env::set_var("HTTP_PROXY", "  http://proxy.example:3128  ");
        std::env::remove_var("NO_PROXY");
        assert_eq!(
            proxy_for("ws", "api.openai.com").as_deref(),
            Some("http://proxy.example:3128")
        );
        assert_eq!(proxy_for("ws", "127.0.0.1"), None);
        assert_eq!(proxy_for("ws", "127.0.0.2:8080"), None);
        assert_eq!(proxy_for("ws", "0.0.0.0:8080"), None);
        assert_eq!(proxy_for("ws", "LOCALHOST:9000"), None);
        assert_eq!(proxy_for("ws", "localhost"), None);
        std::env::remove_var("HTTP_PROXY");
    }

    #[test]
    fn no_proxy_matches_like_python() {
        let _guard = env_lock();
        std::env::set_var("HTTP_PROXY", "http://proxy.example:3128");
        // An entry keeps its port as part of the name compared (`host == name`), so a bare host does not match it.
        std::env::set_var("NO_PROXY", "api.example.com:8443");
        assert_eq!(
            proxy_for("ws", "api.example.com").as_deref(),
            Some("http://proxy.example:3128")
        );
        assert_eq!(proxy_for("ws", "api.example.com:8443"), None);
        std::env::set_var("NO_PROXY", "other.example.com");
        assert_eq!(proxy_for("ws", "other.example.com").as_deref(), None);
        std::env::set_var("NO_PROXY", "*.internal");
        assert_eq!(
            proxy_for("ws", "svc.internal").as_deref(),
            Some("http://proxy.example:3128")
        );
        std::env::set_var("NO_PROXY", "*");
        assert_eq!(proxy_for("ws", "anything.example"), None);
        std::env::set_var("NO_PROXY", "foo.example, * ");
        assert_eq!(proxy_for("ws", "anything.example"), None);
        std::env::remove_var("NO_PROXY");
        std::env::remove_var("HTTP_PROXY");
    }

    #[test]
    fn no_proxy_bypasses_suffixes() {
        let _guard = env_lock();
        std::env::set_var("HTTPS_PROXY", "http://proxy.example:3128");
        std::env::set_var("NO_PROXY", "example.com, .internal, 10.0.0.5");
        assert_eq!(
            proxy_for("wss", "api.example.com"),
            None,
            "a suffix entry covers subdomains"
        );
        assert_eq!(proxy_for("wss", "svc.internal"), None);
        assert_eq!(
            proxy_for("wss", "other.org").as_deref(),
            Some("http://proxy.example:3128")
        );
        std::env::remove_var("NO_PROXY");
        std::env::remove_var("HTTPS_PROXY");
    }

    #[test]
    fn percent_decode_decodes_proxy_credentials() {
        assert_eq!(percent_decode_bytes("user%40corp"), b"user@corp");
        assert_eq!(percent_decode_bytes("p%3Ass%2F1"), b"p:ss/1");
    }

    /// The crate-wide lock for tests that change the environment.
    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        crate::support::ENV_HOME_LOCK.lock().unwrap_or_else(|p| p.into_inner())
    }
}

#[cfg(test)]
mod live_tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    /// A local server that echoes each text frame it receives, upper-cased, then closes.
    async fn echo_server() -> (u16, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(message)) = ws.next().await {
                match message {
                    Message::Text(text) => {
                        ws.send(Message::Text(text.to_uppercase().into())).await.unwrap();
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
        });
        (port, task)
    }

    #[tokio::test]
    async fn json_frames_round_trip() {
        let (port, server) = echo_server().await;
        let mut ws = WebSocket::connect(
            &format!("ws://127.0.0.1:{port}/ws"),
            &[("X-Test", "1")],
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        ws.send_json(&serde_json::json!({"type": "hello"})).await.unwrap();
        let reply = ws.recv_json().await.unwrap();
        assert_eq!(reply["TYPE"], "HELLO");
        ws.close().await;
        server.await.unwrap();
    }

    #[tokio::test]
    async fn a_refused_upgrade_is_a_handshake_error() {
        // A plain HTTP server that answers anything with 403.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).await;
            let body = "nope";
            let response = format!("HTTP/1.1 403 Forbidden\r\nContent-Length: {}\r\n\r\n{body}", body.len());
            let _ = stream.write_all(response.as_bytes()).await;
        });
        match WebSocket::connect(&format!("ws://127.0.0.1:{port}/"), &[], Duration::from_secs(5)).await {
            Err(WsError::Handshake(err)) => assert_eq!(err.status, 403),
            other => panic!("expected a handshake error, got {:?}", other.map(|_| "ok")),
        }
    }

    #[tokio::test]
    async fn a_closed_connection_is_reported() {
        let (port, server) = echo_server().await;
        let mut ws = WebSocket::connect(&format!("ws://127.0.0.1:{port}/"), &[], Duration::from_secs(5))
            .await
            .unwrap();
        drop_then_close(&mut ws).await;
        server.await.unwrap();
    }

    async fn drop_then_close(ws: &mut WebSocket) {
        ws.stream.close(None).await.unwrap();
        match ws.recv_json().await {
            Err(Closed(message)) => assert!(!message.is_empty()),
            Ok(_) => panic!("a closed connection must not yield a message"),
        }
    }
}
