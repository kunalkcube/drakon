//! Model providers: how the transcript is sent to an API and how the reply is added back to it.
//!
//! Each provider keeps the transcript in its own API's native format, so what the model edits in transcript.json is
//! what is sent. The agent loop only uses the [`Provider`] interface:
//!
//! - [`Provider::image_part`]  what an image is called in this API's transcript format
//! - [`Provider::user`]       a user message from Responses-style parts
//! - [`Provider::note`]       a harness note or status line; [`Provider::add_note`] appends one where the API allows
//! - [`Provider::tool_result`] the result of one tool call
//! - [`Provider::digest`]     (items to append, tool calls, reply text) from a normalized response
//! - [`Provider::open_calls`] call IDs that have no result yet (after an interrupt)
//! - [`Provider::pair_calls`] give every call without a result an error result in place (after a crash)
//! - [`Provider::strip_images`] / [`Provider::strip_reasoning`] recoveries after the API rejects an image or a
//!   reasoning item
//! - [`Provider::send`]       one model call; returns the normalized response or fails
//!
//! A normalized response has `output` (provider-native output), `usage` in the Responses shape
//! (`input_tokens` incl. cached, `input_tokens_details.cached_tokens` / `cache_write_tokens`, `output_tokens`),
//! `status` ("completed" or "incomplete"), `incomplete_details` and `model`.

use crate::auth::AuthStore;
pub use crate::calltrace::mark_cache_points;
use crate::imagefiles;
pub use crate::support::{json_text, now};
use crate::ProviderKind;
use base64::Engine;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, OnceLock,
};
use std::time::Duration;

pub const RESPONSES: &str = "openai-responses";
pub const ANTHROPIC: &str = "anthropic";
pub const CLAUDE_AGENT: &str = "claude-agent";

/// The provider whose transcript format *name* uses.
pub fn format_of(name: &str) -> &str {
    if name == CLAUDE_AGENT {
        ANTHROPIC
    } else {
        name
    }
}
pub const CHAT: &str = "openai-chat";

/// The stream reported a failure (`response.failed` or an `error` event) after the HTTP 200.
#[derive(Debug, Clone)]
pub struct StreamFailure {
    pub code: Option<String>,
    pub body: String,
    pub retry_after: Option<f64>,
}

impl StreamFailure {
    pub fn new(code: Option<String>, body: impl Into<String>, retry_after: Option<f64>) -> Self {
        let body = body.into();
        let retry_after = retry_after.or_else(|| retry_after_from_body(&body));
        Self {
            code,
            body,
            retry_after,
        }
    }
}

fn retry_after_from_body(body: &str) -> Option<f64> {
    let data: Value = serde_json::from_str(body).ok()?;
    let error = data.get("error").unwrap_or(&data);
    let ms = error.get("retry_after_ms")?.as_f64()?;
    Some((ms / 1000.0).max(0.0))
}

impl std::fmt::Display for StreamFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let body: String = self.body.chars().take(2000).collect();
        write!(f, "{}: {body}", self.code.as_deref().unwrap_or("error"))
    }
}

impl std::error::Error for StreamFailure {}

/// The stream ended before its final event; the request did not succeed.
#[derive(Debug, Clone)]
pub struct StreamInterrupted(pub String);

impl std::fmt::Display for StreamInterrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StreamInterrupted {}

/// The connection stayed alive on keep-alives, but no part of the reply came within the idle limit.
#[derive(Debug, Clone)]
pub struct StreamStalled(pub String);

impl std::fmt::Display for StreamStalled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StreamStalled {}

/// An API answered with an error status. The agent loop turns it into a model error and decides on retries.
#[derive(Debug, Clone)]
pub struct HTTPStatusError {
    pub status: u16,
    pub body: String,
    pub retry_after: Option<f64>,
}

impl HTTPStatusError {
    pub fn new(status: u16, body: impl Into<String>, retry_after: Option<f64>) -> Self {
        Self {
            status,
            body: body.into(),
            retry_after,
        }
    }
}

impl std::fmt::Display for HTTPStatusError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HTTP {}", self.status)
    }
}

impl std::error::Error for HTTPStatusError {}

/// What a 3xx answer means: the configured address is not the API endpoint, and requests (with their headers)
/// must not be forwarded anywhere else.
pub const REDIRECT_ERROR: &str = "The API returned a redirect. Configure the final API address instead.";

/// The HTTP error for a reply: redirects keep their status and carry our own message instead of the service's.
pub fn reply_error(reply: &HttpReply) -> HTTPStatusError {
    if (300..400).contains(&reply.status) {
        HTTPStatusError::new(reply.status, REDIRECT_ERROR, None)
    } else {
        HTTPStatusError::new(reply.status, reply.body.clone(), retry_after(Some(&reply.headers)))
    }
}

/// Everything a provider call can fail with; the agent classifies these.
#[derive(Debug, Clone)]
pub enum ProviderError {
    Status(HTTPStatusError),
    Failure(StreamFailure),
    Interrupted(StreamInterrupted),
    Stalled(StreamStalled),
    Cancelled,
    /// A transport problem: connection refused, reset, timeout, TLS.
    Network(String),
    /// Anything else (bad JSON, a missing key, an unsupported setting).
    Other(String),
}

impl ProviderError {
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Status(e) => Some(e.status),
            _ => None,
        }
    }
}

impl std::fmt::Display for ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Status(e) => write!(f, "{e}"),
            Self::Failure(e) => write!(f, "{e}"),
            Self::Interrupted(e) => write!(f, "{e}"),
            Self::Stalled(e) => write!(f, "{e}"),
            Self::Cancelled => f.write_str("cancelled"),
            Self::Network(e) => f.write_str(e),
            Self::Other(e) => f.write_str(e),
        }
    }
}

impl std::error::Error for ProviderError {}

impl From<HTTPStatusError> for ProviderError {
    fn from(err: HTTPStatusError) -> Self {
        Self::Status(err)
    }
}

impl From<StreamFailure> for ProviderError {
    fn from(err: StreamFailure) -> Self {
        Self::Failure(err)
    }
}

impl From<StreamInterrupted> for ProviderError {
    fn from(err: StreamInterrupted) -> Self {
        Self::Interrupted(err)
    }
}

impl From<StreamStalled> for ProviderError {
    fn from(err: StreamStalled) -> Self {
        Self::Stalled(err)
    }
}

impl From<crate::RuntimeError> for ProviderError {
    fn from(err: crate::RuntimeError) -> Self {
        match err {
            crate::RuntimeError::Cancelled => Self::Cancelled,
            crate::RuntimeError::Io(e) => Self::Network(e.to_string()),
            crate::RuntimeError::Json(e) => Self::Other(format!("invalid JSON: {e}")),
            other => Self::Other(other.to_string()),
        }
    }
}

/// One SSE `(event, data)` pair.
pub type SseEvent = (Option<String>, String);

/// Incremental byte-buffered SSE parser that handles lines and multi-byte UTF-8 split across chunks.
#[derive(Debug, Default)]
pub struct SseParser {
    buf: Vec<u8>,
    scan_from: usize,
    event: Option<String>,
    data: Vec<String>,
}

impl SseParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed raw bytes and emit any completed `(event, data)` pairs.
    pub fn push_bytes(&mut self, bytes: &[u8], out: &mut impl FnMut(SseEvent)) {
        self.buf.extend_from_slice(bytes);
        let mut start = 0usize;
        let mut search = self.scan_from;
        while let Some(rel) = self.buf[search..].iter().position(|&b| b == b'\n') {
            let end = search + rel;
            let line_bytes = if end > start && self.buf[end - 1] == b'\r' {
                &self.buf[start..end - 1]
            } else {
                &self.buf[start..end]
            };
            let line = String::from_utf8_lossy(line_bytes).into_owned();
            self.process_line(&line, out);
            start = end + 1;
            search = start;
        }
        if start > 0 {
            self.buf.drain(..start);
        }
        self.scan_from = self.buf.len();
    }

    /// Flush any trailing unterminated line and pending event at EOF.
    pub fn finish(mut self, out: &mut impl FnMut(SseEvent)) {
        if !self.buf.is_empty() {
            let end = if self.buf.last() == Some(&b'\r') {
                self.buf.len() - 1
            } else {
                self.buf.len()
            };
            let line = String::from_utf8_lossy(&self.buf[..end]).into_owned();
            self.buf.clear();
            self.scan_from = 0;
            self.process_line(&line, out);
        }
        if !self.data.is_empty() {
            out((self.event.take(), self.data.join("\n")));
            self.data.clear();
        }
    }

    fn process_line(&mut self, line: &str, out: &mut impl FnMut(SseEvent)) {
        if line.is_empty() {
            if !self.data.is_empty() {
                out((self.event.take(), self.data.join("\n")));
            }
            self.event = None;
            self.data.clear();
            return;
        }
        if line.starts_with(':') {
            return;
        }
        let (field, value) = match line.split_once(':') {
            Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
            None => (line, ""),
        };
        match field {
            "event" => self.event = Some(value.to_string()),
            "data" => self.data.push(value.to_string()),
            _ => {}
        }
    }
}

/// (event, data) pairs from a server-sent-events byte stream.
pub fn iter_sse(chunks: impl IntoIterator<Item = Vec<u8>>) -> Vec<SseEvent> {
    let mut out = Vec::new();
    let mut parser = SseParser::new();
    for raw in chunks {
        parser.push_bytes(&raw, &mut |ev| out.push(ev));
    }
    parser.finish(&mut |ev| out.push(ev));
    out
}

/// Resolve an SSE event's logical kind, preferring the JSON payload's `type` field over the SSE `event:` header
/// (and ignoring the generic SSE default `event: message`).
pub(crate) fn sse_event_kind<'a>(event_name: Option<&'a str>, val: &'a Value) -> &'a str {
    val.get("type")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| event_name.filter(|s| !s.is_empty() && *s != "message"))
        .unwrap_or("")
}

/// Parse raw SSE `(event, data)` pairs into JSON `(event, Value)` pairs, stopping at `[DONE]`.
pub(crate) fn parse_sse_events(events: &[SseEvent]) -> Vec<(Option<String>, Value)> {
    let mut out = Vec::with_capacity(events.len());
    for (event, data) in events {
        let trimmed = data.trim();
        if trimmed == "[DONE]" {
            out.push((None, Value::String("[DONE]".into())));
            break;
        }
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(d) = serde_json::from_str::<Value>(data) {
            out.push((event.clone(), d));
        }
    }
    out
}

/// A streamed Responses API reply, put together event by event so that no event has to be kept.
#[derive(Default)]
pub(crate) struct ResponseStream {
    items: Vec<(i64, Value)>,
    /// Set by the event that ends the reply; nothing after it counts.
    outcome: Option<Result<Value, ProviderError>>,
}

impl ResponseStream {
    pub(crate) fn push(&mut self, kind: &str, d: &Value) {
        if self.outcome.is_some() {
            return;
        }
        match kind {
            "response.output_item.done" => {
                if let Some(item) = d.get("item").filter(|i| i.is_object()) {
                    let index = d
                        .get("output_index")
                        .and_then(Value::as_i64)
                        .unwrap_or(self.items.len() as i64);
                    self.items.push((index, item.clone()));
                }
            }
            "response.completed" | "response.incomplete" => {
                let mut final_obj = match d.get("response") {
                    Some(Value::Object(obj)) => obj.clone(),
                    _ => Map::new(),
                };
                if !self.items.is_empty() {
                    let mut items = std::mem::take(&mut self.items);
                    items.sort_by_key(|(index, _)| *index);
                    final_obj.insert(
                        "output".into(),
                        Value::Array(items.into_iter().map(|(_, item)| item).collect()),
                    );
                }
                self.outcome = Some(Ok(Value::Object(final_obj)));
            }
            "response.failed" => {
                let err = d
                    .get("response")
                    .and_then(|r| r.get("error"))
                    .cloned()
                    .unwrap_or(Value::Null);
                let code = err.get("code").and_then(Value::as_str).map(str::to_string);
                self.outcome = Some(Err(
                    StreamFailure::new(code, json_text(&json!({"error": err})), None).into()
                ));
            }
            "error" => {
                let code = d.get("code").and_then(Value::as_str).map(str::to_string).or_else(|| {
                    d.get("error")
                        .and_then(|e| e.get("code"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                });
                self.outcome = Some(Err(StreamFailure::new(code, json_text(d), None).into()));
            }
            _ => {}
        }
    }

    pub(crate) fn finish(self) -> Result<Value, ProviderError> {
        self.outcome
            .unwrap_or_else(|| Err(StreamInterrupted("the stream ended before response.completed".into()).into()))
    }
}

/// Assemble a streamed Responses API call into the response object a non-streamed call returns.
///
/// Output items come from `response.output_item.done` (complete items, including encrypted reasoning); the final
/// `response.completed` (or `response.incomplete`) supplies status and usage. Anything else is a failure.
pub fn read_stream(events: &[SseEvent], mut listener: impl FnMut(&str, &Value)) -> Result<Value, ProviderError> {
    let mut reply = ResponseStream::default();
    for (event, d) in &parse_sse_events(events) {
        let kind = sse_event_kind(event.as_deref(), d);
        listener(kind, d);
        reply.push(kind, d);
        if reply.outcome.is_some() {
            break;
        }
    }
    reply.finish()
}

/// A non-streamed reply that came with HTTP 200.
///
/// Some services (gateways, compatible APIs) report failures in a 200 body, or a connection cut short leaves a body
/// that parses but is not a finished response: an "error" body is a [`StreamFailure`], anything *complete* does not
/// accept a [`StreamInterrupted`], so the call is retried rather than a partial reply kept in the transcript.
pub fn check_json_reply(data: Value, complete: impl Fn(&Value) -> bool) -> Result<Value, ProviderError> {
    let Some(obj) = data.as_object() else {
        return Err(StreamInterrupted(format!(
            "the API returned {} instead of a response object",
            json_kind(&data)
        ))
        .into());
    };
    if let Some(error) = obj.get("error").filter(|e| truthy(e)) {
        let err = if error.is_object() {
            error.clone()
        } else {
            json!({"message": error.as_str().unwrap_or_default()})
        };
        let code = err
            .get("code")
            .or_else(|| err.get("type"))
            .and_then(Value::as_str)
            .map(str::to_string);
        return Err(StreamFailure::new(code, json_text(&json!({"error": err})), None).into());
    }
    if !complete(&data) {
        let text = json_text(&data);
        return Err(StreamInterrupted(format!(
            "the API returned an unfinished response: {}",
            text.chars().take(500).collect::<String>()
        ))
        .into());
    }
    Ok(data)
}

fn json_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// Truthiness of a JSON value.
pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::String(s) => !s.is_empty(),
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Parse a `Retry-After` header: seconds, or an HTTP date.
pub fn retry_after(headers: Option<&BTreeMap<String, String>>) -> Option<f64> {
    let headers = headers?;
    let raw = headers.get("retry-after").or_else(|| headers.get("Retry-After"))?;
    if let Ok(seconds) = raw.trim().parse::<f64>() {
        return if seconds.is_finite() {
            Some(seconds.max(0.0))
        } else {
            None
        };
    }
    let date = chrono::DateTime::parse_from_rfc2822(raw.trim()).ok()?;
    let seconds = date.timestamp() as f64 - now();
    Some(seconds.max(0.0))
}

/// Seconds a stream may be silent before it is treated as dead, from `stream_idle_timeout_ms`.
pub fn response_timeout(cfg: &Map<String, Value>) -> f64 {
    let value = cfg
        .get("stream_idle_timeout_ms")
        .and_then(Value::as_f64)
        .unwrap_or(300000.0);
    (value / 1000.0).max(0.001)
}

/// A model can be quiet for minutes while the service shows it is alive, so a connection with keep-alives gets
/// several times the silent one's limit.
pub const KEEPALIVE_GRACE: f64 = 4.0;

/// Seconds a stream may carry keep-alives without any part of the reply.
pub fn stall_timeout(cfg: &Map<String, Value>) -> f64 {
    response_timeout(cfg) * KEEPALIVE_GRACE
}

/// `(media type, base64 data)` from a data: URL.
pub fn data_url(url: &str) -> Option<(&str, &str)> {
    if !url.starts_with("data:") {
        return None;
    }
    let (head, data) = url[5..].split_once(";base64,")?;
    Some((head, data))
}

/// The text of a content value: a string, or the text blocks of a part list.
pub fn text_of(parts: Option<&Value>) -> String {
    match parts {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .filter(|p| matches!(p.get("type").and_then(Value::as_str), Some("text" | "output_text")))
            .map(|p| p.get("text").and_then(Value::as_str).unwrap_or(""))
            .collect(),
        _ => String::new(),
    }
}

/// The text of a content value including input text blocks (for prompts and summaries).
pub fn plain(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .filter(|p| {
                matches!(
                    p.get("type").and_then(Value::as_str),
                    Some("text" | "input_text" | "output_text")
                )
            })
            .map(|p| p.get("text").and_then(Value::as_str).unwrap_or(""))
            .collect(),
        _ => String::new(),
    }
}

pub const IMAGE_REMOVED: &str =
    "[harness] an attached image was removed because the API rejected it as invalid image data]";

/// A tool call the model made, as the agent runs it.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ToolCall {
    pub call_id: Option<String>,
    pub name: Option<String>,
    pub arguments: String,
    /// Why the call cannot run, when the response was cut off before it was complete.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invalid: Option<String>,
}

/// What the agent appends to the transcript and the calls it runs.
pub type Digest = (Vec<Value>, Vec<ToolCall>, String);

/// The state a provider call reads and writes on the agent.
///
/// `Send` keeps a provider future movable between threads (the agent's run loop is spawnable), which is why `&mut
/// dyn AgentHost` can be held across an await inside a `Send` future.
pub trait AgentHost: crate::imagefiles::ImageHost + Send {
    fn cfg(&self) -> &Map<String, Value>;
    fn prompt(&self) -> &str;
    fn tools(&self) -> Vec<Value>;
    fn session_id(&self) -> String;
    /// Called with the request exactly as it is about to go out.
    fn sending(&self, body: &Map<String, Value>, key: &str, cache_points: Option<&[usize]>);
    /// A streamed event for the display.
    fn on_stream(&self, kind: &str, data: &Value);
    /// Tell the person something about the model call; the model does not see it.
    fn notice(&self, _text: &str) {}
    /// Count one response into the session's counters.
    fn account(&mut self, response: &Value);
    /// Counts of the last requests' message lists (Claude cache points).
    fn request_ends(&self) -> Vec<usize>;
    fn set_request_ends(&mut self, ends: Vec<usize>);
    /// Append *text* to the last transcript item's string content (a merged system note).
    fn append_to_last_note(&mut self, text: &str);
    /// Append a note item to the transcript.
    fn push_note_item(&mut self, item: Value);
    /// Whether the turn has been cancelled.
    fn is_cancelled(&self) -> bool;
    /// The exact request of the last cacheable call (the Anthropic prompt-cache keepalive resends it).
    fn last_wire(&self) -> Option<Value> {
        None
    }
    /// Remember the exact request, or forget it (None).
    fn set_last_wire(&self, _wire: Option<Value>) {}
    /// Remember the prompt tokens of the last call.
    fn set_last_cache_tokens(&self, _tokens: i64) {}
    /// An async cancellation signal woken immediately when the turn is cancelled.
    fn cancel_signal(&self) -> Option<CancelSignal> {
        None
    }
}

/// Cooperative cancellation signal woken immediately when a turn is cancelled.
#[derive(Debug, Clone)]
pub struct CancelSignal {
    pub flag: Arc<AtomicBool>,
    pub notify: Arc<tokio::sync::Notify>,
}

impl CancelSignal {
    pub fn new(flag: Arc<AtomicBool>, notify: Arc<tokio::sync::Notify>) -> Self {
        Self { flag, notify }
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    pub async fn cancelled(&self) {
        loop {
            let notified = self.notify.notified();
            if self.is_cancelled() {
                return;
            }
            notified.await;
            if self.is_cancelled() {
                return;
            }
        }
    }
}

/// The interface every provider implements.
pub trait Provider: Send + Sync {
    fn name(&self) -> &'static str;
    /// The provider's own service address.
    fn api_base(&self) -> &str;
    /// The environment variable that holds this provider's own key.
    fn api_key_env(&self) -> &str;
    /// What an image is called in this API's transcript format (fills `{image_part}` in the prompt).
    fn image_part(&self) -> &'static str;
    fn user(&self, parts: Vec<Value>) -> Value;
    fn note(&self, text: &str) -> Value;
    fn add_note(&self, agent: &mut dyn AgentHost, text: &str);
    fn tool_result(&self, call_id: Option<&str>, output: &str) -> Value;
    fn digest(&self, response: &Value, keep_reasoning: bool) -> Digest;
    fn open_calls(&self, items: &[Value]) -> Vec<String>;
    /// Give every call without a result an error result in place; returns how many were added.
    fn pair_calls(&self, items: &mut Vec<Value>, text: &str) -> usize;
    /// Replace rejected images in place; returns how many were removed.
    fn strip_images(&self, items: &mut Vec<Value>) -> usize;
    /// Remove rejected reasoning in place; returns how many were removed.
    fn strip_reasoning(&self, items: &mut Vec<Value>) -> usize;
    /// One model call; returns the normalized response or fails. The future borrows the agent, not the provider
    /// (a provider is shared while a call runs). In the implementation pin the agent for the whole call:
    /// `let agent: &mut (dyn AgentHost + '_) = agent;`.
    fn send<'a>(
        &'a self,
        agent: &'a mut dyn AgentHost,
        token: Option<&str>,
        kind: &str,
    ) -> PinFuture<'a, Result<Value, ProviderError>>;

    /// A zero-output call that only refreshes the prompt cache (Anthropic).
    fn keepalive<'a>(
        &'a self,
        _agent: &'a mut dyn AgentHost,
        _token: &str,
        _wire: &Value,
    ) -> PinFuture<'a, Result<Value, ProviderError>> {
        Box::pin(async { Err(ProviderError::Other("this provider has no prompt cache".into())) })
    }
}

/// A boxed future, so [`Provider`] can stay object safe.
pub type PinFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

/// The provider for a kind, by name.
pub fn get(kind: ProviderKind) -> Box<dyn Provider> {
    match kind {
        ProviderKind::Responses => Box::new(Responses::default()),
        ProviderKind::Chat => Box::new(Chat::default()),
        ProviderKind::Anthropic => Box::new(Anthropic::default()),
        ProviderKind::ClaudeAgent => Box::new(ClaudeAgent::default()),
    }
}

/// Resolve a provider by its config name (`None` is the default, `openai-responses`).
pub fn get_named(name: Option<&str>) -> Result<Box<dyn Provider>, String> {
    let kind = match name {
        None => ProviderKind::Responses,
        Some(name) => ProviderKind::parse(name).ok_or_else(|| {
            format!("unknown provider {name:?}; choose one of openai-responses, openai-chat, anthropic, claude-agent")
        })?,
    };
    Ok(get(kind))
}

/// The variable that holds the API key of a session with this config.
///
/// One the config names is used as named. The provider's own (`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`) stands in only
/// at the provider's own address: that key is that service's, and an address set for another service must name the
/// key it is to be sent.
pub fn key_env(cfg: &Map<String, Value>, provider: &dyn Provider) -> Option<String> {
    if let Some(named) = cfg.get("api_key_env").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        return Some(named.to_string());
    }
    let own = provider.api_base().trim_end_matches('/');
    let configured = cfg
        .get("api_base")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(own);
    if !own.is_empty() && configured.trim_end_matches('/') == own {
        Some(provider.api_key_env().to_string())
    } else {
        None
    }
}

/// The key named *env_name*: from the environment, else the one saved under that name with `drakon login
/// <provider>` (auth.json).
pub fn api_key(env_name: Option<&str>) -> Option<String> {
    // A value of nothing but spaces is no key: it must not win over another way to sign in.
    selected_key(env_name).filter(|key| !key.is_empty())
}

/// The trimmed value of a setting that holds something, even if only spaces.
fn selected_key(env_name: Option<&str>) -> Option<String> {
    let name = env_name?;
    let value = std::env::var(name)
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| AuthStore::default().api_keys().get(name).cloned())?;
    Some(value.trim().to_string())
}

/// The key a request is about to send: validate only the selected key, not unrelated settings checked while
/// choosing a sign-in. HTTP header errors can include the entire value, so reject it before handing it to the
/// transport and name only the setting.
pub fn request_key(env_name: Option<&str>) -> Result<Option<String>, crate::auth::NeedLogin> {
    let key = selected_key(env_name);
    if let Some(key) = &key {
        if key.is_empty() || !key.chars().all(|c| (0x20..=0x7e).contains(&(c as u32))) {
            return Err(crate::auth::NeedLogin(format!(
                "Invalid API key for {}; check the value for unexpected characters.",
                env_name.unwrap_or_default()
            )));
        }
    }
    Ok(key)
}

/// The name a request carries for *model*. *accounts* (config "accounts") maps a gateway prefix to one account
/// behind it; LiteLLM names that deployment `<prefix without its dash>/<model>@<account>`:
/// `{"gw-": "team-a"}` sends `gw-gpt-6-astra` as `gw/gpt-6-astra@team-a`. Everything else (display, context window)
/// keeps the configured name; a model under no listed prefix goes as it is.
pub fn deployment(model: &str, accounts: Option<&Value>) -> String {
    if let Some(Value::Object(accounts)) = accounts {
        for (prefix, account) in accounts {
            let Some(account) = account.as_str() else { continue };
            if !prefix.is_empty()
                && !account.is_empty()
                && model.starts_with(prefix.as_str())
                && model.len() > prefix.len()
            {
                return format!(
                    "{}/{}@{}",
                    prefix.trim_end_matches('-'),
                    &model[prefix.len()..],
                    account
                );
            }
        }
    }
    model.to_string()
}

/// The Anthropic model name inside a gateway's (`my-gateway-claude-opus-5-5` -> `claude-opus-5-5`).
pub fn claude_name(model: &str) -> String {
    match model.find("claude-") {
        Some(i) => model[i..].to_string(),
        None => model.to_string(),
    }
}

/// Models that take mid-conversation system messages; the others get harness notes as user text.
pub const SYSTEM_MESSAGES: &[&str] = &[
    "claude-opus-5-5",
    "claude-opus-5",
    "claude-opus-4-8",
    "claude-sonnet-5-5",
    "claude-haiku-5-5",
    "claude-fable-5-2",
    "claude-fable-5-1",
    "claude-fable-5",
    "claude-mythos",
];

/// Whether a Claude model accepts a mid-conversation system message.
pub fn takes_system(model: &str) -> bool {
    let name = claude_name(model).to_lowercase();
    if SYSTEM_MESSAGES.iter().any(|m| name.starts_with(m)) {
        return true;
    }
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"^claude-(?:opus|sonnet|haiku|fable)-(?:[6-9]|\d{2,})").expect("valid regex"))
        .is_match(&name)
}

/// Older Claude models without adaptive thinking.
pub const NO_ADAPTIVE_THINKING: &[&str] = &[
    "claude-haiku-4-5",
    "claude-sonnet-4-5",
    "claude-opus-4-5",
    "claude-opus-4-1",
    "claude-opus-4-0",
    "claude-sonnet-4-0",
    "claude-3",
];

/// The `max_tokens` of an Anthropic request when the config sets none: the model's maximum.
pub const MAX_TOKENS: i64 = 128000;

/// The API's limit of prompt-cache breakpoints per request, the top-level automatic one included.
pub const CACHE_BREAKPOINTS: usize = 4;

// ---- the HTTP transport ------------------------------------------------------------------------------------------ //

/// A finished HTTP exchange.
#[derive(Debug, Clone)]
pub struct HttpReply {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: String,
    /// The parsed SSE `(event_name, json_value)` events the listener was not given: only the closing `[DONE]`, or all
    /// of them when the request had no listener. Keeping a long reply's events takes many times its text in memory.
    pub events: Option<Vec<(Option<String>, Value)>>,
}

/// Receives each SSE event as it arrives; used for stall detection and the display.
pub type SseListener<'a> = &'a mut (dyn FnMut(&str, &Value) + Send);

/// One HTTP POST, as the providers need it: a status, headers and a body to read either as JSON or as SSE.
pub struct HttpRequest<'a> {
    pub url: &'a str,
    pub headers: BTreeMap<String, String>,
    pub body: String,
    /// Seconds without data before the connection is given up.
    pub timeout: Duration,
    /// Maximum seconds an SSE stream may emit only keep-alive comments with no reply event.
    /// Defaults to `timeout * KEEPALIVE_GRACE` when `None`.
    pub stall_timeout: Option<Duration>,
    /// Whether the body is read as SSE when the service says it is.
    pub stream: bool,
    /// Receives each SSE event as it arrives; used for stall detection and the display.
    pub listener: Option<SseListener<'a>>,
}

/// Upper bound on a single HTTP response body (64 MiB) to avoid unbounded memory growth.
pub const MAX_HTTP_BODY_BYTES: usize = 64 * 1024 * 1024;

/// The client a provider calls through. Tests swap in a fake that speaks scripted replies.
pub trait HttpTransport: Send + Sync {
    /// POST a JSON body; returns the reply (the status tells success from an error).
    fn post<'a>(
        &'a self,
        request: HttpRequest<'a>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<HttpReply, ProviderError>> + Send + 'a>>;

    /// POST with an optional cooperative cancellation signal.
    fn post_cancelable<'a>(
        &'a self,
        request: HttpRequest<'a>,
        _cancel: Option<CancelSignal>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<HttpReply, ProviderError>> + Send + 'a>> {
        self.post(request)
    }
}

/// The real transport over reqwest, honoring the proxy environment (including NO_PROXY) while bypassing proxies
/// for loopback hosts, reusing connection pools, and streaming response chunks with a per-chunk idle timeout.
#[derive(Debug, Default, Clone)]
pub struct ReqwestTransport;

impl ReqwestTransport {
    /// Shared reqwest client with proxy disabled (used for loopback targets and direct requests).
    pub fn client() -> reqwest::Client {
        Self::loopback_client().clone()
    }

    fn normal_client() -> &'static reqwest::Client {
        static NORMAL: OnceLock<reqwest::Client> = OnceLock::new();
        NORMAL.get_or_init(|| Self::build(reqwest::Client::builder()))
    }

    pub(crate) fn loopback_client() -> &'static reqwest::Client {
        static LOOPBACK: OnceLock<reqwest::Client> = OnceLock::new();
        LOOPBACK.get_or_init(|| Self::build(reqwest::Client::builder().no_proxy()))
    }

    fn build(client: reqwest::ClientBuilder) -> reqwest::Client {
        client
            .user_agent(crate::auth::user_agent())
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default()
    }

    /// The client for `url`: through the proxy the environment names, unless it is on this machine.
    pub fn client_for(url: &str) -> &'static reqwest::Client {
        let is_loopback = url::Url::parse(url)
            .ok()
            .and_then(|u| u.host_str().map(loopback))
            .unwrap_or(false);
        if is_loopback {
            Self::loopback_client()
        } else {
            Self::normal_client()
        }
    }
}

/// Whether *host* is on this machine, and so never goes through a proxy.
pub fn loopback(host: &str) -> bool {
    let h = host.trim();
    h.eq_ignore_ascii_case("localhost")
        || matches!(h, "127.0.0.1" | "::1" | "[::1]" | "0.0.0.0")
        || h.starts_with("127.")
}

pub(crate) fn is_sse_headers(headers: &BTreeMap<String, String>) -> bool {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        .map(|(_, v)| v.to_lowercase().contains("event-stream"))
        .unwrap_or(false)
}

pub(crate) fn is_json_headers(headers: &BTreeMap<String, String>) -> bool {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        .map(|(_, v)| v.to_lowercase().contains("json"))
        .unwrap_or(false)
}

/// Hand one SSE event to the listener, or keep it when there is none. Returns whether it was part of a reply.
fn handle_sse_event(
    listener: &mut Option<SseListener<'_>>,
    kept: &mut Vec<(Option<String>, Value)>,
    done: &mut bool,
    ev: SseEvent,
) -> bool {
    let (event_name, data) = ev;
    if *done {
        return false;
    }
    let trimmed = data.trim();
    if trimmed == "[DONE]" {
        *done = true;
        kept.push((None, Value::String("[DONE]".into())));
        return true;
    }
    if trimmed.is_empty() {
        return false;
    }
    let Ok(val) = serde_json::from_str::<Value>(&data) else {
        return false;
    };
    match listener.as_deref_mut() {
        Some(cb) => cb(sse_event_kind(event_name.as_deref(), &val), &val),
        None => kept.push((event_name, val)),
    }
    true
}

impl HttpTransport for ReqwestTransport {
    fn post<'a>(
        &'a self,
        request: HttpRequest<'a>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<HttpReply, ProviderError>> + Send + 'a>> {
        Box::pin(async move { Self::post_inner(request, None).await })
    }

    fn post_cancelable<'a>(
        &'a self,
        request: HttpRequest<'a>,
        cancel: Option<CancelSignal>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<HttpReply, ProviderError>> + Send + 'a>> {
        Box::pin(async move { Self::post_inner(request, cancel).await })
    }
}

impl ReqwestTransport {
    async fn post_inner(
        mut request: HttpRequest<'_>,
        cancel: Option<CancelSignal>,
    ) -> Result<HttpReply, ProviderError> {
        if cancel.as_ref().is_some_and(CancelSignal::is_cancelled) {
            return Err(ProviderError::Cancelled);
        }
        let client = Self::client_for(request.url);
        let mut req = client.post(request.url).body(request.body);
        for (name, value) in &request.headers {
            req = req.header(name, value);
        }
        let send_fut = tokio::time::timeout(request.timeout, req.send());
        let mut resp = match &cancel {
            Some(sig) => tokio::select! {
                biased;
                _ = sig.cancelled() => return Err(ProviderError::Cancelled),
                res = send_fut => match res {
                    Ok(Ok(r)) => r,
                    Ok(Err(e)) => return Err(network_error(e)),
                    Err(_) => return Err(ProviderError::Network("the service did not answer in time".into())),
                }
            },
            None => match send_fut.await {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => return Err(network_error(e)),
                Err(_) => return Err(ProviderError::Network("the service did not answer in time".into())),
            },
        };
        let status = resp.status().as_u16();
        let mut headers = BTreeMap::new();
        for (name, value) in resp.headers() {
            headers.insert(name.to_string(), value.to_str().unwrap_or_default().to_string());
        }
        let explicit_sse = request.stream && (200..300).contains(&status) && is_sse_headers(&headers);
        let is_sse = explicit_sse || (request.stream && (200..300).contains(&status) && !is_json_headers(&headers));
        let stall_limit = request
            .stall_timeout
            .unwrap_or_else(|| request.timeout.mul_f64(KEEPALIVE_GRACE));
        let mut raw_body: Vec<u8> = Vec::new();
        let mut total_bytes: usize = 0;
        let mut sse_parser = SseParser::new();
        let mut kept_events: Vec<(Option<String>, Value)> = Vec::new();
        let mut is_reply = false;
        let mut sse_done = false;
        let mut received_any = false;
        let mut last_event_at = tokio::time::Instant::now();
        loop {
            if cancel.as_ref().is_some_and(CancelSignal::is_cancelled) {
                return Err(ProviderError::Cancelled);
            }
            let wait = if is_sse {
                let remaining = stall_limit.saturating_sub(last_event_at.elapsed());
                if remaining.is_zero() {
                    return Err(ProviderError::Stalled(StreamStalled(format!(
                        "the service sent no reply data for {}s",
                        stall_limit.as_secs()
                    ))));
                }
                request.timeout.min(remaining)
            } else {
                request.timeout
            };
            let chunk_fut = tokio::time::timeout(wait, resp.chunk());
            let next = match &cancel {
                Some(sig) => tokio::select! {
                    biased;
                    _ = sig.cancelled() => return Err(ProviderError::Cancelled),
                    res = chunk_fut => res,
                },
                None => chunk_fut.await,
            };
            match next {
                Ok(Ok(Some(chunk))) => {
                    total_bytes = total_bytes.saturating_add(chunk.len());
                    if total_bytes > MAX_HTTP_BODY_BYTES {
                        return Err(ProviderError::Other(format!(
                            "response body exceeded maximum size of {MAX_HTTP_BODY_BYTES} bytes"
                        )));
                    }
                    received_any = true;
                    if !explicit_sse {
                        raw_body.extend_from_slice(&chunk);
                    }
                    if is_sse {
                        let mut got_event = false;
                        sse_parser.push_bytes(&chunk, &mut |ev| {
                            got_event = true;
                            is_reply |= handle_sse_event(&mut request.listener, &mut kept_events, &mut sse_done, ev);
                        });
                        if got_event {
                            last_event_at = tokio::time::Instant::now();
                        } else if last_event_at.elapsed() >= stall_limit {
                            return Err(ProviderError::Stalled(StreamStalled(format!(
                                "the service sent no reply data for {}s",
                                stall_limit.as_secs()
                            ))));
                        }
                    }
                }
                Ok(Ok(None)) => break,
                Ok(Err(e)) => return Err(network_error(e)),
                Err(_) => {
                    if is_sse && (received_any || last_event_at.elapsed() >= stall_limit) {
                        return Err(ProviderError::Stalled(StreamStalled(format!(
                            "the service stopped sending data for {}s",
                            wait.as_secs()
                        ))));
                    }
                    return Err(ProviderError::Network("the service did not answer in time".into()));
                }
            }
        }
        if is_sse {
            sse_parser.finish(&mut |ev| {
                is_reply |= handle_sse_event(&mut request.listener, &mut kept_events, &mut sse_done, ev);
            });
        }
        let body = if explicit_sse {
            String::new()
        } else {
            String::from_utf8_lossy(&raw_body).into_owned()
        };
        let events = (explicit_sse || is_reply).then_some(kept_events);
        Ok(HttpReply {
            status,
            headers,
            body,
            events,
        })
    }
}

/// Classify a reqwest error the way the agent loop distinguishes retryable transport problems.
pub fn network_error(err: reqwest::Error) -> ProviderError {
    if err.is_timeout() {
        return ProviderError::Network("the service did not answer in time".into());
    }
    let text = err.to_string();
    // A certificate that does not verify is not a lost network: no retry will make it valid.
    // Status 0 is its "no answer at all" shape.
    let lower = text.to_lowercase();
    if lower.contains("certificate") || lower.contains("unknownissuer") || lower.contains("invalidcertificate") {
        return ProviderError::Status(HTTPStatusError::new(
            0,
            format!("could not reach the service: {text}"),
            None,
        ));
    }
    ProviderError::Network(text)
}

// The Responses provider and the others continue in their own modules, re-exported here.
pub use crate::providers_anthropic::Anthropic;
pub use crate::providers_chat::Chat;
pub use crate::providers_claude::ClaudeAgent;
pub use crate::providers_responses::Responses;

// ----------------------------------------------------------------------------------------------------------------- //
// Format conversion, used when a session switches API mid-conversation and by compaction.

pub const FORMAT_NAMES: &[(&str, &str)] = &[
    (RESPONSES, "OpenAI Responses"),
    (ANTHROPIC, "Anthropic Messages"),
    (CLAUDE_AGENT, "Anthropic Messages"),
    (CHAT, "Chat Completions"),
];

const OTHER_URL_IMAGE: &str =
    "[harness] an image that was not inline data was left out when the transcript changed format";

fn anthropic_id(raw: Option<&Value>, mapping: &mut BTreeMap<String, String>) -> String {
    let s = raw.and_then(Value::as_str).unwrap_or_default().to_string();
    if let Some(done) = mapping.get(&s) {
        return done.clone();
    }
    static VALID: OnceLock<regex::Regex> = OnceLock::new();
    let valid = VALID.get_or_init(|| regex::Regex::new(r"^[a-zA-Z0-9_-]{1,64}$").expect("valid regex"));
    if valid.is_match(&s) && !mapping.values().any(|v| *v == s) {
        mapping.insert(s.clone(), s.clone());
        return s;
    }
    let stem: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(48)
        .collect();
    let stem = stem.trim_matches('_').to_string();
    let stem = if stem.is_empty() { "call".to_string() } else { stem };
    let digest = crate::support::sha256_hex(s.as_bytes());
    let cand: String = format!("{stem}_{}", &digest[..12]).chars().take(64).collect();
    mapping.insert(s, cand.clone());
    cand
}

fn anthropic_parts(content: Option<&Value>) -> Vec<Value> {
    let Some(content) = content else { return Vec::new() };
    if let Value::String(s) = content {
        return if s.is_empty() {
            Vec::new()
        } else {
            vec![json!({"type": "text", "text": s})]
        };
    }
    let mut out = Vec::new();
    for p in content.as_array().into_iter().flatten() {
        match p.get("type").and_then(Value::as_str) {
            Some("input_text" | "output_text" | "text") => {
                if truthy(p.get("text").unwrap_or(&Value::Null)) {
                    out.push(json!({"type": "text", "text": p.get("text")}));
                }
            }
            Some("refusal") => {
                if truthy(p.get("refusal").unwrap_or(&Value::Null)) {
                    out.push(json!({"type": "text", "text": p.get("refusal")}));
                }
            }
            Some("input_image" | "image_url") => {
                let raw = p.get("image_url");
                let url = match raw {
                    Some(Value::Object(obj)) => obj.get("url"),
                    other => other,
                }
                .and_then(Value::as_str)
                .unwrap_or_default();
                if url.starts_with(imagefiles::PREFIX) {
                    out.push(json!({"type": "image", "source": {"type": "url", "url": url}}));
                    continue;
                }
                match data_url(url) {
                    Some((media, data)) => out.push(json!({"type": "image",
                        "source": {"type": "base64", "media_type": media, "data": data}})),
                    None => out.push(json!({"type": "text", "text": OTHER_URL_IMAGE})),
                }
            }
            _ => {}
        }
    }
    out
}

/// A Responses transcript as Messages API messages. Encrypted reasoning only works for the model that wrote it, so
/// it is left out; calls and their outputs become tool_use / tool_result blocks with valid IDs.
pub fn to_anthropic(items: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let mut id_map: BTreeMap<String, String> = BTreeMap::new();
    fn push(out: &mut Vec<Value>, role: &str, blocks: Vec<Value>) {
        if blocks.is_empty() {
            return;
        }
        if role == "assistant" {
            if let Some(last) = out.last_mut() {
                if last.get("role").and_then(Value::as_str) == Some("assistant") {
                    if let Some(content) = last.get_mut("content").and_then(Value::as_array_mut) {
                        content.extend(blocks);
                        return;
                    }
                }
            }
        }
        out.push(json!({"role": role, "content": blocks}));
    }
    for it in items {
        let kind = it.get("type").and_then(Value::as_str);
        let role = it.get("role").and_then(Value::as_str);
        match kind {
            Some("function_call") => {
                let args = it.get("arguments").and_then(Value::as_str).unwrap_or("{}");
                let input: Value = serde_json::from_str(args).unwrap_or(json!({}));
                let input = if input.is_object() { input } else { json!({}) };
                // Omit the name key when absent rather than emitting null.
                let mut block = Map::new();
                block.insert("type".into(), json!("tool_use"));
                block.insert("id".into(), json!(anthropic_id(it.get("call_id"), &mut id_map)));
                if let Some(name) = it.get("name") {
                    block.insert("name".into(), name.clone());
                }
                block.insert("input".into(), input);
                push(&mut out, "assistant", vec![Value::Object(block)]);
            }
            Some("function_call_output") => {
                let o = it.get("output").cloned().unwrap_or(Value::Null);
                let content = if let Value::String(s) = &o {
                    Value::String(s.clone())
                } else {
                    let parts = anthropic_parts(Some(&o));
                    if parts.is_empty() {
                        Value::String(String::new())
                    } else {
                        Value::Array(parts)
                    }
                };
                push(
                    &mut out,
                    "user",
                    vec![json!({
                        "type": "tool_result",
                        "tool_use_id": anthropic_id(it.get("call_id"), &mut id_map),
                        "content": content,
                    })],
                );
            }
            Some("reasoning") => continue,
            _ => match role {
                Some("developer" | "system") => {
                    out.push(json!({"role": "system", "content": plain(it.get("content"))}));
                }
                Some("user" | "assistant") => {
                    let role = role.unwrap_or("user");
                    push(&mut out, role, anthropic_parts(it.get("content")));
                }
                _ => {}
            },
        }
    }
    out
}

fn responses_parts(blocks: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    for b in blocks {
        match b.get("type").and_then(Value::as_str) {
            Some("text" | "input_text" | "output_text") => {
                if truthy(b.get("text").unwrap_or(&Value::Null)) {
                    out.push(json!({"type": "input_text", "text": b.get("text")}));
                }
            }
            Some("image") => {
                let src = b.get("source").cloned().unwrap_or(Value::Null);
                if src.get("type").and_then(Value::as_str) == Some("url")
                    && src
                        .get("url")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .starts_with(imagefiles::PREFIX)
                {
                    out.push(json!({"type": "input_image", "image_url": src.get("url")}));
                    continue;
                }
                if src.get("type").and_then(Value::as_str) == Some("base64") {
                    out.push(json!({"type": "input_image",
                        "image_url": format!("data:{};base64,{}",
                            src.get("media_type").and_then(Value::as_str).unwrap_or_default(),
                            src.get("data").and_then(Value::as_str).unwrap_or_default())}));
                } else {
                    out.push(json!({"type": "input_text", "text": OTHER_URL_IMAGE}));
                }
            }
            Some("image_url") => {
                let raw = b.get("image_url");
                let url = match raw {
                    Some(Value::Object(obj)) => obj.get("url"),
                    other => other,
                };
                if let Some(url) = url.filter(|u| truthy(u)) {
                    out.push(json!({"type": "input_image", "image_url": url}));
                }
            }
            Some("input_image") if truthy(b.get("image_url").unwrap_or(&Value::Null)) => {
                out.push(json!({"type": "input_image", "image_url": b.get("image_url")}));
            }
            _ => {}
        }
    }
    out
}

/// A Messages API transcript as Responses items. Thinking blocks only verify for the model that wrote them, so they
/// are left out; an image inside a tool result follows the output as a user message.
pub fn to_responses(items: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for it in items {
        let role = it.get("role").and_then(Value::as_str);
        let c = it.get("content").cloned().unwrap_or(Value::Null);
        if role == Some("system") {
            out.push(json!({"type": "message", "role": "developer",
                "content": [{"type": "input_text", "text": plain(Some(&c))}]}));
            continue;
        }
        let blocks: Vec<Value> = match &c {
            Value::String(s) => vec![json!({"type": "text", "text": s})],
            Value::Array(blocks) => blocks.iter().filter(|b| b.is_object()).cloned().collect(),
            _ => Vec::new(),
        };
        match role {
            Some("assistant") => {
                let mut texts: Vec<Value> = Vec::new();
                for b in &blocks {
                    match b.get("type").and_then(Value::as_str) {
                        Some("text") if truthy(b.get("text").unwrap_or(&Value::Null)) => {
                            texts.push(json!({"type": "output_text", "text": b.get("text")}));
                        }
                        Some("tool_use") => {
                            if !texts.is_empty() {
                                out.push(json!({"type": "message", "role": "assistant", "content": texts}));
                                texts = Vec::new();
                            }
                            out.push(json!({"type": "function_call", "call_id": b.get("id"),
                                "name": b.get("name"),
                                "arguments": json_text(b.get("input").unwrap_or(&json!({})))}));
                        }
                        _ => {}
                    }
                }
                if !texts.is_empty() {
                    out.push(json!({"type": "message", "role": "assistant", "content": texts}));
                }
            }
            Some("user") => {
                let mut parts: Vec<Value> = Vec::new();
                for b in &blocks {
                    if b.get("type").and_then(Value::as_str) == Some("tool_result") {
                        let rc = b.get("content").cloned().unwrap_or(Value::Null);
                        let sub = match &rc {
                            Value::Array(items) => responses_parts(items),
                            _ => Vec::new(),
                        };
                        let text = match &rc {
                            Value::Array(_) => plain(Some(&rc)),
                            other => other.as_str().unwrap_or_default().to_string(),
                        };
                        out.push(json!({"type": "function_call_output", "call_id": b.get("tool_use_id"),
                            "output": text}));
                        let images: Vec<Value> = sub
                            .into_iter()
                            .filter(|p| p.get("type").and_then(Value::as_str) == Some("input_image"))
                            .collect();
                        if !images.is_empty() {
                            out.push(json!({"type": "message", "role": "user", "content": images}));
                        }
                    } else {
                        parts.extend(responses_parts(std::slice::from_ref(b)));
                    }
                }
                if !parts.is_empty() {
                    out.push(json!({"type": "message", "role": "user", "content": parts}));
                }
            }
            _ => {}
        }
    }
    out
}

/// A Responses transcript as Chat Completions messages. Encrypted reasoning is dropped.
pub fn responses_to_chat(items: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for it in items {
        let kind = it.get("type").and_then(Value::as_str);
        let role = it.get("role").and_then(Value::as_str);
        match kind {
            Some("reasoning") => continue,
            Some("function_call") => {
                let call = json!({"id": it.get("call_id"), "type": "function",
                    "function": {"name": it.get("name").unwrap_or(&json!("")),
                                 "arguments": it.get("arguments").unwrap_or(&json!("{}"))}});
                match out.last_mut() {
                    Some(last) if last.get("role").and_then(Value::as_str) == Some("assistant") => {
                        let obj = last.as_object_mut().expect("object");
                        let calls = obj.entry("tool_calls").or_insert(json!([]));
                        if let Some(list) = calls.as_array_mut() {
                            list.push(call);
                        }
                    }
                    _ => out.push(json!({"role": "assistant", "content": "", "tool_calls": [call]})),
                }
            }
            Some("function_call_output") => {
                let o = it.get("output").cloned().unwrap_or(Value::Null);
                let content = match o {
                    Value::String(s) => Value::String(s),
                    other => Value::String(plain(Some(&other))),
                };
                out.push(json!({"role": "tool", "tool_call_id": it.get("call_id"), "content": content}));
            }
            _ => match role {
                Some("developer" | "system") => {
                    out.push(json!({"role": "user", "content": plain(it.get("content"))}));
                }
                Some("user") => {
                    let c = it.get("content").cloned().unwrap_or(Value::Null);
                    match c {
                        Value::String(s) => out.push(json!({"role": "user", "content": s})),
                        other => {
                            let parts = responses_parts(other.as_array().map(|a| a.as_slice()).unwrap_or(&[]));
                            out.push(chat_user(&parts));
                        }
                    }
                }
                Some("assistant") => {
                    let text = plain(it.get("content"));
                    if !text.is_empty() {
                        match out.last_mut() {
                            Some(last)
                                if last.get("role").and_then(Value::as_str) == Some("assistant")
                                    && last.get("tool_calls").map(|c| !truthy(c)).unwrap_or(true) =>
                            {
                                let content = last.get("content").and_then(Value::as_str).unwrap_or("").to_string();
                                last.as_object_mut()
                                    .expect("object")
                                    .insert("content".into(), Value::String(content + &text));
                            }
                            _ => out.push(json!({"role": "assistant", "content": text})),
                        }
                    }
                }
                _ => {}
            },
        }
    }
    out
}

/// A Chat Completions user message from Responses-style parts.
pub fn chat_user(parts: &[Value]) -> Value {
    if parts
        .iter()
        .all(|p| p.get("type").and_then(Value::as_str) == Some("input_text"))
    {
        let text: String = parts
            .iter()
            .map(|p| p.get("text").and_then(Value::as_str).unwrap_or(""))
            .collect();
        return json!({"role": "user", "content": text});
    }
    let content: Vec<Value> = parts
        .iter()
        .map(|p| {
            if p.get("type").and_then(Value::as_str) == Some("input_image") {
                json!({"type": "image_url", "image_url": {"url": p.get("image_url")}})
            } else {
                json!({"type": "text", "text": p.get("text").unwrap_or(&json!(""))})
            }
        })
        .collect();
    json!({"role": "user", "content": content})
}

/// A Chat Completions transcript as Responses items. Vendor-specific reasoning fields are left out.
pub fn chat_to_responses(items: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for it in items {
        let role = it.get("role").and_then(Value::as_str);
        let c = it.get("content").cloned().unwrap_or(Value::Null);
        match role {
            Some("system" | "developer") => out.push(json!({"type": "message", "role": "developer",
                "content": [{"type": "input_text", "text": plain(Some(&c))}]})),
            Some("user") => {
                let parts: Vec<Value> = match &c {
                    Value::String(s) => vec![json!({"type": "input_text", "text": s})],
                    Value::Array(items) => responses_parts(items),
                    _ => Vec::new(),
                };
                if !parts.is_empty() {
                    out.push(json!({"type": "message", "role": "user", "content": parts}));
                }
            }
            Some("assistant") => {
                let text = plain(Some(&c));
                if !text.is_empty() {
                    out.push(json!({"type": "message", "role": "assistant",
                        "content": [{"type": "output_text", "text": text}]}));
                }
                for tc in it.get("tool_calls").and_then(Value::as_array).into_iter().flatten() {
                    let f = tc.get("function").cloned().unwrap_or(Value::Null);
                    out.push(json!({"type": "function_call", "call_id": tc.get("id"),
                        "name": f.get("name"),
                        "arguments": f.get("arguments").unwrap_or(&json!("{}"))}));
                }
            }
            Some("tool") => {
                let content = match c {
                    Value::String(s) => Value::String(s),
                    other => Value::String(plain(Some(&other))),
                };
                out.push(
                    json!({"type": "function_call_output", "call_id": it.get("tool_call_id"),
                    "output": content}),
                );
            }
            _ => {}
        }
    }
    out
}

/// *items* in the transcript format of *dst*, or None when *src* or *dst* is unknown.
pub fn convert(items: &[Value], src: &str, dst: &str) -> Option<Vec<Value>> {
    let moved = src != dst;
    let (src, dst) = (format_of(src), format_of(dst));
    if src == dst && matches!(src, RESPONSES | ANTHROPIC | CHAT) {
        let mut items = items.to_vec();
        if moved {
            // The same format, but another account: thinking is only good where it was made.
            Anthropic::new().strip_reasoning(&mut items);
        }
        return Some(items);
    }
    let to_resp: std::borrow::Cow<'_, [Value]> = match src {
        RESPONSES => std::borrow::Cow::Borrowed(items),
        ANTHROPIC => std::borrow::Cow::Owned(to_responses(items)),
        CHAT => std::borrow::Cow::Owned(chat_to_responses(items)),
        _ => return None,
    };
    match dst {
        RESPONSES => Some(to_resp.into_owned()),
        ANTHROPIC => Some(to_anthropic(&to_resp)),
        CHAT => Some(responses_to_chat(&to_resp)),
        _ => None,
    }
}

/// The tool specs in a provider's own shape (Chat needs `{"type": "function", "function": ...}`).
pub fn tool_specs_for(specs: &[Value], provider: &str) -> Vec<Value> {
    match provider {
        CHAT => specs
            .iter()
            .map(|t| {
                json!({"type": "function", "function": {
                    "name": t.get("name"),
                    "description": t.get("description"),
                    "parameters": t.get("parameters"),
                }})
            })
            .collect(),
        _ => specs.to_vec(),
    }
}

/// The session id as a canonical UUID string, for headers that want one.
pub fn session_uuid(session_id: &str) -> String {
    match uuid::Uuid::parse_str(session_id) {
        Ok(uuid) => uuid.to_string(),
        Err(_) => session_id.to_string(),
    }
}

/// Base64 of a byte string, standard alphabet.
pub fn b64(data: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(data)
}

#[cfg(test)]
mod format_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_tool_use_block_without_a_name_has_no_name_key() {
        let items = vec![json!({"type": "function_call", "call_id": "call_1", "arguments": "{\"a\": 1}"})];
        let out = to_anthropic(&items);
        let block = &out[0]["content"][0];
        assert_eq!(block["type"], "tool_use");
        assert!(block.get("name").is_none(), "{block}");
        assert_eq!(block["input"], json!({"a": 1}));
    }

    #[test]
    fn every_pair_of_formats_converts_and_unknown_ones_do_not() {
        let responses = vec![
            json!({"type": "message", "role": "user",
                                    "content": [{"type": "input_text", "text": "hi"}]}),
            json!({"type": "function_call", "call_id": "c1", "name": "bash",
                                    "arguments": "{\"command\": \"ls\"}"}),
            json!({"type": "function_call_output", "call_id": "c1", "output": "ok"}),
        ];
        for src in [RESPONSES, ANTHROPIC, CHAT] {
            for dst in [RESPONSES, ANTHROPIC, CHAT] {
                assert!(convert(&responses, src, dst).is_some(), "{src} -> {dst}");
            }
        }
        // Claude on a plan has the same transcript as its API, but not the same thinking.
        let thought = vec![json!({"role": "assistant", "content": [
            {"type": "thinking", "thinking": "", "signature": "sig"}, {"type": "text", "text": "hi"}]})];
        assert_eq!(convert(&thought, CLAUDE_AGENT, CLAUDE_AGENT).unwrap(), thought);
        for (src, dst) in [(ANTHROPIC, CLAUDE_AGENT), (CLAUDE_AGENT, ANTHROPIC)] {
            let moved = convert(&thought, src, dst).unwrap();
            assert_eq!(
                moved[0]["content"],
                json!([{"type": "text", "text": "hi"}]),
                "{src} -> {dst}"
            );
        }
        assert!(convert(&thought, CLAUDE_AGENT, RESPONSES).is_some());
        assert!(convert(&responses, "gemini", RESPONSES).is_none());
        assert!(convert(&responses, RESPONSES, "gemini").is_none());
    }
}

#[cfg(test)]
mod transport_tests {
    use super::*;

    #[test]
    fn only_this_machine_is_loopback() {
        for host in [
            "localhost",
            "LOCALHOST",
            "127.0.0.1",
            "127.0.0.2",
            "0.0.0.0",
            "::1",
            "[::1]",
        ] {
            assert!(loopback(host), "{host}");
        }
        for host in ["api.openai.com", "192.168.1.5", "localhost.example.com"] {
            assert!(!loopback(host), "{host}");
        }
    }
    use serde_json::json;

    #[test]
    fn a_certificate_error_is_not_retried_as_a_lost_network() {
        // The classifier is what the agent loop reads; a bad certificate is a status-0 answer, not a connection.
        let bad = ProviderError::Status(HTTPStatusError::new(
            0,
            "could not reach the service: invalid peer certificate",
            None,
        ));
        assert!(!crate::agent::network_error(&bad));
        assert!(!crate::agent::connection_failure(&bad));
        assert_eq!(bad.status(), Some(0));
    }

    #[test]
    fn a_retry_after_header_is_seconds_or_a_date_and_never_negative() {
        let headers = |raw: &str| BTreeMap::from([("retry-after".to_string(), raw.to_string())]);
        assert_eq!(retry_after(Some(&headers("0"))), Some(0.0));
        assert_eq!(retry_after(Some(&headers("12"))), Some(12.0));
        assert_eq!(retry_after(Some(&headers("-5"))), Some(0.0));
        assert_eq!(retry_after(Some(&headers("nan"))), None);
        assert_eq!(retry_after(Some(&headers("inf"))), None);
        assert_eq!(retry_after(Some(&headers("invalid"))), None);
        // A date already past waits no time.
        assert_eq!(retry_after(Some(&headers("Thu, 01 Jan 1970 00:00:00 GMT"))), Some(0.0));
        assert_eq!(retry_after(None), None);
    }

    #[test]
    fn a_stream_failure_takes_its_wait_from_the_body_when_no_header_gave_one() {
        let failure = StreamFailure::new(Some("busy".into()), r#"{"error":{"retry_after_ms":650000}}"#, None);
        assert_eq!(failure.retry_after, Some(650.0));
        let failure = StreamFailure::new(Some("busy".into()), r#"{"error":{"retry_after_ms":0}}"#, Some(3.0));
        assert_eq!(failure.retry_after, Some(3.0), "the header wins");
        let failure = StreamFailure::new(None, "not json", None);
        assert_eq!(failure.retry_after, None);
        assert_eq!(failure.to_string(), "error: not json");
    }

    #[test]
    fn a_200_body_that_is_not_an_object_is_an_interruption() {
        assert!(matches!(check_json_reply(json!([1, 2]), |_| true),
                         Err(ProviderError::Interrupted(e)) if e.0.contains("list instead of a response object")));
        assert!(matches!(check_json_reply(json!("text"), |_| true),
                         Err(ProviderError::Interrupted(e)) if e.0.contains("str instead")));
        assert!(matches!(check_json_reply(json!(null), |_| true),
                         Err(ProviderError::Interrupted(e)) if e.0.contains("NoneType")));
    }

    #[test]
    fn an_error_body_with_a_200_is_a_failure_with_its_code() {
        match check_json_reply(json!({"error": {"type": "server_error", "message": "boom"}}), |_| true) {
            Err(ProviderError::Failure(f)) => assert_eq!(f.code.as_deref(), Some("server_error")),
            other => panic!("expected a failure, got {:?}", other.map(|_| "ok")),
        }
        let text = check_json_reply(json!({"error": "plain text error"}), |_| true).unwrap_err();
        assert!(text.to_string().contains("plain text error"), "{text}");
    }

    #[test]
    fn an_unfinished_reply_is_cut_short_in_its_message() {
        let long = "x".repeat(1000);
        let err = check_json_reply(json!({"id": "r", "pad": long}), |_| false).unwrap_err();
        let shown = err.to_string();
        assert!(shown.len() < 600, "{}", shown.len());
        assert!(shown.contains("unfinished response"));
    }

    #[test]
    fn an_http_error_keeps_its_status_for_the_agent() {
        let error = HTTPStatusError::new(429, "busy", Some(2.0));
        let provider_error: ProviderError = error.clone().into();
        assert_eq!(provider_error.status(), Some(429));
        assert_eq!(provider_error.to_string(), "HTTP 429");
        assert_eq!(ProviderError::Network("offline".into()).status(), None);
    }

    #[test]
    fn stream_events_assemble_in_order_with_indexes() {
        let events = iter_sse(vec![concat!(
            "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"message\",\"content\":[]}}\n\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"reasoning\"}}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r1\",\"status\":\"completed\"}}\n\n"
        )
        .as_bytes()
        .to_vec()]);
        let mut kinds = Vec::new();
        let reply = read_stream(&events, |kind, _| kinds.push(kind.to_string())).unwrap();
        assert_eq!(reply["id"], "r1");
        // Both took index 0 (the first named none, so it got the position it was pushed at), and a stable sort
        // keeps them in arrival order.
        assert_eq!(reply["output"][0]["type"], "message");
        assert_eq!(reply["output"][1]["type"], "reasoning");
        assert_eq!(
            kinds,
            vec![
                "response.output_item.done",
                "response.output_item.done",
                "response.completed"
            ]
        );
        assert!(matches!(
            read_stream(
                &iter_sse(vec![b"data: {\"type\":\"response.created\"}\n\n".to_vec()]),
                |_, _| {}
            ),
            Err(ProviderError::Interrupted(_))
        ));
    }
}

#[cfg(test)]
mod sse_and_transport_tests {
    use super::*;

    #[test]
    fn iter_sse_reassembles_lines_and_multibyte_utf8_split_across_chunks() {
        // "héllo 🚀" split right in the middle of both 'é' (C3 A9) and '🚀' (F0 9F 9A 80)
        // and with "data:" and CRLF split across chunk boundaries.
        let full = "event: msg\r\ndata: {\"text\":\"héllo 🚀\"}\r\n\r\n".as_bytes();
        // Split into 1-byte chunks (worst possible case for both line & UTF-8 splits).
        let chunks: Vec<Vec<u8>> = full.iter().map(|&b| vec![b]).collect();
        let events = iter_sse(chunks);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0.as_deref(), Some("msg"));
        assert_eq!(events[0].1, r#"{"text":"héllo 🚀"}"#);
    }

    #[test]
    fn iter_sse_handles_final_event_without_trailing_newline() {
        let chunks = vec![b"data: first".to_vec(), b" second".to_vec()];
        let events = iter_sse(chunks);
        assert_eq!(events, vec![(None, "first second".to_string())]);
    }
}
