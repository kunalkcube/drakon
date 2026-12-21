//! Drakon async session controller: event bus, turn execution, steering/interruption,
//! session configuration, safe image access, and automatic session titling.

pub mod history;
mod util;

use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::sync::broadcast;

use drakon_core::connected;
use drakon_core::home::Truthy;
use drakon_core::hooks;
use drakon_core::session;
use drakon_core::timeline;
use drakon_runtime::agent::{Agent, InboxHandle, LiveSnapshot};
use drakon_runtime::imagefiles::image_mime;
use drakon_runtime::RuntimeError;

pub use self::history::{edit_event, history, history_with};
pub use drakon_core::connected::credentials_problem;

use self::util::{bash_parts, decode_data_url, efforts_text, image_part, py_str_or_empty, said_item, take_chars};

pub const OUTPUT_MAX: usize = 20_000;
pub const IMAGES_MAX: usize = 8;

const TAIL_EVERY: Duration = Duration::from_millis(200);
const IMAGE_FILE_MAX: u64 = 20_000_000;
const AUTO_TITLE_TIMEOUT_S: u64 = 30;

#[derive(Debug, Error)]
pub enum ControlError {
    #[error("{0}")]
    Message(String),
    #[error("core error: {0}")]
    Core(#[from] drakon_core::CoreError),
    #[error("runtime error: {0}")]
    Runtime(#[from] drakon_runtime::RuntimeError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, ControlError>;

fn refused(message: impl Into<String>) -> ControlError {
    ControlError::Message(message.into())
}

struct Ctl {
    cfg: Map<String, Value>,
    busy: bool,
    stopping: bool,
    fresh: bool,
    retry_active: bool,
    pending: Map<String, Value>,
    tail: Option<Arc<AtomicBool>>,
    said: String,
    said_at: usize,
    titling: bool,
    closed: bool,
    interrupted_event: Option<Value>,
    mcp_names: Option<Vec<String>>,
    mcp_refresh: Option<String>,
}

pub struct Controller {
    dir: PathBuf,
    cwd: PathBuf,
    tx: broadcast::Sender<Value>,
    ctl: Mutex<Ctl>,
    agent: Mutex<Agent>,
    inbox: InboxHandle,
    live: LiveSnapshot,
    turn_lock: Mutex<()>,
    cancel_fn: Box<dyn Fn() + Send + Sync>,
    stop_title: Arc<AtomicBool>,
    /// The model and effort chosen here are this session's alone, not the default of new ones.
    choices_stay: AtomicBool,
    out_dir: PathBuf,
    self_weak: Arc<OnceLock<Weak<Controller>>>,
}

impl Drop for Controller {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl Controller {
    pub fn new(session_dir: PathBuf, cwd: PathBuf) -> Result<Arc<Self>> {
        let (tx, _) = broadcast::channel(4096);
        let mut agent = Agent::new(&session_dir)?;
        agent.log_to_stderr = false;
        agent.steerable = true;
        hooks::on_session_start(&session_dir, &cwd);
        let sid = session_dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        {
            let sid_pre = sid.clone();
            let cwd_hooks = cwd.clone();
            agent.pre_bash_hook = Some(Arc::new(move |command: &str| {
                let payload = Map::from_iter([
                    ("session".to_string(), json!(sid_pre)),
                    ("cwd".to_string(), json!(cwd_hooks.to_string_lossy())),
                    ("command".to_string(), json!(command)),
                ]);
                hooks::run_event("pre_bash", &payload, Some(&cwd_hooks), true)
            }));
            let sid = sid.clone();
            let cwd_hooks = cwd.clone();
            agent.post_bash_hook = Some(Arc::new(move |command: &str, exit_code: i32, duration_s: f64| {
                let payload = Map::from_iter([
                    ("session".to_string(), json!(sid)),
                    ("cwd".to_string(), json!(cwd_hooks.to_string_lossy())),
                    ("command".to_string(), json!(command)),
                    ("exit_code".to_string(), json!(exit_code)),
                    ("duration_s".to_string(), json!((duration_s * 1000.0).round() / 1000.0)),
                ]);
                hooks::run_event("post_bash", &payload, Some(&cwd_hooks), false);
            }));
        }
        let resumed = agent.start().unwrap_or(false);
        agent.refresh_live();
        let fresh = !resumed || agent.items.is_empty();
        let cfg_mirror = agent.cfg.clone();
        let cancel_fn = agent.cancel_handle();
        let inbox = agent.inbox_handle();
        let live = agent.live_snapshot();
        let session_dir_out = session_dir.join("log").join("outputs");
        let weak_slot: Arc<OnceLock<Weak<Controller>>> = Arc::new(OnceLock::new());
        {
            let slot = weak_slot.clone();
            agent.observer = Some(Arc::new(move |event| {
                if let Some(ctl) = slot.get().and_then(|w| w.upgrade()) {
                    ctl.handle_runtime_event(event);
                }
            }));
        }
        let controller = Arc::new(Self {
            dir: session_dir,
            cwd,
            tx,
            ctl: Mutex::new(Ctl {
                cfg: cfg_mirror,
                busy: false,
                stopping: false,
                fresh,
                retry_active: false,
                pending: Map::new(),
                tail: None,
                said: String::new(),
                said_at: 0,
                titling: false,
                closed: false,
                interrupted_event: None,
                mcp_names: None,
                mcp_refresh: None,
            }),
            agent: Mutex::new(agent),
            inbox,
            live,
            turn_lock: Mutex::new(()),
            cancel_fn: Box::new(cancel_fn),
            stop_title: Arc::new(AtomicBool::new(false)),
            choices_stay: AtomicBool::new(false),
            out_dir: session_dir_out,
            self_weak: Arc::new(OnceLock::new()),
        });
        let _ = weak_slot.set(Arc::downgrade(&controller));
        let _ = controller.self_weak.set(Arc::downgrade(&controller));
        Ok(controller)
    }

    fn lock_ctl(&self) -> std::sync::MutexGuard<'_, Ctl> {
        self.ctl.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn lock_agent(&self) -> std::sync::MutexGuard<'_, Agent> {
        self.agent.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Snapshot of the session's current configuration.
    pub fn config(&self) -> Map<String, Value> {
        self.lock_ctl().cfg.clone()
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Value> {
        self.tx.subscribe()
    }

    pub fn emit(&self, event: Value) {
        if let Some(kind) = event.get("type").and_then(Value::as_str) {
            let mut guard = self.lock_ctl();
            if kind == "retry" {
                guard.retry_active = true;
            } else if matches!(
                kind,
                "model_call"
                    | "text"
                    | "reasoning"
                    | "tool_start"
                    | "retry_end"
                    | "turn_end"
                    | "interrupt"
                    | "transport_fallback"
            ) {
                guard.retry_active = false;
            }
        }
        let _ = self.tx.send(event);
    }

    pub fn is_busy(&self) -> bool {
        self.lock_ctl().busy
    }

    pub fn locked_elsewhere(&self) -> bool {
        if self.lock_ctl().busy {
            return false;
        }
        session::locked(&self.dir)
    }

    /// Update the config mirror while the caller holds the `Agent` lock.
    fn sync_mirrors_from_agent(&self, agent: &Agent) {
        agent.refresh_live();
        let cfg = agent.cfg.clone();
        self.lock_ctl().cfg = cfg;
    }

    pub fn send(self: &Arc<Self>, text: String, images: Vec<(String, Vec<u8>)>, mode: &str) -> Result<String> {
        if mode != "steer" {
            return Err(refused("Message mode must be steer."));
        }
        let mut text = text.trim().to_string();
        if text.is_empty() && images.is_empty() {
            return Err(refused("The message is empty."));
        }
        if text.is_empty() {
            text = "(see the image)".into();
        }
        let _start = self.turn_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.lock_ctl().busy {
            let parts: Vec<Value> = images.iter().filter_map(|(_, data)| image_part(data)).collect();
            let parts = if parts.is_empty() { None } else { Some(parts) };
            self.inbox.queue_message(&text, parts);
            return Ok("queued".into());
        }
        // Acquire `agent` while idle under `turn_lock` so any in-flight `configure()` or
        // `use_provider()` finishes before we validate credentials and transition to busy.
        {
            let agent = self.lock_agent();
            if session::locked(&self.dir) {
                return Err(refused(
                    "The model is working on this session in another Drakon window or terminal. \
                     Your message stays in the input: send it once that turn is done.",
                ));
            }
            if let Some(problem) = credentials_problem(&agent.cfg) {
                return Err(refused(problem));
            }
            agent.reset_cancel();
            let cfg_mirror = agent.cfg.clone();
            let mut guard = self.lock_ctl();
            guard.cfg = cfg_mirror;
            guard.stopping = false;
            guard.retry_active = false;
            guard.busy = true;
        }
        let valid_images_count = images.iter().filter(|(_, data)| !image_mime(data).is_empty()).count();
        self.emit(json!({
            "type": "user",
            "text": text,
            "images": valid_images_count,
        }));
        let ctl = self.clone();
        let spawned = std::thread::Builder::new().name("drakon-turn".into()).spawn(move || {
            ctl.work(text, images);
        });
        if let Err(err) = spawned {
            let mut guard = self.lock_ctl();
            guard.busy = false;
            guard.stopping = false;
            return Err(ControlError::Runtime(RuntimeError::Io(err)));
        }
        Ok("started".into())
    }

    pub fn interrupt(&self) -> Result<()> {
        let first = {
            let mut guard = self.lock_ctl();
            if !guard.busy {
                return Ok(());
            }
            let first = !guard.stopping;
            guard.stopping = true;
            first
        };
        if first {
            self.emit(json!({"type": "stopping"}));
        }
        (self.cancel_fn)();
        Ok(())
    }

    pub fn image_file(&self, raw: &str) -> Result<(Vec<u8>, String)> {
        let raw = raw.trim();
        let stripped = raw.strip_prefix("file://").unwrap_or(raw);
        if stripped.is_empty() {
            return Err(refused("No such image here."));
        }
        let workdir = self.workdir();
        let expanded = drakon_core::inputs::expand_user(stripped);
        let joined = if expanded.is_absolute() {
            expanded
        } else {
            workdir.join(expanded)
        };
        let dir_root = self.dir.canonicalize().unwrap_or_else(|_| self.dir.clone());
        let work_root = workdir.canonicalize().unwrap_or_else(|_| workdir.clone());
        let cwd_root = self.cwd.canonicalize().unwrap_or_else(|_| self.cwd.clone());
        let resolved = [
            self.dir.as_path(),
            dir_root.as_path(),
            workdir.as_path(),
            work_root.as_path(),
            self.cwd.as_path(),
            cwd_root.as_path(),
        ]
        .into_iter()
        .find_map(|root| drakon_core::safepath::check_within(root, &joined, false).ok())
        .ok_or_else(|| refused("No such image here."))?;

        let mut opts = std::fs::OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(nix::fcntl::OFlag::O_NOFOLLOW.bits());
        }
        #[cfg(not(unix))]
        {
            let sym = std::fs::symlink_metadata(&resolved).map_err(|_| refused("No such image here."))?;
            if sym.file_type().is_symlink() {
                return Err(refused("No such image here."));
            }
        }
        let file = opts.open(&resolved).map_err(|_| refused("No such image here."))?;
        let meta = file.metadata().map_err(|_| refused("No such image here."))?;
        if !meta.is_file() {
            return Err(refused("No such image here."));
        }
        if meta.len() > IMAGE_FILE_MAX {
            return Err(refused("The image is too large to show."));
        }
        let mut data = Vec::with_capacity((meta.len() as usize).min(IMAGE_FILE_MAX as usize));
        file.take(IMAGE_FILE_MAX + 1).read_to_end(&mut data)?;
        if data.len() as u64 > IMAGE_FILE_MAX {
            return Err(refused("The image is too large to show."));
        }
        let kind = image_mime(&data);
        if kind.is_empty() {
            return Err(refused("That is not an image."));
        }
        Ok((data, kind.to_string()))
    }

    pub fn configure(&self, key: &str, value: Value) -> Result<()> {
        loop {
            let (busy, cfg_snapshot, pending_model) = {
                let guard = self.lock_ctl();
                (
                    guard.busy,
                    guard.cfg.clone(),
                    guard.pending.get("model").and_then(Value::as_str).map(str::to_string),
                )
            };
            if busy {
                let validated = validate_config_value(key, value.clone(), &cfg_snapshot, pending_model.as_deref())?;
                let mut guard = self.lock_ctl();
                if guard.busy {
                    let current_pending_model = guard.pending.get("model").and_then(Value::as_str);
                    if key == "reasoning_effort" && current_pending_model != pending_model.as_deref() {
                        continue;
                    }
                    guard.pending.insert(key.to_string(), validated);
                    return Ok(());
                }
            }
            let mut agent = self.lock_agent();
            if self.lock_ctl().busy {
                drop(agent);
                continue;
            }
            let validated = validate_config_value(key, value, &agent.cfg, None)?;
            return self.configure_agent(&mut agent, key, validated);
        }
    }

    /// For a client that chooses the model of every session itself, and tries some out to see what they take: its
    /// choices do not become the person's default.
    pub fn keep_choices_here(&self) {
        self.choices_stay.store(true, Ordering::SeqCst);
    }

    /// Move the session to a model of another connected provider (by its ID), between turns.
    pub fn use_provider(&self, id: &str, model: &str) -> Result<()> {
        let idle = || {
            if self.lock_ctl().busy {
                Err(refused("A session moves to another provider between turns."))
            } else {
                Ok(())
            }
        };
        idle()?;
        let mut agent = self.lock_agent();
        idle()?;
        connected::move_session(&mut agent, &self.dir, &self.cwd, id, model).map_err(refused)?;
        self.sync_mirrors_from_agent(&agent);
        Ok(())
    }

    fn configure_agent(&self, agent: &mut Agent, key: &str, value: Value) -> Result<()> {
        let mut changes: Map<String, Value> = Map::new();
        changes.insert(key.to_string(), value.clone());
        let mut switch_target: Option<(String, Map<String, Value>)> = None;
        if key == "model" {
            let model_str = value.as_str().unwrap_or("");
            let mut preview_cfg = agent.cfg.clone();
            let gw = agent
                .cfg
                .get("gateway")
                .and_then(Value::as_object)
                .filter(|g| !g.is_empty())
                .cloned();
            if let Some(gw) = gw {
                let route = session::gateway_route(model_str, &gw);
                let provider = route.get("provider").and_then(Value::as_str).unwrap_or("").to_string();
                if !provider.is_empty() && provider != agent.provider.name() {
                    let mut settings = route.clone();
                    settings.remove("provider");
                    for (k, v) in &route {
                        changes.insert(k.clone(), v.clone());
                        preview_cfg.insert(k.clone(), v.clone());
                    }
                    preview_cfg.insert("model".into(), value.clone());
                    switch_target = Some((provider, settings));
                }
            }
            // Compute model_changes before mutating agent or writing config.json.
            let model_changes = session::model_changes(&preview_cfg, model_str)?;
            for (k, v) in model_changes {
                changes.insert(k, v);
            }
        }
        let cfg_path = self.dir.join("config.json");
        let prev_cfg_raw = std::fs::read(&cfg_path).ok();
        let mut cfg = prev_cfg_raw
            .as_deref()
            .and_then(|bytes| serde_json::from_slice::<Map<String, Value>>(bytes).ok())
            .unwrap_or_default();
        for (k, v) in &changes {
            cfg.insert(k.clone(), v.clone());
        }
        drakon_core::home::atomic_write_json(&cfg_path, &Value::Object(cfg))?;
        if let Some((provider, settings)) = switch_target {
            if let Err(err) = agent.switch_api(value.as_str().unwrap_or(""), &provider, settings) {
                // Roll back config.json so disk and in-memory agent stay consistent.
                if let Some(prev) = prev_cfg_raw {
                    if let Ok(prev_val) = serde_json::from_slice::<Value>(&prev) {
                        let _ = drakon_core::home::atomic_write_json(&cfg_path, &prev_val);
                    }
                } else {
                    let _ = std::fs::remove_file(&cfg_path);
                }
                return Err(refused(err.to_string()));
            }
        }
        for (k, v) in &changes {
            agent.cfg.insert(k.clone(), v.clone());
        }
        if key == "progress_updates" {
            let _ = agent.load_prompt();
        }
        self.sync_mirrors_from_agent(agent);
        let save_cfg = agent.cfg.clone();
        if matches!(key, "model" | "reasoning_effort") {
            if !self.choices_stay.load(Ordering::SeqCst) {
                let _ = session::save_session_setting(&save_cfg, key, value);
            }
        } else {
            let _ = session::save_setting(key, value);
        }
        Ok(())
    }

    pub fn shutdown(&self) {
        self.stop_title.store(true, Ordering::SeqCst);
        let mut guard = self.lock_ctl();
        guard.closed = true;
        if let Some(flag) = guard.tail.take() {
            flag.store(true, Ordering::SeqCst);
        }
    }

    /// Whether this session has no turns or items yet (the first message carries the context block).
    pub fn is_fresh(&self) -> bool {
        self.lock_ctl().fresh
    }

    /// Session MCP server names shown in the first message's context block (ACP binding).
    pub fn set_mcp_names(&self, names: Vec<String>) {
        self.lock_ctl().mcp_names = Some(names);
    }

    /// Context block prepended to the next message when the MCP server list was refreshed on `session/load`.
    pub fn set_mcp_refresh(&self, refresh: Option<String>) {
        self.lock_ctl().mcp_refresh = refresh;
    }

    // ---- internals ---------------------------------------------------------------- //

    fn workdir(&self) -> PathBuf {
        let raw = self
            .lock_ctl()
            .cfg
            .get("workdir")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| self.cwd.to_string_lossy().into_owned());
        PathBuf::from(raw)
    }

    fn handle_runtime_event(&self, event: drakon_runtime::RuntimeEvent) {
        let kind = event.kind;
        let data = event.data;
        match kind.as_str() {
            "model_call" => {
                let said_at = self.live.items_len();
                {
                    let mut guard = self.lock_ctl();
                    guard.said.clear();
                    guard.said_at = said_at;
                }
                self.emit(json!({
                    "type": "model_call",
                    "turn": data.get("turn").cloned().unwrap_or(Value::Null),
                }));
            }
            "stream" => {
                if self.lock_ctl().retry_active {
                    self.emit(json!({"type": "retry_end"}));
                }
                let ev = data.get("event").and_then(Value::as_str).unwrap_or("").to_string();
                let d = data.get("data").cloned().unwrap_or(Value::Null);
                if ev == "response.output_text.delta" {
                    let delta = d.get("delta").and_then(Value::as_str).unwrap_or("").to_string();
                    self.lock_ctl().said.push_str(&delta);
                    self.emit(json!({"type": "text", "delta": delta}));
                } else if ev == "response.reasoning_summary_text.delta" {
                    let delta = d.get("delta").and_then(Value::as_str).unwrap_or("");
                    self.emit(json!({"type": "reasoning", "delta": delta}));
                } else if matches!(
                    ev.as_str(),
                    "response.output_item.done" | "response.completed" | "response.reasoning_summary_part.done"
                ) {
                    self.emit(json!({"type": "block_end"}));
                }
            }
            "tool_start" => {
                let name = data.get("name").cloned().unwrap_or(json!(""));
                let args = data.get("args").cloned().unwrap_or(json!({}));
                self.emit(json!({"type": "tool_start", "name": name, "args": args}));
                if name.as_str() == Some("bash") {
                    self.follow_output();
                }
            }
            "tool_end" => {
                let tail_stop = self.lock_ctl().tail.take();
                if let Some(flag) = tail_stop {
                    flag.store(true, Ordering::SeqCst);
                }
                let name = data.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                let result = py_str_or_empty(data.get("result"));
                let (output, ok, status) = if name == "bash" {
                    bash_parts(&result)
                } else {
                    (result, true, String::new())
                };
                self.emit(json!({
                    "type": "tool_end",
                    "name": name,
                    "output": history::clip_chars(&output, OUTPUT_MAX),
                    "ok": ok,
                    "status": status,
                }));
            }
            "compaction_start" => self.emit(json!({"type": "compaction_start"})),
            "compaction" | "compaction_failed" => {
                let note = timeline::compaction_note(&data);
                self.emit(json!({"type": "compaction", "note": note}));
            }
            "transcript_edit" => {
                let you = data.get("when").and_then(Value::as_str) == Some("between turns");
                self.emit(edit_event(&data, you));
            }
            "delivered" => {
                let text = data.get("text").and_then(Value::as_str).unwrap_or("").to_string();
                let mut pictures = Vec::new();
                if let Some(Value::Array(images)) = data.get("images") {
                    for img in images {
                        if let Some(url) = img.get("image_url").and_then(Value::as_str) {
                            if let Some(bytes) = decode_data_url(url) {
                                if !image_mime(&bytes).is_empty() {
                                    if let Ok(path) = timeline::store_image(&self.dir, &bytes) {
                                        if let Some(name) = path.file_name() {
                                            pictures.push(name.to_string_lossy().into_owned());
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                self.emit(json!({
                    "type": "user",
                    "text": text,
                    "queued": true,
                    "images": pictures.len(),
                    "pictures": pictures,
                }));
            }
            "retry" | "transport_fallback" => {
                self.lock_ctl().said.clear();
                let mut event = data.clone();
                event.insert("type".into(), json!(kind));
                self.emit(Value::Object(event));
            }
            _ => {}
        }
    }

    fn follow_output(&self) {
        let _ = self.follow_output_with_interval(TAIL_EVERY);
    }

    fn follow_output_with_interval(&self, interval: Duration) -> Option<std::thread::JoinHandle<()>> {
        // List the output dir before spawning so a fast command's file is not already in the baseline set.
        let out_dir = self.out_dir.clone();
        let before: BTreeSet<String> = ls_names(&out_dir).into_iter().collect();
        let stop = {
            let mut guard = self.lock_ctl();
            if guard.closed {
                return None;
            }
            let stop = Arc::new(AtomicBool::new(false));
            if let Some(prev) = guard.tail.replace(stop.clone()) {
                prev.store(true, Ordering::SeqCst);
            }
            stop
        };
        let weak = self.self_weak.get().cloned();
        std::thread::Builder::new()
            .name("drakon-tail".into())
            .spawn(move || {
                let mut path: Option<PathBuf> = None;
                let mut pos: usize = 0;
                let mut sent: usize = 0;
                let mut skipped = false;
                let mut utf8_carry: Vec<u8> = Vec::new();
                let mut chunk = vec![0u8; OUTPUT_MAX * 4];
                while sent < OUTPUT_MAX {
                    std::thread::sleep(interval);
                    if stop.load(Ordering::SeqCst) {
                        return;
                    }
                    if weak.as_ref().and_then(Weak::upgrade).is_none() {
                        return;
                    }
                    if path.is_none() {
                        let now = ls_names(&out_dir);
                        if let Some(last) = now.iter().rfind(|n| !before.contains(*n)) {
                            path = Some(out_dir.join(last));
                        }
                    }
                    if let Some(p) = &path {
                        let n = match std::fs::File::open(p) {
                            Ok(mut f) => f
                                .seek(SeekFrom::Start(pos as u64))
                                .ok()
                                .and_then(|_| f.read(&mut chunk).ok())
                                .unwrap_or(0),
                            Err(_) => 0,
                        };
                        pos += n;
                        let mut text = decode_utf8_streaming(&mut utf8_carry, &chunk[..n]);
                        if !skipped && text.contains('\n') {
                            if let Some((_, rest)) = text.split_once('\n') {
                                text = rest.to_string();
                            }
                            skipped = true;
                        } else if !skipped {
                            text.clear();
                        }
                        if !text.is_empty() {
                            if stop.load(Ordering::SeqCst) {
                                return;
                            }
                            let remaining = OUTPUT_MAX.saturating_sub(sent);
                            if remaining == 0 {
                                return;
                            }
                            let mut count = 0usize;
                            let mut cut = None;
                            for (idx, _) in text.char_indices() {
                                if count == remaining {
                                    cut = Some(idx);
                                    break;
                                }
                                count += 1;
                            }
                            if let Some(idx) = cut {
                                text.truncate(idx);
                            }
                            sent += count;
                            let Some(ctl) = weak.as_ref().and_then(Weak::upgrade) else {
                                return;
                            };
                            ctl.emit(json!({"type": "tool_output", "delta": text}));
                        }
                    }
                }
            })
            .ok()
    }

    fn work(self: &Arc<Self>, text: String, images: Vec<(String, Vec<u8>)>) {
        let mut message = Some(text);
        let mut current_images = images;
        while let Some(msg) = message.take() {
            let done = self.turn(&msg, &current_images);
            if !done {
                break;
            }
            if let Some((m, parts)) = self.inbox.take(Some(1)).into_iter().next() {
                let next_images: Vec<(String, Vec<u8>)> = parts
                    .iter()
                    .filter_map(|p| {
                        let url = p.get("image_url").and_then(Value::as_str)?;
                        Some(("image".to_string(), decode_data_url(url)?))
                    })
                    .collect();
                let valid_images_count = next_images
                    .iter()
                    .filter(|(_, data)| !image_mime(data).is_empty())
                    .count();
                self.emit(json!({
                    "type": "user",
                    "text": m,
                    "images": valid_images_count,
                }));
                message = Some(m);
                current_images = next_images;
            } else {
                break;
            }
        }
        let tail = self.lock_ctl().tail.take();
        if let Some(flag) = tail {
            flag.store(true, Ordering::SeqCst);
        }
        // Keep busy true while applying pending config so no new turn touches the Agent mid-cleanup.
        let mut problems: Vec<String> = Vec::new();
        if let Some(p) = self.apply_pending() {
            problems.push(p);
        }
        // Hold `turn_lock` across clearing `busy` and emitting terminal events so a
        // concurrent `send()` cannot start Turn 2 before Turn 1's terminal events land.
        let _finish = self.turn_lock.lock().unwrap_or_else(|e| e.into_inner());
        let stopped_event = loop {
            let finished = {
                let mut guard = self.lock_ctl();
                if !guard.pending.is_empty() {
                    None
                } else {
                    let _ = self.inbox.drain();
                    guard.busy = false;
                    guard.stopping = false;
                    guard.retry_active = false;
                    Some(guard.interrupted_event.take())
                }
            };
            if let Some(done) = finished {
                break done;
            }
            if let Some(p) = self.apply_pending() {
                problems.push(p);
            }
        };
        if let Some(stopped) = stopped_event {
            self.emit(stopped);
        }
        let mut idle = Map::new();
        idle.insert("type".into(), json!("idle"));
        if !problems.is_empty() {
            idle.insert("problem".into(), json!(problems.join(" ")));
        }
        self.emit(Value::Object(idle));
    }

    fn apply_pending(&self) -> Option<String> {
        let pending = {
            let mut guard = self.lock_ctl();
            std::mem::take(&mut guard.pending)
        };
        if pending.is_empty() {
            return None;
        }
        let mut keys: Vec<String> = pending.keys().cloned().collect();
        keys.sort_by_key(|k| if k == "model" { 0 } else { 1 });
        let mut agent = self.lock_agent();
        let mut problems: Vec<String> = Vec::new();
        for key in keys {
            let mut value = pending.get(&key).cloned().unwrap_or(Value::Null);
            if key == "reasoning_effort" {
                let offered = session::model_efforts(&agent.cfg).unwrap_or_default();
                if offered.is_empty() {
                    continue;
                }
                value = session::fit_effort(value, &offered);
            }
            let value = match validate_config_value(&key, value, &agent.cfg, None) {
                Ok(v) => v,
                Err(err) => {
                    problems.push(err.to_string());
                    continue;
                }
            };
            if let Err(err) = self.configure_agent(&mut agent, &key, value) {
                problems.push(err.to_string());
                continue;
            }
        }
        if problems.is_empty() {
            None
        } else {
            Some(problems.join(" "))
        }
    }

    fn turn(&self, text: &str, images: &[(String, Vec<u8>)]) -> bool {
        let mut agent = self.lock_agent();
        let result = self.turn_with_agent(&mut agent, text, images);
        self.sync_mirrors_from_agent(&agent);
        result
    }

    fn turn_with_agent(&self, agent: &mut Agent, text: &str, images: &[(String, Vec<u8>)]) -> bool {
        let (fresh, mcp_refresh, mcp_names) = {
            let guard = self.lock_ctl();
            (guard.fresh, guard.mcp_refresh.clone(), guard.mcp_names.clone())
        };
        agent.sync();
        let asked = text.to_string();
        let mut turn_text = text.to_string();
        let mut consumed_fresh = false;
        let mut consumed_mcp_refresh: Option<String> = None;
        if fresh {
            let trusted = agent
                .cfg
                .get("project_instructions")
                .map(|v| v != &Value::Bool(false))
                .unwrap_or(true);
            turn_text = format!(
                "{}{}",
                session::context_block(&self.cwd, 40000, trusted, mcp_names.as_deref()),
                turn_text
            );
            consumed_fresh = true;
        } else if let Some(refresh) = mcp_refresh {
            turn_text = format!("{refresh}\n\n{turn_text}");
            consumed_mcp_refresh = Some(refresh);
        }
        // Keep only validated (raw_bytes, part) pairs so stored image files and journal counts match 1:1.
        let valid_images: Vec<(&[u8], Value)> = images
            .iter()
            .filter_map(|(_, data)| image_part(data).map(|part| (data.as_slice(), part)))
            .collect();
        let t0 = Instant::now();
        let kept = Arc::new(AtomicBool::new(false));
        let submit_ctx = SubmitContext {
            ctl: self,
            kept_flag: &kept,
            valid_images: &valid_images,
            consumed_fresh,
            consumed_mcp_refresh,
        };
        let submit_outcome = submit_interactive(agent, &turn_text, submit_ctx);
        match submit_outcome {
            Ok((status, summary)) => {
                let elapsed_s = (t0.elapsed().as_secs_f64() * 10.0).round() / 10.0;
                self.emit(json!({
                    "type": "turn_end",
                    "status": status,
                    "summary": if status == "replied" { String::new() } else { summary.clone() },
                    "elapsed_s": elapsed_s,
                }));
                let payload = Map::from_iter([
                    (
                        "session".to_string(),
                        json!(self
                            .dir
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default()),
                    ),
                    ("cwd".to_string(), json!(self.cwd.to_string_lossy())),
                    ("status".to_string(), json!(status)),
                    ("elapsed_s".to_string(), json!(elapsed_s)),
                ]);
                hooks::run_event("post_turn", &payload, Some(&self.cwd), false);
                if matches!(status.as_str(), "replied" | "done") && session::auto_titles() {
                    let should_title = {
                        let mut guard = self.lock_ctl();
                        let should = !guard.titling && !guard.closed;
                        if should {
                            guard.titling = true;
                        }
                        should
                    };
                    if should_title {
                        let dir = self.dir.clone();
                        let weak = self.self_weak.clone();
                        let stop = self.stop_title.clone();
                        let spawned = std::thread::Builder::new().name("drakon-title".into()).spawn(move || {
                            if let Some(title) = auto_title(&dir, &stop) {
                                if !stop.load(Ordering::SeqCst) {
                                    if let Some(ctl) = weak.get().and_then(|w| w.upgrade()) {
                                        ctl.emit(json!({"type": "title", "title": title}));
                                    }
                                }
                            }
                        });
                        if spawned.is_err() {
                            self.lock_ctl().titling = false;
                        }
                    }
                }
                matches!(status.as_str(), "replied" | "done")
            }
            Err(SubmitError::Cancelled) => {
                let pending = agent.take_pending(None);
                let dropped: Vec<String> = pending.into_iter().map(|(t, _)| t).collect();
                let kept_value = kept.load(Ordering::SeqCst);
                let mut guard = self.lock_ctl();
                guard.said.clear();
                guard.retry_active = false;
                guard.interrupted_event = Some(json!({
                    "type": "turn_end",
                    "status": "interrupted",
                    "summary": "",
                    "not_sent": dropped,
                    "kept": kept_value,
                }));
                false
            }
            Err(SubmitError::SessionBusy) => {
                self.emit(json!({
                    "type": "turn_end",
                    "status": "error",
                    "not_sent": [asked],
                    "summary": "The model is working on this session in another Drakon window or terminal; your message was not sent.",
                }));
                false
            }
            Err(SubmitError::Other(message)) => {
                self.emit(json!({
                    "type": "turn_end",
                    "status": "error",
                    "summary": message,
                }));
                false
            }
        }
    }
}

fn validate_config_value(
    key: &str,
    mut value: Value,
    cfg: &Map<String, Value>,
    pending_model: Option<&str>,
) -> Result<Value> {
    if key == "reasoning_effort" {
        let model = pending_model
            .or_else(|| cfg.get("model").and_then(Value::as_str))
            .unwrap_or_default();
        let offered = session::model_efforts_for(cfg, Some(model)).unwrap_or_default();
        let requested = value.as_str().unwrap_or("");
        if !offered.iter().any(|e| e == requested) {
            return Err(refused(if offered.is_empty() {
                format!("The reasoning effort of {model} cannot be set.")
            } else {
                format!("{model} takes the effort {}.", efforts_text(&offered))
            }));
        }
    }
    if key == "progress_updates" || key == "next_question" {
        if !value.is_boolean() {
            return Err(refused(format!("{key} must be true or false.")));
        }
    } else if key == "compaction" {
        value = match drakon_runtime::compaction::validate(Some(&value)) {
            Ok(Some(v)) => v,
            Ok(None) => Value::Object(Map::new()),
            Err(err) => return Err(refused(err.to_string())),
        };
    } else if !matches!(key, "model" | "reasoning_effort") || !value.as_str().map(|s| !s.is_empty()).unwrap_or(false) {
        return Err(refused(format!("{key} cannot be set here.")));
    }
    Ok(value)
}

#[derive(Debug)]
enum SubmitError {
    Cancelled,
    SessionBusy,
    Other(String),
}

struct SubmitContext<'a> {
    ctl: &'a Controller,
    kept_flag: &'a Arc<AtomicBool>,
    valid_images: &'a [(&'a [u8], Value)],
    consumed_fresh: bool,
    consumed_mcp_refresh: Option<String>,
}

fn submit_interactive(
    agent: &mut Agent,
    text: &str,
    ctx: SubmitContext<'_>,
) -> std::result::Result<(String, String), SubmitError> {
    let SubmitContext {
        ctl,
        kept_flag,
        valid_images,
        consumed_fresh,
        consumed_mcp_refresh,
    } = ctx;
    if agent.lock_session().is_err() {
        return Err(SubmitError::SessionBusy);
    }
    let outcome: std::result::Result<(String, String), RuntimeError> =
        (|| -> std::result::Result<(String, String), RuntimeError> {
            agent.sync();
            if agent.is_cancelled() {
                return Err(RuntimeError::Cancelled);
            }
            agent.load_transcript_if_edited("between turns");
            agent.flush_notes();
            let mut stored_count = 0usize;
            for (data, _) in valid_images {
                if timeline::store_image(&ctl.dir, data).is_ok() {
                    stored_count += 1;
                }
            }
            let mut content = vec![json!({"type": "input_text", "text": text})];
            content.extend(valid_images.iter().map(|(_, part)| part.clone()));
            let message = agent.provider.user(content);
            agent.items.push(message);
            agent.journal(
                "user",
                Map::from_iter([
                    ("text".to_string(), json!(text)),
                    ("images".to_string(), json!(stored_count)),
                ]),
            );
            agent.meta.insert("status".into(), json!("running"));
            agent.save_transcript(true)?;
            // Only clear fresh / mcp_refresh after the user message is durably persisted.
            if consumed_fresh || consumed_mcp_refresh.is_some() {
                let mut guard = ctl.lock_ctl();
                if consumed_fresh {
                    guard.fresh = false;
                }
                if let Some(ref used_refresh) = consumed_mcp_refresh {
                    if guard.mcp_refresh.as_deref() == Some(used_refresh.as_str()) {
                        guard.mcp_refresh = None;
                    }
                }
            }
            ctl.sync_mirrors_from_agent(agent);
            agent.run_turn(true)
        })();
    match outcome {
        Ok((status, summary)) => {
            let idle = matches!(status.as_str(), "replied" | "done");
            agent
                .meta
                .insert("status".into(), json!(if idle { "idle" } else { status.as_str() }));
            agent
                .meta
                .insert("finish_summary".into(), if idle { Value::Null } else { json!(summary) });
            if status == "error" {
                agent.journal(
                    "turn_end",
                    Map::from_iter([
                        ("status".to_string(), json!(status)),
                        ("summary".to_string(), json!(summary.clone())),
                    ]),
                );
            }
            let _ = agent.save_meta();
            agent.unlock_session();
            Ok((status, summary))
        }
        Err(RuntimeError::Cancelled) => {
            let (said, said_at) = {
                let guard = ctl.lock_ctl();
                (guard.said.clone(), guard.said_at)
            };
            let cut = if agent.items.len() == said_at {
                said.trim().to_string()
            } else {
                String::new()
            };
            let mut kept = false;
            if !cut.is_empty() {
                if let Some(item) = said_item(agent.provider.name(), &cut) {
                    agent.journal("assistant", Map::from_iter([("text".to_string(), json!(cut))]));
                    let _ = agent.interrupted();
                    agent.items.push(item);
                    let _ = agent.save_transcript(true);
                    let _ = agent.save_meta();
                    kept = true;
                } else {
                    let _ = agent.interrupted();
                }
            } else {
                let _ = agent.interrupted();
            }
            kept_flag.store(kept, Ordering::SeqCst);
            agent.unlock_session();
            Err(SubmitError::Cancelled)
        }
        Err(RuntimeError::SessionBusy) => {
            agent.unlock_session();
            Err(SubmitError::SessionBusy)
        }
        Err(err) => {
            let summary = err.to_string();
            agent.meta.insert("status".into(), json!("error"));
            agent.meta.insert("finish_summary".into(), json!(summary.clone()));
            agent.journal(
                "turn_end",
                Map::from_iter([
                    ("status".to_string(), json!("error")),
                    ("summary".to_string(), json!(summary.clone())),
                ]),
            );
            let _ = agent.save_meta();
            agent.unlock_session();
            Err(SubmitError::Other(summary))
        }
    }
}

fn decode_utf8_streaming(carry: &mut Vec<u8>, chunk: &[u8]) -> String {
    carry.extend_from_slice(chunk);
    let mut out = String::new();
    loop {
        match std::str::from_utf8(carry) {
            Ok(valid) => {
                out.push_str(valid);
                carry.clear();
                break;
            }
            Err(err) => {
                let valid_up_to = err.valid_up_to();
                if valid_up_to > 0 {
                    out.push_str(std::str::from_utf8(&carry[..valid_up_to]).unwrap_or(""));
                }
                match err.error_len() {
                    None => {
                        carry.drain(..valid_up_to);
                        break;
                    }
                    Some(invalid_len) => {
                        out.push('\u{FFFD}');
                        carry.drain(..valid_up_to + invalid_len);
                    }
                }
            }
        }
    }
    out
}

fn ls_names(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn auto_title(dir: &Path, stop: &Arc<AtomicBool>) -> Option<String> {
    if stop.load(Ordering::SeqCst) {
        return None;
    }
    if let Ok(text) = std::fs::read_to_string(dir.join("session.json")) {
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&text) {
            if obj
                .get("title")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
                .is_some()
            {
                return None;
            }
        }
    }
    let entries = timeline::timeline(dir);
    let asked = entries
        .iter()
        .find(|e| {
            e.get("kind").and_then(Value::as_str) == Some("user")
                && !e.get("queued").map(|q| q.is_truthy()).unwrap_or(false)
        })
        .and_then(|e| e.get("text").and_then(Value::as_str))
        .unwrap_or("")
        .trim()
        .to_string();
    let said = entries
        .iter()
        .find(|e| e.get("kind").and_then(Value::as_str) == Some("assistant"))
        .and_then(|e| e.get("text").and_then(Value::as_str))
        .unwrap_or("")
        .trim()
        .to_string();
    if asked.is_empty() {
        return None;
    }
    let cfg_text = std::fs::read_to_string(dir.join("config.json")).ok()?;
    let mut cfg: Map<String, Value> = serde_json::from_str(&cfg_text).ok()?;
    let td = util::TempDirGuard::create("drakon-title").ok()?;
    let root = td.path().join("title");
    util::create_private_dir(&root).ok()?;
    let outcome = (|| -> std::result::Result<(usize, String), ()> {
        if stop.load(Ordering::SeqCst) {
            return Err(());
        }
        cfg.insert("workdir".into(), json!(td.path().to_string_lossy()));
        cfg.insert("reasoning_effort".into(), json!("low"));
        cfg.insert("max_turns".into(), json!(1));
        cfg.insert("status_line".into(), json!(false));
        cfg.insert("progress_updates".into(), json!(false));
        std::fs::write(
            root.join("config.json"),
            serde_json::to_string(&Value::Object(cfg.clone())).map_err(|_| ())?,
        )
        .map_err(|_| ())?;
        std::fs::write(root.join("prompt.md"), session::TITLE_PROMPT).map_err(|_| ())?;
        let mut agent = Agent::new(&root).map_err(|_| ())?;
        agent.log_to_stderr = false;
        agent.start().map_err(|_| ())?;
        let text = format!(
            "The person wrote:\n{}{}",
            take_chars(&asked, 2000),
            if said.is_empty() {
                String::new()
            } else {
                format!("\n\nThe reply began:\n{}", take_chars(&said, 1000))
            }
        );
        agent.items = vec![agent.provider.user(vec![json!({"type": "input_text", "text": text})])];
        let done = Arc::new(AtomicBool::new(false));
        struct DoneGuard(Arc<AtomicBool>);
        impl Drop for DoneGuard {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let _done_guard = DoneGuard(done.clone());
        let cancel = agent.cancel_handle();
        let stop_for_task = stop.clone();
        let done_for_task = done.clone();
        let deadline = Instant::now() + Duration::from_secs(AUTO_TITLE_TIMEOUT_S);
        if let Ok(handle) = Agent::runtime_handle() {
            handle.spawn(async move {
                loop {
                    if done_for_task.load(Ordering::SeqCst) {
                        break;
                    }
                    if stop_for_task.load(Ordering::SeqCst) || Instant::now() >= deadline {
                        cancel();
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            });
        }
        if stop.load(Ordering::SeqCst) {
            return Err(());
        }
        let resp = agent.call_model().map_err(|_| ())?;
        let (_items, calls, reply) = agent.provider.digest(&resp, false);
        Ok((calls.len(), reply))
    })();
    drop(td);
    if stop.load(Ordering::SeqCst) {
        return None;
    }
    let (call_count, reply) = outcome.ok()?;
    if call_count > 0 {
        return None;
    }
    let title = session::clean_title(&reply);
    if title.is_empty() {
        return None;
    }
    // Re-check that a title was not set meanwhile.
    if let Ok(text) = std::fs::read_to_string(dir.join("session.json")) {
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&text) {
            if obj
                .get("title")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
                .is_some()
            {
                return None;
            }
        }
    }
    session::set_title(dir, &title).ok()?;
    Some(title)
}

#[cfg(test)]
mod tests {
    use super::*;
    use drakon_runtime::providers::{HTTPStatusError, HttpReply, HttpRequest, HttpTransport, ProviderError};
    use drakon_runtime::providers_responses::Responses;
    use serde_json::json;
    use std::future::Future;
    use std::pin::Pin;

    fn png() -> Vec<u8> {
        b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x02\x00\x00\x00\x90wS\xde".to_vec()
    }

    fn session_dir(base: &Path) -> PathBuf {
        let dir = base.join("session");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("config.json"),
            r#"{"model":"gpt-5.4","provider":"openai-responses","api_base":"http://127.0.0.1:9/v1","api_key_env":"OPENAI_API_KEY"}"#,
        )
        .unwrap();
        dir
    }

    #[test]
    fn clip_chars_fast_path_and_boundaries() {
        // Fast path: byte length <= limit returns verbatim without char iteration.
        assert_eq!(history::clip_chars("hello", 10), "hello");
        assert_eq!(history::clip_chars("hello", 5), "hello");
        // Multibyte UTF-8 where byte length > limit but char count <= limit.
        assert_eq!(history::clip_chars("αβγ", 3), "αβγ");
        // Multibyte UTF-8 truncation preserves valid char boundaries and odd-limit split.
        let s = "αβγδεζηθικ";
        let clipped = history::clip_chars(s, 5);
        assert!(clipped.starts_with("αβ\n… 5 characters …\n"));
        assert!(clipped.ends_with("θικ"));
        // ASCII long string.
        let long = "a".repeat(30) + &"b".repeat(30);
        let clipped = history::clip_chars(&long, 10);
        assert!(clipped.starts_with("aaaaa\n… 50 characters …\nbbbbb"));
    }

    #[test]
    fn history_and_edit_event_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = session_dir(tmp.path());
        std::fs::create_dir_all(dir.join("log")).unwrap();
        std::fs::create_dir_all(dir.join("log/outputs")).unwrap();
        let out_file = dir.join("log/outputs/cmd1.txt");
        std::fs::write(&out_file, "$ echo hi\nhi\n").unwrap();
        let out_path = out_file.to_string_lossy().to_string();
        let lines = [
            json!({"kind":"user","text":"hello","images":0,"ts":1.0}),
            json!({"kind":"reasoning","text":"hmm","ts":1.1}),
            json!({"kind":"tool_call","tool":"bash","args":"{\"command\":\"echo hi\"}","ts":1.15}),
            json!({"kind":"tool_result","tool":"bash","exit_code":0,"duration_s":0.2,"output":out_path,"ts":1.2}),
            json!({"kind":"assistant","text":"world","ts":1.3}),
        ];
        let body = lines
            .iter()
            .map(|v| serde_json::to_string(v).unwrap())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        std::fs::write(dir.join("log/journal.jsonl"), body).unwrap();
        let events = history(&dir);
        assert_eq!(events.len(), 4);
        assert_eq!(events[0]["type"], "user");
        assert_eq!(events[1]["type"], "thought");
        assert_eq!(events[2]["type"], "tool");
        assert_eq!(events[2]["name"], "bash");
        assert_eq!(events[2]["output"], "hi");
        assert_eq!(events[3]["type"], "assistant");

        let edit = edit_event(
            &Map::from_iter([
                ("tokens_before".into(), json!(1000)),
                ("tokens_after_est".into(), json!(400)),
            ]),
            true,
        );
        assert_eq!(edit["type"], "context_edit");
        assert_eq!(edit["you"], true);
    }

    #[test]
    fn history_bash_output_rejects_escape_outside_session_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = session_dir(tmp.path());
        std::fs::create_dir_all(dir.join("log")).unwrap();
        let secret = tmp.path().join("outside.txt");
        std::fs::write(&secret, "$ cat secret\nTOP_SECRET\n").unwrap();
        let lines = [
            json!({"kind": "tool_call", "tool": "bash", "args": "{\"command\":\"cat secret\"}", "ts": 0.9}),
            json!({"kind": "tool_result", "tool": "bash", "exit_code": 0, "duration_s": 0.1, "output": secret.to_string_lossy(), "ts": 1.0}),
        ];
        let body = lines
            .iter()
            .map(|v| serde_json::to_string(v).unwrap())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        std::fs::write(dir.join("log/journal.jsonl"), body).unwrap();
        let events = history(&dir);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["type"], "tool");
        assert_eq!(events[0]["output"], "");
    }

    #[test]
    fn history_handles_identical_timestamps_rewinds_and_short_stored_images() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = session_dir(tmp.path());
        std::fs::create_dir_all(dir.join("log")).unwrap();
        let p1 = timeline::store_image(&dir, &png()).unwrap();
        let p2 = timeline::store_image(&dir, &png()).unwrap();
        let p3 = timeline::store_image(&dir, &png()).unwrap();
        let n1 = p1.file_name().unwrap().to_string_lossy().into_owned();
        let n3 = p3.file_name().unwrap().to_string_lossy().into_owned();
        let _ = p2;
        let records = [
            json!({"kind": "user", "text": "first", "images": 1, "ts": 100.0}),
            json!({"kind": "user", "text": "rewound", "images": 1, "ts": 100.0}),
            json!({"kind": "rewind", "users": 1, "ts": 100.0}),
            json!({"kind": "user", "text": "second", "images": 1, "ts": 100.0}),
            json!({"kind": "user", "text": "third-missing", "images": 1, "ts": 100.0}),
        ];
        let body = records
            .iter()
            .map(|v| serde_json::to_string(v).unwrap())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        std::fs::write(dir.join("log/journal.jsonl"), body).unwrap();
        let events = history(&dir);
        let users: Vec<&Value> = events.iter().filter(|e| e["type"] == "user").collect();
        assert_eq!(users.len(), 3);
        assert_eq!(users[0]["pictures"], json!([n1]));
        assert_eq!(users[1]["pictures"], json!([n3]));
        assert_eq!(users[2]["pictures"], json!([]));
    }

    #[test]
    fn send_rejects_empty_and_unknown_mode() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = session_dir(tmp.path());
        let work = tmp.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let ctl = Controller::new(dir, work).unwrap();
        assert!(ctl.send("  ".into(), Vec::new(), "steer").is_err());
        assert!(ctl.send("hi".into(), Vec::new(), "bogus").is_err());
        assert!(ctl.send("hi".into(), Vec::new(), "queue").is_err());
        ctl.shutdown();
    }

    #[test]
    fn image_file_rejects_tmp_escapes_symlinks_and_oversized() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = session_dir(tmp.path());
        let work = tmp.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let inside = work.join("in.png");
        std::fs::write(&inside, png()).unwrap();
        let stored = timeline::store_image(&dir, &png()).unwrap();
        let not_img = work.join("note.txt");
        std::fs::write(&not_img, b"hello").unwrap();

        // A valid PNG sitting in the world-shared temp directory outside `dir` and `work`.
        let tmp_sibling = tempfile::NamedTempFile::new_in(std::env::temp_dir()).unwrap();
        std::fs::write(tmp_sibling.path(), png()).unwrap();

        let ctl = Controller::new(dir.clone(), work.clone()).unwrap();
        let (data, mime) = ctl.image_file(inside.to_str().unwrap()).unwrap();
        assert_eq!(data, png());
        assert_eq!(mime, "image/png");
        let (data2, mime2) = ctl.image_file(stored.to_str().unwrap()).unwrap();
        assert_eq!(data2, png());
        assert_eq!(mime2, "image/png");

        assert!(ctl.image_file(not_img.to_str().unwrap()).is_err());
        assert!(ctl.image_file("/etc/passwd").is_err());
        assert!(ctl.image_file("../../etc/passwd").is_err());
        assert!(
            ctl.image_file(tmp_sibling.path().to_str().unwrap()).is_err(),
            "files in /tmp outside session dir and workdir must be rejected"
        );

        #[cfg(unix)]
        {
            let link = work.join("link.png");
            std::os::unix::fs::symlink(tmp_sibling.path(), &link).unwrap();
            assert!(
                ctl.image_file(link.to_str().unwrap()).is_err(),
                "symlinks must be rejected by O_NOFOLLOW"
            );
        }

        // Oversized file (sparse file > IMAGE_FILE_MAX) must be rejected without OOM.
        let big = work.join("huge.png");
        {
            let mut f = std::fs::File::create(&big).unwrap();
            use std::io::Write;
            f.write_all(&png()).unwrap();
            f.set_len(IMAGE_FILE_MAX + 16).unwrap();
        }
        assert!(
            ctl.image_file(big.to_str().unwrap()).is_err(),
            "files exceeding IMAGE_FILE_MAX must be rejected"
        );
        ctl.shutdown();
    }

    #[test]
    fn configure_validates_and_defers_while_busy() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = session_dir(tmp.path());
        let work = tmp.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let ctl = Controller::new(dir, work).unwrap();
        assert!(ctl.configure("next_question", json!("yes")).is_err());
        assert!(ctl.configure("bogus", json!("x")).is_err());
        ctl.lock_ctl().busy = true;
        ctl.configure("next_question", json!(true)).unwrap();
        assert_eq!(ctl.lock_ctl().pending.get("next_question"), Some(&json!(true)));
        ctl.lock_ctl().busy = false;
        let problem = ctl.apply_pending();
        assert!(problem.is_none(), "{problem:?}");
        assert_eq!(ctl.config().get("next_question"), Some(&json!(true)));
        ctl.shutdown();
    }

    #[test]
    fn controller_new_returns_error_instead_of_panicking_on_unwritable_session_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let blocker = tmp.path().join("not-a-dir");
        std::fs::write(&blocker, b"file").unwrap();
        let work = tmp.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let err = Controller::new(blocker, work);
        assert!(
            err.is_err(),
            "Controller::new should return Err when session_dir is a file"
        );
    }

    #[test]
    fn said_item_supports_openai_chat() {
        let item = said_item("openai-chat", "hello").expect("openai-chat said_item");
        assert_eq!(item["role"], "assistant");
        assert_eq!(item["content"], "hello");
    }

    #[test]
    fn decode_utf8_streaming_carries_split_multibyte_sequences() {
        let mut carry = Vec::new();
        let bytes = "hello 🎉 world".as_bytes();
        let emoji_start = "hello ".len();
        let first = decode_utf8_streaming(&mut carry, &bytes[..emoji_start + 2]);
        assert_eq!(first, "hello ");
        assert_eq!(carry.len(), 2);
        let second = decode_utf8_streaming(&mut carry, &bytes[emoji_start + 2..]);
        assert_eq!(second, "🎉 world");
        assert!(carry.is_empty());
        let bad = decode_utf8_streaming(&mut carry, &[0xff, b'a']);
        assert_eq!(bad, "\u{FFFD}a");
        assert!(carry.is_empty());
    }

    #[test]
    fn temp_dir_guard_creates_private_0700_dir_and_cleans_on_drop() {
        let path = {
            let guard = util::TempDirGuard::create("drakon-test-priv").unwrap();
            let p = guard.path().to_path_buf();
            assert!(p.is_dir());
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o700, "temp dir should be private 0o700");
            }
            p
        };
        assert!(!path.exists(), "temp dir should be removed on drop");
    }

    #[test]
    fn follow_output_exits_on_controller_drop_and_caps_single_chunk_at_output_max() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = session_dir(tmp.path());
        let work = tmp.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(dir.join("log/outputs")).unwrap();

        let ctl = Controller::new(dir.clone(), work).unwrap();
        let mut rx = ctl.subscribe();

        // Start tail with a short poll interval.
        let handle = ctl
            .follow_output_with_interval(Duration::from_millis(10))
            .expect("tail thread spawned");

        // Write a file larger than 2 * OUTPUT_MAX to test the single-chunk OUTPUT_MAX cap.
        let payload = format!("$ bigcmd\n{}", "x".repeat(OUTPUT_MAX * 2 + 500));
        std::fs::write(dir.join("log/outputs/001.txt"), payload).unwrap();

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let ev = rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let ev = rx.recv().await.unwrap();
                    if ev["type"] == "tool_output" {
                        return ev;
                    }
                }
            })
            .await
            .expect("received tool_output event")
        });
        let delta = ev["delta"].as_str().unwrap();
        assert_eq!(
            delta.chars().count(),
            OUTPUT_MAX,
            "single tool_output event must never exceed OUTPUT_MAX"
        );
        handle.join().expect("tail thread exits once OUTPUT_MAX reached");

        // Now start a tail with no output file and drop Controller WITHOUT calling shutdown():
        // Drop + Weak upgrade check must terminate the OS thread promptly.
        let handle2 = ctl
            .follow_output_with_interval(Duration::from_millis(10))
            .expect("second tail thread spawned");
        drop(ctl);
        handle2
            .join()
            .expect("tail thread exits cleanly when Controller is dropped without shutdown()");
    }

    struct FailingTransport;

    impl HttpTransport for FailingTransport {
        fn post<'a>(
            &'a self,
            _req: HttpRequest<'a>,
        ) -> Pin<Box<dyn Future<Output = std::result::Result<HttpReply, ProviderError>> + Send + 'a>> {
            Box::pin(async {
                Err(ProviderError::Status(HTTPStatusError::new(
                    500,
                    r#"{"error":{"message":"simulated server boom","code":"internal_error"}}"#,
                    None,
                )))
            })
        }
    }

    #[test]
    fn submit_interactive_error_resets_status_persists_meta_and_journals_turn_end() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = session_dir(tmp.path());
        let work = tmp.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let ctl = Controller::new(dir.clone(), work).unwrap();
        // Make transcript.json a directory so `agent.save_transcript(true)` fails with an I/O error
        // right after `agent.meta["status"] = "running"` is set, exercising the `Err(err)` arm.
        let transcript_path = dir.join("transcript.json");
        let _ = std::fs::remove_file(&transcript_path);
        std::fs::create_dir_all(&transcript_path).unwrap();

        let mut agent = ctl.lock_agent();
        agent.cfg.insert("auth".into(), json!("none"));
        let kept = Arc::new(AtomicBool::new(false));
        let ctx = SubmitContext {
            ctl: &ctl,
            kept_flag: &kept,
            valid_images: &[],
            consumed_fresh: true,
            consumed_mcp_refresh: None,
        };
        let res = submit_interactive(&mut agent, "trigger io error", ctx);
        assert!(matches!(res, Err(SubmitError::Other(_))), "got {res:?}");
        assert_eq!(agent.meta.get("status"), Some(&json!("error")));
        assert!(agent
            .meta
            .get("finish_summary")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty()));
        drop(agent);

        // Persisted meta.json must reflect status = "error", not stale "running".
        let disk_meta: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join(".state/meta.json")).unwrap()).unwrap();
        assert_eq!(disk_meta["status"], "error");
        assert!(disk_meta["finish_summary"].as_str().is_some_and(|s| !s.is_empty()));

        // Journal must contain a "turn_end" entry with status = "error".
        let records = timeline::journal(&dir);
        let turn_end = records
            .iter()
            .find(|e| e.get("kind").and_then(Value::as_str) == Some("turn_end"))
            .expect("turn_end journaled on submit_interactive error");
        assert_eq!(turn_end.get("status"), Some(&json!("error")));
        assert!(!session::locked(&dir), "session lock must be released on error");
        ctl.shutdown();
    }

    #[test]
    fn invalid_image_bytes_are_filtered_before_store_image_preserving_history_alignment() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = session_dir(tmp.path());
        let work = tmp.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let ctl = Controller::new(dir.clone(), work).unwrap();

        let mut agent = ctl.lock_agent();
        agent.provider = Box::new(Responses {
            transport: Some(Arc::new(FailingTransport)),
            ws: None,
        });
        agent.cfg.insert("auth".into(), json!("none"));
        agent.cfg.insert("retries".into(), json!(0));

        // Turn 1: [valid_png, invalid_bytes, valid_png] -> only 2 stored images & journaled count 2.
        let raw_images = vec![
            ("good1.png".to_string(), png()),
            ("bad.bin".to_string(), b"not-an-image-at-all".to_vec()),
            ("good2.png".to_string(), png()),
        ];
        ctl.turn_with_agent(&mut agent, "first with mixed images", &raw_images);

        // Turn 2: [valid_png] -> 1 more stored image (total 3, zero .bin files).
        let raw_images_2 = vec![("good3.png".to_string(), png())];
        ctl.turn_with_agent(&mut agent, "second with one image", &raw_images_2);
        drop(agent);

        let stored = timeline::stored_images(&dir);
        assert_eq!(stored.len(), 3, "invalid bytes must never be written to images/");
        assert!(
            stored
                .iter()
                .all(|p| p.extension().and_then(|e| e.to_str()) == Some("png")),
            "only valid PNG files should exist: {stored:?}"
        );

        let hist = history(&dir);
        let users: Vec<&Value> = hist.iter().filter(|e| e["type"] == "user").collect();
        assert_eq!(users.len(), 2);
        assert_eq!(users[0]["images"], 2);
        assert_eq!(users[0]["pictures"].as_array().unwrap().len(), 2);
        assert_eq!(users[1]["images"], 1);
        assert_eq!(users[1]["pictures"].as_array().unwrap().len(), 1);
        assert_eq!(
            users[1]["pictures"][0],
            stored[2].file_name().unwrap().to_string_lossy().as_ref()
        );
        ctl.shutdown();
    }

    #[test]
    fn session_busy_and_pre_push_cancel_preserve_fresh_mcp_refresh_and_skip_phantom_messages() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = session_dir(tmp.path());
        let work = tmp.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let ctl = Controller::new(dir.clone(), work).unwrap();
        ctl.set_mcp_refresh(Some("<context>refreshed</context>".into()));

        // Case 1: another process holds the session lock -> SessionBusy.
        let mut holder = Agent::new(&dir).unwrap();
        holder.lock_session().unwrap();
        {
            let mut agent = ctl.lock_agent();
            let kept = Arc::new(AtomicBool::new(false));
            let ctx = SubmitContext {
                ctl: &ctl,
                kept_flag: &kept,
                valid_images: &[],
                consumed_fresh: true,
                consumed_mcp_refresh: Some("<context>refreshed</context>".into()),
            };
            let res = submit_interactive(&mut agent, "hello", ctx);
            assert!(matches!(res, Err(SubmitError::SessionBusy)));
        }
        assert!(ctl.is_fresh(), "fresh must stay true on SessionBusy");
        assert_eq!(
            ctl.lock_ctl().mcp_refresh.as_deref(),
            Some("<context>refreshed</context>")
        );
        holder.unlock_session();

        // Case 2: cancelled before the user message is pushed -> Cancelled.
        {
            let mut agent = ctl.lock_agent();
            agent.cancel();
            let kept = Arc::new(AtomicBool::new(false));
            let ctx = SubmitContext {
                ctl: &ctl,
                kept_flag: &kept,
                valid_images: &[],
                consumed_fresh: true,
                consumed_mcp_refresh: Some("<context>refreshed</context>".into()),
            };
            let res = submit_interactive(&mut agent, "cancelled-early", ctx);
            assert!(matches!(res, Err(SubmitError::Cancelled)));
            assert!(agent.items.is_empty());
        }
        assert!(ctl.is_fresh(), "fresh must stay true on pre-push cancel");
        assert_eq!(
            ctl.lock_ctl().mcp_refresh.as_deref(),
            Some("<context>refreshed</context>")
        );
        ctl.shutdown();
    }

    #[test]
    fn apply_pending_continues_independent_keys_and_skips_unsupported_reasoning_effort() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = session_dir(tmp.path());
        let work = tmp.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let ctl = Controller::new(dir, work).unwrap();
        {
            let mut guard = ctl.lock_ctl();
            guard.pending.insert("model".into(), json!("gpt-5.4"));
            guard.pending.insert("reasoning_effort".into(), json!("bogus-level"));
            guard.pending.insert("progress_updates".into(), json!(true));
        }
        let problem = ctl.apply_pending();
        assert!(problem.is_none(), "fit_effort maps unknown effort cleanly: {problem:?}");
        assert_eq!(ctl.config().get("progress_updates"), Some(&json!(true)));
        ctl.shutdown();
    }

    #[test]
    fn concurrent_configure_model_and_reasoning_effort_keeps_config_valid() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = session_dir(tmp.path());
        let work = tmp.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let ctl = Controller::new(dir, work).unwrap();
        ctl.keep_choices_here();

        // Race `configure("model", "o3-mini")` (efforts: low/medium/high) against
        // `configure("reasoning_effort", "none")` (valid on gpt-5.4, invalid on o3-mini)
        // and `configure("model", "gpt-5.4")` across multiple iterations.
        for _ in 0..16 {
            ctl.configure("model", json!("gpt-5.4")).unwrap();
            let c1 = ctl.clone();
            let c2 = ctl.clone();
            let t1 = std::thread::spawn(move || c1.configure("model", json!("o3-mini")));
            let t2 = std::thread::spawn(move || c2.configure("reasoning_effort", json!("none")));
            let r1 = t1.join().unwrap();
            let r2 = t2.join().unwrap();
            assert!(r1.is_ok(), "model switch must succeed: {r1:?}");
            // Whatever order they executed in, the resulting config must be consistent:
            // the persisted reasoning_effort MUST be supported by the persisted model.
            let cfg = ctl.config();
            let model = cfg.get("model").and_then(Value::as_str).unwrap_or("");
            let effort = cfg.get("reasoning_effort").and_then(Value::as_str).unwrap_or("");
            let offered = session::model_efforts_for(&cfg, Some(model)).unwrap_or_default();
            if !effort.is_empty() && !offered.is_empty() {
                assert!(
                    offered.iter().any(|e| e == effort),
                    "inconsistent config: model={model} effort={effort} offered={offered:?} (r2={r2:?})"
                );
            }
        }
        ctl.shutdown();
    }

    #[test]
    fn interrupt_clears_stale_retry_state() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = session_dir(tmp.path());
        let work = tmp.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let ctl = Controller::new(dir, work).unwrap();

        ctl.emit(json!({"type": "retry", "attempt": 1}));
        assert!(ctl.lock_ctl().retry_active);
        ctl.emit(json!({"type": "turn_end", "status": "interrupted", "summary": ""}));
        assert!(!ctl.lock_ctl().retry_active, "turn_end must clear retry_active");

        ctl.emit(json!({"type": "retry", "attempt": 2}));
        assert!(ctl.lock_ctl().retry_active);
        ctl.emit(json!({"type": "interrupt"}));
        assert!(!ctl.lock_ctl().retry_active, "interrupt event must clear retry_active");
        ctl.shutdown();
    }
}
