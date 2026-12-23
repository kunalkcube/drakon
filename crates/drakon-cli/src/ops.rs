//! Operational subcommands: `doctor`, `gc`, `stats`, `limits`, `config`, `mcp`, `check`, `acp`, `update`.

use std::collections::BTreeSet;

use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use drakon_core::home::Truthy;
use drakon_core::session;
use drakon_core::{auth as core_auth, limits, stats};
use drakon_mcp::{self as mcp, OpenClient, ServerSpec};
use drakon_runtime::agent::Agent;
use serde_json::{json, Map, Value};

use crate::args::*;
use crate::keys;

/// Python `str()` for a JSON value as used in CLI output (`True`, `False`, `None`).
fn py_text(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

pub(crate) fn dir_bytes(path: &Path) -> u64 {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(_) => return 0,
    };
    if meta.file_type().is_symlink() {
        return 0;
    }
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    let mut total = 0u64;
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_file() {
                total += entry.metadata().map(|m| m.len()).unwrap_or(0);
            } else if ft.is_dir() {
                total += dir_bytes(&entry.path());
            }
        }
    }
    total
}

fn fmt_bytes(n: u64) -> String {
    let mut value = n as f64;
    for unit in ["B", "KB", "MB", "GB"] {
        if value < 1024.0 || unit == "GB" {
            return if unit == "B" {
                format!("{} B", n)
            } else {
                format!("{value:.1} {unit}")
            };
        }
        value /= 1024.0;
    }
    format!("{n} B")
}

fn proxy_display(value: &str) -> String {
    let scheme_end = value
        .find("://")
        .map(|i| i + 3)
        .filter(|_| value.chars().next().map(|c| c.is_ascii_alphabetic()).unwrap_or(false))
        .unwrap_or(0);
    let start = if scheme_end > 0 { scheme_end } else { 0 };
    match value.rfind('@') {
        Some(at) if at >= start => format!("{}***{}", &value[..start], &value[at..]),
        _ => value.to_string(),
    }
}

fn mtime(path: &Path) -> Option<f64> {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
}

/// `drakon doctor`: offline environment and security self-check (zero API calls).
pub fn cmd_doctor() -> i32 {
    let mut ok = true;
    let mut row = |passed: Option<bool>, label: &str, detail: &str| {
        if passed == Some(false) {
            ok = false;
        }
        let mark = match passed {
            Some(true) => "✓",
            None => "!",
            Some(false) => "✗",
        };
        println!("  {mark} {label:<16} {detail}");
    };
    println!("Drakon {} doctor ({})", drakon_runtime::VERSION, std::env::consts::OS);
    // 1. Git.
    match drakon_core::process::which("git") {
        Some(git) => {
            let out = std::process::Command::new(&git)
                .arg("--version")
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_default();
            row(Some(true), "git", &out);
        }
        None => row(None, "git", "not found (/undo snapshots disabled)"),
    }
    // 2. Shell.
    let shell = drakon_core::process::which("bash").or_else(|| drakon_core::process::which("sh"));
    row(
        Some(shell.is_some()),
        "shell",
        &shell
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "neither bash nor sh found on PATH".to_string()),
    );
    // 3. Credentials & private file permissions.
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let cfg = match session::new_config(&cwd, true, &Map::new()) {
        Ok(c) => c,
        Err(_) => Map::new(),
    };
    let prob = drakon_core::connected::credentials_problem(&cfg);
    row(
        Some(prob.is_none()),
        "credentials",
        if prob.is_none() {
            "configured"
        } else {
            "not configured — run `drakon login` or set an API key"
        },
    );
    let home = drakon_core::home::drakon_home();
    let auth_fp = home.join("auth.json");
    if auth_fp.exists() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&auth_fp)
                .map(|m| m.permissions().mode() & 0o777)
                .unwrap_or(0);
            let safe = mode & 0o077 == 0;
            let detail = if safe {
                format!("mode 0o{mode:o}")
            } else {
                format!("mode 0o{mode:o} (too open; run `chmod 600 {}`)", auth_fp.display())
            };
            row(Some(safe), "auth.json", &detail);
        }
    }
    // 4. Proxy & tools.
    let mut proxies = Vec::new();
    for key in ["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY", "NO_PROXY"] {
        if let Ok(v) = std::env::var(key) {
            if !v.is_empty() {
                proxies.push(format!("{key}={}", proxy_display(&v)));
            }
        }
    }
    let proxy_text = if proxies.is_empty() {
        "none".to_string()
    } else {
        proxies.join(", ")
    };
    row(Some(true), "proxy", &proxy_text);
    let editor = std::env::var("VISUAL")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("EDITOR").ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| "unset".to_string());
    let clip = if cfg!(target_os = "macos") {
        "osascript".to_string()
    } else {
        drakon_core::process::which("wl-paste")
            .or_else(|| drakon_core::process::which("xclip"))
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "none".to_string())
    };
    let node = if drakon_core::process::which("node").is_some() {
        "yes"
    } else {
        "no"
    };
    row(
        Some(true),
        "tools",
        &format!("editor={editor}, clipboard={clip}, node={node}"),
    );
    // 5. Disk usage under ~/.drakon.
    let names = ["sessions", "trace", "snapshots", "trash"];
    let sizes: Vec<(&str, u64)> = names.iter().map(|name| (*name, dir_bytes(&home.join(name)))).collect();
    let total: u64 = sizes.iter().map(|(_, v)| *v).sum();
    let parts: Vec<String> = sizes
        .iter()
        .filter(|(_, v)| *v > 0)
        .map(|(k, v)| format!("{k} {}", fmt_bytes(*v)))
        .collect();
    let detail = if parts.is_empty() {
        "0 B (empty)".to_string()
    } else {
        format!("{} ({})", fmt_bytes(total), parts.join(", "))
    };
    let disk_state = if total > 1_000_000_000 { None } else { Some(true) };
    let detail = if total > 1_000_000_000 {
        format!("{detail} — run `drakon gc`")
    } else {
        detail
    };
    row(disk_state, "disk", &detail);
    if ok {
        0
    } else {
        1
    }
}

/// `drakon gc`: reclaim disk space under ~/.drakon.
pub fn cmd_gc(args: GcArgs) -> i32 {
    if !args.days.is_finite() || args.days < 0.0 {
        eprintln!("--days must be a non-negative finite number.");
        return 2;
    }
    let home = drakon_core::home::drakon_home();
    let cutoff = drakon_core::home::epoch_secs() - args.days * 86400.0;
    let dry = args.dry_run;
    let mut freed = 0u64;
    let mut actions: Vec<String> = Vec::new();

    let mut remove = |path: &Path, label: &str| {
        // Remove *path*, which must be inside Drakon's home through real folders only: a link on the way (a
        // session's log/ pointing elsewhere, say) is never followed, and a link itself is removed, not its target.
        if drakon_core::safepath::check_within(&home, path, false).is_err() {
            actions.push(format!(
                "  skipped {label}: it is reached through a link or is not under {}",
                home.display()
            ));
            return;
        }
        let size = if path.is_symlink() { 0 } else { dir_bytes(path) };
        freed += size;
        actions.push(format!(
            "  {} {label} ({})",
            if dry { "would remove" } else { "removed" },
            fmt_bytes(size)
        ));
        if !dry {
            if let Err(err) = drakon_core::safepath::remove(&home, path) {
                actions.push(format!("  could not remove {label}: {err}"));
            }
        }
    };

    // 1. Trash entries older than --days.
    let trash = home.join("trash");
    let mut trashed_ids: BTreeSet<String> = BTreeSet::new();
    if trash.is_dir() {
        let mut entries: Vec<PathBuf> = std::fs::read_dir(&trash)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .collect();
        entries.sort();
        for entry in entries {
            let name = entry
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let trashed_at = mtime(&entry.join(session::TRASHED_AT))
                .or_else(|| mtime(&entry))
                .unwrap_or(0.0);
            if trashed_at < cutoff {
                remove(&entry, &format!("trash/{name}"));
            } else {
                trashed_ids.insert(name.clone());
                if let Some((head, tail)) = name.rsplit_once('-') {
                    if !head.is_empty() && tail.len() == 10 && tail.chars().all(|c| c.is_ascii_digit()) {
                        trashed_ids.insert(head.to_string());
                    }
                }
            }
        }
    }

    // 2. Orphaned traces.
    let sess_dir = session::sessions_dir();
    let mut known_ids: BTreeSet<String> = trashed_ids.clone();
    if let Ok(rd) = std::fs::read_dir(&sess_dir) {
        for e in rd.flatten() {
            if e.path().is_dir() {
                known_ids.insert(e.file_name().to_string_lossy().into_owned());
            }
        }
    }
    let trace_root = home.join("trace");
    if trace_root.is_dir() {
        let mut entries: Vec<PathBuf> = std::fs::read_dir(&trace_root)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .collect();
        entries.sort();
        for entry in entries {
            if entry.is_dir() {
                let name = entry
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                if !known_ids.contains(&name) {
                    remove(&entry, &format!("trace/{name} (orphaned)"));
                }
            }
        }
    }

    // 3. Large tool outputs in sessions older than --days.
    if sess_dir.is_dir() {
        let mut entries: Vec<PathBuf> = std::fs::read_dir(&sess_dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .collect();
        entries.sort();
        for entry in entries {
            let out_dir = entry.join("log").join("outputs");
            if !out_dir.is_dir() {
                continue;
            }
            let meta = entry.join(".state").join("meta.json");
            let m = if meta.exists() { mtime(&meta) } else { mtime(&entry) };
            let Some(m) = m else { continue };
            if m < cutoff
                && std::fs::read_dir(&out_dir)
                    .map(|mut r| r.next().is_some())
                    .unwrap_or(false)
            {
                let name = entry
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                remove(&out_dir, &format!("sessions/{name}/log/outputs"));
            }
        }
    }

    // 4. Stale snapshot repos + git gc on active ones.
    let snaps = home.join("snapshots");
    if snaps.is_dir() && !snaps.is_symlink() {
        let mut repos: Vec<PathBuf> = std::fs::read_dir(&snaps)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                // A snapshot repository is a real folder Drakon made.
                std::fs::symlink_metadata(p)
                    .map(|m| m.is_dir() && !m.file_type().is_symlink())
                    .unwrap_or(false)
            })
            .collect();
        repos.sort();
        for repo in repos {
            let wf = repo.join("workdir");
            if wf.is_file() && !wf.is_symlink() {
                let target = std::fs::read_to_string(&wf).unwrap_or_default().trim().to_string();
                let repo_old = mtime(&repo).map(|t| t < cutoff).unwrap_or(false);
                if !target.is_empty() && !Path::new(&target).exists() && repo_old {
                    let name = repo
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    remove(&repo, &format!("snapshots/{name} (missing workdir)"));
                    continue;
                }
            }
            if !dry && repo.join("HEAD").exists() && drakon_core::process::which("git").is_some() {
                let _ = std::process::Command::new("git")
                    .arg(format!("--git-dir={}", repo.display()))
                    .args(["gc", "--auto", "--quiet"])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
            }
        }
    }

    if actions.is_empty() {
        println!("Nothing to clean (threshold: {} days).", args.days);
    } else {
        println!("{}", actions.join("\n"));
        println!("{} {}.", if dry { "Would free" } else { "Freed" }, fmt_bytes(freed));
    }
    0
}

/// `drakon stats`.
pub fn cmd_stats(args: StatsArgs) -> i32 {
    let by = stats::collect(args.days);
    println!(
        "Token use in the last {} days (Drakon sessions; Codex and Claude Code from their local logs)",
        args.days
    );
    for line in stats::report(&by, args.by_model) {
        println!("{line}");
    }
    if by.is_empty() {
        println!("Nothing recorded in this period.");
    }
    0
}

/// `drakon limits`.
pub fn cmd_limits(args: LimitsArgs) -> i32 {
    let value = limits::read(&args.service, args.fresh, limits::chatgpt)
        .unwrap_or_else(|| json!({"state": "unsupported", "detail": format!("No reader for {}.", args.service)}));
    if args.json {
        println!("{}", serde_json::to_string(&value).unwrap_or_default());
        return 0;
    }
    let state = value.get("state").and_then(Value::as_str).unwrap_or("");
    match state {
        "ok" => {
            let service = value.get("service").and_then(Value::as_str).unwrap_or("ChatGPT plan");
            let plan = value.get("plan").and_then(Value::as_str).unwrap_or("");
            println!("{service} ({plan})");
            if let Some(windows) = value.get("windows").and_then(Value::as_array) {
                for w in windows {
                    let id = w.get("id").and_then(Value::as_str).unwrap_or("");
                    let used = w.get("used_percent").and_then(Value::as_f64).unwrap_or(0.0);
                    let mins = w.get("minutes").and_then(Value::as_i64);
                    match mins {
                        Some(m) => println!("  {id}: {used:.0}% used ({} min window)", m),
                        None => println!("  {id}: {used:.0}% used"),
                    }
                }
            }
            if let Some(manage) = value.get("manage").and_then(Value::as_str) {
                println!("Manage usage: {manage}");
            }
            0
        }
        "missing" => {
            let install = value
                .get("install")
                .and_then(Value::as_str)
                .unwrap_or(limits::CODEX_INSTALL);
            println!("No reader installed. Install it with: {install}");
            1
        }
        "signed_out" => {
            let login = value
                .get("login")
                .and_then(Value::as_str)
                .unwrap_or(limits::CODEX_LOGIN);
            println!("Not signed in. Run `{login}`.");
            1
        }
        _ => {
            let detail = value
                .get("detail")
                .and_then(Value::as_str)
                .unwrap_or("Could not read limits.");
            println!("{detail}");
            1
        }
    }
}

/// Parse a CLI value: JSON when valid, otherwise a plain string.
fn parse_config_value(raw: &str) -> Value {
    serde_json::from_str(raw).unwrap_or_else(|_| Value::String(raw.to_string()))
}

/// `drakon config`.
pub fn cmd_config(args: ConfigArgs) -> i32 {
    match args.action.as_str() {
        "show" | "list" => {
            let settings = session::load_settings();
            let value = Value::Object(settings);
            println!("{}", drakon_core::home::json_indent1(&value));
            0
        }
        "get" => {
            let Some(key) = args.key.as_deref() else {
                eprintln!("Give a setting key.");
                return 2;
            };
            let settings = session::load_settings();
            match settings.get(key) {
                Some(v) => {
                    println!("{}", py_text(v));
                    0
                }
                None => {
                    eprintln!("No setting named {key:?}.");
                    1
                }
            }
        }
        "set" => {
            let (Some(key), Some(raw)) = (args.key.as_deref(), args.value.as_deref()) else {
                eprintln!("Usage: drakon config set KEY VALUE");
                return 2;
            };
            let value = parse_config_value(raw);
            match session::save_setting(key, value) {
                Ok(()) => {
                    println!("Set {key} in {}.", session::settings_path().display());
                    0
                }
                Err(err) => {
                    eprintln!("{err}");
                    1
                }
            }
        }
        "unset" => {
            let Some(key) = args.key.as_deref() else {
                eprintln!("Give a setting key.");
                return 2;
            };
            match session::save_setting(key, Value::Null) {
                Ok(()) => {
                    println!("Unset {key}.");
                    0
                }
                Err(err) => {
                    eprintln!("{err}");
                    1
                }
            }
        }
        other => {
            eprintln!("Unknown config action {other:?}; use show, get, set, or unset.");
            2
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct ResolvedMcpServers {
    pub(crate) specs: std::collections::BTreeMap<String, ServerSpec>,
    pub(crate) removed: BTreeSet<String>,
}

#[cfg(any(not(feature = "acp"), test))]
pub(crate) fn merge_acp_binding_fallback(
    settings: &Map<String, Value>,
    session_dir: &Path,
) -> Result<ResolvedMcpServers, String> {
    const ERR_UNREADABLE: &str = "The ACP session's MCP binding is unreadable or invalid.";
    let mut out = ResolvedMcpServers {
        specs: mcp::servers(&Value::Object(settings.clone())),
        removed: BTreeSet::new(),
    };
    let meta_path = session_dir.join("session.json");
    let info: Map<String, Value> = match std::fs::symlink_metadata(&meta_path) {
        Ok(m) if !m.file_type().is_symlink() => {
            let text = std::fs::read_to_string(&meta_path).map_err(|_| ERR_UNREADABLE.to_string())?;
            match serde_json::from_str::<Value>(&text) {
                Ok(Value::Object(obj)) => obj,
                _ => return Err(ERR_UNREADABLE.into()),
            }
        }
        Ok(_) => return Err(ERR_UNREADABLE.into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Map::new(),
        Err(_) => return Err(ERR_UNREADABLE.into()),
    };
    let has_historic = info.contains_key("acp_mcp_names");
    let mut historic = Vec::new();
    if let Some(val) = info.get("acp_mcp_names") {
        let Some(arr) = val.as_array() else {
            return Err(ERR_UNREADABLE.into());
        };
        for item in arr {
            let Some(name) = item.as_str().filter(|s| is_valid_server_name(s)) else {
                return Err(ERR_UNREADABLE.into());
            };
            historic.push(name.to_string());
        }
    }
    let state_dir = session_dir.join(".state");
    let bind_path = state_dir.join("acp-mcp.json");
    let has_binding = match std::fs::symlink_metadata(&bind_path) {
        Ok(m) if !m.file_type().is_symlink() => true,
        Ok(_) => return Err(ERR_UNREADABLE.into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => return Err(ERR_UNREADABLE.into()),
    };
    if !has_binding {
        if has_historic {
            return Err(ERR_UNREADABLE.into());
        }
        return Ok(out);
    }
    let raw_text = std::fs::read_to_string(&bind_path).map_err(|_| ERR_UNREADABLE.to_string())?;
    let parsed: Value = serde_json::from_str(&raw_text).map_err(|_| ERR_UNREADABLE.to_string())?;
    let Some(obj) = parsed.as_object() else {
        return Err(ERR_UNREADABLE.into());
    };
    let Some(socket) = obj.get("socket").and_then(Value::as_str) else {
        return Err(ERR_UNREADABLE.into());
    };
    let Some(names_arr) = obj.get("names").and_then(Value::as_array) else {
        return Err(ERR_UNREADABLE.into());
    };
    let mut active_names = BTreeSet::new();
    for item in names_arr {
        let Some(name) = item.as_str().filter(|s| is_valid_server_name(s)) else {
            return Err(ERR_UNREADABLE.into());
        };
        active_names.insert(name.to_string());
    }
    if !active_names.is_empty() && socket.is_empty() {
        return Err(ERR_UNREADABLE.into());
    }
    let mut all_removed = BTreeSet::new();
    if let Some(rem) = obj.get("removed") {
        let Some(arr) = rem.as_array() else {
            return Err(ERR_UNREADABLE.into());
        };
        for item in arr {
            let Some(name) = item.as_str().filter(|s| is_valid_server_name(s)) else {
                return Err(ERR_UNREADABLE.into());
            };
            if !active_names.contains(name) {
                all_removed.insert(name.to_string());
            }
        }
    }
    for name in historic {
        if !active_names.contains(&name) {
            all_removed.insert(name);
        }
    }
    for name in &active_names {
        let mut spec = Map::new();
        spec.insert("_acp_socket".into(), Value::String(socket.to_string()));
        if let Some(parsed_spec) = ServerSpec::from_value(&Value::Object(spec)) {
            out.specs.insert(name.clone(), parsed_spec);
        }
        out.removed.remove(name);
    }
    for name in all_removed {
        out.specs.remove(&name);
        out.removed.insert(name);
    }
    Ok(out)
}

pub(crate) fn resolve_server_specs_for(
    settings: &Map<String, Value>,
    session_dir: Option<&Path>,
) -> Result<ResolvedMcpServers, String> {
    let Some(dir) = session_dir else {
        return Ok(ResolvedMcpServers {
            specs: mcp::servers(&Value::Object(settings.clone())),
            removed: BTreeSet::new(),
        });
    };
    #[cfg(feature = "acp")]
    {
        let merged = drakon_acp::acp_mcp::servers(settings, dir).map_err(|e| e.to_string())?;
        let mut out = ResolvedMcpServers::default();
        for (name, val) in merged {
            if val.get("_acp_removed").map(|v| v.is_truthy()).unwrap_or(false) {
                out.removed.insert(name);
            } else if let Some(spec) = ServerSpec::from_value(&val) {
                out.specs.insert(name, spec);
            }
        }
        Ok(out)
    }
    #[cfg(not(feature = "acp"))]
    {
        merge_acp_binding_fallback(settings, dir)
    }
}

fn resolve_server_specs(settings: &Map<String, Value>) -> Result<ResolvedMcpServers, String> {
    let session_dir = std::env::var("DRAKON_SESSION")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    resolve_server_specs_for(settings, session_dir.as_deref())
}

fn lookup_mcp_server(resolved: &ResolvedMcpServers, server: &str) -> Result<ServerSpec, i32> {
    if resolved.removed.contains(server) {
        eprintln!("Server '{server}' was removed from this ACP session.");
        return Err(2);
    }
    if let Some(spec) = resolved.specs.get(server).cloned() {
        return Ok(spec);
    }
    eprintln!(
        "No MCP server is called {server:?}{}.",
        if resolved.specs.is_empty() {
            "; none is set up (`drakon mcp add`)".to_string()
        } else {
            format!(
                "; there are: {}.",
                resolved.specs.keys().cloned().collect::<Vec<_>>().join(", ")
            )
        }
    );
    Err(2)
}

/// `drakon mcp`.
pub async fn cmd_mcp(args: McpArgs) -> i32 {
    let settings = session::load_settings();
    let raw_servers = settings
        .get("mcp_servers")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let action = args.action.unwrap_or(McpAction::List);
    let resolved = match &action {
        McpAction::Add(_) | McpAction::Remove { .. } => ResolvedMcpServers::default(),
        _ => match resolve_server_specs(&settings) {
            Ok(r) => r,
            Err(err) => {
                eprintln!("{err}");
                return 1;
            }
        },
    };
    let known = &resolved.specs;
    match action {
        McpAction::List => {
            for (name, spec) in known {
                let tag = if spec.persistent { " (persistent)" } else { "" };
                let label = if spec.acp_socket.is_some() {
                    "ACP session server".to_string()
                } else {
                    mcp::describe(spec)
                };
                println!("{name}  {label}{tag}");
            }
            if known.is_empty() {
                println!(
                    "No MCP servers. Add one with `drakon mcp add NAME -- COMMAND [ARGS...]` or \
                     `drakon mcp add NAME --url URL`."
                );
            }
            0
        }
        McpAction::Add(add) => {
            let mut env = std::collections::BTreeMap::new();
            for item in &add.env {
                let Some((k, v)) = item.split_once('=') else {
                    eprintln!("{item:?} is not NAME=VALUE.");
                    return 2;
                };
                env.insert(k.to_string(), v.to_string());
            }
            let mut headers = std::collections::BTreeMap::new();
            for item in &add.header {
                let Some((k, v)) = item.split_once('=') else {
                    eprintln!("{item:?} is not NAME=VALUE.");
                    return 2;
                };
                headers.insert(k.to_string(), v.to_string());
            }
            if !is_valid_server_name(&add.server) {
                eprintln!("A server's name is letters, digits, `_`, `.` and `-`.");
                return 2;
            }
            let has_url = add.url.is_some();
            let has_cmd = !add.argv.is_empty();
            if has_url == has_cmd {
                eprintln!("Give either --url URL or, after `--`, the command that starts the server.");
                return 2;
            }
            let spec_value = if let Some(url) = add.url {
                let mut spec = Map::new();
                spec.insert("url".into(), Value::from(url));
                if !headers.is_empty() {
                    spec.insert(
                        "headers".into(),
                        Value::Object(headers.into_iter().map(|(k, v)| (k, Value::from(v))).collect()),
                    );
                }
                Value::Object(spec)
            } else {
                let mut spec = Map::new();
                spec.insert("command".into(), Value::from(add.argv[0].as_str()));
                spec.insert(
                    "args".into(),
                    Value::Array(add.argv[1..].iter().map(|s| Value::from(s.as_str())).collect()),
                );
                if !env.is_empty() {
                    spec.insert(
                        "env".into(),
                        Value::Object(env.into_iter().map(|(k, v)| (k, Value::from(v))).collect()),
                    );
                }
                if add.persistent {
                    spec.insert("persistent".into(), Value::Bool(true));
                }
                Value::Object(spec)
            };
            let mut servers = raw_servers.clone();
            servers.insert(add.server.clone(), spec_value.clone());
            if let Err(err) = session::save_setting("mcp_servers", Value::Object(servers)) {
                eprintln!("{err}");
                return 1;
            }
            let parsed = ServerSpec::from_value(&spec_value).unwrap_or_default();
            println!(
                "Added {}: {}\nNew sessions are told about it; `drakon mcp tools {}` checks that it answers.",
                add.server,
                mcp::describe(&parsed),
                add.server
            );
            0
        }
        McpAction::Remove { server } => {
            if !raw_servers.contains_key(&server) {
                eprintln!("No MCP server is called {server:?}.");
                return 1;
            }
            let remaining: Map<String, Value> = raw_servers.into_iter().filter(|(k, _)| k != &server).collect();
            if let Err(err) = session::save_setting("mcp_servers", Value::Object(remaining)) {
                eprintln!("{err}");
                return 1;
            }
            println!("Removed {server}.");
            0
        }
        McpAction::Daemon { server } => {
            let spec = match lookup_mcp_server(&resolved, &server) {
                Ok(s) => s,
                Err(rc) => return rc,
            };
            match mcp::serve_daemon(&server, &spec, mcp::DAEMON_IDLE_S).await {
                Ok(rc) => rc,
                Err(err) => {
                    eprintln!("{server}: {err}");
                    1
                }
            }
        }
        McpAction::Tools(args) => {
            let spec = match lookup_mcp_server(&resolved, &args.server) {
                Ok(s) => s,
                Err(rc) => return rc,
            };
            let mut client = match OpenClient::connect(&args.server, &spec, args.timeout).await {
                Ok(c) => c,
                Err(err) => {
                    eprintln!("{}: {err}", args.server);
                    return 1;
                }
            };
            let result = client.tools().await;
            client.close().await;
            match result {
                Ok(tools) => {
                    if args.json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&Value::Array(tools)).unwrap_or_default()
                        );
                        return 0;
                    }
                    if let Some(wanted) = &args.tool {
                        let tool = tools
                            .iter()
                            .find(|t| t.get("name").and_then(Value::as_str) == Some(wanted.as_str()));
                        let Some(tool) = tool else {
                            let names: Vec<&str> = tools
                                .iter()
                                .filter_map(|t| t.get("name").and_then(Value::as_str))
                                .collect();
                            eprintln!(
                                "{} has no tool {:?}; it has: {}.",
                                args.server,
                                wanted,
                                names.join(", ")
                            );
                            return 1;
                        };
                        let name = tool.get("name").and_then(Value::as_str).unwrap_or("");
                        let desc = tool.get("description").and_then(Value::as_str).unwrap_or("").trim();
                        let schema = tool.get("inputSchema").cloned().unwrap_or_else(|| json!({}));
                        println!("{name}\n{desc}\n\nInput schema:");
                        println!("{}", serde_json::to_string_pretty(&schema).unwrap_or_default());
                        return 0;
                    }
                    for t in &tools {
                        let name = t.get("name").and_then(Value::as_str).unwrap_or("");
                        let first = t
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim()
                            .lines()
                            .next()
                            .unwrap_or("");
                        let first: String = first.chars().take(160).collect();
                        println!("{name}  {first}");
                    }
                    if tools.is_empty() {
                        println!("{} offers no tools.", args.server);
                    }
                    0
                }
                Err(err) => {
                    eprintln!("{}: {err}", args.server);
                    1
                }
            }
        }
        McpAction::Call(args) => {
            let spec = match lookup_mcp_server(&resolved, &args.server) {
                Ok(s) => s,
                Err(rc) => return rc,
            };
            let text = if args.arguments == "-" {
                let mut buf = String::new();
                let _ = std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf);
                buf
            } else {
                args.arguments.clone()
            };
            let parsed: Value = match serde_json::from_str(if text.trim().is_empty() { "{}" } else { &text }) {
                Ok(v) => v,
                Err(err) => {
                    eprintln!("The arguments are not valid JSON ({err}).");
                    return 2;
                }
            };
            let Some(arguments) = parsed.as_object().cloned() else {
                eprintln!("The arguments must be a JSON object, e.g. '{{\"path\": \"README.md\"}}'.");
                return 2;
            };
            let mut client = match OpenClient::connect(&args.server, &spec, args.timeout).await {
                Ok(c) => c,
                Err(err) => {
                    eprintln!("{}: {err}", args.server);
                    return 1;
                }
            };
            let result = client.call(&args.tool, arguments).await;
            client.close().await;
            match result {
                Ok(result) => {
                    println!("{}", mcp::result_text(&result, None));
                    if result.get("isError").map(|v| v.is_truthy()).unwrap_or(false) {
                        1
                    } else {
                        0
                    }
                }
                Err(err) => {
                    eprintln!("{}: {err}", args.server);
                    1
                }
            }
        }
    }
}

fn is_valid_server_name(name: &str) -> bool {
    if name.len() > 128 {
        return false;
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphanumeric() && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

pub(crate) fn check_overrides(args: &CheckArgs) -> Result<Map<String, Value>, String> {
    let service = args.service.clone().unwrap_or_default();
    let mut preset: Map<String, Value> = if let Some(spec) = session::service(&service) {
        let mut p = Map::new();
        p.insert("provider".into(), Value::from(spec.provider.as_str()));
        if let Some(base) = spec.api_base {
            p.insert("api_base".into(), Value::from(base));
        }
        if let Some(env) = spec.api_key_env {
            p.insert("api_key_env".into(), Value::from(env));
        }
        if let Some(m) = spec.model {
            p.insert("model".into(), Value::from(m));
        }
        if let Some(a) = spec.auth {
            p.insert("auth".into(), Value::from(a));
        }
        p
    } else {
        Map::new()
    };
    if !service.is_empty() {
        let places = session::service_places(&service);
        match session::service_settings(&service, &places, None) {
            Ok(extra) => preset.extend(extra),
            Err(err) => {
                if args.api_base.is_none() {
                    return Err(format!("{err} Pass --api-base with the service's address."));
                }
                preset.remove("api_base");
            }
        }
    }
    let mut overrides = Map::new();
    for (key, value) in [
        (
            "provider",
            args.provider
                .map(|p| p.as_str().to_string())
                .or_else(|| preset.get("provider").and_then(Value::as_str).map(str::to_string)),
        ),
        (
            "api_base",
            args.api_base
                .clone()
                .or_else(|| preset.get("api_base").and_then(Value::as_str).map(str::to_string)),
        ),
        (
            "api_key_env",
            args.api_key_env
                .clone()
                .or_else(|| preset.get("api_key_env").and_then(Value::as_str).map(str::to_string)),
        ),
        (
            "model",
            args.model
                .clone()
                .or_else(|| preset.get("model").and_then(Value::as_str).map(str::to_string)),
        ),
        ("auth", preset.get("auth").and_then(Value::as_str).map(str::to_string)),
    ] {
        if let Some(v) = value {
            overrides.insert(key.to_string(), Value::from(v));
        }
    }
    Ok(overrides)
}

/// `drakon check`: live check of a provider or sign-in with a tiny agent run.
pub async fn cmd_check(args: CheckArgs) -> i32 {
    let mut ok = true;
    let mut report = |passed: bool, text: &str| {
        if !passed {
            ok = false;
        }
        println!("  {} {text}", if passed { "✓" } else { "✗" });
    };
    let overrides = match check_overrides(&args) {
        Ok(o) => o,
        Err(err) => {
            eprintln!("{err}");
            return 2;
        }
    };
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let cfg = match session::new_config(&cwd, false, &overrides) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("{err}");
            return 1;
        }
    };
    let prov_name = cfg
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("openai-responses")
        .to_string();
    let store = core_auth::Store::default();
    let acct = store.active();
    let default_base = "https://api.openai.com/v1";
    let use_chatgpt = check_uses_chatgpt(&cfg, &overrides)
        && acct
            .as_ref()
            .is_some_and(|a| a.get("refresh_token").is_some_and(|v| v.is_truthy()));

    let mut run_cfg = cfg.clone();
    let model: String;
    if use_chatgpt {
        let acct = acct.as_ref().expect("chatgpt acct");
        println!(
            "Drakon {} check: Sign in with ChatGPT as {}",
            drakon_runtime::VERSION,
            keys::account_display(acct)
        );
        println!("  {}", keys::plan_line());
        println!("  This sends a few small requests on your ChatGPT plan.");
        let token = match drakon_runtime::auth::AuthStore::default()
            .access_token(false, Duration::from_secs(60))
            .await
        {
            Ok(t) => t,
            Err(err) => {
                report(false, &format!("sign-in failed: {err}"));
                return 1;
            }
        };
        let models = match drakon_runtime::auth::list_models(&token, default_base, Duration::from_secs(15)).await {
            Ok(m) => m,
            Err(err) => {
                report(false, &format!("listing models failed: {err}"));
                return 1;
            }
        };
        let slugs: Vec<&str> = models.iter().map(|(s, _)| s.as_str()).collect();
        report(
            !slugs.is_empty(),
            &format!(
                "{} models available: {}",
                slugs.len(),
                if slugs.is_empty() {
                    "none".to_string()
                } else {
                    slugs.iter().take(12).copied().collect::<Vec<_>>().join(", ")
                }
            ),
        );
        let default_model = args.model.clone().or_else(|| {
            if slugs.contains(&"gpt-6.1-sol") {
                Some("gpt-6.1-sol".to_string())
            } else {
                slugs.first().map(|s| s.to_string())
            }
        });
        let Some(m) = default_model else {
            return 1;
        };
        model = m;
        run_cfg.insert("model".into(), Value::from(model.as_str()));
        run_cfg.insert("reasoning_effort".into(), Value::from(args.effort.as_str()));
        run_cfg.insert("auth".into(), Value::from("chatgpt"));
        run_cfg.insert("max_turns".into(), Value::from(6));
    } else {
        if let Some(problem) = drakon_core::connected::credentials_problem(&cfg) {
            eprintln!("{problem}");
            return 1;
        }
        let base = cfg.get("api_base").and_then(Value::as_str).unwrap_or("").to_string();
        let env = cfg.get("api_key_env").and_then(Value::as_str).unwrap_or("").to_string();
        let key = match drakon_core::providers::request_key(if env.is_empty() { None } else { Some(&env) }) {
            Ok(key) => key.unwrap_or_default(),
            Err(err) => {
                eprintln!("{err}");
                return 1;
            }
        };
        if drakon_core::connected::on_claude_plan(&cfg) {
            println!(
                "Drakon {} check: {}",
                drakon_runtime::VERSION,
                drakon_core::connections::describe(&cfg)
            );
            println!("  This sends a few small requests on your Claude plan.");
        } else {
            println!(
                "Drakon {} check: {prov_name} at {}",
                drakon_runtime::VERSION,
                crate::status::safe_service_address(&base),
            );
        }
        let mut slugs: Vec<String> = Vec::new();
        match fetch_model_list(&prov_name, &key, &base).await {
            Ok(list) => {
                slugs = list;
                report(
                    !slugs.is_empty(),
                    &format!(
                        "{} models listed (sample: {})",
                        slugs.len(),
                        slugs.iter().take(6).cloned().collect::<Vec<_>>().join(", ")
                    ),
                );
            }
            Err(err) => println!("  · model list skipped ({err})"),
        }
        let configured = cfg.get("model").and_then(Value::as_str).unwrap_or("").to_string();
        let m = if !configured.is_empty() {
            configured
        } else if let Some(first) = slugs.first() {
            first.clone()
        } else {
            eprintln!("Pass --model MODEL (none configured and model list returned none).");
            return 1;
        };
        model = m;
        run_cfg.insert("model".into(), Value::from(model.as_str()));
        run_cfg.insert("reasoning_effort".into(), Value::from(args.effort.as_str()));
        run_cfg.insert("max_turns".into(), Value::from(6));
    }
    println!("  model for the run: {model} (reasoning effort {})", args.effort);

    let tmp = match tempfile_dir() {
        Ok(d) => d,
        Err(err) => {
            eprintln!("Could not create temp dir: {err}");
            return 1;
        }
    };
    let sdir = tmp.path().join("session");
    let work = tmp.path().join("work");
    let _ = std::fs::create_dir_all(&sdir);
    let _ = std::fs::create_dir_all(&work);
    let _ = std::fs::write(work.join("check_token.txt"), "ok\n");
    let _ = std::fs::write(sdir.join("prompt.md"), drakon_runtime::DEFAULT_PROMPT);
    let ctx = session::context_block(&work, 40_000, false, None);
    let check_task = "This is a connectivity check of the Drakon harness. Call the bash tool with command \
                      'echo drakon-check && cat check_token.txt' right now, then reply with its output.";
    let _ = std::fs::write(sdir.join("task.md"), format!("{ctx}{check_task}\n"));
    run_cfg.insert("workdir".into(), Value::from(work.to_string_lossy().as_ref()));
    let _ = std::fs::write(
        sdir.join("config.json"),
        serde_json::to_string_pretty(&Value::Object(run_cfg)).unwrap_or_default(),
    );
    let events = std::sync::Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::<String, usize>::new()));
    let events_obs = events.clone();
    let mut agent = match Agent::new(&sdir) {
        Ok(a) => a,
        Err(err) => {
            eprintln!("{err}");
            return 1;
        }
    };
    agent.log_to_stderr = false;
    agent.observer = Some(std::sync::Arc::new(move |ev| {
        record_check_event(&mut events_obs.lock().unwrap(), &ev);
    }));
    let rc = tokio::task::spawn_blocking(move || agent.run())
        .await
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or(1);
    let meta: Map<String, Value> = std::fs::read_to_string(sdir.join(".state").join("meta.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let items: Vec<Value> = std::fs::read_to_string(sdir.join("transcript.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.get("items").and_then(Value::as_array).cloned())
        .unwrap_or_default();
    let status = meta.get("status").and_then(Value::as_str).unwrap_or("error");
    let done = status == "done";
    let model_calls = meta.get("model_calls").and_then(Value::as_i64).unwrap_or(0);
    let finish_summary = meta
        .get("finish_summary")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let detail = if done {
        format!("agent run: status {status} after {model_calls} model calls")
    } else {
        format!(
            "agent run: status {status} — {}",
            finish_summary.chars().take(600).collect::<String>()
        )
    };
    report(done, &detail);
    let ev = events.lock().unwrap().clone();
    let completed = *ev.get("response.completed").unwrap_or(&0);
    let output_done = *ev.get("response.output_item.done").unwrap_or(&0);
    let total: usize = ev.values().sum();
    report(
        completed >= 1 && output_done >= 1,
        &format!("streaming: {completed} completed responses, {total} events"),
    );
    let outputs = tool_outputs(&items, &prov_name);
    report(
        outputs.iter().any(|o| o.contains("drakon-check")),
        "function tool call (bash) accepted and executed",
    );
    if use_chatgpt {
        let developer = items
            .iter()
            .filter(|i| i.get("role").and_then(Value::as_str) == Some("developer"))
            .count();
        report(
            developer > 0 && done && model_calls >= 2,
            &format!("developer-role status messages accepted ({developer} in the transcript)"),
        );
        let token = match drakon_runtime::auth::AuthStore::default()
            .access_token(false, Duration::from_secs(60))
            .await
        {
            Ok(t) => t,
            Err(err) => {
                report(false, &format!("sign-in failed: {err}"));
                return 1;
            }
        };
        let (passed, detail) = reasoning_round_trip(&token, &model, "https://api.openai.com/v1").await;
        report(passed, &format!("encrypted reasoning round trip: {detail}"));
    } else {
        report(
            done && model_calls >= 2,
            &format!("multi-turn tool + status round trip accepted ({model_calls} model calls)"),
        );
    }
    println!(
        "  tokens: input {} (cached {}), output {}",
        meta.get("input_tokens").and_then(Value::as_i64).unwrap_or(0),
        meta.get("cached_tokens").and_then(Value::as_i64).unwrap_or(0),
        meta.get("output_tokens").and_then(Value::as_i64).unwrap_or(0)
    );
    if ok && rc == 0 {
        println!("All checks passed.");
        0
    } else {
        println!("Some checks failed.");
        1
    }
}

/// Two direct calls: one that needs some reasoning, then one that sends its encrypted reasoning back.
async fn reasoning_round_trip(token: &str, model: &str, api_base: &str) -> (bool, String) {
    let user =
        |text: &str| json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]});
    let items = vec![user(
        "A train leaves at 09:47 and arrives at 14:12; a second leg takes 2h55m after a 38-minute wait. At what time \
         does the trip end? Answer with the time only.",
    )];
    let first = match call_with_model(token, api_base, model, &items).await {
        Ok(v) => v,
        Err(err) => return (false, format!("failed: {err}")),
    };
    let kept: Vec<Value> = first
        .get("output")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|it| {
                    it.get("type").and_then(Value::as_str) == Some("reasoning")
                        && it.get("encrypted_content").map(|c| !c.is_null()).unwrap_or(false)
                })
                .map(|it| {
                    let mut obj = Map::new();
                    for k in ["type", "id", "summary", "encrypted_content"] {
                        if let Some(v) = it.get(k) {
                            obj.insert(k.to_string(), v.clone());
                        }
                    }
                    Value::Object(obj)
                })
                .collect()
        })
        .unwrap_or_default();
    if kept.is_empty() {
        return (false, "no encrypted reasoning item was returned".to_string());
    }
    let answer: Vec<Value> = first
        .get("output")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|it| it.get("type").and_then(Value::as_str) == Some("message"))
                .map(|it| json!({"type": "message", "role": "assistant", "content": it.get("content").cloned().unwrap_or(Value::Array(vec![]))}))
                .collect()
        })
        .unwrap_or_default();
    let mut second_items = items.clone();
    second_items.extend(kept.iter().cloned());
    second_items.extend(answer);
    second_items.push(user("Add 1 hour 5 minutes to that. Time only."));
    match call_with_model(token, api_base, model, &second_items).await {
        Ok(second) => (
            second.get("status").and_then(Value::as_str) == Some("completed"),
            format!("{} item(s) returned and accepted on the next request", kept.len()),
        ),
        Err(err) => (false, format!("failed: {err}")),
    }
}

async fn call_with_model(token: &str, api_base: &str, model: &str, items: &[Value]) -> Result<Value, String> {
    let body = json!({
        "model": model,
        "instructions": "You are a careful assistant.",
        "store": false,
        "stream": true,
        "reasoning": {"effort": "high"},
        "include": ["reasoning.encrypted_content"],
        "input": items,
    });
    let url = format!("{}/responses", api_base.trim_end_matches('/'));
    let client = drakon_runtime::providers::ReqwestTransport::client_for(&url);
    let resp = client
        .post(&url)
        .header("Content-Type", "application/json")
        .header("Authorization", format!("Bearer {token}"))
        .header("User-Agent", drakon_runtime::auth::user_agent())
        .json(&body)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status().as_u16()));
    }
    let text = resp.text().await.map_err(|e| e.to_string())?;
    let chunks = vec![text.into_bytes()];
    let events = drakon_runtime::providers::iter_sse(chunks);
    drakon_runtime::providers::read_stream(&events, |_, _| {}).map_err(|e| format!("{e}"))
}

fn tool_outputs(items: &[Value], prov_name: &str) -> Vec<String> {
    match drakon_runtime::providers::format_of(prov_name) {
        "openai-responses" => items
            .iter()
            .filter(|i| i.get("type").and_then(Value::as_str) == Some("function_call_output"))
            .map(|i| i.get("output").and_then(Value::as_str).unwrap_or("").to_string())
            .collect(),
        "anthropic" => items
            .iter()
            .filter(|i| i.get("role").and_then(Value::as_str) == Some("user"))
            .filter_map(|i| i.get("content").and_then(Value::as_array))
            .flatten()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
            .map(|b| b.get("content").and_then(Value::as_str).unwrap_or("").to_string())
            .collect(),
        _ => items
            .iter()
            .filter(|i| i.get("role").and_then(Value::as_str) == Some("tool"))
            .map(|i| i.get("content").and_then(Value::as_str).unwrap_or("").to_string())
            .collect(),
    }
}

pub(crate) fn check_uses_chatgpt(cfg: &Map<String, Value>, overrides: &Map<String, Value>) -> bool {
    drakon_core::connections::plan_signs(cfg) && !overrides.contains_key("api_key_env")
}

pub(crate) fn record_check_event(
    counts: &mut std::collections::BTreeMap<String, usize>,
    ev: &drakon_runtime::RuntimeEvent,
) {
    let key = if ev.kind == "stream" {
        ev.data
            .get("event")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(&ev.kind)
    } else {
        &ev.kind
    };
    *counts.entry(key.to_string()).or_insert(0) += 1;
}

async fn fetch_model_list(provider: &str, key: &str, base: &str) -> Result<Vec<String>, String> {
    if provider == drakon_runtime::providers::CLAUDE_AGENT {
        let plan = drakon_core::connected::claude_plan().await;
        return plan
            .map(|plan| plan.models.into_iter().map(|m| m.id).collect())
            .map_err(|err| err.to_string());
    }
    let url = if provider == "anthropic" {
        format!("{}/v1/models", base.trim_end_matches('/'))
    } else {
        format!("{}/models", base.trim_end_matches('/'))
    };
    let bearer = format!("Bearer {key}");
    let data = if provider == "anthropic" {
        drakon_core::connected::http_get_json(
            &url,
            &[("x-api-key", key), ("anthropic-version", "2023-06-01")],
            Duration::from_secs(15),
        )
        .await?
    } else {
        let signed = [("Authorization", bearer.as_str())];
        drakon_core::connected::http_get_json(
            &url,
            if key.is_empty() { &[] } else { &signed },
            Duration::from_secs(15),
        )
        .await?
    };
    if let Some(models) = data.get("models").and_then(Value::as_array) {
        return Ok(models
            .iter()
            .filter(|m| m.get("visibility").and_then(Value::as_str).unwrap_or("list") == "list")
            .filter_map(|m| m.get("slug").and_then(Value::as_str).map(str::to_string))
            .collect());
    }
    if let Some(data) = data.get("data").and_then(Value::as_array) {
        return Ok(data
            .iter()
            .filter_map(|m| {
                m.get("id")
                    .or_else(|| m.get("slug"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .collect());
    }
    Ok(Vec::new())
}

/// Private temporary directory for `drakon check`.
pub(crate) fn tempfile_dir() -> std::io::Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("drakon-check-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    builder.tempdir()
}

/// `drakon acp`.
#[cfg(feature = "acp")]
pub async fn cmd_acp(args: AcpArgs) -> i32 {
    let mut overrides = Map::new();
    if let Some(m) = args.session_model.filter(|v| !v.is_empty()) {
        overrides.insert("model".into(), Value::String(m));
    }
    if let Some(e) = args.session_effort.filter(|v| !v.is_empty()) {
        overrides.insert("reasoning_effort".into(), Value::String(e));
    }
    if let Some(p) = args.provider {
        overrides.insert("provider".into(), Value::String(p.as_str().into()));
    }
    if let Some(b) = args.api_base.filter(|v| !v.is_empty()) {
        overrides.insert("api_base".into(), Value::String(b));
    }
    if let Some(k) = args.api_key_env.filter(|v| !v.is_empty()) {
        overrides.insert("api_key_env".into(), Value::String(k));
    }
    let result = if overrides.is_empty() {
        drakon_acp::run_acp().await
    } else {
        drakon_acp::run_acp_with_overrides(overrides).await
    };
    match result {
        Ok(rc) => rc,
        Err(err) => {
            eprintln!("{err}");
            1
        }
    }
}

#[cfg(not(feature = "acp"))]
pub async fn cmd_acp(_args: AcpArgs) -> i32 {
    eprintln!("This Drakon binary was built without the `acp` feature.");
    2
}

/// Hidden child entrypoint checked before Clap parsing so arbitrary flags pass through untouched.
#[cfg(feature = "acp")]
pub async fn dispatch_acp_mcp(args: &[String]) -> i32 {
    match drakon_acp::run_acp_mcp_broker(args).await {
        Ok(rc) => rc,
        Err(err) => {
            eprintln!("{err}");
            1
        }
    }
}
