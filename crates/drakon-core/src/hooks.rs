//! Human-side lifecycle hooks, configured only in `~/.drakon/config.json` (never from a repository).
//!
//! Hooks let the person wire notifications, audit logs or policy checks without changing the model's tools or prompt:
//!
//! ```json
//! {"hooks": {
//!     "pre_bash":  [{"command": "~/.drakon/hooks/check.sh", "timeout_s": 10}],
//!     "post_bash": ["~/.drakon/hooks/log.sh"],
//!     "post_turn": ["~/.drakon/hooks/notify.sh"]
//! }}
//! ```
//!
//! Each hook receives a JSON event object on stdin. A non-zero exit from `pre_bash` blocks the command and returns its
//! stderr (or stdout) to the model as the refusal reason; other hooks are observational and never fail a turn. Drakon
//! waits for the hook command itself; processes it starts in the background keep running after it exits.
//!
//! The status-line command (`status_line` or `footer_command` in the same file) prints one line shown above the
//! terminal footer; the model never sees it.

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

use serde_json::{Map, Value};

use crate::session::{display_value, load_settings};

/// The events a hook may be configured for.
pub const EVENTS: [&str; 4] = ["on_session_start", "pre_bash", "post_bash", "post_turn"];
pub const DEFAULT_TIMEOUT_S: f64 = 15.0;
pub const DEFAULT_FOOTER_TIMEOUT_S: f64 = 5.0;
pub const MAX_TIMEOUT_S: f64 = 120.0;
pub const MAX_REFRESH_S: f64 = 86_400.0;
/// How much of a hook's output is read for a refusal reason.
const REASON_READ: u64 = 64 * 1024;
/// The longest refusal reason kept.
const REASON_MAX: usize = 1000;
/// How much of a status-line command's stdout is read.
const STATUS_READ: u64 = 64 * 1024;

/// Python's `float()` on a JSON value: numbers, booleans and finite numeric strings; anything else does not convert.
pub(crate) fn float_of(value: &Value) -> Option<f64> {
    let n = match value {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    };
    n.filter(|t| t.is_finite())
}

fn clamp_timeout(raw: Option<&Value>, default: f64, minimum: f64) -> f64 {
    raw.and_then(float_of)
        .map(|t| t.max(minimum).min(MAX_TIMEOUT_S))
        .unwrap_or(default)
}

/// One configured hook.
#[derive(Debug, Clone, PartialEq)]
pub struct HookSpec {
    pub command: String,
    pub timeout_s: f64,
}

/// Hook specs for `event` from user config.json: `[{"command": str, "timeout_s": float}, ...]`.
pub fn configured(event: &str) -> Vec<HookSpec> {
    let settings = load_settings();
    configured_in(&settings, event)
}

/// `configured` against settings in hand.
pub fn configured_in(settings: &Map<String, Value>, event: &str) -> Vec<HookSpec> {
    let Some(raw) = settings.get("hooks").and_then(Value::as_object) else {
        return Vec::new();
    };
    let entries: Vec<Value> = match raw.get(event) {
        Some(Value::String(s)) => vec![Value::String(s.clone())],
        Some(Value::Object(o)) => vec![Value::Object(o.clone())],
        Some(Value::Array(items)) => items.clone(),
        _ => return Vec::new(),
    };
    let mut out = Vec::new();
    for item in entries {
        match item {
            Value::String(command) if !command.trim().is_empty() => out.push(HookSpec {
                command: command.trim().to_string(),
                timeout_s: DEFAULT_TIMEOUT_S,
            }),
            Value::Object(obj) => {
                let Some(command) = obj.get("command").and_then(Value::as_str).map(str::trim) else {
                    continue;
                };
                if command.is_empty() {
                    continue;
                }
                let timeout = clamp_timeout(obj.get("timeout_s"), DEFAULT_TIMEOUT_S, 1.0);
                out.push(HookSpec {
                    command: command.to_string(),
                    timeout_s: timeout,
                });
            }
            _ => {}
        }
    }
    out
}

fn read_stream(file: &std::fs::File, limit: u64, strip: bool) -> String {
    let mut file = match file.try_clone() {
        Ok(f) => f,
        Err(_) => return String::new(),
    };
    if file.seek(SeekFrom::Start(0)).is_err() {
        return String::new();
    }
    let mut buf = Vec::new();
    let _ = file.take(limit).read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf).into_owned();
    if strip {
        text.trim().to_string()
    } else {
        text
    }
}

/// The refusal reason from a non-zero hook: stderr if it has anything, else stdout.
fn hook_reason(stderr: &std::fs::File, stdout: &std::fs::File) -> String {
    for stream in [stderr, stdout] {
        let text = read_stream(stream, REASON_READ, true);
        if !text.is_empty() {
            return text.chars().take(REASON_MAX).collect();
        }
    }
    String::new()
}

/// One user status-line command: `{"command", "timeout_s", "refresh_s"}`.
#[derive(Debug, Clone, PartialEq)]
pub struct StatusLineSpec {
    pub command: String,
    pub timeout_s: f64,
    pub refresh_s: Option<f64>,
}

fn command_spec(raw: Option<&Value>) -> Option<StatusLineSpec> {
    match raw? {
        Value::String(s) if !s.trim().is_empty() => Some(StatusLineSpec {
            command: s.trim().to_string(),
            timeout_s: DEFAULT_FOOTER_TIMEOUT_S,
            refresh_s: None,
        }),
        Value::Object(obj) => {
            let command = obj.get("command").and_then(Value::as_str)?.trim();
            if command.is_empty() {
                return None;
            }
            let timeout_s = clamp_timeout(obj.get("timeout_s"), DEFAULT_FOOTER_TIMEOUT_S, 0.1);
            let refresh_s = obj
                .get("refresh_s")
                .filter(|v| !v.is_null())
                .and_then(float_of)
                .filter(|v| *v > 0.0)
                .map(|v| v.clamp(1.0, MAX_REFRESH_S));
            Some(StatusLineSpec {
                command: command.to_string(),
                timeout_s,
                refresh_s,
            })
        }
        _ => None,
    }
}

/// User status-line command from `~/.drakon/config.json`: the `status_line` object, or `footer_command`.
///
/// `status_line` also has an older boolean meaning (the model-visible status note in a session's own
/// config.json), which this ignores: only a string or an object with a `command` names a command.
pub fn status_line_command() -> Option<StatusLineSpec> {
    status_line_command_in(&load_settings())
}

/// `status_line_command` against settings in hand, without touching the user's config.
pub fn status_line_command_in(settings: &Map<String, Value>) -> Option<StatusLineSpec> {
    command_spec(settings.get("status_line")).or_else(|| command_spec(settings.get("footer_command")))
}

/// Run the status-line command once and return its first stdout line on exit 0, else None.
///
/// A non-zero exit, a timeout or empty output shows nothing and never fails a turn.
pub fn run_status_line_command(
    spec: &StatusLineSpec,
    payload: &Map<String, Value>,
    cwd: Option<&Path>,
) -> Option<String> {
    let body = format!(
        "{}\n",
        serde_json::to_string(&Value::Object(payload.clone())).unwrap_or_default()
    );
    let io = temp_files().ok()?;
    let HookTempFiles {
        mut stdin,
        stdout,
        stderr,
        _cleanup,
    } = io;
    stdin.write_all(body.as_bytes()).ok()?;
    stdin.seek(SeekFrom::Start(0)).ok()?;
    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg(&spec.command)
        .stdin(Stdio::from(stdin))
        .stdout(Stdio::from(stdout.try_clone().ok()?))
        .stderr(Stdio::from(stderr.try_clone().ok()?));
    if let Some(dir) = cwd.filter(|p| p.is_dir()) {
        command.current_dir(dir);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Its own process group, so a timeout kills the command and everything it started.
        command.process_group(0);
    }
    let Ok(child) = command.spawn() else { return None };
    match wait_timeout(child, spec.timeout_s, true) {
        Wait::Exited(0) => {
            let out = read_stream(&stdout, STATUS_READ, false);
            let first = out.replace('\r', "");
            let first = first.split('\n').next().unwrap_or("").to_string();
            if first.trim().is_empty() {
                None
            } else {
                Some(first)
            }
        }
        _ => None,
    }
}

/// Run the user's status-line command asynchronously: never blocks typing, clears on failure, refreshes idle.
pub struct StatusLineCommand {
    shared: Arc<Shared>,
}

struct Shared {
    line: Mutex<Option<String>>,
    cond: Condvar,
    state: Mutex<State>,
    payload_fn: Box<dyn Fn() -> Map<String, Value> + Send + Sync>,
    cwd: Option<PathBuf>,
    on_update: Box<dyn Fn() + Send + Sync>,
    idle: Box<dyn Fn() -> bool + Send + Sync>,
}

struct State {
    pending: bool,
    closed: bool,
    running: bool,
}

impl StatusLineCommand {
    pub fn new(
        payload_fn: impl Fn() -> Map<String, Value> + Send + Sync + 'static,
        cwd: Option<PathBuf>,
        on_update: impl Fn() + Send + Sync + 'static,
        idle: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                line: Mutex::new(None),
                cond: Condvar::new(),
                state: Mutex::new(State {
                    pending: false,
                    closed: false,
                    running: false,
                }),
                payload_fn: Box::new(payload_fn),
                cwd,
                on_update: Box::new(on_update),
                idle: Box::new(idle),
            }),
        }
    }

    /// Latest line produced by the command (safe to call while drawing).
    pub fn line(&self) -> Option<String> {
        self.shared.line.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Schedule a background run (or wake the refresh worker) if a status-line command is configured.
    pub fn trigger(&self) {
        let spec = status_line_command();
        if spec.is_none() {
            self.set(None);
            return;
        }
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed {
            return;
        }
        state.pending = true;
        if !state.running {
            state.running = true;
            drop(state);
            let shared = self.shared.clone();
            let worker = std::thread::Builder::new()
                .name("drakon-status-line".to_string())
                .spawn(move || run_worker(shared));
            if worker.is_err() {
                self.shared.state.lock().unwrap_or_else(|e| e.into_inner()).running = false;
            }
        } else {
            self.shared.cond.notify_all();
        }
    }

    /// Stop any background refresh loop.
    pub fn close(&self) {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.closed = true;
        self.shared.cond.notify_all();
    }

    fn set(&self, line: Option<String>) {
        set_line(&self.shared, line);
    }
}

impl Drop for StatusLineCommand {
    fn drop(&mut self) {
        self.close();
    }
}

fn set_line(shared: &Shared, line: Option<String>) {
    let changed = {
        let mut guard = shared.line.lock().unwrap_or_else(|e| e.into_inner());
        let changed = *guard != line;
        *guard = line;
        changed
    };
    if changed {
        (shared.on_update)();
    }
}

/// The status-line worker: run on trigger, then wait for the next trigger or refresh tick.
fn run_worker(shared: Arc<Shared>) {
    loop {
        {
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.closed {
                state.running = false;
                return;
            }
            state.pending = false;
        }
        let spec = status_line_command();
        let Some(spec) = spec else {
            set_line(&shared, None);
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.pending && !state.closed {
                continue;
            }
            state.running = false;
            return;
        };
        let payload = (shared.payload_fn)();
        let line = run_status_line_command(&spec, &payload, shared.cwd.as_deref());
        set_line(&shared, line);
        if !wait_next(&shared, spec.refresh_s) {
            return;
        }
    }
}

/// Wait for the next trigger or refresh tick; true when a run should follow, false to stop the worker.
fn wait_next(shared: &Shared, refresh_s: Option<f64>) -> bool {
    let mut deadline: Option<Instant> = None;
    loop {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed {
            state.running = false;
            return false;
        }
        if state.pending {
            return true;
        }
        let Some(refresh_s) = refresh_s else {
            let guard = shared.cond.wait(state).unwrap_or_else(|e| e.into_inner());
            drop(guard);
            continue;
        };
        let now = Instant::now();
        let clamped = refresh_s.clamp(1.0, MAX_REFRESH_S);
        let due = *deadline.get_or_insert_with(|| {
            let dur = std::time::Duration::try_from_secs_f64(clamped)
                .unwrap_or_else(|_| std::time::Duration::from_secs(MAX_REFRESH_S as u64));
            now.checked_add(dur).unwrap_or(now)
        });
        if due <= now {
            if (shared.idle)() {
                return true;
            }
            // A turn is running: the refresh tick waits for the session to be idle again.
            let (state, _) = shared
                .cond
                .wait_timeout(state, std::time::Duration::from_millis(500))
                .unwrap_or_else(|e| e.into_inner());
            drop(state);
            continue;
        }
        let wait = (due - now).min(std::time::Duration::from_millis(500));
        let (guard, _) = shared.cond.wait_timeout(state, wait).unwrap_or_else(|e| e.into_inner());
        drop(guard);
    }
}

/// Run every configured hook of `event`. When `blocking` is true, the first non-zero exit returns its reason.
pub fn run_event(event: &str, payload: &Map<String, Value>, cwd: Option<&Path>, blocking: bool) -> Option<String> {
    run_event_with(&load_settings(), event, payload, cwd, blocking)
}

/// `run_event` against settings in hand, without touching the user's config.
pub fn run_event_with(
    settings: &Map<String, Value>,
    event: &str,
    payload: &Map<String, Value>,
    cwd: Option<&Path>,
    blocking: bool,
) -> Option<String> {
    run_event_with_io(settings, event, payload, cwd, blocking, temp_files)
}

fn run_event_with_io<F>(
    settings: &Map<String, Value>,
    event: &str,
    payload: &Map<String, Value>,
    cwd: Option<&Path>,
    blocking: bool,
    mut make_io: F,
) -> Option<String>
where
    F: FnMut() -> std::io::Result<HookTempFiles>,
{
    let specs = configured_in(settings, event);
    if specs.is_empty() {
        return None;
    }
    let mut body = Map::new();
    body.insert("event".into(), Value::from(event));
    for (key, value) in payload {
        body.insert(key.clone(), value.clone());
    }
    let body = format!("{}\n", serde_json::to_string(&Value::Object(body)).unwrap_or_default());
    let workdir = cwd.filter(|p| p.is_dir());
    for spec in specs {
        // Files, not pipes: a wait on captured pipes lasts until EOF, which a background process the hook started
        // keeps open long after the hook itself exited, so the hook would be waited on until its timeout.
        let mut io = match make_io() {
            Ok(files) => files,
            Err(err) => {
                if blocking {
                    return Some(format!("hook could not run (could not prepare hook I/O: {err})"));
                }
                continue;
            }
        };
        if let Err(err) = io
            .stdin
            .write_all(body.as_bytes())
            .and_then(|_| io.stdin.seek(SeekFrom::Start(0)))
        {
            if blocking {
                return Some(format!("hook could not run (could not prepare hook input: {err})"));
            }
            continue;
        }
        let (stdout_io, stderr_io) = match (io.stdout.try_clone(), io.stderr.try_clone()) {
            (Ok(out), Ok(err)) => (Stdio::from(out), Stdio::from(err)),
            (Err(err), _) | (_, Err(err)) => {
                if blocking {
                    return Some(format!("hook could not run (could not clone hook I/O: {err})"));
                }
                continue;
            }
        };
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg(&spec.command)
            .stdin(Stdio::from(io.stdin))
            .stdout(stdout_io)
            .stderr(stderr_io);
        if let Some(dir) = workdir {
            command.current_dir(dir);
        }
        let child = command.spawn();
        let Ok(child) = child else {
            if blocking {
                return Some("hook could not run (could not start the hook)".to_string());
            }
            continue;
        };
        let status = wait_timeout(child, spec.timeout_s, false);
        match status {
            Wait::Exited(code) => {
                if blocking && code != 0 {
                    let reason = hook_reason(&io.stderr, &io.stdout);
                    return Some(if reason.is_empty() {
                        format!("hook exited with status {code}")
                    } else {
                        reason
                    });
                }
            }
            Wait::TimedOut => {
                if blocking {
                    return Some(format!("hook timed out after {}s", number_text(spec.timeout_s)));
                }
            }
            Wait::Failed => {
                if blocking {
                    return Some("hook could not run (could not wait for the hook)".to_string());
                }
            }
        }
    }
    None
}

/// `:g` formatting of a float: the shortest form that reads back the same, without a trailing ".0".
pub fn number_text(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e16 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

struct HookTempFiles {
    stdin: std::fs::File,
    stdout: std::fs::File,
    stderr: std::fs::File,
    /// Paths kept for RAII cleanup on platforms where unlinking an open file fails.
    _cleanup: Vec<PathGuard>,
}

struct PathGuard(PathBuf);

impl Drop for PathGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Three private (0600) temporary files (stdin, stdout, stderr), created with `create_new(true)` and unlinked at once
/// on Unix (and cleaned up via RAII guard on drop).
fn temp_files() -> std::io::Result<HookTempFiles> {
    let dir = std::env::temp_dir();
    let mut made = Vec::with_capacity(3);
    let mut guards = Vec::with_capacity(3);
    for n in 0..3 {
        let (file, path) = loop {
            let candidate = dir.join(format!(
                "drakon-hook-{}-{}-{n}",
                std::process::id(),
                uuid::Uuid::new_v4().simple()
            ));
            let mut opts = std::fs::OpenOptions::new();
            opts.read(true).write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            match opts.open(&candidate) {
                Ok(file) => break (file, candidate),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        };
        // Register guard first so any subsequent error cleans up; unlink immediately on Unix so the file is anonymous.
        let guard = PathGuard(path.clone());
        #[cfg(unix)]
        let _ = std::fs::remove_file(&path);
        guards.push(guard);
        made.push(file);
    }
    let stderr = made.pop().expect("three files");
    let stdout = made.pop().expect("three files");
    let stdin = made.pop().expect("three files");
    Ok(HookTempFiles {
        stdin,
        stdout,
        stderr,
        _cleanup: guards,
    })
}

enum Wait {
    Exited(i32),
    TimedOut,
    Failed,
}

/// Wait for a child to exit, killing it after `timeout_s` seconds; with `group`, what it started too. Only for a
/// child that leads a process group of its own: a hook shares Drakon's, and what it left in the background stays.
fn wait_timeout(mut child: std::process::Child, timeout_s: f64, group: bool) -> Wait {
    let secs = if timeout_s.is_finite() {
        timeout_s.clamp(0.0, MAX_TIMEOUT_S)
    } else {
        DEFAULT_TIMEOUT_S
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs_f64(secs);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return Wait::Exited(crate::process::exit_code(status));
            }
            Ok(None) => {}
            Err(_) => return Wait::Failed,
        }
        if std::time::Instant::now() >= deadline {
            if group {
                drakon_runtime::agent::kill_group(child.id());
            }
            let _ = child.kill();
            let _ = child.wait();
            return Wait::TimedOut;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// The hook events the first message of a session fires: `on_session_start` with the session's id and folder.
pub fn on_session_start(session_dir: &Path, cwd: &Path) -> Option<String> {
    let payload = Map::from_iter([
        ("session".to_string(), Value::from(name_of(session_dir))),
        ("cwd".to_string(), Value::from(cwd.to_string_lossy().to_string())),
    ]);
    run_event("on_session_start", &payload, Some(cwd), false)
}

/// Before a bash command: a refusal reason, or `None` when the command may run.
pub fn pre_bash(session_dir: &Path, cwd: &Path, command: &str) -> Option<String> {
    let payload = Map::from_iter([
        ("session".to_string(), Value::from(name_of(session_dir))),
        ("cwd".to_string(), Value::from(cwd.to_string_lossy().to_string())),
        ("command".to_string(), Value::from(command)),
    ]);
    run_event("pre_bash", &payload, Some(cwd), true)
}

/// After a bash command: observational only.
pub fn post_bash(session_dir: &Path, cwd: &Path, command: &str, exit_code: i64, duration_s: f64) {
    let payload = Map::from_iter([
        ("session".to_string(), Value::from(name_of(session_dir))),
        ("cwd".to_string(), Value::from(cwd.to_string_lossy().to_string())),
        ("command".to_string(), Value::from(command)),
        ("exit_code".to_string(), Value::from(exit_code)),
        (
            "duration_s".to_string(),
            Value::from((duration_s * 1000.0).round() / 1000.0),
        ),
    ]);
    run_event("post_bash", &payload, Some(cwd), false);
}

/// After a turn: observational only. `status` is "done", "interrupted" or "error", `summary` the model's last words.
pub fn post_turn(session_dir: &Path, cwd: &Path, status: &str, summary: &str) {
    let payload = Map::from_iter([
        ("session".to_string(), Value::from(name_of(session_dir))),
        ("cwd".to_string(), Value::from(cwd.to_string_lossy().to_string())),
        ("status".to_string(), Value::from(status)),
        ("summary".to_string(), Value::from(summary)),
    ]);
    run_event("post_turn", &payload, Some(cwd), false);
}

fn name_of(dir: &Path) -> String {
    dir.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// A payload field as text, for callers building their own events.
pub fn field(value: &Value) -> String {
    display_value(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn settings(hooks: Value) -> Map<String, Value> {
        json!({"hooks": hooks}).as_object().unwrap().clone()
    }

    #[test]
    fn specs_are_normalized() {
        let s = settings(json!({"pre_bash": "  ./check.sh ",
                                "post_bash": [{"command": "log.sh", "timeout_s": 500}, {"command": ""}, 3],
                                "post_turn": {"command": "notify.sh", "timeout_s": "abc"}}));
        assert_eq!(
            configured_in(&s, "pre_bash"),
            vec![HookSpec {
                command: "./check.sh".into(),
                timeout_s: 15.0
            }]
        );
        assert_eq!(
            configured_in(&s, "post_bash"),
            vec![HookSpec {
                command: "log.sh".into(),
                timeout_s: 120.0
            }]
        );
        assert_eq!(
            configured_in(&s, "post_turn"),
            vec![HookSpec {
                command: "notify.sh".into(),
                timeout_s: 15.0
            }]
        );
        assert!(configured_in(&s, "on_session_start").is_empty());
        assert!(configured_in(&Map::new(), "pre_bash").is_empty());
    }

    #[test]
    fn non_finite_timeouts_fall_back_to_default_without_panicking() {
        let dir = tempfile::tempdir().unwrap();
        let s = settings(json!({
            "pre_bash": [
                {"command": "exit 0", "timeout_s": "NaN"},
                {"command": "exit 0", "timeout_s": "inf"},
                {"command": "exit 0", "timeout_s": "-inf"},
                {"command": "exit 0", "timeout_s": "Infinity"}
            ]
        }));
        let specs = configured_in(&s, "pre_bash");
        assert_eq!(specs.len(), 4);
        for spec in &specs {
            assert_eq!(spec.timeout_s, DEFAULT_TIMEOUT_S);
        }
        assert_eq!(
            run_event_with(&s, "pre_bash", &Map::new(), Some(dir.path()), true),
            None
        );
    }

    #[test]
    fn blocking_hook_fails_closed_on_temp_file_or_write_errors() {
        let dir = tempfile::tempdir().unwrap();
        let s = settings(json!({"pre_bash": ["exit 0"]}));
        let err = run_event_with_io(&s, "pre_bash", &Map::new(), Some(dir.path()), true, || {
            Err(std::io::Error::other("disk full"))
        });
        assert!(err.as_deref().unwrap_or("").starts_with("hook could not run ("));
        // Observational hooks still ignore I/O setup errors.
        let non_blocking = run_event_with_io(&s, "pre_bash", &Map::new(), Some(dir.path()), false, || {
            Err(std::io::Error::other("disk full"))
        });
        assert_eq!(non_blocking, None);

        // Read-only stdin triggers write_all error: blocking hook must fail closed.
        let ro_path = dir.path().join("readonly");
        std::fs::write(&ro_path, b"").unwrap();
        let err = run_event_with_io(&s, "pre_bash", &Map::new(), Some(dir.path()), true, || {
            let stdin = std::fs::File::open(&ro_path)?;
            let io = temp_files()?;
            Ok(HookTempFiles {
                stdin,
                stdout: io.stdout,
                stderr: io.stderr,
                _cleanup: io._cleanup,
            })
        });
        assert!(err.as_deref().unwrap_or("").starts_with("hook could not run ("));
    }

    #[test]
    fn pre_bash_blocks_and_returns_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let s = settings(json!({"pre_bash": [{"command": "cat >/dev/null; echo 'no rm here' >&2; exit 1"}]}));
        let payload = Map::from_iter([("command".to_string(), Value::from("rm -rf /"))]);
        let reason = run_event_with(&s, "pre_bash", &payload, Some(dir.path()), true);
        assert_eq!(reason.as_deref(), Some("no rm here"));
    }

    #[test]
    fn pre_bash_falls_back_to_stdout_then_status() {
        let dir = tempfile::tempdir().unwrap();
        let s = settings(json!({"pre_bash": ["echo from-stdout; exit 2"]}));
        let payload = Map::new();
        assert_eq!(
            run_event_with(&s, "pre_bash", &payload, Some(dir.path()), true).as_deref(),
            Some("from-stdout")
        );
        let quiet = settings(json!({"pre_bash": ["exit 7"]}));
        assert_eq!(
            run_event_with(&quiet, "pre_bash", &payload, Some(dir.path()), true).as_deref(),
            Some("hook exited with status 7")
        );
    }

    #[test]
    fn post_hooks_never_fail_a_turn() {
        let dir = tempfile::tempdir().unwrap();
        let s = settings(json!({"post_bash": ["echo boom >&2; exit 1"]}));
        assert_eq!(
            run_event_with(&s, "post_bash", &Map::new(), Some(dir.path()), false),
            None
        );
    }

    #[test]
    fn the_event_reaches_the_hook_on_stdin() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("seen.json");
        let s = settings(json!({"post_turn": [format!("cat > {}", out.display())]}));
        let payload = Map::from_iter([
            ("session".to_string(), Value::from("s1")),
            ("status".to_string(), Value::from("done")),
        ]);
        assert_eq!(run_event_with(&s, "post_turn", &payload, Some(dir.path()), false), None);
        let seen: Value = serde_json::from_str(&std::fs::read_to_string(out).unwrap()).unwrap();
        assert_eq!(seen["event"], "post_turn");
        assert_eq!(seen["session"], "s1");
        assert_eq!(seen["status"], "done");
    }

    #[test]
    fn a_hook_runs_in_the_working_folder() {
        let dir = tempfile::tempdir().unwrap();
        let s = settings(json!({"post_turn": ["pwd > where"]}));
        run_event_with(&s, "post_turn", &Map::new(), Some(dir.path()), false);
        let where_ = std::fs::read_to_string(dir.path().join("where")).unwrap();
        assert_eq!(
            std::fs::canonicalize(where_.trim()).unwrap(),
            std::fs::canonicalize(dir.path()).unwrap()
        );
    }

    #[test]
    fn a_timeout_blocks_pre_bash_but_not_others() {
        let dir = tempfile::tempdir().unwrap();
        let s = settings(json!({"pre_bash": [{"command": "sleep 5", "timeout_s": 1}],
                                "post_bash": [{"command": "sleep 5", "timeout_s": 1}]}));
        let started = std::time::Instant::now();
        assert_eq!(
            run_event_with(&s, "pre_bash", &Map::new(), Some(dir.path()), true).as_deref(),
            Some("hook timed out after 1s")
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(4));
        assert_eq!(
            run_event_with(&s, "post_bash", &Map::new(), Some(dir.path()), false),
            None
        );
    }

    #[test]
    fn a_background_child_does_not_hold_the_hook_open() {
        let dir = tempfile::tempdir().unwrap();
        let s = settings(json!({"post_turn": ["sleep 30 & echo started"]}));
        let started = std::time::Instant::now();
        assert_eq!(
            run_event_with(&s, "post_turn", &Map::new(), Some(dir.path()), false),
            None
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
    }

    /// Point the process-wide home at a temp dir holding `settings`; the status-line worker runs on its own
    /// thread, so a thread-local override would not reach it.
    fn with_settings<T>(settings: Value, f: impl FnOnce() -> T) -> T {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.json"), settings.to_string()).unwrap();
        let mut env = crate::test_env::EnvGuard::new();
        env.set("DRAKON_HOME", &dir.path().to_string_lossy());
        f()
    }

    #[test]
    fn status_line_config_parsing() {
        assert_eq!(status_line_command_in(&Map::new()), None);
        let settings = |v: Value| v.as_object().cloned().unwrap();
        assert_eq!(
            status_line_command_in(&settings(json!({"status_line": "  echo hi  "}))),
            Some(StatusLineSpec {
                command: "echo hi".into(),
                timeout_s: DEFAULT_FOOTER_TIMEOUT_S,
                refresh_s: None
            })
        );
        assert_eq!(
            status_line_command_in(&settings(json!({"status_line": {
                "command": "python3 line.py", "timeout_s": 2.5, "refresh_s": 30
            }}))),
            Some(StatusLineSpec {
                command: "python3 line.py".into(),
                timeout_s: 2.5,
                refresh_s: Some(30.0)
            })
        );
        assert_eq!(
            status_line_command_in(&settings(json!({"status_line": {"command": "   "}}))),
            None
        );
        assert_eq!(
            status_line_command_in(&settings(json!({"status_line": {
                "command": "echo ok", "timeout_s": "bad", "refresh_s": -5
            }}))),
            Some(StatusLineSpec {
                command: "echo ok".into(),
                timeout_s: DEFAULT_FOOTER_TIMEOUT_S,
                refresh_s: None
            })
        );
        // The boolean status_line of a session's own config is not a command.
        assert_eq!(status_line_command_in(&settings(json!({"status_line": true}))), None);
        // footer_command stays accepted as an alias.
        assert_eq!(
            status_line_command_in(&settings(json!({
                "status_line": null,
                "footer_command": {"command": "echo legacy", "timeout_s": 1.0}
            }))),
            Some(StatusLineSpec {
                command: "echo legacy".into(),
                timeout_s: 1.0,
                refresh_s: None
            })
        );
    }

    #[test]
    fn periodic_status_refresh_has_a_one_second_floor() {
        for key in ["footer_command", "status_line"] {
            for (raw, expected) in [(0.001, Some(1.0)), (0.0, None), (-1.0, None), (2.5, Some(2.5))] {
                let mut map = Map::new();
                map.insert(key.into(), json!({"command": "echo ok", "refresh_s": raw}));
                assert_eq!(status_line_command_in(&map).and_then(|s| s.refresh_s), expected);
            }
        }
    }

    #[test]
    fn status_line_settings_do_not_change_existing_hook_timeouts() {
        let s = settings(json!({"post_turn": [
            {"command": "echo ok", "timeout_s": 0},
            {"command": "echo ok", "timeout_s": -5},
            {"command": "echo ok", "timeout_s": 0.2},
            {"command": "echo ok", "timeout_s": 10},
            {"command": "echo ok", "timeout_s": 300},
            {"command": "echo ok", "timeout_s": "invalid"}
        ]}));
        let timeouts: Vec<f64> = configured_in(&s, "post_turn").iter().map(|h| h.timeout_s).collect();
        assert_eq!(timeouts, vec![1.0, 1.0, 1.0, 10.0, 120.0, 15.0]);
    }

    #[test]
    fn status_line_takes_the_first_line_and_clears_on_error_or_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let state_file = dir.path().join("mode.txt");
        let script = dir.path().join("line.sh");
        std::fs::write(
            &script,
            format!(
                r#"mode=$(cat '{state}')
payload=$(cat)
case $mode in
  ok) echo 'line one'; echo 'ignored-second-line'; exit 0;;
  fail) echo 'ignored error output'; exit 2;;
  empty) echo; exit 0;;
  slow) sleep 2; echo 'too late';;
esac
"#,
                state = state_file.display()
            ),
        )
        .unwrap();
        with_settings(
            json!({"status_line": {"command": format!("sh {}", script.display()), "timeout_s": 0.2}}),
            || {
                let updates = Arc::new(Mutex::new(0usize));
                let counter = updates.clone();
                let runner = StatusLineCommand::new(
                    || Map::from_iter([("model".to_string(), json!("m"))]),
                    Some(dir.path().to_path_buf()),
                    move || *counter.lock().unwrap() += 1,
                    || true,
                );
                let wait_line = |want: Option<&str>| {
                    let deadline = Instant::now() + std::time::Duration::from_secs(4);
                    while runner.line().as_deref() != want && Instant::now() < deadline {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                    assert_eq!(runner.line().as_deref(), want);
                };
                std::fs::write(&state_file, "ok").unwrap();
                runner.trigger();
                wait_line(Some("line one"));
                assert_eq!(*updates.lock().unwrap(), 1);
                // An unchanged line does not call on_update again.
                runner.trigger();
                std::thread::sleep(std::time::Duration::from_millis(150));
                assert_eq!(*updates.lock().unwrap(), 1);

                std::fs::write(&state_file, "fail").unwrap();
                runner.trigger();
                wait_line(None);
                std::fs::write(&state_file, "ok").unwrap();
                runner.trigger();
                wait_line(Some("line one"));
                std::fs::write(&state_file, "slow").unwrap();
                let t0 = Instant::now();
                runner.trigger();
                assert!(
                    t0.elapsed() < std::time::Duration::from_millis(100),
                    "trigger never blocks"
                );
                wait_line(None);
                std::fs::write(&state_file, "empty").unwrap();
                runner.trigger();
                std::thread::sleep(std::time::Duration::from_millis(200));
                assert_eq!(runner.line(), None);
                runner.close();
            },
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_hook_stays_in_our_process_group_and_its_timeout_spares_what_it_left_running() {
        let ours = nix::unistd::getpgrp().to_string();
        let s = settings(json!({"pre_bash": ["ps -o pgid= -p $$ >&2; exit 1"]}));
        assert_eq!(
            run_event_with(&s, "pre_bash", &Map::new(), None, true).as_deref(),
            Some(ours.as_str())
        );

        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("background.pid");
        let command = format!("sleep 30 & echo $! > '{}'; wait", pid_file.display());
        let s = settings(json!({"pre_bash": [{"command": command, "timeout_s": 1}]}));
        let reason = run_event_with(&s, "pre_bash", &Map::new(), None, true);
        assert!(reason.unwrap_or_default().contains("timed out"));
        let pid: i32 = std::fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
        let pid = nix::unistd::Pid::from_raw(pid);
        assert!(
            nix::sys::signal::kill(pid, None).is_ok(),
            "the hook's background process was killed"
        );
        let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGKILL);
    }

    #[test]
    fn status_line_timeout_kills_the_whole_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("child.pid");
        let command = format!("sleep 30 & echo $! > '{}'; wait", pid_file.display());
        let spec = StatusLineSpec {
            command,
            timeout_s: 0.3,
            refresh_s: None,
        };
        let started = Instant::now();
        assert_eq!(run_status_line_command(&spec, &Map::new(), Some(dir.path())), None);
        assert!(started.elapsed() < std::time::Duration::from_secs(3));
        let pid: i32 = std::fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
        // The child of the timed-out shell is gone too.
        let mut alive = true;
        for _ in 0..40 {
            if !std::path::Path::new(&format!("/proc/{pid}")).exists() {
                alive = false;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert!(!alive, "child {pid} of the timed-out status command is still running");
    }

    #[test]
    fn status_line_refreshes_while_idle_and_not_during_a_turn() {
        let dir = tempfile::tempdir().unwrap();
        let counter = dir.path().join("count.txt");
        std::fs::write(&counter, "0").unwrap();
        let script = dir.path().join("tick.sh");
        std::fs::write(
            &script,
            format!(
                r#"p='{p}'; n=$(( $(cat "$p") + 1 )); echo $n > "$p"; echo "tick-$n""#,
                p = counter.display()
            ),
        )
        .unwrap();
        with_settings(
            json!({"status_line": {
                "command": format!("sh {}", script.display()),
                "timeout_s": 2.0, "refresh_s": 0.12
            }}),
            || {
                let busy = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let flag = busy.clone();
                let runner = StatusLineCommand::new(
                    || Map::from_iter([("session".to_string(), json!("s"))]),
                    Some(dir.path().to_path_buf()),
                    || {},
                    move || !flag.load(std::sync::atomic::Ordering::SeqCst),
                );
                runner.trigger();
                let deadline = Instant::now() + std::time::Duration::from_secs(3);
                while !runner.line().unwrap_or_default().starts_with("tick-") && Instant::now() < deadline {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                assert!(runner.line().unwrap_or_default().starts_with("tick-"));
                busy.store(true, std::sync::atomic::Ordering::SeqCst);
                let seen = std::fs::read_to_string(&counter).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(1300));
                assert_eq!(
                    std::fs::read_to_string(&counter).unwrap(),
                    seen,
                    "refresh ticks wait while busy"
                );
                busy.store(false, std::sync::atomic::Ordering::SeqCst);
                let deadline = Instant::now() + std::time::Duration::from_secs(3);
                while std::fs::read_to_string(&counter).unwrap() == seen && Instant::now() < deadline {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                assert_ne!(std::fs::read_to_string(&counter).unwrap(), seen);
                runner.close();
            },
        );
    }

    #[test]
    fn number_text_formats_like_python() {
        assert_eq!(number_text(15.0), "15");
        assert_eq!(number_text(2.5), "2.5");
        assert_eq!(number_text(0.001), "0.001");
    }

    #[test]
    fn refresh_s_is_clamped_to_finite_ceiling() {
        let settings = json!({"status_line": {"command": "echo hi", "refresh_s": 1e30}});
        let spec = status_line_command_in(settings.as_object().unwrap()).unwrap();
        assert_eq!(spec.refresh_s, Some(MAX_REFRESH_S));
    }

    #[test]
    fn dropping_status_line_command_stops_its_worker() {
        with_settings(
            json!({"status_line": {"command": "echo ok", "refresh_s": 60.0}}),
            || {
                let runner = StatusLineCommand::new(Map::new, None, || {}, || true);
                let shared = runner.shared.clone();
                runner.trigger();
                let deadline = Instant::now() + std::time::Duration::from_secs(3);
                while runner.line().is_none() && Instant::now() < deadline {
                    std::thread::sleep(std::time::Duration::from_millis(15));
                }
                assert_eq!(runner.line().as_deref(), Some("ok"));
                drop(runner);
                let stop_deadline = Instant::now() + std::time::Duration::from_secs(3);
                while shared.state.lock().unwrap().running && Instant::now() < stop_deadline {
                    std::thread::sleep(std::time::Duration::from_millis(15));
                }
                assert!(
                    !shared.state.lock().unwrap().running,
                    "worker thread must exit when StatusLineCommand drops"
                );
            },
        );
    }
}
