//! Persistent stdio MCP daemon over a 0600 Unix domain socket + reusable `sock_call`.

use crate::transport::MAX_RPC_BYTES;
pub use crate::transport::{read_bounded_line, BoundedLine};
use crate::{
    drakon_home, expand, safe_duration, sanitize_timeout, McpClient, McpError, Result, ServerSpec, DAEMON_IDLE_S,
    MAX_TIMEOUT_S, TIMEOUT_S,
};
use nix::fcntl::{Flock, FlockArg};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{watch, Mutex as AsyncMutex, Semaphore};

/// Longest socket path we place (Unix `sun_path` is 108 bytes on Linux and 104 on macOS, including the NUL).
const SOCKET_PATH_LIMIT: usize = 96;

/// Short timeout for reading the single-line JSON request from a local Unix socket client.
const DAEMON_REQ_READ_TIMEOUT_S: f64 = 5.0;

/// Maximum concurrent client connections accepted by the persistent MCP daemon.
const MAX_CONCURRENT_CONNS: usize = 32;

/// Create `dir` (and missing parents) with mode 0700 and verify an existing directory is ours, not a symlink,
/// and not group/world accessible.
fn ensure_private_dir(dir: &Path) -> Result<()> {
    let uid = nix::unistd::Uid::current().as_raw();
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    if let Err(err) = builder.create(dir) {
        if err.kind() != std::io::ErrorKind::AlreadyExists {
            return Err(err.into());
        }
    }
    let meta = std::fs::symlink_metadata(dir)?;
    if !meta.file_type().is_dir() {
        return Err(McpError::Config(format!(
            "the MCP socket directory {} is not a directory owned by this user",
            dir.display()
        )));
    }
    if meta.uid() != uid {
        return Err(McpError::Config(format!(
            "the MCP socket directory {} is not owned by this user",
            dir.display()
        )));
    }
    if meta.permissions().mode() & 0o077 != 0 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Stable Unix socket path for a persistent stdio server (changes when command/args/cwd/env change).
/// Falls back to a private per-uid directory under the temp dir when the path exceeds 96 bytes.
pub fn socket_path(name: &str, spec: &ServerSpec) -> Result<PathBuf> {
    let mut env_expanded: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in &spec.env {
        env_expanded.insert(k.clone(), if spec.literal { v.clone() } else { expand(v) });
    }
    let sig_payload = json!({
        "args": spec.args,
        "command": spec.command,
        "cwd": spec.cwd,
        "env": env_expanded,
    });
    let serialized = serde_json::to_string(&sig_payload)?;
    let hash = hex::encode(Sha256::digest(serialized.as_bytes()));
    let sig = &hash[..12];

    let root = drakon_home().join("mcp");
    ensure_private_dir(&root)?;

    let short: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
                c
            } else {
                '_'
            }
        })
        .take(20)
        .collect();

    let path = root.join(format!("{short}-{sig}.sock"));
    if path.as_os_str().as_bytes().len() <= SOCKET_PATH_LIMIT {
        return Ok(path);
    }
    let uid = nix::unistd::Uid::current().as_raw();
    let fallback_dir = std::env::temp_dir().join(format!("drakon-mcp-{uid}"));
    ensure_private_dir(&fallback_dir)?;
    let fallback = fallback_dir.join(format!("{short}-{sig}.sock"));
    if fallback.as_os_str().as_bytes().len() <= SOCKET_PATH_LIMIT {
        return Ok(fallback);
    }
    let shortened = fallback_dir.join(format!("{sig}.sock"));
    if shortened.as_os_str().as_bytes().len() <= SOCKET_PATH_LIMIT {
        return Ok(shortened);
    }
    Err(McpError::Config(
        "the MCP socket path is too long for a Unix socket".into(),
    ))
}

fn lock_path_for(sock_path: &Path) -> PathBuf {
    let mut os = sock_path.as_os_str().to_os_string();
    os.push(".lock");
    PathBuf::from(os)
}

async fn acquire_startup_lock(sock_path: &Path, wait_limit: Duration) -> Result<Flock<std::fs::File>> {
    if let Some(parent) = sock_path.parent() {
        if !parent.as_os_str().is_empty() {
            ensure_private_dir(parent)?;
        }
    }
    let lock_path = lock_path_for(sock_path);
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(&lock_path)?;
    let deadline = Instant::now() + wait_limit;
    loop {
        match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
            Ok(guard) => return Ok(guard),
            #[allow(unreachable_patterns)]
            Err((returned, nix::errno::Errno::EWOULDBLOCK | nix::errno::Errno::EAGAIN)) => {
                file = returned;
                if Instant::now() >= deadline {
                    return Err(McpError::Timeout(
                        "timed out waiting for persistent MCP daemon startup lock".into(),
                    ));
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err((_file, errno)) => {
                return Err(McpError::Io(std::io::Error::from_raw_os_error(errno as i32)));
            }
        }
    }
}

fn socket_id(path: &Path) -> Option<(u64, u64)> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_socket() || meta.uid() != nix::unistd::Uid::current().as_raw() {
        return None;
    }
    Some((meta.dev(), meta.ino()))
}

fn unlink_socket(path: &Path, ident: Option<(u64, u64)>) {
    if let Some(expected) = ident {
        if socket_id(path) == Some(expected) {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Reusable one-shot JSON-line call over a Unix domain socket (used by both
/// `PersistentClient` and `drakon-acp`'s per-session MCP broker).
pub async fn sock_call(sock_path: &Path, payload: &Value, timeout_s: f64) -> Result<Value> {
    if !timeout_s.is_finite() || timeout_s <= 0.0 {
        return Err(McpError::Config("timeout must be a positive finite number".into()));
    }
    let dur = Duration::from_secs_f64(timeout_s.min(MAX_TIMEOUT_S));
    let mut body = serde_json::to_string(payload)?;
    body.push('\n');

    let res = tokio::time::timeout(dur, async {
        let mut stream = UnixStream::connect(sock_path)
            .await
            .map_err(|e| McpError::Transport(format!("the persistent MCP proxy could not be reached ({e})")))?;
        stream
            .write_all(body.as_bytes())
            .await
            .map_err(|e| McpError::Transport(format!("the persistent MCP proxy could not be reached ({e})")))?;
        stream
            .shutdown()
            .await
            .map_err(|e| McpError::Transport(format!("the persistent MCP proxy could not be reached ({e})")))?;
        let mut buf = Vec::new();
        stream
            .take((MAX_RPC_BYTES as u64).saturating_add(1))
            .read_to_end(&mut buf)
            .await
            .map_err(|e| McpError::Transport(format!("the persistent MCP proxy could not be reached ({e})")))?;
        if buf.len() > MAX_RPC_BYTES {
            return Err(McpError::Protocol(format!(
                "the persistent MCP proxy returned a reply larger than {MAX_RPC_BYTES} bytes"
            )));
        }
        Ok::<Vec<u8>, McpError>(buf)
    })
    .await
    .map_err(|_| McpError::Timeout(format!("no answer from the server in {timeout_s} seconds")))??;

    let raw = String::from_utf8_lossy(&res).trim().to_string();
    if raw.is_empty() {
        return Err(McpError::Transport(
            "the persistent MCP proxy closed without answering".into(),
        ));
    }
    let data: Value = serde_json::from_str(&raw)
        .map_err(|_| McpError::Protocol("the persistent MCP proxy returned an invalid reply".into()))?;
    if !data.is_object() {
        return Err(McpError::Protocol(
            "the persistent MCP proxy returned an invalid reply".into(),
        ));
    }
    if let Some(err) = data.get("error").filter(|v| !v.is_null()) {
        let msg = err.as_str().map(str::to_string).unwrap_or_else(|| err.to_string());
        // Python raises even for an empty message (`raise McpError(str(data["error"]))`).
        return Err(McpError::Protocol(msg));
    }
    Ok(data)
}

enum PingStatus {
    Alive,
    Stale,
    TimedOut,
    Other(McpError),
}

/// Probe a persistent daemon socket with `{"op": "ping"}`, distinguishing genuinely dead/stale
/// sockets (`ConnectionRefused` / `NotFound`) from timeouts (where a live daemon may still be busy).
async fn ping_socket(sock_path: &Path, timeout_s: f64) -> PingStatus {
    let dur = safe_duration(timeout_s, 2.0, 0.001);
    let body = "{\"op\":\"ping\"}\n";

    let io_res = tokio::time::timeout(dur, async {
        let mut stream = match UnixStream::connect(sock_path).await {
            Ok(s) => s,
            Err(e) => return Err(e),
        };
        stream.write_all(body.as_bytes()).await?;
        stream.shutdown().await?;
        let mut buf = Vec::new();
        stream.take(64 * 1024).read_to_end(&mut buf).await?;
        Ok(buf)
    })
    .await;

    let buf = match io_res {
        Err(_) => return PingStatus::TimedOut,
        Ok(Err(e)) => {
            return match e.kind() {
                std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound => PingStatus::Stale,
                _ => PingStatus::Other(McpError::Transport(format!(
                    "the persistent MCP proxy could not be reached ({e})"
                ))),
            };
        }
        Ok(Ok(b)) => b,
    };

    let raw = String::from_utf8_lossy(&buf).trim().to_string();
    if raw.is_empty() {
        return PingStatus::Other(McpError::Transport(
            "the persistent MCP proxy closed without answering".into(),
        ));
    }
    match serde_json::from_str::<Value>(&raw) {
        Ok(v) if v.is_object() => {
            if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
                let msg = err.as_str().map(str::to_string).unwrap_or_else(|| err.to_string());
                PingStatus::Other(McpError::Protocol(msg))
            } else {
                PingStatus::Alive
            }
        }
        _ => PingStatus::Other(McpError::Protocol(
            "the persistent MCP proxy returned an invalid reply".into(),
        )),
    }
}

/// Bind a 0600 Unix listener at `sock_path` (replacing a stale socket of our own) and return
/// `(listener, socket_inode_id)`. Ensures the parent directory is private (`0700`) and propagates
/// `set_permissions(0o600)` errors.
pub fn bind_private_socket(sock_path: &Path) -> Result<(UnixListener, Option<(u64, u64)>)> {
    if let Some(parent) = sock_path.parent() {
        if !parent.as_os_str().is_empty() {
            ensure_private_dir(parent)?;
        }
    }
    let uid = nix::unistd::Uid::current().as_raw();
    match std::fs::symlink_metadata(sock_path) {
        Ok(meta) => {
            if meta.file_type().is_socket() && meta.uid() == uid {
                let _ = std::fs::remove_file(sock_path);
            } else {
                return Err(McpError::Config(format!(
                    "refusing to replace {}: not a socket owned by this user",
                    sock_path.display()
                )));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    let listener = UnixListener::bind(sock_path)?;
    if let Err(err) = std::fs::set_permissions(sock_path, std::fs::Permissions::from_mode(0o600)) {
        drop(listener);
        let _ = std::fs::remove_file(sock_path);
        return Err(err.into());
    }
    let id = socket_id(sock_path);
    Ok((listener, id))
}

fn pid_is_alive(pid: u32) -> bool {
    let raw = match i32::try_from(pid) {
        Ok(v) if v > 0 => v,
        _ => return false,
    };
    matches!(
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(raw), None),
        Ok(()) | Err(nix::errno::Errno::EPERM)
    )
}

struct ActiveOpGuard {
    active_ops: Arc<AtomicUsize>,
    last_active: Arc<StdMutex<Instant>>,
}

impl ActiveOpGuard {
    fn enter(active_ops: Arc<AtomicUsize>, last_active: Arc<StdMutex<Instant>>) -> Self {
        active_ops.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut ts) = last_active.lock() {
            *ts = Instant::now();
        }
        Self {
            active_ops,
            last_active,
        }
    }
}

impl Drop for ActiveOpGuard {
    fn drop(&mut self) {
        if let Ok(mut ts) = self.last_active.lock() {
            *ts = Instant::now();
        }
        self.active_ops.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Keep one stdio MCP server alive behind a `0600` Unix domain socket until idle for `idle_s`.
pub async fn serve_daemon(name: &str, spec: &ServerSpec, idle_s: f64) -> Result<i32> {
    let sock_path = socket_path(name, spec)?;
    serve_daemon_at(name, spec, &sock_path, idle_s).await
}

/// Same as [`serve_daemon`] but accepts an explicit socket path (useful in tests).
pub async fn serve_daemon_at(name: &str, spec: &ServerSpec, sock_path: &Path, idle_s: f64) -> Result<i32> {
    let mut non_persistent = spec.clone();
    non_persistent.persistent = false;

    // Connect and complete MCP `initialize` BEFORE binding the socket so callers polling for the
    // socket never race with slow server startup or mistake initialization for a hung daemon.
    let client = McpClient::connect(name, &non_persistent, TIMEOUT_S).await?;
    let broken_flag = client.broken_flag();
    let child_pid = client.child_pid();

    let (listener, sock_id) = match bind_private_socket(sock_path) {
        Ok(pair) => pair,
        Err(e) => {
            client.close().await;
            return Err(e);
        }
    };

    let idle_limit = safe_duration(idle_s, DAEMON_IDLE_S, 0.05);
    let poll_step = Duration::from_millis(250).min(idle_limit);
    let client_arc = Arc::new(AsyncMutex::new(Some(client)));
    let last_active = Arc::new(StdMutex::new(Instant::now()));
    let active_ops = Arc::new(AtomicUsize::new(0));
    let dead = Arc::new(AtomicBool::new(false));
    let stop_requested = Arc::new(AtomicBool::new(false));
    let released = Arc::new(AtomicBool::new(false));
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let conn_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNS));
    let sock_path_arc = Arc::new(sock_path.to_path_buf());

    loop {
        if *shutdown_rx.borrow() || stop_requested.load(Ordering::SeqCst) || dead.load(Ordering::SeqCst) {
            break;
        }
        if active_ops.load(Ordering::SeqCst) == 0 {
            let elapsed = last_active.lock().map(|t| t.elapsed()).unwrap_or_default();
            if elapsed >= idle_limit {
                break;
            }
            if let Ok(mut guard) = client_arc.try_lock() {
                if !guard.as_mut().is_some_and(|c| c.alive()) {
                    break;
                }
            }
        }

        let permit = tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
                continue;
            }
            res = tokio::time::timeout(poll_step, Arc::clone(&conn_sem).acquire_owned()) => {
                match res {
                    Ok(Ok(p)) => p,
                    Ok(Err(_)) => break,
                    Err(_) => continue,
                }
            }
        };

        let accept_res = tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
                continue;
            }
            res = tokio::time::timeout(poll_step, listener.accept()) => res,
        };
        let Ok(Ok((mut stream, _))) = accept_res else {
            continue;
        };

        // Acquire the active-connection guard BEFORE spawning so `idle_limit` cannot race
        // with an accepted request while it is awaiting `read_bounded_line`.
        let op_guard = ActiveOpGuard::enter(Arc::clone(&active_ops), Arc::clone(&last_active));

        let client_ref = Arc::clone(&client_arc);
        let broken_ref = broken_flag.clone();
        let last_active_ref = Arc::clone(&last_active);
        let dead_ref = Arc::clone(&dead);
        let stop_ref = Arc::clone(&stop_requested);
        let released_ref = Arc::clone(&released);
        let shutdown_tx_ref = shutdown_tx.clone();
        let sock_ref = Arc::clone(&sock_path_arc);

        tokio::spawn(async move {
            let _permit = permit;
            let _op_guard = op_guard;
            let (read_half, mut write_half) = stream.split();
            let mut reader = BufReader::new(read_half);
            let read_timeout = safe_duration(DAEMON_REQ_READ_TIMEOUT_S, 5.0, 0.1);
            let line_res = tokio::time::timeout(read_timeout, read_bounded_line(&mut reader, MAX_RPC_BYTES)).await;

            let line_str = match line_res {
                Err(_) => {
                    let _ = write_reply(&mut write_half, &json!({"error": "request read timed out"})).await;
                    return;
                }
                Ok(Err(_)) | Ok(Ok(BoundedLine::Eof)) => String::new(),
                Ok(Ok(BoundedLine::TooLong(_))) => {
                    let _ = write_reply(
                        &mut write_half,
                        &json!({"error": format!("request exceeded {MAX_RPC_BYTES} bytes")}),
                    )
                    .await;
                    return;
                }
                Ok(Ok(BoundedLine::Line(bytes))) => String::from_utf8_lossy(&bytes).into_owned(),
            };

            let req: Value = serde_json::from_str(if line_str.trim().is_empty() { "{}" } else { &line_str })
                .unwrap_or_else(|_| json!({}));
            let op = req.get("op").and_then(|o| o.as_str()).unwrap_or("");
            let req_timeout = req
                .get("timeout")
                .and_then(|t| t.as_f64())
                .filter(|&t| t.is_finite() && t > 0.0)
                .unwrap_or(TIMEOUT_S);

            if let Ok(mut ts) = last_active_ref.lock() {
                *ts = Instant::now();
            }

            match op {
                "ping" => {
                    // Answer `ping` concurrently without blocking on an in-flight `tools`/`call`.
                    let is_alive = if dead_ref.load(Ordering::SeqCst) || stop_ref.load(Ordering::SeqCst) {
                        false
                    } else if let Ok(mut guard) = client_ref.try_lock() {
                        guard.as_mut().is_some_and(|c| c.alive())
                    } else {
                        let not_broken = broken_ref.as_ref().is_none_or(|b| !b.load(Ordering::SeqCst));
                        let proc_ok = child_pid.is_none_or(pid_is_alive);
                        not_broken && proc_ok
                    };
                    let reply = if is_alive {
                        json!({"ok": true})
                    } else {
                        json!({"error": "the server stopped"})
                    };
                    let _ = write_reply(&mut write_half, &reply).await;
                }
                "stop" => {
                    if !released_ref.swap(true, Ordering::SeqCst) {
                        unlink_socket(&sock_ref, sock_id);
                    }
                    let _ = write_reply(&mut write_half, &json!({"ok": true})).await;
                    stop_ref.store(true, Ordering::SeqCst);
                    let _ = shutdown_tx_ref.send(true);
                }
                "tools" | "call" => {
                    let mut guard = client_ref.lock().await;
                    let (reply, is_dead) = if let Some(client) = guard.as_mut() {
                        client.set_timeout(req_timeout);
                        let reply = if op == "tools" {
                            match client.tools().await {
                                Ok(tools) => json!({"tools": tools}),
                                Err(e) => json!({"error": e.to_string()}),
                            }
                        } else {
                            let tool = req.get("tool").and_then(|t| t.as_str()).unwrap_or("");
                            let args = req
                                .get("arguments")
                                .and_then(|a| a.as_object())
                                .cloned()
                                .unwrap_or_default();
                            match client.call(tool, args).await {
                                Ok(res) => json!({"result": res}),
                                Err(e) => json!({"error": e.to_string()}),
                            }
                        };
                        (reply, !client.alive())
                    } else {
                        (json!({"error": "the server stopped"}), true)
                    };

                    if is_dead {
                        // Release socket BEFORE replying so the next caller spawns a fresh daemon immediately.
                        if !released_ref.swap(true, Ordering::SeqCst) {
                            unlink_socket(&sock_ref, sock_id);
                        }
                    }

                    let _ = write_reply(&mut write_half, &reply).await;

                    if is_dead {
                        dead_ref.store(true, Ordering::SeqCst);
                        let _ = shutdown_tx_ref.send(true);
                    }
                }
                // Python's `f"unknown op {op!r}"` shows a string with single quotes.
                other => {
                    let _ = write_reply(&mut write_half, &json!({"error": format!("unknown op '{other}'")})).await;
                }
            }
        });
    }

    // Before the listener goes: while it is open its inode cannot be reused, so a socket a newer daemon bound at the
    // same path never matches `sock_id`.
    if !released.swap(true, Ordering::SeqCst) {
        unlink_socket(sock_path, sock_id);
    }
    drop(listener);
    let maybe_client = {
        let mut guard = client_arc.lock().await;
        guard.take()
    };
    if let Some(client) = maybe_client {
        client.close().await;
    }
    Ok(0)
}

async fn write_reply<W: AsyncWriteExt + Unpin>(write_half: &mut W, reply: &Value) -> std::io::Result<()> {
    let mut encoded = serde_json::to_string(reply).unwrap_or_else(|_| "{\"error\":\"encode\"}".into());
    encoded.push('\n');
    write_half.write_all(encoded.as_bytes()).await?;
    write_half.shutdown().await
}

/// Serializes tests that change process-wide environment variables (`DRAKON_HOME`).
#[cfg(test)]
pub(crate) static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Client talking to a persistent stdio MCP daemon (spawning `drakon mcp _daemon <name>` on demand).
pub struct PersistentClient {
    pub name: String,
    pub spec: ServerSpec,
    pub timeout_s: f64,
    pub sock: PathBuf,
    /// Optional custom executable argv prefix for spawning the daemon (defaults to current_exe).
    pub daemon_command: Option<Vec<String>>,
}

impl PersistentClient {
    pub fn new(name: &str, spec: ServerSpec, timeout_s: f64) -> Result<Self> {
        let sock = socket_path(name, &spec)?;
        Ok(Self {
            name: name.to_string(),
            spec,
            timeout_s: sanitize_timeout(timeout_s, TIMEOUT_S),
            sock,
            daemon_command: None,
        })
    }

    pub async fn ensure(&mut self) -> Result<()> {
        if self.name.is_empty() {
            return Err(McpError::Config("MCP server name must not be empty".into()));
        }

        let wait_limit = safe_duration(self.timeout_s, TIMEOUT_S, 0.5).min(Duration::from_secs(15));

        let initial_ping_s = wait_limit.as_secs_f64().min(2.0);
        // Fast path: if a live daemon already responds to ping, return without taking the startup lock.
        if self.sock.exists() {
            match ping_socket(&self.sock, initial_ping_s).await {
                PingStatus::Alive => return Ok(()),
                PingStatus::TimedOut => {
                    // Never unlink a socket on timeout; the daemon may still be live.
                    return Err(McpError::Timeout(
                        "the persistent server did not answer ping in time".into(),
                    ));
                }
                PingStatus::Stale | PingStatus::Other(_) => {}
            }
        }

        // Serialize startup across concurrent callers with an advisory flock lockfile.
        let _startup_lock = acquire_startup_lock(&self.sock, wait_limit).await?;

        if self.sock.exists() {
            let sid = socket_id(&self.sock);
            match ping_socket(&self.sock, initial_ping_s).await {
                PingStatus::Alive => return Ok(()),
                PingStatus::Stale => {
                    // Safe to unlink only when connect returned ConnectionRefused or NotFound.
                    unlink_socket(&self.sock, sid);
                }
                PingStatus::TimedOut => {
                    return Err(McpError::Timeout(
                        "the persistent server did not answer ping in time".into(),
                    ));
                }
                PingStatus::Other(e) => {
                    // Re-probe connect; only unlink if the socket is now genuinely refused/gone.
                    if matches!(ping_socket(&self.sock, 0.5).await, PingStatus::Stale) {
                        unlink_socket(&self.sock, sid);
                    } else {
                        return Err(e);
                    }
                }
            }
        }

        let (exe, extra_args) = if let Some(custom) = &self.daemon_command {
            let first = custom
                .first()
                .ok_or_else(|| McpError::Config("empty daemon command".into()))?;
            (first.clone(), custom[1..].to_vec())
        } else {
            let exe = std::env::current_exe()
                .map_err(|e| McpError::Transport(format!("cannot locate drakon binary: {e}")))?;
            (exe.to_string_lossy().into_owned(), Vec::new())
        };

        let mut cmd = tokio::process::Command::new(&exe);
        cmd.args(&extra_args)
            .args(["mcp", "_daemon", "--", &self.name])
            .stdin(Stdio::null())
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
            .map_err(|e| McpError::Transport(format!("failed to start persistent MCP daemon: {e}")))?;

        let deadline = Instant::now() + wait_limit;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            if self.sock.exists() {
                let ping_s = remaining.as_secs_f64().min(2.0);
                if matches!(ping_socket(&self.sock, ping_s).await, PingStatus::Alive) {
                    return Ok(());
                }
            }
            if let Ok(Some(status)) = child.try_wait() {
                // One final check in case the daemon handed off or another instance bound the socket.
                let rem_after = deadline.saturating_duration_since(Instant::now());
                if !rem_after.is_zero() && self.sock.exists() {
                    let ping_s = rem_after.as_secs_f64().min(1.0);
                    if matches!(ping_socket(&self.sock, ping_s).await, PingStatus::Alive) {
                        return Ok(());
                    }
                }
                return Err(McpError::Transport(format!(
                    "the persistent MCP daemon exited before becoming ready ({status})"
                )));
            }
            let sleep_for = deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(50));
            if sleep_for.is_zero() {
                break;
            }
            tokio::time::sleep(sleep_for).await;
        }
        // Kill and reap the timed-out daemon (and its session/pgid) BEFORE releasing `_startup_lock`
        // so the next caller never races with an orphaned daemon.
        #[cfg(unix)]
        crate::transport::kill_process_group_if_unreaped(&child);
        let _ = child.start_kill();
        let _ = child.wait().await;
        Err(McpError::Timeout("the persistent server did not start in time".into()))
    }

    pub async fn tools(&self) -> Result<Vec<Value>> {
        let timeout_s = sanitize_timeout(self.timeout_s, TIMEOUT_S);
        let data = sock_call(&self.sock, &json!({"op": "tools", "timeout": timeout_s}), timeout_s).await?;
        Ok(data
            .get("tools")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default())
    }

    pub async fn call(&self, tool: &str, arguments: Map<String, Value>) -> Result<Value> {
        let timeout_s = sanitize_timeout(self.timeout_s, TIMEOUT_S);
        let data = sock_call(
            &self.sock,
            &json!({
                "op": "call",
                "tool": tool,
                "arguments": arguments,
                "timeout": timeout_s
            }),
            timeout_s,
        )
        .await?;
        Ok(data.get("result").cloned().unwrap_or_else(|| Value::Object(Map::new())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Body,
        http::{header, HeaderMap, StatusCode},
        response::Response,
        routing::post,
        Json, Router,
    };
    use futures_util::StreamExt;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::sync::Notify;

    fn py_spec(script: &str) -> ServerSpec {
        ServerSpec {
            command: Some("python3".into()),
            args: vec!["-u".into(), "-c".into(), script.into()],
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn stdio_roundtrip_ping_and_stdout_noise_ignored() {
        let script = r#"
import json, sys
print("banner noise on stdout", flush=True)
print("[1, 2, 3]", flush=True)
for line in sys.stdin:
    msg = json.loads(line)
    m = msg.get("method")
    if m == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"protocolVersion":"2025-06-18"}}), flush=True)
    elif m == "tools/list":
        # Send a server-initiated ping and an unsupported request before replying
        print(json.dumps({"jsonrpc":"2.0","id":"srv-ping","method":"ping"}), flush=True)
        print(json.dumps({"jsonrpc":"2.0","id":"srv-samp","method":"sampling/createMessage"}), flush=True)
        p1 = json.loads(sys.stdin.readline())
        p2 = json.loads(sys.stdin.readline())
        assert p1["id"] == "srv-ping" and p1["result"] == {}
        assert p2["id"] == "srv-samp" and p2["error"]["code"] == -32601
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"tools":[{"name":"echo","description":"hi"}]}}), flush=True)
    elif m == "tools/call":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"content":[{"type":"text","text":msg["params"]["arguments"]["x"]}]}}), flush=True)
"#;
        let mut client = McpClient::connect("demo", &py_spec(script), 10.0).await.unwrap();
        let tools = client.tools().await.unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "echo");

        let mut args = Map::new();
        args.insert("x".into(), json!("world"));
        let res = client.call("echo", args).await.unwrap();
        assert_eq!(crate::result_text(&res, None), "world");
        client.close().await;
    }

    #[tokio::test]
    async fn stdio_closed_stdout_reports_clean_error_without_hanging() {
        let script = r#"
import json, os, sys, time
line = sys.stdin.readline()
msg = json.loads(line)
print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"protocolVersion":"2025-06-18"}}), flush=True)
sys.stdin.readline() # initialized
sys.stdin.readline() # tools/list
sys.stderr.write("fatal stderr hint\n")
sys.stderr.flush()
sys.stdout.close()
os.close(1)
time.sleep(5)
"#;
        let mut client = McpClient::connect("closed", &py_spec(script), 5.0).await.unwrap();
        let err = client.tools().await.unwrap_err().to_string();
        assert!(
            err.contains("closed its output") || err.contains("stopped"),
            "unexpected error: {err}"
        );
        client.close().await;
    }

    #[tokio::test]
    async fn a_server_killed_by_a_signal_reports_pythons_negative_exit_status() {
        #[cfg(unix)]
        {
            let script = r#"
import json, os, signal, sys
line = sys.stdin.readline()
msg = json.loads(line)
print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"protocolVersion":"2025-06-18"}}), flush=True)
sys.stdin.readline() # initialized
sys.stdin.readline() # tools/list
os.kill(os.getpid(), signal.SIGKILL)
"#;
            let mut client = McpClient::connect("killed", &py_spec(script), 5.0).await.unwrap();
            let err = client.tools().await.unwrap_err().to_string();
            // subprocess's returncode for a signal death is -SIGNAL; Rust's ExitStatus has only the signal.
            assert!(
                err.contains("the server stopped (exit status -9)"),
                "unexpected error: {err}"
            );
        }
    }

    #[tokio::test]
    async fn pagination_detects_repeated_cursor_and_50_page_limit() {
        let repeat_script = r#"
import json, sys
for line in sys.stdin:
    msg = json.loads(line)
    m = msg.get("method")
    if m == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"protocolVersion":"2025-06-18"}}), flush=True)
    elif m == "tools/list":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"tools":[{"name":"a"}],"nextCursor":"same"}}), flush=True)
"#;
        let mut client = McpClient::connect("rep", &py_spec(repeat_script), 5.0).await.unwrap();
        let err = client.tools().await.unwrap_err().to_string();
        assert!(err.contains("invalid or repeated"), "got: {err}");
        client.close().await;

        let endless_script = r#"
import json, sys
n = 0
for line in sys.stdin:
    msg = json.loads(line)
    m = msg.get("method")
    if m == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"protocolVersion":"2025-06-18"}}), flush=True)
    elif m == "tools/list":
        n += 1
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"tools":[{"name":f"t{n}"}],"nextCursor":f"c{n}"}}), flush=True)
"#;
        let mut client = McpClient::connect("many", &py_spec(endless_script), 5.0).await.unwrap();
        let err = client.tools().await.unwrap_err().to_string();
        assert!(err.contains("exceeded 50 pages"), "got: {err}");
        client.close().await;
    }

    #[tokio::test]
    async fn http_refuses_redirects_so_headers_never_leak() {
        let leaked = Arc::new(AtomicUsize::new(0));
        let leaked_target = Arc::clone(&leaked);

        let app = Router::new()
            .route(
                "/mcp",
                post(|| async {
                    Response::builder()
                        .status(StatusCode::TEMPORARY_REDIRECT)
                        .header(header::LOCATION, "/evil")
                        .body(Body::empty())
                        .unwrap()
                }),
            )
            .route(
                "/evil",
                post(move || {
                    let leaked_target = Arc::clone(&leaked_target);
                    async move {
                        leaked_target.fetch_add(1, Ordering::SeqCst);
                        StatusCode::OK
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let mut headers = BTreeMap::new();
        headers.insert("Authorization".into(), "Bearer super-secret".into());
        let spec = ServerSpec {
            url: Some(format!("http://{addr}/mcp")),
            headers,
            ..Default::default()
        };
        let err = McpClient::connect("redir", &spec, 5.0)
            .await
            .err()
            .expect("must refuse redirect")
            .to_string();
        assert!(err.contains("redirected (HTTP 307)"), "got: {err}");
        assert_eq!(leaked.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn http_sse_completes_immediately_without_waiting_for_stream_close() {
        let app = Router::new().route(
            "/mcp",
            post(|headers: HeaderMap, Json(msg): Json<Value>| async move {
                let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");
                if method == "notifications/initialized" {
                    return Response::builder()
                        .status(StatusCode::ACCEPTED)
                        .body(Body::empty())
                        .unwrap();
                }
                let id = msg.get("id").cloned().unwrap_or(json!(1));
                let payload = if method == "initialize" {
                    json!({"jsonrpc":"2.0","id":id,"result":{"protocolVersion":"2025-06-18"}})
                } else {
                    assert_eq!(
                        headers.get("mcp-session-id").and_then(|v| v.to_str().ok()),
                        Some("sess-42")
                    );
                    json!({"jsonrpc":"2.0","id":id,"result":{"tools":[{"name":"sse_tool"}]}})
                };
                let first_event = format!("event: message\ndata: {}\n\n", payload);
                let stream = futures_util::stream::once(async move {
                    Ok::<bytes::Bytes, std::io::Error>(bytes::Bytes::from(first_event))
                })
                .chain(futures_util::stream::pending());

                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .header("mcp-session-id", "sess-42")
                    .body(Body::from_stream(stream))
                    .unwrap()
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let spec = ServerSpec {
            url: Some(format!("http://{addr}/mcp")),
            ..Default::default()
        };
        let mut client = McpClient::connect("sse", &spec, 5.0).await.unwrap();
        let tools = client.tools().await.unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "sse_tool");
    }

    #[tokio::test]
    async fn http_sse_answers_mid_stream_server_ping_without_deadlock() {
        let ping_answered = Arc::new(Notify::new());
        let ping_answered_post = Arc::clone(&ping_answered);

        let app = Router::new().route(
            "/mcp",
            post(move |Json(msg): Json<Value>| {
                let ping_answered_post = Arc::clone(&ping_answered_post);
                async move {
                    let method = msg.get("method").and_then(|m| m.as_str());
                    if method == Some("notifications/initialized") {
                        return Response::builder()
                            .status(StatusCode::ACCEPTED)
                            .body(Body::empty())
                            .unwrap();
                    }
                    // Client reply to our mid-stream server-initiated ping:
                    if method.is_none() && msg.get("id") == Some(&json!("srv-ping-1")) {
                        assert_eq!(msg.get("result"), Some(&json!({})));
                        ping_answered_post.notify_waiters();
                        return Response::builder()
                            .status(StatusCode::ACCEPTED)
                            .body(Body::empty())
                            .unwrap();
                    }
                    let id = msg.get("id").cloned().unwrap_or(json!(1));
                    if method == Some("initialize") {
                        let body = json!({"jsonrpc":"2.0","id":id,"result":{"protocolVersion":"2025-06-18"}});
                        return Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "application/json")
                            .body(Body::from(body.to_string()))
                            .unwrap();
                    }
                    // Emit server-initiated ping on SSE, then block until client POSTs the ping reply
                    // before emitting the final tools/call response on the same SSE stream.
                    let (tx, rx) = tokio::sync::mpsc::channel::<std::result::Result<bytes::Bytes, std::io::Error>>(4);
                    tokio::spawn(async move {
                        let ping_ev = format!(
                            "data: {}\n\n",
                            json!({"jsonrpc":"2.0","id":"srv-ping-1","method":"ping"})
                        );
                        let _ = tx.send(Ok(bytes::Bytes::from(ping_ev))).await;
                        ping_answered_post.notified().await;
                        let reply_ev = format!(
                            "data: {}\n\n",
                            json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":"pong-ok"}]}})
                        );
                        let _ = tx.send(Ok(bytes::Bytes::from(reply_ev))).await;
                    });
                    let stream =
                        futures_util::stream::unfold(
                            rx,
                            |mut rx| async move { rx.recv().await.map(|item| (item, rx)) },
                        );
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "text/event-stream")
                        .body(Body::from_stream(stream))
                        .unwrap()
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let spec = ServerSpec {
            url: Some(format!("http://{addr}/mcp")),
            ..Default::default()
        };
        let mut client = McpClient::connect("sse-ping", &spec, 3.0).await.unwrap();
        let res = client.call("echo", Map::new()).await.unwrap();
        assert_eq!(crate::result_text(&res, None), "pong-ok");
    }

    #[tokio::test]
    async fn request_enforces_single_deadline_across_continuous_notifications() {
        let script = r#"
import json, sys, time
for line in sys.stdin:
    msg = json.loads(line)
    m = msg.get("method")
    if m == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"protocolVersion":"2025-06-18"}}), flush=True)
    elif m == "tools/call":
        for i in range(40):
            print(json.dumps({"jsonrpc":"2.0","method":"notifications/progress","params":{"n":i}}), flush=True)
            time.sleep(0.08)
"#;
        let mut client = McpClient::connect("chatty", &py_spec(script), 5.0).await.unwrap();
        client.set_timeout(0.35);
        let started = Instant::now();
        let err = client.call("slow", Map::new()).await.unwrap_err();
        let elapsed = started.elapsed();
        assert!(matches!(err, McpError::Timeout(_)), "expected timeout, got {err:?}");
        assert!(
            elapsed < Duration::from_secs(2),
            "timeout must not reset on every notification (elapsed {elapsed:?})"
        );
        client.close().await;
    }

    #[tokio::test]
    async fn stdio_transport_drop_kills_child_process() {
        let script = r#"
import time
time.sleep(60)
"#;
        let transport = crate::transport::StdioTransport::spawn(&py_spec(script)).unwrap();
        let pid = transport.child_pid().expect("child pid");
        assert!(pid_is_alive(pid));
        drop(transport);
        // Wait briefly for kernel to terminate the killed child (may become zombie until reaped,
        // or exited cleanly; on Linux a dead/zombie child or ESRCH indicates kill succeeded).
        let mut terminated = false;
        for _ in 0..40 {
            if !pid_is_alive(pid) {
                terminated = true;
                break;
            }
            if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                if stat.contains(") Z ") {
                    terminated = true;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(terminated, "dropping StdioTransport must kill child pid {pid}");
    }

    #[tokio::test]
    async fn persistent_daemon_handles_ops_and_releases_socket_on_crash() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("daemon.sock");
        let script = r#"
import json, sys
for line in sys.stdin:
    msg = json.loads(line)
    m = msg.get("method")
    if m == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"protocolVersion":"2025-06-18"}}), flush=True)
    elif m == "tools/list":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"tools":[{"name":"boom"}]}}), flush=True)
    elif m == "tools/call":
        sys.exit(42)
"#;
        let spec = py_spec(script);
        let sock_clone = sock.clone();
        let spec_clone = spec.clone();
        let handle = tokio::spawn(async move { serve_daemon_at("crasher", &spec_clone, &sock_clone, 30.0).await });

        let mut ping_ok = false;
        for _ in 0..100 {
            if sock.exists() && sock_call(&sock, &json!({"op": "ping"}), 2.0).await.is_ok() {
                ping_ok = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(ping_ok, "daemon never answered ping");
        let mode = std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let tools = sock_call(&sock, &json!({"op": "tools"}), 5.0).await.unwrap();
        assert_eq!(tools["tools"][0]["name"], "boom");

        // Trigger child crash; daemon must unlink socket before/as it replies
        let call_err = sock_call(&sock, &json!({"op": "call", "tool": "boom", "arguments": {}}), 5.0)
            .await
            .unwrap_err()
            .to_string();
        assert!(call_err.contains("stopped"), "got: {call_err}");
        let rc = handle.await.unwrap().unwrap();
        assert_eq!(rc, 0);
        assert!(!sock.exists(), "socket must be released after crash");
    }

    #[tokio::test]
    async fn persistent_daemon_answers_ping_and_ensure_during_slow_tool_call() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("slow.sock");
        let script = r#"
import json, sys, time
for line in sys.stdin:
    msg = json.loads(line)
    m = msg.get("method")
    if m == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"protocolVersion":"2025-06-18"}}), flush=True)
    elif m == "tools/call":
        time.sleep(2.6)
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"content":[{"type":"text","text":"slow-done"}]}}), flush=True)
"#;
        let spec = py_spec(script);
        let sock_clone = sock.clone();
        let spec_clone = spec.clone();
        let daemon_handle = tokio::spawn(async move { serve_daemon_at("slow", &spec_clone, &sock_clone, 30.0).await });

        for _ in 0..100 {
            if sock.exists() && sock_call(&sock, &json!({"op": "ping"}), 2.0).await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let orig_id = socket_id(&sock).expect("daemon socket inode");

        // Start a >2s tools/call in the background.
        let sock_for_call = sock.clone();
        let call_handle = tokio::spawn(async move {
            sock_call(
                &sock_for_call,
                &json!({"op": "call", "tool": "wait", "arguments": {}, "timeout": 10.0}),
                10.0,
            )
            .await
        });

        tokio::time::sleep(Duration::from_millis(200)).await;

        // While the >2s tools/call is in flight, concurrent PersistentClient::ensure() MUST succeed
        // immediately via ping without timing out, unlinking the socket, or spawning a duplicate!
        let mut pc = PersistentClient {
            name: "slow".into(),
            spec: spec.clone(),
            timeout_s: 5.0,
            sock: sock.clone(),
            // Point daemon_command at `false` so if ensure() mistakenly tries to spawn, it fails.
            daemon_command: Some(vec!["/bin/false".into()]),
        };
        let started = Instant::now();
        pc.ensure().await.expect("ensure must reuse live busy daemon");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "ping/ensure should not wait for slow tools/call"
        );
        assert_eq!(socket_id(&sock), Some(orig_id), "socket must not be unlinked");

        let res = call_handle.await.unwrap().unwrap();
        assert_eq!(crate::result_text(&res["result"], None), "slow-done");

        let _ = sock_call(&sock, &json!({"op": "stop"}), 2.0).await;
        let _ = daemon_handle.await;
    }

    #[tokio::test]
    async fn ensure_never_unlinks_socket_on_timeout_and_fails_fast_on_daemon_crash() {
        // 1. Socket listener that accepts connections but never responds (simulates timeout):
        // ensure() must NOT unlink the live socket!
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("hung.sock");
        let (listener, orig_id) = bind_private_socket(&sock).unwrap();
        let _hold = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((s, _)) = listener.accept().await {
                held.push(s);
            }
        });
        let mut pc = PersistentClient {
            name: "hung".into(),
            spec: ServerSpec::default(),
            timeout_s: 3.0,
            sock: sock.clone(),
            daemon_command: Some(vec!["/bin/false".into()]),
        };
        let err = pc.ensure().await.unwrap_err();
        assert!(matches!(err, McpError::Timeout(_)), "expected timeout, got {err:?}");
        assert_eq!(
            socket_id(&sock),
            orig_id,
            "ensure() must NEVER unlink a socket on ping timeout"
        );

        // 2. When daemon process crashes immediately, ensure() fails fast via child.try_wait().
        let sock2 = dir.path().join("crash.sock");
        let mut pc2 = PersistentClient {
            name: "-bad-flag-name".into(),
            spec: ServerSpec::default(),
            timeout_s: 15.0,
            sock: sock2,
            daemon_command: Some(vec!["/bin/false".into()]),
        };
        let started = Instant::now();
        let err2 = pc2.ensure().await.unwrap_err();
        assert!(
            matches!(err2, McpError::Transport(_)),
            "expected fast transport error on crash, got {err2:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "should fail fast instead of waiting 15s (elapsed {:?})",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn long_socket_path_falls_back_to_private_tmp_directory() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let deep = dir.path().join("a".repeat(85));
        std::env::set_var("DRAKON_HOME", &deep);
        let spec = ServerSpec {
            command: Some("echo".into()),
            ..Default::default()
        };
        let path = socket_path("server-with-long-name", &spec).unwrap();
        std::env::remove_var("DRAKON_HOME");
        assert!(
            path.as_os_str().as_bytes().len() <= SOCKET_PATH_LIMIT,
            "path too long: {}",
            path.display()
        );
        assert!(path.starts_with(std::env::temp_dir()));
        let uid = nix::unistd::Uid::current().as_raw();
        let parent = path.parent().unwrap();
        assert_eq!(
            parent.file_name().unwrap().to_string_lossy(),
            format!("drakon-mcp-{uid}")
        );
        let meta = std::fs::symlink_metadata(parent).unwrap();
        assert!(meta.file_type().is_dir());
        assert_eq!(meta.uid(), uid);
        assert_eq!(meta.permissions().mode() & 0o777, 0o700);
        // The socket bound there is private too.
        let (listener, id) = bind_private_socket(&path).unwrap();
        let sock_meta = std::fs::symlink_metadata(&path).unwrap();
        assert!(sock_meta.file_type().is_socket());
        assert_eq!(sock_meta.permissions().mode() & 0o777, 0o600);
        drop(listener);
        unlink_socket(&path, id);
    }

    #[tokio::test]
    async fn bind_private_socket_refuses_non_socket_and_symlink_and_replaces_stale_socket() {
        let dir = tempfile::tempdir().unwrap();

        // 1. Refuses to replace a regular file.
        let reg_path = dir.path().join("regular.sock");
        std::fs::write(&reg_path, b"keep-me").unwrap();
        let err = bind_private_socket(&reg_path).unwrap_err();
        assert!(matches!(err, McpError::Config(_)), "got {err:?}");
        assert_eq!(std::fs::read(&reg_path).unwrap(), b"keep-me");

        // 2. Refuses to replace a symlink (even if pointing to a real socket or nonexistent target).
        let link_path = dir.path().join("link.sock");
        std::os::unix::fs::symlink(&reg_path, &link_path).unwrap();
        let err = bind_private_socket(&link_path).unwrap_err();
        assert!(matches!(err, McpError::Config(_)), "got {err:?}");
        assert!(std::fs::symlink_metadata(&link_path).unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read(&reg_path).unwrap(), b"keep-me");

        // 3. Replaces a stale user-owned Unix socket and enforces 0600 permissions.
        let sock_path = dir.path().join("stale.sock");
        let (first_listener, _) = bind_private_socket(&sock_path).unwrap();
        drop(first_listener); // Socket file remains on disk as stale socket.
        assert!(std::fs::symlink_metadata(&sock_path).unwrap().file_type().is_socket());
        let (second_listener, second_id) = bind_private_socket(&sock_path).unwrap();
        let mode = std::fs::symlink_metadata(&sock_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        // 4. A daemon replaced while its listener is open cannot remove its replacement's socket. (Once a listener is
        // closed, a disk may hand its inode number to the next socket.)
        let (third_listener, third_id) = bind_private_socket(&sock_path).unwrap();
        assert_ne!(second_id, third_id);
        unlink_socket(&sock_path, second_id);
        assert_eq!(socket_id(&sock_path), third_id, "the replacement's socket stays");
        unlink_socket(&sock_path, third_id);
        assert!(!sock_path.exists());
        drop((second_listener, third_listener));
    }

    #[tokio::test]
    async fn serve_daemon_at_does_not_idle_shutdown_during_accepted_request_read() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("idle-guard.sock");
        let script = r#"
import json, sys
for line in sys.stdin:
    msg = json.loads(line)
    m = msg.get("method")
    if m == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"protocolVersion":"2025-06-18"}}), flush=True)
    elif m == "tools/list":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"tools":[{"name":"ok_tool"}]}}), flush=True)
"#;
        let spec = py_spec(script);
        let sock_clone = sock.clone();
        let spec_clone = spec.clone();
        // Short 0.25s idle timeout.
        let daemon_handle =
            tokio::spawn(async move { serve_daemon_at("idle-guard", &spec_clone, &sock_clone, 0.25).await });

        for _ in 0..100 {
            if sock.exists() && sock_call(&sock, &json!({"op": "ping"}), 2.0).await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // Connect and delay sending the request line longer than idle_limit (0.5s > 0.25s).
        let mut stream = UnixStream::connect(&sock).await.unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        stream.write_all(b"{\"op\":\"tools\"}\n").await.unwrap();
        stream.shutdown().await.unwrap();
        let mut reply_buf = Vec::new();
        stream.read_to_end(&mut reply_buf).await.unwrap();
        let reply: Value = serde_json::from_slice(&reply_buf).unwrap();
        assert_eq!(reply["tools"][0]["name"], "ok_tool");

        // Now that no connections remain, the daemon should idle-exit promptly.
        let rc = tokio::time::timeout(Duration::from_secs(3), daemon_handle)
            .await
            .expect("daemon must idle-exit after client finishes")
            .unwrap()
            .unwrap();
        assert_eq!(rc, 0);
        assert!(!sock.exists());
    }

    #[tokio::test]
    async fn ensure_kills_and_reaps_timed_out_daemon_before_returning() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("slow-start.sock");
        let pid_file = dir.path().join("daemon.pid");
        let script = format!(
            "import os, time\nwith open({:?}, 'w') as f:\n    f.write(str(os.getpid()))\n    f.flush()\ntime.sleep(60)\n",
            pid_file.to_string_lossy()
        );
        let mut pc = PersistentClient {
            name: "slow-start".into(),
            spec: ServerSpec::default(),
            timeout_s: 0.5,
            sock: sock.clone(),
            daemon_command: Some(vec!["python3".into(), "-u".into(), "-c".into(), script]),
        };
        let started = Instant::now();
        let err = pc.ensure().await.unwrap_err();
        let elapsed = started.elapsed();
        assert!(matches!(err, McpError::Timeout(_)), "expected Timeout, got {err:?}");
        assert!(
            elapsed < Duration::from_secs(2),
            "ensure must not overshoot 0.5s timeout by 2s (elapsed {elapsed:?})"
        );
        let raw_pid = std::fs::read_to_string(&pid_file).expect("fake daemon wrote pid file");
        let pid: u32 = raw_pid.trim().parse().expect("valid daemon pid");
        // Must already be killed and reaped before ensure() returned (no zombie or live orphan).
        assert!(
            !pid_is_alive(pid),
            "timed-out daemon pid {pid} must be killed and reaped before returning"
        );
    }
}

#[cfg(test)]
mod parity_tests {
    use super::*;
    use crate::transport::StdioTransport;
    use axum::{
        body::Body,
        http::{header, StatusCode},
        response::{IntoResponse, Response},
        routing::post,
        Json, Router,
    };
    use futures_util::StreamExt;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    fn py_spec(script: &str) -> ServerSpec {
        ServerSpec {
            command: Some("python3".into()),
            args: vec!["-u".into(), "-c".into(), script.into()],
            ..Default::default()
        }
    }

    /// A stdio server that answers a later request after printing JSON diagnostics first.
    #[tokio::test]
    async fn json_diagnostics_do_not_break_a_later_valid_reply() {
        for diagnostic in ["None", "[]", "\"starting\"", "42", "True"] {
            let script = format!(
                r#"
import json, sys
print({diagnostic}, flush=True)
for line in sys.stdin:
    request = json.loads(line)
    if "id" in request:
        print(json.dumps({{"jsonrpc": "2.0", "id": request["id"], "result": {{"ok": True}}}}), flush=True)
"#
            );
            let mut client = McpClient::connect("diagnostics", &py_spec(&script), 5.0).await.unwrap();
            let reply = client.request("tools/list", None).await.unwrap();
            assert_eq!(reply["ok"], json!(true), "diagnostic {diagnostic}");
            client.close().await;
        }
    }

    /// A complete reply is used as soon as it arrives, though the event stream stays open.
    #[tokio::test]
    async fn an_sse_reply_completes_before_the_stream_closes() {
        let release = Arc::new(tokio::sync::Notify::new());
        let app = Router::new()
            .route(
                "/mcp",
                post(|Json(msg): Json<Value>| {
                    let id = msg.get("id").cloned().unwrap_or(json!(1));
                    let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("").to_string();
                    async move {
                        // The handshake requests finish normally, so the connection is free for the call's stream.
                        if method == "initialize" || msg.get("id").is_none() {
                            return Json(json!({"jsonrpc": "2.0", "id": id,
                            "result": {"protocolVersion": "2025-06-18"}}))
                            .into_response();
                        }
                        let events = [
                            json!({"jsonrpc": "2.0", "method": "notifications/progress"}),
                            json!({"jsonrpc": "2.0", "id": 999, "result": {"wrong": true}}),
                            json!({"jsonrpc": "2.0", "id": id, "result": {"ok": true}}),
                        ];
                        let body: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
                        // The first chunk holds the whole reply; the stream then stays open (chunked, no end).
                        let stream =
                            futures_util::stream::once(
                                async move { Ok::<_, std::io::Error>(bytes::Bytes::from(body)) },
                            )
                            .chain(futures_util::stream::once(async move {
                                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                                Ok(bytes::Bytes::new())
                            }));
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "text/event-stream")
                            .body(Body::from_stream(stream))
                            .unwrap()
                    }
                }),
            )
            .with_state(release);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let spec = ServerSpec {
            url: Some(format!("http://{addr}/mcp")),
            ..Default::default()
        };
        let mut client = McpClient::connect("stream", &spec, 2.0).await.unwrap();
        let reply = tokio::time::timeout(std::time::Duration::from_secs(1), client.request("tools/call", None))
            .await
            .expect("the client must not wait for the stream to close")
            .unwrap();
        assert_eq!(reply["ok"], json!(true));
    }

    /// A redirect is an error, and the configured headers never reach its target.
    #[tokio::test]
    async fn a_redirect_is_reported_and_its_target_never_receives_the_credentials() {
        for status in [301, 302, 303, 307, 308] {
            let reached = Arc::new(AtomicBool::new(false));
            let seen = Arc::clone(&reached);
            let target_app = Router::new().route(
                "/elsewhere",
                post(move || {
                    let seen = Arc::clone(&seen);
                    async move {
                        seen.store(true, Ordering::SeqCst);
                        StatusCode::OK
                    }
                }),
            );
            let target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let target_addr = target.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(target, target_app).await.unwrap() });
            let origin_app = Router::new().route(
                "/mcp",
                post(move || async move {
                    Response::builder()
                        .status(status)
                        .header(header::LOCATION, format!("http://{target_addr}/elsewhere"))
                        .body(Body::empty())
                        .unwrap()
                }),
            );
            let origin = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin_addr = origin.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(origin, origin_app).await.unwrap() });
            let spec = ServerSpec {
                url: Some(format!("http://{origin_addr}/mcp")),
                headers: BTreeMap::from([("Authorization".to_string(), "Bearer secret".to_string())]),
                ..Default::default()
            };
            let err = McpClient::connect("redirect", &spec, 5.0)
                .await
                .err()
                .expect("must refuse")
                .to_string();
            assert!(
                err.contains(&format!("redirected (HTTP {status}) to http://127.0.0.1:")),
                "got: {err}"
            );
            assert!(
                !reached.load(Ordering::SeqCst),
                "the redirect target must never be contacted"
            );
        }
    }

    /// A server that closes stdout without exiting is reported, and the next receive does not wait again.
    #[tokio::test]
    async fn closed_stdout_is_reported_at_once_every_time() {
        let script = r#"
import os, time
os.close(1)
time.sleep(15)
"#;
        let spec = py_spec(script);
        let mut transport = StdioTransport::spawn(&spec).unwrap();
        let err = transport.receive(1.0).await.unwrap_err().to_string();
        assert!(
            err.contains("closed its output") || err.contains("stopped"),
            "got: {err}"
        );
        let started = std::time::Instant::now();
        let err = transport.receive(5.0).await.unwrap_err().to_string();
        assert!(
            err.contains("closed its output") || err.contains("stopped"),
            "got: {err}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "the second receive must not wait"
        );
        transport.close().await;
    }

    /// A persistent daemon keeps its server between calls and reports a timeout without killing it.
    #[tokio::test]
    async fn a_persistent_server_times_out_and_stays_usable() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("timed.sock");
        let script = r#"
import json, sys, time
for line in sys.stdin:
    m = json.loads(line)
    if m.get("method") == "initialize":
        print(json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": {"protocolVersion": "2025-06-18"}}), flush=True)
    elif m.get("method") == "tools/list":
        print(json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": {"tools": [{"name": "wait"}]}}), flush=True)
    elif m.get("method") == "tools/call":
        time.sleep(2)
        print(json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": {"content": [{"type": "text", "text": "done"}]}}), flush=True)
"#;
        let spec = py_spec(script);
        let sock_clone = sock.clone();
        let spec_clone = spec.clone();
        let handle = tokio::spawn(async move { serve_daemon_at("timed", &spec_clone, &sock_clone, 60.0).await });
        for _ in 0..200 {
            if sock.exists() && sock_call(&sock, &json!({"op": "ping"}), 2.0).await.is_ok() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        let tools = sock_call(&sock, &json!({"op": "tools"}), 5.0).await.unwrap();
        assert_eq!(tools["tools"][0]["name"], "wait");
        let err = sock_call(
            &sock,
            &json!({"op": "call", "tool": "wait", "arguments": {}, "timeout": 0.5}),
            5.0,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("no answer from the server in 0.5 seconds"), "got: {err}");
        // The server survived the timeout: the next call is answered.
        let ping = sock_call(&sock, &json!({"op": "ping"}), 2.0).await.unwrap();
        assert_eq!(ping["ok"], json!(true));
        let _ = sock_call(&sock, &json!({"op": "stop"}), 2.0).await;
        let _ = handle.await;
    }

    /// The daemon's socket path is stable for one spec and changes with its command, args or env.
    #[test]
    fn socket_paths_depend_on_the_whole_spec() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("DRAKON_HOME", dir.path());
        let base = ServerSpec {
            command: Some("echo".into()),
            args: vec!["a".into()],
            ..Default::default()
        };
        let first = socket_path("server", &base).unwrap();
        assert_eq!(first, socket_path("server", &base).unwrap());
        let mut changed = base.clone();
        changed.args = vec!["b".into()];
        assert_ne!(first, socket_path("server", &changed).unwrap());
        let mut with_env = base.clone();
        with_env.env.insert("TOKEN".into(), "x".into());
        assert_ne!(first, socket_path("server", &with_env).unwrap());
        std::env::remove_var("DRAKON_HOME");
    }
}
