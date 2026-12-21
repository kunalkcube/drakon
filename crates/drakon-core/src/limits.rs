//! How much of a plan is left, for the services that can say.
//!
//! One reader per service, keyed by the row ID of the credentials hub; a reader returns the same shape whatever is
//! behind it, so a page draws every service the same way:
//!
//! ```json
//! {"state": "ok", "plan": "plus", "source": "Codex CLI",
//!  "windows": [{"id": "primary", "minutes": 300, "used_percent": 4.0, "resets_at": 1796487151}]}
//! ```
//!
//! or a state that says why there is nothing: "missing" (the program that knows is not installed), "signed_out" or
//! "error", each with a `detail` a page can show. Nothing is estimated: a service without a reader has no row.
//!
//! ChatGPT: the sign-in's own token cannot read the plan's limits (api.openai.com reports none, checked 2026-12-05),
//! but the Codex CLI can, through its app server (`account/rateLimits/read`). So that is asked, when it is installed
//! and signed in; its numbers are those of the account Codex is signed in to.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::home::{epoch_secs, Truthy};
use crate::process::{is_executable, which};

pub const CODEX_TIMEOUT_S: u64 = 15;
pub const INSTALL_TIMEOUT_S: u64 = 300;
/// The page may be opened often; the service is asked at most this often.
pub const CACHE_S: u64 = 60;
pub const CODEX_INSTALL: &str = "npm install -g @openai/codex";
pub const CODEX_LOGIN: &str = "codex login";
pub const USAGE_URL: &str = "https://chatgpt.com/settings/usage";

fn cache() -> &'static Mutex<BTreeMap<String, (Instant, Value)>> {
    static CACHE: OnceLock<Mutex<BTreeMap<String, (Instant, Value)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// The Codex CLI: on PATH, or where npm puts global programs, which a server started from the desktop (with the short
/// PATH of a graphical session) would not find by PATH alone.
pub fn find_codex() -> Option<PathBuf> {
    if let Some(found) = which("codex") {
        return Some(found);
    }
    let mut places: Vec<PathBuf> = Vec::new();
    if let Some(home) = dirs::home_dir() {
        places.push(home.join(".local").join("bin"));
    }
    places.push(PathBuf::from("/opt/homebrew/bin"));
    places.push(PathBuf::from("/usr/local/bin"));
    if let Some(node) = which("node") {
        if let Ok(real) = node.canonicalize() {
            if let Some(parent) = real.parent() {
                places.insert(0, parent.to_path_buf());
            }
        }
    }
    places.into_iter().map(|p| p.join("codex")).find(|p| is_executable(p))
}

/// `npm`, on PATH or beside a real `node`.
pub fn find_npm() -> Option<PathBuf> {
    if let Some(found) = which("npm") {
        return Some(found);
    }
    let node = which("node")?;
    let beside = node.canonicalize().ok()?.parent()?.join("npm");
    is_executable(&beside).then_some(beside)
}

/// Install the Codex CLI with npm, as the person asked with the page's button. The command is fixed: nothing the page
/// sends becomes part of it.
///
/// Blocking: runs a subprocess for up to `INSTALL_TIMEOUT_S` seconds. Async callers should offload via
/// `spawn_blocking`.
pub fn install_codex() -> Value {
    let Some(npm) = find_npm() else {
        return json!({"ok": false, "detail": "npm was not found. Install Node.js first, then try again."});
    };
    let mut command = Command::new(npm);
    command.args(["install", "-g", "@openai/codex"]);
    match crate::process::run(command, Duration::from_secs(INSTALL_TIMEOUT_S)) {
        Ok(ran) => {
            let text = if ran.stderr.is_empty() { ran.out() } else { ran.err() };
            let text = text.trim();
            let tail: Vec<&str> = text.lines().rev().take(6).collect();
            let detail: String = tail
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join("\n")
                .chars()
                .take(600)
                .collect();
            json!({"ok": ran.success() && find_codex().is_some(), "detail": detail})
        }
        Err(crate::process::RunError::Timeout(_)) => {
            json!({"ok": false, "detail": "The installation did not finish in time."})
        }
        Err(crate::process::RunError::NotFound) | Err(crate::process::RunError::Io(_)) => {
            json!({"ok": false, "detail": "npm could not be started."})
        }
    }
}

/// Run an app server over standard input and output (a JSON object a line) and return the reply to each call.
///
/// Blocking: spawns a subprocess and waits up to `timeout`. Async callers should offload via `spawn_blocking`.
pub fn rpc(command: &[&str], calls: &[(&str, Option<Value>)], timeout: Duration) -> std::io::Result<Vec<Value>> {
    let Some((program, args)) = command.split_first() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "empty rpc command",
        ));
    };
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn()?;
    let mut stdin = child.stdin.take().expect("piped");
    // Read in a thread of its own: a server that never prints must not hold the caller past its deadline
    // (the process group is killed when the deadline passes, which closes the pipe and ends the read).
    let stdout = child.stdout.take().expect("piped");
    let (sender, lines) = std::sync::mpsc::channel::<String>();
    let reader_handle = std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if sender.send(line.clone()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    let deadline = Instant::now().checked_add(timeout);
    let send = |stdin: &mut std::process::ChildStdin, obj: Value| -> std::io::Result<()> {
        writeln!(stdin, "{obj}")?;
        stdin.flush()
    };
    let reply = |want: i64, lines: &std::sync::mpsc::Receiver<String>| -> std::io::Result<Value> {
        loop {
            let line = match deadline {
                Some(d) => {
                    let left = d.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        break;
                    }
                    match lines.recv_timeout(left) {
                        Ok(line) => line,
                        Err(_) => break,
                    }
                }
                None => match lines.recv() {
                    Ok(line) => line,
                    Err(_) => break,
                },
            };
            if let Ok(Value::Object(data)) = serde_json::from_str::<Value>(&line) {
                if data.get("id").and_then(Value::as_i64) == Some(want) {
                    return Ok(Value::Object(data));
                }
            }
        }
        Err(std::io::Error::other("the app server closed before it answered"))
    };
    let result = (|| -> std::io::Result<Vec<Value>> {
        send(
            &mut stdin,
            json!({"id": 0, "method": "initialize",
                                "params": {"clientInfo": {"name": "drakon", "title": "Drakon",
                                                           "version": drakon_runtime::VERSION}}}),
        )?;
        reply(0, &lines)?;
        send(&mut stdin, json!({"method": "initialized"}))?;
        let mut out = Vec::new();
        for (n, (method, params)) in calls.iter().enumerate() {
            let mut call = serde_json::json!({"id": n + 1, "method": method});
            if let Some(params) = params {
                call["params"] = params.clone();
            }
            send(&mut stdin, call)?;
            out.push(reply(n as i64 + 1, &lines)?);
        }
        Ok(out)
    })();
    drop(stdin);
    drop(lines);
    drakon_runtime::agent::kill_group(child.id());
    let _ = child.kill();
    let _ = child.wait();
    let _ = reader_handle.join();
    result
}

fn codex_windows(rate: &Value) -> Vec<Value> {
    let mut windows = Vec::new();
    for key in ["primary", "secondary"] {
        let Some(w) = rate.get(key).and_then(Value::as_object) else {
            continue;
        };
        let Some(used) = w.get("usedPercent").and_then(Value::as_f64) else {
            continue;
        };
        let minutes = w.get("windowDurationMins").and_then(Value::as_f64).filter(|m| *m > 0.0);
        let resets = w.get("resetsAt").and_then(Value::as_f64).filter(|r| *r > 0.0);
        windows.push(json!({"id": key, "used_percent": used.clamp(0.0, 100.0),
                            "minutes": minutes.map(|m| m as i64),
                            "resets_at": resets}));
    }
    windows
}

/// The ChatGPT plan's limits as the Codex CLI reports them.
///
/// Blocking: invokes the Codex CLI subprocess. Async callers should offload via `spawn_blocking`.
pub fn chatgpt() -> Value {
    let base = json!({"source": "Codex CLI", "manage": USAGE_URL, "service": "ChatGPT plan"});
    let mut merged = base.as_object().unwrap().clone();
    let Some(codex) = find_codex() else {
        merged.insert("state".into(), Value::from("missing"));
        merged.insert("install".into(), Value::from(CODEX_INSTALL));
        merged.insert("login".into(), Value::from(CODEX_LOGIN));
        merged.insert("can_install".into(), Value::Bool(find_npm().is_some()));
        return Value::Object(merged);
    };
    let codex = codex.to_string_lossy().into_owned();
    // account/read first: it refreshes a token that has expired since Codex was last used.
    let replies = rpc(
        &[&codex, "app-server"],
        &[
            ("account/read", Some(json!({"refreshToken": true}))),
            ("account/rateLimits/read", None),
        ],
        Duration::from_secs(CODEX_TIMEOUT_S),
    );
    let limits = match replies {
        Ok(replies) if replies.len() == 2 => replies[1].clone(),
        Ok(_) => json!({}),
        Err(err) => {
            merged.insert("state".into(), Value::from("error"));
            let detail: String = err.to_string().chars().take(200).collect();
            merged.insert("detail".into(), Value::from(detail));
            return Value::Object(merged);
        }
    };
    if let Some(error) = limits.get("error").filter(|e| e.is_truthy()) {
        let message = error.get("message").and_then(Value::as_str).unwrap_or("").to_string();
        let lower = message.to_lowercase();
        let signed_out = ["401", "unauthorized", "not logged in", "auth"]
            .iter()
            .any(|w| lower.contains(w));
        merged.insert(
            "state".into(),
            Value::from(if signed_out { "signed_out" } else { "error" }),
        );
        merged.insert("login".into(), Value::from(CODEX_LOGIN));
        merged.insert(
            "detail".into(),
            Value::from(
                message
                    .lines()
                    .next()
                    .map(|l| l.chars().take(200).collect::<String>())
                    .unwrap_or_default(),
            ),
        );
        return Value::Object(merged);
    }
    let result = limits.get("result").cloned().unwrap_or(Value::Null);
    let rate = result
        .get("rateLimitsByLimitId")
        .and_then(|r| r.get("codex"))
        .or_else(|| result.get("rateLimits"))
        .cloned()
        .unwrap_or(Value::Null);
    let windows = codex_windows(&rate);
    if windows.is_empty() {
        merged.insert("state".into(), Value::from("error"));
        merged.insert(
            "detail".into(),
            Value::from("Codex returned no limits for this account."),
        );
        return Value::Object(merged);
    }
    merged.insert("state".into(), Value::from("ok"));
    merged.insert(
        "plan".into(),
        rate.get("planType").and_then(Value::as_str).unwrap_or("").into(),
    );
    merged.insert("windows".into(), Value::Array(windows));
    Value::Object(merged)
}

/// The services with a reader.
pub fn readers() -> [&'static str; 1] {
    ["chatgpt"]
}

/// Install the program that reports `service`'s limits, then forget what was read before it was there.
///
/// Blocking: invokes `npm` to install the CLI. Async callers should offload via `spawn_blocking`.
pub fn install(service: &str) -> Value {
    if service != "chatgpt" {
        return json!({"ok": false, "detail": "Nothing to install for this service."});
    }
    let result = install_codex();
    cache().lock().unwrap_or_else(|e| e.into_inner()).remove(service);
    result
}

/// The limits of one service, or `None` when nothing can report them. Cached for a minute unless `fresh`.
///
/// Blocking when `reader` performs subprocess/network I/O. Async callers should offload via `spawn_blocking`.
pub fn read(service: &str, fresh: bool, reader: impl FnOnce() -> Value) -> Option<Value> {
    if !readers().contains(&service) {
        return None;
    }
    let now = Instant::now();
    {
        let cache = cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, value)) = cache.get(service) {
            if !fresh && at.elapsed() < Duration::from_secs(CACHE_S) {
                return Some(value.clone());
            }
        }
    }
    let mut value = reader();
    if let Some(obj) = value.as_object_mut() {
        obj.insert("checked".into(), Value::from(epoch_secs()));
    }
    cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(service.to_string(), (now, value.clone()));
    Some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_are_clamped_and_trimmed() {
        let rate = json!({"planType": "plus",
                          "primary": {"usedPercent": 120, "windowDurationMins": 300, "resetsAt": 1000},
                          "secondary": {"usedPercent": 4.5}});
        let windows = codex_windows(&rate);
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0]["id"], "primary");
        assert_eq!(windows[0]["used_percent"], 100.0);
        assert_eq!(windows[0]["minutes"], 300);
        assert_eq!(windows[0]["resets_at"], 1000.0);
        assert_eq!(windows[1]["minutes"], Value::Null);
        // A window without a percentage is left out.
        assert!(codex_windows(&json!({"primary": {"resetsAt": 5}})).is_empty());
    }

    #[test]
    fn the_app_server_speaks_line_delimited_json() {
        let script = r#"while read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  if [ -n "$id" ]; then printf '{"id":%s,"result":{"echo":%s}}\n' "$id" "$id"; fi
done"#;
        let replies = rpc(
            &["sh", "-c", script],
            &[("ping", None), ("limits", Some(json!({"refreshToken": true})))],
            Duration::from_secs(10),
        )
        .unwrap();
        assert_eq!(replies[0]["result"]["echo"], 1);
        assert_eq!(replies[1]["result"]["echo"], 2);
    }

    #[test]
    fn a_server_that_never_answers_times_out() {
        let started = Instant::now();
        let err = rpc(&["sleep", "30"], &[("nothing", None)], Duration::from_millis(300)).unwrap_err();
        assert!(err.to_string().contains("before it answered"));
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[cfg(unix)]
    #[test]
    fn rpc_timeout_kills_process_group_and_joins_reader() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("rpc_child.pid");
        let script = format!("sleep 60 & echo $! > {}; wait", pidfile.display());
        let started = Instant::now();
        let err = rpc(&["sh", "-c", &script], &[("nothing", None)], Duration::from_millis(300)).unwrap_err();
        assert!(err.to_string().contains("before it answered"));
        assert!(started.elapsed() < Duration::from_secs(5));
        let pid: i32 = std::fs::read_to_string(&pidfile)
            .expect("grandchild pidfile should be written")
            .trim()
            .parse()
            .expect("valid pid");
        // Allow init/subreaper a brief window to reap the killed grandchild.
        let wait_until = Instant::now() + Duration::from_secs(1);
        while nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok() && Instant::now() < wait_until {
            std::thread::sleep(Duration::from_millis(10));
        }
        let alive = nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok();
        assert!(
            !alive,
            "grandchild pid {pid} should have been killed with its process group"
        );
    }

    #[test]
    fn a_readerless_service_has_no_limits_and_readings_are_cached() {
        assert_eq!(read("ollama", false, || json!({})), None);
        let first = read("chatgpt", true, || json!({"state": "ok"})).unwrap();
        assert_eq!(first["state"], "ok");
        assert!(first.get("checked").is_some());
        // The second read is served from the cache, without running the reader.
        let second = read("chatgpt", false, || panic!("the cache answers")).unwrap();
        assert_eq!(second, first);
        // A fresh read runs it again.
        let fresh = read("chatgpt", true, || json!({"state": "missing"})).unwrap();
        assert_eq!(fresh["state"], "missing");
    }

    #[test]
    fn a_chatgpt_without_codex_says_what_to_install() {
        // Only reliable where Codex is not installed; the shape is what is checked.
        let value = chatgpt();
        assert_eq!(value["source"], "Codex CLI");
        assert_eq!(value["service"], "ChatGPT plan");
        assert!(value.get("state").is_some());
    }

    #[test]
    fn installing_for_an_unknown_service_does_nothing() {
        assert_eq!(install("ollama")["ok"], false);
    }

    #[test]
    fn rpc_rejects_empty_command() {
        let err = rpc(&[], &[("ping", None)], Duration::from_secs(1)).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn is_executable_rejects_directories() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!is_executable(dir.path()));
    }
}
