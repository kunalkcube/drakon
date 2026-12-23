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
//!
//! Claude: the person's `claude` program is asked, which has the sign-in Drakon's requests use too.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use drakon_runtime::providers_claude::{self, PlanError};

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
pub const CLAUDE_USAGE_URL: &str = "https://claude.ai/settings/usage";
/// How full a limit is before it is worth a warning, and before it is nearly gone.
const WARN_PERCENT: f64 = 75.0;
const ALERT_PERCENT: f64 = 90.0;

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
        Ok(replies) if replies.len() == 2 => {
            let mail = |value: Option<&Value>| value.and_then(Value::as_str).unwrap_or("").to_lowercase();
            let theirs = mail(replies[0].pointer("/result/account/email"));
            let own = mail(
                crate::auth::Store::default()
                    .active()
                    .as_ref()
                    .and_then(|a| a.get("email")),
            );
            // Not whose: only that these are not the numbers of the plan Drakon uses.
            merged.insert(
                "other_account".into(),
                Value::Bool(!theirs.is_empty() && !own.is_empty() && theirs != own),
            );
            replies[1].clone()
        }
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
    let mut windows = codex_windows(&rate);
    // Limits of their own that some models have.
    for (id, other) in result
        .get("rateLimitsByLimitId")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
    {
        if id != "codex" {
            let name = other.get("limitName").and_then(Value::as_str).unwrap_or(id);
            windows.extend(codex_windows(other).into_iter().map(|mut window| {
                window["scope"] = Value::from(name);
                window
            }));
        }
    }
    if let Some(credits) = rate.get("credits").filter(|c| c.get("hasCredits").is_truthy()) {
        let left = if credits.get("unlimited").is_truthy() {
            "unlimited"
        } else {
            credits.get("balance").and_then(Value::as_str).unwrap_or("some")
        };
        merged.insert("credits".into(), Value::from(format!("{left} left")));
    }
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

/// The Claude plan's limits as the `claude` program reports them.
///
/// Blocking: runs the program. Async callers should offload via `spawn_blocking`.
pub fn claude() -> Value {
    let mut out = json!({"source": "claude program", "manage": CLAUDE_USAGE_URL, "service": "Claude plan"});
    // On a thread of its own: this one may be driving a runtime already.
    let asked = std::thread::spawn(|| match drakon_runtime::agent::Agent::runtime_handle() {
        Ok(runtime) => runtime.block_on(providers_claude::usage(None)),
        Err(err) => Err(PlanError::Failed(err.to_string())),
    });
    let failed = match asked.join() {
        Ok(Ok((plan, rate))) => {
            let windows = claude_windows(&rate);
            out["plan"] = Value::from(plan.strip_prefix("Claude ").unwrap_or(&plan));
            if !windows.is_empty() {
                out["state"] = Value::from("ok");
                out["windows"] = Value::Array(windows);
                out["shares"] = Value::Array(claude_shares(&rate));
                out["credits"] = claude_credits(&rate).map_or(Value::Null, Value::from);
                return out;
            }
            PlanError::Failed("The claude program reported no limits for this account.".into())
        }
        Ok(Err(err)) => err,
        Err(_) => PlanError::Failed("The claude program could not be asked.".into()),
    };
    out["login"] = Value::from(providers_claude::LOGIN);
    out["detail"] = Value::from(failed.to_string());
    out["state"] = Value::from(match failed {
        PlanError::Missing => "missing",
        PlanError::SignedOut(_) => "signed_out",
        PlanError::Failed(_) => "error",
    });
    out
}

fn epoch(value: Option<&Value>) -> Option<f64> {
    let time = chrono::DateTime::parse_from_rfc3339(value?.as_str()?).ok()?;
    Some(time.timestamp() as f64)
}

/// The rows of `limits`, which are told apart by their kind; or the named windows, from a program without them.
fn claude_windows(rate: &Value) -> Vec<Value> {
    let row = |id: &str, minutes: Option<i64>, scope: Option<&str>, used: Option<f64>, resets: Option<&Value>| {
        Some(
            json!({"id": id, "used_percent": used?.clamp(0.0, 100.0), "minutes": minutes,
                    "resets_at": epoch(resets), "scope": scope}),
        )
    };
    let rows: Vec<Value> = rate
        .get("limits")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|limit| {
            let kind = limit.get("kind").and_then(Value::as_str)?;
            let minutes = match kind {
                "session" => Some(300),
                kind if kind.starts_with("weekly") => Some(10_080),
                _ => None,
            };
            let scope = ["/scope/model/display_name", "/scope/display_name", "/scope"]
                .iter()
                .find_map(|at| limit.pointer(at)?.as_str());
            let scope = scope.or((kind == "weekly_scoped").then_some("some models"));
            let used = limit.get("percent").and_then(Value::as_f64);
            row(kind, minutes, scope, used, limit.get("resets_at"))
        })
        .collect();
    if !rows.is_empty() {
        return rows;
    }
    [
        ("five_hour", 300, None),
        ("seven_day", 10_080, None),
        ("seven_day_opus", 10_080, Some("Opus")),
        ("seven_day_sonnet", 10_080, Some("Sonnet")),
    ]
    .into_iter()
    .filter_map(|(key, minutes, scope)| {
        let window = rate.get(key)?;
        let used = window.get("utilization").and_then(Value::as_f64);
        row(key, Some(minutes), scope, used, window.get("resets_at"))
    })
    .collect()
}

/// What of the weekly limit each app used.
fn claude_shares(rate: &Value) -> Vec<Value> {
    rate.pointer("/seven_day_breakdown/rows")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let used = row.get("percent_of_limit")?.as_f64().filter(|used| *used > 0.0)?;
            Some(json!({"name": row.get("display_name")?.as_str()?, "percent": used}))
        })
        .collect()
}

/// What was spent on credits, which pay for use beyond the limits.
fn claude_credits(rate: &Value) -> Option<String> {
    let spend = rate.get("spend")?;
    if !spend.get("enabled")?.as_bool()? {
        return Some("off".into());
    }
    let money = |amount: &Value| {
        let minor = amount.get("amount_minor")?.as_f64()?;
        let digits = amount.get("exponent").and_then(Value::as_u64).unwrap_or(2).min(6) as usize;
        let sum = format!("{:.digits$}", minor / 10f64.powi(digits as i32));
        Some(match amount.get("currency").and_then(Value::as_str) {
            Some("USD") | None => format!("${sum}"),
            Some(currency) => format!("{sum} {currency}"),
        })
    };
    let used = money(spend.get("used")?)?;
    let most = spend.get("limit").and_then(money);
    Some(match most {
        Some(most) => format!("{used} of {most} used"),
        None => format!("{used} used"),
    })
}

/// A row of a report: its label, its text, and the role it is drawn in.
pub type Row = (String, String, &'static str);

/// How much of a limit is used, drawn.
fn meter(percent: f64) -> String {
    const CELLS: usize = 20;
    // Something used is something shown, and only a limit that is reached is full.
    let full = match (percent / 100.0 * CELLS as f64).round() as usize {
        0 if percent > 0.0 => 1,
        CELLS if percent < 100.0 => CELLS - 1,
        cells => cells.min(CELLS),
    };
    format!("{}{}", "█".repeat(full), "░".repeat(CELLS - full))
}

/// A length of time in its two largest units.
pub fn span(seconds: f64) -> String {
    let whole = seconds.max(0.0) as i64;
    let (days, hours, minutes) = (whole / 86400, whole / 3600 % 24, whole / 60 % 60);
    let units = [(days, "d"), (hours, "h"), (minutes, "m"), (whole % 60, "s")];
    let first = units.iter().position(|(n, _)| *n > 0).unwrap_or(units.len() - 1);
    let shown = units.iter().skip(first).take(2);
    let shown = shown.enumerate().filter(|(at, (n, _))| *at == 0 || *n > 0);
    let text: Vec<String> = shown.map(|(_, (n, unit))| format!("{n}{unit}")).collect();
    text.join(" ")
}

/// When a limit starts over: how long that is, and the time on the clock here.
fn resets(at: f64, now: f64) -> String {
    if at <= now {
        return "resets now".into();
    }
    let wait = span(((at - now) / 60.0).ceil() * 60.0);
    let clock = chrono::DateTime::from_timestamp(at as i64, 0).map(|time| {
        let form = if at - now >= 86400.0 {
            "%a %-d %b, %H:%M"
        } else {
            "%H:%M"
        };
        time.with_timezone(&chrono::Local).format(form).to_string()
    });
    match clock {
        Some(clock) => format!("resets in {wait} ({clock})"),
        None => format!("resets in {wait}"),
    }
}

fn window_label(window: &Value) -> String {
    let name = match window.get("minutes").and_then(Value::as_i64) {
        Some(10_080) => "Weekly limit".to_string(),
        Some(minutes) if minutes % 1440 == 0 => format!("{}-day limit", minutes / 1440),
        Some(minutes) if minutes % 60 == 0 => format!("{}-hour limit", minutes / 60),
        Some(minutes) => format!("{minutes}-minute limit"),
        None => "Limit".to_string(),
    };
    match window.get("scope").and_then(Value::as_str) {
        Some(scope) => format!("{name}, {scope}"),
        None => name,
    }
}

/// What a reader returned, as rows to show under the service's `name`.
pub fn report(name: &str, value: &Value, now: f64) -> Vec<Row> {
    let said = |key: &str| value.get(key).and_then(Value::as_str).unwrap_or("");
    let mut rows: Vec<Row> = Vec::new();
    let mut add = |label: &str, text: String, role| rows.push((label.to_string(), text, role));
    if said("state") == "ok" {
        let mut plan = said("plan").to_string();
        if let Some(first) = plan.get_mut(..1) {
            first.make_ascii_uppercase();
        }
        add(
            name,
            if plan.is_empty() {
                "your plan".into()
            } else {
                format!("{plan} plan")
            },
            "",
        );
        if value.get("other_account").is_truthy() {
            let text = "These are the limits of the account Codex is signed in to, which is not the one Drakon uses.";
            add("", text.into(), "warn");
        }
        for window in value.get("windows").and_then(Value::as_array).into_iter().flatten() {
            let used = window.get("used_percent").and_then(Value::as_f64).unwrap_or(0.0);
            let mut text = format!("{} {used:>3.0}% used", meter(used));
            if let Some(at) = window.get("resets_at").and_then(Value::as_f64) {
                text.push_str(&format!(" · {}", resets(at, now)));
            }
            let role = match used {
                used if used >= ALERT_PERCENT => "err",
                used if used >= WARN_PERCENT => "warn",
                _ => "",
            };
            add(&format!("  {}", window_label(window)), text, role);
        }
        let shares: Vec<String> = value
            .get("shares")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|share| {
                Some(format!(
                    "{} {:.0}%",
                    share.get("name")?.as_str()?,
                    share.get("percent")?.as_f64()?
                ))
            })
            .collect();
        if !shares.is_empty() {
            add("  Weekly use by", shares.join(" · "), "");
        }
        if !said("credits").is_empty() {
            add("  Usage credits", said("credits").to_string(), "");
        }
    } else {
        // Only the Codex CLI can say what is left of a ChatGPT plan, so it is what has to be there.
        let codex = said("source") == "Codex CLI";
        let text = match said("state") {
            "missing" if codex => {
                format!("limits can only be read through the Codex CLI: `{CODEX_INSTALL}`, then `{CODEX_LOGIN}`")
            }
            "signed_out" if codex => {
                format!("limits can only be read through the Codex CLI, which is not signed in: run `{CODEX_LOGIN}`")
            }
            _ if said("detail").is_empty() => "the limits could not be read".into(),
            _ => said("detail").to_string(),
        };
        add(name, text, "warn");
    }
    if !said("manage").is_empty() {
        add("  Manage", said("manage").to_string(), "dim");
    }
    rows
}

/// The services with a reader.
pub fn readers() -> [&'static str; 2] {
    ["chatgpt", "claude"]
}

/// The limits of a service with a reader, asked at most once a minute unless `fresh`.
///
/// Blocking: runs the program that knows. Async callers should offload via `spawn_blocking`.
pub fn of(service: &str, fresh: bool) -> Option<Value> {
    read(service, fresh, if service == "claude" { claude } else { chatgpt })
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

    /// What the claude program answered on 2026-12-23, without the parts that are not read.
    fn claude_answer() -> Value {
        json!({
            "five_hour": {"utilization": 19, "resets_at": "2026-12-23T11:30:00+00:00"},
            "seven_day": {"utilization": 15, "resets_at": "2026-12-29T08:00:00+00:00"},
            "seven_day_opus": null,
            "limits": [
                {"kind": "session", "percent": 19, "resets_at": "2026-12-23T11:30:00+00:00", "scope": null},
                {"kind": "weekly_all", "percent": 15, "resets_at": "2026-12-29T08:00:00+00:00", "scope": null},
            ],
            "spend": {"used": {"amount_minor": 0, "currency": "USD", "exponent": 2}, "limit": null, "enabled": false},
            "seven_day_breakdown": {"rows": [
                {"display_name": "Claude Code", "percent_of_limit": 15},
                {"display_name": "Chats", "percent_of_limit": 0},
            ]},
        })
    }

    #[test]
    fn claude_limits_are_told_apart_by_their_kind() {
        let mut rate = claude_answer();
        let windows = claude_windows(&rate);
        assert_eq!(windows.len(), 2);
        assert_eq!(
            (&windows[0]["minutes"], &windows[0]["used_percent"]),
            (&json!(300), &json!(19.0))
        );
        assert_eq!(windows[1]["minutes"], 10_080);
        assert_eq!(windows[1]["resets_at"], 1_798_531_200.0);

        // A limit of some models says which, when it is known.
        let named = json!({"kind": "weekly_scoped", "percent": 80, "scope": {"model": {"display_name": "Opus"}}});
        let unnamed = json!({"kind": "weekly_scoped", "percent": 5, "scope": {"other": 1}});
        rate["limits"] = json!([named, unnamed, {"kind": "weekly_all"}]);
        let labels: Vec<String> = claude_windows(&rate).iter().map(window_label).collect();
        assert_eq!(labels, ["Weekly limit, Opus", "Weekly limit, some models"]);

        // A program without the list still has the windows by name.
        rate["limits"] = Value::Null;
        rate["seven_day_opus"] = json!({"utilization": 7.0, "resets_at": null});
        let labels: Vec<String> = claude_windows(&rate).iter().map(window_label).collect();
        assert_eq!(labels, ["5-hour limit", "Weekly limit", "Weekly limit, Opus"]);
        assert!(claude_windows(&json!({})).is_empty());
    }

    #[test]
    fn credits_are_shown_as_money() {
        let mut rate = claude_answer();
        assert_eq!(claude_credits(&rate).as_deref(), Some("off"));
        rate["spend"] = json!({"enabled": true, "used": {"amount_minor": 320, "currency": "USD", "exponent": 2},
                               "limit": {"amount_minor": 2000, "currency": "USD", "exponent": 2}});
        assert_eq!(claude_credits(&rate).as_deref(), Some("$3.20 of $20.00 used"));
        rate["spend"]["limit"] = Value::Null;
        rate["spend"]["used"]["currency"] = json!("EUR");
        assert_eq!(claude_credits(&rate).as_deref(), Some("3.20 EUR used"));
        assert_eq!(claude_credits(&json!({})), None);
    }

    #[test]
    fn a_report_says_how_much_is_used_and_when_it_starts_over() {
        let now = 1_000_000.0;
        let value = json!({"state": "ok", "plan": "plus", "manage": USAGE_URL, "credits": "off", "windows": [
            {"minutes": 300, "used_percent": 19.0, "resets_at": now + 2.0 * 3600.0 + 840.0},
            {"minutes": 10_080, "used_percent": 80.0, "resets_at": now + 6.0 * 86400.0},
            {"minutes": 10_080, "used_percent": 99.6, "scope": "Opus"}],
            "shares": [{"name": "Claude Code", "percent": 15.0}]});
        let rows = report("ChatGPT", &value, now);
        let row = |label: &str| rows.iter().find(|(l, _, _)| l.trim() == label).unwrap();
        assert_eq!(rows[0], ("ChatGPT".into(), "Plus plan".into(), ""));
        let (_, text, role) = row("5-hour limit");
        assert!(
            text.starts_with("████░░░░░░░░░░░░░░░░  19% used · resets in 2h 14m ("),
            "{text}"
        );
        assert_eq!(*role, "");
        let (_, text, role) = row("Weekly limit");
        assert!(text.contains(" 80% used · resets in 6d ("), "{text}");
        assert_eq!(*role, "warn");
        let (_, text, role) = row("Weekly limit, Opus");
        assert!(text.contains("█░"), "only a limit that is reached is full: {text}");
        assert_eq!(*role, "err");
        assert_eq!(row("Weekly use by").1, "Claude Code 15%");
        assert_eq!(row("Manage").1, USAGE_URL);
        assert!(!rows.iter().any(|(_, text, _)| text.contains("not the one Drakon uses")));

        let other = json!({"state": "ok", "windows": [], "other_account": true});
        assert!(report("ChatGPT", &other, now)[1].1.contains("not the one Drakon uses"));
    }

    #[test]
    fn a_report_of_nothing_says_what_to_do() {
        let first = |value: Value| report("Plan", &value, 0.0).remove(0);
        let codex = first(json!({"state": "signed_out", "source": "Codex CLI"}));
        assert!(codex.1.contains(CODEX_LOGIN) && codex.2 == "warn", "{codex:?}");
        assert!(first(json!({"state": "missing", "source": "Codex CLI"}))
            .1
            .contains(CODEX_INSTALL));
        let claude = first(json!({"state": "signed_out", "source": "claude program", "detail": "Run it."}));
        assert_eq!(claude.1, "Run it.");
        assert_eq!(first(json!({"state": "error"})).1, "the limits could not be read");
    }

    #[test]
    fn a_span_has_its_two_largest_units() {
        for (seconds, text) in [
            (0.0, "0s"),
            (47.9, "47s"),
            (600.0, "10m"),
            (8040.0, "2h 14m"),
            (518_400.0, "6d"),
            (520_000.0, "6d"),
            (529_200.0, "6d 3h"),
        ] {
            assert_eq!(span(seconds), text);
        }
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
