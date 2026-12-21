//! Stdio and Streamable HTTP (`2025-06-18`) MCP transports.

use crate::{expand, safe_duration, sanitize_timeout, McpError, Result, ServerSpec, TIMEOUT_S, VERSION};
use futures_util::StreamExt;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, ACCEPT, CONTENT_TYPE, USER_AGENT};
use serde_json::Value;
use std::collections::VecDeque;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::mpsc;

const ERROR_RING_MAX: usize = 40;
/// Maximum size in bytes of a single JSON-RPC message / HTTP payload / SSE event buffer (32 MiB).
pub(crate) const MAX_RPC_BYTES: usize = 32 * 1024 * 1024;
/// Maximum bytes retained per diagnostic/stderr line or HTTP error body (64 KiB).
pub(crate) const MAX_ERROR_LINE_BYTES: usize = 64 * 1024;
/// Bounded inbox channel capacity for `StdioTransport`.
const INBOX_CAPACITY: usize = 1024;

#[derive(Debug, PartialEq, Eq)]
pub enum BoundedLine {
    Eof,
    Line(Vec<u8>),
    TooLong(Vec<u8>),
}

/// Read up to the next `\n` (or EOF) keeping at most `max_bytes` in memory. If a line exceeds
/// `max_bytes`, the remainder of that line is drained so subsequent framing remains aligned.
pub async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> std::io::Result<BoundedLine> {
    let mut out = Vec::new();
    let mut exceeded = false;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if out.is_empty() && !exceeded {
                return Ok(BoundedLine::Eof);
            }
            return Ok(if exceeded {
                BoundedLine::TooLong(out)
            } else {
                BoundedLine::Line(out)
            });
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if !exceeded {
                let remaining = max_bytes.saturating_sub(out.len());
                if take <= remaining {
                    out.extend_from_slice(&available[..take]);
                } else {
                    out.extend_from_slice(&available[..remaining]);
                    exceeded = true;
                }
            }
            reader.consume(take);
            return Ok(if exceeded {
                BoundedLine::TooLong(out)
            } else {
                BoundedLine::Line(out)
            });
        }
        let len = available.len();
        if !exceeded {
            let remaining = max_bytes.saturating_sub(out.len());
            if len <= remaining {
                out.extend_from_slice(available);
            } else {
                out.extend_from_slice(&available[..remaining]);
                exceeded = true;
            }
        }
        reader.consume(len);
    }
}

/// Send `SIGKILL` to `child`'s process group if and only if `child` has NOT been reaped yet
/// (`child.id()` returns `None` once reaped, preventing PID-reuse races).
#[cfg(unix)]
pub(crate) fn kill_process_group_if_unreaped(child: &Child) {
    if let Some(pid) = child.id() {
        if let Ok(raw) = i32::try_from(pid) {
            if raw > 0 {
                let _ = nix::sys::signal::killpg(nix::unistd::Pid::from_raw(raw), nix::sys::signal::Signal::SIGKILL);
            }
        }
    }
}

fn push_error(ring: &Arc<Mutex<VecDeque<String>>>, mut line: String) {
    if line.len() > MAX_ERROR_LINE_BYTES {
        let mut idx = MAX_ERROR_LINE_BYTES;
        while idx > 0 && !line.is_char_boundary(idx) {
            idx -= 1;
        }
        line.truncate(idx);
    }
    if let Ok(mut guard) = ring.lock() {
        if guard.len() >= ERROR_RING_MAX {
            guard.pop_front();
        }
        guard.push_back(line);
    }
}

fn format_said(ring: &Arc<Mutex<VecDeque<String>>>) -> String {
    let joined = ring
        .lock()
        .map(|g| g.iter().cloned().collect::<Vec<_>>().join("\n"))
        .unwrap_or_default();
    let trimmed = joined.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let tail = if trimmed.len() > 2000 {
        let mut idx = trimmed.len() - 2000;
        while idx < trimmed.len() && !trimmed.is_char_boundary(idx) {
            idx += 1;
        }
        &trimmed[idx..]
    } else {
        trimmed
    };
    format!("; it said:\n{tail}")
}

/// Line-delimited JSON-RPC over a spawned child process's stdin/stdout.
pub struct StdioTransport {
    child: Child,
    stdin: Option<ChildStdin>,
    inbox: mpsc::Receiver<Option<Value>>,
    eof_seen: bool,
    errors: Arc<Mutex<VecDeque<String>>>,
    broken: Arc<AtomicBool>,
    closed: bool,
}

impl Drop for StdioTransport {
    fn drop(&mut self) {
        if !self.closed {
            drop(self.stdin.take());
            #[cfg(unix)]
            kill_process_group_if_unreaped(&self.child);
            let _ = self.child.start_kill();
        }
    }
}

impl StdioTransport {
    pub fn spawn(spec: &ServerSpec) -> Result<Self> {
        let cmd_str = spec
            .command
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| McpError::Config("stdio server missing command".into()))?;

        let mut cmd = Command::new(cmd_str);
        cmd.args(&spec.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(false);
        #[cfg(unix)]
        cmd.process_group(0);

        if let Some(cwd) = &spec.cwd {
            if !cwd.is_empty() {
                cmd.current_dir(cwd);
            }
        }
        for (k, v) in &spec.env {
            let val = if spec.literal { v.clone() } else { expand(v) };
            cmd.env(k, val);
        }

        let mut argv_display = vec![cmd_str.to_string()];
        argv_display.extend(spec.args.iter().cloned());

        let mut child = cmd
            .spawn()
            .map_err(|e| McpError::Transport(format!("could not start `{}` ({e})", argv_display.join(" "))))?;

        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let (tx, rx) = mpsc::channel::<Option<Value>>(INBOX_CAPACITY);
        let errors = Arc::new(Mutex::new(VecDeque::with_capacity(ERROR_RING_MAX)));
        let broken = Arc::new(AtomicBool::new(false));

        if let Some(stdout) = stdout {
            let tx_out = tx.clone();
            let err_out = Arc::clone(&errors);
            let broken_out = Arc::clone(&broken);
            tokio::spawn(async move {
                let mut reader = BufReader::new(stdout);
                loop {
                    match read_bounded_line(&mut reader, MAX_RPC_BYTES).await {
                        Ok(BoundedLine::Eof) | Err(_) => break,
                        Ok(BoundedLine::TooLong(prefix)) => {
                            let slice = &prefix[..prefix.len().min(2048)];
                            let snippet = String::from_utf8_lossy(slice).chars().take(512).collect::<String>();
                            push_error(
                                &err_out,
                                format!("oversized stdout line (> {MAX_RPC_BYTES} bytes): {snippet}"),
                            );
                        }
                        Ok(BoundedLine::Line(buf)) => {
                            let line = String::from_utf8_lossy(&buf).trim().to_string();
                            if line.is_empty() {
                                continue;
                            }
                            match serde_json::from_str::<Value>(&line) {
                                Ok(v) if v.is_object() => {
                                    if tx_out.send(Some(v)).await.is_err() {
                                        break;
                                    }
                                }
                                _ => push_error(&err_out, line),
                            }
                        }
                    }
                }
                broken_out.store(true, Ordering::SeqCst);
                let _ = tx_out.send(None).await;
            });
        } else {
            broken.store(true, Ordering::SeqCst);
            let _ = tx.try_send(None);
        }

        if let Some(stderr) = stderr {
            let err_drain = Arc::clone(&errors);
            tokio::spawn(async move {
                let mut reader = BufReader::new(stderr);
                loop {
                    match read_bounded_line(&mut reader, MAX_ERROR_LINE_BYTES).await {
                        Ok(BoundedLine::Eof) | Err(_) => break,
                        Ok(BoundedLine::Line(buf)) | Ok(BoundedLine::TooLong(buf)) => {
                            let line = String::from_utf8_lossy(&buf)
                                .trim_end_matches(&['\r', '\n'][..])
                                .to_string();
                            push_error(&err_drain, line);
                        }
                    }
                }
            });
        }

        Ok(Self {
            child,
            stdin,
            inbox: rx,
            eof_seen: false,
            errors,
            broken,
            closed: false,
        })
    }

    pub(crate) fn broken_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.broken)
    }

    pub(crate) fn child_pid(&self) -> Option<u32> {
        self.child.id()
    }

    pub fn said(&self) -> String {
        format_said(&self.errors)
    }

    pub fn alive(&mut self) -> bool {
        if self.broken.load(Ordering::SeqCst) {
            return false;
        }
        matches!(self.child.try_wait(), Ok(None))
    }

    pub async fn send(&mut self, message: &Value) -> Result<()> {
        let deadline = tokio::time::Instant::now() + safe_duration(TIMEOUT_S, TIMEOUT_S, 0.001);
        self.send_until(message, deadline).await
    }

    pub async fn send_until(&mut self, message: &Value, deadline: tokio::time::Instant) -> Result<()> {
        let Some(stdin) = self.stdin.as_mut() else {
            self.broken.store(true, Ordering::SeqCst);
            return Err(McpError::Transport(format!("the server stopped{}", self.said())));
        };
        if deadline <= tokio::time::Instant::now() {
            self.broken.store(true, Ordering::SeqCst);
            return Err(McpError::Timeout(format!(
                "timed out writing to the server{}",
                self.said()
            )));
        }
        let mut payload = serde_json::to_string(message)?;
        payload.push('\n');
        let write_res = tokio::time::timeout_at(deadline, async {
            stdin.write_all(payload.as_bytes()).await?;
            stdin.flush().await
        })
        .await;
        match write_res {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => {
                self.broken.store(true, Ordering::SeqCst);
                Err(McpError::Transport(format!("the server stopped{}", self.said())))
            }
            Err(_) => {
                self.broken.store(true, Ordering::SeqCst);
                Err(McpError::Timeout(format!(
                    "timed out writing to the server{}",
                    self.said()
                )))
            }
        }
    }

    pub async fn receive(&mut self, timeout_s: f64) -> Result<Value> {
        let clean = sanitize_timeout(timeout_s, TIMEOUT_S);
        let dur = safe_duration(timeout_s, TIMEOUT_S, 0.001);
        let deadline = tokio::time::Instant::now() + dur;
        self.receive_until(deadline, clean).await
    }

    pub(crate) async fn receive_until(
        &mut self,
        deadline: tokio::time::Instant,
        display_timeout_s: f64,
    ) -> Result<Value> {
        if self.eof_seen {
            return self.eof_error(display_timeout_s).await;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(McpError::Timeout(format!(
                "no answer from the server in {display_timeout_s} seconds{}",
                self.said()
            )));
        }
        match tokio::time::timeout(remaining, self.inbox.recv()).await {
            Err(_) => Err(McpError::Timeout(format!(
                "no answer from the server in {display_timeout_s} seconds{}",
                self.said()
            ))),
            Ok(Some(Some(msg))) => Ok(msg),
            Ok(Some(None)) | Ok(None) => {
                self.eof_seen = true;
                self.eof_error(display_timeout_s).await
            }
        }
    }

    async fn eof_error(&mut self, timeout_s: f64) -> Result<Value> {
        // `proc.wait(min(timeout, 0.1))`, as the Python transport waits before deciding (a negative timeout
        // waits no time, where Python would raise).
        let wait_secs = if timeout_s.is_finite() {
            timeout_s.clamp(0.0, 0.1)
        } else {
            0.1
        };
        let wait_dur = Duration::from_secs_f64(wait_secs);
        match tokio::time::timeout(wait_dur, self.child.wait()).await {
            Ok(Ok(status)) => {
                if let Some(code) = status.code() {
                    return Err(McpError::Transport(format!(
                        "the server stopped (exit status {code}){}",
                        self.said()
                    )));
                }
                // Python's `returncode` is -SIGNAL for a process killed by a signal, and negative values
                // do not raise TimeoutExpired in `proc.wait(timeout)`.
                #[cfg(unix)]
                {
                    use std::os::unix::process::ExitStatusExt;
                    if let Some(signal) = status.signal() {
                        return Err(McpError::Transport(format!(
                            "the server stopped (exit status {}){}",
                            -signal,
                            self.said()
                        )));
                    }
                }
                Err(McpError::Transport(format!(
                    "the server stopped (exit status -1){}",
                    self.said()
                )))
            }
            _ => Err(McpError::Transport(format!(
                "the server closed its output before replying{}",
                self.said()
            ))),
        }
    }

    pub async fn close(mut self) {
        self.closed = true;
        drop(self.stdin.take());
        if tokio::time::timeout(Duration::from_secs(3), self.child.wait())
            .await
            .is_err()
        {
            #[cfg(unix)]
            kill_process_group_if_unreaped(&self.child);
            let _ = self.child.start_kill();
            let _ = self.child.wait().await;
        }
    }
}

type SseByteStream =
    Pin<Box<dyn futures_util::Stream<Item = std::result::Result<bytes::Bytes, reqwest::Error>> + Send>>;

struct ActiveSse {
    stream: SseByteStream,
    pending: Vec<u8>,
    data_lines: Vec<String>,
    data_bytes: usize,
}

fn strip_sse_data_prefix(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("data:")?;
    // Per WHATWG SSE spec, strip at most one leading U+0020 SPACE after the colon.
    Some(rest.strip_prefix(' ').unwrap_or(rest))
}

/// Streamable HTTP (`2025-06-18`) MCP transport: POST per message, JSON or SSE reply,
/// with strict `Policy::none()` redirect refusal so configured headers never leak.
pub struct HttpTransport {
    client: reqwest::Client,
    url: String,
    static_headers: HeaderMap,
    pub session: Option<String>,
    pub version: Option<String>,
    inbox: VecDeque<Value>,
    active_sse: Option<ActiveSse>,
    pub timeout_s: f64,
}

impl HttpTransport {
    pub fn new(spec: &ServerSpec, timeout_s: f64) -> Result<Self> {
        let url = spec
            .url
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| McpError::Config("http server missing url".into()))?
            .to_string();

        let mut static_headers = HeaderMap::new();
        static_headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        static_headers.insert(ACCEPT, HeaderValue::from_static("application/json, text/event-stream"));
        if let Ok(ua) = HeaderValue::from_str(&format!("drakon/{VERSION}")) {
            static_headers.insert(USER_AGENT, ua);
        }
        for (k, v) in &spec.headers {
            let val_str = if spec.literal { v.clone() } else { expand(v) };
            let name = HeaderName::from_bytes(k.as_bytes())
                .map_err(|e| McpError::Config(format!("invalid header name `{k}`: {e}")))?;
            let val = HeaderValue::from_str(&val_str)
                .map_err(|e| McpError::Config(format!("invalid header value for `{k}`: {e}")))?;
            static_headers.insert(name, val);
        }

        // Security invariant: never follow redirects, because configured auth headers
        // belong to the explicitly configured endpoint only.
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| McpError::Transport(format!("failed to build HTTP client: {e}")))?;

        Ok(Self {
            client,
            url,
            static_headers,
            session: None,
            version: None,
            inbox: VecDeque::new(),
            active_sse: None,
            timeout_s: sanitize_timeout(timeout_s, TIMEOUT_S),
        })
    }

    pub async fn send(&mut self, message: &Value) -> Result<()> {
        let dur = safe_duration(self.timeout_s, TIMEOUT_S, 0.001);
        let deadline = tokio::time::Instant::now() + dur;
        self.send_until(message, deadline).await
    }

    pub(crate) async fn send_until(&mut self, message: &Value, deadline: tokio::time::Instant) -> Result<()> {
        let is_client_request = message.get("method").is_some() && message.get("id").is_some();
        if is_client_request {
            // Starting a brand-new client RPC request replaces any stale open SSE stream.
            self.active_sse = None;
            self.inbox.clear();
        }

        let mut header_map = self.static_headers.clone();
        if let Some(session) = &self.session {
            if let Ok(val) = HeaderValue::from_str(session) {
                header_map.insert(HeaderName::from_static("mcp-session-id"), val);
            }
        }
        if let Some(version) = &self.version {
            if let Ok(val) = HeaderValue::from_str(version) {
                header_map.insert(HeaderName::from_static("mcp-protocol-version"), val);
            }
        }

        let body = serde_json::to_vec(message)?;
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(McpError::Timeout(format!("could not reach {} (timed out)", self.url)));
        }

        let resp = tokio::time::timeout(
            remaining,
            self.client.post(&self.url).headers(header_map).body(body).send(),
        )
        .await
        .map_err(|_| McpError::Timeout(format!("could not reach {} (timed out)", self.url)))?
        .map_err(|e| McpError::Transport(format!("could not reach {} ({e})", self.url)))?;

        let status = resp.status();
        let code = status.as_u16();
        if matches!(code, 301 | 302 | 303 | 307 | 308) {
            let where_to = resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("another address");
            return Err(McpError::Transport(format!(
                "the server redirected (HTTP {code}) to {where_to}; redirects are not followed, \
                 because the configured headers are for this address only. Check the complete \
                 endpoint with the service provider before changing the server's url"
            )));
        }

        if !status.is_success() {
            let bytes = Self::read_bounded_body(&self.url, resp, MAX_ERROR_LINE_BYTES, deadline, true)
                .await
                .unwrap_or_default();
            let text = String::from_utf8_lossy(&bytes);
            let trimmed: String = text.chars().take(500).collect::<String>().trim().to_string();
            let detail = if trimmed.is_empty() {
                String::new()
            } else {
                format!(": {trimmed}")
            };
            return Err(McpError::Transport(format!("the server answered HTTP {code}{detail}")));
        }

        if let Some(sid) = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .filter(|s| !s.is_empty())
        {
            self.session = Some(sid.to_string());
        }

        let kind = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();

        if kind == "text/event-stream" {
            if is_client_request {
                // Keep the SSE stream open so `receive_until()` can yield server-initiated requests
                // (e.g. mid-stream `ping`) and `McpClient::request()` can POST replies without
                // deadlocking inside `send()`.
                self.active_sse = Some(ActiveSse {
                    stream: Box::pin(resp.bytes_stream()),
                    pending: Vec::new(),
                    data_lines: Vec::new(),
                    data_bytes: 0,
                });
            }
        } else {
            let body_bytes = Self::read_bounded_body(&self.url, resp, MAX_RPC_BYTES, deadline, false).await?;
            let text = String::from_utf8_lossy(&body_bytes);
            if !text.trim().is_empty() {
                self.take(&text);
            }
        }

        Ok(())
    }

    async fn read_bounded_body(
        url: &str,
        resp: reqwest::Response,
        max_bytes: usize,
        deadline: tokio::time::Instant,
        truncate_on_limit: bool,
    ) -> Result<Vec<u8>> {
        let mut stream = resp.bytes_stream();
        let mut out = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(McpError::Timeout(format!("could not reach {} (timed out)", url)));
            }
            let next = tokio::time::timeout(remaining, stream.next())
                .await
                .map_err(|_| McpError::Timeout(format!("could not reach {} (timed out)", url)))?;
            let Some(chunk_res) = next else {
                break;
            };
            let chunk = chunk_res.map_err(|e| McpError::Transport(format!("could not reach {} ({e})", url)))?;
            if out.len().saturating_add(chunk.len()) > max_bytes {
                if truncate_on_limit {
                    let take = max_bytes.saturating_sub(out.len());
                    out.extend_from_slice(&chunk[..take]);
                    break;
                }
                return Err(McpError::Protocol(format!(
                    "the server returned a response larger than {max_bytes} bytes"
                )));
            }
            out.extend_from_slice(&chunk);
        }
        Ok(out)
    }

    pub(crate) async fn receive_until(&mut self, deadline: tokio::time::Instant) -> Result<Value> {
        if let Some(msg) = self.inbox.pop_front() {
            return Ok(msg);
        }

        while let Some(mut sse) = self.active_sse.take() {
            loop {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    return Err(McpError::Timeout(format!(
                        "could not reach {} (SSE timed out)",
                        self.url
                    )));
                }
                let next_chunk = tokio::time::timeout(remaining, sse.stream.next())
                    .await
                    .map_err(|_| McpError::Timeout(format!("could not reach {} (SSE timed out)", self.url)))?;
                let Some(chunk_res) = next_chunk else {
                    if !sse.pending.is_empty() {
                        let line_cow = String::from_utf8_lossy(&sse.pending);
                        let line = line_cow.trim_end_matches(&['\r', '\n'][..]);
                        if let Some(rest) = strip_sse_data_prefix(line) {
                            if sse.data_bytes.saturating_add(rest.len()) > MAX_RPC_BYTES {
                                return Err(McpError::Protocol(format!("SSE event exceeded {MAX_RPC_BYTES} bytes")));
                            }
                            sse.data_bytes += rest.len();
                            sse.data_lines.push(rest.to_string());
                        }
                    }
                    if !sse.data_lines.is_empty() {
                        let joined = sse.data_lines.join("\n");
                        self.take(&joined);
                    }
                    break;
                };
                let chunk =
                    chunk_res.map_err(|e| McpError::Transport(format!("could not reach {} ({e})", self.url)))?;
                if sse.pending.len().saturating_add(chunk.len()) > MAX_RPC_BYTES {
                    return Err(McpError::Protocol(format!("SSE buffer exceeded {MAX_RPC_BYTES} bytes")));
                }
                sse.pending.extend_from_slice(&chunk);

                let mut start = 0usize;
                while let Some(rel) = sse.pending[start..].iter().position(|&b| b == b'\n') {
                    let end = start + rel;
                    let raw_line = &sse.pending[start..end];
                    start = end + 1;
                    let line_cow = String::from_utf8_lossy(raw_line);
                    let line = line_cow.trim_end_matches('\r');
                    if let Some(rest) = strip_sse_data_prefix(line) {
                        if sse.data_bytes.saturating_add(rest.len()) > MAX_RPC_BYTES {
                            return Err(McpError::Protocol(format!("SSE event exceeded {MAX_RPC_BYTES} bytes")));
                        }
                        sse.data_bytes += rest.len();
                        sse.data_lines.push(rest.to_string());
                    } else if line.is_empty() && !sse.data_lines.is_empty() {
                        let joined = sse.data_lines.join("\n");
                        sse.data_lines.clear();
                        sse.data_bytes = 0;
                        self.take(&joined);
                    }
                }
                if start > 0 {
                    sse.pending.drain(..start);
                }

                if let Some(msg) = self.inbox.pop_front() {
                    self.active_sse = Some(sse);
                    return Ok(msg);
                }
            }

            if let Some(msg) = self.inbox.pop_front() {
                return Ok(msg);
            }
        }

        self.receive()
    }

    pub(crate) fn finish_request(&mut self) {
        self.active_sse = None;
    }

    fn take(&mut self, text: &str) {
        let Ok(parsed) = serde_json::from_str::<Value>(text) else {
            return;
        };
        match parsed {
            Value::Array(arr) => {
                for item in arr {
                    if item.is_object() {
                        self.inbox.push_back(item);
                    }
                }
            }
            Value::Object(_) => self.inbox.push_back(parsed),
            _ => {}
        }
    }

    pub fn receive(&mut self) -> Result<Value> {
        self.inbox
            .pop_front()
            .ok_or_else(|| McpError::Protocol("the server's answer did not hold the reply that was asked for".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_data_prefix_strips_at_most_one_leading_space() {
        assert_eq!(strip_sse_data_prefix("data: hello"), Some("hello"));
        assert_eq!(strip_sse_data_prefix("data:  hello"), Some(" hello"));
        assert_eq!(strip_sse_data_prefix("data:hello"), Some("hello"));
        assert_eq!(strip_sse_data_prefix("data:"), Some(""));
        assert_eq!(strip_sse_data_prefix("data: "), Some(""));
        assert_eq!(strip_sse_data_prefix("data:\thello"), Some("\thello"));
        assert_eq!(strip_sse_data_prefix("event: message"), None);
    }

    #[tokio::test]
    async fn sse_eof_exceeding_max_rpc_bytes_returns_protocol_error() {
        let spec = ServerSpec {
            url: Some("http://127.0.0.1:1/mcp".into()),
            ..Default::default()
        };
        let mut transport = HttpTransport::new(&spec, 5.0).unwrap();
        let stream = futures_util::stream::empty::<std::result::Result<bytes::Bytes, reqwest::Error>>();
        transport.active_sse = Some(ActiveSse {
            stream: Box::pin(stream),
            pending: b"data: 1234567890".to_vec(),
            data_lines: vec!["{\"a\":".into()],
            data_bytes: MAX_RPC_BYTES - 5,
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let err = transport.receive_until(deadline).await.unwrap_err();
        assert!(
            matches!(err, McpError::Protocol(ref msg) if msg.contains("SSE event exceeded")),
            "expected SSE event exceeded Protocol error, got {err:?}"
        );
    }

    #[test]
    fn http_transport_new_validates_static_headers_upfront() {
        let mut bad_headers = std::collections::BTreeMap::new();
        bad_headers.insert("Bad Header Name".into(), "value".into());
        let spec = ServerSpec {
            url: Some("http://127.0.0.1:1/mcp".into()),
            headers: bad_headers,
            ..Default::default()
        };
        let err = HttpTransport::new(&spec, 5.0)
            .err()
            .expect("invalid header name must fail");
        assert!(matches!(err, McpError::Config(_)), "got {err:?}");
    }

    #[tokio::test]
    async fn sse_cursor_parses_multiple_events_and_split_chunks() {
        let spec = ServerSpec {
            url: Some("http://127.0.0.1:1/mcp".into()),
            ..Default::default()
        };
        let mut transport = HttpTransport::new(&spec, 5.0).unwrap();
        let chunks: Vec<std::result::Result<bytes::Bytes, reqwest::Error>> = vec![
            Ok(bytes::Bytes::from_static(
                b"event: message\r\ndata: {\"id\":1}\r\n\r\ndata: {\"id\":",
            )),
            Ok(bytes::Bytes::from_static(b"2}\n\n")),
        ];
        transport.active_sse = Some(ActiveSse {
            stream: Box::pin(futures_util::stream::iter(chunks)),
            pending: Vec::new(),
            data_lines: Vec::new(),
            data_bytes: 0,
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let first = transport.receive_until(deadline).await.unwrap();
        let second = transport.receive_until(deadline).await.unwrap();
        assert_eq!(first["id"], serde_json::json!(1));
        assert_eq!(second["id"], serde_json::json!(2));
    }

    #[tokio::test]
    async fn read_bounded_line_handles_normal_toolong_and_eof() {
        let data = b"hello\n0123456789abcdef\nnext\n";
        let mut reader = BufReader::new(&data[..]);
        assert_eq!(
            read_bounded_line(&mut reader, 8).await.unwrap(),
            BoundedLine::Line(b"hello\n".to_vec())
        );
        assert_eq!(
            read_bounded_line(&mut reader, 8).await.unwrap(),
            BoundedLine::TooLong(b"01234567".to_vec())
        );
        assert_eq!(
            read_bounded_line(&mut reader, 8).await.unwrap(),
            BoundedLine::Line(b"next\n".to_vec())
        );
        assert_eq!(read_bounded_line(&mut reader, 8).await.unwrap(), BoundedLine::Eof);
    }

    #[tokio::test]
    async fn stdio_send_until_times_out_on_stalled_stdin_and_marks_broken() {
        let spec = ServerSpec {
            command: Some("python3".into()),
            args: vec!["-u".into(), "-c".into(), "import time; time.sleep(60)".into()],
            ..Default::default()
        };
        let mut transport = StdioTransport::spawn(&spec).unwrap();
        // >1 MiB payload exceeds OS pipe buffer so a server that never reads stdin stalls write_all.
        let big =
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "x", "params": {"blob": "a".repeat(1024 * 1024)}});
        let started = tokio::time::Instant::now();
        let deadline = started + Duration::from_millis(250);
        let err = transport.send_until(&big, deadline).await.unwrap_err();
        assert!(
            matches!(err, McpError::Timeout(_)),
            "expected Timeout on stalled stdin, got {err:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "send_until must respect deadline, elapsed {:?}",
            started.elapsed()
        );
        assert!(
            !transport.alive(),
            "transport must be marked broken after send_until timeout"
        );
        drop(transport);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stdio_process_group_cleanup_kills_grandchildren_on_drop_and_close_timeout() {
        fn process_alive_not_zombie(pid: i32) -> bool {
            let alive = matches!(
                nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None),
                Ok(()) | Err(nix::errno::Errno::EPERM)
            );
            if !alive {
                return false;
            }
            if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                if stat.contains(") Z ") {
                    return false;
                }
            }
            true
        }

        let script = r#"python3 -u -c 'import time; time.sleep(60)' & gpid=$!; printf '{"gpid":%d}\n' "$gpid"; wait"#;
        let spec = ServerSpec {
            command: Some("sh".into()),
            args: vec!["-c".into(), script.into()],
            ..Default::default()
        };

        // 1. Drop kills both wrapper and grandchild via killpg.
        let mut t_drop = StdioTransport::spawn(&spec).unwrap();
        let leader_pid = t_drop.child_pid().unwrap() as i32;
        let msg = t_drop.receive(5.0).await.unwrap();
        let gpid = msg["gpid"].as_i64().unwrap() as i32;
        assert_eq!(
            nix::unistd::getpgid(Some(nix::unistd::Pid::from_raw(gpid))).unwrap(),
            nix::unistd::Pid::from_raw(leader_pid),
            "grandchild must inherit isolated child process group"
        );
        assert!(process_alive_not_zombie(gpid));
        drop(t_drop);

        let mut gone = false;
        for _ in 0..40 {
            if !process_alive_not_zombie(gpid) {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(gone, "Drop must kill grandchild pid {gpid}");

        // 2. close() timeout kills both wrapper and grandchild via killpg before reaping.
        let mut t_close = StdioTransport::spawn(&spec).unwrap();
        let msg2 = t_close.receive(5.0).await.unwrap();
        let gpid2 = msg2["gpid"].as_i64().unwrap() as i32;
        assert!(process_alive_not_zombie(gpid2));
        t_close.close().await;

        let mut gone2 = false;
        for _ in 0..40 {
            if !process_alive_not_zombie(gpid2) {
                gone2 = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(gone2, "close() timeout must kill grandchild pid {gpid2}");
    }
}
