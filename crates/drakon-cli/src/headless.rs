//! Headless `-p` mode: one task, activity on stderr, the model's final reply on stdout.
//! With `--json`, one JSON object per line on stdout instead.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use drakon_core::hooks;
use drakon_core::session::{self, CreateOptions};
use drakon_core::usercommands;
use drakon_runtime::agent::Agent;
use drakon_runtime::RuntimeEvent;
use serde_json::{json, Map, Value};

use crate::tui_bridge::interactive_command_names;

/// Schema version of the `-p --json` event stream.
pub const JSON_SCHEMA: i64 = 1;

/// Message printed on stderr when headless runs in an untrusted folder that has project instructions/skills.
pub const UNTRUSTED_HEADLESS: &str =
    "This folder is not trusted, so its AGENTS.md and project skills are left out. To load them, run \
     `drakon` here once and trust the folder.";

/// Run blocking work off the Tokio worker while preserving the active `$DRAKON_HOME`.
pub(crate) async fn run_blocking<F, T>(f: F) -> Result<T, tokio::task::JoinError>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let home = drakon_core::home::drakon_home();
    tokio::task::spawn_blocking(move || drakon_core::home::with_home_override(home, f)).await
}

/// Apply non-bound CLI overrides (`-m`, `-e`, `--max-turns`, ...) to a resumed session config,
/// updating model-derived defaults before fitting the requested reasoning effort.
pub(crate) fn apply_resumed_overrides(cfg: &mut Map<String, Value>, overrides: &Map<String, Value>) {
    if let Some(v) = overrides.get("model") {
        if let Some(m) = v.as_str() {
            let snapshot = cfg.clone();
            if let Ok(changes) = session::model_changes(&snapshot, m) {
                for (ck, cv) in changes {
                    cfg.insert(ck, cv);
                }
            }
        }
        cfg.insert("model".into(), v.clone());
    }
    if let Some(v) = overrides.get("reasoning_effort") {
        let snapshot = cfg.clone();
        let fitted = session::fit_effort(v.clone(), &session::model_efforts(&snapshot).unwrap_or_default());
        cfg.insert("reasoning_effort".into(), fitted);
    }
    for (k, v) in overrides {
        if !matches!(
            k.as_str(),
            "provider" | "api_base" | "api_key_env" | "model" | "reasoning_effort"
        ) {
            cfg.insert(k.clone(), v.clone());
        }
    }
}

fn cleanup_new_session(session_dir: &Path) {
    let _ = std::fs::remove_dir_all(session_dir);
    let _ = std::fs::remove_dir_all(drakon_runtime::calltrace::trace_dir(session_dir));
}

/// Build the override map from top-level CLI flags.
pub fn overrides_from_cli(
    model: Option<&str>,
    effort: Option<&str>,
    provider: Option<&str>,
    api_base: Option<&str>,
    api_key_env: Option<&str>,
    max_turns: Option<i64>,
) -> Map<String, Value> {
    let mut out = Map::new();
    let mut put = |k: &str, v: Option<&str>| {
        if let Some(s) = v {
            if !s.is_empty() {
                out.insert(k.to_string(), Value::from(s));
            }
        }
    };
    put("model", model);
    put("reasoning_effort", effort);
    put("provider", provider);
    put("api_base", api_base);
    put("api_key_env", api_key_env);
    if let Some(n) = max_turns {
        out.insert("max_turns".into(), Value::from(n));
    }
    out
}

/// Headless observer: JSONL to stdout when `json_out` is given, else activity to stderr.
#[derive(Clone)]
struct HeadlessObserver {
    json_out: Option<Arc<Mutex<Box<dyn Write + Send>>>>,
    quiet: bool,
}

impl HeadlessObserver {
    fn emit_json(&self, value: &Value) {
        if let Some(out) = &self.json_out {
            if let Ok(mut w) = out.lock() {
                let _ = writeln!(w, "{}", serde_json::to_string(value).unwrap_or_default());
                let _ = w.flush();
            }
        }
    }

    fn handle(&self, event: &RuntimeEvent) {
        let kind = event.kind.as_str();
        let data = &event.data;
        match kind {
            "stream" => {
                let name = data.get("event").and_then(Value::as_str).unwrap_or("");
                let inner = data.get("data").cloned().unwrap_or(Value::Null);
                let delta = inner.get("delta").and_then(Value::as_str).unwrap_or("");
                match name {
                    "response.output_text.delta" => {
                        self.emit_json(&json!({"type": "text", "delta": delta}));
                    }
                    "response.reasoning_summary_text.delta" => {
                        self.emit_json(&json!({"type": "reasoning", "delta": delta}));
                    }
                    _ => {}
                }
            }
            "model_call" => {
                self.emit_json(&json!({"type": "model_call", "turn": data.get("turn")}));
            }
            "tool_start" => {
                let name = data.get("name").and_then(Value::as_str).unwrap_or("");
                let args = data.get("args").cloned().unwrap_or(Value::Null);
                self.emit_json(&json!({"type": "tool_start", "name": name, "args": args}));
                if self.json_out.is_none() && !self.quiet && name == "bash" {
                    let cmd = args
                        .get("command")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .lines()
                        .next()
                        .unwrap_or("");
                    eprintln!("$ {cmd}");
                }
            }
            "tool_end" => {
                let name = data.get("name").and_then(Value::as_str).unwrap_or("");
                let result = data
                    .get("result")
                    .map(|r| match r {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    })
                    .unwrap_or_default();
                self.emit_json(&json!({"type": "tool_end", "name": name, "result": result}));
            }
            "transcript_edit" => {
                let mut obj = Map::new();
                obj.insert("type".into(), Value::from("context_edit"));
                for (k, v) in data {
                    obj.insert(k.clone(), v.clone());
                }
                self.emit_json(&Value::Object(obj));
            }
            "retry" | "notice" | "compaction_start" | "compaction" | "compaction_failed" => {
                if let Some(text) = data.get("message").and_then(Value::as_str) {
                    if kind == "notice" && self.json_out.is_none() && !self.quiet {
                        eprintln!("{text}");
                    }
                }
                let mut obj = Map::new();
                obj.insert("type".into(), Value::from(kind));
                for (k, v) in data {
                    obj.insert(k.clone(), v.clone());
                }
                self.emit_json(&Value::Object(obj));
            }
            _ => {}
        }
    }
}

/// Run one headless session from `drakon -p`.
#[allow(clippy::too_many_arguments)]
pub async fn run_print(
    task: &str,
    cwd: &Path,
    overrides: Map<String, Value>,
    as_json: bool,
    cont: bool,
    resume: Option<&str>,
    fork: bool,
    no_project: bool,
    quiet: bool,
) -> i32 {
    let task = if task.trim() == "-" {
        let mut buf = String::new();
        let _ = io::Read::read_to_string(&mut io::stdin(), &mut buf);
        buf
    } else {
        task.to_string()
    };
    if task.trim().is_empty() {
        eprintln!("No task: give it after -p, or use `-p -` and write it to standard input.");
        return 2;
    }

    let mut session_dir: Option<PathBuf> = None;
    if let Some(prefix) = resume {
        if !prefix.is_empty() {
            session_dir = session::find(prefix);
            if session_dir.is_none() {
                eprintln!("No single session matches {prefix:?} (see `drakon sessions --all`).");
                return 2;
            }
        }
    }
    if session_dir.is_none() && (cont || resume.is_some()) {
        let found = session::for_cwd(cwd, false);
        if let Some(first) = found.first() {
            session_dir = first.get("path").and_then(Value::as_str).map(PathBuf::from);
        } else {
            eprintln!("No earlier session in this directory; starting a new one.");
        }
    }

    if let Some(mut d) = session_dir {
        if fork {
            d = match session::fork(&d, session::ForkOptions::default()) {
                Ok(forked) => forked,
                Err(err) => {
                    eprintln!("Could not fork session: {err}");
                    return 1;
                }
            };
        }
        let bound = ["provider", "api_base", "api_key_env"]
            .iter()
            .filter(|k| overrides.contains_key(**k))
            .copied()
            .collect::<Vec<_>>();
        if !bound.is_empty() {
            let flags = bound
                .iter()
                .map(|k| format!("--{}", k.replace('_', "-")))
                .collect::<Vec<_>>()
                .join(", ");
            eprintln!("Ignored for a resumed session: {flags}.");
        }
        let mut filtered = overrides.clone();
        for k in &bound {
            filtered.remove(*k);
        }
        let (rc, summary) = run_headless(&d, as_json, Some(task.trim().to_string()), filtered, quiet).await;
        if !summary.is_empty() {
            if rc == 0 {
                println!("{summary}");
            } else {
                eprintln!("{summary}");
            }
        }
        return rc;
    }

    // New session.
    let trusted = session::trust(cwd) == Some(true);
    if !trusted
        && (!session::project_files(cwd).is_empty() || session::skills(cwd, true) != session::skills(cwd, false))
    {
        eprintln!("{UNTRUSTED_HEADLESS}");
    }
    let opts = CreateOptions {
        interactive: false,
        overrides: Some(overrides.clone()),
        project: !no_project,
        worktree: None,
    };
    let d = match session::create(Some(cwd.to_path_buf()), opts) {
        Ok(d) => d,
        Err(err) => {
            eprintln!("Could not create session: {err}");
            return 2;
        }
    };

    // Check credentials before any request, after the session config is loaded.
    let mut agent = match Agent::new(&d) {
        Ok(a) => a,
        Err(err) => {
            cleanup_new_session(&d);
            eprintln!("Could not open session: {err}");
            return 2;
        }
    };
    if let Err(err) = agent.load_config() {
        cleanup_new_session(&d);
        eprintln!("Could not load config: {err}");
        return 2;
    }
    if let Some(problem) = drakon_core::connected::credentials_problem(&agent.cfg) {
        cleanup_new_session(&d);
        eprintln!("{problem}");
        if as_json {
            println!("{}", json!({"type": "result", "status": "error", "summary": problem}));
        }
        return 2;
    }

    let expanded = usercommands::expand(cwd, task.trim(), trusted, &interactive_command_names())
        .unwrap_or_else(|| task.trim().to_string());
    let ctx = session::context_block(cwd, 40_000, trusted, None);
    let task_path = d.join("task.md");
    if let Err(err) = std::fs::write(&task_path, format!("{ctx}{expanded}\n")) {
        cleanup_new_session(&d);
        eprintln!("Could not write task.md: {err}");
        return 2;
    }

    let (rc, summary) = run_headless(&d, as_json, None, Map::new(), quiet).await;
    if !summary.is_empty() {
        if rc == 0 {
            println!("{summary}");
        } else {
            eprintln!("{summary}");
        }
    }
    rc
}

/// What ends a headless turn early: Ctrl-C in production, a test channel offline.
type HeadlessSignal = std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>>;

/// Run a session without the interface. If *message* is `Some`, resume and submit it as the next message;
/// otherwise run `task.md` via `Agent::run()`.
pub async fn run_headless(
    session_dir: &Path,
    as_json: bool,
    message: Option<String>,
    overrides: Map<String, Value>,
    quiet: bool,
) -> (i32, String) {
    let signal: HeadlessSignal = Box::pin(async { tokio::signal::ctrl_c().await.is_ok() });
    run_headless_signalled(session_dir, as_json, message, overrides, quiet, signal).await
}

/// Run a headless session whose interrupt comes from a test channel instead of the process's SIGINT.
#[cfg(test)]
pub(crate) async fn run_headless_with_cancel(
    session_dir: &Path,
    as_json: bool,
    message: Option<String>,
    overrides: Map<String, Value>,
    quiet: bool,
    cancel: tokio::sync::oneshot::Receiver<()>,
) -> (i32, String) {
    let signal: HeadlessSignal = Box::pin(async move { cancel.await.is_ok() });
    run_headless_signalled(session_dir, as_json, message, overrides, quiet, signal).await
}

async fn run_headless_signalled(
    session_dir: &Path,
    as_json: bool,
    message: Option<String>,
    overrides: Map<String, Value>,
    quiet: bool,
    signal: HeadlessSignal,
) -> (i32, String) {
    let started = std::time::Instant::now();
    let mut agent = match Agent::new(session_dir) {
        Ok(a) => a,
        Err(err) => return (1, err.to_string()),
    };
    agent.log_to_stderr = false;

    let saved_cfg: Map<String, Value> = std::fs::read_to_string(session_dir.join("config.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let workdir = saved_cfg
        .get("workdir")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

    attach_hooks(&mut agent, session_dir, &workdir);
    {
        let sdir = session_dir.to_path_buf();
        let wdir = workdir.clone();
        let _ = run_blocking(move || hooks::on_session_start(&sdir, &wdir)).await;
    }

    let json_out = if as_json {
        Some(Arc::new(Mutex::new(Box::new(io::stdout()) as Box<dyn Write + Send>)))
    } else {
        None
    };
    let observer = HeadlessObserver {
        json_out: json_out.clone(),
        quiet,
    };
    let obs_for_agent = observer.clone();
    agent.observer = Some(Arc::new(move |event: RuntimeEvent| {
        obs_for_agent.handle(&event);
    }));

    if as_json {
        let id = session_dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        observer.emit_json(&json!({
            "type": "session",
            "schema": JSON_SCHEMA,
            "id": id,
            "path": session_dir.to_string_lossy(),
            "version": drakon_runtime::VERSION,
            "resumed": message.is_some(),
        }));
    }

    // Cancel the running turn on Ctrl-C/SIGINT (or the test signal).
    let cancel_handle = agent.cancel_handle();
    let signal_task = tokio::spawn(async move {
        if signal.await {
            cancel_handle();
        }
    });

    let resume_msg = match message {
        Some(msg) => {
            let started_agent = match run_blocking(move || {
                let res = agent.start().map_err(|e| e.to_string());
                drakon_core::prices::update_session(&mut agent, true);
                (agent, res)
            })
            .await
            {
                Ok((started_agent, Ok(_))) => started_agent,
                Ok((_, Err(err))) => {
                    signal_task.abort();
                    return (1, err);
                }
                Err(err) => {
                    signal_task.abort();
                    return (1, format!("headless start failed: {err}"));
                }
            };
            agent = started_agent;
            apply_resumed_overrides(&mut agent.cfg, &overrides);
            if let Some(problem) = drakon_core::connected::credentials_problem(&agent.cfg) {
                if as_json {
                    observer.emit_json(&json!({
                        "type": "result",
                        "status": "error",
                        "summary": problem,
                        "session": session_dir.to_string_lossy(),
                    }));
                } else {
                    eprintln!("{problem}");
                }
                signal_task.abort();
                return (2, String::new());
            }
            let trusted = agent
                .cfg
                .get("project_instructions")
                .map(|v| v.as_bool().unwrap_or(true))
                .unwrap_or(true);
            let expanded = usercommands::expand(&workdir, &msg, trusted, &interactive_command_names()).unwrap_or(msg);
            Some(expanded)
        }
        None => None,
    };

    // Run blocking Agent work off the async worker thread.
    let via_submit = resume_msg.is_some();
    let join = run_blocking(move || {
        let outcome = if let Some(msg) = resume_msg {
            agent.submit_with(&msg, None, true, false)
        } else {
            agent.run().map(|rc| {
                let status = agent
                    .meta
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("done")
                    .to_string();
                let summary = agent
                    .meta
                    .get("finish_summary")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let _ = rc;
                (status, summary)
            })
        };
        (agent, outcome)
    });
    let joined = join.await;
    signal_task.abort();

    let (mut agent, outcome) = match joined {
        Ok(pair) => pair,
        Err(err) => return (1, format!("headless task failed: {err}")),
    };

    let (status, summary, mut rc) = match outcome {
        Ok((status, summary)) => {
            let rc = if matches!(status.as_str(), "error" | "stopped_usage_limit") {
                1
            } else {
                0
            };
            (status, summary, rc)
        }
        Err(drakon_runtime::RuntimeError::Cancelled) => {
            // Agent::submit already tidied the stopped turn itself under the session lock; Agent::run leaves it
            // to the caller, so calling interrupted() here would duplicate the note and the journal entry.
            if !via_submit {
                let _ = agent.interrupted();
            }
            let _ = agent.finish("interrupted", "interrupted by the user");
            ("interrupted".to_string(), "interrupted by the user".to_string(), 130)
        }
        Err(drakon_runtime::RuntimeError::NeedLogin(msg)) => {
            let _ = agent.finish("error", &msg);
            ("error".to_string(), msg, 1)
        }
        Err(err) => {
            let msg = err.to_string();
            let _ = agent.finish("error", &msg);
            ("error".to_string(), msg, 1)
        }
    };
    if status == "interrupted" {
        rc = 130;
    }
    // Run the post_turn hook (with how long the turn took, as the interactive session reports it).
    let elapsed_s = started.elapsed().as_secs() as i64;
    {
        let payload = Map::from_iter([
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
            ("elapsed_s".to_string(), Value::from(elapsed_s)),
        ]);
        let wdir = workdir.clone();
        let _ = run_blocking(move || hooks::run_event("post_turn", &payload, Some(&wdir), false)).await;
    }

    if as_json {
        let meta = &agent.meta;
        let usage = json!({
            "model_calls": meta.get("model_calls"),
            "tool_calls": meta.get("tool_calls"),
            "input_tokens": meta.get("input_tokens"),
            "cached_tokens": meta.get("cached_tokens"),
            "cache_write_tokens": meta.get("cache_write_tokens"),
            "output_tokens": meta.get("output_tokens"),
            "cost_usd": meta.get("spent_usd"),
        });
        observer.emit_json(&json!({
            "type": "result",
            "status": status,
            "summary": summary,
            "session": session_dir.to_string_lossy(),
            "model": agent.cfg.get("model"),
            "usage": usage,
        }));
        return (rc, String::new());
    }

    if !quiet {
        let status_text = crate::status::status_text(&agent);
        eprintln!("{status_text} · {status} · session {}", session_dir.display());
    }
    (rc, summary)
}

/// Attach `pre_bash`/`post_bash` user hooks to *agent*.
pub fn attach_hooks(agent: &mut Agent, session_dir: &Path, cwd: &Path) {
    let sdir = session_dir.to_path_buf();
    let wdir = cwd.to_path_buf();
    agent.pre_bash_hook = Some(Arc::new(move |command: &str| hooks::pre_bash(&sdir, &wdir, command)));
    let sdir = session_dir.to_path_buf();
    let wdir = cwd.to_path_buf();
    agent.post_bash_hook = Some(Arc::new(move |command: &str, exit_code: i32, duration_s: f64| {
        hooks::post_bash(&sdir, &wdir, command, exit_code as i64, duration_s);
    }));
}
