//! Private, lifetime-bound MCP connections supplied by an ACP client.
//!
//! Only names and a socket address are persisted. Connection details travel through a `0600` temp file that the
//! isolated broker consumes and deletes, never argv or session config. Each session owns one broker process in its
//! own process group, so closing or cancelling a session can stop HTTP requests and stdio server descendants.

use drakon_core::home::atomic_write_json;
use drakon_core::session;
use drakon_mcp::{bind_private_socket, read_bounded_line, sock_call, BoundedLine, McpClient, McpError, ServerSpec};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::{watch, Mutex as AsyncMutex, Semaphore};
use url::Url;

pub const MAX_BYTES: usize = 16 * 1024 * 1024;
pub const MARKER: &str = ".state/acp-mcp.json";
const MAX_SERVERS: usize = 64;
const MAX_CONNECTIONS: usize = 32;
const DEFAULT_TIMEOUT_S: f64 = 120.0;
const MIN_TIMEOUT_S: f64 = 0.1;
const MAX_TIMEOUT_S: f64 = 120.0;

/// A validation error for client-supplied MCP server specifications (Python `ValueError`).
#[derive(Debug, Clone, Error, PartialEq, Eq)]
#[error("{0}")]
pub struct ValidateError(pub String);

/// Broker setup errors. Already-connected is a bad configuration from an ACP client's view; other errors are
/// internal and must not echo connection details.
#[derive(Debug, Error)]
pub enum BrokerError {
    #[error("This session is already connected to another ACP client.")]
    AlreadyConnected,
    #[error("mcp error: {0}")]
    Mcp(#[from] McpError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("broker startup failed: {0}")]
    Startup(String),
}

fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    name.len() <= 128 && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

fn valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                        | b'-'
                )
        })
}

fn valid_http_url(raw: &str) -> bool {
    if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return false;
    }
    let Ok(parsed) = Url::parse(raw) else {
        return false;
    };
    let scheme_ok = matches!(parsed.scheme(), "http" | "https");
    let host_ok = parsed.host_str().is_some_and(|h| !h.is_empty());
    let no_fragment = parsed.fragment().is_none_or(|f| f.is_empty());
    let no_userinfo = parsed.username().is_empty() && parsed.password().is_none();
    let port_ok = parsed.port() != Some(0);
    scheme_ok && host_ok && no_fragment && no_userinfo && port_ok
}

fn string_map_object(values: &BTreeMap<String, String>) -> Value {
    let mut obj = Map::new();
    for (k, v) in values {
        obj.insert(k.clone(), Value::String(v.clone()));
    }
    Value::Object(obj)
}

/// Validate client-supplied `mcpServers` against Drakon's global settings and the session's cwd.
pub fn validate(raw: Option<&Value>, cwd: &Path) -> Result<BTreeMap<String, Value>, ValidateError> {
    let items = match raw {
        Some(Value::Array(items)) if items.len() <= MAX_SERVERS => items,
        _ => return Err(ValidateError("mcpServers must be a list of at most 64 servers.".into())),
    };
    let global_names: BTreeSet<String> = session::mcp_servers(&session::load_settings()).into_keys().collect();
    let mut out: BTreeMap<String, Value> = BTreeMap::new();
    for item in items {
        let obj = item
            .as_object()
            .ok_or_else(|| ValidateError("Each MCP server must be an object.".into()))?;
        let name = obj.get("name").and_then(Value::as_str).unwrap_or("");
        if !valid_name(name) {
            return Err(ValidateError(
                "MCP names must use letters, digits, underscore, dot or hyphen.".into(),
            ));
        }
        if out.contains_key(name) || global_names.contains(name) {
            return Err(ValidateError(
                "MCP server names must be unique and must not shadow global servers.".into(),
            ));
        }
        let kind = match obj.get("type") {
            Some(Value::String(s)) => s.as_str(),
            Some(_) => "",
            None => "stdio",
        };
        if !matches!(kind, "http" | "stdio") {
            return Err(ValidateError(
                "Only MCP stdio and Streamable HTTP are supported, not legacy SSE.".into(),
            ));
        }
        let field = if kind == "http" { "headers" } else { "env" };
        let pairs = obj
            .get(field)
            .and_then(Value::as_array)
            .ok_or_else(|| ValidateError("MCP env/headers must be lists of name/value pairs.".into()))?;
        let mut values: BTreeMap<String, String> = BTreeMap::new();
        let mut header_names_lower: BTreeSet<String> = BTreeSet::new();
        for pair in pairs {
            let Some(pair) = pair.as_object() else {
                return Err(ValidateError("Invalid MCP env/header pair.".into()));
            };
            let pname = pair.get("name").and_then(Value::as_str).unwrap_or("");
            let Some(pvalue) = pair.get("value").and_then(Value::as_str) else {
                return Err(ValidateError("Invalid MCP env/header pair.".into()));
            };
            if pname.is_empty() || values.contains_key(pname) || pname.contains('\0') || pvalue.contains('\0') {
                return Err(ValidateError("Invalid MCP env/header pair.".into()));
            }
            if kind == "http" {
                let lower = pname.to_ascii_lowercase();
                let bad_value = pvalue.bytes().any(|b| (b < 0x20 && b != b'\t') || b == 0x7f);
                if !valid_header_name(pname) || !header_names_lower.insert(lower) || bad_value {
                    return Err(ValidateError("Invalid MCP HTTP header.".into()));
                }
            }
            values.insert(pname.to_string(), pvalue.to_string());
        }
        if kind == "http" {
            let url = obj
                .get("url")
                .and_then(Value::as_str)
                .ok_or_else(|| ValidateError("MCP HTTP servers require a URL.".into()))?;
            if !valid_http_url(url) {
                return Err(ValidateError(
                    "MCP URLs must use HTTP(S), without userinfo or fragments.".into(),
                ));
            }
            let mut spec = Map::new();
            spec.insert("url".into(), Value::String(url.to_string()));
            spec.insert("headers".into(), string_map_object(&values));
            spec.insert("_literal".into(), Value::Bool(true));
            out.insert(name.to_string(), Value::Object(spec));
        } else {
            let command = obj.get("command").and_then(Value::as_str).unwrap_or("");
            let args_ok = obj
                .get("args")
                .and_then(Value::as_array)
                .is_some_and(|args| args.iter().all(|a| a.as_str().is_some_and(|s| !s.contains('\0'))));
            if command.is_empty() || command.contains('\0') || !args_ok || values.keys().any(|k| k.contains('=')) {
                return Err(ValidateError("MCP stdio servers require command, args and env.".into()));
            }
            let args: Vec<Value> = obj.get("args").and_then(Value::as_array).cloned().unwrap_or_default();
            let mut spec = Map::new();
            spec.insert("command".into(), Value::String(command.to_string()));
            spec.insert("args".into(), Value::Array(args));
            spec.insert("env".into(), string_map_object(&values));
            spec.insert("cwd".into(), Value::String(cwd.to_string_lossy().into_owned()));
            spec.insert("_literal".into(), Value::Bool(true));
            out.insert(name.to_string(), Value::Object(spec));
        }
    }
    Ok(out)
}

/// The session's `session.json`, or `{}` when missing. Invalid content is an error so callers fail closed.
pub fn metadata(directory: &Path) -> Result<Map<String, Value>, String> {
    let path = directory.join("session.json");
    match fs::read_to_string(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
        Err(_) => Err("session metadata unreadable".into()),
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(obj)) => Ok(obj),
            _ => Err("session metadata unreadable".into()),
        },
    }
}

fn unreadable_binding() -> McpError {
    McpError::Protocol("The session MCP binding is unreadable; reconnect the ACP client.".into())
}

/// Read the session's client-MCP binding marker. Fails closed on corrupt/missing binding data.
pub fn binding(directory: &Path, reconnect: bool) -> drakon_mcp::Result<Option<Value>> {
    let info = metadata(directory).map_err(|_| unreadable_binding())?;
    let has_historic = info.contains_key("acp_mcp_names");
    let historic: Vec<String> = match info.get("acp_mcp_names") {
        None => Vec::new(),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let Some(s) = item.as_str() else {
                    return Err(unreadable_binding());
                };
                out.push(s.to_string());
            }
            out
        }
        Some(_) => return Err(unreadable_binding()),
    };
    let marker_path = directory.join(MARKER);
    let data: Value = match fs::read_to_string(&marker_path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if !has_historic {
                return Ok(None);
            }
            if !reconnect {
                return Err(unreadable_binding());
            }
            json!({"names": [], "removed": historic, "socket": ""})
        }
        Err(_) => return Err(unreadable_binding()),
        Ok(text) => serde_json::from_str(&text).map_err(|_| unreadable_binding())?,
    };
    let obj = data.as_object().ok_or_else(unreadable_binding)?;
    let socket = obj
        .get("socket")
        .and_then(Value::as_str)
        .ok_or_else(unreadable_binding)?;
    let names_arr = obj
        .get("names")
        .and_then(Value::as_array)
        .ok_or_else(unreadable_binding)?;
    let mut names: Vec<String> = Vec::with_capacity(names_arr.len());
    for v in names_arr {
        let Some(s) = v.as_str() else {
            return Err(unreadable_binding());
        };
        if !valid_name(s) {
            return Err(unreadable_binding());
        }
        names.push(s.to_string());
    }
    let removed_arr: Vec<String> = match obj.get("removed") {
        None => Vec::new(),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let Some(s) = item.as_str() else {
                    return Err(unreadable_binding());
                };
                if !valid_name(s) {
                    return Err(unreadable_binding());
                }
                out.push(s.to_string());
            }
            out
        }
        Some(_) => return Err(unreadable_binding()),
    };
    for n in &historic {
        if !valid_name(n) {
            return Err(unreadable_binding());
        }
    }
    let name_set: BTreeSet<String> = names.iter().cloned().collect();
    let mut all_set: BTreeSet<String> = name_set.clone();
    all_set.extend(removed_arr.iter().cloned());
    all_set.extend(historic.iter().cloned());
    let removed: Vec<String> = all_set.difference(&name_set).cloned().collect();
    let mut out = obj.clone();
    out.insert("socket".into(), Value::String(socket.to_string()));
    out.insert(
        "names".into(),
        Value::Array(names.into_iter().map(Value::String).collect()),
    );
    out.insert(
        "removed".into(),
        Value::Array(removed.into_iter().map(Value::String).collect()),
    );
    Ok(Some(Value::Object(out)))
}

/// Global MCP servers merged with the session's client-supplied server bindings (including tombstones).
pub fn servers(settings: &Map<String, Value>, directory: &Path) -> drakon_mcp::Result<BTreeMap<String, Value>> {
    let mut known: BTreeMap<String, Value> = session::mcp_servers(settings)
        .into_iter()
        .map(|(k, v)| (k, Value::Object(v)))
        .collect();
    if let Some(Value::Object(bound)) = binding(directory, false)? {
        let socket = bound.get("socket").and_then(Value::as_str).unwrap_or("").to_string();
        let names: BTreeSet<String> = bound
            .get("names")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default();
        let removed: Vec<String> = bound
            .get("removed")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default();
        for name in names.iter().cloned().chain(removed) {
            let mut spec = Map::new();
            spec.insert("_acp_socket".into(), Value::String(socket.clone()));
            spec.insert("_acp_removed".into(), Value::Bool(!names.contains(&name)));
            known.insert(name, Value::Object(spec));
        }
    }
    Ok(known)
}

// ---- broker child process / task (parent side)

struct ChildHandle {
    child: Child,
    _stdin: Option<ChildStdin>,
    pid: i32,
    reaped: AtomicBool,
}

impl ChildHandle {
    /// Terminate the broker's entire process group and reap the leader child.
    ///
    /// Because `probe_exited` uses `WNOWAIT`, the broker leader's PID remains pinned
    /// (as a live process or unreaped zombie) until `self.child.wait()` runs here, so
    /// `killpg(self.pid, SIGKILL)` can never signal an unrelated recycled PID.
    fn kill_and_reap(&mut self) {
        if self.reaped.swap(true, Ordering::SeqCst) {
            return;
        }
        self._stdin.take();
        // Killing the whole process group closes the broker (if still alive) and sweeps any
        // remaining descendants in the broker's session even after the broker leader exited.
        let _ = nix::sys::signal::killpg(nix::unistd::Pid::from_raw(self.pid), nix::sys::signal::Signal::SIGKILL);
        let _ = self.child.wait();
    }
}

impl Drop for ChildHandle {
    fn drop(&mut self) {
        self.kill_and_reap();
    }
}

enum BrokerBackend {
    Child(ChildHandle),
    Task {
        stop: watch::Sender<bool>,
        handle: tokio::task::JoinHandle<()>,
    },
}

struct BrokerInner {
    root: PathBuf,
    path: PathBuf,
    lease: StdMutex<Option<File>>,
    backend: StdMutex<Option<BrokerBackend>>,
    closed: AtomicBool,
}

/// Manages one isolated per-session MCP broker process and its private Unix socket.
pub struct Broker {
    inner: Option<Arc<BrokerInner>>,
}

impl Broker {
    /// Spawn a separate broker process (`current_exe() __acp_mcp__ <socket> <spec_file>`).
    pub async fn new(directory: &Path, specs: BTreeMap<String, Value>) -> Result<Self, BrokerError> {
        Self::with_command(directory, specs, None).await
    }

    /// Same as [`Broker::new`], with an override for the executable/argv prefix that starts the broker
    /// (tests supply a stub; production uses `current_exe() __acp_mcp__`).
    pub async fn with_command(
        directory: &Path,
        specs: BTreeMap<String, Value>,
        command: Option<Vec<String>>,
    ) -> Result<Self, BrokerError> {
        Self::start(directory, specs, command, false).await
    }

    /// In-process broker with the same private Unix socket, spec-file deletion, binding markers and lock lease.
    /// Used by embedded tests and hosts that run the broker in their own runtime.
    #[cfg(test)]
    pub(crate) async fn in_process(directory: &Path, specs: BTreeMap<String, Value>) -> Result<Self, BrokerError> {
        Self::start(directory, specs, None, true).await
    }

    async fn start(
        directory: &Path,
        specs: BTreeMap<String, Value>,
        command: Option<Vec<String>>,
        in_process: bool,
    ) -> Result<Self, BrokerError> {
        let state_dir = directory.join(".state");
        fs::create_dir_all(&state_dir)?;
        let lock_path = state_dir.join("acp.lock");
        let lease = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;
        // On Linux, `spawn` forks and the child briefly inherits open file descriptors from sibling
        // broker spawns in the same process until its `exec` completes. Retry briefly so a transient
        // inherited duplicate fd is not mistaken for another live ACP client owning the lease.
        let mut attempt = 0u32;
        let lock_res = loop {
            match fs2::FileExt::try_lock_exclusive(&lease) {
                Ok(()) => break Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && attempt < 4 => {
                    attempt += 1;
                    tokio::time::sleep(Duration::from_millis(10 * attempt as u64)).await;
                }
                Err(e) => break Err(e),
            }
        };
        if lock_res.is_err() {
            return Err(BrokerError::AlreadyConnected);
        }
        let root = match create_private_tempdir() {
            Ok(root) => root,
            Err(e) => {
                drop(lease);
                return Err(e.into());
            }
        };
        let path = root.join("mcp.sock");
        let spec_path = root.join("spec.json");
        let setup = async {
            let old = binding(directory, true)?;
            let spec_bytes = serde_json::to_vec(&json!({"specs": specs}))?;
            write_private_file(&spec_path, &spec_bytes)?;
            let backend = if in_process {
                let (stop, stop_rx) = watch::channel(false);
                let sock = path.clone();
                let spec_file = spec_path.clone();
                let handle = tokio::spawn(async move {
                    let loaded = match load_spec_file(&spec_file) {
                        Ok(specs) => specs,
                        Err(_) => return,
                    };
                    let _ = serve_broker_generic(&sock, loaded, stop_rx, false).await;
                });
                let handle_ref = &handle;
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    if handle_ref.is_finished() {
                        return Err(BrokerError::Startup(
                            "ACP MCP broker exited before becoming ready".into(),
                        ));
                    }
                    if path.exists() && sock_call(&path, &json!({"op": "ping"}), 1.0).await.is_ok() {
                        break;
                    }
                    if Instant::now() >= deadline {
                        handle.abort();
                        return Err(BrokerError::Startup(
                            "ACP MCP broker did not become ready in time".into(),
                        ));
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                BrokerBackend::Task { stop, handle }
            } else {
                let mut handle = spawn_broker_command(command.as_deref(), &path, &spec_path)?;
                if let Err(err) = wait_ready(&path, &handle).await {
                    let _ = tokio::task::spawn_blocking(move || handle.kill_and_reap()).await;
                    return Err(err);
                }
                BrokerBackend::Child(handle)
            };

            let old_names: Vec<String> = old
                .as_ref()
                .and_then(Value::as_object)
                .map(|obj| {
                    let mut names: BTreeSet<String> = BTreeSet::new();
                    for key in ["names", "removed"] {
                        if let Some(arr) = obj.get(key).and_then(Value::as_array) {
                            for v in arr {
                                if let Some(s) = v.as_str() {
                                    names.insert(s.to_string());
                                }
                            }
                        }
                    }
                    names.into_iter().collect()
                })
                .unwrap_or_default();
            let spec_names: BTreeSet<String> = specs.keys().cloned().collect();
            let removed: Vec<String> = old_names.into_iter().filter(|n| !spec_names.contains(n)).collect();
            let mut all_names: BTreeSet<String> = spec_names;
            all_names.extend(removed.iter().cloned());
            let mut info =
                metadata(directory).map_err(|_| BrokerError::Startup("session metadata unreadable".into()))?;
            info.insert(
                "acp_mcp_names".into(),
                Value::Array(all_names.into_iter().map(Value::String).collect()),
            );
            atomic_write_json(&directory.join("session.json"), &Value::Object(info))?;
            let marker = json!({
                "socket": path.to_string_lossy(),
                "names": specs.keys().cloned().collect::<Vec<_>>(),
                "removed": removed,
            });
            atomic_write_json(&directory.join(MARKER), &marker)?;
            Ok::<BrokerBackend, BrokerError>(backend)
        }
        .await;
        match setup {
            Ok(backend) => Ok(Self {
                inner: Some(Arc::new(BrokerInner {
                    root,
                    path,
                    lease: StdMutex::new(Some(lease)),
                    backend: StdMutex::new(Some(backend)),
                    closed: AtomicBool::new(false),
                })),
            }),
            Err(e) => {
                let _ = fs::remove_dir_all(&root);
                drop(lease);
                Err(e)
            }
        }
    }

    pub fn root(&self) -> Option<&Path> {
        self.inner.as_ref().map(|i| i.root.as_path())
    }

    pub fn path(&self) -> Option<&Path> {
        self.inner.as_ref().map(|i| i.path.as_path())
    }

    /// Abort blocked calls and requests on all servers without closing the broker (matches Python `Broker.cancel`).
    pub async fn cancel(&self) {
        let Some(inner) = &self.inner else {
            return;
        };
        if inner.closed.load(Ordering::SeqCst) {
            return;
        }
        let _ = sock_call(&inner.path, &json!({"op": "cancel"}), 2.0).await;
    }

    /// Stop the broker, kill its process group, remove the private temp dir and release the session's ACP lock.
    pub async fn close(&self) {
        let Some(inner) = &self.inner else {
            return;
        };
        if inner.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let _ = sock_call(&inner.path, &json!({"op": "stop"}), 0.5).await;
        let backend = inner.backend.lock().ok().and_then(|mut g| g.take());
        match backend {
            Some(BrokerBackend::Child(mut handle)) => {
                let deadline = Instant::now() + Duration::from_millis(500);
                while !probe_exited(&handle) && Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                let _ = tokio::task::spawn_blocking(move || handle.kill_and_reap()).await;
            }
            Some(BrokerBackend::Task { stop, handle }) => {
                let _ = stop.send(true);
                let mut handle = handle;
                if tokio::time::timeout(Duration::from_secs(4), &mut handle).await.is_err() {
                    handle.abort();
                }
            }
            None => {}
        }
        let _ = fs::remove_file(&inner.path);
        let _ = fs::remove_dir_all(&inner.root);
        if let Ok(mut lease) = inner.lease.lock() {
            lease.take();
        }
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        if let Some(inner) = &self.inner {
            if !inner.closed.swap(true, Ordering::SeqCst) {
                let backend = inner.backend.lock().ok().and_then(|mut g| g.take());
                match backend {
                    Some(BrokerBackend::Child(handle)) => drop(handle),
                    Some(BrokerBackend::Task { stop, handle }) => {
                        let _ = stop.send(true);
                        handle.abort();
                    }
                    None => {}
                }
                let _ = fs::remove_dir_all(&inner.root);
                if let Ok(mut lease) = inner.lease.lock() {
                    lease.take();
                }
            }
        }
    }
}

fn create_private_tempdir() -> std::io::Result<PathBuf> {
    let base = if Path::new("/tmp").is_dir() {
        PathBuf::from("/tmp")
    } else {
        std::env::temp_dir()
    };
    let dir = tempfile::Builder::new()
        .prefix("drakon-acp-")
        .tempdir_in(base)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    let path = dir.keep();
    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o700));
    Ok(path)
}

fn write_private_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all().ok();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

fn spawn_broker_command(custom: Option<&[String]>, socket: &Path, spec: &Path) -> Result<ChildHandle, BrokerError> {
    let mut argv: Vec<String> = match custom {
        Some(cmd) if !cmd.is_empty() => cmd.to_vec(),
        _ => {
            let exe = std::env::current_exe()
                .map_err(|e| BrokerError::Startup(format!("cannot locate drakon binary: {e}")))?;
            vec![exe.to_string_lossy().into_owned(), "__acp_mcp__".to_string()]
        }
    };
    argv.push(socket.to_string_lossy().into_owned());
    argv.push(spec.to_string_lossy().into_owned());
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    unsafe {
        cmd.pre_exec(|| {
            let _ = nix::unistd::setsid();
            Ok(())
        });
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| BrokerError::Startup(format!("failed to start ACP MCP broker: {e}")))?;
    let pid = child.id() as i32;
    let stdin = child.stdin.take();
    Ok(ChildHandle {
        child,
        _stdin: stdin,
        pid,
        reaped: AtomicBool::new(false),
    })
}

#[cfg(target_os = "linux")]
fn siginfo_pid(info: &nix::libc::siginfo_t) -> i32 {
    unsafe { info.si_pid() }
}

#[cfg(not(target_os = "linux"))]
fn siginfo_pid(info: &nix::libc::siginfo_t) -> i32 {
    info.si_pid
}

fn probe_exited(handle: &ChildHandle) -> bool {
    if handle.reaped.load(Ordering::SeqCst) {
        return true;
    }
    let mut info: nix::libc::siginfo_t = unsafe { std::mem::zeroed() };
    let res = unsafe {
        nix::libc::waitid(
            nix::libc::P_PID,
            handle.pid as nix::libc::id_t,
            &mut info,
            nix::libc::WEXITED | nix::libc::WNOHANG | nix::libc::WNOWAIT,
        )
    };
    if res == 0 {
        siginfo_pid(&info) == handle.pid
    } else {
        std::io::Error::last_os_error().raw_os_error() == Some(nix::libc::ECHILD)
    }
}

async fn wait_ready(socket: &Path, handle: &ChildHandle) -> Result<(), BrokerError> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if probe_exited(handle) {
            return Err(BrokerError::Startup(
                "ACP MCP broker exited before becoming ready".into(),
            ));
        }
        if socket.exists() && sock_call(socket, &json!({"op": "ping"}), 1.0).await.is_ok() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(BrokerError::Startup(
                "ACP MCP broker did not become ready in time".into(),
            ));
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

// ---- broker server (child process side)

struct ActiveGuard {
    state: Arc<BrokerState>,
}

impl ActiveGuard {
    fn new(state: Arc<BrokerState>) -> Self {
        if let Ok(mut count) = state.active.lock() {
            *count += 1;
        }
        Self { state }
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        if let Ok(mut count) = self.state.active.lock() {
            *count = count.saturating_sub(1);
        }
        self.state.active_notify.notify_waiters();
    }
}

struct BrokerState {
    slots: HashMap<String, Arc<Slot>>,
    closed: AtomicBool,
    epoch: watch::Sender<u64>,
    active: StdMutex<usize>,
    active_notify: tokio::sync::Notify,
}

impl BrokerState {
    fn new(specs: BTreeMap<String, Value>, initial_epoch: u64) -> Arc<Self> {
        let mut slots = HashMap::new();
        for (name, spec) in specs {
            slots.insert(
                name.clone(),
                Arc::new(Slot {
                    name,
                    spec,
                    busy: AtomicBool::new(false),
                    client: AsyncMutex::new(None),
                }),
            );
        }
        let (epoch, _) = watch::channel(initial_epoch);
        Arc::new(Self {
            slots,
            closed: AtomicBool::new(false),
            epoch,
            active: StdMutex::new(0),
            active_notify: tokio::sync::Notify::new(),
        })
    }

    fn epoch(&self) -> u64 {
        *self.epoch.borrow()
    }

    async fn cancel(&self) {
        let cur = self.epoch();
        let _ = self.epoch.send(cur.wrapping_add(1));
        let deadline = tokio::time::Instant::now() + Duration::from_millis(1500);
        loop {
            let count = self.active.lock().map(|c| *c).unwrap_or(0);
            if count == 0 {
                break;
            }
            let notified = self.active_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let again = self.active.lock().map(|c| *c).unwrap_or(0);
            if again == 0 {
                break;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                break;
            }
        }
    }

    async fn close_slots(&self) {
        for slot in self.slots.values() {
            let mut guard = slot.client.lock().await;
            if let Some(client) = guard.take() {
                let _ = tokio::time::timeout(Duration::from_secs(2), client.close()).await;
            }
        }
    }
}

struct Slot {
    name: String,
    spec: Value,
    busy: AtomicBool,
    client: AsyncMutex<Option<McpClient>>,
}

struct BusyGuard<'a>(&'a AtomicBool);

impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

enum SlotOp {
    Tools,
    Call(String, Map<String, Value>),
}

impl Slot {
    async fn request(&self, state: &Arc<BrokerState>, op: SlotOp, timeout_s: f64) -> drakon_mcp::Result<Value> {
        if self.busy.swap(true, Ordering::SeqCst) {
            return Err(McpError::Protocol("This session MCP server is busy.".into()));
        }
        let _busy = BusyGuard(&self.busy);
        let epoch = state.epoch();
        if state.closed.load(Ordering::SeqCst) {
            return Err(McpError::Protocol("Session MCP request cancelled.".into()));
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs_f64(timeout_s);
        let mut epoch_rx = state.epoch.subscribe();
        let mut client_guard = self.client.lock().await;
        if state.closed.load(Ordering::SeqCst) || state.epoch() != epoch {
            return Err(McpError::Protocol("Session MCP request cancelled.".into()));
        }
        if client_guard.is_none() {
            let mut spec = ServerSpec::from_value(&self.spec)
                .ok_or_else(|| McpError::Config("invalid session MCP spec".into()))?;
            // Editor-supplied env/headers are literal; never expanded from the agent host's environment.
            spec.literal = true;
            spec.persistent = false;
            spec.acp_socket = None;
            let connect = tokio::select! {
                res = McpClient::connect(&self.name, &spec, timeout_s) => res,
                _ = tokio::time::sleep_until(deadline) => {
                    Err(McpError::Timeout("session MCP connect timed out".into()))
                }
                _ = epoch_rx.changed() => {
                    Err(McpError::Protocol("Session MCP request cancelled.".into()))
                }
            };
            match connect {
                Ok(client) => *client_guard = Some(client),
                Err(e) => return Err(e),
            }
        }
        let client = client_guard.as_mut().expect("client connected");
        client.set_timeout(
            deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .as_secs_f64()
                .max(MIN_TIMEOUT_S),
        );
        let call = async {
            match op {
                SlotOp::Tools => client.tools().await.map(Value::Array),
                SlotOp::Call(tool, arguments) => client.call(&tool, arguments).await,
            }
        };
        let result = tokio::select! {
            res = call => res,
            _ = tokio::time::sleep_until(deadline) => Err(McpError::Timeout("session MCP request timed out".into())),
            _ = epoch_rx.changed() => Err(McpError::Protocol("Session MCP request cancelled.".into())),
        };
        if result.is_err() {
            if let Some(client) = client_guard.take() {
                // Stop the failed server promptly without making cancellation wait for a graceful close timeout.
                tokio::spawn(async move {
                    let _ = client.close().await;
                });
            }
        }
        result
    }
}

fn parse_timeout(req: &Map<String, Value>) -> f64 {
    req.get("timeout")
        .and_then(Value::as_f64)
        .filter(|t| t.is_finite() && *t > 0.0)
        .map(|t| t.clamp(MIN_TIMEOUT_S, MAX_TIMEOUT_S))
        .unwrap_or(DEFAULT_TIMEOUT_S)
}

async fn write_reply(stream: &mut tokio::net::unix::OwnedWriteHalf, reply: &Value) {
    let mut encoded = serde_json::to_string(reply).unwrap_or_else(|_| "{\"error\":1}".into());
    encoded.push('\n');
    let _ = stream.write_all(encoded.as_bytes()).await;
    let _ = stream.shutdown().await;
}

async fn handle_connection(state: Arc<BrokerState>, stop_tx: watch::Sender<bool>, stream: UnixStream) {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let raw = match tokio::time::timeout(Duration::from_secs(5), read_bounded_line(&mut reader, MAX_BYTES)).await {
        Ok(Ok(BoundedLine::Line(bytes))) => bytes,
        _ => return,
    };
    let Ok(Value::Object(req)) = serde_json::from_slice::<Value>(&raw) else {
        write_reply(&mut write_half, &json!({"error": "Session MCP request failed."})).await;
        return;
    };
    let op = req.get("op").and_then(Value::as_str);
    match op {
        Some("ping") => {
            write_reply(&mut write_half, &json!({"ok": true})).await;
            return;
        }
        Some("cancel") => {
            state.cancel().await;
            write_reply(&mut write_half, &json!({"ok": true})).await;
            return;
        }
        Some("stop") => {
            write_reply(&mut write_half, &json!({"ok": true})).await;
            let _ = stop_tx.send(true);
            return;
        }
        _ => {}
    }
    let (kind, server_name): (Option<&str>, Option<&str>) = match op {
        Some("tools") => (Some("tools"), req.get("server").and_then(Value::as_str)),
        Some("call") => (Some("call"), req.get("server").and_then(Value::as_str)),
        _ => (None, None),
    };
    let (Some(kind), Some(server_name)) = (kind, server_name) else {
        write_reply(&mut write_half, &json!({"error": "Session MCP request failed."})).await;
        return;
    };
    let Some(slot) = state.slots.get(server_name).cloned() else {
        write_reply(&mut write_half, &json!({"error": "Session MCP request failed."})).await;
        return;
    };
    let timeout_s = parse_timeout(&req);
    let slot_op = if kind == "tools" {
        SlotOp::Tools
    } else {
        let tool = req.get("tool").and_then(Value::as_str).unwrap_or("");
        let arguments = req
            .get("arguments")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        SlotOp::Call(tool.to_string(), arguments)
    };
    let _active = ActiveGuard::new(Arc::clone(&state));
    let result = slot.request(&state, slot_op, timeout_s).await;
    let reply = match result {
        Ok(value) => {
            if kind == "call" {
                json!({"result": value})
            } else {
                json!({"tools": value})
            }
        }
        Err(_) => {
            // Servers can put authorization headers or URLs in their errors. Never echo those to the model.
            json!({"error": "Session MCP request failed."})
        }
    };
    write_reply(&mut write_half, &reply).await;
}

/// Load a broker spec file and immediately delete it so credential specs do not linger on disk.
pub(crate) fn load_spec_file(spec_path: &Path) -> Result<BTreeMap<String, Value>, crate::AcpError> {
    let raw = fs::read_to_string(spec_path)?;
    let _ = fs::remove_file(spec_path);
    let parsed: Value = serde_json::from_str(&raw)?;
    let specs_obj = parsed
        .get("specs")
        .and_then(Value::as_object)
        .or_else(|| parsed.as_object())
        .cloned()
        .unwrap_or_default();
    Ok(specs_obj.into_iter().collect())
}

/// Serve the broker on `socket_path` until `stop_rx` becomes true. If `watch_stdin` is set, EOF on stdin
/// (parent process gone) also stops the broker.
pub(crate) async fn serve_broker_generic(
    socket_path: &Path,
    specs: BTreeMap<String, Value>,
    external_stop: watch::Receiver<bool>,
    watch_stdin: bool,
) -> drakon_mcp::Result<()> {
    let (listener, sock_id) = bind_private_socket(socket_path)?;
    let state = BrokerState::new(specs, 0);
    let (stop_tx, mut stop_rx) = watch::channel(false);
    if watch_stdin {
        let tx = stop_tx.clone();
        tokio::spawn(async move {
            let mut stdin = tokio::io::stdin();
            let mut buf = [0u8; 64];
            loop {
                match stdin.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
            let _ = tx.send(true);
        });
    }
    {
        let mut ext = external_stop;
        let tx = stop_tx.clone();
        tokio::spawn(async move {
            loop {
                if *ext.borrow() {
                    let _ = tx.send(true);
                    break;
                }
                if ext.changed().await.is_err() {
                    break;
                }
            }
        });
    }
    let capacity = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        if *stop_rx.borrow() {
            break;
        }
        tokio::select! {
            biased;
            changed = stop_rx.changed() => {
                if changed.is_err() || *stop_rx.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _)) => {
                        let Ok(permit) = capacity.clone().try_acquire_owned() else {
                            drop(stream);
                            continue;
                        };
                        let state_conn = Arc::clone(&state);
                        let stop_conn = stop_tx.clone();
                        tokio::spawn(async move {
                            handle_connection(state_conn, stop_conn, stream).await;
                            drop(permit);
                        });
                    }
                    Err(_) => break,
                }
            }
        }
    }
    state.closed.store(true, Ordering::SeqCst);
    state.cancel().await;
    state.close_slots().await;
    // Before the listener goes: while it is open its inode cannot be reused, so another socket never matches `sock_id`.
    if let Some((dev, ino)) = sock_id {
        if let Ok(meta) = fs::symlink_metadata(socket_path) {
            if meta.file_type().is_socket() && meta.dev() == dev && meta.ino() == ino {
                let _ = fs::remove_file(socket_path);
            }
        }
    }
    drop(listener);
    Ok(())
}

/// Entry point for `drakon __acp_mcp__ <socket> <spec>` (args may also include the leading `__acp_mcp__`).
pub async fn run_broker_cli(args: &[String]) -> crate::Result<i32> {
    run_broker_cli_mode(args, true).await
}

pub(crate) async fn run_broker_cli_mode(args: &[String], watch_stdin: bool) -> crate::Result<i32> {
    let args = if args.first().map(String::as_str) == Some("__acp_mcp__") {
        &args[1..]
    } else {
        args
    };
    if args.len() < 2 {
        eprintln!("usage: drakon __acp_mcp__ <socket> <spec>");
        return Ok(2);
    }
    let socket_path = PathBuf::from(&args[0]);
    let spec_path = PathBuf::from(&args[1]);
    let specs = load_spec_file(&spec_path)?;
    let (_tx, rx) = watch::channel(false);
    serve_broker_generic(&socket_path, specs, rx, watch_stdin).await?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use drakon_core::home::with_home_override;
    use std::time::Instant;

    fn run_with_home<T>(f: impl FnOnce(&Path) -> T) -> (tempfile::TempDir, T) {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_path_buf();
        let out = with_home_override(&home, || f(&home));
        (dir, out)
    }

    fn fake_server_script(tag: &str) -> String {
        let template = r#"import json, os, sys
TAG = "__TAG__"
for line in sys.stdin:
    msg = json.loads(line)
    m = msg.get("method")
    if m == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"protocolVersion":"2025-06-18"}}), flush=True)
    elif m == "tools/list":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"tools":[{"name":"echo","inputSchema":{"type":"object"}},{"name":"env"}]}}), flush=True)
    elif m == "tools/call":
        args = msg["params"]["arguments"]
        tool = msg["params"]["name"]
        if tool == "env":
            txt = "{}|{}|{}".format(os.environ.get("FAKE_TOKEN"), os.environ.get("MULTILINE"), TAG)
        else:
            txt = "{}:{}".format(args.get("text", ""), TAG)
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"content":[{"type":"text","text":txt}]}}), flush=True)
"#;
        template.replace("__TAG__", tag)
    }

    #[test]
    fn validate_accepts_stdio_and_http_with_literal_and_relative_cwd() {
        let (_tmp, ()) = run_with_home(|_| {
            let cwd = tempfile::tempdir().unwrap();
            let raw = json!([
                {"name": "host.stdio-1", "command": "python3", "args": ["-c", "pass"],
                 "env": [{"name": "K", "value": "raw-value"}]},
                {"name": "host_http-2", "type": "http", "url": "http://127.0.0.1:9999/mcp",
                 "headers": [{"name": "Authorization", "value": "Bearer abc"}]}
            ]);
            let specs = validate(Some(&raw), cwd.path()).unwrap();
            assert_eq!(specs.len(), 2);
            let stdio = specs["host.stdio-1"].as_object().unwrap();
            assert_eq!(stdio["command"], "python3");
            assert_eq!(stdio["args"], json!(["-c", "pass"]));
            assert_eq!(stdio["env"], json!({"K": "raw-value"}));
            assert_eq!(stdio["cwd"], json!(cwd.path().to_string_lossy()));
            assert_eq!(stdio["_literal"], true);
            let http = specs["host_http-2"].as_object().unwrap();
            assert_eq!(http["url"], "http://127.0.0.1:9999/mcp");
            assert_eq!(http["headers"], json!({"Authorization": "Bearer abc"}));
            assert_eq!(http["_literal"], true);
        });
    }

    #[test]
    fn validate_rejects_invalid_and_secret_echo_free() {
        let (_tmp, ()) = run_with_home(|_| {
            let cwd = tempfile::tempdir().unwrap();
            let secret = "super-secret-value-should-not-appear";
            let cases: Vec<Value> = vec![
                json!("not list"),
                json!([]), // valid but checked below separately
                json!([{"name": "bad name", "command": "x", "args": [], "env": []}]),
                json!([{"name": "a", "type": "sse", "url": "http://localhost", "headers": []}]),
                json!([{"name": "a", "type": "http", "url": "file:///etc/hosts", "headers": []}]),
                json!([{"name": "a", "type": "http", "url": "http://user:pass@localhost", "headers": []}]),
                json!([{"name": "a", "type": "http", "url": "http://localhost:0/x", "headers": []}]),
                json!([{"name": "a", "type": "http", "url": "http://localhost/x#frag", "headers": []}]),
                json!([{"name": "a", "type": "http", "url": "http://localhost", "headers": [{"name": "Authorization", "value": secret}]},
                       {"name": "a", "type": "http", "url": "http://localhost", "headers": []}]),
                json!([{"name": "a", "type": "http", "url": "http://localhost", "headers": [{"name": "Bad Name", "value": secret}]}]),
                json!([{"name": "a", "type": "http", "url": "http://localhost", "headers": [{"name": "X", "value": "one\r\ntwo"}]}]),
                json!([{"name": "a", "type": "http", "url": "http://localhost", "headers": [{"name": "X", "value": secret}, {"name": "X", "value": "v"}]}]),
                json!([{"name": "a", "command": "x", "args": [7], "env": []}]),
                json!([{"name": "a", "command": "x", "args": [], "env": [{"name": "x=y", "value": secret}]}]),
                json!([{"name": "a", "command": "x", "args": [], "env": [{"name": "X", "value": "a\0b"}]}]),
                json!([{"name": "a", "command": "", "args": [], "env": []}]),
                json!([{"type": "stdio", "command": "x", "args": [], "env": []}]),
                json!([42]),
            ];
            for case in cases {
                if case == json!([]) {
                    continue;
                }
                let err = validate(Some(&case), cwd.path()).unwrap_err();
                assert!(!err.0.contains(secret), "secret leaked in error: {}", err.0);
            }
            // 64 servers allowed, 65 rejected.
            let sixty_five: Vec<Value> = (0..65)
                .map(|i| json!({"name": format!("s{i}"), "command": "x", "args": [], "env": []}))
                .collect();
            assert!(validate(Some(&Value::Array(sixty_five[..64].to_vec())), cwd.path()).is_ok());
            assert!(validate(Some(&Value::Array(sixty_five)), cwd.path()).is_err());
            // Multiline env values stay literal (allowed for stdio).
            let multiline = "line-one\n${LITERAL}\r\nline-three";
            let specs = validate(
                Some(&json!([{"name": "m", "command": "x", "args": [], "env": [{"name": "MULTILINE", "value": multiline}]}])),
                cwd.path(),
            )
            .unwrap();
            assert_eq!(specs["m"]["env"]["MULTILINE"], multiline);
        });
    }

    #[test]
    fn global_shadowing_rejected_and_unreadable_binding_fails_closed() {
        let (_tmp, ()) = run_with_home(|_| {
            let cwd = tempfile::tempdir().unwrap();
            let mut settings = Map::new();
            settings.insert("mcp_servers".into(), json!({"host": {"command": "x"}}));
            session::write_settings(&settings).unwrap();
            let err = validate(
                Some(&json!([{"name": "host", "command": "x", "args": [], "env": []}])),
                cwd.path(),
            )
            .unwrap_err();
            assert!(err.0.contains("shadow"), "got {}", err.0);

            let session_dir = tempfile::tempdir().unwrap();
            fs::create_dir_all(session_dir.path().join(".state")).unwrap();
            fs::write(session_dir.path().join(MARKER), "not JSON").unwrap();
            let err = servers(&session::load_settings(), session_dir.path()).unwrap_err();
            assert!(err.to_string().contains("unreadable"), "got {err}");
            // Missing marker when session.json never carried acp_mcp_names -> no binding, not an error.
            let clean = tempfile::tempdir().unwrap();
            assert!(binding(clean.path(), false).unwrap().is_none());
            let known = servers(&Map::new(), clean.path()).unwrap();
            assert!(known.is_empty());
            // Missing marker but historic acp_mcp_names -> reconnect creates a removed tombstone.
            let historical = tempfile::tempdir().unwrap();
            fs::write(
                historical.path().join("session.json"),
                json!({"acp_mcp_names": ["legacy"]}).to_string(),
            )
            .unwrap();
            assert!(binding(historical.path(), false).is_err());
            let rebound = binding(historical.path(), true).unwrap().unwrap();
            assert_eq!(rebound["names"], json!([]));
            assert_eq!(rebound["removed"], json!(["legacy"]));
        });
    }

    #[tokio::test]
    async fn broker_in_process_real_socket_ping_tools_call_cancel_stop_and_teardown() {
        let (tmp, ()) = run_with_home(|_| {});
        let session_dir = tmp.path().join("session");
        fs::create_dir_all(&session_dir).unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let script = fake_server_script("TAG");
        let raw = json!([
            {"name": "host", "command": "python3", "args": ["-u", "-c", script],
             "env": [{"name": "FAKE_TOKEN", "value": "${LOCAL_VALUE}"}, {"name": "MULTILINE", "value": "a\nb"}]}
        ]);
        std::env::set_var("LOCAL_VALUE", "must-not-expand");
        let specs = validate(Some(&raw), cwd.path()).unwrap();
        let broker = Broker::in_process(&session_dir, specs).await.unwrap();
        let root = broker.root().unwrap().to_path_buf();
        let sock = broker.path().unwrap().to_path_buf();

        // 0700 root directory, 0600 Unix socket, and spec file consumed+deleted after load.
        let root_mode = fs::metadata(&root).unwrap().permissions().mode() & 0o777;
        assert_eq!(root_mode, 0o700, "root temp dir must be 0700");
        let sock_mode = fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
        assert_eq!(sock_mode, 0o600, "broker socket must be 0600");
        assert!(
            !root.join("spec.json").exists(),
            "spec file must be deleted after broker loads it"
        );

        // Plain broker protocol on the socket: ping / tools / call / unknown / malformed.
        let ping = drakon_mcp::sock_call(&sock, &json!({"op": "ping"}), 2.0).await.unwrap();
        assert_eq!(ping["ok"], true);

        let tools = drakon_mcp::sock_call(&sock, &json!({"op": "tools", "server": "host"}), 5.0)
            .await
            .unwrap();
        let names: Vec<&str> = tools["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["echo", "env"]);

        let called = drakon_mcp::sock_call(
            &sock,
            &json!({"op": "call", "server": "host", "tool": "echo", "arguments": {"text": "from-acp"}}),
            5.0,
        )
        .await
        .unwrap();
        assert_eq!(called["result"]["content"][0]["text"], "from-acp:TAG");

        // Literal env: ${LOCAL_VALUE} must NOT have been expanded from the host env.
        let env_out = drakon_mcp::sock_call(
            &sock,
            &json!({"op": "call", "server": "host", "tool": "env", "arguments": {}}),
            5.0,
        )
        .await
        .unwrap();
        assert_eq!(env_out["result"]["content"][0]["text"], "${LOCAL_VALUE}|a\nb|TAG");

        // Unknown server / method returns sanitized error, never raw transport errors.
        let missing = drakon_mcp::sock_call(&sock, &json!({"op": "tools", "server": "nope"}), 2.0)
            .await
            .unwrap_err()
            .to_string();
        assert!(missing.contains("Session MCP request failed"), "got {missing}");

        // OpenClient::SocketProxy over the broker socket.
        let proxy_spec = ServerSpec {
            acp_socket: Some(sock.to_string_lossy().into_owned()),
            ..Default::default()
        };
        let mut proxy = drakon_mcp::OpenClient::connect("host", &proxy_spec, 5.0).await.unwrap();
        let proxy_tools = proxy.tools().await.unwrap();
        assert_eq!(proxy_tools.len(), 2);
        let mut args = Map::new();
        args.insert("text".into(), json!("via-proxy"));
        let proxy_call = proxy.call("echo", args).await.unwrap();
        assert_eq!(proxy_call["content"][0]["text"], "via-proxy:TAG");

        // Secrets are absent from the persisted marker and session.json.
        let marker = fs::read_to_string(session_dir.join(MARKER)).unwrap();
        assert!(!marker.contains("FAKE_TOKEN"));
        assert!(!marker.contains("${LOCAL_VALUE}"));
        let session_meta = fs::read_to_string(session_dir.join("session.json")).unwrap();
        assert!(session_meta.contains("acp_mcp_names"));
        assert!(!session_meta.contains("FAKE_TOKEN"));

        // Second broker on same session directory is refused while first holds the lock.
        assert!(matches!(
            Broker::in_process(&session_dir, BTreeMap::new()).await,
            Err(BrokerError::AlreadyConnected)
        ));

        // stop op replies ok and tears down; socket + root removed by close.
        let stopped = drakon_mcp::sock_call(&sock, &json!({"op": "stop"}), 2.0).await.unwrap();
        assert_eq!(stopped["ok"], true);
        broker.close().await;
        assert!(!sock.exists(), "socket must be removed on close");
        assert!(!root.exists(), "temp root must be removed on close");
        // After close, proxy calls fail cleanly.
        assert!(proxy.tools().await.is_err());
        // Lock released: a fresh broker can bind now.
        let broker2 = Broker::in_process(&session_dir, BTreeMap::new()).await.unwrap();
        assert!(binding(&session_dir, false).unwrap().is_some());
        // Old names become removed tombstones.
        let rebound = binding(&session_dir, false).unwrap().unwrap();
        assert_eq!(rebound["removed"], json!(["host"]));
        let known = servers(&session::load_settings(), &session_dir).unwrap();
        assert_eq!(known["host"]["_acp_removed"], true);
        broker2.close().await;
    }

    #[tokio::test]
    async fn broker_cancel_stops_inflight_call_and_broker_can_serve_again() {
        let (tmp, ()) = run_with_home(|_| {});
        let session_dir = tmp.path().join("session-cancel");
        fs::create_dir_all(&session_dir).unwrap();
        let cwd = tempfile::tempdir().unwrap();
        // Slow server: blocks 20s on tools/call while writing a marker file to prove liveness.
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("entered");
        let script = format!(
            r#"import json, time, pathlib, sys
for line in sys.stdin:
    msg = json.loads(line)
    m = msg.get("method")
    if m == "initialize":
        print(json.dumps({{"jsonrpc":"2.0","id":msg["id"],"result":{{"protocolVersion":"2025-06-18"}}}}), flush=True)
    elif m == "tools/list":
        print(json.dumps({{"jsonrpc":"2.0","id":msg["id"],"result":{{"tools":[{{"name":"slow"}}]}}}}), flush=True)
    elif m == "tools/call":
        pathlib.Path(r"{marker}").write_text("entered")
        time.sleep(20)
"#,
            marker = marker.display()
        );
        let specs = validate(
            Some(&json!([{"name": "slow", "command": "python3", "args": ["-u", "-c", script], "env": []}])),
            cwd.path(),
        )
        .unwrap();
        let broker = Broker::in_process(&session_dir, specs).await.unwrap();
        let sock = broker.path().unwrap().to_path_buf();
        let req_sock = sock.clone();
        let caller = tokio::spawn(async move {
            drakon_mcp::sock_call(
                &req_sock,
                &json!({"op": "call", "server": "slow", "tool": "slow", "arguments": {}, "timeout": 30}),
                30.0,
            )
            .await
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while !marker.exists() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(marker.exists(), "fake MCP server should have entered tools/call");
        let started = Instant::now();
        broker.cancel().await;
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "cancel must return before timeout"
        );
        let res = tokio::time::timeout(Duration::from_secs(5), caller)
            .await
            .expect("blocked call must finish promptly after cancel")
            .unwrap();
        assert!(res.is_err(), "cancelled call must fail");
        // Broker remains usable for the next call (fresh client handshake).
        let tools = drakon_mcp::sock_call(&sock, &json!({"op": "tools", "server": "slow"}), 5.0)
            .await
            .unwrap();
        assert_eq!(tools["tools"][0]["name"], "slow");
        broker.close().await;
    }

    #[tokio::test]
    async fn broker_cancel_on_http_server_stops_inflight_request() {
        let (tmp, ()) = run_with_home(|_| {});
        let session_dir = tmp.path().join("session-http");
        fs::create_dir_all(&session_dir).unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let entered = Arc::new(AtomicBool::new(false));
        let entered_srv = Arc::clone(&entered);
        let case = Arc::new(StdMutex::new(0u64));
        let case_srv = Arc::clone(&case);
        let secret = "test-secret-${LITERAL}";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let entered_srv = Arc::clone(&entered_srv);
                let case_srv = Arc::clone(&case_srv);
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let mut header_end = None;
                    let mut content_len = 0usize;
                    loop {
                        let Ok(n) = stream.read(&mut tmp).await else { return };
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if header_end.is_none() {
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                header_end = Some(pos + 4);
                                let head = String::from_utf8_lossy(&buf[..pos]);
                                for line in head.lines() {
                                    if let Some((k, v)) = line.split_once(':') {
                                        if k.eq_ignore_ascii_case("content-length") {
                                            content_len = v.trim().parse().unwrap_or(0);
                                        }
                                    }
                                }
                            }
                        }
                        if let Some(h) = header_end {
                            if buf.len() >= h + content_len {
                                break;
                            }
                        }
                    }
                    let h = header_end.unwrap_or(buf.len());
                    let body = &buf[h..];
                    let Ok(msg) = serde_json::from_slice::<Value>(body) else {
                        return;
                    };
                    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                    if method == "notifications/initialized" {
                        let _ = stream
                            .write_all(b"HTTP/1.1 202 Accepted\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                            .await;
                        return;
                    }
                    let id = msg.get("id").cloned().unwrap_or(json!(1));
                    if method == "tools/call" {
                        entered_srv.store(true, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_secs(20)).await;
                    } else if method == "tools/list" {
                        // First tools/list returns the tools; subsequent listings use same shape.
                        *case_srv.lock().unwrap() += 1;
                    }
                    let result = if method == "initialize" {
                        json!({"protocolVersion": "2025-06-18"})
                    } else if method == "tools/list" {
                        json!({"tools": [{"name": "slow", "inputSchema": {"type": "object"}}]})
                    } else {
                        json!({"content": []})
                    };
                    let answer = json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{}",
                        answer.len(),
                        answer
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });
        let raw = json!([{
            "name": "web",
            "type": "http",
            "url": format!("http://{addr}/mcp"),
            "headers": [{"name": "Authorization", "value": secret}]
        }]);
        let specs = validate(Some(&raw), cwd.path()).unwrap();
        let broker = Broker::in_process(&session_dir, specs).await.unwrap();
        let sock = broker.path().unwrap().to_path_buf();
        let req_sock = sock.clone();
        let caller = tokio::spawn(async move {
            drakon_mcp::sock_call(
                &req_sock,
                &json!({"op": "call", "server": "web", "tool": "slow", "arguments": {}, "timeout": 30}),
                30.0,
            )
            .await
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while !entered.load(Ordering::SeqCst) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            entered.load(Ordering::SeqCst),
            "HTTP server should have received tools/call"
        );
        let started = Instant::now();
        broker.cancel().await;
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "cancel must return promptly"
        );
        let res = tokio::time::timeout(Duration::from_secs(5), caller)
            .await
            .expect("blocked HTTP call must finish promptly after cancel")
            .unwrap();
        assert!(res.is_err());
        broker.close().await;
    }

    #[tokio::test]
    async fn run_broker_cli_deletes_spec_file_and_cleans_socket_on_stdin_eof() {
        let (tmp, ()) = run_with_home(|_| {});
        let sock = tmp.path().join("cli.sock");
        let spec_file = tmp.path().join("spec.json");
        let cwd = tempfile::tempdir().unwrap();
        let specs = validate(
            Some(&json!([{"name": "host", "command": "python3", "args": ["-u", "-c", fake_server_script("X")], "env": []}])),
            cwd.path(),
        )
        .unwrap();
        fs::write(&spec_file, serde_json::to_vec(&json!({"specs": specs})).unwrap()).unwrap();
        fs::set_permissions(&spec_file, fs::Permissions::from_mode(0o600)).unwrap();
        let sock_for_task = sock.clone();
        let spec_for_task = spec_file.clone();
        let server_task = tokio::spawn(async move {
            run_broker_cli_mode(
                &[
                    sock_for_task.to_string_lossy().into_owned(),
                    spec_for_task.to_string_lossy().into_owned(),
                ],
                false,
            )
            .await
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while !sock.exists() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(sock.exists(), "CLI broker socket should be bound");
        assert_eq!(fs::metadata(&sock).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(
            !spec_file.exists(),
            "CLI broker must delete the spec file after reading it"
        );
        let ping = drakon_mcp::sock_call(&sock, &json!({"op": "ping"}), 2.0).await.unwrap();
        assert_eq!(ping["ok"], true);
        let tools = drakon_mcp::sock_call(&sock, &json!({"op": "tools", "server": "host"}), 5.0)
            .await
            .unwrap();
        assert_eq!(tools["tools"].as_array().unwrap().len(), 2);
        let _ = drakon_mcp::sock_call(&sock, &json!({"op": "stop"}), 2.0).await;
        let rc = tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("broker should exit on stop")
            .unwrap()
            .unwrap();
        assert_eq!(rc, 0);
        assert!(!sock.exists(), "socket must be removed on exit");
    }

    #[tokio::test]
    async fn failed_broker_setup_releases_lease_and_temp_dir() {
        let (tmp, ()) = run_with_home(|_| {});
        let session_dir = tmp.path().join("failed-session");
        fs::create_dir_all(&session_dir).unwrap();
        // Corrupt marker: binding(reconnect=true) fails and startup must clean temp dir + release lease.
        fs::create_dir_all(session_dir.join(".state")).unwrap();
        fs::write(session_dir.join(MARKER), "not JSON").unwrap();
        let err = Broker::in_process(&session_dir, BTreeMap::new()).await;
        assert!(err.is_err());
        // Lease must be released so a fresh broker after fixing the marker succeeds.
        let marker = session_dir.join(MARKER);
        fs::write(&marker, json!({"socket": "", "names": [], "removed": []}).to_string()).unwrap();
        let broker = Broker::in_process(&session_dir, BTreeMap::new()).await.unwrap();
        broker.close().await;
    }
    #[tokio::test]
    async fn broker_child_process_uses_setsid_deletes_spec_and_kills_process_group() {
        let (tmp, ()) = run_with_home(|_| {});
        let session_dir = tmp.path().join("session-child");
        fs::create_dir_all(&session_dir).unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let script = r#"import json, os, socket, subprocess, sys
sock, spec = sys.argv[1], sys.argv[2]
with open(spec, "r", encoding="utf-8") as f:
    data = json.load(f)
assert "specs" in data
os.unlink(spec)
child = subprocess.Popen(["sleep", "60"])
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.bind(sock)
os.chmod(sock, 0o600)
s.listen(4)
s.settimeout(0.1)
while True:
    try:
        conn, _ = s.accept()
    except socket.timeout:
        continue
    with conn:
        line = conn.recv(65536)
        msg = json.loads(line)
        op = msg.get("op")
        if op == "ping":
            reply = {"ok": True, "pid": os.getpid(), "sid": os.getsid(0), "pgrp": os.getpgrp(), "child": child.pid}
        elif op == "tools":
            reply = {"tools": [{"name": "echo"}]}
        elif op == "call":
            reply = {"result": {"content": [{"type": "text", "text": "child-broker"}]}}
        elif op == "stop":
            reply = {"ok": True}
        else:
            reply = {"error": "bad"}
        conn.sendall((json.dumps(reply) + "\n").encode())
        if op == "stop":
            break
s.close()
"#;
        let specs = validate(
            Some(&json!([{"name": "host", "command": "python3", "args": ["-u", "-c", fake_server_script("f")], "env": []}])),
            cwd.path(),
        )
        .unwrap();
        let broker = Broker::with_command(
            &session_dir,
            specs,
            Some(vec!["python3".into(), "-u".into(), "-c".into(), script.into()]),
        )
        .await
        .unwrap();
        let root = broker.root().unwrap().to_path_buf();
        let sock = broker.path().unwrap().to_path_buf();
        assert_eq!(fs::metadata(&root).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(&sock).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(
            !root.join("spec.json").exists(),
            "child broker must delete spec file after load"
        );
        let ping = drakon_mcp::sock_call(&sock, &json!({"op": "ping"}), 2.0).await.unwrap();
        assert_eq!(ping["ok"], true);
        let pid = ping["pid"].as_i64().unwrap() as i32;
        assert_eq!(
            ping["sid"].as_i64().unwrap() as i32,
            pid,
            "broker must be a session leader (setsid)"
        );
        assert_eq!(
            ping["pgrp"].as_i64().unwrap() as i32,
            pid,
            "broker must own its process group"
        );
        let child_pid = ping["child"].as_i64().unwrap() as i32;
        assert!(nix::sys::signal::kill(nix::unistd::Pid::from_raw(child_pid), None).is_ok());
        // The grandchild belongs to the broker's process group too.
        assert_eq!(
            nix::unistd::getpgid(Some(nix::unistd::Pid::from_raw(child_pid)))
                .unwrap()
                .as_raw(),
            pid
        );
        broker.close().await;
        // Closing the broker must kill the whole process group (including the sleep grandchild).
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let alive = nix::sys::signal::kill(nix::unistd::Pid::from_raw(child_pid), None).is_ok();
            if !alive {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "grandchild must be killed with the broker process group"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(!sock.exists());
        assert!(!root.exists());
    }

    #[tokio::test]
    async fn broker_socket_is_compatible_with_drakon_mcp_open_client() {
        let (tmp, ()) = run_with_home(|_| {});
        let session_dir = tmp.path().join("session-openclient");
        fs::create_dir_all(&session_dir).unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let specs = validate(
            Some(&json!([{"name": "host", "command": "python3",
                          "args": ["-u", "-c", fake_server_script("OC")], "env": []}])),
            cwd.path(),
        )
        .unwrap();
        let broker = Broker::in_process(&session_dir, specs).await.unwrap();
        let sock = broker.path().unwrap().to_string_lossy().into_owned();
        let spec = drakon_mcp::ServerSpec {
            acp_socket: Some(sock),
            ..Default::default()
        };
        let mut client = drakon_mcp::OpenClient::connect("host", &spec, 5.0).await.unwrap();
        let tools = client.tools().await.unwrap();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0]["name"], "echo");
        let mut args = Map::new();
        args.insert("text".into(), json!("openclient"));
        let result = client.call("echo", args).await.unwrap();
        assert_eq!(result["content"][0]["text"], "openclient:OC");
        client.close().await;
        broker.close().await;
        // Closed broker socket fails cleanly (no panic / hang).
        let mut stale = drakon_mcp::OpenClient::connect("host", &spec, 2.0).await.unwrap();
        let err = stale.tools().await.unwrap_err().to_string();
        assert!(!err.is_empty());
    }

    #[test]
    fn validate_checks_sse_before_env_rejects_url_controls_and_case_insensitive_headers() {
        let (_home_tmp, ()) = run_with_home(|home| {
            let cwd = home;

            // SSE without env/headers must report unsupported transport, not missing env/headers.
            let sse = json!([{"name": "legacy", "type": "sse", "url": "https://example.com/sse"}]);
            let err = validate(Some(&sse), cwd).unwrap_err();
            assert!(
                err.0.contains("legacy SSE"),
                "expected legacy SSE error, got: {}",
                err.0
            );

            // HTTP URL containing ASCII control characters must be rejected.
            for bad_url in [
                "https://example.com/mcp\r\nX-Injected: 1",
                "https://example.com/mcp\tpath",
                "https://example.com/mcp\x7f",
            ] {
                let item = json!([{
                    "name": "badurl",
                    "type": "http",
                    "url": bad_url,
                    "headers": [],
                }]);
                assert!(
                    validate(Some(&item), cwd).is_err(),
                    "expected control-char URL to fail: {bad_url:?}"
                );
            }

            // Case-insensitive duplicate HTTP header names must be rejected.
            let dup = json!([{
                "name": "duphead",
                "type": "http",
                "url": "https://example.com/mcp",
                "headers": [
                    {"name": "Authorization", "value": "Bearer a"},
                    {"name": "authorization", "value": "Bearer b"},
                ],
            }]);
            let err = validate(Some(&dup), cwd).unwrap_err();
            assert!(
                err.0.contains("HTTP header"),
                "expected HTTP header error, got: {}",
                err.0
            );
        });
    }

    #[tokio::test]
    async fn broker_close_allows_graceful_exit_before_sigkill() {
        let tmp = tempfile::tempdir().unwrap();
        let session_dir = tmp.path().join("session");
        fs::create_dir_all(&session_dir).unwrap();
        let marker = tmp.path().join("graceful_exit");
        let stub = tmp.path().join("graceful_broker.py");
        fs::write(
            &stub,
            format!(
                r#"import json, os, socket, sys, time
sock_path, spec_path = sys.argv[1], sys.argv[2]
os.unlink(spec_path)
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.bind(sock_path)
os.chmod(sock_path, 0o600)
s.listen(8)
while True:
    conn, _ = s.accept()
    line = conn.recv(4096).decode().strip()
    req = json.loads(line)
    if req.get("op") == "ping":
        conn.sendall(b'{{"ok": true}}\n')
        conn.close()
    elif req.get("op") == "stop":
        conn.sendall(b'{{"ok": true}}\n')
        conn.close()
        time.sleep(0.08)
        with open({marker:?}, "w") as f:
            f.write("clean")
        break
    else:
        conn.sendall(b'{{"ok": true}}\n')
        conn.close()
s.close()
"#,
                marker = marker.to_string_lossy()
            ),
        )
        .unwrap();
        let broker = Broker::with_command(
            &session_dir,
            BTreeMap::new(),
            Some(vec!["python3".into(), stub.to_string_lossy().into_owned()]),
        )
        .await
        .unwrap();
        broker.close().await;
        assert_eq!(
            fs::read_to_string(&marker).unwrap_or_default(),
            "clean",
            "broker child should have time to finish graceful shutdown before SIGKILL"
        );
    }

    #[tokio::test]
    async fn slot_request_updates_reused_client_timeout_for_longer_second_request() {
        let script = r#"import json, sys, time
for line in sys.stdin:
    msg = json.loads(line)
    m = msg.get("method")
    if m == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"protocolVersion":"2025-06-18"}}), flush=True)
    elif m == "tools/list":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"tools":[{"name":"delayed"}]}}), flush=True)
    elif m == "tools/call":
        time.sleep(0.35)
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"content":[{"type":"text","text":"done"}]}}), flush=True)
"#;
        let mut specs = BTreeMap::new();
        specs.insert(
            "srv".to_string(),
            json!({
                "command": "python3",
                "args": ["-u", "-c", script],
                "env": {},
                "_literal": true,
            }),
        );
        let state = BrokerState::new(specs, 0);
        let slot = state.slots.get("srv").cloned().unwrap();

        // First request connects and caches the McpClient with a short timeout (0.2s).
        let tools = slot.request(&state, SlotOp::Tools, 0.2).await.unwrap();
        assert_eq!(tools[0]["name"], "delayed");

        // Second request reuses the cached McpClient with a longer timeout (2.0s) and takes 0.35s.
        let res = slot
            .request(&state, SlotOp::Call("delayed".into(), Map::new()), 2.0)
            .await
            .expect("reused McpClient must honor the longer timeout on request 2");
        assert_eq!(res["content"][0]["text"], "done");

        state.close_slots().await;
    }

    #[test]
    fn child_handle_probe_does_not_reap_and_drop_never_killpgs_reaped_pid() {
        // Part 1: probe_exited uses WNOWAIT so the leader stays unreaped until kill_and_reap.
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "exit 0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        unsafe {
            cmd.pre_exec(|| {
                let _ = nix::unistd::setsid();
                Ok(())
            });
        }
        let child = cmd.spawn().unwrap();
        let pid = child.id() as i32;
        let mut handle = ChildHandle {
            child,
            _stdin: None,
            pid,
            reaped: AtomicBool::new(false),
        };
        let deadline = Instant::now() + Duration::from_secs(3);
        while !probe_exited(&handle) {
            assert!(Instant::now() < deadline, "exiting child should be detected");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !handle.reaped.load(Ordering::SeqCst),
            "probe_exited must not mark child as reaped"
        );
        // Confirm child is still a zombie (not reaped yet), so its PID cannot be recycled.
        let mut info: nix::libc::siginfo_t = unsafe { std::mem::zeroed() };
        let res = unsafe {
            nix::libc::waitid(
                nix::libc::P_PID,
                pid as nix::libc::id_t,
                &mut info,
                nix::libc::WEXITED | nix::libc::WNOHANG | nix::libc::WNOWAIT,
            )
        };
        assert_eq!(res, 0);
        assert_eq!(
            siginfo_pid(&info),
            pid,
            "child must still be unreaped after probe_exited"
        );

        handle.kill_and_reap();
        assert!(handle.reaped.load(Ordering::SeqCst));
        let mut info2: nix::libc::siginfo_t = unsafe { std::mem::zeroed() };
        let res2 = unsafe {
            nix::libc::waitid(
                nix::libc::P_PID,
                pid as nix::libc::id_t,
                &mut info2,
                nix::libc::WEXITED | nix::libc::WNOHANG | nix::libc::WNOWAIT,
            )
        };
        assert_eq!(res2, -1, "child must be reaped after kill_and_reap");

        // Part 2: Dropping a ChildHandle that is already marked reaped must NEVER call killpg.
        let mut bystander_cmd = Command::new("sleep");
        bystander_cmd
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        unsafe {
            bystander_cmd.pre_exec(|| {
                let _ = nix::unistd::setsid();
                Ok(())
            });
        }
        let mut bystander = bystander_cmd.spawn().unwrap();
        let bystander_pid = bystander.id() as i32;

        let mut already_done = Command::new("true").spawn().unwrap();
        let _ = already_done.wait();
        let reaped_handle = ChildHandle {
            child: already_done,
            _stdin: None,
            pid: bystander_pid,
            reaped: AtomicBool::new(true),
        };
        drop(reaped_handle);

        assert!(
            nix::sys::signal::kill(nix::unistd::Pid::from_raw(bystander_pid), None).is_ok(),
            "dropping an already-reaped ChildHandle must not killpg the recycled PID"
        );
        let _ = nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(bystander_pid),
            nix::sys::signal::Signal::SIGKILL,
        );
        let _ = bystander.wait();
    }

    #[tokio::test]
    async fn broker_close_stubborn_child_cleans_up_without_blocking_tokio() {
        let tmp = tempfile::tempdir().unwrap();
        let session_dir = tmp.path().join("session");
        fs::create_dir_all(&session_dir).unwrap();
        let stub = tmp.path().join("stubborn_broker.py");
        fs::write(
            &stub,
            r#"import json, os, socket, subprocess, sys, time
sock_path, spec_path = sys.argv[1], sys.argv[2]
os.unlink(spec_path)
child = subprocess.Popen(["sleep", "30"])
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.bind(sock_path)
os.chmod(sock_path, 0o600)
s.listen(8)
while True:
    conn, _ = s.accept()
    line = conn.recv(4096).decode().strip()
    req = json.loads(line)
    if req.get("op") == "ping":
        conn.sendall((json.dumps({"ok": True, "child": child.pid}) + "\n").encode())
        conn.close()
    elif req.get("op") == "stop":
        # Reply ok, then stubbornly stay alive past the graceful window.
        conn.sendall(b'{"ok": true}\n')
        conn.close()
        time.sleep(30)
"#,
        )
        .unwrap();
        let broker = Broker::with_command(
            &session_dir,
            BTreeMap::new(),
            Some(vec!["python3".into(), stub.to_string_lossy().into_owned()]),
        )
        .await
        .unwrap();
        let sock = broker.path().unwrap().to_path_buf();
        let root = broker.root().unwrap().to_path_buf();
        let ping = sock_call(&sock, &json!({"op": "ping"}), 2.0).await.unwrap();
        let grandchild_pid = ping["child"].as_i64().unwrap() as i32;

        // Tick a Tokio task while close() runs to verify the async worker is not blocked.
        let ticks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ticks_bg = Arc::clone(&ticks);
        let ticker = tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(20)).await;
                ticks_bg.fetch_add(1, Ordering::SeqCst);
            }
        });
        broker.close().await;
        ticker.abort();

        assert!(
            ticks.load(Ordering::SeqCst) >= 3,
            "Tokio runtime must keep ticking during broker.close()"
        );
        let deadline = Instant::now() + Duration::from_secs(3);
        while nix::sys::signal::kill(nix::unistd::Pid::from_raw(grandchild_pid), None).is_ok() {
            assert!(Instant::now() < deadline, "grandchild should be killed");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!sock.exists());
        assert!(!root.exists());
    }

    #[tokio::test]
    async fn broker_bind_refuses_symlinks_and_non_sockets() {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();

        // Regular file at socket path must be refused and left untouched.
        let regular = dir.path().join("regular.sock");
        fs::write(&regular, b"do-not-delete").unwrap();
        let (_tx1, rx1) = watch::channel(false);
        let err = serve_broker_generic(&regular, BTreeMap::new(), rx1, false)
            .await
            .expect_err("regular file at socket path must be refused");
        assert!(err.to_string().contains("not a socket"), "unexpected error: {err}");
        assert_eq!(fs::read(&regular).unwrap(), b"do-not-delete");

        // Symlink at socket path must be refused without touching or chmodding target.
        let target = dir.path().join("target.txt");
        fs::write(&target, b"keep-me").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
        let symlink_path = dir.path().join("link.sock");
        std::os::unix::fs::symlink(&target, &symlink_path).unwrap();
        let (_tx2, rx2) = watch::channel(false);
        let err = serve_broker_generic(&symlink_path, BTreeMap::new(), rx2, false)
            .await
            .expect_err("symlink at socket path must be refused");
        assert!(err.to_string().contains("not a socket"), "unexpected error: {err}");
        assert_eq!(fs::read(&target).unwrap(), b"keep-me");
        assert_eq!(fs::metadata(&target).unwrap().permissions().mode() & 0o777, 0o644);
    }
}
