//! Interactive TUI bridge: implements `drakon_tui::ui::TuiBackend` over `drakon_runtime::agent::Agent`
//! and runs the Ratatui interactive loop.

/// The names of Drakon's own interactive commands (taken by `usercommands::expand`).
pub fn interactive_command_names() -> Vec<String> {
    #[cfg(feature = "tui")]
    {
        drakon_tui::ui::command_names()
            .into_iter()
            .map(str::to_string)
            .collect()
    }
    #[cfg(not(feature = "tui"))]
    {
        [
            "/diff",
            "/undo",
            "/copy",
            "/fork",
            "/context",
            "/thinking",
            "/new",
            "/resume",
            "/rename",
            "/status",
            "/quit",
            "/model",
            "/effort",
            "/usage",
            "/login",
            "/logout",
            "/mcp",
            "/skills",
            "/footer",
            "/stats",
            "/theme",
            "/vim",
            "/mouse",
            "/help",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect()
    }
}

#[cfg(feature = "tui")]
pub mod interactive {
    use std::collections::VecDeque;
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use drakon_core::hooks;
    use drakon_core::inputs::{FileIndex, ProjectHistory};
    use drakon_core::session;
    use drakon_core::session::CreateOptions;
    use drakon_core::snapshots::Snapshots;
    use drakon_runtime::agent::{Agent, InboxHandle, LiveSnapshot};
    use drakon_runtime::RuntimeEvent;
    use drakon_tui::composer;
    use drakon_tui::input::{Event, MouseButton, MouseEventKind, TerminalInput};
    use drakon_tui::stats::{FooterStyle, Receipt, TurnStats, Usage};
    use drakon_tui::style;
    use drakon_tui::tui::{self as tui_mod, Key, Row, SelectModal, TextModal};
    use drakon_tui::ui::{
        self as tui_ui, Action, BackendFuture, InteractiveApp, Picker, ScreenMode, SentLine, SlashOutcome,
        TerminalSession, TuiBackend,
    };
    use drakon_tui::Result;
    use drakon_tui::Theme;
    use serde_json::{json, Map, Value};

    use crate::args::Cli;
    use crate::connect::{
        self,
        flow::{self, Connecting, Next},
        picker::{Listing, Pick},
    };
    use crate::{keys, status};

    /// Events delivered from the turn worker/observer to the interactive loop.
    #[derive(Clone, Debug)]
    pub enum UiEvent {
        Runtime(RuntimeEvent, Instant),
        TurnStarted(Usage, Instant),
        Workspace(PathBuf, Option<drakon_core::gitflow::RepoBrief>),
        TurnFinished {
            status: String,
            summary: String,
            receipt: Receipt,
        },
        Notice(String),
        /// More of what `/usage` shows.
        Usage(Vec<drakon_core::limits::Row>),
        ShellFinished {
            command: String,
            share: bool,
            rc: i32,
            output: String,
        },
        Files(String, Vec<String>),
        /// A provider answered for its models, or did not.
        Models,
        /// Whether what is being connected works (of the attempt with this number, as the next two).
        Checked(
            u64,
            Box<Connecting>,
            std::result::Result<(Map<String, Value>, Vec<String>), connect::Trouble>,
        ),
        /// Where to sign in.
        SignInLink(u64, String),
        /// Signed in to ChatGPT as someone, or why not.
        SignedIn(u64, std::result::Result<String, String>),
        /// The user's status-line command printed a new line (or none).
        StatusLine,
    }

    /// A check or a sign-in under way, which the person can stop.
    struct Attempt {
        number: u64,
        link: String,
        stop: Arc<tokio::sync::Notify>,
        stopped: Arc<AtomicBool>,
    }

    /// Snapshot of footer and config data kept separate from the Agent lock so drawing and read-only commands never
    /// wait on a model call.
    #[derive(Clone, Default)]
    struct ViewState {
        model: String,
        context_level: Option<f64>,
        connection: String,
        cfg: Map<String, Value>,
        meta: Map<String, Value>,
    }

    #[cfg(test)]
    type TestTurnHook = Arc<dyn Fn(&str) -> (String, String) + Send + Sync>;

    /// A message waiting for its turn, with whether the interface already drew it and the raw input it came from.
    #[derive(Clone, Debug)]
    struct PendingTurn {
        text: String,
        images: Vec<Value>,
        /// The interface already showed this message; a queued turn is announced by the worker when it starts.
        announced: bool,
        /// The text the interface queued (before expansion), for ↑ to take back.
        display: Option<String>,
    }

    #[derive(Default)]
    struct TurnQueueState {
        running: bool,
        queued: VecDeque<PendingTurn>,
        inbox: Option<InboxHandle>,
        // Display tokens are not necessarily the (expanded) text in the inbox.
        steering: Vec<(String, String)>,
        stopping: bool,
    }

    /// FIFO queue and running flag under one mutex: a turn pushed while the worker drains either runs in that worker
    /// or starts a new one, so it is never stranded.
    #[derive(Default)]
    struct TurnQueue {
        state: Mutex<TurnQueueState>,
    }

    impl TurnQueue {
        /// Queue `turn`; returns true when the caller must start the worker (none was running).
        fn push(&self, turn: PendingTurn) -> bool {
            let mut state = self.state.lock().unwrap();
            if state.running && !state.stopping {
                if let Some(inbox) = state.inbox.clone() {
                    let display = turn.display.unwrap_or_else(|| turn.text.clone());
                    inbox.queue_message(&turn.text, Some(turn.images));
                    state.steering.push((turn.text, display));
                    return false;
                }
            }
            state.queued.push_back(turn);
            if state.running {
                false
            } else {
                state.running = true;
                true
            }
        }

        /// The next turn for the running worker, or None once the queue is empty and the worker is marked idle.
        fn next(&self) -> Option<PendingTurn> {
            let mut state = self.state.lock().unwrap();
            if let Some(turn) = state.queued.pop_front() {
                state.stopping = false;
                return Some(turn);
            }
            // A steer arriving after the last model call is the next user
            // turn. Check under the admission lock so shutdown cannot strand it.
            if let Some((text, images)) = state.inbox.as_ref().and_then(|i| i.take(Some(1)).pop()) {
                return Some(PendingTurn {
                    text,
                    images,
                    announced: false,
                    display: None,
                });
            }
            state.steering.clear();
            state.stopping = false;
            state.running = false;
            None
        }

        fn is_running(&self) -> bool {
            self.state.lock().unwrap().running
        }

        /// Take back the newest waiting message matching `text`; false when it already started or is not there.
        fn take_back(&self, text: &str) -> bool {
            let mut state = self.state.lock().unwrap();
            if let Some(index) = state
                .queued
                .iter()
                .rposition(|turn| turn.text == text || turn.display.as_deref() == Some(text))
            {
                state.queued.remove(index);
                return true;
            }
            let Some(index) = state.steering.iter().rposition(|(_, display)| display == text) else {
                return false;
            };
            if state
                .inbox
                .as_ref()
                .is_some_and(|i| i.unqueue(&state.steering[index].0))
            {
                state.steering.remove(index);
                return true;
            }
            false
        }
    }

    /// State shared between the UI loop and turn workers.
    struct Inner {
        cwd: PathBuf,
        session_dir: Mutex<PathBuf>,
        workdir: Mutex<PathBuf>,
        agent: Mutex<Agent>,
        snaps: Mutex<Snapshots>,
        messages: Mutex<Vec<Value>>,
        view: Mutex<ViewState>,
        queue: TurnQueue,
        ui_tx: tokio::sync::mpsc::UnboundedSender<UiEvent>,
        /// A cloneable handle that cancels the running turn.
        cancel: Mutex<Option<Box<dyn Fn() + Send>>>,
        live: Mutex<LiveSnapshot>,
        /// The providers being asked for their models, and those that could not say.
        listings: Mutex<std::collections::BTreeMap<String, Listing>>,
        /// The provider being connected, between two questions about it.
        connecting: Mutex<Option<Connecting>>,
        attempt: Mutex<Option<Attempt>>,
        attempts: std::sync::atomic::AtomicU64,
        /// The command running now, so Esc can stop it.
        shell_pid: Mutex<Option<u32>>,
        shell_cancel: AtomicBool,
        /// Test-only stand-in for `agent.submit` so queue and non-blocking behavior can be exercised offline.
        #[cfg(test)]
        test_turn_hook: Mutex<Option<TestTurnHook>>,
    }

    impl Inner {
        fn publish_agent(&self, agent: &Agent) {
            agent.refresh_live_cfg_meta();
            *self.live.lock().unwrap() = agent.live_snapshot();
            self.queue.state.lock().unwrap().inbox = Some(agent.inbox_handle());
            *self.cancel.lock().unwrap() = Some(Box::new(agent.cancel_handle()));
        }

        fn set_view_from_agent(&self, agent: &Agent) {
            self.publish_agent(agent);
            self.refresh_view();
        }

        fn refresh_view(&self) {
            let (cfg, meta, _) = self.live.lock().unwrap().brief();
            let model = status::footer_model(&cfg);
            let context_level = status::context_share(&cfg, &meta);
            // Resolving saved profiles reads settings; do it on a connection switch, never on a stream delta,
            // and never while holding self.view or self.agent locks.
            let connection_changed = {
                let view = self.view.lock().unwrap();
                [
                    "provider",
                    "api_base",
                    "connection_id",
                    "api_key_env",
                    "auth",
                    "gateway",
                ]
                .iter()
                .any(|&key| view.cfg.get(key) != cfg.get(key))
            };
            let new_connection = if connection_changed {
                let providers = connect::providers();
                let label = connect::current(&providers, &cfg)
                    .map(|p| p.name.clone())
                    .unwrap_or_else(|| connect::host(&cfg));
                Some(drakon_tui::footer::label(&label))
            } else {
                None
            };
            let mut view = self.view.lock().unwrap();
            let connection = new_connection.unwrap_or_else(|| std::mem::take(&mut view.connection));
            *view = ViewState {
                cfg,
                meta,
                model,
                context_level,
                connection,
            };
        }

        fn is_busy(&self) -> bool {
            self.queue.is_running()
        }

        fn emit(&self, event: UiEvent) {
            let _ = self.ui_tx.send(event);
        }

        fn save_messages(&self, items: Vec<Value>) {
            let dir = self.session_dir.lock().unwrap().clone();
            let _ = drakon_core::home::atomic_write_json(&dir.join("messages.json"), &Value::Array(items));
        }

        fn load_messages(&self, dir: &Path) -> Vec<Value> {
            std::fs::read_to_string(dir.join("messages.json"))
                .ok()
                .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                .and_then(|v| v.as_array().cloned())
                .unwrap_or_default()
        }
    }

    /// The interactive TUI backend backed by a real `Agent`.
    pub struct TuiAgentBackend {
        inner: Arc<Inner>,
        history: Mutex<ProjectHistory>,
    }

    impl TuiAgentBackend {
        fn open_session(
            ui_tx: tokio::sync::mpsc::UnboundedSender<UiEvent>,
            session_dir: &Path,
            cwd: &Path,
        ) -> std::result::Result<(Agent, PathBuf), String> {
            let saved_cfg: Map<String, Value> = std::fs::read_to_string(session_dir.join("config.json"))
                .ok()
                .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
            let workdir = saved_cfg
                .get("workdir")
                .and_then(Value::as_str)
                .map(PathBuf::from)
                .unwrap_or_else(|| cwd.to_path_buf());
            let mut agent = Agent::new(session_dir).map_err(|e| e.to_string())?;
            agent.log_to_stderr = false;
            agent.login_hint = "/login".into();
            agent.observer = Some(Arc::new(move |event: RuntimeEvent| {
                let _ = ui_tx.send(UiEvent::Runtime(event, Instant::now()));
            }));
            // Attach hooks.
            let sdir = session_dir.to_path_buf();
            let wdir = workdir.clone();
            agent.pre_bash_hook = Some(Arc::new(move |cmd: &str| hooks::pre_bash(&sdir, &wdir, cmd)));
            let sdir = session_dir.to_path_buf();
            let wdir = workdir.clone();
            agent.post_bash_hook = Some(Arc::new(move |cmd: &str, rc: i32, dur: f64| {
                hooks::post_bash(&sdir, &wdir, cmd, rc as i64, dur);
            }));
            agent.start().map_err(|e| e.to_string())?;
            drakon_core::prices::update_session(&mut agent, true);
            // Run session_start hook off the async worker when a Tokio runtime is active.
            let sdir = session_dir.to_path_buf();
            let wdir = workdir.clone();
            let home = drakon_core::home::drakon_home();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn_blocking(move || {
                    drakon_core::home::with_home_override(home, || {
                        hooks::on_session_start(&sdir, &wdir);
                    });
                });
            } else {
                hooks::on_session_start(&sdir, &wdir);
            }
            Ok((agent, workdir))
        }

        fn new(
            session_dir: &Path,
            cwd: &Path,
            ui_tx: tokio::sync::mpsc::UnboundedSender<UiEvent>,
        ) -> std::result::Result<Self, String> {
            let (agent, workdir) = Self::open_session(ui_tx.clone(), session_dir, cwd)?;
            let inner = Arc::new(Inner {
                cwd: cwd.to_path_buf(),
                session_dir: Mutex::new(session_dir.to_path_buf()),
                workdir: Mutex::new(workdir.clone()),
                agent: Mutex::new(agent),
                snaps: Mutex::new(Snapshots::new(session_dir, &workdir)),
                messages: Mutex::new(Vec::new()),
                view: Mutex::new(ViewState::default()),
                queue: TurnQueue::default(),
                ui_tx,
                cancel: Mutex::new(None),
                live: Mutex::default(),
                listings: Mutex::default(),
                connecting: Mutex::default(),
                attempt: Mutex::default(),
                attempts: Default::default(),
                shell_cancel: AtomicBool::new(false),
                shell_pid: Mutex::new(None),
                #[cfg(test)]
                test_turn_hook: Mutex::new(None),
            });
            {
                let agent = inner.agent.lock().unwrap();
                inner.publish_agent(&agent);
            }
            inner.refresh_view();
            *inner.messages.lock().unwrap() = inner.load_messages(session_dir);
            let history = ProjectHistory::new(drakon_core::home::drakon_home().join("history"), cwd);
            Ok(Self {
                inner,
                history: Mutex::new(history),
            })
        }

        fn switch_session_inner(inner: &Arc<Inner>, dir: &Path) -> std::result::Result<(), String> {
            if inner.is_busy() {
                return Err("Wait for the current turn to finish".into());
            }
            let (agent, workdir) = Self::open_session(inner.ui_tx.clone(), dir, &inner.cwd)?;
            *inner.session_dir.lock().unwrap() = dir.to_path_buf();
            *inner.workdir.lock().unwrap() = workdir.clone();
            *inner.snaps.lock().unwrap() = Snapshots::new(dir, &workdir);
            *inner.messages.lock().unwrap() = inner.load_messages(dir);
            inner.set_view_from_agent(&agent);
            *inner.agent.lock().unwrap() = agent;
            Ok(())
        }

        fn switch_session(&self, dir: &Path) -> std::result::Result<(), String> {
            Self::switch_session_inner(&self.inner, dir)
        }

        /// Start one turn on a worker thread (or queue it when a turn is already running) for a message the
        /// interface has already shown.
        fn start_turn(self: &Arc<Self>, message: String) {
            self.start_turn_with(message, Vec::new());
        }

        /// Start one turn with image parts attached (`input_image` parts for the message).
        fn start_turn_with(self: &Arc<Self>, message: String, images: Vec<Value>) {
            self.enqueue_and_spawn(PendingTurn {
                text: message,
                images,
                announced: true,
                display: None,
            });
        }

        /// Queue a message the interface has not shown yet (sent while a turn runs); the worker announces it when
        /// it starts. Never touches the agent lock, so sending while busy returns at once.
        fn queue_turn(self: &Arc<Self>, message: String, display: String) -> bool {
            self.enqueue_and_spawn(PendingTurn {
                text: message,
                images: Vec::new(),
                announced: false,
                display: Some(display),
            })
        }

        fn enqueue_and_spawn(self: &Arc<Self>, turn: PendingTurn) -> bool {
            if self.inner.queue.push(turn) {
                let backend = self.clone();
                tokio::task::spawn_blocking(move || backend.run_turns_blocking());
                true
            } else {
                false
            }
        }

        /// The session config as it is now (for the attachment budget and the providers' own settings).
        fn current_cfg(&self) -> Map<String, Value> {
            self.inner.view.lock().unwrap().cfg.clone()
        }

        fn run_turns_blocking(self: Arc<Self>) {
            while let Some(turn) = self.inner.queue.next() {
                if !turn.announced {
                    // Show the queued message as delivered.
                    let mut data = Map::new();
                    data.insert("text".into(), Value::from(turn.text.as_str()));
                    if !turn.images.is_empty() {
                        data.insert("images".into(), Value::from(turn.images.len() as i64));
                    }
                    self.inner
                        .emit(UiEvent::Runtime(RuntimeEvent::new("delivered", data), Instant::now()));
                }
                self.run_one_blocking_with(&turn.text, turn.images);
            }
        }

        /// Take back the newest waiting message matching `text`, if it has not started running.
        fn take_back(&self, text: &str) -> bool {
            self.inner.queue.take_back(text)
        }

        fn run_one_blocking_with(&self, text: &str, images: Vec<Value>) {
            let turn_started = drakon_core::inputs::now();
            let started = Instant::now();
            let session_dir = self.inner.session_dir.lock().unwrap().clone();
            let workdir = self.inner.workdir.lock().unwrap().clone();
            // Checkpoint files before the turn.
            let label: String = text.lines().next().unwrap_or("").chars().take(80).collect();
            let commit = {
                let mut snaps = self.inner.snaps.lock().unwrap();
                snaps.checkpoint(&label)
            };
            let items_at = self.inner.agent.lock().unwrap().items.len();
            {
                let mut messages = self.inner.messages.lock().unwrap();
                messages.push(json!({
                    "items": items_at,
                    "commit": commit,
                    "text": text.chars().take(4000).collect::<String>(),
                    "time": drakon_core::inputs::now(),
                }));
                let clone = messages.clone();
                drop(messages);
                self.inner.save_messages(clone);
            }
            let mut agent = self.inner.agent.lock().unwrap();
            let before = Usage::read(&agent.meta);
            self.inner.emit(UiEvent::TurnStarted(before, started));
            // A stop may already have arrived during the checkpoint.
            {
                let state = self.inner.queue.state.lock().unwrap();
                if !state.stopping {
                    agent.reset_cancel();
                }
            }
            let outcome = {
                #[cfg(test)]
                {
                    let hook = self.inner.test_turn_hook.lock().unwrap().clone();
                    if let Some(hook) = hook {
                        Ok(hook(text))
                    } else {
                        agent.submit(text, if images.is_empty() { None } else { Some(images) }, false)
                    }
                }
                #[cfg(not(test))]
                {
                    agent.submit(text, if images.is_empty() { None } else { Some(images) }, false)
                }
            };
            let (status, summary) = match outcome {
                Ok((s, sum)) => (s, sum),
                Err(drakon_runtime::RuntimeError::Cancelled) => {
                    ("interrupted".to_string(), "interrupted by the user".to_string())
                }
                Err(drakon_runtime::RuntimeError::NeedLogin(msg)) => ("error".to_string(), msg),
                Err(err) => ("error".to_string(), err.to_string()),
            };
            drakon_core::prices::update_session(&mut agent, false);
            // Nobody has to leave for the shell to sign in.
            let summary = summary.replace("run `drakon login`", "/login signs in again");
            self.inner.publish_agent(&agent);
            let mut receipt = Receipt::new(Usage::read(&agent.meta).since(before), started.elapsed().as_secs_f64());
            drop(agent);
            self.inner.refresh_view();
            if let Some(commit) = commit.as_deref() {
                let snaps = self.inner.snaps.lock().unwrap();
                if snaps.disabled.is_none() {
                    if let Ok(found) = snaps.diff(commit, None, 0, "", None) {
                        let to = found.get("to").and_then(Value::as_str).unwrap_or("");
                        let _ = snaps.finish(commit, to);
                        if let Some(files) = found.get("files").and_then(Value::as_array) {
                            receipt.changes(files);
                        }
                    }
                }
            }
            hooks::run_event(
                "post_turn",
                &Map::from_iter([
                    (
                        "session".to_string(),
                        Value::from(
                            session_dir
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_default(),
                        ),
                    ),
                    ("cwd".to_string(), Value::from(workdir.to_string_lossy().as_ref())),
                    ("status".to_string(), Value::from(status.as_str())),
                    ("summary".to_string(), Value::from(summary.as_str())),
                    (
                        "elapsed_s".to_string(),
                        Value::from((drakon_core::inputs::now() - turn_started).round() as i64),
                    ),
                ]),
                Some(&workdir),
                false,
            );
            self.inner.emit(UiEvent::TurnFinished {
                status,
                summary,
                receipt,
            });
        }

        fn stop_shell(&self) {
            self.inner.shell_cancel.store(true, Ordering::SeqCst);
            if let Some(pid) = *self.inner.shell_pid.lock().unwrap() {
                drakon_runtime::agent::kill_group(pid);
            }
        }

        fn session_dir(&self) -> PathBuf {
            self.inner.session_dir.lock().unwrap().clone()
        }

        /// The undo the person confirmed: put the files back as they were before the last message.
        async fn undo_confirmed(&self, yes: bool) -> Option<String> {
            if !yes || self.inner.is_busy() {
                return None;
            }
            let inner = self.inner.clone();
            crate::headless::run_blocking(move || {
                let mut snaps = inner.snaps.lock().unwrap();
                match snaps.undo(false) {
                    Ok(Some(undo)) => Some(format!(
                        "Restored files to before \"{}\" ({} file(s)).",
                        undo.entry.label,
                        undo.changes.len()
                    )),
                    Ok(None) => Some("Nothing to undo.".to_string()),
                    Err(err) => Some(format!("The files could not be restored: {err}")),
                }
            })
            .await
            .ok()
            .flatten()
        }
    }

    impl TuiBackend for TuiAgentBackend {
        fn model(&self) -> String {
            self.inner.view.lock().unwrap().model.clone()
        }

        fn context_level(&self) -> Option<f64> {
            self.inner.view.lock().unwrap().context_level
        }

        fn submit(&self, _message: String) -> BackendFuture<'_, Result<()>> {
            // Reached only if the app calls the trait directly; the interactive loop uses `start_turn`.
            Box::pin(async { Ok(()) })
        }

        fn interrupt(&self) -> BackendFuture<'_, Result<()>> {
            if self.inner.is_busy() {
                let mut state = self.inner.queue.state.lock().unwrap();
                state.stopping = true;
                if let Some(inbox) = &state.inbox {
                    inbox.drain();
                }
                state.steering.clear();
                state.queued.clear();
            }
            if let Some(cancel) = self.inner.cancel.lock().unwrap().as_ref() {
                cancel();
            }
            Box::pin(async { Ok(()) })
        }

        fn slash(&self, name: String, arg: String) -> BackendFuture<'_, Result<SlashOutcome>> {
            let outcome = self.handle_slash(&name, &arg);
            Box::pin(async move { Ok(outcome) })
        }

        fn rewind(&self) -> BackendFuture<'_, Result<Option<String>>> {
            let inner = self.inner.clone();
            Box::pin(async move {
                crate::headless::run_blocking(move || -> Result<Option<String>> {
                    let mut messages = inner.messages.lock().unwrap().clone();
                    let Some(last) = messages.pop() else {
                        return Ok(None);
                    };
                    let text = last
                        .get("text")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_default();
                    let commit = last.get("commit").and_then(Value::as_str).map(str::to_string);
                    let items_at = last.get("items").and_then(Value::as_u64).unwrap_or(0) as usize;
                    if let Some(commit) = &commit {
                        let mut snaps = inner.snaps.lock().unwrap();
                        if snaps.entries().iter().any(|e| &e.commit == commit) {
                            if let Err(err) = snaps.restore_to(commit, false) {
                                return Err(drakon_tui::TuiError::Core(drakon_core::CoreError::from(err)));
                            }
                        }
                    }
                    {
                        let mut agent = inner.agent.lock().unwrap();
                        if agent.items.len() > items_at {
                            agent.items.truncate(items_at);
                        }
                        agent.save_transcript(true)?;
                        agent.journal("rewind", Map::from_iter([("users".into(), json!(messages.len()))]));
                        inner.publish_agent(&agent);
                    }
                    inner.refresh_view();
                    {
                        let mut stored = inner.messages.lock().unwrap();
                        *stored = messages;
                        let clone = stored.clone();
                        drop(stored);
                        inner.save_messages(clone);
                    }
                    Ok(Some(text))
                })
                .await
                .map_err(|err| std::io::Error::other(format!("rewind failed: {err}")))?
            })
        }

        fn models(&self) -> BackendFuture<'_, Result<Vec<Row>>> {
            let current = self
                .current_cfg()
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let mut rows: Vec<Row> = Vec::new();
            let cache = session::models_cache();
            let mut names: Vec<String> = Vec::new();
            if !current.is_empty() {
                names.push(current.clone());
            }
            if let Some(models) = cache.get("models").and_then(Value::as_object) {
                for name in models.keys() {
                    if !names.contains(name) {
                        names.push(name.clone());
                    }
                }
            }
            for name in names {
                let detail = if name == current { "current" } else { "" };
                rows.push(Row::new(name, detail));
            }
            Box::pin(async move { Ok(rows) })
        }

        fn set_model(&self, model: String) -> BackendFuture<'_, Result<()>> {
            if let Some(mut agent) = self.try_agent() {
                let _ = self.apply_model(&mut agent, &model);
                self.inner.set_view_from_agent(&agent);
            }
            Box::pin(async { Ok(()) })
        }

        fn sessions(&self) -> BackendFuture<'_, Result<Vec<Row>>> {
            let cwd = self.inner.cwd.clone();
            let current = self.session_dir();
            Box::pin(async move {
                let rows = crate::headless::run_blocking(move || {
                    session::for_cwd(&cwd, false)
                        .into_iter()
                        .filter(|r| r.get("path").and_then(Value::as_str) != Some(current.to_string_lossy().as_ref()))
                        .map(|r| {
                            let title = r
                                .get("title")
                                .and_then(Value::as_str)
                                .filter(|t| !t.is_empty())
                                .unwrap_or("(untitled)")
                                .to_string();
                            let detail = r.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                            Row::new(title, detail)
                        })
                        .collect()
                })
                .await
                .map_err(|err| std::io::Error::other(format!("session scan failed: {err}")))?;
                Ok(rows)
            })
        }

        fn resume(&self, session_id: String) -> BackendFuture<'_, Result<()>> {
            let inner = self.inner.clone();
            Box::pin(async move {
                let result = crate::headless::run_blocking(move || {
                    session::find(&session_id)
                        .ok_or_else(|| "Session no longer available".to_owned())
                        .and_then(|dir| Self::switch_session_inner(&inner, &dir))
                })
                .await
                .map_err(|err| std::io::Error::other(format!("resume failed: {err}")))?;
                result.map_err(|msg| std::io::Error::other(msg).into())
            })
        }

        fn files(&self, prefix: String) -> BackendFuture<'_, Result<Vec<String>>> {
            let cwd = self.inner.cwd.clone();
            let mut index = FileIndex::new(cwd);
            let list = index.matches(&prefix, 30);
            Box::pin(async move { Ok(list) })
        }
    }

    fn busy_notice(name: &str) -> SlashOutcome {
        SlashOutcome::Said(format!(
            "{name} runs once the model is done; it is back in the input (esc stops the model)"
        ))
    }

    impl TuiAgentBackend {
        /// Lock the agent only if no turn holds it: slash commands must not freeze the interface.
        fn try_agent(&self) -> Option<std::sync::MutexGuard<'_, Agent>> {
            self.inner.agent.try_lock().ok()
        }

        /// `Interactive.set_session_config`: update the agent's live config and the session's `config.json`.
        fn set_session_config(&self, agent: &mut Agent, key: &str, value: Value) -> std::result::Result<(), String> {
            let path = self.session_dir().join("config.json");
            let text = std::fs::read_to_string(&path).map_err(|err| err.to_string())?;
            let mut cfg: Map<String, Value> = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v.as_object().cloned())
                .ok_or_else(|| format!("{} is not a JSON object", path.display()))?;
            agent.cfg.insert(key.to_string(), value.clone());
            cfg.insert(key.to_string(), value);
            drakon_core::home::atomic_write_json(&path, &Value::Object(cfg)).map_err(|err| err.to_string())
        }

        /// `Interactive.set_config`: the session's config and the default for new sessions.
        fn set_config(&self, agent: &mut Agent, key: &str, value: Value) -> std::result::Result<(), String> {
            self.set_session_config(agent, key, value.clone())?;
            let _ = session::save_session_setting(&agent.cfg, key, value);
            Ok(())
        }

        /// Apply `/model NAME`: gateway route and API switch when the model names another provider, the model's
        /// options and fitted effort, and the session's persisted config.
        fn apply_model(
            &self,
            agent: &mut Agent,
            model: &str,
        ) -> std::result::Result<Vec<(String, &'static str)>, String> {
            let mut lines: Vec<(String, &'static str)> = Vec::new();
            let gateway = agent
                .cfg
                .get("gateway")
                .and_then(Value::as_object)
                .filter(|gw| {
                    gw.get("api_base")
                        .and_then(Value::as_str)
                        .map(|base| !base.is_empty())
                        .unwrap_or(false)
                })
                .cloned();
            if let Some(gw) = gateway.as_ref() {
                let route = session::gateway_route(model, gw);
                let provider = route.get("provider").and_then(Value::as_str).unwrap_or("");
                if !provider.is_empty() && provider != agent.provider.name() {
                    let had_items = !agent.items.is_empty();
                    let mut settings = route.clone();
                    settings.remove("provider");
                    agent
                        .switch_api(model, provider, settings)
                        .map_err(|err| err.to_string())?;
                    for (key, value) in &route {
                        self.set_session_config(agent, key, value.clone())?;
                    }
                    if had_items {
                        let format = drakon_runtime::providers::FORMAT_NAMES
                            .iter()
                            .find(|(name, _)| *name == provider)
                            .map(|(_, label)| *label)
                            .unwrap_or(provider);
                        lines.push((
                            format!(
                                "Switched to the {format} API; the transcript was converted and earlier \
                                 reasoning left out."
                            ),
                            "dim",
                        ));
                    }
                }
            }
            let effort = agent.cfg.get("reasoning_effort").cloned();
            self.set_config(agent, "model", Value::from(model))?;
            if let Ok(changes) = session::model_changes(&agent.cfg, model) {
                for (key, value) in changes {
                    self.set_session_config(agent, &key, value)?;
                }
            }
            if let Some(window) = agent.cfg.get("context_window").cloned() {
                self.set_session_config(agent, "context_window", window)?;
            }
            let offered = session::model_efforts(&agent.cfg).unwrap_or_default();
            if agent.cfg.get("reasoning_effort") != effort.as_ref() && !offered.is_empty() {
                lines.push((
                    format!(
                        "Reasoning effort: {} → {} ({model} takes {})",
                        effort
                            .and_then(|value| value.as_str().map(str::to_string))
                            .unwrap_or_default(),
                        agent.cfg.get("reasoning_effort").and_then(Value::as_str).unwrap_or(""),
                        efforts_text(&offered)
                    ),
                    "dim",
                ));
            }
            lines.push((format!("Model: {model}"), "info"));
            Ok(lines)
        }

        /// Move the session to `model` of another provider: its settings, the transcript in its format, and the
        /// default for new sessions. Nothing changes when any of it fails.
        fn switch_provider(
            &self,
            agent: &mut Agent,
            id: &str,
            model: &str,
        ) -> std::result::Result<Vec<(String, &'static str)>, String> {
            let effort = agent.cfg.get("reasoning_effort").cloned();
            let talked = !agent.items.is_empty();
            connect::move_session(agent, &self.session_dir(), &self.inner.cwd, id, model)?;

            let name = connect::providers()
                .into_iter()
                .find(|p| p.id == id)
                .map(|p| p.name)
                .unwrap_or_default();
            let mut lines = vec![(format!("Model: {model} · {name}"), "info")];
            if talked {
                lines.push((
                    format!("Earlier messages in this conversation now go to {name} too."),
                    "dim",
                ));
            }
            let fitted = agent.cfg.get("reasoning_effort").cloned();
            if fitted != effort {
                let offered = session::model_efforts(&agent.cfg).unwrap_or_default();
                let shown = |value: &Option<Value>| {
                    effort_label(value.as_ref().and_then(Value::as_str).unwrap_or("none"), &offered)
                };
                lines.push((
                    format!("Reasoning effort: {} → {}", shown(&effort), shown(&fitted)),
                    "dim",
                ));
            }
            let request = drakon_core::connections::Mutation {
                operation: "activate".into(),
                id: Some(id.to_string()),
                model: Some(Value::from(model)),
                ..Default::default()
            };
            if let Err(err) = drakon_core::connections::mutate(&request) {
                lines.push((format!("New sessions keep the model they had: {err}"), "warn"));
            }
            Ok(lines)
        }

        /// The model list as it is known now.
        fn model_picker_with(&self, providers: &[connect::Provider]) -> Picker {
            let cfg = self.current_cfg();
            let listings = self.inner.listings.lock().unwrap();
            connect::picker::models(providers, &cfg, &listings)
        }

        fn model_picker(&self) -> Picker {
            let providers = connect::providers();
            self.model_picker_with(&providers)
        }

        /// Ask the providers for their models in the background: those whose list is old, or with `all` every one.
        /// Returns the scanned providers if at least one entered `Listing::Loading`, avoiding redundant redraws.
        fn refresh_models(&self, all: bool) -> Option<Vec<connect::Provider>> {
            const FRESH_S: f64 = 600.0;
            let providers = connect::providers();
            let mut started = false;
            for p in &providers {
                if p.pinned || p.problem.is_some() {
                    continue;
                }
                {
                    let mut listings = self.inner.listings.lock().unwrap();
                    let fresh = p.listed_at.is_some_and(|at| session::epoch_secs() - at < FRESH_S);
                    match listings.get(&p.id) {
                        Some(Listing::Loading) => continue,
                        None if fresh && !all => continue,
                        _ => {}
                    }
                    listings.insert(p.id.clone(), Listing::Loading);
                    started = true;
                }
                let inner = self.inner.clone();
                let id = p.id.clone();
                tokio::spawn(async move {
                    let found = match drakon_core::connections::picker_config(Some(&id), &inner.cwd) {
                        Ok(cfg) => connect::discover(&cfg, None).await,
                        Err(_) => Err(connect::Trouble::Offline),
                    };
                    {
                        let mut listings = inner.listings.lock().unwrap();
                        match found {
                            Ok(models) => {
                                let _ = connect::remember_models(&id, &models);
                                listings.remove(&id);
                            }
                            Err(trouble) => {
                                listings.insert(id, Listing::Failed(trouble));
                            }
                        }
                    }
                    inner.emit(UiEvent::Models);
                });
            }
            started.then_some(providers)
        }

        /// Update the session with its model's context window and price after new ones were downloaded. Does nothing
        /// while a turn is running; the price is then updated when it ends.
        fn update_model_details(&self) {
            let Some(mut agent) = self.try_agent() else { return };
            drakon_core::prices::update_session(&mut agent, false);
            let model = agent.cfg.get("model").and_then(Value::as_str).unwrap_or("").to_string();
            let window = session::model_changes(&agent.cfg, &model)
                .ok()
                .and_then(|changes| changes.get("context_window").cloned())
                .filter(|window| !window.is_null() && agent.cfg.get("context_window") != Some(window));
            if let Some(window) = window {
                let _ = self.set_session_config(&mut agent, "context_window", window);
            }
            self.inner.publish_agent(&agent);
            drop(agent);
            self.inner.refresh_view();
        }

        /// Use `model`: of the provider with this ID, or of the session's own.
        fn use_model(&self, id: Option<&str>, model: &str) -> SlashOutcome {
            let Some(mut agent) = self.try_agent() else {
                return busy_notice("/model");
            };
            let providers = connect::providers();
            let own = connect::current(&providers, &agent.cfg).map(|p| p.id.as_str());
            let done = match id.filter(|id| Some(*id) != own) {
                Some(id) => self.switch_provider(&mut agent, id, model),
                None => self.apply_model(&mut agent, model),
            };
            self.inner.set_view_from_agent(&agent);
            match done {
                Ok(mut lines) if lines.len() == 1 => SlashOutcome::Said(lines.remove(0).0),
                Ok(lines) => SlashOutcome::Lines(lines),
                Err(err) => SlashOutcome::Said(format!("The model was not changed: {err}")),
            }
        }

        /// What was picked in the model list.
        fn pick_model(&self, value: &str) -> SlashOutcome {
            match Pick::from_value(value) {
                Some(Pick::Model(id, model)) => self.use_model(id.as_deref(), &model),
                Some(Pick::Reconnect(id)) => self.reconnect(&id),
                Some(Pick::Connect) => SlashOutcome::Pick(flow::offers("")),
                None => self.handle_slash("/model", value),
            }
        }

        // ---- connecting and disconnecting providers ------------------------------------------------------------- //

        fn begin_attempt(&self) -> (u64, Arc<tokio::sync::Notify>, Arc<AtomicBool>) {
            self.stop_attempt();
            let number = self.inner.attempts.fetch_add(1, Ordering::SeqCst) + 1;
            let (stop, stopped) = (Arc::new(tokio::sync::Notify::new()), Arc::new(AtomicBool::new(false)));
            *self.inner.attempt.lock().unwrap() = Some(Attempt {
                number,
                link: String::new(),
                stop: stop.clone(),
                stopped: stopped.clone(),
            });
            (number, stop, stopped)
        }

        fn stop_attempt(&self) {
            if let Some(attempt) = self.inner.attempt.lock().unwrap().take() {
                attempt.stopped.store(true, Ordering::SeqCst);
                attempt.stop.notify_one();
            }
        }

        /// Whether the attempt with this number is the one waited for; it is over once it has answered.
        fn end_attempt(&self, number: u64) -> bool {
            let mut attempt = self.inner.attempt.lock().unwrap();
            let waited_for = attempt.as_ref().is_some_and(|a| a.number == number);
            if waited_for {
                *attempt = None;
            }
            waited_for
        }

        /// Show what Drakon used lately, then each connected plan's limits as soon as it answers: they come from other
        /// programs, and a slow one must not hold up the rest.
        fn read_usage(&self) {
            let inner = self.inner.clone();
            tokio::task::spawn_blocking(move || {
                inner.emit(UiEvent::Usage(status::recent_rows()));
                let connected = connect::providers();
                let plans = [
                    connected
                        .iter()
                        .find(|p| connect::on_claude_plan(&p.config))
                        .map(|p| ("claude", p)),
                    connected
                        .iter()
                        .find(|p| connect::on_plan(&p.config))
                        .map(|p| ("chatgpt", p)),
                ];
                for (service, provider) in plans.into_iter().flatten() {
                    let (inner, name) = (inner.clone(), provider.name.clone());
                    tokio::task::spawn_blocking(move || {
                        if let Some(value) = drakon_core::limits::of(service, false) {
                            let now = drakon_core::home::epoch_secs();
                            let rows = drakon_core::limits::report(&name, &value, now);
                            inner.emit(UiEvent::Usage(status::aligned(rows)));
                        }
                    });
                }
            });
        }

        /// Connect the service with this ID (`/login ID`, or a row of the list).
        fn connect_to(&self, service: &str) -> SlashOutcome {
            match service {
                "chatgpt" => {
                    let store = drakon_runtime::auth::AuthStore::default();
                    if !store.has_login() {
                        return self.sign_in(false);
                    }
                    let who = keys::account_display(&store.active().map(Value::Object).unwrap_or_default());
                    let rows = vec![
                        Row::new(format!("Sign in again as {who}"), ""),
                        Row::new("Use another ChatGPT account", ""),
                    ];
                    SlashOutcome::Pick(
                        Picker::new("ChatGPT is connected", rows, "account")
                            .values(vec!["again".into(), "other".into()])
                            .unfiltered(),
                    )
                }
                _ => {
                    let google = session::service(service).is_some_and(|spec| spec.auth == Some("google"));
                    if let Some(problem) = google.then(drakon_core::connections::google_problem).flatten() {
                        return SlashOutcome::Said(format!(
                            "{problem}\nPut a ! in front to run it here: !gcloud auth application-default login. Then /login again."
                        ));
                    }
                    match Connecting::to(service) {
                        Ok(flow) => {
                            let next = flow.next();
                            self.proceed(flow, next)
                        }
                        Err(problem) => SlashOutcome::Said(problem),
                    }
                }
            }
        }

        /// New credentials for a provider that is connected.
        fn reconnect(&self, id: &str) -> SlashOutcome {
            let Some(provider) = connect::providers().into_iter().find(|p| p.id == id) else {
                return SlashOutcome::Said("That provider is not connected any more.".into());
            };
            if connect::on_plan(&provider.config) {
                return self.sign_in(false);
            }
            if connect::on_claude_plan(&provider.config) {
                return self.connect_to(connect::CLAUDE);
            }
            match Connecting::again(provider) {
                Ok(flow) => {
                    let next = flow.next();
                    self.proceed(flow, next)
                }
                Err(problem) => SlashOutcome::Said(problem),
            }
        }

        /// Do what connecting a provider needs next.
        fn proceed(&self, flow: Connecting, next: Next) -> SlashOutcome {
            match next {
                Next::Ask(modal) => {
                    *self.inner.connecting.lock().unwrap() = Some(flow);
                    SlashOutcome::Ask(modal)
                }
                Next::Warn => {
                    let clean = status::safe_service_address(flow.address());
                    let host = clean
                        .strip_prefix("http://")
                        .or_else(|| clean.strip_prefix("HTTP://"))
                        .unwrap_or(&clean)
                        .to_string();
                    *self.inner.connecting.lock().unwrap() = Some(flow);
                    SlashOutcome::Pick(
                        Picker::new(
                            "This address is not encrypted",
                            vec![Row::new("Go back", ""), Row::new("Connect anyway", "")],
                            "plain-http",
                        )
                        .values(vec!["no".into(), "yes".into()])
                        .subtitle(format!(
                            "{host} uses http://, so others on the same network could read your key and messages. Fine \
                             on a network you trust."
                        ))
                        .unfiltered(),
                    )
                }
                Next::Check => {
                    let title = format!("Checking {}…", flow.label());
                    let (number, stop, _) = self.begin_attempt();
                    let inner = self.inner.clone();
                    tokio::spawn(async move {
                        let found = tokio::select! {
                            found = flow.check() => found,
                            _ = stop.notified() => return,
                        };
                        inner.emit(UiEvent::Checked(number, Box::new(flow), found));
                    });
                    waiting(&title, "", false)
                }
                Next::Connected(id) => self.connected(&id, flow.label()),
                Next::Use { id, model } => self.use_model(Some(&id), &model),
            }
        }

        /// The answer to a question about the provider being connected; None gives it up.
        fn answer(&self, text: Option<String>) -> SlashOutcome {
            let Some((mut flow, text)) = self.inner.connecting.lock().unwrap().take().zip(text) else {
                return SlashOutcome::Said("Nothing was connected.".into());
            };
            match flow.answer(&text) {
                Some(next) => self.proceed(flow, next),
                None => SlashOutcome::Silent,
            }
        }

        fn checked(
            &self,
            mut flow: Connecting,
            found: std::result::Result<(Map<String, Value>, Vec<String>), connect::Trouble>,
        ) -> SlashOutcome {
            let next = match found {
                Ok((config, models)) => flow
                    .save(config, &models)
                    .map_err(|err| format!("It could not be saved: {err}")),
                Err(trouble) => flow.failed(&trouble),
            };
            match next {
                Ok(next) => self.proceed(flow, next),
                Err(said) => SlashOutcome::Said(said),
            }
        }

        /// What to open when nothing can be sent as this session is: its provider has no credentials here.
        fn unconnected(&self) -> Option<SlashOutcome> {
            let cfg = self.current_cfg();
            drakon_core::connected::credentials_problem(&cfg)?;
            let others = connect::providers().iter().any(|p| p.problem.is_none());
            Some(match (connect::on_plan(&cfg), others) {
                (true, _) => self.lost_sign_in(),
                (false, true) => SlashOutcome::Pick(self.model_picker().subtitle("Choose the model to start with")),
                (false, false) => SlashOutcome::Pick(flow::offers(
                    "Choose what Drakon should work with. /login opens this again",
                )),
            })
        }

        /// The provider in use does not accept the credentials it has: offer to renew them.
        fn lost_sign_in(&self) -> SlashOutcome {
            let cfg = self.current_cfg();
            let plan = connect::on_plan(&cfg);
            let providers = connect::providers();
            let own = connect::current(&providers, &cfg);
            let title = if plan {
                "You are signed out of ChatGPT".to_string()
            } else {
                format!(
                    "{} did not accept the key",
                    own.map_or("The service", |p| p.name.as_str())
                )
            };
            let mut rows = vec![
                (Row::new("Use another model", ""), "model"),
                (Row::new("Not now", ""), ""),
            ];
            if plan || own.is_some() {
                rows.insert(
                    0,
                    (
                        Row::new(if plan { "Sign in again" } else { "Enter another key" }, ""),
                        "again",
                    ),
                );
            }
            let (rows, values): (Vec<Row>, Vec<&str>) = rows.into_iter().unzip();
            SlashOutcome::Pick(
                Picker::new(title, rows, "lost")
                    .values(values.into_iter().map(str::to_string).collect())
                    .subtitle("Your message is back in the input; send it again after that")
                    .unfiltered(),
            )
        }

        /// Whether a turn ended because the provider wants other credentials.
        fn wants_credentials(&self, status: &str, summary: &str) -> bool {
            status == "error"
                && (summary.contains("/login")
                    || drakon_core::connected::credentials_problem(&self.current_cfg()).is_some())
        }

        /// Take the last message out of the conversation again, when the model never got it.
        fn withdraw(&self) -> bool {
            let Some(mut agent) = self.try_agent() else {
                return false;
            };
            let mut messages = self.inner.messages.lock().unwrap();
            let Some(at) = messages.last().and_then(|m| m.get("items")).and_then(Value::as_u64) else {
                return false;
            };
            let role = |item: &Value| item.get("role").and_then(Value::as_str).unwrap_or("").to_string();
            let new = agent.items.get(at as usize..).unwrap_or_default();
            if new.last().map(role).as_deref() != Some("user")
                || new
                    .iter()
                    .any(|item| matches!(role(item).as_str(), "" | "assistant" | "tool"))
            {
                return false;
            }
            agent.items.pop();
            if agent.save_transcript(true).is_err() {
                return false;
            }
            messages.pop();
            let left = messages.clone();
            drop(messages);
            agent.journal("rewind", Map::from_iter([("users".into(), json!(left.len()))]));
            self.inner.save_messages(left);
            self.inner.set_view_from_agent(&agent);
            true
        }

        /// A provider is ready: choose one of its models.
        fn connected(&self, id: &str, name: &str) -> SlashOutcome {
            self.inner.listings.lock().unwrap().remove(id);
            self.inner.emit(UiEvent::Notice(format!("{name} is connected.")));
            // It is the one in use, with its credentials renewed: go on with the model that is chosen.
            if connect::current(&connect::providers(), &self.current_cfg()).is_some_and(|own| own.id == id) {
                self.refresh_models(true);
                return SlashOutcome::Silent;
            }
            let mut pick = self.model_picker().subtitle(format!(
                "{name} is connected. Choose a model, or esc to keep the one in use"
            ));
            let own = |value: &String| matches!(Pick::from_value(value), Some(Pick::Model(Some(of), _)) if of == id);
            if let Some(at) = pick.values.iter().position(own) {
                pick.initial = at;
            }
            SlashOutcome::Pick(pick)
        }

        /// Sign in with ChatGPT in the browser while the interface stays.
        fn sign_in(&self, another: bool) -> SlashOutcome {
            use drakon_runtime::auth;
            let (number, stop, _) = self.begin_attempt();
            let remote = keys::remote_sign_in(auth::DEFAULT_PORT);
            let open = remote.is_none();
            let inner = self.inner.clone();
            let handle = tokio::runtime::Handle::current();
            tokio::task::spawn_blocking(move || {
                handle.block_on(async {
                    let store = auth::AuthStore::default();
                    let link = |url: &str| {
                        inner.emit(UiEvent::SignInLink(number, url.to_string()));
                        if open {
                            let _ = auth::webbrowser_open(url);
                        }
                    };
                    let done = tokio::select! {
                        done = auth::login(&store, another, auth::DEFAULT_PORT, Some(&link), &|_| {}, keys::LOGIN_TIMEOUT) => done,
                        _ = stop.notified() => return,
                    };
                    let answer = match done {
                        Ok((account, _)) if account.get("plan_usage") == Some(&Value::Bool(true)) => {
                            Ok(keys::account_display(&Value::Object(account)))
                        }
                        Ok(_) => Err("ChatGPT did not let Drakon use your plan. Sign in again and allow it, or connect an API key.".into()),
                        Err(err) if err.to_string().contains("--new-account") => {
                            Err("That is another ChatGPT account. To add it, choose ChatGPT in /login, then “another account”.".into())
                        }
                        Err(err) => Err(format!("Sign-in failed: {err}")),
                    };
                    inner.emit(UiEvent::SignedIn(number, answer));
                })
            });
            let say = remote.unwrap_or_else(|| "Your browser is opening. Sign in there, then come back.".into());
            waiting("Sign in with ChatGPT", &say, true)
        }

        fn signed_in(&self, answer: std::result::Result<String, String>) -> SlashOutcome {
            let saved = answer.and_then(|who| {
                let id = connect::plan_provider()?;
                Ok((
                    id,
                    if who.is_empty() {
                        "ChatGPT".to_string()
                    } else {
                        format!("ChatGPT ({who})")
                    },
                ))
            });
            match saved {
                Ok((id, name)) => self.connected(&id, &name),
                Err(said) => SlashOutcome::Said(said),
            }
        }

        /// Ask before disconnecting a provider.
        fn confirm_disconnect(&self, provider: &connect::Provider) -> SlashOutcome {
            let name = &provider.name;
            let what = if connect::on_plan(&provider.config) {
                "Signs this computer out of your ChatGPT account.".to_string()
            } else if connect::on_claude_plan(&provider.config) {
                "The claude program stays signed in.".to_string()
            } else {
                let of = drakon_core::providers::of_config(&provider.config);
                let env = drakon_core::providers::key_env(&provider.config, of).unwrap_or_default();
                if std::env::var(&env).is_ok_and(|key| !key.is_empty()) {
                    format!("Its key stays in ${env} of your environment.")
                } else {
                    "Deletes its address, settings and saved key from this computer.".into()
                }
            };
            SlashOutcome::Pick(
                Picker::new(
                    format!("Disconnect {name}?"),
                    vec![Row::new("Cancel", ""), Row::new(format!("Disconnect {name}"), "")],
                    "disconnect",
                )
                .values(vec![String::new(), provider.id.clone()])
                .subtitle(format!("{what} Your conversations stay."))
                .unfiltered(),
            )
        }

        fn disconnect(&self, id: &str) -> SlashOutcome {
            let before = connect::providers();
            let Some(gone) = before.iter().find(|p| p.id == id) else {
                return SlashOutcome::Said("That provider is not connected any more.".into());
            };
            let in_use = connect::current(&before, &self.current_cfg()).is_some_and(|own| own.id == id);
            if let Err(err) = drakon_core::connections::disconnect(id) {
                return SlashOutcome::Said(format!("{} could not be disconnected: {err}", gone.name));
            }
            self.inner.listings.lock().unwrap().remove(id);
            self.inner
                .emit(UiEvent::Notice(format!("{} is disconnected.", gone.name)));
            let left = connect::providers();
            if connect::on_plan(&gone.config) && !left.iter().any(|p| p.id != id && connect::on_plan(&p.config)) {
                let inner = self.inner.clone();
                tokio::spawn(async move {
                    let revoked = drakon_runtime::auth::logout(&drakon_runtime::auth::AuthStore::default()).await;
                    if !matches!(revoked, Ok(true)) {
                        inner.emit(UiEvent::Notice(
                            "This computer is signed out, but ChatGPT could not be told. To be sure, remove Drakon in \
                             ChatGPT: Settings > Security and login."
                                .into(),
                        ));
                    }
                });
            }
            if !in_use {
                return SlashOutcome::Silent;
            }
            let go_on = "This conversation needs another model to go on";
            if left.iter().any(|p| p.id != id && p.problem.is_none()) {
                SlashOutcome::Pick(self.model_picker().subtitle(go_on))
            } else {
                SlashOutcome::Pick(flow::offers(go_on))
            }
        }

        /// Offload blocking slash commands (git/snapshots/session scan/fork/new) off the Tokio worker.
        async fn handle_slash_async(self: &Arc<Self>, name: &str, arg: &str) -> SlashOutcome {
            if matches!(
                name,
                "/diff" | "/fork" | "/branch" | "/new" | "/clear" | "/resume" | "/copy" | "/status"
            ) {
                let this = self.clone();
                let name = name.to_string();
                let arg = arg.to_string();
                return crate::headless::run_blocking(move || this.handle_slash(&name, &arg))
                    .await
                    .unwrap_or_else(|err| SlashOutcome::Said(format!("Command failed: {err}")));
            }
            self.handle_slash(name, arg)
        }

        fn handle_slash(&self, name: &str, arg: &str) -> SlashOutcome {
            let arg = arg.trim();
            match name {
                "/quit" | "/exit" => SlashOutcome::Quit,
                "/help" => SlashOutcome::Help,
                "/status" => {
                    let (cfg, meta) = {
                        let view = self.inner.view.lock().unwrap();
                        (view.cfg.clone(), view.meta.clone())
                    };
                    SlashOutcome::Status(status::interactive_rows(
                        &cfg,
                        &meta,
                        &self.inner.cwd,
                        &self.session_dir(),
                    ))
                }
                "/usage" => {
                    let (cfg, meta) = {
                        let view = self.inner.view.lock().unwrap();
                        (view.cfg.clone(), view.meta.clone())
                    };
                    self.read_usage();
                    SlashOutcome::Status(status::usage_rows(&cfg, &meta))
                }
                "/model" => {
                    if arg.is_empty() {
                        return SlashOutcome::Pick(self.model_picker());
                    }
                    let providers = connect::providers();
                    let other = connect::provider_of(&providers, &self.current_cfg(), arg);
                    self.use_model(other.map(|p| p.id.as_str()), arg)
                }
                "/effort" => {
                    let Some(mut agent) = self.try_agent() else {
                        return busy_notice(name);
                    };
                    let offered = session::model_efforts(&agent.cfg).unwrap_or_default();
                    let model = agent.cfg.get("model").and_then(Value::as_str).unwrap_or("").to_string();
                    if offered.is_empty() {
                        return SlashOutcome::Said(format!("The reasoning effort of {model} cannot be set."));
                    }
                    let normalized: String = match (arg, offered.as_slice()) {
                        ("off", _) => "none".to_string(),
                        ("on", rest) if rest.len() == 2 && rest[0] == "none" && rest[1] == "high" => "high".to_string(),
                        (other, _) => other.to_string(),
                    };
                    if normalized.is_empty() {
                        let current = agent
                            .cfg
                            .get("reasoning_effort")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let rows = offered
                            .iter()
                            .map(|e| Row::new(effort_label(e, &offered), if *e == current { "current" } else { "" }))
                            .collect();
                        return SlashOutcome::Pick(
                            Picker::new("Reasoning effort", rows, "effort")
                                .initial(offered.iter().position(|e| *e == current).unwrap_or(0))
                                .unfiltered(),
                        );
                    }
                    if !offered.contains(&normalized) {
                        return SlashOutcome::Said(format!("{model} takes the effort {}", efforts_text(&offered)));
                    }
                    if let Err(err) = self.set_config(&mut agent, "reasoning_effort", Value::from(normalized.as_str()))
                    {
                        return SlashOutcome::Said(format!("/effort failed, {err}"));
                    }
                    self.inner.set_view_from_agent(&agent);
                    let now = effort_label(
                        agent.cfg.get("reasoning_effort").and_then(Value::as_str).unwrap_or(""),
                        &offered,
                    );
                    SlashOutcome::Said(format!("Reasoning effort: {now}"))
                }
                "/footer" | "/stats" => {
                    let (key, title, kind, choices, default) = if name == "/footer" {
                        (
                            "footer_style",
                            "Footer",
                            "footer",
                            [
                                ("minimal", "model and context percentage"),
                                ("compact", "model, shortcuts and CTX"),
                                ("detailed", "workspace, model and session totals"),
                            ],
                            2,
                        )
                    } else {
                        (
                            "turn_stats",
                            "Turn statistics",
                            "stats",
                            [
                                ("off", "hide successful turn receipts"),
                                ("compact", "time, tokens and speed · Ctrl+O for details"),
                                ("detailed", "include cache, timings, tools and file changes"),
                            ],
                            1,
                        )
                    };
                    if arg.is_empty() {
                        let settings = session::load_settings();
                        let current = settings.get(key).and_then(Value::as_str);
                        let at = choices.iter().position(|(v, _)| Some(*v) == current).unwrap_or(default);
                        let rows = choices.map(|(v, detail)| Row::new(v, detail)).to_vec();
                        return SlashOutcome::Pick(Picker::new(title, rows, kind).initial(at).unfiltered());
                    }
                    if !choices.iter().any(|(v, _)| *v == arg) {
                        let modes = choices.map(|(v, _)| v).join(", ");
                        return SlashOutcome::Lines(vec![(format!("{name}: use one of: {modes}"), "err")]);
                    }
                    match session::save_setting(key, Value::from(arg)) {
                        Ok(()) => SlashOutcome::Said(format!("{title}: {arg}")),
                        Err(err) => SlashOutcome::Lines(vec![(format!("Could not save {key}: {err}"), "err")]),
                    }
                }
                "/thinking" => {
                    let modes = ["titles", "full", "off"];
                    let mut chosen = arg.to_string();
                    if chosen.is_empty() {
                        let current = {
                            session::load_settings()
                                .get("show_thinking")
                                .and_then(Value::as_str)
                                .unwrap_or("titles")
                                .to_string()
                        };
                        let about = [
                            (
                                "titles",
                                "not in the conversation (the default; -p prints one line per step)",
                            ),
                            ("full", "each step's whole summary in the conversation"),
                            ("off", "nothing anywhere"),
                        ];
                        let rows = about.iter().map(|(m, a)| Row::new(*m, *a)).collect();
                        return SlashOutcome::Pick(
                            Picker::new("Reasoning summaries", rows, "thinking")
                                .initial(about.iter().position(|(m, _)| *m == current).unwrap_or(0))
                                .unfiltered(),
                        );
                    }
                    if !modes.contains(&chosen.as_str()) {
                        chosen = {
                            session::load_settings()
                                .get("show_thinking")
                                .and_then(Value::as_str)
                                .unwrap_or("titles")
                                .to_string()
                        };
                        let _ = session::save_setting("show_thinking", Value::from(chosen.as_str()));
                        return SlashOutcome::Lines(vec![
                            (format!("use one of: {}", modes.join(", ")), "err"),
                            (
                                format!(
                                    "Reasoning summaries: {chosen} (the full text is always kept in the transcript)"
                                ),
                                "info",
                            ),
                        ]);
                    }
                    let _ = session::save_setting("show_thinking", Value::from(chosen.as_str()));
                    SlashOutcome::Said(format!(
                        "Reasoning summaries: {chosen} (the full text is always kept in the transcript)"
                    ))
                }
                "/theme" => {
                    let names = ["auto", "dark", "light"];
                    let current = {
                        let set = session::load_settings()
                            .get("theme")
                            .and_then(Value::as_str)
                            .unwrap_or("auto")
                            .to_string();
                        if names.contains(&set.as_str()) {
                            set
                        } else {
                            "auto".to_string()
                        }
                    };
                    let chosen = arg.to_string();
                    if chosen.is_empty() {
                        let about = [(
                            "auto",
                            "follow terminal appearance; /theme auto refreshes the background",
                        )];
                        let rows = names
                            .iter()
                            .map(|n| {
                                Row::new(
                                    *n,
                                    [if *n == current { "current" } else { "" }]
                                        .into_iter()
                                        .chain(about.iter().filter(|(a, _)| a == n).map(|(_, d)| *d))
                                        .filter(|t| !t.is_empty())
                                        .collect::<Vec<_>>()
                                        .join(" · "),
                                )
                            })
                            .collect();
                        return SlashOutcome::Pick(
                            Picker::new("Theme", rows, "theme")
                                .initial(names.iter().position(|n| *n == current).unwrap_or(0))
                                .unfiltered(),
                        );
                    }
                    if names.contains(&chosen.as_str()) {
                        let _ = session::save_setting("theme", Value::from(chosen.as_str()));
                    } else {
                        return SlashOutcome::Lines(vec![(
                            format!("/theme takes one of: {}", names.join(", ")),
                            "err",
                        )]);
                    }
                    let _ = current;
                    SlashOutcome::Said(format!("Theme: {chosen}"))
                }
                "/vim" => {
                    let on = match arg {
                        "on" => true,
                        "off" => false,
                        _ => session::load_settings().get("editor_mode").and_then(Value::as_str) != Some("vim"),
                    };
                    let _ = session::save_setting("editor_mode", Value::from(if on { "vim" } else { "emacs" }));
                    SlashOutcome::Said(if on {
                        "Vim keys in the input: Esc for normal mode (Esc there stops the model), i to type again. \
                         /vim turns them off."
                            .to_string()
                    } else {
                        "The usual keys in the input again.".to_string()
                    })
                }
                "/mouse" => {
                    let current = session::load_settings()
                        .get("mouse")
                        .map(drakon_core::home::Truthy::is_truthy)
                        .unwrap_or(true);
                    let on = match arg {
                        "on" => true,
                        "off" => false,
                        _ => !current,
                    };
                    let _ = session::save_setting("mouse", Value::from(on));
                    SlashOutcome::Said(if on {
                        "Mouse on: the wheel scrolls the conversation and a drag copies (Option-drag selects as the \
                         terminal does). /mouse turns it off."
                            .to_string()
                    } else {
                        "Mouse off: select and copy as the terminal does; PgUp and PgDn scroll. /mouse turns it on."
                            .to_string()
                    })
                }
                "/skills" => {
                    let cwd = self.inner.cwd.clone();
                    let trusted = session::trust(&cwd) == Some(true);
                    let found = session::skills(&cwd, trusted);
                    if found.is_empty() {
                        SlashOutcome::Said("No skills: `drakon skills` says where they go.".into())
                    } else {
                        SlashOutcome::Said(
                            found
                                .iter()
                                .map(|s| format!("{}  {}\n    {}", s.name, s.description, s.path.display()))
                                .collect::<Vec<_>>()
                                .join("\n"),
                        )
                    }
                }
                "/mcp" => {
                    let settings = session::load_settings();
                    let servers = drakon_mcp::servers(&Value::Object(settings));
                    if servers.is_empty() {
                        return SlashOutcome::Said(
                            "No MCP servers. Add one from a shell: `drakon mcp add NAME -- COMMAND [ARGS...]` or \
                             `drakon mcp add NAME --url URL`."
                                .into(),
                        );
                    }
                    let names: Vec<String> = servers.keys().cloned().collect();
                    if !arg.is_empty() && !servers.contains_key(arg) {
                        return SlashOutcome::Said(format!(
                            "No MCP server is called {arg:?}; there are: {}.",
                            names.join(", ")
                        ));
                    }
                    if arg.is_empty() {
                        let rows = names
                            .iter()
                            .map(|n| Row::new(n.clone(), drakon_mcp::describe(&servers[n])))
                            .collect();
                        return SlashOutcome::Pick(Picker::new("MCP servers", rows, "mcp").subtitle(
                            "Enter asks a server for its tools. The model reaches them from bash \
                                 (drakon mcp tools, drakon mcp call).",
                        ));
                    }
                    let spec = servers.get(arg).cloned().unwrap_or_default();
                    let name = arg.to_string();
                    let inner = self.inner.clone();
                    tokio::spawn(async move {
                        let result = async {
                            let mut client = drakon_mcp::OpenClient::connect(&name, &spec, 30.0).await?;
                            let tools = client.tools().await;
                            client.close().await;
                            tools
                        }
                        .await;
                        let text = match result {
                            Ok(tools) => {
                                let mut lines = vec![format!("{name} · {} tools", tools.len())];
                                for tool in tools {
                                    let label = tool.get("name").and_then(Value::as_str).unwrap_or("");
                                    let first = tool
                                        .get("description")
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .lines()
                                        .next()
                                        .unwrap_or("");
                                    lines.push(format!("  {label:<20} {first}"));
                                }
                                lines.join("\n")
                            }
                            Err(_) => format!("{name}: could not reach the server."),
                        };
                        inner.emit(UiEvent::Notice(text));
                    });
                    SlashOutcome::Said(format!("Loading tools from {arg}…"))
                }
                "/diff" => {
                    let Ok(snaps) = self.inner.snaps.try_lock() else {
                        return SlashOutcome::Said("Checkpoint in progress · try /diff again".into());
                    };
                    if let Some(disabled) = &snaps.disabled {
                        return SlashOutcome::Said(disabled.replace("undo is off", "there are no file checkpoints"));
                    }
                    let entries = snaps.entries();
                    if entries.is_empty() {
                        return SlashOutcome::Said(
                            "Nothing to compare with yet: the files are recorded when you send a message.".into(),
                        );
                    }
                    let every = arg == "all" || arg.starts_with("all ");
                    let path = if every { arg[3..].trim() } else { arg };
                    let base = if every { &entries[0] } else { entries.last().unwrap() };
                    let result = snaps.diff(&base.commit, None, 10_000_000, path, None);
                    let label: String = base.label.chars().take(50).collect();
                    let which = if every && entries.len() > 1 {
                        "your first message"
                    } else {
                        "your last message"
                    };
                    let mut since = format!("since {which}, “{label}”");
                    if !every && entries.len() > 1 {
                        since.push_str(" (/diff all: the whole session)");
                    }
                    match result {
                        Ok(v) => {
                            let files = v.get("files").and_then(Value::as_array).cloned().unwrap_or_default();
                            let patch = v.get("patch").and_then(Value::as_str).unwrap_or("");
                            if files.is_empty() {
                                return SlashOutcome::Said(format!(
                                    "No file changes {since}{}.",
                                    if path.is_empty() {
                                        String::new()
                                    } else {
                                        format!(" in {path}")
                                    }
                                ));
                            }
                            SlashOutcome::Diff {
                                files,
                                patch: patch.to_string(),
                                since,
                            }
                        }
                        Err(err) => SlashOutcome::Said(format!("Could not compare the files: {err}")),
                    }
                }
                "/undo" => SlashOutcome::ConfirmUndo,
                "/fork" | "/branch" => {
                    if self.inner.is_busy() {
                        return busy_notice(name);
                    }
                    let dir = self.session_dir();
                    let items = {
                        let agent = self.inner.agent.lock().unwrap();
                        agent.items.clone()
                    };
                    if items.is_empty() {
                        return SlashOutcome::Said("Nothing to fork yet: send a message first.".to_string());
                    }
                    let messages = self.inner.messages.lock().unwrap().clone();
                    match session::fork(
                        &dir,
                        session::ForkOptions {
                            items: Some(items),
                            messages: Some(messages),
                            rewind_users: None,
                        },
                    ) {
                        Ok(new_dir) => {
                            if let Err(err) = self.switch_session(&new_dir) {
                                return SlashOutcome::Said(format!("Could not open fork: {err}"));
                            }
                            SlashOutcome::Lines(vec![
                                (
                                    format!("Forked into {}; the conversation goes on here.", new_dir.display()),
                                    "dim",
                                ),
                                (
                                    format!(
                                        "{} is kept as it was: /resume or drakon --resume {}.",
                                        dir.file_name().map(|n| n.to_string_lossy()).unwrap_or_default(),
                                        dir.file_name().map(|n| n.to_string_lossy()).unwrap_or_default()
                                    ),
                                    "dim",
                                ),
                            ])
                        }
                        Err(err) => SlashOutcome::Said(format!("Fork failed: {err}")),
                    }
                }
                "/new" | "/clear" => {
                    if self.inner.is_busy() {
                        return busy_notice(name);
                    }
                    let settings = session::load_settings();
                    let opts = drakon_core::session::CreateOptions {
                        interactive: true,
                        overrides: Some(settings.clone()),
                        project: true,
                        worktree: None,
                    };
                    match session::create(Some(self.inner.cwd.clone()), opts) {
                        Ok(dir) => match self.switch_session(&dir) {
                            Ok(()) => SlashOutcome::ResetSession(format!(
                                "New session {}",
                                dir.file_name().map(|n| n.to_string_lossy()).unwrap_or_default()
                            )),
                            Err(err) => SlashOutcome::Said(format!("Could not open the new session: {err}")),
                        },
                        Err(err) => SlashOutcome::Said(format!("Could not create a session: {err}")),
                    }
                }
                "/resume" => {
                    if self.inner.is_busy() {
                        return busy_notice(name);
                    }
                    let cwd = self.inner.cwd.clone();
                    let current = self.session_dir();
                    let mut ids = Vec::new();
                    let found: Vec<Row> = session::for_cwd(&cwd, true)
                        .into_iter()
                        .filter(|r| r.get("path").and_then(Value::as_str) != Some(current.to_string_lossy().as_ref()))
                        .map(|r| {
                            let title = r
                                .get("title")
                                .and_then(Value::as_str)
                                .filter(|t| !t.is_empty())
                                .unwrap_or("(untitled)")
                                .to_string();
                            ids.push(r.get("id").and_then(Value::as_str).unwrap_or("").to_string());
                            let updated = r.get("updated").and_then(Value::as_f64).unwrap_or(0.0);
                            let turns = r.get("turns").and_then(Value::as_i64).unwrap_or(0);
                            Row::new(
                                title,
                                format!(
                                    "{} · {turns} call{}",
                                    tui_mod::ago_epoch(updated, drakon_core::inputs::now()),
                                    if turns == 1 { "" } else { "s" }
                                ),
                            )
                        })
                        .collect();
                    if found.is_empty() {
                        SlashOutcome::Said("No earlier sessions in this folder.".into())
                    } else {
                        SlashOutcome::Pick(Picker::new("Resume a session", found, "session").values(ids))
                    }
                }
                "/rename" => {
                    let dir = self.session_dir();
                    if arg.is_empty() {
                        SlashOutcome::Said("Use /rename TITLE.".into())
                    } else {
                        match session::set_title(&dir, arg) {
                            Ok(()) => SlashOutcome::Said(format!("Renamed: {arg}")),
                            Err(err) => SlashOutcome::Said(format!("Rename failed: {err}")),
                        }
                    }
                }
                "/context" => SlashOutcome::EditContext,
                "/copy" => {
                    let (what, rest) = arg.split_once(' ').unwrap_or((arg, ""));
                    let code = what == "code";
                    let nth = if code { rest } else { what };
                    if !nth.is_empty() && !nth.chars().all(|c| c.is_ascii_digit()) {
                        return SlashOutcome::Said(
                            "Use /copy, /copy N (the Nth reply from the end) or /copy code.".into(),
                        );
                    }
                    let dir = self.session_dir();
                    let replies = replies_of(&dir);
                    let n: usize = nth.parse().unwrap_or(1);
                    if replies.is_empty() {
                        return SlashOutcome::Said("No reply to copy yet.".into());
                    }
                    if n < 1 || n > replies.len() {
                        return SlashOutcome::Said(format!(
                            "There {} {} repl{} to copy from.",
                            if replies.len() == 1 { "is" } else { "are" },
                            replies.len(),
                            if replies.len() == 1 { "y" } else { "ies" }
                        ));
                    }
                    let text = replies[replies.len() - n].clone();
                    let which = if n == 1 {
                        "last reply".to_string()
                    } else {
                        format!("reply {n} from the end")
                    };
                    if code {
                        let blocks = code_blocks(&text);
                        if blocks.is_empty() {
                            return SlashOutcome::Said(format!("No code block in the model's {which}."));
                        }
                        if blocks.len() > 1 {
                            let rows = blocks
                                .iter()
                                .map(|(lang, body)| {
                                    let first = body.trim().lines().next().unwrap_or("");
                                    Row::new(
                                        first.chars().take(70).collect::<String>(),
                                        format!(
                                            "{} · {} lines",
                                            if lang.is_empty() { "text" } else { lang },
                                            body.matches('\n').count() + 1
                                        ),
                                    )
                                })
                                .collect();
                            return SlashOutcome::Pick(
                                Picker::new("Copy which code block?", rows, "copy-code")
                                    .values(blocks.into_iter().map(|(_, body)| body).collect())
                                    .subtitle(format!("From the model's {which}"))
                                    .unfiltered(),
                            );
                        }
                        let (_, body) = blocks.into_iter().next().unwrap();
                        let said = format!(
                            "Copied the model's code block from the {which} ({} characters).",
                            body.chars().count()
                        );
                        return SlashOutcome::Copy(body, said);
                    }
                    let said = format!("Copied the model's {which} ({} characters).", text.chars().count());
                    SlashOutcome::Copy(text, said)
                }
                "/login" => {
                    if arg.is_empty() {
                        return SlashOutcome::Pick(flow::offers(""));
                    }
                    let saved = connect::providers()
                        .into_iter()
                        .find(|p| p.name.eq_ignore_ascii_case(arg));
                    match (flow::service_named(arg), saved) {
                        (Some(service), _) => self.connect_to(service),
                        (None, Some(provider)) => self.reconnect(&provider.id),
                        // Not repeated: it may be a key.
                        _ => SlashOutcome::Said("No provider is called that. /login alone lists them.".into()),
                    }
                }
                "/logout" => {
                    let providers = connect::providers();
                    let named = providers.iter().find(|p| p.name.eq_ignore_ascii_case(arg));
                    match (named, providers.as_slice()) {
                        (Some(provider), _) => self.confirm_disconnect(provider),
                        (None, []) => SlashOutcome::Said("No provider is connected. /login connects one.".into()),
                        (None, [only]) if arg.is_empty() => self.confirm_disconnect(only),
                        (None, _) => SlashOutcome::Pick(
                            Picker::new(
                                "Disconnect a provider",
                                providers.iter().map(|p| Row::new(&p.name, &p.note)).collect(),
                                "logout",
                            )
                            .values(providers.iter().map(|p| p.id.clone()).collect()),
                        ),
                    }
                }
                other => SlashOutcome::Said(format!("Unknown command {other}.")),
            }
        }
    }

    /// How a level is called: "none" is thinking off, and a model that only turns thinking on or off has on/off.
    fn effort_label(effort: &str, offered: &[String]) -> String {
        if effort == "none" {
            return "off".to_string();
        }
        if offered == ["none", "high"] && effort == "high" {
            return "on".to_string();
        }
        effort.to_string()
    }

    fn efforts_text(offered: &[String]) -> String {
        let names: Vec<String> = offered.iter().map(|e| effort_label(e, offered)).collect();
        if names.len() == 1 {
            return names[0].clone();
        }
        format!("{} or {}", names[..names.len() - 1].join(", "), names[names.len() - 1])
    }

    /// What the model said, a reply each, oldest first (from the session's journal).
    fn replies_of(dir: &Path) -> Vec<String> {
        let mut out = Vec::new();
        for entry in drakon_core::timeline::timeline(dir) {
            let kind = entry.get("kind").and_then(Value::as_str).unwrap_or("");
            let said = match kind {
                "assistant" => entry.get("text").and_then(Value::as_str).unwrap_or("").to_string(),
                "finish" => entry.get("summary").and_then(Value::as_str).unwrap_or("").to_string(),
                _ => String::new(),
            };
            if !said.trim().is_empty() {
                out.push(said);
            }
        }
        out
    }

    /// The fenced code blocks of a reply, as (language, code): the Rust reading of Python's `code_blocks` regex.
    fn code_blocks(text: &str) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = Vec::new();
        let mut open: Option<(String, String, bool)> = None; // (marker, language, at column 0)
        let mut body = String::new();
        for line in text.split('\n') {
            let trimmed = line.trim_start();
            let indent = line.len() - trimmed.len();
            let fence = if trimmed.starts_with("```") {
                Some("```")
            } else if trimmed.starts_with("~~~") {
                Some("~~~")
            } else {
                None
            };
            match (&mut open, fence) {
                (None, Some(marker)) if indent <= 3 => {
                    let after = &trimmed[marker.len()..];
                    let language = after.split('`').next().unwrap_or("").trim().to_string();
                    open = Some((marker.to_string(), language, indent == 0));
                    body.clear();
                }
                (Some((marker, language, at_start)), Some(seen)) if seen == marker && indent <= 3 => {
                    let rest = trimmed[marker.len()..].trim();
                    if rest.is_empty() || *at_start {
                        let code = body.trim_end_matches('\n').to_string();
                        out.push((language.clone(), code));
                        open = None;
                        body.clear();
                    } else {
                        body.push_str(line);
                        body.push('\n');
                    }
                }
                _ => {
                    if open.is_some() {
                        body.push_str(line);
                        body.push('\n');
                    }
                }
            }
        }
        out
    }

    /// The child `!command`: run in the background while the screen stays alive, and stopped by Esc.
    fn run_shell_interruptible(backend: &Arc<TuiAgentBackend>, command: &str, cwd: &Path) -> (i32, String) {
        use std::io::Read;
        let Ok(mut capture) = tempfile::tempfile() else {
            return (-1, "could not capture output".into());
        };
        let (Ok(out), Ok(errs)) = (capture.try_clone(), capture.try_clone()) else {
            return (-1, "could not capture output".to_string());
        };
        let mut shell = std::process::Command::new("bash");
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            shell.process_group(0);
        }
        let child = shell
            .arg("-c")
            .arg(command)
            .current_dir(cwd)
            .stdin(std::process::Stdio::null())
            .stdout(out)
            .stderr(errs)
            .spawn();
        let mut child = match child {
            Ok(c) => c,
            Err(err) => return (-1, err.to_string()),
        };
        let pid = child.id();
        let leash = drakon_runtime::leash::hold(pid);
        *backend.inner.shell_pid.lock().unwrap() = Some(pid);
        if backend.inner.shell_cancel.load(Ordering::SeqCst) {
            backend.stop_shell();
        }
        const MAX_CAPTURE_BYTES: u64 = 16 * 1024 * 1024;
        let mut capped = false;
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break Ok(st),
                Ok(None) => {
                    if capture.metadata().map(|m| m.len()).unwrap_or(0) > MAX_CAPTURE_BYTES {
                        capped = true;
                        drakon_runtime::agent::kill_group(pid);
                        break child.wait();
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(err) => break Err(err),
            }
        };
        drop(leash);
        *backend.inner.shell_pid.lock().unwrap() = None;
        use std::io::{Seek, SeekFrom};
        let mut data = Vec::new();
        let size = capture.metadata().map(|m| m.len()).unwrap_or(0);
        let _ = capture.rewind();
        let _ = (&mut capture).take(80_000).read_to_end(&mut data);
        if size > 80_000 {
            let _ = capture.seek(SeekFrom::Start(80_000.max(size.saturating_sub(80_000))));
            if size > 160_000 {
                data.extend_from_slice(b"\n... output truncated ...\n");
            }
            let _ = capture.take(80_000).read_to_end(&mut data);
        }
        if capped {
            data.extend_from_slice(b"\n... output exceeded 16 MiB capture limit; command stopped ...\n");
        }
        match status {
            Ok(status) => (
                status.code().unwrap_or(-1),
                drakon_core::inputs::truncate_middle(&String::from_utf8_lossy(&data), 40_000),
            ),
            Err(err) => (-1, err.to_string()),
        }
    }

    /// Run the interactive Ratatui session for `cwd`.
    pub async fn run_interactive(cwd: &Path, cli: &Cli, overrides: Map<String, Value>) -> i32 {
        // Picking/resuming a session.
        let mut session_dir: Option<PathBuf> = None;
        if cli.cont || cli.resume.is_some() {
            if let Some(wanted) = cli.resume.as_deref().filter(|s| !s.is_empty()) {
                match session::find(wanted) {
                    Some(d) => session_dir = Some(d),
                    None => {
                        eprintln!("No single session matches {wanted:?}.");
                        return 2;
                    }
                }
            } else {
                let found = session::for_cwd(cwd, true);
                if let Some(first) = found.first() {
                    session_dir = first.get("path").and_then(Value::as_str).map(PathBuf::from);
                } else {
                    eprintln!("No earlier session in this directory; starting a new one.");
                }
            }
        }
        let resumed = session_dir.is_some();
        if cli.fork {
            if let Some(d) = session_dir.take() {
                let before = d
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                match session::fork(&d, session::ForkOptions::default()) {
                    Ok(new_dir) => {
                        let after = new_dir
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        eprintln!("Forked {before} into {after}.");
                        session_dir = Some(new_dir);
                    }
                    Err(err) => {
                        eprintln!("Could not fork session: {err}");
                        return 1;
                    }
                }
            }
        }
        let session_dir = match session_dir {
            Some(d) => d,
            None => {
                if session::trust(cwd).is_none() && !ask_trust(cwd) {
                    return 0;
                }
                let opts = CreateOptions {
                    interactive: true,
                    overrides: Some(overrides.clone()),
                    project: !cli.no_project,
                    worktree: None,
                };
                match session::create(Some(cwd.to_path_buf()), opts) {
                    Ok(d) => d,
                    Err(err) => {
                        eprintln!("Could not create session: {err}");
                        return 1;
                    }
                }
            }
        };
        if resumed {
            let bound: Vec<&str> = ["provider", "api_base", "api_key_env"]
                .iter()
                .filter(|k| overrides.contains_key(**k))
                .copied()
                .collect();
            if !bound.is_empty() {
                eprintln!(
                    "Ignored for a resumed session: {}.",
                    bound
                        .iter()
                        .map(|k| format!("--{}", k.replace('_', "-")))
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
        }

        // Take over the terminal.
        let requested_mode = if cli.full_screen {
            Some(true)
        } else if cli.inline {
            Some(false)
        } else {
            None
        };
        let screen_mode = ScreenMode::detect(requested_mode);
        let mut session = match TerminalSession::enter(screen_mode) {
            Ok(s) => s,
            Err(err) => {
                eprintln!("Could not start the terminal: {err}");
                return 1;
            }
        };
        let width = session.terminal.size().map(|s| s.width as usize).unwrap_or(80).max(20);
        let palette = style::detect_from(None, None, std::env::var("COLORFGBG").ok().as_deref()).palette();
        let (ui_tx, mut ui_rx) = tokio::sync::mpsc::unbounded_channel::<UiEvent>();
        let backend = match TuiAgentBackend::new(&session_dir, cwd, ui_tx) {
            Ok(b) => Arc::new(b),
            Err(err) => {
                let _ = session.leave(&[], 0);
                eprintln!("Could not open session: {err}");
                return 1;
            }
        };
        // Apply non-bound overrides (model/effort) to the resumed session for this run.
        if resumed {
            {
                let mut agent = backend.inner.agent.lock().unwrap();
                crate::headless::apply_resumed_overrides(&mut agent.cfg, &overrides);
                backend.inner.publish_agent(&agent);
            }
            backend.inner.refresh_view();
        }
        let mut app = InteractiveApp::new(palette, width);
        app.renderer.live = true;
        if !cli.quiet && std::env::var("TERM").as_deref() != Ok("dumb") {
            app.dragon = Some(drakon_tui::dragon::Dragon::new(Instant::now()));
        }
        refresh_app_settings(&mut app);
        for line in backend
            .history
            .lock()
            .unwrap()
            .load_history_strings()
            .into_iter()
            .take(500)
            .rev()
        {
            app.history.push(&line);
        }
        restore_conversation(&backend, &mut app, !cli.quiet);
        let inner = backend.inner.clone();
        tokio::spawn(async move {
            let cwd = inner.cwd.clone();
            crate::commands::refresh_prices(cwd, || inner.emit(UiEvent::Models)).await;
        });
        if !cli.quiet {
            let tx = backend.inner.ui_tx.clone();
            tokio::spawn(async move {
                if let Some(text) = crate::update::notice().await {
                    let _ = tx.send(UiEvent::Notice(text));
                }
            });
        }
        // The user's status line: run in the background, never waited for while drawing.
        let status_cmd = {
            let payload_backend = backend.clone();
            let idle_backend = backend.clone();
            let tx = backend.inner.ui_tx.clone();
            let cwd = backend.inner.workdir.lock().unwrap().clone();
            drakon_core::hooks::StatusLineCommand::new(
                move || status_payload(&payload_backend),
                Some(cwd),
                move || {
                    let _ = tx.send(UiEvent::StatusLine);
                },
                move || !idle_backend.inner.is_busy(),
            )
        };
        status_cmd.trigger();
        // Which session the line is about: /new, /resume and the like go on in another one.
        let mut status_session = backend.session_dir();
        let mut git_pending = true;
        let mut git_in_flight = false;
        let mut input = Some(TerminalInput::default());
        let mut appearance = drakon_tui::terminal_theme::TerminalTheme::new();
        let mut file_query = None;
        let index = Arc::new(Mutex::new(FileIndex::new(cwd)));
        let mut pending_search = false;
        let mut picker: Option<(Picker, SelectModal)> = None;
        let mut text_modal: Option<TextModal> = None;
        let mut last_size = (width, session.terminal.size().map(|s| s.height).unwrap_or(24));
        // The size at which the terminal was last asked how large its cells are.
        let mut measured = None;
        let mut exit_code = 0;
        // The last message as it was typed, to send again should it not get through.
        let mut sent: Option<String> = None;
        if cli.first.is_none() {
            if let Some(outcome) = backend.unconnected() {
                apply_slash_outcome(&backend, &mut app, outcome, &mut picker, &mut text_modal, &mut false).await;
            }
        }
        if let Some(first) = cli.first.clone() {
            let mut quit_now = false;
            handle_submitted_line(
                &backend,
                &mut app,
                &first,
                &mut picker,
                &mut text_modal,
                &mut quit_now,
                &mut sent,
                &status_cmd,
            )
            .await;
            // The loop only refreshes the footer for usage events, so a first `/model` or `/effort` shows here.
            refresh_footer(&backend, &mut app);
            if quit_now {
                let lines: Vec<String> = app.log.lines().to_vec();
                let _ = session.leave(&lines, tui_ui::SCROLLBACK_LINES);
                return 0;
            }
        }

        let terminated = Arc::new(AtomicBool::new(false));
        #[cfg(unix)]
        let _sigterm_guard = {
            let terminated = terminated.clone();
            tokio::spawn(async move {
                if let Ok(mut sig) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                    sig.recv().await;
                    terminated.store(true, Ordering::SeqCst);
                }
            })
        };

        let mut redraw = true;
        loop {
            if terminated.load(Ordering::SeqCst) {
                exit_code = 143;
                break;
            }
            let current = backend.session_dir();
            if current != status_session {
                status_session = current;
                status_cmd.trigger();
                git_pending = true;
            }
            // Coalesce changes during a slow diff. No filesystem or Git work on a drawing frame.
            if app.footer.style != FooterStyle::Detailed {
                git_pending = true;
            } else if git_pending && !git_in_flight {
                let cwd = backend.inner.workdir.lock().unwrap().clone();
                let tx = backend.inner.ui_tx.clone();
                git_pending = false;
                git_in_flight = true;
                tokio::task::spawn_blocking(move || {
                    let repo = drakon_core::gitflow::repo_brief(&cwd);
                    let _ = tx.send(UiEvent::Workspace(cwd, repo));
                });
            }
            // Bound the work per frame even if a provider is emitting tokens faster than we paint.
            let mut changed = false;
            let mut refresh_usage = false;
            for _ in 0..512 {
                let Ok(ev) = ui_rx.try_recv() else { break };
                // Token deltas and UI-only events do not change session counters or model config.
                refresh_usage |= match &ev {
                    UiEvent::Runtime(event, _) => event.kind != "stream",
                    UiEvent::Workspace(..)
                    | UiEvent::StatusLine
                    | UiEvent::Files(..)
                    | UiEvent::Models
                    | UiEvent::SignInLink(..)
                    | UiEvent::Usage(..)
                    | UiEvent::Notice(..) => false,
                    _ => true,
                };
                let already_changed = changed;
                changed = true;
                match ev {
                    UiEvent::Workspace(cwd, repo) => {
                        git_in_flight = false;
                        if app.cwd.as_ref() == Some(&cwd) {
                            app.footer.repo = repo;
                        }
                    }
                    UiEvent::TurnStarted(before, at) => app.begin_turn(before, at),
                    UiEvent::Runtime(event, at) => {
                        let had_queued = !app.queued.is_empty();
                        if event.kind == "delivered" && !app.busy {
                            app.busy = true;
                            app.turn_t0 = Instant::now();
                        }
                        app.ingest_at(&event, at);
                        if had_queued && app.queued.is_empty() && app.input.is_empty() {
                            app.composer.forget_inputs();
                        }
                    }
                    UiEvent::TurnFinished {
                        status,
                        summary,
                        receipt,
                    } => {
                        // Even a tool with no file diff can switch branches or stage changes.
                        git_pending |= receipt.usage.tools > 0 || receipt.files > 0;
                        app.stopping = false;
                        app.set_level(backend.context_level());
                        let lost = backend.wants_credentials(&status, &summary);
                        // Where the key is kept helps in a shell; here the question that follows asks for another.
                        let said = summary.split(" Check the key in $").next().unwrap_or(&summary);
                        app.finish_turn(&status, if lost { said } else { &summary }, receipt);
                        app.busy = backend.inner.is_busy() || app.shell.is_some();
                        if !app.busy && app.queued.is_empty() && app.input.is_empty() && !lost {
                            app.composer.forget_inputs();
                        }
                        status_cmd.trigger();
                        if lost && !app.busy && picker.is_none() && text_modal.is_none() {
                            // What was not answered is sent again; what was begun goes on.
                            match sent.take() {
                                Some(text) if backend.withdraw() => app.prefill(&text),
                                _ => app.prefill("go on"),
                            }
                            let outcome = backend.lost_sign_in();
                            apply_slash_outcome(&backend, &mut app, outcome, &mut picker, &mut text_modal, &mut false)
                                .await;
                        }
                    }
                    UiEvent::StatusLine => {
                        let line = status_cmd.line();
                        changed = already_changed || app.status_line != line;
                        app.set_status_line(line);
                    }
                    UiEvent::Notice(text) => app.renderer.info(&text),
                    UiEvent::Usage(rows) if rows.is_empty() => {}
                    UiEvent::Usage(mut rows) => {
                        rows.insert(0, (String::new(), String::new(), ""));
                        app.renderer.status(rows);
                    }
                    UiEvent::Models => {
                        backend.update_model_details();
                        refresh_footer(&backend, &mut app);
                        show_models(&backend, &mut picker)
                    }
                    UiEvent::Checked(number, flow, found) => {
                        if backend.end_attempt(number) {
                            close_waiting(&mut picker);
                            let outcome = backend.checked(*flow, found);
                            apply_slash_outcome(&backend, &mut app, outcome, &mut picker, &mut text_modal, &mut false)
                                .await;
                        }
                    }
                    UiEvent::SignInLink(number, url) => {
                        let mut attempt = backend.inner.attempt.lock().unwrap();
                        let Some(attempt) = attempt.as_mut().filter(|a| a.number == number) else {
                            continue;
                        };
                        attempt.link = url;
                    }
                    UiEvent::SignedIn(number, answer) => {
                        if backend.end_attempt(number) {
                            close_waiting(&mut picker);
                            let outcome = backend.signed_in(answer);
                            apply_slash_outcome(&backend, &mut app, outcome, &mut picker, &mut text_modal, &mut false)
                                .await;
                        }
                    }
                    UiEvent::Files(query, files) => {
                        pending_search = false;
                        if app.file_query().as_ref() == Some(&query) {
                            app.files = files;
                            app.suggest();
                        } else {
                            file_query = None;
                        }
                    }
                    UiEvent::ShellFinished {
                        command,
                        share,
                        rc,
                        output,
                    } => {
                        git_pending = true;
                        app.shell = None;
                        app.stopping = false;
                        app.renderer.shell(&command, rc, &output);
                        if share && !backend.inner.shell_cancel.load(Ordering::SeqCst) {
                            let shared = format!(
                                "I ran this command myself:\n$ {command}\n{}\n[exit {rc}]",
                                output.trim_end()
                            );
                            if backend.inner.is_busy() {
                                app.queued.push(shared.clone());
                                backend.queue_turn(shared.clone(), shared);
                            } else {
                                match backend.inner.agent.lock().unwrap().add_user_context(&shared) {
                                    Ok(()) => app
                                        .renderer
                                        .info("Output shared with your next message · !! runs privately"),
                                    Err(err) => app.renderer.notice(&format!("Could not share output: {err}"), "warn"),
                                }
                            }
                        }
                    }
                }
            }
            let busy = backend.inner.is_busy() || app.shell.is_some();
            if busy != app.busy {
                app.busy = busy;
                app.stopping = false;
                changed = true;
            }
            if refresh_usage {
                backend.inner.refresh_view();
                refresh_footer(&backend, &mut app);
            }
            if changed || app.renderer.tool.is_some() {
                app.sync_log();
            }
            // The dragon is only on the screen when no picker or question covers it.
            let dragon = app.dragon.as_ref().filter(|_| picker.is_none() && text_modal.is_none());
            redraw |= changed || app.animating() || dragon.is_some_and(|d| d.due(Instant::now()));
            if let Ok(size) = session.terminal.size() {
                let new_size = (size.width as usize, size.height);
                if new_size != last_size {
                    let width_changed = new_size.0 != last_size.0;
                    last_size = new_size;
                    if width_changed {
                        app.renderer.set_width(new_size.0);
                        app.sync_log();
                    }
                    redraw = true;
                }
            }
            if app.edit_context {
                app.edit_context = false;
                if let Err(err) = edit(&mut session, &mut app, &backend, true).await {
                    eprintln!("Could not resume the terminal: {err}");
                    exit_code = 1;
                    break;
                }
                redraw = true;
            }
            if let Err(err) = session.set_mouse(app.mouse) {
                eprintln!("Mouse mode: {err}");
                exit_code = 1;
                break;
            }
            let auto = app.theme_setting == "auto";
            let mut output = appearance.set_auto(auto);
            if measured != Some(last_size) {
                measured = Some(last_size);
                output.push_str(drakon_tui::terminal_theme::ASK_AREA);
            }
            if auto && app.refresh_background {
                output.push_str(&appearance.refresh());
                app.refresh_background = false;
            }
            output.push_str(&appearance.take_output());
            if !output.is_empty() {
                let _ = write_terminal(&output);
            }
            if !pending_search {
                let query = app.file_query();
                if file_query != query {
                    file_query = query.clone();
                    if let Some(query) = query {
                        pending_search = true;
                        let index = index.clone();
                        let tx = backend.inner.ui_tx.clone();
                        tokio::task::spawn_blocking(move || {
                            let files = index.lock().unwrap().matches(&query, 30);
                            let _ = tx.send(UiEvent::Files(query, files));
                        });
                    }
                }
            }
            if redraw {
                // Draw.
                let palette_for_modal = app.palette();
                let draw_res = session.draw(|frame| {
                    if let Some((_, modal)) = &picker {
                        tui_mod::draw_select_in_log(modal, frame, &mut app.log, &palette_for_modal);
                    } else if let Some(modal) = &text_modal {
                        tui_mod::draw_text_in_log(modal, frame, &mut app.log, &palette_for_modal);
                    } else {
                        app.draw(frame);
                    }
                });
                if let Err(err) = draw_res {
                    eprintln!("Draw error: {err}");
                    exit_code = 1;
                    break;
                }
            }
            let dragon = app.dragon.as_ref().filter(|_| picker.is_none() && text_modal.is_none());
            let wait = if app.animating() || dragon.is_some_and(|d| d.moving(Instant::now())) {
                Duration::from_millis(33)
            } else {
                Duration::from_millis(80)
            };
            let mut inp = input.take().unwrap();
            let read_res = tokio::task::spawn_blocking(move || {
                let res = inp.read(wait);
                (inp, res)
            })
            .await;
            let batch = match read_res {
                Ok((inp, Ok(Some(batch)))) => {
                    input = Some(inp);
                    batch
                }
                Ok((_, Ok(None))) => break,
                Ok((_, Err(err))) => {
                    eprintln!("Terminal input: {err}");
                    exit_code = 1;
                    break;
                }
                Err(err) => {
                    eprintln!("Terminal input: {err}");
                    exit_code = 1;
                    break;
                }
            };
            if terminated.load(Ordering::SeqCst) {
                exit_code = 143;
                break;
            }
            redraw = !batch.events.is_empty() || !batch.reports.is_empty() || app.needs_tick();
            app.tick(Instant::now());
            for report in batch.reports {
                if let drakon_tui::terminal_theme::Report::Area { width, height } = report {
                    let (cols, rows) = (last_size.0 as f64, f64::from(last_size.1));
                    let tall = (f64::from(height) / rows) / (f64::from(width) / cols);
                    if tall.is_normal() {
                        app.renderer.set_tall(tall);
                        app.sync_log();
                    }
                }
                if let Some(theme) = appearance.report(&report) {
                    app.apply_theme(theme);
                }
            }
            let mut quit = false;
            for event in batch.events {
                let key = match event {
                    Event::Resize(w, h) => {
                        let new_size = (w as usize, h);
                        if new_size.0 != last_size.0 {
                            app.renderer.set_width(new_size.0);
                            app.sync_log();
                        }
                        last_size = new_size;
                        continue;
                    }
                    Event::Paste(text) => Key::Paste(text),
                    Event::Mouse(mouse) if picker.is_some() || app.help() => match mouse.kind {
                        MouseEventKind::ScrollUp => Key::Up,
                        MouseEventKind::ScrollDown => Key::Down,
                        _ => continue,
                    },
                    Event::Mouse(mouse) if text_modal.is_none() => {
                        let (row, col) = (mouse.row as usize, mouse.column as usize);
                        match mouse.kind {
                            MouseEventKind::ScrollUp => app.log.scroll_back(3),
                            MouseEventKind::ScrollDown => app.log.scroll_forward(3),
                            MouseEventKind::Down(MouseButton::Left) if row < app.log.viewport_height() => {
                                app.log.press(row, col, Instant::now())
                            }
                            MouseEventKind::Drag(MouseButton::Left) => app.log.drag(row, col),
                            MouseEventKind::Up(MouseButton::Left) => {
                                if let Some(text) = app.log.release() {
                                    if copy_to_clipboard(&text) {
                                        app.flash("Selection copied", Instant::now());
                                    }
                                }
                            }
                            _ => {}
                        }
                        continue;
                    }
                    other => match tui_ui::key_of(&other) {
                        Some(k) => k,
                        None => continue,
                    },
                };
                if key == Key::CtrlL {
                    git_pending = true;
                    let _ = session.terminal.clear();
                    continue;
                }
                if let Some(modal) = text_modal.as_mut() {
                    if let Some(answer) = modal.key(key) {
                        text_modal = None;
                        let outcome = backend.answer(answer);
                        apply_slash_outcome(&backend, &mut app, outcome, &mut picker, &mut text_modal, &mut quit).await;
                        refresh_footer(&backend, &mut app);
                    }
                    continue;
                }
                if let Some((_, modal)) = picker.as_mut() {
                    if let Some(choice) = modal.key(key) {
                        if matches!(&choice, tui_mod::Choice::Action(name, _) if name == "refresh") {
                            if let Some(providers) = backend.refresh_models(true) {
                                show_models_with(&backend, &mut picker, &providers);
                            }
                            continue;
                        }
                        let (picker_def, _) = picker.take().unwrap();
                        git_pending |= matches!(picker_def.kind, "undo" | "rewind");
                        apply_pick(
                            &backend,
                            &mut app,
                            picker_def,
                            choice,
                            &mut picker,
                            &mut text_modal,
                            &status_cmd,
                        )
                        .await;
                        app.sync_log();
                    }
                    continue;
                }

                if key == Key::CtrlG && !app.help() {
                    if let Err(err) = edit(&mut session, &mut app, &backend, false).await {
                        eprintln!("Could not resume the terminal: {err}");
                        exit_code = 1;
                        quit = true;
                        break;
                    }
                    continue;
                }
                match app.press(key, Instant::now()) {
                    Action::None => {}
                    Action::Quit => {
                        quit = true;
                        break;
                    }
                    Action::Interrupt => {
                        app.stopping = true;
                        if app.shell.is_some() {
                            backend.stop_shell();
                        } else {
                            let _ = backend.interrupt().await;
                            app.queued.clear();
                            if app.input.is_empty() {
                                app.composer.forget_inputs();
                            }
                        }
                    }
                    Action::Rewind => {
                        if !backend.inner.is_busy() {
                            let question = confirmation("Rewind the last turn and restore its files?", "rewind");
                            apply_slash_outcome(&backend, &mut app, question, &mut picker, &mut text_modal, &mut quit)
                                .await;
                        }
                    }
                    Action::TakeBack => {
                        if let Some(text) = app.last_queued() {
                            if backend.take_back(&text) {
                                app.pop_queued();
                                app.prefill(&text);
                            } else {
                                app.flash("The model has read it already", Instant::now());
                            }
                        }
                    }
                    Action::HistorySearch => {
                        let pick = Picker::new("Search history", app.search_history_rows(), "history")
                            .subtitle("Type to filter · Enter restores the full message");
                        apply_slash_outcome(
                            &backend,
                            &mut app,
                            SlashOutcome::Pick(pick),
                            &mut picker,
                            &mut text_modal,
                            &mut quit,
                        )
                        .await;
                    }
                    Action::ModelPicker => {
                        let outcome = backend.handle_slash("/model", "");
                        apply_slash_outcome(&backend, &mut app, outcome, &mut picker, &mut text_modal, &mut quit).await;
                    }
                    Action::Send(text) => {
                        if !text.trim_start().starts_with(['!', '/']) {
                            let line = app.composer.for_history(&text);
                            if !line.trim().is_empty() {
                                let _ = backend.history.lock().unwrap().store_string(&line);
                            }
                        }
                        handle_submitted_line(
                            &backend,
                            &mut app,
                            &text,
                            &mut picker,
                            &mut text_modal,
                            &mut quit,
                            &mut sent,
                            &status_cmd,
                        )
                        .await;
                        refresh_footer(&backend, &mut app);
                        if quit {
                            break;
                        }
                    }
                }
            }
            if quit {
                break;
            }
        }

        status_cmd.close();
        backend.stop_shell();
        if backend.inner.is_busy() {
            let _ = backend.interrupt().await;
        }
        let _ = write_terminal(&appearance.close());
        if let Err(err) = session.leave(app.log.lines(), tui_ui::SCROLLBACK_LINES) {
            eprintln!("Could not restore terminal: {err}");
            return 1;
        }
        exit_code
    }

    fn write_terminal(text: &str) -> std::io::Result<()> {
        let mut out = std::io::stdout().lock();
        out.write_all(text.as_bytes())?;
        out.flush()
    }

    /// What the status-line command gets on stdin: what the session already knows about itself.
    fn status_payload(backend: &TuiAgentBackend) -> Map<String, Value> {
        let (cfg, meta, _) = backend.inner.live.lock().unwrap().brief();
        let elapsed = meta.get("t0").and_then(Value::as_f64).map(|t0| {
            let secs = (drakon_core::inputs::now() - t0).max(0.0);
            (secs * 10.0).round() / 10.0
        });
        let mut out = Map::new();
        out.insert(
            "session".into(),
            Value::from(
                backend
                    .inner
                    .session_dir
                    .lock()
                    .unwrap()
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            ),
        );
        out.insert(
            "cwd".into(),
            Value::from(backend.inner.workdir.lock().unwrap().to_string_lossy().as_ref()),
        );
        for key in ["model", "provider", "reasoning_effort"] {
            let out_key = if key == "reasoning_effort" { "effort" } else { key };
            out.insert(out_key.into(), cfg.get(key).cloned().unwrap_or(Value::Null));
        }
        out.insert(
            "last_context_tokens".into(),
            meta.get("last_context_tokens").cloned().unwrap_or(Value::from(0)),
        );
        out.insert(
            "context_window".into(),
            cfg.get("context_window").cloned().unwrap_or(Value::Null),
        );
        out.insert(
            "input_tokens".into(),
            meta.get("input_tokens").cloned().unwrap_or(Value::from(0)),
        );
        out.insert(
            "output_tokens".into(),
            meta.get("output_tokens").cloned().unwrap_or(Value::from(0)),
        );
        out.insert("cost_usd".into(), meta.get("spent_usd").cloned().unwrap_or(Value::Null));
        out.insert("elapsed_s".into(), elapsed.map(Value::from).unwrap_or(Value::Null));
        out.insert("status".into(), meta.get("status").cloned().unwrap_or(Value::Null));
        out
    }

    fn refresh_footer(backend: &TuiAgentBackend, app: &mut InteractiveApp) {
        let cwd = backend.inner.workdir.lock().unwrap().clone();
        let view = backend.inner.view.lock().unwrap();
        app.model = drakon_tui::footer::label(&view.model);
        app.set_level(view.context_level);
        app.footer.connection.clone_from(&view.connection);
        app.footer.usage = Usage::read(&view.meta);
        app.set_attachment_context(Some(cwd), &view.cfg);
    }

    fn restore_conversation(backend: &Arc<TuiAgentBackend>, app: &mut InteractiveApp, banner: bool) {
        refresh_footer(backend, app);
        let cfg = backend.current_cfg();
        let project = cfg.get("project_instructions") != Some(&Value::Bool(false));
        let commands =
            drakon_core::usercommands::available(&backend.inner.cwd, project, &super::interactive_command_names());
        app.skills = commands
            .iter()
            .filter(|command| command.kind == "skill")
            .map(|command| format!("/{}", command.name))
            .collect();
        app.message_commands = commands
            .into_iter()
            .map(|command| {
                let mut description = tui_ui::clean(&command.description).into_owned();
                if command.kind == "skill" {
                    description.push_str(" (skill)");
                }
                Row::new(format!("/{}", command.name), description)
            })
            .collect();
        app.renderer.reset();
        app.log.bottom();
        if banner {
            show_banner(backend, app);
        }
        for entry in drakon_core::timeline::timeline(&backend.session_dir()) {
            let text = entry.get("text").and_then(Value::as_str).unwrap_or("");
            match entry.get("kind").and_then(Value::as_str).unwrap_or("") {
                "user" => app.renderer.user(text),
                "assistant" => app.renderer.write(text, "text"),
                "shared" => app.renderer.info_styled(text, "dim"),
                "finish" => app
                    .renderer
                    .write(entry.get("summary").and_then(Value::as_str).unwrap_or(""), "text"),
                "bash" => {
                    if let Some(args) = entry.get("args").and_then(Value::as_object) {
                        app.renderer.tool_start("bash", args);
                        let result = entry
                            .get("result")
                            .and_then(|r| r.get("result"))
                            .and_then(Value::as_str)
                            .unwrap_or(tui_ui::STOPPED);
                        app.renderer.tool_end("bash", args, result);
                    }
                }
                _ => {}
            }
        }
        app.renderer.handle(&RuntimeEvent::new("turn_end", Map::new()));
        app.sync_log();
    }

    /// The picker on screen while something happens elsewhere; picking or leaving it is for the impatient.
    fn waiting(title: &str, subtitle: &str, link: bool) -> SlashOutcome {
        let mut rows = vec![(Row::new("Cancel", ""), "cancel")];
        if link {
            rows.insert(0, (Row::new("Show the link here", ""), "show"));
            rows.insert(0, (Row::new("Copy the link", "if no browser opened"), "copy"));
        }
        let (rows, values): (Vec<Row>, Vec<&str>) = rows.into_iter().unzip();
        SlashOutcome::Pick(
            Picker::new(title, rows, "waiting")
                .values(values.into_iter().map(str::to_string).collect())
                .subtitle(subtitle)
                .unfiltered(),
        )
    }

    /// Take the waiting picker down before showing what came of it.
    fn close_waiting(picker: &mut Option<(Picker, SelectModal)>) {
        if picker.as_ref().is_some_and(|(shown, _)| shown.kind == "waiting") {
            *picker = None;
        }
    }

    /// A picker's answer: what the chosen row means for the session.
    async fn apply_pick(
        backend: &Arc<TuiAgentBackend>,
        app: &mut InteractiveApp,
        picker_def: Picker,
        choice: tui_mod::Choice,
        picker: &mut Option<(Picker, SelectModal)>,
        text_modal: &mut Option<TextModal>,
        status_cmd: &drakon_core::hooks::StatusLineCommand,
    ) {
        if choice == tui_mod::Choice::Cancelled && picker_def.kind == "theme" {
            app.renderer.info(&format!("Theme: {}", app.theme_setting));
            return;
        }
        if choice == tui_mod::Choice::Cancelled && matches!(picker_def.kind, "waiting" | "plain-http") {
            backend.stop_attempt();
            backend.inner.connecting.lock().unwrap().take();
            app.renderer.info_styled("Nothing was connected.", "dim");
            return;
        }
        let (index, value) = match choice {
            tui_mod::Choice::Row(i) => {
                let Some(row) = picker_def.rows.get(i) else {
                    return;
                };
                (Some(i), picker_def.values.get(i).unwrap_or(&row.label).clone())
            }
            tui_mod::Choice::Typed(text) if !text.trim().is_empty() => (None, text),
            _ => return,
        };
        let kind = picker_def.kind;
        let outcome = match picker_def.kind {
            "history" => {
                app.apply_history_pick(index);
                return;
            }
            "session" => match backend.resume(value).await {
                Ok(()) => SlashOutcome::ResetSession("Switched session.".into()),
                Err(err) => SlashOutcome::Said(format!("Could not resume: {err}")),
            },
            "copy-code" => SlashOutcome::Copy(value, "Copied code block".into()),
            "undo" | "rewind" if index != Some(1) || backend.inner.is_busy() => return,
            "undo" => SlashOutcome::Said(backend.undo_confirmed(true).await.unwrap_or_default()),
            "rewind" => match backend.rewind().await {
                Ok(Some(text)) => {
                    app.prefill(&text);
                    SlashOutcome::ResetSession("Rewound to before your last message.".into())
                }
                Ok(None) => SlashOutcome::Said("Nothing to rewind.".into()),
                Err(err) => SlashOutcome::Said(format!("Rewind failed: {err}")),
            },
            "theme" => {
                app.refresh_background = true;
                backend.handle_slash("/theme", &value)
            }
            "model" => backend.pick_model(&value),
            "connect" => backend.connect_to(&value),
            "account" => backend.sign_in(value == "other"),
            "lost" if value == "model" => SlashOutcome::Pick(backend.model_picker()),
            "lost" if value == "again" => {
                let providers = connect::providers();
                match connect::current(&providers, &backend.current_cfg()) {
                    Some(own) if !connect::on_plan(&own.config) => backend.reconnect(&own.id),
                    _ => backend.sign_in(false),
                }
            }
            "plain-http" => {
                let Some(mut flow) = backend.inner.connecting.lock().unwrap().take() else {
                    return;
                };
                let next = flow.accept_plain(value == "yes");
                backend.proceed(flow, next)
            }
            "waiting" if value == "cancel" => {
                backend.stop_attempt();
                SlashOutcome::Said("Nothing was connected.".into())
            }
            "waiting" => {
                let link = backend
                    .inner
                    .attempt
                    .lock()
                    .unwrap()
                    .as_ref()
                    .map(|a| a.link.clone())
                    .unwrap_or_default();
                let mut pick = picker_def;
                if link.is_empty() {
                    pick = pick.subtitle("Still waiting for the sign-in link…");
                } else if value == "show" || !copy_to_clipboard_async(link.clone()).await {
                    app.renderer.info(&link);
                    pick = pick.subtitle("Open the link above in a browser on this computer, then come back.");
                } else {
                    pick = pick.subtitle("Copied. Open it in a browser on this computer, then come back.");
                }
                SlashOutcome::Pick(pick)
            }
            "logout" => match connect::providers().iter().find(|p| p.id == value) {
                Some(provider) => backend.confirm_disconnect(provider),
                None => return,
            },
            "disconnect" if !value.is_empty() => backend.disconnect(&value),
            kind @ ("effort" | "thinking" | "mcp" | "footer" | "stats") => {
                backend.handle_slash(&format!("/{kind}"), &value)
            }
            _ => return,
        };
        apply_slash_outcome(backend, app, outcome, picker, text_modal, &mut false).await;
        refresh_app_settings(app);
        refresh_footer(backend, app);
        if matches!(kind, "model" | "effort") {
            status_cmd.trigger();
        }
    }

    /// Bring the model list on screen, if there is one, up to date: what was typed and the row chosen stay.
    fn show_models_with(
        backend: &TuiAgentBackend,
        picker: &mut Option<(Picker, SelectModal)>,
        providers: &[connect::Provider],
    ) {
        let Some((shown, modal)) = picker.as_mut().filter(|(shown, _)| shown.kind == "model") else {
            return;
        };
        let chosen = shown.values.get(modal.at).cloned();
        *shown = backend.model_picker_with(providers);
        let at = chosen.and_then(|value| shown.values.iter().position(|v| *v == value));
        modal.replace_rows(shown.rows.clone(), at);
    }

    fn show_models(backend: &TuiAgentBackend, picker: &mut Option<(Picker, SelectModal)>) {
        if !matches!(picker.as_ref(), Some((shown, _)) if shown.kind == "model") {
            return;
        }
        let providers = connect::providers();
        show_models_with(backend, picker, &providers);
    }

    fn confirmation(title: &str, kind: &'static str) -> SlashOutcome {
        let yes = if kind == "undo" {
            "Restore files"
        } else {
            "Rewind conversation and files"
        };
        SlashOutcome::Pick(Picker::new(title, vec![Row::new("Cancel", ""), Row::new(yes, "")], kind).unfiltered())
    }

    /// What a slash command's outcome does on the screen.
    async fn apply_slash_outcome(
        backend: &Arc<TuiAgentBackend>,
        app: &mut InteractiveApp,
        outcome: SlashOutcome,
        picker: &mut Option<(Picker, SelectModal)>,
        text_modal: &mut Option<TextModal>,
        quit: &mut bool,
    ) {
        let outcome = if outcome == SlashOutcome::ConfirmUndo {
            confirmation("Undo file changes since the last message?", "undo")
        } else {
            outcome
        };
        match outcome {
            SlashOutcome::Help => {
                app.renderer.help();
                app.sync_log();
            }
            SlashOutcome::Status(rows) => {
                app.renderer.status(rows);
                app.sync_log();
            }
            SlashOutcome::Diff { files, patch, since } => {
                app.renderer.diff(files, patch, since);
                app.sync_log();
            }
            SlashOutcome::Quit => *quit = true,
            SlashOutcome::Silent => {}
            SlashOutcome::Said(text) => {
                for line in text.lines() {
                    app.renderer.info(line);
                }
                app.sync_log();
            }
            SlashOutcome::Lines(lines) => {
                for (line, kind) in lines {
                    app.renderer.info_styled(&line, kind);
                }
                app.sync_log();
            }
            SlashOutcome::Prefill(text) => app.prefill(&text),
            SlashOutcome::Pick(pick) => {
                let models = pick.kind == "model";
                let mut modal = SelectModal::new(pick.title.clone(), pick.rows.clone())
                    .subtitle(pick.subtitle.clone())
                    .initial(pick.initial)
                    .keys(pick.keys.clone());
                if !pick.filterable {
                    modal = modal.unfiltered();
                }
                if let Some((label, detail)) = &pick.typed {
                    modal = modal.typed(label.clone(), detail.clone());
                }
                for (key, name) in &pick.actions {
                    modal = modal.action(*key, name.clone());
                }
                *picker = Some((pick, modal));
                if models {
                    if let Some(providers) = backend.refresh_models(false) {
                        show_models_with(backend, picker, &providers);
                    }
                }
            }
            SlashOutcome::ResetSession(text) => {
                app.composer.forget_inputs();
                restore_conversation(backend, app, true);
                app.renderer.info_styled(&text, "dim");
                app.sync_log();
            }
            SlashOutcome::Ask(modal) => *text_modal = Some(modal),
            SlashOutcome::EditContext => app.edit_context = true,
            SlashOutcome::Copy(text, said) => {
                let written = copy_to_clipboard_async(text).await;
                app.renderer.info_styled(
                    &if written {
                        said
                    } else {
                        format!("{said} · the clipboard could not be reached")
                    },
                    "dim",
                );
                app.sync_log();
            }
            SlashOutcome::ConfirmUndo => unreachable!("converted into a confirmation picker"),
            SlashOutcome::Banner => {
                let cwd = backend.inner.cwd.clone();
                app.set_attachment_context(Some(cwd), &backend.current_cfg());
                show_banner(backend, app);
                app.sync_log();
            }
        }
    }

    /// Re-read the settings a slash command may have changed (/theme, /thinking, /vim, /mouse, context_bar) into
    /// the app, so the next drawn frame shows them.
    fn refresh_app_settings(app: &mut InteractiveApp) {
        let Ok(settings) = session::read_settings() else { return };
        app.footer.style = match settings.get("footer_style").and_then(Value::as_str) {
            Some("minimal") => FooterStyle::Minimal,
            Some("compact") => FooterStyle::Compact,
            _ => FooterStyle::Detailed,
        };
        app.set_turn_stats(match settings.get("turn_stats").and_then(Value::as_str) {
            Some("off") => TurnStats::Off,
            Some("detailed") => TurnStats::Detailed,
            _ => TurnStats::Compact,
        });
        let theme = settings.get("theme").and_then(Value::as_str).unwrap_or("auto");
        if let Some(theme) = Theme::parse(theme) {
            if app.theme != theme {
                app.apply_theme(theme);
            }
            app.theme_setting = theme.as_str().to_string();
        } else {
            app.theme_setting = "auto".to_string();
        }
        app.set_thinking(tui_ui::Thinking::parse(
            settings
                .get("show_thinking")
                .and_then(Value::as_str)
                .unwrap_or("titles"),
        ));
        app.bar_kind = match settings.get("context_bar").and_then(Value::as_str) {
            Some("line") => drakon_tui::meter::MeterKind::Line,
            Some("block") => drakon_tui::meter::MeterKind::Block,
            _ => drakon_tui::meter::MeterKind::Wide,
        };
        let vim = settings.get("editor_mode").and_then(Value::as_str) == Some("vim");
        app.vim = vim;
        app.mouse = settings.get("mouse").and_then(Value::as_bool).unwrap_or(true);
        if settings.get("dragon") == Some(&Value::Bool(false)) {
            app.dragon = None;
        }
    }

    /// The model, effort, account and folder for the welcome. The renderer drops the extras as it reflows.
    fn show_banner(backend: &TuiAgentBackend, app: &mut InteractiveApp) {
        let view = backend.inner.view.lock().unwrap().clone();
        let provider = view
            .cfg
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or("openai-responses");
        let mut extras = Vec::new();
        let providers = connect::providers();
        match connect::current(&providers, &view.cfg) {
            Some(own) if own.problem.is_none() && !connect::on_plan(&own.config) => extras.push(own.name.clone()),
            _ => {
                if provider != "openai-responses" {
                    extras.push(provider.to_string());
                }
                let account = status::account_text(&view.cfg, &view.meta);
                let plan = account.split(" · Manage").next().unwrap_or("");
                extras.push(plan.strip_prefix("Using ").unwrap_or(plan).to_string());
            }
        }
        app.renderer
            .banner(&view.model, extras, &composer::short_path(&backend.inner.cwd));
    }

    async fn edit(
        session: &mut TerminalSession,
        app: &mut InteractiveApp,
        backend: &TuiAgentBackend,
        context: bool,
    ) -> Result<()> {
        let temp = tempfile::Builder::new().suffix(".md").tempfile()?;
        let path = if context {
            backend.session_dir().join("transcript.json")
        } else {
            temp.path().to_owned()
        };
        let before = if context {
            std::fs::read_to_string(&path).unwrap_or_default()
        } else {
            app.input.text()
        };
        if !context {
            std::fs::write(&path, &before)?;
        }
        let argv = tui_mod::editor_command(&path.to_string_lossy(), &before);
        if argv.is_empty() {
            app.renderer
                .notice("No editor configured · check $VISUAL or $EDITOR", "err");
            app.sync_log();
            return Ok(());
        }
        let mode = session.mode;
        session.leave(&[], 0)?;
        let status =
            tokio::task::spawn_blocking(move || std::process::Command::new(&argv[0]).args(&argv[1..]).status())
                .await
                .map_err(|err| std::io::Error::other(format!("editor task failed: {err}")))?;
        *session = TerminalSession::enter(mode)?;
        session.set_mouse(app.mouse)?;
        match status {
            Ok(code) if code.success() => match std::fs::read_to_string(path) {
                Ok(text) if !context => {
                    app.prefill(text.strip_suffix('\n').unwrap_or(&text));
                    app.suggest();
                }
                Ok(text) if text != before => app
                    .renderer
                    .info("Context edits will be checked before the next message."),
                Ok(_) => app.renderer.info("Context unchanged."),
                Err(err) => app.renderer.notice(&format!("Could not read edits: {err}"), "err"),
            },
            _ => app.renderer.notice("Editor failed · check $VISUAL or $EDITOR", "err"),
        }
        app.sync_log();
        Ok(())
    }

    /// Copy text to the clipboard: pbcopy, wl-copy or xclip when there is one (not over ssh), else OSC 52.
    fn copy_to_clipboard(text: &str) -> bool {
        use std::io::Write;
        let remote = std::env::var("SSH_CONNECTION").map(|v| !v.is_empty()).unwrap_or(false);
        if !remote {
            for cmd in [
                ["pbcopy"].as_slice(),
                ["wl-copy"].as_slice(),
                ["xclip", "-selection", "clipboard"].as_slice(),
            ] {
                if drakon_core::process::which(cmd[0]).is_some() {
                    if let Ok(mut child) = std::process::Command::new(cmd[0])
                        .args(&cmd[1..])
                        .stdin(std::process::Stdio::piped())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .spawn()
                    {
                        let wrote = if let Some(mut stdin) = child.stdin.take() {
                            stdin.write_all(text.as_bytes()).is_ok()
                        } else {
                            false
                        };
                        let ok = child.wait().map(|s| s.success()).unwrap_or(false);
                        if wrote && ok {
                            return true;
                        }
                    }
                }
            }
        }
        let encoded = composer::base64_encode(text.as_bytes());
        let mut out = std::io::stdout();
        out.write_all(format!("\x1b]52;c;{encoded}\x07").as_bytes())
            .and_then(|_| out.flush())
            .is_ok()
    }

    async fn copy_to_clipboard_async(text: String) -> bool {
        crate::headless::run_blocking(move || copy_to_clipboard(&text))
            .await
            .unwrap_or(false)
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_submitted_line(
        backend: &Arc<TuiAgentBackend>,
        app: &mut InteractiveApp,
        text: &str,
        picker: &mut Option<(Picker, SelectModal)>,
        text_modal: &mut Option<TextModal>,
        quit: &mut bool,
        sent: &mut Option<String>,
        status_cmd: &drakon_core::hooks::StatusLineCommand,
    ) {
        match app.classify(text) {
            SentLine::Message(message) => {
                if let Some(outcome) = (!backend.inner.is_busy()).then(|| backend.unconnected()).flatten() {
                    app.prefill(text);
                    apply_slash_outcome(backend, app, outcome, picker, text_modal, quit).await;
                    return;
                }
                // A skill named in the middle of the message adds its note to what the model gets.
                let expanded = if text.trim_start().starts_with('/') {
                    message.clone()
                } else {
                    let project = backend.current_cfg().get("project_instructions") != Some(&Value::Bool(false));
                    drakon_core::usercommands::expand_inline(
                        &backend.inner.cwd,
                        &message,
                        project,
                        &super::interactive_command_names(),
                    )
                };
                let shown = app.composer.expand_pastes(&message);
                let composed = app.composer.compose(&expanded, app.cwd.as_deref(), app.image_budget);
                let model_text = composed.text.clone();
                for note in &composed.problems {
                    app.renderer.info_styled(note, "warn");
                }
                let mut parts = Vec::new();
                for (_, bytes) in &composed.images {
                    let _ = drakon_core::timeline::store_image(&backend.session_dir(), bytes);
                    if let Some(part) = composer::image_part(bytes) {
                        parts.push(part);
                    }
                }
                if (composed.text.trim().is_empty() || !composed.problems.is_empty()) && parts.is_empty() {
                    app.prefill(text);
                    app.sync_log();
                    return;
                }
                if backend.inner.is_busy() {
                    app.queued.push(text.to_string());
                    backend.enqueue_and_spawn(PendingTurn {
                        text: model_text,
                        images: parts,
                        announced: false,
                        display: Some(text.to_owned()),
                    });
                } else {
                    // With attachments there is more to it than its text.
                    *sent = composed.labels.is_empty().then(|| text.to_string());
                    app.renderer.user_with_attachments(shown.trim(), &composed.labels);
                    if app.queued.is_empty() {
                        app.composer.forget_inputs();
                    }
                    app.turn_t0 = Instant::now();
                    app.sync_log();
                    backend.start_turn_with(composed.text, parts);
                }
                app.busy = true;
                app.stopping = false;
            }
            SentLine::Slash(parsed) => {
                if !parsed.known {
                    let expanded = drakon_core::usercommands::expand(
                        &backend.inner.cwd,
                        &parsed.line,
                        session::trust(&backend.inner.cwd) == Some(true),
                        &super::interactive_command_names(),
                    );
                    if let Some(message) = expanded {
                        if backend.inner.is_busy() {
                            app.queued.push(parsed.line.clone());
                            backend.queue_turn(message, parsed.line);
                            return;
                        }
                        app.observe(&RuntimeEvent::new(
                            "delivered",
                            Map::from_iter([("text".to_string(), Value::from(parsed.line.as_str()))]),
                        ));
                        app.busy = true;
                        app.stopping = false;
                        app.turn_t0 = Instant::now();
                        backend.start_turn(message);
                        return;
                    }
                    app.renderer.command(&parsed.line);
                    app.renderer.notice(
                        &format!(
                            "No command {}. /help lists them; a space first sends it to the model.",
                            parsed.name
                        ),
                        "warn",
                    );
                    app.sync_log();
                    return;
                }
                app.renderer.command(&parsed.line);
                if (backend.inner.is_busy() || app.shell.is_some()) && !tui_ui::BUSY_OK.contains(&parsed.name.as_str())
                {
                    app.prefill(&parsed.line);
                    let notice = format!(
                        "{} runs once the model is done; it is back in the input (esc stops the model)",
                        parsed.name
                    );
                    app.renderer.info_styled(&notice, "dim");
                    app.sync_log();
                    return;
                }
                let outcome = backend.handle_slash_async(&parsed.name, &parsed.arg).await;
                if parsed.name == "/theme" {
                    app.refresh_background = true;
                }
                apply_slash_outcome(backend, app, outcome, picker, text_modal, quit).await;
                refresh_app_settings(app);
                if matches!(parsed.name.as_str(), "/model" | "/effort") {
                    status_cmd.trigger();
                }
            }
            SentLine::Shell(shell_line) => {
                let share = !shell_line.starts_with("!!");
                let command = if share {
                    shell_line.trim_start_matches('!').trim()
                } else {
                    shell_line.trim_start_matches("!!").trim()
                };
                if command.is_empty() {
                    return;
                }
                if app.shell.is_some() {
                    app.prefill(text);
                    app.flash("Already running a shell command · Esc to stop", Instant::now());
                    return;
                }
                let cwd = backend.inner.workdir.lock().unwrap().clone();
                let command = command.to_owned();
                if !app.busy {
                    app.turn_t0 = Instant::now();
                }
                app.busy = true;
                app.shell = Some(command.clone());
                let worker = backend.clone();
                worker.inner.shell_cancel.store(false, Ordering::SeqCst);
                tokio::task::spawn_blocking(move || {
                    let (rc, output) = run_shell_interruptible(&worker, &command, &cwd);
                    worker.inner.emit(UiEvent::ShellFinished {
                        command,
                        share,
                        rc,
                        output,
                    });
                });
            }
        }
    }

    /// Ask whether the person trusts what is in `cwd` (first interactive start in a folder).
    fn ask_trust(cwd: &Path) -> bool {
        use std::io::{IsTerminal, Write};
        if !std::io::stdin().is_terminal() {
            return false;
        }
        println!("Do you trust the files in this folder?");
        println!("  {}", session::project_key(cwd));
        println!(
            "Either way, commands run with your permissions: Drakon has no sandbox. Use a container for code you do not trust."
        );
        print!("Trust this folder? [y/N] ");
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line).is_err() {
            return false;
        }
        let trusted = matches!(line.trim().to_lowercase().as_str(), "y" | "yes");
        let _ = session::set_trust(cwd, trusted);
        trusted
    }

    #[cfg(test)]
    pub(crate) mod test_support {
        use super::*;

        pub fn backend(
            session_dir: &Path,
            cwd: &Path,
        ) -> (Arc<TuiAgentBackend>, tokio::sync::mpsc::UnboundedReceiver<UiEvent>) {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let backend = Arc::new(TuiAgentBackend::new(session_dir, cwd, tx).expect("backend"));
            (backend, rx)
        }

        pub fn set_turn_hook<F>(backend: &Arc<TuiAgentBackend>, hook: F)
        where
            F: Fn(&str) -> (String, String) + Send + Sync + 'static,
        {
            *backend.inner.test_turn_hook.lock().unwrap() = Some(Arc::new(hook));
        }

        pub fn current_cfg(backend: &TuiAgentBackend) -> Map<String, Value> {
            backend.current_cfg()
        }

        pub fn start_turn(backend: &Arc<TuiAgentBackend>, message: &str) {
            backend.start_turn(message.to_string());
        }

        pub fn queue_turn(backend: &Arc<TuiAgentBackend>, message: &str) -> bool {
            backend.queue_turn(message.to_string(), message.to_string())
        }

        pub async fn undo(backend: &TuiAgentBackend) -> String {
            backend.undo_confirmed(true).await.unwrap_or_default()
        }

        pub fn is_busy(backend: &TuiAgentBackend) -> bool {
            backend.inner.is_busy()
        }

        pub fn take_back(backend: &TuiAgentBackend, text: &str) -> bool {
            backend.take_back(text)
        }

        pub fn handle_slash(backend: &Arc<TuiAgentBackend>, name: &str, arg: &str) -> SlashOutcome {
            backend.handle_slash(name, arg)
        }

        pub fn model_picker(backend: &TuiAgentBackend) -> Picker {
            backend.model_picker()
        }

        pub fn pick_model(backend: &TuiAgentBackend, value: &str) -> SlashOutcome {
            backend.pick_model(value)
        }

        pub fn refresh_view(backend: &TuiAgentBackend) {
            let agent = backend.inner.agent.lock().unwrap();
            backend.inner.set_view_from_agent(&agent);
        }

        pub fn status_payload(backend: &TuiAgentBackend) -> Map<String, Value> {
            super::status_payload(backend)
        }

        pub fn provider_name(backend: &TuiAgentBackend) -> String {
            backend.inner.agent.lock().unwrap().provider.name().to_string()
        }

        pub fn lock_agent(backend: &TuiAgentBackend) -> std::sync::MutexGuard<'_, Agent> {
            backend.inner.agent.lock().unwrap()
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::sync::atomic::Ordering;

        fn turn(text: &str) -> PendingTurn {
            PendingTurn {
                text: text.to_string(),
                images: Vec::new(),
                announced: false,
                display: Some(text.to_string()),
            }
        }

        #[test]
        fn the_queue_is_fifo_and_take_back_removes_only_waiting_messages() {
            let queue = TurnQueue::default();
            assert!(queue.push(turn("first")));
            assert_eq!(queue.next().unwrap().text, "first");
            assert!(queue.is_running());
            assert!(!queue.push(turn("second")));
            assert!(!queue.push(turn("third")));
            assert!(queue.take_back("third"));
            assert!(!queue.take_back("third"));
            assert!(!queue.take_back("first"), "a running message is not in the queue");
            assert_eq!(queue.next().unwrap().text, "second");
            assert!(queue.next().is_none());
            assert!(!queue.is_running());
            // A message pushed after the worker drained starts a new worker.
            assert!(queue.push(turn("fourth")));
            assert_eq!(queue.next().unwrap().text, "fourth");
            assert!(queue.next().is_none());
        }

        #[test]
        fn messages_pushed_while_workers_drain_are_never_stranded() {
            let queue = Arc::new(TurnQueue::default());
            let seen = Arc::new(Mutex::new(Vec::<String>::new()));
            let per_thread = 200;
            let threads = 4;
            let mut handles = Vec::new();
            for t in 0..threads {
                let queue = queue.clone();
                let seen = seen.clone();
                handles.push(std::thread::spawn(move || {
                    for i in 0..per_thread {
                        let message = format!("t{t}-{i}");
                        if queue.push(turn(&message)) {
                            // This thread owns the worker: drain until the queue is empty. A push that lands
                            // right after the drain starts a worker of its own under the same lock.
                            while let Some(next) = queue.next() {
                                seen.lock().unwrap().push(next.text);
                            }
                        }
                        if i % 7 == 0 {
                            std::thread::yield_now();
                        }
                    }
                }));
            }
            for handle in handles {
                handle.join().unwrap();
            }
            let mut seen = seen.lock().unwrap().clone();
            let mut expected: Vec<String> = (0..threads)
                .flat_map(|t| (0..per_thread).map(move |i| format!("t{t}-{i}")))
                .collect();
            assert_eq!(seen.len(), expected.len(), "every message ran exactly once");
            seen.sort();
            expected.sort();
            assert_eq!(seen, expected);
        }

        #[test]
        fn a_single_worker_keeps_pulling_until_the_queue_is_empty() {
            let queue = Arc::new(TurnQueue::default());
            let seen = Arc::new(Mutex::new(Vec::<String>::new()));
            let queue_for_worker = queue.clone();
            let seen_for_worker = seen.clone();
            let active = Arc::new(std::sync::atomic::AtomicUsize::new(1));
            let active_worker = active.clone();
            let worker = std::thread::spawn(move || {
                while active_worker.load(Ordering::SeqCst) > 0 {
                    if let Some(next) = queue_for_worker.next() {
                        seen_for_worker.lock().unwrap().push(next.text);
                    } else {
                        std::thread::yield_now();
                    }
                }
            });
            // Push messages one at a time while the worker repeatedly drains the queue.
            let producer_queue = queue.clone();
            for i in 0..1000 {
                let message = format!("m{i}");
                let _ = producer_queue.push(turn(&message));
                if i % 3 == 0 {
                    std::thread::yield_now();
                }
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            while seen.lock().unwrap().len() < 1000 && Instant::now() < deadline {
                std::thread::yield_now();
            }
            active.store(0, Ordering::SeqCst);
            worker.join().unwrap();
            let got = seen.lock().unwrap().clone();
            assert_eq!(got.len(), 1000, "no message was stranded: {got:?}");
            assert_eq!(got[0], "m0");
            assert_eq!(got[999], "m999");
        }
    }
}

/// Run the interactive session (feature `tui`) or explain that this build lacks it.
#[cfg(feature = "tui")]
pub async fn run_interactive(
    cwd: &std::path::Path,
    cli: &crate::args::Cli,
    overrides: serde_json::Map<String, serde_json::Value>,
) -> i32 {
    interactive::run_interactive(cwd, cli, overrides).await
}

#[cfg(not(feature = "tui"))]
pub async fn run_interactive(
    _cwd: &std::path::Path,
    _cli: &crate::args::Cli,
    _overrides: serde_json::Map<String, serde_json::Value>,
) -> i32 {
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() {
        eprintln!("The interactive session needs a terminal; use `drakon -p \"<task>\"` for scripts.");
    } else {
        eprintln!("This Drakon binary was built without the `tui` feature.");
    }
    2
}
