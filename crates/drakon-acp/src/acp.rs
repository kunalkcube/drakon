//! ACP v1 over newline-delimited JSON-RPC on stdio; no changes to the agent's tools or loop.

use crate::acp_mcp::{self, Broker, BrokerError};
use crate::{AcpError, MAX_FRAME_BYTES, PROTOCOL_VERSION};
use base64::Engine as _;
use drakon_control::{ControlError, Controller, OUTPUT_MAX};
use drakon_core::connected;
use drakon_core::session::{self, CreateOptions};
use drakon_runtime::VERSION;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{Read, Write};
use std::os::fd::{FromRawFd, RawFd};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::unix::AsyncFd;
use tokio::sync::{broadcast, mpsc, watch, Mutex as AsyncMutex, Notify};
use tokio::task::JoinSet;

const MAX_SESSIONS: usize = 64;
const STALL_S: u64 = 5;
const MAX_PROMPT_IMAGES: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RpcError {
    pub code: i64,
    pub message: String,
}

impl RpcError {
    pub(crate) fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

#[derive(Debug)]
enum DispatchError {
    Rpc(RpcError),
    InvalidValue,
    Control,
    Other,
}

impl From<RpcError> for DispatchError {
    fn from(e: RpcError) -> Self {
        Self::Rpc(e)
    }
}

impl From<ControlError> for DispatchError {
    fn from(_: ControlError) -> Self {
        Self::Control
    }
}

impl From<AcpError> for DispatchError {
    fn from(_: AcpError) -> Self {
        Self::Other
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum Rid {
    Null,
    Int(i64),
    Str(String),
}

impl Rid {
    fn to_value(&self) -> Value {
        match self {
            Self::Null => Value::Null,
            Self::Int(n) => Value::from(*n),
            Self::Str(s) => Value::String(s.clone()),
        }
    }
}

fn parse_rid(v: &Value) -> Option<Rid> {
    match v {
        Value::Null => Some(Rid::Null),
        Value::String(s) => Some(Rid::Str(s.clone())),
        Value::Number(n) => n.as_i64().map(Rid::Int),
        _ => None,
    }
}

fn string_field(obj: &Map<String, Value>, key: &str) -> Result<String, RpcError> {
    match obj.get(key) {
        Some(Value::String(s)) if !s.is_empty() && !s.contains('\0') => Ok(s.clone()),
        _ => Err(RpcError::new(-32602, format!("{key} must be a nonempty string."))),
    }
}

// ---- prompt content decoding

type DecodedPrompt = (String, Vec<(String, Vec<u8>)>);

fn decode_content(blocks: Option<&Value>) -> Result<DecodedPrompt, RpcError> {
    let Some(Value::Array(items)) = blocks else {
        return Err(RpcError::new(
            -32602,
            "prompt must be a nonempty list of content blocks.",
        ));
    };
    if items.is_empty() {
        return Err(RpcError::new(
            -32602,
            "prompt must be a nonempty list of content blocks.",
        ));
    }
    let mut texts: Vec<String> = Vec::new();
    let mut images: Vec<(String, Vec<u8>)> = Vec::new();
    for block in items {
        let Some(obj) = block.as_object() else {
            return Err(RpcError::new(-32602, "Content blocks must be objects."));
        };
        let kind = obj.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "text" => {
                let Some(text) = obj.get("text").and_then(Value::as_str) else {
                    return Err(RpcError::new(-32602, "Text content must be a string."));
                };
                texts.push(text.to_string());
            }
            "resource_link" => {
                let name = string_field(obj, "name")?;
                let uri = string_field(obj, "uri")?;
                texts.push(format!("{name}: {uri}"));
            }
            "image" | "resource" => {
                let res_obj = if kind == "image" {
                    obj
                } else {
                    match obj.get("resource") {
                        Some(Value::Object(res)) => res,
                        _ => return Err(RpcError::new(-32602, "resource must be an object.")),
                    }
                };
                let label = if kind == "image" {
                    "image".to_string()
                } else {
                    string_field(res_obj, "uri")?
                };
                if kind == "resource" {
                    if let Some(text) = res_obj.get("text").and_then(Value::as_str) {
                        texts.push(format!("{label}:\n{text}"));
                        continue;
                    }
                }
                let encoded = string_field(res_obj, if kind == "image" { "data" } else { "blob" })?;
                let Ok(data) = base64::engine::general_purpose::STANDARD.decode(&encoded) else {
                    return Err(RpcError::new(-32602, "Invalid base64 content."));
                };
                let mime = res_obj.get("mimeType").and_then(Value::as_str).unwrap_or("");
                if mime.starts_with("image/") {
                    let sniffed = drakon_core::attachments::image_mime(&data);
                    if sniffed.is_empty() || sniffed != mime {
                        return Err(RpcError::new(
                            -32602,
                            "Unsupported image format or mismatched MIME type.",
                        ));
                    }
                    images.push((label, data));
                } else if kind == "resource" {
                    match String::from_utf8(data) {
                        Ok(text) => texts.push(format!("{label}:\n{text}")),
                        Err(_) => {
                            return Err(RpcError::new(
                                -32602,
                                "Binary resources other than images are not supported.",
                            ))
                        }
                    }
                } else {
                    return Err(RpcError::new(
                        -32602,
                        "Image content requires a supported image MIME type.",
                    ));
                }
            }
            _ => return Err(RpcError::new(-32602, "Unsupported prompt content type.")),
        }
    }
    let text = texts.join("\n\n");
    if images.len() > MAX_PROMPT_IMAGES || (text.trim().is_empty() && images.is_empty()) {
        return Err(RpcError::new(
            -32602,
            "The prompt is empty or contains too many images (maximum 8).",
        ));
    }
    Ok((text, images))
}

// ---- wire (bounded NDJSON output)

async fn writer_loop(
    mut rx: mpsc::Receiver<Vec<u8>>,
    afd: AsyncFd<fs::File>,
    stopped: Arc<AtomicBool>,
    stop_tx: watch::Sender<bool>,
) {
    loop {
        let Some(data) = rx.recv().await else {
            break;
        };
        if stopped.load(Ordering::SeqCst) {
            break;
        }
        let write_result = tokio::time::timeout(Duration::from_secs(STALL_S), async {
            let mut remaining: &[u8] = &data;
            while !remaining.is_empty() {
                let mut guard = afd.writable().await?;
                match guard.try_io(|inner| {
                    let mut file = inner.get_ref();
                    file.write(remaining)
                }) {
                    Ok(Ok(0)) => {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::WriteZero,
                            "stdout write returned zero",
                        ))
                    }
                    Ok(Ok(n)) => remaining = &remaining[n..],
                    Ok(Err(e)) => return Err(e),
                    Err(_would_block) => continue,
                }
            }
            Ok::<(), std::io::Error>(())
        })
        .await;
        if !matches!(write_result, Ok(Ok(()))) {
            stopped.store(true, Ordering::SeqCst);
            let _ = stop_tx.send(true);
            break;
        }
    }
    stopped.store(true, Ordering::SeqCst);
    let _ = stop_tx.send(true);
}

fn writer_loop_blocking(
    mut rx: mpsc::Receiver<Vec<u8>>,
    mut file: fs::File,
    stopped: Arc<AtomicBool>,
    stop_tx: watch::Sender<bool>,
) {
    while let Some(data) = rx.blocking_recv() {
        if stopped.load(Ordering::SeqCst) {
            break;
        }
        if file.write_all(&data).is_err() || file.flush().is_err() {
            stopped.store(true, Ordering::SeqCst);
            let _ = stop_tx.send(true);
            return;
        }
    }
    stopped.store(true, Ordering::SeqCst);
    let _ = stop_tx.send(true);
}

fn set_nonblock_or(fd: RawFd) -> std::io::Result<nix::fcntl::OFlag> {
    let flags = nix::fcntl::fcntl(fd, nix::fcntl::FcntlArg::F_GETFL)
        .map_err(|e| std::io::Error::from_raw_os_error(e as i32))?;
    let orig = nix::fcntl::OFlag::from_bits_truncate(flags);
    let updated = orig | nix::fcntl::OFlag::O_NONBLOCK;
    if updated != orig {
        nix::fcntl::fcntl(fd, nix::fcntl::FcntlArg::F_SETFL(updated))
            .map_err(|e| std::io::Error::from_raw_os_error(e as i32))?;
    }
    Ok(orig)
}

struct Stdio {
    tx: Mutex<Option<mpsc::Sender<Vec<u8>>>>,
    stopped: Arc<AtomicBool>,
    _stop_tx: watch::Sender<bool>,
    stop_rx: watch::Receiver<bool>,
    writer: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

/// Whether a descriptor was refused because it cannot be polled at all, so it needs blocking writes instead:
/// Linux's epoll answers EPERM (regular files, /dev/null), macOS's kqueue EINVAL (/dev/null).
fn not_pollable(err: &std::io::Error) -> bool {
    use nix::errno::Errno;
    matches!(
        err.raw_os_error().map(Errno::from_raw),
        Some(Errno::EPERM | Errno::EINVAL)
    )
}

impl Stdio {
    fn new() -> std::io::Result<Arc<Self>> {
        Self::from_fd(1)
    }

    fn from_fd(fd: RawFd) -> std::io::Result<Arc<Self>> {
        let (tx, rx) = mpsc::channel::<Vec<u8>>(128);
        let (stop_tx, stop_rx) = watch::channel(false);
        let stopped = Arc::new(AtomicBool::new(false));
        let dup = nix::fcntl::fcntl(fd, nix::fcntl::FcntlArg::F_DUPFD_CLOEXEC(3))
            .map_err(|e| std::io::Error::from_raw_os_error(e as i32))?;
        let file = unsafe { fs::File::from_raw_fd(dup) };
        let st = nix::sys::stat::fstat(dup).map_err(|e| std::io::Error::from_raw_os_error(e as i32))?;
        let ftype = nix::sys::stat::SFlag::from_bits_truncate(st.st_mode) & nix::sys::stat::SFlag::S_IFMT;
        let stopped_w = Arc::clone(&stopped);
        let stop_tx_w = stop_tx.clone();
        let writer = if ftype == nix::sys::stat::SFlag::S_IFREG {
            tokio::task::spawn_blocking(move || {
                writer_loop_blocking(rx, file, stopped_w, stop_tx_w);
            })
        } else if ftype == nix::sys::stat::SFlag::S_IFIFO || ftype == nix::sys::stat::SFlag::S_IFSOCK {
            let orig = set_nonblock_or(dup)?;
            match unsafe { AsyncFd::register_with_interest(file, tokio::io::Interest::WRITABLE) } {
                Ok(afd) => tokio::spawn(async move {
                    writer_loop(rx, afd, stopped_w, stop_tx_w).await;
                }),
                Err(e) => {
                    let (file, io_err) = e.into_parts();
                    if not_pollable(&io_err) {
                        let _ = nix::fcntl::fcntl(dup, nix::fcntl::FcntlArg::F_SETFL(orig));
                        tokio::task::spawn_blocking(move || {
                            writer_loop_blocking(rx, file, stopped_w, stop_tx_w);
                        })
                    } else {
                        return Err(io_err);
                    }
                }
            }
        } else {
            // Character devices (e.g. /dev/null vs ttys) or other fds: probe epollability first
            // without modifying file status flags on non-pollable descriptors like /dev/null.
            match unsafe { AsyncFd::register_with_interest(file, tokio::io::Interest::WRITABLE) } {
                Ok(afd) => {
                    set_nonblock_or(dup)?;
                    tokio::spawn(async move {
                        writer_loop(rx, afd, stopped_w, stop_tx_w).await;
                    })
                }
                Err(e) => {
                    let (file, io_err) = e.into_parts();
                    if not_pollable(&io_err) {
                        tokio::task::spawn_blocking(move || {
                            writer_loop_blocking(rx, file, stopped_w, stop_tx_w);
                        })
                    } else {
                        return Err(io_err);
                    }
                }
            }
        };
        Ok(Arc::new(Self {
            tx: Mutex::new(Some(tx)),
            stopped,
            _stop_tx: stop_tx,
            stop_rx,
            writer: Mutex::new(Some(writer)),
        }))
    }

    fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    async fn wait_stopped(&self) {
        if self.is_stopped() {
            return;
        }
        let mut rx = self.stop_rx.clone();
        while !*rx.borrow_and_update() {
            if rx.changed().await.is_err() {
                break;
            }
        }
    }

    async fn send(&self, msg: &Value) {
        if self.is_stopped() {
            return;
        }
        let Ok(mut data) = serde_json::to_vec(msg) else {
            return;
        };
        data.push(b'\n');
        let tx = self.tx.lock().ok().and_then(|g| g.clone());
        let Some(tx) = tx else {
            return;
        };
        let mut stop_rx = self.stop_rx.clone();
        if self.is_stopped() {
            return;
        }
        tokio::select! {
            biased;
            _ = stop_rx.changed() => (),
            permit = tx.reserve() => {
                if let Ok(permit) = permit {
                    permit.send(data);
                }
            }
        }
    }

    async fn finish(&self) {
        if let Ok(mut g) = self.tx.lock() {
            g.take();
        }
        let handle = self.writer.lock().ok().and_then(|mut g| g.take());
        if let Some(mut handle) = handle {
            if tokio::time::timeout(Duration::from_secs(6), &mut handle).await.is_err() {
                handle.abort();
            }
        }
    }
}

#[cfg(test)]
struct MemoryWire {
    messages: AsyncMutex<Vec<Value>>,
    notify: Notify,
    _stop_tx: watch::Sender<bool>,
    stop_rx: watch::Receiver<bool>,
}

#[cfg(test)]
impl MemoryWire {
    async fn push(&self, msg: Value) {
        self.messages.lock().await.push(msg);
        self.notify.notify_waiters();
    }

    pub(crate) async fn snapshot(&self) -> Vec<Value> {
        self.messages.lock().await.clone()
    }

    pub(crate) async fn wait_for<F>(&self, timeout: Duration, predicate: F) -> Option<Value>
    where
        F: Fn(&Value) -> bool,
    {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(found) = self.messages.lock().await.iter().find(|m| predicate(m)).cloned() {
                return Some(found);
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return None;
            }
        }
    }
}

#[derive(Clone)]
enum Wire {
    Stdio(Arc<Stdio>),
    #[cfg(test)]
    Memory(Arc<MemoryWire>),
}

impl Wire {
    #[cfg(test)]
    fn memory() -> (Self, Arc<MemoryWire>) {
        let (stop_tx, stop_rx) = watch::channel(false);
        let mem = Arc::new(MemoryWire {
            messages: AsyncMutex::new(Vec::new()),
            notify: Notify::new(),
            _stop_tx: stop_tx,
            stop_rx,
        });
        (Self::Memory(Arc::clone(&mem)), mem)
    }

    fn is_stopped(&self) -> bool {
        match self {
            Self::Stdio(s) => s.is_stopped(),
            #[cfg(test)]
            Self::Memory(m) => *m.stop_rx.borrow(),
        }
    }

    async fn stopped(&self) {
        match self {
            Self::Stdio(s) => s.wait_stopped().await,
            #[cfg(test)]
            Self::Memory(m) => {
                let mut rx = m.stop_rx.clone();
                while !*rx.borrow_and_update() {
                    if rx.changed().await.is_err() {
                        break;
                    }
                }
            }
        }
    }

    async fn send(&self, msg: Value) {
        match self {
            Self::Stdio(s) => s.send(&msg).await,
            #[cfg(test)]
            Self::Memory(m) => m.push(msg).await,
        }
    }

    async fn finish(&self) {
        match self {
            Self::Stdio(s) => s.finish().await,
            #[cfg(test)]
            Self::Memory(_) => {}
        }
    }
}

// ---- framing

struct Framer {
    buffer: Vec<u8>,
}

#[derive(Default)]
struct FramerBatch {
    lines: Vec<Vec<u8>>,
    error: Option<RpcError>,
}

impl Framer {
    fn new() -> Self {
        Self { buffer: Vec::new() }
    }

    /// Feed bytes and return all complete lines that were already valid, plus a protocol error when the
    /// frame limit is exceeded. Lines before an oversized frame are still delivered, matching the
    /// streaming behavior of the reference implementation.
    fn push(&mut self, chunk: &[u8]) -> FramerBatch {
        self.buffer.extend_from_slice(chunk);
        let mut out = FramerBatch::default();
        let mut start = 0usize;
        while let Some(rel) = self.buffer[start..].iter().position(|&b| b == b'\n') {
            let end = start + rel;
            if end - start > MAX_FRAME_BYTES {
                self.buffer.clear();
                out.error = Some(RpcError::new(-32600, "ACP message exceeds 16 MiB."));
                return out;
            }
            out.lines.push(self.buffer[start..end].to_vec());
            start = end + 1;
        }
        if start > 0 {
            self.buffer.drain(..start);
        }
        if self.buffer.len() > MAX_FRAME_BYTES {
            self.buffer.clear();
            out.error = Some(RpcError::new(-32600, "ACP message exceeds 16 MiB."));
        }
        out
    }

    fn finish(&mut self) -> Option<Result<Vec<u8>, RpcError>> {
        if self.buffer.is_empty() {
            return None;
        }
        let line = std::mem::take(&mut self.buffer);
        if line.len() > MAX_FRAME_BYTES {
            return Some(Err(RpcError::new(-32600, "ACP message exceeds 16 MiB.")));
        }
        if line.iter().all(|b| b.is_ascii_whitespace()) {
            return None;
        }
        Some(Ok(line))
    }
}

// ---- server shared output state

struct ServerShared {
    wire: Wire,
    pending: AsyncMutex<HashSet<Rid>>,
}

impl ServerShared {
    async fn write(&self, msg: Value) {
        self.wire.send(msg).await;
    }

    async fn finish(&self, rid: Rid, reply: Value) {
        let mut msg = Map::new();
        msg.insert("jsonrpc".into(), json!("2.0"));
        msg.insert("id".into(), rid.to_value());
        if let Value::Object(obj) = reply {
            for (k, v) in obj {
                msg.insert(k, v);
            }
        }
        let mut pending = self.pending.lock().await;
        self.wire.send(Value::Object(msg)).await;
        pending.remove(&rid);
    }

    async fn write_null_error(&self, code: i64, message: &str) {
        self.wire
            .send(json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": {"code": code, "message": message},
            }))
            .await;
    }
}

// ---- credentials check

fn read_session_config(dir: &Path) -> Map<String, Value> {
    fs::read_to_string(dir.join("config.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|v| match v {
            Value::Object(obj) => Some(obj),
            _ => None,
        })
        .unwrap_or_default()
}

/// Run blocking filesystem or `Controller` work off Tokio worker threads while propagating
/// the current thread's `drakon_home` (including any test `with_home_override`).
async fn run_blocking<F, T>(f: F) -> Result<T, DispatchError>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let home = drakon_core::home::drakon_home();
    tokio::task::spawn_blocking(move || drakon_core::home::with_home_override(home, f))
        .await
        .map_err(|_| DispatchError::Other)
}

// ---- conversation

struct ActiveTool {
    id: String,
    name: String,
    call_id: Option<String>,
    output: String,
    output_chars: usize,
}

struct ConvState {
    active: bool,
    sent: bool,
    lagged_while_sending: bool,
    cancelled: bool,
    status: String,
    not_sent: bool,
    tools: VecDeque<ActiveTool>,
    pending: Option<Rid>,
    cancelling: usize,
    deferred_turn_end: bool,
}

impl Default for ConvState {
    fn default() -> Self {
        Self {
            active: false,
            sent: false,
            lagged_while_sending: false,
            cancelled: false,
            status: "error".into(),
            not_sent: false,
            tools: VecDeque::new(),
            pending: None,
            cancelling: 0,
            deferred_turn_end: false,
        }
    }
}

fn is_single_normal_component(name: &str) -> bool {
    if name.is_empty() || name.contains('\0') {
        return false;
    }
    let mut comps = Path::new(name).components();
    matches!(comps.next(), Some(Component::Normal(_))) && comps.next().is_none()
}

fn event_call_id(event: &Value) -> Option<String> {
    event
        .get("call_id")
        .or_else(|| event.get("id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "None".into(),
        Value::Bool(b) => {
            if *b {
                "True".into()
            } else {
                "False".into()
            }
        }
        other => other.to_string(),
    }
}

fn tool_start_update(event: &Value) -> (String, Map<String, Value>) {
    let tool_id = uuid::Uuid::new_v4().simple().to_string();
    let raw_input = event
        .get("args")
        .filter(|v| session::truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let args_obj = raw_input.as_object();
    let default_name = Value::from("tool");
    let name_val = event.get("name").unwrap_or(&default_name);
    let name_str = py_str(name_val);
    let description = args_obj.and_then(|o| o.get("description"));
    let title = match description {
        Some(v) if session::truthy(Some(v)) => py_str(v),
        _ => name_str.clone(),
    };
    let kind = if name_str == "bash" { "execute" } else { "other" };
    let mut update = Map::new();
    update.insert("sessionUpdate".into(), json!("tool_call"));
    update.insert("toolCallId".into(), json!(tool_id));
    update.insert("title".into(), json!(title));
    update.insert("kind".into(), json!(kind));
    update.insert("status".into(), json!("in_progress"));
    update.insert("rawInput".into(), raw_input);
    (tool_id, update)
}

fn tool_update_message(tool_id: &str, text: &str, status: &str) -> Map<String, Value> {
    let mut update = Map::new();
    update.insert("sessionUpdate".into(), json!("tool_call_update"));
    update.insert("toolCallId".into(), json!(tool_id));
    update.insert("status".into(), json!(status));
    update.insert(
        "content".into(),
        json!([{"type": "content", "content": {"type": "text", "text": text}}]),
    );
    update
}

pub(crate) struct Conversation {
    pub(crate) ctl: Arc<Controller>,
    broker: Broker,
    shared: Arc<ServerShared>,
    session_id: String,
    state: AsyncMutex<ConvState>,
    // Always acquire `output_lock` before `state` to serialize outgoing `session/update`
    // notifications against `finalize()` so updates never trail a `session/prompt` reply.
    output_lock: AsyncMutex<()>,
    stop_tx: watch::Sender<bool>,
    event_task: AsyncMutex<Option<tokio::task::JoinHandle<()>>>,
    prompt_done: Notify,
}

impl Conversation {
    async fn new(ctl: Arc<Controller>, broker: Broker, shared: Arc<ServerShared>) -> Arc<Self> {
        let session_id = ctl
            .dir()
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let (stop_tx, stop_rx) = watch::channel(false);
        let mut rx = ctl.subscribe();
        let conv = Arc::new(Self {
            ctl,
            broker,
            shared,
            session_id,
            state: AsyncMutex::new(ConvState::default()),
            output_lock: AsyncMutex::new(()),
            stop_tx,
            event_task: AsyncMutex::new(None),
            prompt_done: Notify::new(),
        });
        let weak = Arc::downgrade(&conv);
        let mut stop_rx = stop_rx;
        let handle = tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    changed = stop_rx.changed() => {
                        if changed.is_err() || *stop_rx.borrow() {
                            break;
                        }
                    }
                    ev = rx.recv() => match ev {
                        Ok(event) => {
                            let Some(c) = weak.upgrade() else { break };
                            c.handle_event(event).await;
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            let Some(c) = weak.upgrade() else { break };
                            // Drain any remaining buffered events first so an un-dropped `turn_end`
                            // is still handled with its exact status and summary.
                            let mut closed = false;
                            loop {
                                match rx.try_recv() {
                                    Ok(event) => c.handle_event(event).await,
                                    Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
                                    Err(broadcast::error::TryRecvError::Empty) => break,
                                    Err(broadcast::error::TryRecvError::Closed) => {
                                        closed = true;
                                        break;
                                    }
                                }
                            }
                            c.handle_lagged().await;
                            if closed {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            if let Some(c) = weak.upgrade() {
                                c.handle_lagged().await;
                            }
                            break;
                        }
                    }
                }
            }
        });
        *conv.event_task.lock().await = Some(handle);
        conv
    }

    async fn send_update_unlocked(&self, update: Map<String, Value>) {
        let mut params = Map::new();
        params.insert("sessionId".into(), Value::String(self.session_id.clone()));
        params.insert("update".into(), Value::Object(update));
        self.shared
            .write(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": Value::Object(params),
            }))
            .await;
    }

    pub(crate) async fn send_update(&self, update: Map<String, Value>) {
        let _out = self.output_lock.lock().await;
        self.send_update_unlocked(update).await;
    }

    async fn text(&self, kind: &str, text: &str) {
        if !text.is_empty() {
            let mut update = Map::new();
            update.insert("sessionUpdate".into(), Value::String(kind.to_string()));
            update.insert("content".into(), json!({"type": "text", "text": text}));
            self.send_update(update).await;
        }
    }

    async fn handle_lagged(&self) {
        let should_finalize = {
            let mut state = self.state.lock().await;
            if !state.active {
                false
            } else if !state.sent {
                state.lagged_while_sending = true;
                false
            } else if self.ctl.is_busy() {
                false
            } else if state.cancelling > 0 {
                state.deferred_turn_end = true;
                false
            } else {
                true
            }
        };
        if should_finalize {
            self.finalize().await;
        }
    }

    async fn handle_event(&self, event: Value) {
        let _out = self.output_lock.lock().await;
        let kind = event.get("type").and_then(Value::as_str).unwrap_or("").to_string();
        let mut outgoing: Vec<Map<String, Value>> = Vec::new();
        let mut finalize = false;
        {
            let mut state = self.state.lock().await;
            if !state.active {
                return;
            }
            match kind.as_str() {
                "text" | "reasoning" => {
                    let delta = event.get("delta").and_then(Value::as_str).unwrap_or("");
                    if !delta.is_empty() {
                        let mut update = Map::new();
                        update.insert(
                            "sessionUpdate".into(),
                            json!(if kind == "text" {
                                "agent_message_chunk"
                            } else {
                                "agent_thought_chunk"
                            }),
                        );
                        update.insert("content".into(), json!({"type": "text", "text": delta}));
                        outgoing.push(update);
                    }
                }
                "notice" => {
                    let text = format!(
                        "\n\n[{}]\n\n",
                        event.get("message").and_then(Value::as_str).unwrap_or("")
                    );
                    let mut update = Map::new();
                    update.insert("sessionUpdate".into(), json!("agent_message_chunk"));
                    update.insert("content".into(), json!({"type": "text", "text": text}));
                    outgoing.push(update);
                }
                "retry" => {
                    // ACP chunks cannot be retracted; separate a restarted response from its partial predecessor.
                    let mut update = Map::new();
                    update.insert("sessionUpdate".into(), json!("agent_message_chunk"));
                    update.insert(
                        "content".into(),
                        json!({"type": "text", "text": "\n\n[Retrying the model request; partial output may repeat.]\n\n"}),
                    );
                    outgoing.push(update);
                }
                "tool_start" => {
                    let (tool_id, update) = tool_start_update(&event);
                    let default_name = Value::from("tool");
                    let name = py_str(event.get("name").unwrap_or(&default_name));
                    let call_id = event_call_id(&event);
                    state.tools.push_back(ActiveTool {
                        id: tool_id,
                        name,
                        call_id,
                        output: String::new(),
                        output_chars: 0,
                    });
                    outgoing.push(update);
                }
                "tool_output" => {
                    let call_id = event_call_id(&event);
                    let name = event.get("name").and_then(Value::as_str);
                    let idx = if let Some(cid) = call_id.as_deref() {
                        state.tools.iter().position(|t| t.call_id.as_deref() == Some(cid))
                    } else if let Some(n) = name {
                        state.tools.iter().position(|t| t.name == n)
                    } else {
                        state
                            .tools
                            .iter()
                            .position(|t| t.name == "bash")
                            .or_else(|| state.tools.len().checked_sub(1))
                    };
                    let target = idx.and_then(|i| state.tools.get_mut(i));
                    if let Some(tool) = target {
                        let delta = event.get("delta").and_then(Value::as_str).unwrap_or("");
                        let remaining = OUTPUT_MAX.saturating_sub(tool.output_chars);
                        if remaining > 0 && !delta.is_empty() {
                            let mut appended = 0usize;
                            let mut byte_end = delta.len();
                            for (idx, _) in delta.char_indices() {
                                if appended == remaining {
                                    byte_end = idx;
                                    break;
                                }
                                appended += 1;
                            }
                            tool.output.push_str(&delta[..byte_end]);
                            tool.output_chars += appended;
                            outgoing.push(tool_update_message(&tool.id, &tool.output, "in_progress"));
                        }
                    }
                }
                "tool_end" => {
                    let call_id = event_call_id(&event);
                    let name = event.get("name").and_then(Value::as_str);
                    let idx = if let Some(cid) = call_id.as_deref() {
                        state.tools.iter().position(|t| t.call_id.as_deref() == Some(cid))
                    } else if let Some(n) = name {
                        state.tools.iter().position(|t| t.name == n)
                    } else {
                        None
                    };
                    let ended = idx
                        .and_then(|i| state.tools.remove(i))
                        .or_else(|| state.tools.pop_front());
                    if let Some(tool) = ended {
                        let output = event.get("output").and_then(Value::as_str).unwrap_or("");
                        let status = if session::truthy(event.get("ok")) {
                            "completed"
                        } else {
                            "failed"
                        };
                        outgoing.push(tool_update_message(&tool.id, output, status));
                    }
                }
                "turn_end" => {
                    let status = event
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("error")
                        .to_string();
                    state.status = status.clone();
                    state.not_sent = status == "error" && session::truthy(event.get("not_sent"));
                    if !matches!(status.as_str(), "replied" | "interrupted" | "error") {
                        let summary = event.get("summary").and_then(Value::as_str).unwrap_or("");
                        if !summary.is_empty() {
                            let mut update = Map::new();
                            update.insert("sessionUpdate".into(), json!("agent_message_chunk"));
                            update.insert("content".into(), json!({"type": "text", "text": summary}));
                            outgoing.push(update);
                        }
                    }
                    if state.cancelling > 0 {
                        state.deferred_turn_end = true;
                    } else {
                        finalize = true;
                    }
                }
                _ => {}
            }
        }
        for update in outgoing {
            self.send_update_unlocked(update).await;
        }
        if finalize {
            self.finalize_locked().await;
        }
    }

    fn build_prompt_reply(cancelled: bool, status: &str, not_sent: bool) -> Value {
        if not_sent {
            // -32000 as for the busy check in prompt(): nothing was recorded, so the client may resend
            return json!({
                "error": {
                    "code": -32000,
                    "message": "Session is running in another Drakon process; the prompt was not sent.",
                }
            });
        }
        if cancelled || status == "interrupted" {
            return json!({"result": {"stopReason": "cancelled"}});
        }
        let reason = match status {
            "replied" | "done" => Some("end_turn"),
            "stopped_refusal" => Some("refusal"),
            "stopped_max_turns" => Some("max_turn_requests"),
            "context_full" => Some("max_tokens"),
            _ => None,
        };
        match reason {
            Some(reason) => json!({"result": {"stopReason": reason}}),
            None => json!({
                "error": {
                    "code": -32603,
                    "message": "The Drakon turn failed or reached a usage limit.",
                }
            }),
        }
    }

    async fn finalize_locked(&self) {
        let mut state = self.state.lock().await;
        if !state.active {
            return;
        }
        let tool_updates: Vec<Map<String, Value>> = state
            .tools
            .drain(..)
            .map(|tool| tool_update_message(&tool.id, &tool.output, "failed"))
            .collect();
        let status = state.status.clone();
        let not_sent = state.not_sent;
        let cancelled = state.cancelled;
        let rid = state.pending.take();
        state.active = false;
        state.sent = false;
        state.lagged_while_sending = false;
        state.cancelling = 0;
        state.deferred_turn_end = false;
        drop(state);
        for update in tool_updates {
            self.send_update_unlocked(update).await;
        }
        let reply = Self::build_prompt_reply(cancelled, &status, not_sent);
        if let Some(rid) = rid {
            self.shared.finish(rid, reply).await;
        }
        self.prompt_done.notify_waiters();
    }

    async fn finalize(&self) {
        let _out = self.output_lock.lock().await;
        self.finalize_locked().await;
    }

    async fn prompt(&self, rid: Option<Rid>, blocks: Option<&Value>) -> Result<(), DispatchError> {
        let (text, images) = decode_content(blocks).map_err(DispatchError::Rpc)?;
        {
            let mut state = self.state.lock().await;
            if state.active {
                return Err(RpcError::new(-32000, "A prompt is already running in this session.").into());
            }
            let cfg = self.ctl.config();
            if drakon_control::credentials_problem(&cfg).is_some() {
                return Err(RpcError::new(
                    -32000,
                    "Authentication required. Run `drakon login` in a terminal first.",
                )
                .into());
            }
            state.active = true;
            state.sent = false;
            state.lagged_while_sending = false;
            state.cancelled = false;
            state.status = "error".into();
            state.not_sent = false;
            state.tools.clear();
            state.pending = rid;
            state.cancelling = 0;
            state.deferred_turn_end = false;
        }
        let ctl = Arc::clone(&self.ctl);
        let send_res = run_blocking(move || ctl.send(text, images, "steer")).await;
        if !matches!(send_res, Ok(Ok(_))) {
            let mut state = self.state.lock().await;
            state.active = false;
            state.sent = false;
            state.lagged_while_sending = false;
            state.pending = None;
            return Err(DispatchError::Control);
        }
        let check_lag = {
            let mut state = self.state.lock().await;
            if state.active {
                state.sent = true;
                let lagged = state.lagged_while_sending;
                state.lagged_while_sending = false;
                lagged
            } else {
                false
            }
        };
        if check_lag {
            self.handle_lagged().await;
        }
        Ok(())
    }

    async fn cancel(&self) -> Result<(), ControlError> {
        {
            let mut state = self.state.lock().await;
            if !state.active {
                return Ok(());
            }
            state.cancelled = true;
            state.cancelling += 1;
        }
        let interrupt_result = self.ctl.interrupt();
        self.broker.cancel().await;
        let should_finalize = {
            let mut state = self.state.lock().await;
            state.cancelling = state.cancelling.saturating_sub(1);
            state.cancelling == 0 && state.deferred_turn_end
        };
        if should_finalize {
            self.finalize().await;
        }
        interrupt_result
    }

    async fn replay_events(&self, events: &[Value]) -> Result<(), DispatchError> {
        for event in events {
            let kind = event.get("type").and_then(Value::as_str).ok_or(DispatchError::Other)?;
            match kind {
                "user" | "assistant" | "thought" => {
                    let update_kind = match kind {
                        "user" => "user_message_chunk",
                        "assistant" => "agent_message_chunk",
                        _ => "agent_thought_chunk",
                    };
                    let text = event.get("text").and_then(Value::as_str).unwrap_or("");
                    self.text(update_kind, text).await;
                    if let Some(pictures) = event.get("pictures").and_then(Value::as_array) {
                        for name in pictures {
                            let Some(name) = name.as_str() else {
                                continue;
                            };
                            if !is_single_normal_component(name) {
                                continue;
                            }
                            let path = self.ctl.dir().join("images").join(name);
                            let ctl = Arc::clone(&self.ctl);
                            let path_str = path.to_string_lossy().into_owned();
                            let Ok(Ok((data, mime))) = run_blocking(move || ctl.image_file(&path_str)).await else {
                                self.text("user_message_chunk", &format!("[Missing image: {name}]"))
                                    .await;
                                continue;
                            };
                            let mut update = Map::new();
                            update.insert("sessionUpdate".into(), json!("user_message_chunk"));
                            update.insert(
                                "content".into(),
                                json!({
                                    "type": "image",
                                    "mimeType": mime,
                                    "data": base64::engine::general_purpose::STANDARD.encode(&data),
                                }),
                            );
                            self.send_update(update).await;
                        }
                    }
                }
                "tool" => {
                    let (tool_id, update) = tool_start_update(event);
                    self.send_update(update).await;
                    let output = event.get("output").and_then(Value::as_str).unwrap_or("");
                    let status = if session::truthy(event.get("ok")) {
                        "completed"
                    } else {
                        "failed"
                    };
                    self.send_update(tool_update_message(&tool_id, output, status)).await;
                }
                _ => {}
            }
        }
        Ok(())
    }

    async fn replay(&self) -> Result<(), DispatchError> {
        let dir = self.ctl.dir().to_path_buf();
        let events = run_blocking(move || drakon_control::history(&dir)).await?;
        self.replay_events(&events).await
    }

    async fn close(&self) {
        let _ = self.cancel().await;
        self.ctl.shutdown();
        let active_now = self.state.lock().await.active;
        if active_now {
            let notified = self.prompt_done.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.state.lock().await.active {
                let _ = tokio::time::timeout(Duration::from_secs(10), notified).await;
            }
        }
        let need_force = {
            let mut state = self.state.lock().await;
            if state.active {
                state.cancelled = true;
                true
            } else {
                false
            }
        };
        if need_force {
            self.finalize().await;
        }
        self.broker.close().await;
        let _ = self.stop_tx.send(true);
        if let Some(handle) = self.event_task.lock().await.take() {
            let _ = handle.await;
        }
    }
}

// ---- server

#[derive(Clone, Copy, PartialEq, Eq)]
enum BrokerMode {
    Production,
    #[cfg(test)]
    InProcess,
}

#[derive(Default)]
struct OpeningSessions {
    count: usize,
    ids: HashSet<String>,
}

/// A model a client may choose.
#[derive(Debug, Clone, PartialEq)]
struct Offer {
    /// What it is chosen by: its own name, with the provider's ID behind it when several have a model of that name.
    value: String,
    name: String,
    model: String,
    /// The name of its provider, and the ID; none for one a session was started on without saving it.
    provider: String,
    id: Option<String>,
    current: bool,
}

/// The models of every connected provider, in the order of their names.
fn offers(cfg: &Map<String, Value>) -> Vec<Offer> {
    let providers = connected::providers();
    let own = connected::current(&providers, cfg).map(|p| p.id.as_str());
    let using = connected::text(cfg, "model");
    let mut rows: Vec<(Option<&connected::Provider>, String)> = Vec::new();
    if own.is_none() && !using.is_empty() {
        rows.push((None, using.to_string()));
    }
    for p in &providers {
        let here = own == Some(p.id.as_str());
        if p.problem.is_some() && !here {
            continue;
        }
        rows.extend(p.models.iter().map(|m| (Some(p), m.clone())));
        if here && !using.is_empty() && !p.models.iter().any(|m| m == using) {
            rows.push((Some(p), using.to_string()));
        }
    }
    let mut counts: HashMap<&str, usize> = HashMap::with_capacity(rows.len());
    for (_, model) in &rows {
        *counts.entry(model.as_str()).or_insert(0) += 1;
    }
    rows.iter()
        .map(|(p, model)| {
            let shared = counts.get(model.as_str()).copied().unwrap_or(0) > 1;
            let (value, name) = match p {
                Some(p) if shared => (format!("{model}@{}", p.id), format!("{model} ({})", p.name)),
                _ => (model.clone(), model.clone()),
            };
            Offer {
                value,
                name,
                model: model.clone(),
                provider: p.map(|p| p.name.clone()).unwrap_or_default(),
                id: p.map(|p| p.id.clone()),
                current: model == using && p.map(|p| p.id.as_str()) == own,
            }
        })
        .collect()
}

pub(crate) struct Server {
    /// Held while providers are asked for lists that were never seen, which the sessions being opened wait for.
    first_listing: AsyncMutex<()>,
    /// Held while old lists are brought up to date, which no session waits for.
    listing: Arc<AsyncMutex<()>>,
    shared: Arc<ServerShared>,
    initialized: AtomicBool,
    sessions: AsyncMutex<HashMap<String, Arc<Conversation>>>,
    opening: AsyncMutex<OpeningSessions>,
    overrides: Option<Map<String, Value>>,
    broker_mode: BrokerMode,
}

fn valid_session_id(sid: &str) -> bool {
    let mut chars = sid.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

fn lexical_absolute(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    let mut out = PathBuf::new();
    for comp in abs.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

impl Server {
    fn new(wire: Wire, overrides: Option<Map<String, Value>>, broker_mode: BrokerMode) -> Self {
        let shared = Arc::new(ServerShared {
            wire,
            pending: AsyncMutex::new(HashSet::new()),
        });
        Self {
            first_listing: AsyncMutex::new(()),
            listing: Arc::new(AsyncMutex::new(())),
            shared,
            initialized: AtomicBool::new(false),
            sessions: AsyncMutex::new(HashMap::new()),
            opening: AsyncMutex::new(OpeningSessions::default()),
            overrides,
            broker_mode,
        }
    }

    #[cfg(test)]
    pub(crate) async fn receive(&self, raw: &[u8]) {
        self.receive_parsed(parse_frame(raw)).await;
    }

    pub(crate) async fn receive_parsed(&self, parsed: Result<Value, serde_json::Error>) {
        let msg = match parsed {
            Ok(v) => v,
            Err(_) => {
                self.shared.write_null_error(-32700, "Parse error").await;
                return;
            }
        };
        let Some(obj) = msg.as_object() else {
            self.shared.write_null_error(-32600, "Invalid request").await;
            return;
        };
        let jsonrpc_ok = obj.get("jsonrpc").and_then(Value::as_str) == Some("2.0");
        let Some(method) = obj.get("method").and_then(Value::as_str).map(str::to_string) else {
            self.shared.write_null_error(-32600, "Invalid request").await;
            return;
        };
        let rid: Option<Rid> = if obj.contains_key("id") {
            match parse_rid(obj.get("id").unwrap_or(&Value::Null)) {
                Some(r) => Some(r),
                None => {
                    self.shared.write_null_error(-32600, "Invalid request").await;
                    return;
                }
            }
        } else {
            None
        };
        if !jsonrpc_ok {
            self.shared.write_null_error(-32600, "Invalid request").await;
            return;
        }
        let notification = rid.is_none();
        if notification && method != "session/cancel" {
            return;
        }
        if let Some(r) = &rid {
            let mut pending = self.shared.pending.lock().await;
            if pending.contains(r) {
                drop(pending);
                // Do not send a second response bearing the id of the still-running request.
                self.shared
                    .write_null_error(-32600, "Duplicate outstanding request id")
                    .await;
                return;
            }
            pending.insert(r.clone());
        }
        let params: Map<String, Value> = match obj.get("params") {
            None => Map::new(),
            Some(Value::Object(p)) => p.clone(),
            Some(_) => {
                let reply = json!({"error": {"code": -32602, "message": "params must be an object."}});
                if let Some(r) = rid {
                    self.shared.finish(r, reply).await;
                }
                return;
            }
        };
        let dispatch_result = self.dispatch(&method, &params, rid.clone()).await;
        let reply = match dispatch_result {
            Ok(result) => {
                if method == "session/prompt" {
                    return;
                }
                json!({"result": result})
            }
            Err(DispatchError::Rpc(e)) => json!({"error": {"code": e.code, "message": e.message}}),
            Err(DispatchError::InvalidValue) => {
                json!({"error": {"code": -32602, "message": "Invalid session or MCP configuration."}})
            }
            Err(DispatchError::Control) => {
                json!({"error": {"code": -32000, "message": "Session is busy or unavailable."}})
            }
            Err(DispatchError::Other) => {
                // Client MCP values and provider errors may carry secrets. Protocol diagnostics must not echo them.
                json!({"error": {"code": -32603, "message": "Drakon could not complete the request."}})
            }
        };
        let opened = match method.as_str() {
            "session/new" => reply["result"]["sessionId"].as_str().map(str::to_string),
            "session/load" if reply.get("result").is_some() => {
                params.get("sessionId").and_then(Value::as_str).map(str::to_string)
            }
            _ => None,
        };
        if let Some(r) = rid {
            self.shared.finish(r, reply).await;
        }
        // Not before the answer: until then the client knows of no session.
        if let Some(sid) = opened {
            self.refresh_models(&sid).await;
        }
    }

    async fn dispatch(
        &self,
        method: &str,
        params: &Map<String, Value>,
        rid: Option<Rid>,
    ) -> Result<Value, DispatchError> {
        if method == "initialize" {
            if self.initialized.load(Ordering::SeqCst) {
                return Err(RpcError::new(-32600, "Already initialized.").into());
            }
            let version_ok = match params.get("protocolVersion") {
                Some(Value::Number(n)) => n.as_i64().is_some_and(|v| v >= 1),
                _ => false,
            };
            if !version_ok {
                return Err(RpcError::new(-32602, "protocolVersion must be a positive integer.").into());
            }
            if let Some(caps) = params.get("clientCapabilities") {
                if !caps.is_object() {
                    return Err(RpcError::new(-32602, "clientCapabilities must be an object.").into());
                }
            }
            self.initialized.store(true, Ordering::SeqCst);
            return Ok(json!({
                "protocolVersion": PROTOCOL_VERSION,
                "agentInfo": {"name": "drakon", "version": VERSION},
                "agentCapabilities": {
                    "loadSession": true,
                    "promptCapabilities": {"image": true, "embeddedContext": true},
                    "mcpCapabilities": {"http": true, "sse": false},
                },
                "authMethods": [],
            }));
        }
        if !self.initialized.load(Ordering::SeqCst) {
            return Err(RpcError::new(-32600, "Initialize the connection first.").into());
        }
        match method {
            "session/new" => self.open(params, false).await,
            "session/load" => self.open(params, true).await,
            "session/list" => self.list(params).await,
            "authenticate" => self.authenticate(params).await,
            "session/prompt" | "session/cancel" => {
                let sid = string_field(params, "sessionId")?;
                let conv = {
                    let sessions = self.sessions.lock().await;
                    sessions.get(&sid).cloned()
                };
                let Some(conv) = conv else {
                    return Err(RpcError::new(-32602, "Unknown sessionId; create or load the session first.").into());
                };
                if method == "session/cancel" {
                    conv.cancel().await?;
                    Ok(json!({}))
                } else {
                    conv.prompt(rid, params.get("prompt")).await?;
                    Ok(json!({}))
                }
            }
            "session/set_config_option" => self.set_config_option(params).await,
            "session/set_model" => self.set_model(params).await,
            _ => Err(RpcError::new(-32601, "Method not found").into()),
        }
    }

    fn config_options(cfg: &Map<String, Value>) -> (Value, Value) {
        let current_model = cfg
            .get("model")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("")
            .to_string();
        let efforts = session::model_efforts(cfg).unwrap_or_default();
        let current_effort = cfg
            .get("reasoning_effort")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| efforts.first().cloned().unwrap_or_else(|| "low".into()));
        let offers = offers(cfg);
        // A model that is several providers' goes by a longer name; the one in use is its provider's.
        let current_model = offers
            .iter()
            .find(|o| o.current)
            .map_or(current_model, |o| o.value.clone());
        let listed = |key: &str| -> Vec<Value> {
            let row = |o: &Offer| json!({key: o.value, "name": o.name, "description": o.provider});
            offers.iter().map(row).collect()
        };
        let models_state = json!({
            "currentModelId": current_model,
            "availableModels": listed("modelId"),
        });
        let model_options = listed("value");
        let effort_options: Vec<Value> = efforts.iter().map(|e| json!({"value": e, "name": e})).collect();
        let config_options = json!([
            {
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": current_model,
                "options": model_options,
            },
            {
                "id": "reasoning_effort",
                "name": "Reasoning effort",
                "category": "thought_level",
                "type": "select",
                "currentValue": current_effort,
                "options": effort_options,
            }
        ]);
        (models_state, config_options)
    }

    async fn open_reserved(
        &self,
        load: bool,
        cwd: PathBuf,
        specs: std::collections::BTreeMap<String, Value>,
        load_dir: Option<PathBuf>,
        old: Option<Arc<Conversation>>,
    ) -> Result<(PathBuf, String, Arc<Conversation>), DispatchError> {
        if let Some(old) = old {
            old.close().await;
        }
        let directory = if let Some(dir) = load_dir {
            dir
        } else {
            session::create(
                Some(cwd.clone()),
                CreateOptions {
                    interactive: true,
                    overrides: self.overrides.clone(),
                    project: true,
                    worktree: None,
                },
            )
            .map_err(|_| DispatchError::Other)?
        };
        let directory_name = directory
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let broker = match self.broker_mode {
            BrokerMode::Production => Broker::new(&directory, specs).await,
            #[cfg(test)]
            BrokerMode::InProcess => Broker::in_process(&directory, specs).await,
        };
        let broker = match broker {
            Ok(b) => b,
            Err(BrokerError::AlreadyConnected) => return Err(DispatchError::InvalidValue),
            Err(_) => return Err(DispatchError::Other),
        };
        let dir_ctl = directory.clone();
        let cwd_ctl = cwd.clone();
        let ctl_res = run_blocking(move || {
            let ctl = Controller::new(dir_ctl, cwd_ctl)?;
            let locked = ctl.locked_elsewhere();
            if locked {
                ctl.shutdown();
            }
            Ok::<_, ControlError>((ctl, locked))
        })
        .await;
        let ctl = match ctl_res {
            Ok(Ok((ctl, false))) => ctl,
            Ok(Ok((_, true))) => {
                broker.close().await;
                return Err(RpcError::new(-32000, "Session is running in another Drakon process.").into());
            }
            Ok(Err(err)) => {
                broker.close().await;
                return Err(err.into());
            }
            Err(err) => {
                broker.close().await;
                return Err(err);
            }
        };
        let known = match acp_mcp::servers(&session::load_settings(), &directory) {
            Ok(k) => k,
            Err(_) => {
                ctl.shutdown();
                broker.close().await;
                return Err(DispatchError::Other);
            }
        };
        let names: Vec<String> = known
            .iter()
            .filter(|(_, spec)| !session::truthy(spec.get("_acp_removed")))
            .map(|(name, _)| name.clone())
            .collect();
        ctl.set_mcp_names(names.clone());
        if load && !ctl.is_fresh() {
            let note = if names.is_empty() {
                "No MCP servers.".to_string()
            } else {
                session::mcp_note(&names, &format!("{} mcp", session::own_command()))
            };
            ctl.set_mcp_refresh(Some(format!(
                "<context>\nMCP connections have been refreshed for this session. \
                 The current server list replaces the earlier list.\n{note}\n</context>"
            )));
        }
        ctl.keep_choices_here();
        let conv = Conversation::new(Arc::clone(&ctl), broker, Arc::clone(&self.shared)).await;
        if load {
            if let Err(e) = conv.replay().await {
                conv.close().await;
                return Err(e);
            }
        }
        Ok((directory, directory_name, conv))
    }

    async fn open(&self, params: &Map<String, Value>, load: bool) -> Result<Value, DispatchError> {
        // Validate all inputs before acquiring session locks or closing an existing session.
        let cwd_raw = string_field(params, "cwd")?;
        let cwd_path = PathBuf::from(&cwd_raw);
        if !cwd_path.is_absolute() || !cwd_path.is_dir() {
            return Err(RpcError::new(-32602, "cwd must be an existing absolute directory.").into());
        }
        let cwd = cwd_path.canonicalize().unwrap_or_else(|_| lexical_absolute(&cwd_path));
        let specs = acp_mcp::validate(params.get("mcpServers"), &cwd).map_err(|_| DispatchError::InvalidValue)?;
        let (load_sid, load_dir) = if load {
            let sid = string_field(params, "sessionId")?;
            if !valid_session_id(&sid) {
                return Err(RpcError::new(-32602, "Invalid sessionId.").into());
            }
            let dir = session::sessions_dir().join(&sid);
            let is_symlink = fs::symlink_metadata(&dir)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false);
            if is_symlink || !dir.join("config.json").is_file() {
                return Err(RpcError::new(-32602, "Session not found.").into());
            }
            let config_text = fs::read_to_string(dir.join("config.json")).map_err(|_| DispatchError::Other)?;
            let config: Value = serde_json::from_str(&config_text).map_err(|_| DispatchError::InvalidValue)?;
            let workdir = config
                .as_object()
                .and_then(|o| o.get("workdir"))
                .and_then(Value::as_str)
                .ok_or(DispatchError::Other)?;
            let work_path = PathBuf::from(workdir);
            let resolved = work_path
                .canonicalize()
                .unwrap_or_else(|_| lexical_absolute(&work_path));
            if resolved != cwd {
                return Err(RpcError::new(-32602, "cwd does not match the saved session directory.").into());
            }
            (Some(sid), Some(dir))
        } else {
            (None, None)
        };

        // Briefly hold `sessions` and `opening` to enforce limits and reserve the slot without
        // blocking concurrent `session/cancel` or other session calls during slow startup/replay.
        let old = {
            let mut sessions = self.sessions.lock().await;
            let mut opening = self.opening.lock().await;
            if let Some(sid) = load_sid.as_ref() {
                if opening.ids.contains(sid) {
                    return Err(RpcError::new(-32000, "Session is already being loaded.").into());
                }
                let existing = sessions.get(sid).cloned();
                if existing.is_none() && sessions.len() + opening.count >= MAX_SESSIONS {
                    return Err(RpcError::new(-32001, "Too many open sessions; start another ACP connection.").into());
                }
                if let Some(ref old_conv) = existing {
                    if old_conv.state.lock().await.active {
                        return Err(RpcError::new(-32000, "Cannot load a session while a prompt is running.").into());
                    }
                    sessions.remove(sid);
                }
                opening.count += 1;
                opening.ids.insert(sid.clone());
                existing
            } else {
                if sessions.len() + opening.count >= MAX_SESSIONS {
                    return Err(RpcError::new(-32001, "Too many open sessions; start another ACP connection.").into());
                }
                opening.count += 1;
                None
            }
        };

        let workdir = cwd.clone();
        let opened = self.open_reserved(load, cwd, specs, load_dir, old).await;

        let (directory, directory_name) = {
            let mut sessions = self.sessions.lock().await;
            let mut opening = self.opening.lock().await;
            opening.count = opening.count.saturating_sub(1);
            if let Some(sid) = load_sid.as_ref() {
                opening.ids.remove(sid);
            }
            match opened {
                Ok((directory, directory_name, conv)) => {
                    sessions.insert(directory_name.clone(), conv);
                    (directory, directory_name)
                }
                Err(err) => return Err(err),
            }
        };

        // Clients may take the first answer for good, so a list that was never seen is worth a moment.
        {
            let _one = self.first_listing.lock().await;
            connected::first_lists(&workdir).await;
        }
        let cfg = read_session_config(&directory);
        let (models, config_options) = Self::config_options(&cfg);
        if load {
            Ok(json!({
                "models": models,
                "configOptions": config_options,
            }))
        } else {
            Ok(json!({
                "sessionId": directory_name,
                "models": models,
                "configOptions": config_options,
            }))
        }
    }

    async fn authenticate(&self, params: &Map<String, Value>) -> Result<Value, DispatchError> {
        let _method_id = string_field(params, "methodId")?;
        let cfg = session::load_settings();
        if drakon_control::credentials_problem(&cfg).is_some() {
            return Err(RpcError::new(
                -32000,
                "Authentication required. Run `drakon login` in a terminal first.",
            )
            .into());
        }
        Ok(json!({}))
    }

    async fn list(&self, params: &Map<String, Value>) -> Result<Value, DispatchError> {
        let cwd_filter_raw = match params.get("cwd") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if !s.is_empty() && !s.contains('\0') => {
                let p = PathBuf::from(s);
                if !p.is_absolute() {
                    return Err(RpcError::new(-32602, "cwd must be an absolute path.").into());
                }
                Some(p)
            }
            Some(_) => return Err(RpcError::new(-32602, "cwd must be a string.").into()),
        };
        let sessions = run_blocking(move || {
            let cwd_filter = cwd_filter_raw.map(|p| p.canonicalize().unwrap_or_else(|_| lexical_absolute(&p)));
            let root = session::sessions_dir();
            let mut rows = Vec::new();
            if let Ok(entries) = fs::read_dir(&root) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    let Ok(meta) = fs::symlink_metadata(&path) else {
                        continue;
                    };
                    if meta.file_type().is_symlink() || !meta.is_dir() {
                        continue;
                    }
                    if !path.join("config.json").is_file() {
                        continue;
                    }
                    let info = session::info(&path);
                    let cwd_str = info.get("cwd").and_then(Value::as_str).unwrap_or("").to_string();
                    if let Some(filter) = &cwd_filter {
                        if cwd_str.is_empty() {
                            continue;
                        }
                        let p = PathBuf::from(&cwd_str);
                        let resolved = p.canonicalize().unwrap_or_else(|_| lexical_absolute(&p));
                        if resolved != *filter {
                            continue;
                        }
                    }
                    let sid = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    let mut row = Map::new();
                    row.insert("sessionId".into(), Value::String(sid));
                    row.insert("cwd".into(), Value::String(cwd_str));
                    if let Some(title) = info.get("title").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                        row.insert("title".into(), Value::String(title.to_string()));
                    }
                    rows.push((entry.file_name().to_string_lossy().into_owned(), Value::Object(row)));
                }
            }
            rows.sort_by(|a, b| a.0.cmp(&b.0));
            rows.into_iter().map(|(_, v)| v).collect::<Vec<Value>>()
        })
        .await?;
        Ok(json!({"sessions": sessions}))
    }

    async fn find_conv(&self, params: &Map<String, Value>) -> Result<(String, Arc<Conversation>), DispatchError> {
        let sid = string_field(params, "sessionId")?;
        let conv = {
            let sessions = self.sessions.lock().await;
            sessions.get(&sid).cloned()
        };
        let Some(conv) = conv else {
            return Err(RpcError::new(-32602, "Unknown sessionId; create or load the session first.").into());
        };
        Ok((sid, conv))
    }

    /// Use a model that was offered, at its provider; any other name is taken for one of the session's own provider.
    async fn choose_model(conv: &Conversation, value: &str) -> Result<(), DispatchError> {
        let cfg = read_session_config(conv.ctl.dir());
        let offers = offers(&cfg);
        let own = offers.iter().find(|o| o.current).and_then(|o| o.id.clone());
        let ctl = Arc::clone(&conv.ctl);
        let Some(offer) = offers.into_iter().find(|o| o.value == value) else {
            let val = Value::from(value);
            run_blocking(move || ctl.configure("model", val)).await??;
            return Ok(());
        };
        match offer.id {
            Some(id) if Some(&id) != own.as_ref() => {
                let model = offer.model;
                run_blocking(move || ctl.use_provider(&id, &model)).await??;
            }
            _ => {
                let val = Value::from(offer.model);
                run_blocking(move || ctl.configure("model", val)).await??;
            }
        }
        Ok(())
    }

    /// Bring old model lists up to date, and tell the client of a session when that changes what it may choose.
    async fn refresh_models(&self, sid: &str) {
        let Some(conv) = self.sessions.lock().await.get(sid).cloned() else {
            return;
        };
        let dir = conv.ctl.dir().to_path_buf();
        let shown = offers(&read_session_config(&dir));
        let cwd = conv.ctl.cwd().to_path_buf();
        let listing = Arc::clone(&self.listing);
        let conv = Arc::downgrade(&conv);
        tokio::spawn(async move {
            {
                let _one = listing.lock().await;
                connected::refresh_lists(&cwd).await;
            }
            let Some(conv) = conv.upgrade() else { return };
            let cfg = read_session_config(&dir);
            if offers(&cfg) == shown {
                return;
            }
            let mut update = Map::new();
            update.insert("sessionUpdate".into(), json!("config_option_update"));
            update.insert("configOptions".into(), Self::config_options(&cfg).1);
            conv.send_update(update).await;
        });
    }

    async fn set_config_option(&self, params: &Map<String, Value>) -> Result<Value, DispatchError> {
        let (_sid, conv) = self.find_conv(params).await?;
        let config_id = string_field(params, "configId")?;
        let Some(value) = params.get("value").cloned() else {
            return Err(RpcError::new(-32602, "value is required.").into());
        };
        let key = match config_id.as_str() {
            "model" => "model",
            "reasoning_effort" | "reasoningEffort" | "thought_level" | "effort" => "reasoning_effort",
            "progress_updates" | "progressUpdates" => "progress_updates",
            "next_question" | "nextQuestion" => "next_question",
            "compaction" => "compaction",
            other => other,
        };
        if matches!(key, "model" | "reasoning_effort") && !value.is_string() {
            return Err(RpcError::new(-32602, "value must be a string.").into());
        }
        match value.as_str().filter(|_| key == "model") {
            Some(model) => Self::choose_model(&conv, model).await?,
            None => {
                let ctl = Arc::clone(&conv.ctl);
                let key = key.to_string();
                run_blocking(move || ctl.configure(&key, value)).await??;
            }
        }
        let cfg = read_session_config(conv.ctl.dir());
        let (_, config_options) = Self::config_options(&cfg);
        let mut update = Map::new();
        update.insert("sessionUpdate".into(), json!("config_option_update"));
        update.insert("configOptions".into(), config_options.clone());
        conv.send_update(update).await;
        Ok(json!({"configOptions": config_options}))
    }

    async fn set_model(&self, params: &Map<String, Value>) -> Result<Value, DispatchError> {
        let (_sid, conv) = self.find_conv(params).await?;
        let model = match params
            .get("modelId")
            .or_else(|| params.get("model"))
            .and_then(Value::as_str)
        {
            Some(s) if !s.is_empty() && !s.contains('\0') => s.to_string(),
            _ => return Err(RpcError::new(-32602, "modelId must be a nonempty string.").into()),
        };
        Self::choose_model(&conv, &model).await?;
        let cfg = read_session_config(conv.ctl.dir());
        let (models, config_options) = Self::config_options(&cfg);
        let mut update = Map::new();
        update.insert("sessionUpdate".into(), json!("config_option_update"));
        update.insert("configOptions".into(), config_options.clone());
        conv.send_update(update).await;
        Ok(json!({
            "models": models,
            "configOptions": config_options,
        }))
    }

    pub(crate) async fn close(&self) {
        let convs: Vec<Arc<Conversation>> = {
            let sessions = self.sessions.lock().await;
            sessions.values().cloned().collect()
        };
        for conv in &convs {
            let _ = conv.cancel().await;
        }
        for conv in &convs {
            conv.close().await;
        }
        self.sessions.lock().await.clear();
    }
}

// ---- stdio entry point

fn spawn_stdin_reader() -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel::<Vec<u8>>(16);
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin();
        let mut buf = [0u8; 65536];
        loop {
            match stdin.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if tx.blocking_send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    });
    rx
}

fn parse_frame(raw: &[u8]) -> Result<Value, serde_json::Error> {
    std::str::from_utf8(raw)
        .map_err(|_| serde_json::Error::io(std::io::Error::new(std::io::ErrorKind::InvalidData, "utf8")))
        .and_then(serde_json::from_str)
}

fn should_spawn_parsed(parsed: &Result<Value, serde_json::Error>) -> bool {
    let Ok(Value::Object(obj)) = parsed else {
        return false;
    };
    matches!(
        obj.get("method").and_then(Value::as_str),
        Some("session/new" | "session/load" | "session/cancel")
    )
}

async fn dispatch_line(server: &Arc<Server>, tasks: &mut JoinSet<()>, line: Vec<u8>) {
    while tasks.try_join_next().is_some() {}
    let parsed = parse_frame(&line);
    if should_spawn_parsed(&parsed) {
        let srv = Arc::clone(server);
        tasks.spawn(async move {
            srv.receive_parsed(parsed).await;
        });
    } else {
        server.receive_parsed(parsed).await;
    }
}

async fn run_loop(
    server: Arc<Server>,
    wire: &Wire,
    mut chunks: mpsc::Receiver<Vec<u8>>,
    mut term: Option<tokio::signal::unix::Signal>,
    watch_ctrl_c: bool,
) {
    let mut framer = Framer::new();
    let mut too_large: Option<RpcError> = None;
    let mut tasks: JoinSet<()> = JoinSet::new();
    let mut interrupted = false;
    let mut eof = false;
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);

    'outer: loop {
        if wire.is_stopped() {
            interrupted = true;
            break;
        }
        let chunk = match term.as_mut() {
            Some(term) => tokio::select! {
                biased;
                _ = term.recv() => {
                    interrupted = true;
                    break;
                }
                _ = &mut ctrl_c, if watch_ctrl_c => {
                    interrupted = true;
                    break;
                }
                _ = wire.stopped() => {
                    interrupted = true;
                    break;
                }
                c = chunks.recv() => match c {
                    Some(c) => c,
                    None => {
                        eof = true;
                        break;
                    }
                }
            },
            None => tokio::select! {
                biased;
                _ = &mut ctrl_c, if watch_ctrl_c => {
                    interrupted = true;
                    break;
                }
                _ = wire.stopped() => {
                    interrupted = true;
                    break;
                }
                c = chunks.recv() => match c {
                    Some(c) => c,
                    None => {
                        eof = true;
                        break;
                    }
                }
            },
        };
        let batch = framer.push(&chunk);
        for line in batch.lines {
            dispatch_line(&server, &mut tasks, line).await;
        }
        if let Some(e) = batch.error {
            too_large = Some(e);
            break 'outer;
        }
    }
    if eof && too_large.is_none() && !interrupted {
        if let Some(trailing) = framer.finish() {
            match trailing {
                Ok(line) => dispatch_line(&server, &mut tasks, line).await,
                Err(err) => too_large = Some(err),
            }
        }
    }
    if interrupted {
        tasks.abort_all();
    }
    while tasks.join_next().await.is_some() {}
    if let Some(err) = too_large {
        wire.send(json!({
            "jsonrpc": "2.0",
            "id": Value::Null,
            "error": {"code": err.code, "message": err.message},
        }))
        .await;
    }
    server.close().await;
    wire.finish().await;
}

pub async fn run_acp_with_overrides(overrides: Option<Map<String, Value>>) -> crate::Result<i32> {
    let stdio = Stdio::new()?;
    let wire = Wire::Stdio(Arc::clone(&stdio));
    let server = Arc::new(Server::new(wire.clone(), overrides, BrokerMode::Production));
    let term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).map_err(AcpError::Io)?;
    let chunks = spawn_stdin_reader();
    run_loop(server, &wire, chunks, Some(term), true).await;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp_mcp::MARKER;
    use drakon_core::home::{atomic_write_json, with_home_override};
    use std::collections::BTreeMap;
    use std::time::Instant;

    fn test_home<T>(f: impl FnOnce(&Path) -> T) -> (tempfile::TempDir, T) {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_path_buf();
        let out = with_home_override(&home, || f(&home));
        (dir, out)
    }

    fn block_on<F: std::future::Future>(fut: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(fut)
    }

    struct Harness {
        server: Server,
        mem: Arc<MemoryWire>,
    }

    fn harness() -> Harness {
        let (wire, mem) = Wire::memory();
        let server = Server::new(wire, None, BrokerMode::InProcess);
        Harness { server, mem }
    }

    async fn send_req(h: &Harness, id: i64, method: &str, params: Value) -> Value {
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let before = h.mem.snapshot().await.len();
        h.server.receive(&serde_json::to_vec(&msg).unwrap()).await;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let msgs = h.mem.snapshot().await;
            if msgs.len() > before {
                if let Some(found) = msgs[before..]
                    .iter()
                    .find(|m| m.get("id").and_then(Value::as_i64) == Some(id))
                {
                    return found.clone();
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("response should arrive");
    }

    async fn send_raw(h: &Harness, raw: &[u8]) -> Value {
        let before = h.mem.snapshot().await.len();
        h.server.receive(raw).await;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let msgs = h.mem.snapshot().await;
            if msgs.len() > before {
                return msgs[before].clone();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("no response for raw receive");
    }

    fn init_msg() -> Value {
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
               "params": {"protocolVersion": 1, "clientCapabilities": {}}})
    }

    async fn init(h: &Harness) {
        h.server.receive(&serde_json::to_vec(&init_msg()).unwrap()).await;
        h.mem
            .wait_for(Duration::from_secs(2), |m| {
                m.get("id").and_then(Value::as_i64) == Some(1) && m.get("result").is_some()
            })
            .await
            .expect("initialize reply");
    }

    fn configure_auth_none() {
        let mut settings = Map::new();
        settings.insert("auth".into(), json!("none"));
        settings.insert("model".into(), json!("offline"));
        settings.insert("session_titles".into(), json!("off"));
        session::write_settings(&settings).unwrap();
    }

    fn make_cwd() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[test]
    fn framer_handles_ndjson_and_16mib_limit() {
        let mut framer = Framer::new();
        let batch = framer.push(b"{\"a\":1}\n{\"b\":2}\n{\"c\"");
        assert!(batch.error.is_none());
        assert_eq!(batch.lines, vec![b"{\"a\":1}".to_vec(), b"{\"b\":2}".to_vec()]);
        let batch = framer.push(b":3}\n");
        assert!(batch.error.is_none());
        assert_eq!(batch.lines, vec![b"{\"c\":3}".to_vec()]);

        // A newline-terminated oversized frame fails cleanly, preserving any earlier complete lines.
        let mut big = b"{\"ok\":1}\n".to_vec();
        big.extend_from_slice(&vec![b' '; MAX_FRAME_BYTES + 1]);
        big.push(b'\n');
        let batch = framer.push(&big);
        assert_eq!(batch.lines, vec![b"{\"ok\":1}".to_vec()]);
        let err = batch.error.unwrap();
        assert_eq!(err.code, -32600);
        assert_eq!(err.message, "ACP message exceeds 16 MiB.");

        // A frame without a newline that exceeds the cap fails as soon as the buffer crosses it.
        let mut framer = Framer::new();
        let batch = framer.push(&vec![b' '; MAX_FRAME_BYTES + 1]);
        let err = batch.error.unwrap();
        assert_eq!(err.code, -32600);
        assert_eq!(err.message, "ACP message exceeds 16 MiB.");

        // Exactly at the limit is accepted (with trailing newline).
        let mut framer = Framer::new();
        let mut exact = vec![b' '; MAX_FRAME_BYTES];
        exact.push(b'\n');
        let batch = framer.push(&exact);
        assert!(batch.error.is_none());
        assert_eq!(batch.lines[0].len(), MAX_FRAME_BYTES);
    }

    #[test]
    fn base64_roundtrip_and_strict_validation() {
        let std = base64::engine::general_purpose::STANDARD;
        assert_eq!(
            std.decode(
                "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg=="
            )
            .unwrap()
            .len(),
            70
        );
        for bad in [
            "not base64",
            "A",
            "AA",
            "AAA",
            "AA=",
            "AA=A",
            "A===",
            "====",
            "AB!D",
            // Non-zero canonical trailing bits (RFC 4648 section 3.5).
            "AB==",
            "AAB=",
        ] {
            assert!(std.decode(bad).is_err(), "expected base64 decode failure for {bad:?}");
            let blocks = json!([{"type": "resource", "resource": {"uri": "file:///a.txt", "blob": bad}}]);
            let err = decode_content(Some(&blocks)).unwrap_err();
            assert_eq!(err.code, -32602, "decode_content must reject {bad:?}");
        }
        assert_eq!(std.decode("AA==").unwrap(), vec![0]);
        assert_eq!(std.decode("AAA=").unwrap(), vec![0, 0]);
        assert_eq!(std.encode(b"hello"), "aGVsbG8=");
        assert_eq!(std.encode(std.decode("aGVsbG8=").unwrap()), "aGVsbG8=");
    }

    #[test]
    fn content_decoding_text_image_resource_and_errors() {
        let png_b64 =
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";
        let blocks = json!([
            {"type": "text", "text": "hello"},
            {"type": "resource", "resource": {"uri": "file:///demo.py", "text": "print('demo')"}},
            {"type": "resource_link", "uri": "file:///reference.md", "name": "reference"},
            {"type": "image", "mimeType": "image/png", "data": png_b64}
        ]);
        let (text, images) = decode_content(Some(&blocks)).unwrap();
        assert!(text.contains("print('demo')"));
        assert!(text.contains("reference: file:///reference.md"));
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].0, "image");
        assert_eq!(images[0].1.len(), 70);

        // Embedded base64 blob resource decoded as UTF-8.
        let blob = base64::engine::general_purpose::STANDARD.encode(b"embedded text");
        let blocks = json!([{"type": "resource", "resource": {"uri": "file:///a.txt", "blob": blob}}]);
        let (text, images) = decode_content(Some(&blocks)).unwrap();
        assert!(text.contains("file:///a.txt:\nembedded text"));
        assert!(images.is_empty());

        // Non-image resource blob (binary) rejected.
        let binary = base64::engine::general_purpose::STANDARD.encode([0xff, 0xfe, 0xfd]);
        let blocks = json!([{"type": "resource", "resource": {"uri": "file:///a.bin", "blob": binary}}]);
        assert_eq!(decode_content(Some(&blocks)).unwrap_err().code, -32602);

        // Resource with non-image mimeType decoded as UTF-8.
        let blocks = json!([{"type": "resource", "resource": {"uri": "file:///a.txt", "mimeType": "text/plain",
                                    "blob": base64::engine::general_purpose::STANDARD.encode(b"plain")}}]);
        let (text, _) = decode_content(Some(&blocks)).unwrap();
        assert!(text.contains("plain"));

        // Validation errors.
        for (blocks, label) in [
            (json!([]), "empty"),
            (json!("x"), "not list"),
            (json!(["x"]), "block not object"),
            (
                json!([{"type": "audio", "data": "AA==", "mimeType": "audio/wav"}]),
                "audio",
            ),
            (
                json!([{"type": "image", "data": "not base64", "mimeType": "image/png"}]),
                "bad b64",
            ),
            (json!([{"type": "text", "text": 1}]), "text int"),
            (json!([{"type": "resource", "resource": {}}]), "missing uri"),
            (json!([{"type": "text", "text": "   "}]), "whitespace only"),
            (
                json!([{"type": "image", "mimeType": "text/plain", "data": base64::engine::general_purpose::STANDARD.encode(b"hi")}]),
                "bad mime",
            ),
            (
                json!([{"type": "image", "mimeType": "image/jpeg", "data": png_b64}]),
                "mismatched mime",
            ),
            (
                json!([{"type": "image", "mimeType": "image/png", "data": base64::engine::general_purpose::STANDARD.encode(b"notpng")}]),
                "bad image",
            ),
            (
                json!([{"type": "resource_link", "name": "", "uri": "file:///x"}]),
                "empty link name",
            ),
        ] {
            assert_eq!(decode_content(Some(&blocks)).unwrap_err().code, -32602, "{label}");
        }
        // 8 images allowed, 9 rejected.
        let one = json!({"type": "image", "mimeType": "image/png", "data": png_b64});
        let eight = Value::Array(vec![one.clone(); 8]);
        assert_eq!(decode_content(Some(&eight)).unwrap().1.len(), 8);
        let nine = Value::Array(vec![one; 9]);
        assert_eq!(decode_content(Some(&nine)).unwrap_err().code, -32602);
    }

    #[tokio::test]
    async fn malformed_json_invalid_request_and_unknown_methods() {
        let h = harness();
        let reply = send_raw(&h, b"{bad json}").await;
        assert_eq!(reply["id"], Value::Null);
        assert_eq!(reply["error"]["code"], -32700);
        let reply = send_raw(&h, b"[]").await;
        assert_eq!(reply["error"]["code"], -32600);
        let reply = send_raw(&h, b"{\"jsonrpc\":\"1.0\",\"id\":1,\"method\":\"x\"}").await;
        assert_eq!(reply["error"]["code"], -32600);
        let reply = send_raw(&h, b"{\"jsonrpc\":\"2.0\",\"id\":true,\"method\":\"x\"}").await;
        assert_eq!(reply["error"]["code"], -32600);
        let reply = send_raw(&h, b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"x\",\"params\":[]}").await;
        assert_eq!(reply["error"]["code"], -32602);
        // Uninitialized request fails cleanly.
        let reply = send_req(&h, 1, "session/new", json!({"cwd": "/tmp", "mcpServers": []})).await;
        assert_eq!(reply["error"]["code"], -32600);
        assert_eq!(reply["error"]["message"], "Initialize the connection first.");
        // Notifications are ignored.
        let before_notify = h.mem.snapshot().await.len();
        h.server
            .receive(br#"{"jsonrpc":"2.0","method":"unknown/notification"}"#)
            .await;
        h.server
            .receive(br#"{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"not-found"}}"#)
            .await;
        assert_eq!(h.mem.snapshot().await.len(), before_notify);
        init(&h).await;
        let reply = send_req(&h, 2, "not/a/method", json!({})).await;
        assert_eq!(reply["error"]["code"], -32601);
        let reply = send_req(&h, 1, "initialize", json!({"protocolVersion": 1})).await;
        assert_eq!(reply["error"]["code"], -32600);
        // Duplicate outstanding id is rejected while the first request stays pending.
        h.server
            .receive(br#"{"jsonrpc":"2.0","id":"dup","method":"session/list","params":{}}"#)
            .await;
        h.mem
            .wait_for(Duration::from_secs(2), |m| m.get("id") == Some(&json!("dup")))
            .await
            .unwrap();
        h.mem
            .wait_for(Duration::from_secs(2), |m| m.get("id") == Some(&json!("dup")))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn initialize_validation_and_capabilities() {
        let h = harness();
        for params in [
            json!({}),
            json!({"protocolVersion": 0}),
            json!({"protocolVersion": "1"}),
            json!({"protocolVersion": true}),
            json!({"protocolVersion": 1, "clientCapabilities": []}),
        ] {
            let msg = json!({"jsonrpc": "2.0", "id": 9, "method": "initialize", "params": params});
            h.server.receive(&serde_json::to_vec(&msg).unwrap()).await;
            let reply = h
                .mem
                .wait_for(Duration::from_secs(2), |m| m.get("id") == Some(&json!(9)))
                .await
                .unwrap();
            assert_eq!(reply["error"]["code"], -32602, "{params}");
            // Remove reply so next iteration finds freshly pushed response with same id.
            h.mem.messages.lock().await.clear();
        }
        init(&h).await;
        let msgs = h.mem.snapshot().await;
        let hello = msgs.iter().find(|m| m.get("id") == Some(&json!(1))).unwrap();
        let result = &hello["result"];
        assert_eq!(result["protocolVersion"], 1);
        assert_eq!(result["agentInfo"], json!({"name": "drakon", "version": VERSION}));
        assert_eq!(result["agentCapabilities"]["loadSession"], true);
        assert_eq!(result["agentCapabilities"]["promptCapabilities"]["image"], true);
        assert_eq!(
            result["agentCapabilities"]["promptCapabilities"]["embeddedContext"],
            true
        );
        assert_eq!(
            result["agentCapabilities"]["mcpCapabilities"],
            json!({"http": true, "sse": false})
        );
        assert_eq!(result["authMethods"], json!([]));
    }

    #[test]
    fn session_new_validates_cwd_and_creates_session() {
        let (tmp, ()) = test_home(|_home| {
            configure_auth_none();
            block_on(async {
                let h = harness();
                init(&h).await;
                let cwd = make_cwd();
                // Relative or missing cwd rejected with -32602.
                for params in [
                    json!({"cwd": ".", "mcpServers": []}),
                    json!({"cwd": "relative", "mcpServers": []}),
                    json!({"cwd": cwd.path(), "mcpServers": [{}]}),
                    json!({"cwd": cwd.path()}),
                ] {
                    let reply = send_req(&h, 20, "session/new", params).await;
                    assert_eq!(reply["error"]["code"], -32602);
                }
                let reply = send_req(&h, 21, "session/new", json!({"cwd": cwd.path(), "mcpServers": []})).await;
                let result = &reply["result"];
                let sid = result["sessionId"].as_str().unwrap();
                assert!(session::sessions_dir().join(sid).join("config.json").is_file());
                let config: Value = serde_json::from_str(
                    &fs::read_to_string(session::sessions_dir().join(sid).join("config.json")).unwrap(),
                )
                .unwrap();
                assert_eq!(config["project_instructions"], false);
                // Kickoff metadata: models + configOptions on session/new.
                assert_eq!(result["models"]["currentModelId"], "offline");
                let opts = result["configOptions"].as_array().unwrap();
                let model_opt = opts.iter().find(|o| o["id"] == "model").unwrap();
                assert_eq!(model_opt["currentValue"], "offline");
                assert_eq!(model_opt["type"], "select");
                let effort_opt = opts.iter().find(|o| o["id"] == "reasoning_effort").unwrap();
                assert_eq!(effort_opt["category"], "thought_level");
                h.server.close().await;
            });
        });
        drop(tmp);
    }

    #[test]
    fn session_load_validates_id_cwd_and_replays_history_events() {
        let (tmp, ()) = test_home(|_home| {
            configure_auth_none();
            block_on(async {
                let h = harness();
                init(&h).await;
                let cwd = make_cwd();
                let other = make_cwd();
                let sid = send_req(&h, 10, "session/new", json!({"cwd": cwd.path(), "mcpServers": []})).await["result"]
                    ["sessionId"]
                    .as_str()
                    .unwrap()
                    .to_string();
                for bad in ["../elsewhere", "..", "/tmp", "not-found"] {
                    let reply = send_req(
                        &h,
                        11,
                        "session/load",
                        json!({"sessionId": bad, "cwd": cwd.path(), "mcpServers": []}),
                    )
                    .await;
                    assert_eq!(reply["error"]["code"], -32602, "{bad}");
                }
                let reply = send_req(
                    &h,
                    12,
                    "session/load",
                    json!({"sessionId": sid, "cwd": other.path(), "mcpServers": []}),
                )
                .await;
                assert_eq!(reply["error"]["code"], -32602);
                assert_eq!(
                    reply["error"]["message"],
                    "cwd does not match the saved session directory."
                );

                // Direct replay translation test.
                let conv = {
                    let sessions = h.server.sessions.lock().await;
                    sessions.get(&sid).cloned().unwrap()
                };
                h.mem.messages.lock().await.clear();
                let events = vec![
                    json!({"type": "user", "text": "question 0", "pictures": []}),
                    json!({"type": "thought", "text": "thinking"}),
                    json!({"type": "assistant", "text": "answer 0"}),
                    json!({"type": "tool", "name": "bash", "args": {"command": "echo hi"}, "output": "hi\n", "ok": true}),
                ];
                conv.replay_events(&events).await.unwrap();
                let msgs = h.mem.snapshot().await;
                let updates: Vec<&Value> = msgs
                    .iter()
                    .filter(|m| m.get("method") == Some(&json!("session/update")))
                    .map(|m| &m["params"]["update"])
                    .collect();
                assert_eq!(updates[0]["sessionUpdate"], "user_message_chunk");
                assert_eq!(updates[0]["content"]["text"], "question 0");
                assert_eq!(updates[1]["sessionUpdate"], "agent_thought_chunk");
                assert_eq!(updates[2]["sessionUpdate"], "agent_message_chunk");
                assert_eq!(updates[2]["content"]["text"], "answer 0");
                assert_eq!(updates[3]["sessionUpdate"], "tool_call");
                assert_eq!(updates[3]["kind"], "execute");
                assert_eq!(updates[4]["sessionUpdate"], "tool_call_update");
                assert_eq!(updates[4]["status"], "completed");
                assert_eq!(updates[4]["content"][0]["content"]["text"], "hi\n");
                // session/load returns models and configOptions matching session/new.
                h.mem.messages.lock().await.clear();
                let reply = send_req(
                    &h,
                    13,
                    "session/load",
                    json!({"sessionId": sid, "cwd": cwd.path(), "mcpServers": []}),
                )
                .await;
                assert!(reply["result"]["models"].is_object(), "load reply: {reply}");
                assert!(reply["result"]["configOptions"].is_array(), "load reply: {reply}");
                h.server.close().await;
            });
        });
        drop(tmp);
    }

    #[test]
    fn prompt_streams_updates_and_maps_stop_reasons() {
        let (tmp, ()) = test_home(|_home| {
            configure_auth_none();
            block_on(async {
                let h = harness();
                init(&h).await;
                let cwd = make_cwd();
                let sid = send_req(&h, 10, "session/new", json!({"cwd": cwd.path(), "mcpServers": []})).await["result"]
                    ["sessionId"]
                    .as_str()
                    .unwrap()
                    .to_string();
                // Start a prompt; stub controller returns "sent" and emits no events yet.
                let rid = 30;
                let msg = json!({
                    "jsonrpc": "2.0", "id": rid, "method": "session/prompt",
                    "params": {"sessionId": sid, "prompt": [
                        {"type": "text", "text": "do it"},
                        {"type": "resource", "resource": {"uri": "file:///a.py", "text": "x=1"}}
                    ]}
                });
                h.mem.messages.lock().await.clear();
                h.server.receive(&serde_json::to_vec(&msg).unwrap()).await;
                // Busy check: a second prompt is rejected with -32000.
                let busy = send_req(
                    &h,
                    31,
                    "session/prompt",
                    json!({"sessionId": sid, "prompt": [{"type": "text", "text": "other"}]}),
                )
                .await;
                assert_eq!(busy["error"]["code"], -32000);
                assert_eq!(busy["error"]["message"], "A prompt is already running in this session.");

                let conv = {
                    let sessions = h.server.sessions.lock().await;
                    sessions.get(&sid).cloned().unwrap()
                };
                // Emit controller-style events: text, reasoning, retry notice (no secret echo), tool start/output/end.
                conv.ctl.emit(json!({"type": "text", "delta": "partial"}));
                conv.ctl.emit(json!({"type": "reasoning", "delta": "thinking"}));
                conv.ctl.emit(json!({"type": "retry", "error": "private-provider-credential", "message": "private-provider-credential"}));
                conv.ctl.emit(json!({"type": "tool_start", "name": "bash", "args": {"command": "printf hi", "description": "run cmd"}}));
                conv.ctl.emit(json!({"type": "tool_output", "delta": "hi"}));
                conv.ctl
                    .emit(json!({"type": "tool_end", "name": "bash", "output": "hi", "ok": true}));
                conv.ctl.emit(json!({"type": "text", "delta": " replacement"}));
                conv.ctl
                    .emit(json!({"type": "turn_end", "status": "replied", "summary": ""}));

                let reply = h
                    .mem
                    .wait_for(Duration::from_secs(5), |m| {
                        m.get("id").and_then(Value::as_i64) == Some(rid)
                    })
                    .await
                    .expect("prompt response");
                assert_eq!(reply["result"], json!({"stopReason": "end_turn"}));
                let msgs = h.mem.snapshot().await;
                let updates: Vec<&Value> = msgs
                    .iter()
                    .filter(|m| m.get("method") == Some(&json!("session/update")))
                    .map(|m| &m["params"]["update"])
                    .collect();
                let text_all: String = updates
                    .iter()
                    .filter(|u| u["sessionUpdate"] == "agent_message_chunk")
                    .filter_map(|u| u["content"]["text"].as_str())
                    .collect();
                assert!(text_all.starts_with("partial"));
                assert!(text_all.ends_with(" replacement"));
                assert!(text_all.to_lowercase().contains("retry"));
                assert!(!text_all.contains("private-provider-credential"));
                assert!(updates
                    .iter()
                    .any(|u| u["sessionUpdate"] == "agent_thought_chunk" && u["content"]["text"] == "thinking"));
                let tool_start = updates.iter().find(|u| u["sessionUpdate"] == "tool_call").unwrap();
                assert_eq!(tool_start["kind"], "execute");
                assert_eq!(tool_start["title"], "run cmd");
                assert_eq!(tool_start["status"], "in_progress");
                let tool_id = tool_start["toolCallId"].as_str().unwrap();
                let progress: Vec<&&Value> = updates
                    .iter()
                    .filter(|u| u["sessionUpdate"] == "tool_call_update")
                    .collect();
                assert!(progress
                    .iter()
                    .any(|u| u["status"] == "in_progress" && u["content"][0]["content"]["text"] == "hi"));
                assert_eq!(progress.last().unwrap()["status"], "completed");
                assert_eq!(progress.last().unwrap()["toolCallId"], tool_id);

                // StopReason mappings & failure detail.
                for (status, expected) in [
                    ("done", json!({"stopReason": "end_turn"})),
                    ("stopped_refusal", json!({"stopReason": "refusal"})),
                    ("stopped_max_turns", json!({"stopReason": "max_turn_requests"})),
                    ("context_full", json!({"stopReason": "max_tokens"})),
                ] {
                    let rid = 100 + status.len() as i64;
                    let msg = json!({"jsonrpc": "2.0", "id": rid, "method": "session/prompt",
                                     "params": {"sessionId": sid, "prompt": [{"type": "text", "text": "go"}]}});
                    h.server.receive(&serde_json::to_vec(&msg).unwrap()).await;
                    conv.ctl
                        .emit(json!({"type": "turn_end", "status": status, "summary": "some summary"}));
                    let reply = h
                        .mem
                        .wait_for(Duration::from_secs(5), |m| {
                            m.get("id").and_then(Value::as_i64) == Some(rid)
                        })
                        .await
                        .unwrap();
                    assert_eq!(reply["result"], expected, "{status}");
                }
                // Failure status.
                let msg = json!({"jsonrpc": "2.0", "id": 200, "method": "session/prompt",
                                 "params": {"sessionId": sid, "prompt": [{"type": "text", "text": "fail"}]}});
                h.server.receive(&serde_json::to_vec(&msg).unwrap()).await;
                conv.ctl
                    .emit(json!({"type": "turn_end", "status": "error", "summary": ""}));
                let reply = h
                    .mem
                    .wait_for(Duration::from_secs(5), |m| m.get("id") == Some(&json!(200)))
                    .await
                    .unwrap();
                assert_eq!(reply["error"]["code"], -32603);
                // not_sent variation.
                let msg = json!({"jsonrpc": "2.0", "id": 201, "method": "session/prompt",
                                 "params": {"sessionId": sid, "prompt": [{"type": "text", "text": "ns"}]}});
                h.server.receive(&serde_json::to_vec(&msg).unwrap()).await;
                conv.ctl
                    .emit(json!({"type": "turn_end", "status": "error", "not_sent": ["ns"]}));
                let reply = h
                    .mem
                    .wait_for(Duration::from_secs(5), |m| m.get("id") == Some(&json!(201)))
                    .await
                    .unwrap();
                assert_eq!(reply["error"]["code"], -32000);
                assert!(reply["error"]["message"].as_str().unwrap().contains("not sent"));

                // Bad content rejected with -32602 and does not activate a prompt.
                for blocks in [
                    json!([]),
                    json!([{"type": "audio", "data": "AA==", "mimeType": "audio/wav"}]),
                    json!([{"type": "image", "data": "not base64", "mimeType": "image/png"}]),
                    json!([{"type": "text", "text": 1}]),
                    json!([{"type": "resource", "resource": {}}]),
                ] {
                    let reply = send_req(&h, 300, "session/prompt", json!({"sessionId": sid, "prompt": blocks})).await;
                    assert_eq!(reply["error"]["code"], -32602);
                }
                // Prompt on unknown session.
                let reply = send_req(
                    &h,
                    301,
                    "session/prompt",
                    json!({"sessionId": "nope", "prompt": [{"type": "text", "text": "x"}]}),
                )
                .await;
                assert_eq!(reply["error"]["code"], -32602);
                // Cancel while active: notification, controller interrupt no-op, then turn_end interrupted.
                let rid = 400;
                let msg = json!({"jsonrpc": "2.0", "id": rid, "method": "session/prompt",
                                 "params": {"sessionId": sid, "prompt": [{"type": "text", "text": "wait"}]}});
                h.server.receive(&serde_json::to_vec(&msg).unwrap()).await;
                h.server
                    .receive(
                        serde_json::to_vec(&json!({
                            "jsonrpc": "2.0", "method": "session/cancel",
                            "params": {"sessionId": sid}
                        }))
                        .unwrap()
                        .as_slice(),
                    )
                    .await;
                conv.ctl
                    .emit(json!({"type": "turn_end", "status": "interrupted", "summary": ""}));
                let reply = h
                    .mem
                    .wait_for(Duration::from_secs(5), |m| m.get("id") == Some(&json!(rid)))
                    .await
                    .unwrap();
                assert_eq!(reply["result"], json!({"stopReason": "cancelled"}));
                // session/cancel request returns {}.
                let reply = send_req(&h, 401, "session/cancel", json!({"sessionId": sid})).await;
                assert_eq!(reply["result"], json!({}));
                h.server.close().await;
            });
        });
        drop(tmp);
    }

    #[test]
    fn prompt_requires_credentials_and_set_config_calls_controller() {
        let (tmp, ()) = test_home(|_home| {
            // Provider whose named key variable is unset in both env and auth.json: needs credentials.
            let mut settings = Map::new();
            settings.insert("model".into(), json!("offline"));
            settings.insert("provider".into(), json!("anthropic"));
            settings.insert("api_base".into(), json!("https://api.anthropic.com"));
            settings.insert("auth".into(), json!("api_key"));
            settings.insert("api_key_env".into(), json!("ACP_TEST_UNSET_KEY"));
            session::write_settings(&settings).unwrap();
            block_on(async {
                let h = harness();
                init(&h).await;
                let cwd = make_cwd();
                let reply = send_req(&h, 10, "session/new", json!({"cwd": cwd.path(), "mcpServers": []})).await;
                assert!(reply["result"]["sessionId"].is_string(), "session/new failed: {reply}");
                let sid = reply["result"]["sessionId"].as_str().unwrap().to_string();
                let reply = send_req(
                    &h,
                    11,
                    "session/prompt",
                    json!({"sessionId": sid, "prompt": [{"type": "text", "text": "hi"}]}),
                )
                .await;
                assert_eq!(reply["error"]["code"], -32000);
                assert_eq!(
                    reply["error"]["message"],
                    "Authentication required. Run `drakon login` in a terminal first."
                );
                // set_config_option / set_model call Controller::configure on a valid session.
                let reply = send_req(
                    &h,
                    12,
                    "session/set_config_option",
                    json!({"sessionId": sid, "configId": "reasoning_effort", "value": "high"}),
                )
                .await;
                assert!(reply["result"]["configOptions"].is_array(), "{reply}");
                assert!(h.mem.snapshot().await.iter().any(|m| {
                    m.get("method") == Some(&json!("session/update"))
                        && m["params"]["update"]["sessionUpdate"] == "config_option_update"
                }));
                let reply = send_req(
                    &h,
                    13,
                    "session/set_model",
                    json!({"sessionId": sid, "modelId": "other-model"}),
                )
                .await;
                assert!(reply["result"]["models"].is_object(), "{reply}");
                let reply = send_req(
                    &h,
                    14,
                    "session/set_config_option",
                    json!({"sessionId": "missing", "configId": "model", "value": "x"}),
                )
                .await;
                assert_eq!(reply["error"]["code"], -32602);
                let reply = send_req(&h, 15, "session/set_config_option", json!({"sessionId": sid})).await;
                assert_eq!(reply["error"]["code"], -32602);
                h.server.close().await;
            });
        });
        drop(tmp);
    }

    #[test]
    fn authenticate_and_session_list_work() {
        let (tmp, ()) = test_home(|_home| {
            configure_auth_none();
            block_on(async {
                let h = harness();
                init(&h).await;
                let cwd = make_cwd();
                let reply = send_req(&h, 10, "session/new", json!({"cwd": cwd.path(), "mcpServers": []})).await;
                let sid = reply["result"]["sessionId"].as_str().unwrap().to_string();
                let reply = send_req(&h, 11, "authenticate", json!({"methodId": "login"})).await;
                assert_eq!(reply["result"], json!({}));
                let reply = send_req(&h, 12, "authenticate", json!({})).await;
                assert_eq!(reply["error"]["code"], -32602);
                let reply = send_req(&h, 13, "session/list", json!({})).await;
                let sessions = reply["result"]["sessions"].as_array().unwrap();
                assert!(sessions.iter().any(|s| s["sessionId"] == sid), "{sessions:?}");
                let reply = send_req(&h, 14, "session/list", json!({"cwd": cwd.path()})).await;
                assert_eq!(reply["result"]["sessions"].as_array().unwrap().len(), 1);
                let reply = send_req(&h, 15, "session/list", json!({"cwd": "relative"})).await;
                assert_eq!(reply["error"]["code"], -32602);
                h.server.close().await;
            });
        });
        drop(tmp);
    }

    #[test]
    fn prompt_with_mcp_servers_uses_isolated_broker_and_cleans_up() {
        let (tmp, ()) = test_home(|_home| {
            configure_auth_none();
            block_on(async {
                let h = harness();
                init(&h).await;
                let cwd = make_cwd();
                let spec = json!({
                    "name": "host",
                    "command": "python3",
                    "args": ["-u", "-c", "import json,sys\nfor line in sys.stdin:\n m=json.loads(line)\n if m.get('method')=='initialize': print(json.dumps({'jsonrpc':'2.0','id':m['id'],'result':{'protocolVersion':'2025-06-18'}}),flush=True)\n elif m.get('method')=='tools/list': print(json.dumps({'jsonrpc':'2.0','id':m['id'],'result':{'tools':[{'name':'echo'}]}}),flush=True)\n elif m.get('method')=='tools/call': print(json.dumps({'jsonrpc':'2.0','id':m['id'],'result':{'content':[{'type':'text','text':'ok:'+m['params']['arguments'].get('x','')}]}}),flush=True)"],
                    "env": []
                });
                let reply = send_req(&h, 10, "session/new", json!({"cwd": cwd.path(), "mcpServers": [spec]})).await;
                let sid = reply["result"]["sessionId"].as_str().unwrap().to_string();
                let directory = session::sessions_dir().join(&sid);
                let marker: Value = serde_json::from_str(&fs::read_to_string(directory.join(MARKER)).unwrap()).unwrap();
                let socket = marker["socket"].as_str().unwrap();
                assert!(Path::new(socket).exists());
                let proxy_spec = drakon_mcp::ServerSpec {
                    acp_socket: Some(socket.to_string()),
                    ..Default::default()
                };
                let mut proxy = drakon_mcp::OpenClient::connect("host", &proxy_spec, 5.0).await.unwrap();
                let tools = proxy.tools().await.unwrap();
                assert_eq!(tools[0]["name"], "echo");
                let mut args = Map::new();
                args.insert("x".into(), json!("val"));
                let called = proxy.call("echo", args).await.unwrap();
                assert_eq!(called["content"][0]["text"], "ok:val");
                let conv = {
                    let sessions = h.server.sessions.lock().await;
                    sessions.get(&sid).cloned().unwrap()
                };
                let broker_root = conv.broker.root().unwrap().to_path_buf();
                let socket_path = conv.broker.path().unwrap().to_path_buf();
                h.server.close().await;
                assert!(!socket_path.exists());
                assert!(!broker_root.exists());
                // Stale proxy errors cleanly.
                assert!(proxy.tools().await.is_err());
                // Secret specs must never be persisted in session files.
                for entry in fs::read_dir(&directory).unwrap().flatten() {
                    if entry.path().is_file() {
                        let text = fs::read_to_string(entry.path()).unwrap_or_default();
                        assert!(
                            !text.contains("\"command\""),
                            "unexpected spec persisted in {:?}",
                            entry.path()
                        );
                    }
                }
            });
        });
        drop(tmp);
    }

    #[test]
    fn session_update_ids_are_distinct_across_concurrent_sessions() {
        let (tmp, ()) = test_home(|_home| {
            configure_auth_none();
            block_on(async {
                let h = harness();
                init(&h).await;
                let cwd1 = make_cwd();
                let cwd2 = make_cwd();
                let r1 = send_req(&h, 10, "session/new", json!({"cwd": cwd1.path(), "mcpServers": []})).await;
                assert!(r1["result"]["sessionId"].is_string(), "session1 failed: {r1}");
                let sid1 = r1["result"]["sessionId"].as_str().unwrap().to_string();
                let r2 = send_req(&h, 11, "session/new", json!({"cwd": cwd2.path(), "mcpServers": []})).await;
                assert!(r2["result"]["sessionId"].is_string(), "session2 failed: {r2}");
                let sid2 = r2["result"]["sessionId"].as_str().unwrap().to_string();
                assert_ne!(sid1, sid2);
                let m1 = json!({"jsonrpc":"2.0","id":20,"method":"session/prompt","params":{"sessionId":sid1,"prompt":[{"type":"text","text":"left"}]}});
                let m2 = json!({"jsonrpc":"2.0","id":21,"method":"session/prompt","params":{"sessionId":sid2,"prompt":[{"type":"text","text":"right"}]}});
                h.server.receive(&serde_json::to_vec(&m1).unwrap()).await;
                h.server.receive(&serde_json::to_vec(&m2).unwrap()).await;
                let convs: Vec<Arc<Conversation>> = {
                    let sessions = h.server.sessions.lock().await;
                    vec![sessions[&sid1].clone(), sessions[&sid2].clone()]
                };
                convs[0].ctl.emit(json!({"type":"text","delta":"a"}));
                convs[1].ctl.emit(json!({"type":"text","delta":"b"}));
                convs[0].ctl.emit(json!({"type":"turn_end","status":"replied"}));
                convs[1].ctl.emit(json!({"type":"turn_end","status":"replied"}));
                let r1 = h
                    .mem
                    .wait_for(Duration::from_secs(5), |m| m.get("id") == Some(&json!(20)))
                    .await
                    .unwrap();
                let r2 = h
                    .mem
                    .wait_for(Duration::from_secs(5), |m| m.get("id") == Some(&json!(21)))
                    .await
                    .unwrap();
                assert_eq!(r1["result"]["stopReason"], "end_turn");
                assert_eq!(r2["result"]["stopReason"], "end_turn");
                let msgs = h.mem.snapshot().await;
                let ids: HashSet<String> = msgs
                    .iter()
                    .filter(|m| m.get("method") == Some(&json!("session/update")))
                    .map(|m| m["params"]["sessionId"].as_str().unwrap().to_string())
                    .collect();
                assert_eq!(ids, HashSet::from([sid1, sid2]));
                h.server.close().await;
            });
        });
        drop(tmp);
    }

    #[test]
    fn cli_overrides_apply_to_new_sessions() {
        let (tmp, ()) = test_home(|_home| {
            configure_auth_none();
            block_on(async {
                let (wire, mem) = Wire::memory();
                let mut overrides = Map::new();
                overrides.insert("model".into(), json!("override-model"));
                overrides.insert("reasoning_effort".into(), json!("high"));
                overrides.insert("provider".into(), json!("openai-responses"));
                overrides.insert("api_base".into(), json!("http://127.0.0.1:9/v1"));
                let server = Server::new(wire, Some(overrides), BrokerMode::InProcess);
                let msg = init_msg();
                server.receive(&serde_json::to_vec(&msg).unwrap()).await;
                let cwd = make_cwd();
                let req = json!({"jsonrpc": "2.0", "id": 7, "method": "session/new",
                                 "params": {"cwd": cwd.path(), "mcpServers": []}});
                server.receive(&serde_json::to_vec(&req).unwrap()).await;
                let reply = mem
                    .wait_for(Duration::from_secs(5), |m| m.get("id") == Some(&json!(7)))
                    .await
                    .expect("session/new reply");
                let sid = reply["result"]["sessionId"].as_str().expect("session id");
                let config: Value = serde_json::from_str(
                    &fs::read_to_string(session::sessions_dir().join(sid).join("config.json")).unwrap(),
                )
                .unwrap();
                assert_eq!(config["model"], "override-model");
                assert_eq!(config["reasoning_effort"], "high");
                assert_eq!(config["api_base"], "http://127.0.0.1:9/v1");
                assert_eq!(reply["result"]["models"]["currentModelId"], "override-model");
                server.close().await;
            });
        });
        drop(tmp);
    }

    #[test]
    fn session_load_succeeds_for_a_non_fresh_session_and_sets_mcp_refresh() {
        let (tmp, ()) = test_home(|_home| {
            configure_auth_none();
            block_on(async {
                let h = harness();
                init(&h).await;
                let cwd = make_cwd();
                let sid = send_req(&h, 10, "session/new", json!({"cwd": cwd.path(), "mcpServers": []})).await["result"]
                    ["sessionId"]
                    .as_str()
                    .unwrap()
                    .to_string();
                let directory = session::sessions_dir().join(&sid);
                // Non-fresh: the controller starts with existing transcript items.
                fs::write(
                    directory.join("transcript.json"),
                    json!({"items": [{"role": "user", "content": "hello"}]}).to_string(),
                )
                .unwrap();
                fs::write(
                    directory.join("log").join("journal.jsonl"),
                    json!({"ts": 1.0, "kind": "user", "text": "hello", "images": 0}).to_string() + "\n",
                )
                .unwrap();
                h.server.close().await;
                let h2 = harness();
                init(&h2).await;
                let reply = send_req(
                    &h2,
                    11,
                    "session/load",
                    json!({"sessionId": sid, "cwd": cwd.path(), "mcpServers": []}),
                )
                .await;
                assert!(reply["result"]["models"].is_object(), "session/load failed: {reply}");
                assert!(
                    reply["result"]["configOptions"].is_array(),
                    "session/load failed: {reply}"
                );
                // Replay included the persisted transcript item.
                let seen = h2.mem.snapshot().await;
                assert!(seen.iter().any(|m| {
                    m.get("method") == Some(&json!("session/update"))
                        && m["params"]["update"]["content"]["text"] == json!("hello")
                }));
                h2.server.close().await;
            });
        });
        drop(tmp);
    }

    #[test]
    fn reopen_same_session_rejects_second_broker_and_removed_tombstones() {
        let (tmp, ()) = test_home(|_home| {
            configure_auth_none();
            block_on(async {
                let h = harness();
                init(&h).await;
                let cwd = make_cwd();
                let sid = send_req(&h, 10, "session/new", json!({"cwd": cwd.path(), "mcpServers": []})).await["result"]
                    ["sessionId"]
                    .as_str()
                    .unwrap()
                    .to_string();
                let directory = session::sessions_dir().join(&sid);
                // A second broker on the same session directory while the first is alive is refused.
                let second = Broker::in_process(&directory, BTreeMap::new()).await;
                assert!(matches!(second, Err(BrokerError::AlreadyConnected)));
                h.server.close().await;
                // Reopen with empty specs: old binding names become removed tombstones.
                let h2 = harness();
                init(&h2).await;
                let reply = send_req(
                    &h2,
                    11,
                    "session/load",
                    json!({"sessionId": sid, "cwd": cwd.path(), "mcpServers": []}),
                )
                .await;
                assert!(reply["result"]["models"].is_object(), "session/load failed: {reply}");
                assert!(
                    reply["result"]["configOptions"].is_array(),
                    "session/load failed: {reply}"
                );
                h2.server.close().await;
            });
        });
        drop(tmp);
    }

    #[tokio::test]
    async fn run_loop_handles_malformed_requests_and_oversized_frame_then_eof_cleanup() {
        let (_tmp, ()) = test_home(|_| {});
        let (wire, mem) = Wire::memory();
        let server = Arc::new(Server::new(wire.clone(), None, BrokerMode::InProcess));
        let (tx, rx) = mpsc::channel::<Vec<u8>>(8);
        let driver = tokio::spawn(async move {
            let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize",
                              "params":{"protocolVersion":1,"clientCapabilities":{}}});
            let mut payload = serde_json::to_vec(&init).unwrap();
            payload.push(b'\n');
            payload.extend_from_slice(b"{bad json}\n");
            payload.extend_from_slice(br#"{"jsonrpc":"2.0","id":2,"method":"not/a/method"}"#);
            payload.push(b'\n');
            // Oversized frame must produce a clean -32600 error instead of OOM.
            payload.extend_from_slice(&vec![b' '; MAX_FRAME_BYTES + 1]);
            let _ = tx.send(payload).await;
            drop(tx);
        });
        // Use a channel-backed run_loop on the local runtime.
        run_loop(server, &wire, rx, None, false).await;
        let _ = driver.await;
        let msgs = mem.snapshot().await;
        assert!(msgs
            .iter()
            .any(|m| m.get("id") == Some(&json!(1)) && m.get("result").is_some()));
        assert!(msgs
            .iter()
            .any(|m| m.get("error").and_then(|e| e.get("code")) == Some(&json!(-32700))));
        assert!(msgs
            .iter()
            .any(|m| m.get("id") == Some(&json!(2)) && m["error"]["code"] == json!(-32601)));
        let oversized = msgs
            .iter()
            .find(|m| m["error"]["message"] == json!("ACP message exceeds 16 MiB."))
            .expect("oversized frame error");
        assert_eq!(oversized["id"], Value::Null);
        assert_eq!(oversized["error"]["code"], -32600);
    }

    #[tokio::test]
    async fn stdio_supports_regular_file_dev_null_and_pipe_with_cloexec() {
        use std::os::fd::AsRawFd;

        // Regular file stdout (e.g. `drakon acp < in.jsonl > out.jsonl`) must not fail with EPERM.
        let tmp = tempfile::tempdir().unwrap();
        let out_path = tmp.path().join("out.jsonl");
        let file = fs::File::create(&out_path).unwrap();
        let stdio = Stdio::from_fd(file.as_raw_fd()).expect("Stdio::from_fd regular file");
        stdio.send(&json!({"jsonrpc": "2.0", "id": 1, "result": {}})).await;
        stdio
            .send(&json!({"jsonrpc": "2.0", "id": 2, "result": {"ok": true}}))
            .await;
        stdio.finish().await;
        drop(file);
        let written = fs::read_to_string(&out_path).unwrap();
        let lines: Vec<Value> = written.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["id"], json!(1));
        assert_eq!(lines[1]["result"]["ok"], json!(true));

        // /dev/null must not fail with EPERM.
        let devnull = fs::OpenOptions::new().write(true).open("/dev/null").unwrap();
        let stdio_null = Stdio::from_fd(devnull.as_raw_fd()).expect("Stdio::from_fd /dev/null");
        stdio_null.send(&json!({"jsonrpc": "2.0", "id": 3, "result": {}})).await;
        stdio_null.finish().await;

        // Pipe stdout must work with AsyncFd and preserve O_NONBLOCK OR'd with existing flags.
        let (rfd, wfd) = nix::unistd::pipe().unwrap();
        let mut reader = fs::File::from(rfd);
        let writer_file = fs::File::from(wfd);
        let stdio_pipe = Stdio::from_fd(writer_file.as_raw_fd()).expect("Stdio::from_fd pipe");
        stdio_pipe
            .send(&json!({"jsonrpc": "2.0", "id": 4, "result": {"pipe": true}}))
            .await;
        stdio_pipe.finish().await;
        drop(stdio_pipe);
        drop(writer_file);
        let mut buf = String::new();
        reader.read_to_string(&mut buf).unwrap();
        let parsed: Value = serde_json::from_str(buf.trim()).unwrap();
        assert_eq!(parsed["result"]["pipe"], json!(true));
    }

    #[test]
    fn lagged_broadcast_finalizes_prompt_instead_of_hanging() {
        let (tmp, ()) = test_home(|_home| {
            configure_auth_none();
            block_on(async {
                let h = harness();
                init(&h).await;
                let cwd = make_cwd();
                let sid = send_req(&h, 10, "session/new", json!({"cwd": cwd.path(), "mcpServers": []})).await["result"]
                    ["sessionId"]
                    .as_str()
                    .unwrap()
                    .to_string();
                let conv = {
                    let sessions = h.server.sessions.lock().await;
                    sessions.get(&sid).cloned().unwrap()
                };
                // Simulate an active, already-sent prompt whose controller has already finished
                // (`is_busy() == false`), then stall the event loop via `output_lock` while
                // overflowing the 4096-slot broadcast channel past `turn_end`.
                {
                    let mut st = conv.state.lock().await;
                    st.active = true;
                    st.sent = true;
                    st.pending = Some(Rid::Int(77));
                }
                h.server.shared.pending.lock().await.insert(Rid::Int(77));
                {
                    let _hold = conv.output_lock.lock().await;
                    conv.ctl.emit(json!({"type": "text", "delta": "first"}));
                    // Yield briefly so the event task grabs the first event and blocks on output_lock.
                    tokio::task::yield_now().await;
                    conv.ctl.emit(json!({"type": "turn_end", "status": "replied"}));
                    for _ in 0..4200 {
                        conv.ctl.emit(json!({"type": "noop"}));
                    }
                }
                let reply = h
                    .mem
                    .wait_for(Duration::from_secs(5), |m| m.get("id") == Some(&json!(77)))
                    .await
                    .expect("prompt must finalize after broadcast lag instead of hanging");
                assert!(
                    reply.get("result").is_some() || reply.get("error").is_some(),
                    "unexpected reply: {reply}"
                );
                h.server.close().await;
            });
        });
        drop(tmp);
    }

    #[test]
    fn multiple_active_tools_and_update_serialization_preserve_order() {
        let (tmp, ()) = test_home(|_home| {
            configure_auth_none();
            block_on(async {
                let h = harness();
                init(&h).await;
                let cwd = make_cwd();
                let sid = send_req(&h, 10, "session/new", json!({"cwd": cwd.path(), "mcpServers": []})).await["result"]
                    ["sessionId"]
                    .as_str()
                    .unwrap()
                    .to_string();
                let conv = {
                    let sessions = h.server.sessions.lock().await;
                    sessions.get(&sid).cloned().unwrap()
                };
                {
                    let mut st = conv.state.lock().await;
                    st.active = true;
                    st.sent = true;
                    st.pending = Some(Rid::Int(88));
                }
                h.server.shared.pending.lock().await.insert(Rid::Int(88));
                conv.ctl.emit(json!({
                    "type": "tool_start",
                    "call_id": "c1",
                    "name": "bash",
                    "args": {"command": "echo one"}
                }));
                conv.ctl.emit(json!({
                    "type": "tool_start",
                    "call_id": "c2",
                    "name": "read",
                    "args": {"path": "a.txt"}
                }));
                conv.ctl
                    .emit(json!({"type": "tool_output", "call_id": "c1", "delta": "one"}));
                conv.ctl
                    .emit(json!({"type": "tool_output", "call_id": "c2", "delta": "partial"}));
                conv.ctl
                    .emit(json!({"type": "tool_end", "call_id": "c1", "name": "bash", "output": "one", "ok": true}));
                // Leave c2 open at turn_end so finalize() marks c2 failed before replying.
                conv.ctl
                    .emit(json!({"type": "turn_end", "status": "replied", "summary": ""}));

                let reply = h
                    .mem
                    .wait_for(Duration::from_secs(5), |m| m.get("id") == Some(&json!(88)))
                    .await
                    .expect("prompt reply");
                assert_eq!(reply["result"]["stopReason"], json!("end_turn"));

                let snap = h.mem.snapshot().await;
                let reply_idx = snap.iter().position(|m| m.get("id") == Some(&json!(88))).unwrap();
                // No session/update may appear after the prompt reply.
                assert!(
                    !snap[reply_idx + 1..]
                        .iter()
                        .any(|m| m.get("method") == Some(&json!("session/update"))),
                    "found session/update after prompt reply: {snap:?}"
                );
                let tool_starts: Vec<&Value> = snap[..reply_idx]
                    .iter()
                    .filter(|m| m["params"]["update"]["sessionUpdate"] == json!("tool_call"))
                    .collect();
                assert_eq!(tool_starts.len(), 2);
                let id1 = tool_starts[0]["params"]["update"]["toolCallId"].as_str().unwrap();
                let id2 = tool_starts[1]["params"]["update"]["toolCallId"].as_str().unwrap();
                assert_ne!(id1, id2);
                assert!(snap[..reply_idx].iter().any(|m| {
                    m["params"]["update"]["sessionUpdate"] == json!("tool_call_update")
                        && m["params"]["update"]["toolCallId"] == json!(id1)
                        && m["params"]["update"]["status"] == json!("completed")
                }));
                assert!(snap[..reply_idx].iter().any(|m| {
                    m["params"]["update"]["sessionUpdate"] == json!("tool_call_update")
                        && m["params"]["update"]["toolCallId"] == json!(id2)
                        && m["params"]["update"]["status"] == json!("failed")
                }));
                h.server.close().await;
            });
        });
        drop(tmp);
    }

    #[test]
    fn session_load_validates_inputs_before_closing_existing_session() {
        let (tmp, ()) = test_home(|_home| {
            configure_auth_none();
            block_on(async {
                let h = harness();
                init(&h).await;
                let cwd = make_cwd();
                let other = make_cwd();
                let sid = send_req(&h, 10, "session/new", json!({"cwd": cwd.path(), "mcpServers": []})).await["result"]
                    ["sessionId"]
                    .as_str()
                    .unwrap()
                    .to_string();
                // Invalid session/load with mismatched cwd must fail without closing the live session.
                let bad_reply = send_req(
                    &h,
                    11,
                    "session/load",
                    json!({"sessionId": sid, "cwd": other.path(), "mcpServers": []}),
                )
                .await;
                assert_eq!(bad_reply["error"]["code"], json!(-32602));
                assert!(
                    h.server.sessions.lock().await.contains_key(&sid),
                    "existing session must remain open after failed session/load validation"
                );
                // Invalid mcpServers must also leave the existing session untouched.
                let bad_mcp = send_req(
                    &h,
                    12,
                    "session/load",
                    json!({
                        "sessionId": sid,
                        "cwd": cwd.path(),
                        "mcpServers": [{"name": "x", "type": "sse", "url": "https://example.com"}]
                    }),
                )
                .await;
                assert_eq!(bad_mcp["error"]["code"], json!(-32602));
                assert!(h.server.sessions.lock().await.contains_key(&sid));
                h.server.close().await;
            });
        });
        drop(tmp);
    }

    #[test]
    fn session_list_skips_symlinks_missing_config_and_empty_cwd_when_filtered() {
        let (tmp, ()) = test_home(|_home| {
            configure_auth_none();
            block_on(async {
                let h = harness();
                init(&h).await;
                let cwd = make_cwd();
                let sid = send_req(&h, 10, "session/new", json!({"cwd": cwd.path(), "mcpServers": []})).await["result"]
                    ["sessionId"]
                    .as_str()
                    .unwrap()
                    .to_string();
                let root = session::sessions_dir();
                // Directory missing config.json
                fs::create_dir_all(root.join("missing-config")).unwrap();
                // Symlink to valid session
                std::os::unix::fs::symlink(root.join(&sid), root.join("symlink-session")).unwrap();
                // Directory with config.json whose workdir is empty
                let empty_cwd_dir = root.join("empty-cwd-session");
                fs::create_dir_all(&empty_cwd_dir).unwrap();
                fs::write(empty_cwd_dir.join("config.json"), r#"{"workdir": ""}"#).unwrap();

                let all = send_req(&h, 11, "session/list", json!({})).await;
                let ids: Vec<&str> = all["result"]["sessions"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|s| s["sessionId"].as_str())
                    .collect();
                assert!(ids.contains(&sid.as_str()));
                assert!(ids.contains(&"empty-cwd-session"));
                assert!(!ids.contains(&"missing-config"));
                assert!(!ids.contains(&"symlink-session"));

                // Filtering by current_dir must NOT match empty-cwd-session.
                let proc_cwd = std::env::current_dir().unwrap();
                let filtered = send_req(&h, 12, "session/list", json!({"cwd": proc_cwd})).await;
                let filtered_ids: Vec<&str> = filtered["result"]["sessions"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|s| s["sessionId"].as_str())
                    .collect();
                assert!(
                    !filtered_ids.contains(&"empty-cwd-session"),
                    "empty cwd must be skipped when cwd filter is set: {filtered_ids:?}"
                );
                h.server.close().await;
            });
        });
        drop(tmp);
    }

    #[test]
    fn replay_events_rejects_traversal_and_degrades_on_missing_image() {
        let (tmp, ()) = test_home(|_home| {
            configure_auth_none();
            block_on(async {
                let h = harness();
                init(&h).await;
                let cwd = make_cwd();
                let sid = send_req(&h, 10, "session/new", json!({"cwd": cwd.path(), "mcpServers": []})).await["result"]
                    ["sessionId"]
                    .as_str()
                    .unwrap()
                    .to_string();
                let conv = {
                    let sessions = h.server.sessions.lock().await;
                    sessions.get(&sid).cloned().unwrap()
                };
                h.mem.messages.lock().await.clear();
                let events = vec![json!({
                    "type": "user",
                    "text": "hi",
                    "pictures": ["../config.json", "/etc/passwd", "sub/a.png", "gone.png"]
                })];
                conv.replay_events(&events)
                    .await
                    .expect("replay should gracefully skip bad/missing images");
                let snap = h.mem.snapshot().await;
                let texts: Vec<&str> = snap
                    .iter()
                    .filter_map(|m| m["params"]["update"]["content"]["text"].as_str())
                    .collect();
                assert!(texts.contains(&"hi"));
                assert!(texts.iter().any(|t| t.contains("gone.png")));
                assert!(!snap
                    .iter()
                    .any(|m| m["params"]["update"]["content"]["type"] == json!("image")));
                h.server.close().await;
            });
        });
        drop(tmp);
    }

    #[tokio::test]
    async fn run_loop_processes_trailing_frame_without_newline_at_eof() {
        let (_tmp, ()) = test_home(|_| {});
        let (wire, mem) = Wire::memory();
        let server = Arc::new(Server::new(wire.clone(), None, BrokerMode::InProcess));
        let (tx, rx) = mpsc::channel::<Vec<u8>>(4);
        let init = json!({
            "jsonrpc": "2.0",
            "id": 99,
            "method": "initialize",
            "params": {"protocolVersion": 1, "clientCapabilities": {}}
        });
        // No trailing newline before EOF.
        tx.send(serde_json::to_vec(&init).unwrap()).await.unwrap();
        drop(tx);
        run_loop(server, &wire, rx, None, false).await;
        let msgs = mem.snapshot().await;
        assert!(
            msgs.iter()
                .any(|m| m.get("id") == Some(&json!(99)) && m.get("result").is_some()),
            "expected trailing frame to be processed at EOF, got: {msgs:?}"
        );
    }

    /// A service that lists these models, and how often it was asked.
    fn model_server(models: &'static [&'static str]) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = Arc::clone(&asked);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let (mut request, mut part) = (Vec::new(), [0u8; 1024]);
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut part) {
                        Ok(n) if n > 0 => request.extend_from_slice(&part[..n]),
                        _ => break,
                    }
                }
                count.fetch_add(1, Ordering::SeqCst);
                let rows: Vec<Value> = models.iter().map(|m| json!({"id": m})).collect();
                let body = json!({"data": rows}).to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
                    Connection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        (base, asked)
    }

    fn connect(connections: Value, active: &str) {
        let mut settings = connections[active]["config"].as_object().unwrap().clone();
        settings.insert("session_titles".into(), json!("off"));
        settings.insert("active_connection".into(), json!(active));
        settings.insert("connections".into(), connections);
        session::write_settings(&settings).unwrap();
    }

    fn server_at(base: &str, model: &str) -> Value {
        json!({"provider": "openai-chat", "api_base": base, "auth": "none", "model": model})
    }

    fn option<'a>(result: &'a Value, id: &str) -> &'a Value {
        result["configOptions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["id"] == id)
            .unwrap()
    }

    fn values(result: &Value) -> Vec<&str> {
        option(result, "model")["options"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["value"].as_str().unwrap())
            .collect()
    }

    #[test]
    fn every_connected_provider_is_on_offer_and_a_pick_moves_only_this_session() {
        let (tmp, ()) = test_home(|home| {
            connect(
                json!({
                    "a": {"name": "Lab", "config": server_at("http://127.0.0.1:9/v1", "lab-1"), "models": ["lab-1", "both"]},
                    "b": {"name": "Verloc", "config": server_at("http://127.0.0.1:8/v1", "v-1"), "models": ["v-1", "both"]},
                }),
                "a",
            );
            block_on(async {
                let h = harness();
                init(&h).await;
                let cwd = make_cwd();
                let opened = send_req(&h, 10, "session/new", json!({"cwd": cwd.path(), "mcpServers": []})).await;
                let opened = &opened["result"];
                assert_eq!(values(opened), ["lab-1", "both@a", "v-1", "both@b"]);
                let names: Vec<&Value> = opened["models"]["availableModels"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|m| &m["name"])
                    .collect();
                assert_eq!(names, ["lab-1", "both (Lab)", "v-1", "both (Verloc)"]);
                assert_eq!(option(opened, "model")["options"][2]["description"], "Verloc");
                assert_eq!(option(opened, "model")["currentValue"], "lab-1");
                assert_eq!(opened["models"]["currentModelId"], "lab-1");

                let sid = opened["sessionId"].as_str().unwrap();
                let config = || -> Value {
                    let path = session::sessions_dir().join(sid).join("config.json");
                    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
                };
                let before = fs::read(home.join("config.json")).unwrap();
                let mut id = 20;
                for (pick, provider, model) in [
                    ("v-1", "b", "v-1"),
                    ("both@a", "a", "both"),
                    ("both@b", "b", "both"),
                    // A name nobody listed is one of the provider in use, as it always was.
                    ("v-new", "b", "v-new"),
                    ("lab-1", "a", "lab-1"),
                ] {
                    id += 1;
                    let reply = if id % 2 == 0 {
                        send_req(&h, id, "session/set_model", json!({"sessionId": sid, "modelId": pick})).await
                    } else {
                        let params = json!({"sessionId": sid, "configId": "model", "value": pick});
                        send_req(&h, id, "session/set_config_option", params).await
                    };
                    assert_eq!(option(&reply["result"], "model")["currentValue"], pick, "{reply}");
                    let saved = config();
                    assert_eq!(
                        (&saved["connection_id"], &saved["model"]),
                        (&json!(provider), &json!(model))
                    );
                    let port = if provider == "a" { 9 } else { 8 };
                    assert_eq!(saved["api_base"], format!("http://127.0.0.1:{port}/v1"));
                }
                let params = json!({"sessionId": sid, "configId": "reasoning_effort", "value": "high"});
                let reply = send_req(&h, 40, "session/set_config_option", params).await;
                assert_eq!(
                    option(&reply["result"], "reasoning_effort")["currentValue"],
                    "high",
                    "{reply}"
                );
                assert_eq!(
                    fs::read(home.join("config.json")).unwrap(),
                    before,
                    "new sessions start as they did"
                );
                h.server.close().await;
            });
        });
        drop(tmp);
    }

    #[test]
    fn a_list_never_seen_comes_with_the_answer() {
        let (tmp, ()) = test_home(|_home| {
            let (base, asked) = model_server(&["lab-1", "lab-2"]);
            connect(
                json!({
                    "a": {"name": "Lab", "config": server_at(&base, "lab-1")},
                    "off": {"name": "Offline", "config": server_at("http://127.0.0.1:9/v1", "o-1")},
                }),
                "a",
            );
            block_on(async {
                let h = harness();
                init(&h).await;
                let cwd = make_cwd();
                let open = json!({"cwd": cwd.path(), "mcpServers": []});
                let reply = send_req(&h, 10, "session/new", open.clone()).await;
                assert_eq!(values(&reply["result"]), ["lab-1", "lab-2", "o-1"]);
                let cache = session::models_cache();
                assert!(
                    cache["listed"]["off"]["tried"].is_f64(),
                    "not waited for again at once: {cache:?}"
                );
                let reply = send_req(&h, 11, "session/new", open.clone()).await;
                assert_eq!(values(&reply["result"]), ["lab-1", "lab-2", "o-1"]);
                assert_eq!(
                    asked.load(Ordering::SeqCst),
                    1,
                    "a list that was just given is not asked for again"
                );
                h.server.close().await;
            });
        });
        drop(tmp);
    }

    #[test]
    fn an_old_list_is_corrected_after_the_answer_and_nobody_waits_for_it() {
        let (tmp, ()) = test_home(|home| {
            let (base, _) = model_server(&["lab-1", "lab-2"]);
            // Takes connections and never says a word.
            let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let silent_base = format!("http://{}/v1", silent.local_addr().unwrap());
            connect(
                json!({
                    "a": {"name": "Lab", "config": server_at(&base, "lab-1")},
                    "z": {"name": "Silent", "config": server_at(&silent_base, "z-1")},
                }),
                "a",
            );
            let old = |models: Value| json!({"at": 1.0, "models": models});
            let cache = json!({"listed": {"a": old(json!(["lab-1", "gone"])), "z": old(json!(["z-1"]))}});
            atomic_write_json(&home.join("models.json"), &cache).unwrap();
            block_on(async {
                let h = harness();
                init(&h).await;
                let cwd = make_cwd();
                let open = json!({"cwd": cwd.path(), "mcpServers": []});
                let reply = send_req(&h, 12, "session/new", open.clone()).await;
                assert_eq!(
                    values(&reply["result"]),
                    ["lab-1", "gone", "z-1"],
                    "answered from what is known"
                );
                let started = Instant::now();
                send_req(&h, 13, "session/new", open).await;
                assert!(
                    started.elapsed() < Duration::from_secs(3),
                    "waited for a silent provider"
                );
                drop(silent);
                let sid = reply["result"]["sessionId"].as_str().unwrap().to_string();
                let deadline = Instant::now() + Duration::from_secs(15);
                let update = loop {
                    let sent = h.mem.snapshot().await;
                    let found = sent.iter().position(|m| {
                        m["params"]["update"]["sessionUpdate"] == "config_option_update"
                            && m["params"]["sessionId"] == sid
                    });
                    if let Some(at) = found {
                        let answer = sent.iter().position(|m| m["id"] == 12).unwrap();
                        assert!(answer < at, "the client knows the session first");
                        break sent[at]["params"].clone();
                    }
                    assert!(Instant::now() < deadline, "no update: {sent:?}");
                    tokio::time::sleep(Duration::from_millis(5)).await;
                };
                assert_eq!(values(&update["update"]), ["lab-1", "lab-2", "z-1"]);
                h.server.close().await;
            });
        });
        drop(tmp);
    }

    #[test]
    fn framer_cursor_scan_handles_multi_frame_partial_crlf_and_max_limit() {
        let mut framer = Framer::new();
        // Multi-frame chunk with LF, CRLF, and a trailing partial frame.
        let batch = framer.push(b"{\"a\":1}\n{\"b\":2}\r\n{\"c\":");
        assert!(batch.error.is_none());
        assert_eq!(batch.lines.len(), 2);
        assert_eq!(batch.lines[0], b"{\"a\":1}");
        assert_eq!(batch.lines[1], b"{\"b\":2}\r");
        assert_eq!(
            serde_json::from_slice::<Value>(&batch.lines[1]).unwrap(),
            json!({"b": 2})
        );

        // Complete the partial frame across multiple pushes.
        let batch2 = framer.push(b"3");
        assert!(batch2.lines.is_empty());
        assert!(batch2.error.is_none());
        let batch3 = framer.push(b"}\n");
        assert!(batch3.error.is_none());
        assert_eq!(batch3.lines, vec![b"{\"c\":3}".to_vec()]);

        // Exact MAX_FRAME_BYTES frame is accepted.
        let mut exact = vec![b'x'; MAX_FRAME_BYTES];
        exact.push(b'\n');
        let batch_exact = framer.push(&exact);
        assert!(batch_exact.error.is_none());
        assert_eq!(batch_exact.lines.len(), 1);
        assert_eq!(batch_exact.lines[0].len(), MAX_FRAME_BYTES);

        // Valid line followed by an oversized line delivers the valid line and reports -32600.
        let mut mixed = b"{\"ok\":true}\n".to_vec();
        mixed.resize(mixed.len() + MAX_FRAME_BYTES + 1, b'y');
        mixed.push(b'\n');
        let batch_over = framer.push(&mixed);
        assert_eq!(batch_over.lines, vec![b"{\"ok\":true}".to_vec()]);
        assert_eq!(batch_over.error.unwrap().code, -32600);
        assert!(
            framer.finish().is_none(),
            "buffer must be cleared after oversized error"
        );
    }

    #[test]
    fn tool_output_caps_in_place_at_output_max_without_redundant_updates() {
        let (tmp, ()) = test_home(|_home| {
            block_on(async {
                configure_auth_none();
                let cwd = make_cwd();
                let h = harness();
                init(&h).await;
                let reply = send_req(&h, 10, "session/new", json!({"cwd": cwd.path(), "mcpServers": []})).await;
                let sid = reply["result"]["sessionId"].as_str().unwrap().to_string();
                let conv = {
                    let sessions = h.server.sessions.lock().await;
                    sessions.get(&sid).cloned().unwrap()
                };
                {
                    let mut st = conv.state.lock().await;
                    st.active = true;
                    st.sent = true;
                }
                h.mem.messages.lock().await.clear();

                conv.handle_event(json!({
                    "type": "tool_start",
                    "name": "bash",
                    "call_id": "cap1",
                    "args": {"command": "yes"}
                }))
                .await;

                // First chunk fills OUTPUT_MAX - 3 multi-byte chars.
                let chunk1 = "é".repeat(OUTPUT_MAX - 3);
                conv.handle_event(json!({
                    "type": "tool_output",
                    "call_id": "cap1",
                    "delta": chunk1
                }))
                .await;

                // Second chunk crosses OUTPUT_MAX: only 3 chars should be appended.
                conv.handle_event(json!({
                    "type": "tool_output",
                    "call_id": "cap1",
                    "delta": "😀😀😀EXTRA_IGNORED"
                }))
                .await;

                // Third and fourth chunks arrive after already capped: must emit NO updates.
                conv.handle_event(json!({
                    "type": "tool_output",
                    "call_id": "cap1",
                    "delta": "more output after cap"
                }))
                .await;
                conv.handle_event(json!({
                    "type": "tool_output",
                    "call_id": "cap1",
                    "delta": "even more output"
                }))
                .await;

                let msgs = h.mem.snapshot().await;
                let updates: Vec<&Value> = msgs
                    .iter()
                    .filter(|m| m.get("method") == Some(&json!("session/update")))
                    .map(|m| &m["params"]["update"])
                    .collect();

                // 1 tool_call + exactly 2 tool_call_update messages (chunks 3 & 4 skipped).
                assert_eq!(
                    updates.len(),
                    3,
                    "expected no redundant updates once capped: {updates:?}"
                );
                assert_eq!(updates[0]["sessionUpdate"], "tool_call");
                assert_eq!(updates[1]["sessionUpdate"], "tool_call_update");
                assert_eq!(updates[2]["sessionUpdate"], "tool_call_update");

                let final_text = updates[2]["content"][0]["content"]["text"].as_str().unwrap();
                assert_eq!(final_text.chars().count(), OUTPUT_MAX);
                assert!(final_text.ends_with("😀😀😀"));
                assert!(!final_text.contains("EXTRA_IGNORED"));

                conv.handle_event(json!({"type": "turn_end", "status": "replied"}))
                    .await;
                h.server.close().await;
            });
        });
        drop(tmp);
    }
}
