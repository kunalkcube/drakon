//! Token use over a period: Drakon sessions, and for comparison Codex and Claude Code from their local logs.
//!
//! Codex: `~/.codex/sessions/**/rollout-*.jsonl`, the last `token_count` event of each rollout (cumulative usage;
//! input includes cached). Claude Code: `~/.claude/projects/*/*.jsonl`, assistant entries' `message.usage`,
//! deduplicated by message ID and request ID (input excludes cache reads and writes, which are added here).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::time::UNIX_EPOCH;

use serde_json::Value;

use crate::home::{epoch_secs, Truthy};

/// One group's running totals.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Totals {
    pub sessions: BTreeSet<String>,
    pub calls: i64,
    /// All input tokens, cached included.
    pub input: i64,
    pub cached: i64,
    pub written: i64,
    pub output: i64,
    /// The total of the known costs, in USD at list prices.
    pub cost: f64,
    /// The number of sessions with a known cost.
    pub priced: usize,
}

impl Totals {
    /// Add another group's totals.
    pub fn merge(&mut self, other: &Totals) {
        self.sessions.extend(other.sessions.iter().cloned());
        self.calls += other.calls;
        self.input += other.input;
        self.cached += other.cached;
        self.written += other.written;
        self.output += other.output;
        self.cost += other.cost;
        self.priced += other.priced;
    }

    /// The total cost, followed by "+" when some sessions have no known cost. None when all lack one.
    pub fn cost_text(&self) -> Option<String> {
        let more = if self.priced < self.sessions.len() { "+" } else { "" };
        (self.priced > 0).then(|| format!("{}{more}", crate::prices::format_usd(self.cost)))
    }

    /// Add one session's use.
    pub fn add(&mut self, sid: &str, calls: i64, input: i64, cached: i64, written: i64, out: i64) {
        self.sessions.insert(sid.to_string());
        self.calls += calls;
        self.input += input;
        self.cached += cached;
        self.written += written;
        self.output += out;
    }
}

/// Stream a JSONL file line by line without loading the entire file into memory.
fn for_each_json_line(path: &Path, mut f: impl FnMut(Value)) {
    let Ok(file) = fs::File::open(path) else {
        return;
    };
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                if let Ok(ev) = serde_json::from_str::<Value>(&line) {
                    f(ev);
                }
            }
        }
    }
}

fn modified(path: &Path) -> f64 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn int(value: Option<&Value>) -> i64 {
    value
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_f64().map(|f| f as i64))
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        })
        .unwrap_or(0)
}

fn collect_group<'a>(by: &'a mut BTreeMap<String, Totals>, key: &str) -> &'a mut Totals {
    by.entry(key.to_string()).or_default()
}

/// Drakon sessions started or updated since `since`.
pub fn drakon(since: f64, by: &mut BTreeMap<String, Totals>) {
    let root = crate::session::sessions_dir();
    let Ok(entries) = fs::read_dir(&root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let session_json = path.join("session.json");
        if !session_json.exists() {
            continue;
        }
        let meta_path = path.join(".state").join("meta.json");
        let meta_mtime = modified(&meta_path);
        let session_mtime = modified(&session_json);
        if meta_mtime.max(session_mtime) < since {
            continue;
        }
        let meta = match crate::home::read_json(&meta_path) {
            Some(Value::Object(m)) => m,
            _ => serde_json::Map::new(),
        };
        let updated = if meta.is_empty() { session_mtime } else { meta_mtime };
        if updated < since {
            continue;
        }
        if !meta.get("turn").is_truthy() && !meta.get("model_calls").is_truthy() {
            continue;
        }
        let id = crate::home::read_json(&session_json)
            .and_then(|s| s.get("id").and_then(Value::as_str).map(str::to_string))
            .unwrap_or_default();
        let config = match crate::home::read_json(&path.join("config.json")) {
            Some(Value::Object(config)) => config,
            _ => serde_json::Map::new(),
        };
        let model = config.get("model").and_then(Value::as_str).map(str::to_string);
        let key = format!("Drakon|{}", model.unwrap_or_else(|| "None".into()));
        let group = collect_group(by, &key);
        let spent = meta.get("spent_usd").and_then(Value::as_f64);
        if let Some(spent) =
            spent.or_else(|| crate::prices::cost_from_log(&path, &config, int(meta.get("model_calls"))))
        {
            group.cost += spent;
            group.priced += 1;
        }
        group.add(
            &id,
            int(meta.get("model_calls")),
            int(meta.get("input_tokens")),
            int(meta.get("cached_tokens")),
            int(meta.get("cache_write_tokens")),
            int(meta.get("output_tokens")),
        );
    }
}

/// Codex rollouts under `root` (default `~/.codex/sessions`).
pub fn codex(since: f64, by: &mut BTreeMap<String, Totals>, root: Option<&Path>) {
    let root = match root {
        Some(r) => r.to_path_buf(),
        None => match dirs::home_dir() {
            Some(home) => home.join(".codex").join("sessions"),
            None => return,
        },
    };
    if !root.is_dir() {
        return;
    }
    let mut paths = Vec::new();
    for entry in walkdir::WalkDir::new(&root) {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.file_type().is_file() && name.starts_with("rollout-") && name.ends_with(".jsonl") {
            paths.push(entry.path().to_path_buf());
        }
    }
    paths.sort();
    for path in paths {
        if modified(&path) < since {
            continue;
        }
        let mut model: Option<String> = None;
        let mut total: Option<Value> = None;
        let mut calls = 0i64;
        for_each_json_line(&path, |ev| match ev.get("type").and_then(Value::as_str) {
            Some("turn_context") => {
                if let Some(name) = ev.get("payload").and_then(|p| p.get("model")).and_then(Value::as_str) {
                    model = Some(name.to_string());
                }
            }
            Some("event_msg") => {
                if let Some(payload) = ev.get("payload") {
                    if payload.get("type").and_then(Value::as_str) == Some("token_count") {
                        if let Some(info) = payload.get("info").filter(|i| i.is_truthy()) {
                            calls += 1;
                            if let Some(usage) = info.get("total_token_usage").cloned() {
                                total = Some(usage);
                            }
                        }
                    }
                }
            }
            _ => {}
        });
        if let Some(total) = total {
            let stem = path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            let key = format!("Codex|{}", model.unwrap_or_else(|| "None".into()));
            collect_group(by, &key).add(
                &stem,
                calls,
                int(total.get("input_tokens")),
                int(total.get("cached_input_tokens")),
                int(total.get("cache_write_input_tokens")),
                int(total.get("output_tokens")),
            );
        }
    }
}

/// Claude Code transcripts under `root` (default `~/.claude/projects`).
pub fn claude_code(since: f64, by: &mut BTreeMap<String, Totals>, root: Option<&Path>) {
    let root = match root {
        Some(r) => r.to_path_buf(),
        None => match dirs::home_dir() {
            Some(home) => home.join(".claude").join("projects"),
            None => return,
        },
    };
    if !root.is_dir() {
        return;
    }
    let mut paths = Vec::new();
    if let Ok(projects) = fs::read_dir(&root) {
        for project in projects.flatten() {
            let Ok(files) = fs::read_dir(project.path()) else {
                continue;
            };
            for file in files.flatten() {
                let path = file.path();
                if path.extension().map(|e| e == "jsonl").unwrap_or(false) {
                    paths.push(path);
                }
            }
        }
    }
    paths.sort();
    for path in paths {
        if modified(&path) < since {
            continue;
        }
        let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
        let stem = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        for_each_json_line(&path, |ev| {
            if ev.get("type").and_then(Value::as_str) != Some("assistant") {
                return;
            }
            let Some(msg) = ev.get("message") else { return };
            let Some(u) = msg.get("usage").filter(|u| u.is_truthy()) else {
                return;
            };
            let msg_id = msg
                .get("id")
                .filter(|v| !v.is_null())
                .map(|v| v.to_string())
                .unwrap_or_default();
            let req_id = ev
                .get("requestId")
                .filter(|v| !v.is_null())
                .map(|v| v.to_string())
                .unwrap_or_default();
            if (!msg_id.is_empty() || !req_id.is_empty()) && !seen.insert((msg_id, req_id)) {
                return;
            }
            let read = int(u.get("cache_read_input_tokens"));
            let written = int(u.get("cache_creation_input_tokens"));
            let model = msg.get("model").and_then(Value::as_str);
            let key = format!("Claude Code|{}", model.unwrap_or("None"));
            collect_group(by, &key).add(
                &stem,
                1,
                int(u.get("input_tokens")) + read + written,
                read,
                written,
                int(u.get("output_tokens")),
            );
        });
    }
}

/// Everyone's totals over the last `days`, keyed by tool and model.
pub fn collect(days: f64) -> BTreeMap<String, Totals> {
    collect_in(days, None, None)
}

/// `collect` with the Codex and Claude Code roots given (tests use their own).
pub fn collect_in(days: f64, codex_root: Option<&Path>, claude_root: Option<&Path>) -> BTreeMap<String, Totals> {
    let since = epoch_secs() - days * 86400.0;
    let mut by = BTreeMap::new();
    drakon(since, &mut by);
    codex(since, &mut by, codex_root);
    claude_code(since, &mut by, claude_root);
    by
}

fn row_name(name: &str, width: usize) -> String {
    // Python's str.ljust counts characters, so a wider name widens the column for every row.
    let count = name.chars().count();
    format!("{name}{}", " ".repeat(width.saturating_sub(count)))
}

/// The report table: one row per tool (or tool · model), largest input first.
pub fn report(by: &BTreeMap<String, Totals>, by_model: bool) -> Vec<String> {
    let mut groups: BTreeMap<String, Totals> = BTreeMap::new();
    for (key, t) in by {
        let (tool, model) = key.split_once('|').unwrap_or((key.as_str(), ""));
        let name = if by_model {
            format!("{tool} · {model}")
        } else {
            tool.to_string()
        };
        groups.entry(name).or_default().merge(t);
    }
    let width = groups.keys().map(|n| n.chars().count()).chain([8]).max().unwrap_or(8);
    let mut rows = vec![format!(
        "{:width$}  sessions   calls     input  cached    output      cost",
        "",
        width = width
    )];
    let mut ordered: Vec<(&String, &Totals)> = groups.iter().collect();
    ordered.sort_by(|a, b| b.1.input.cmp(&a.1.input).then(a.0.cmp(b.0)));
    let mut partly = false;
    for (name, g) in ordered {
        let cost = g.cost_text().unwrap_or_else(|| "-".into());
        partly |= cost.ends_with('+');
        let cached = if g.input != 0 {
            format!("{:.0}%", 100.0 * g.cached as f64 / g.input as f64)
        } else {
            "-".into()
        };
        rows.push(format!(
            "{}  {:>8}  {:>6}  {:>7.2}M  {:>6}  {:>7.3}M  {:>8}",
            row_name(name, width),
            g.sessions.len(),
            g.calls,
            g.input as f64 / 1e6,
            cached,
            g.output as f64 / 1e6,
            cost,
        ));
    }
    if groups.values().any(|g| g.priced > 0) {
        let more = if partly {
            "; + means some sessions have no known cost"
        } else {
            ""
        };
        rows.push(format!(
            "Cost is an estimate at list prices, for Drakon sessions{more}."
        ));
    }
    rows
}

#[cfg(test)]
mod report_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_report_columns_count_characters() {
        let mut by: BTreeMap<String, Totals> = BTreeMap::new();
        let mut t = Totals::default();
        t.sessions.insert("s".into());
        t.input = 2_000_000;
        t.output = 1_000;
        by.insert("Drakon|m".into(), t);
        let rows = report(&by, false);
        assert_eq!(
            rows[0],
            "          sessions   calls     input  cached    output      cost"
        );
        assert_eq!(
            rows[1],
            "Drakon           1       0     2.00M      0%    0.001M         -"
        );
        assert_eq!(rows.len(), 2);
        // One of two sessions with a known cost.
        let t = by.get_mut("Drakon|m").unwrap();
        t.sessions.insert("t".into());
        (t.cost, t.priced) = (1.234, 1);
        let rows = report(&by, false);
        assert!(rows[1].ends_with("0.001M   ≈$1.23+"), "{rows:?}");
        assert!(rows[2].contains("+ means"), "{rows:?}");
    }

    #[test]
    fn codex_reads_total_token_usage_from_payload_info() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("2026/12");
        fs::create_dir_all(&sub).unwrap();
        let rollout = sub.join("rollout-001.jsonl");
        let content = [
            json!({"type": "turn_context", "payload": {"model": "gpt-6.1-sol"}}),
            json!({
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "info": {
                        "total_token_usage": {
                            "input_tokens": 500_000,
                            "cached_input_tokens": 100_000,
                            "output_tokens": 20_000
                        }
                    }
                }
            }),
            json!({
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "info": {
                        "total_token_usage": {
                            "input_tokens": 1_000_000,
                            "cached_input_tokens": 250_000,
                            "output_tokens": 50_000
                        }
                    }
                }
            }),
        ]
        .iter()
        .map(|v| format!("{v}\n"))
        .collect::<String>();
        fs::write(&rollout, content).unwrap();
        let mut by = BTreeMap::new();
        codex(0.0, &mut by, Some(dir.path()));
        let t = by.get("Codex|gpt-6.1-sol").expect("codex usage recorded");
        assert_eq!(t.calls, 2);
        assert_eq!(t.input, 1_000_000);
        assert_eq!(t.cached, 250_000);
        assert_eq!(t.output, 50_000);
    }

    #[test]
    fn claude_code_dedups_known_ids_but_keeps_entries_without_ids() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("proj-a");
        fs::create_dir_all(&proj).unwrap();
        let log = proj.join("sess-1.jsonl");
        let content = [
            // Duplicate message.id + requestId: counted once.
            json!({
                "type": "assistant",
                "requestId": "req-1",
                "message": {
                    "id": "msg-1",
                    "model": "claude-opus-5-5",
                    "usage": {"input_tokens": 100, "cache_read_input_tokens": 50, "cache_creation_input_tokens": 10, "output_tokens": 20}
                }
            }),
            json!({
                "type": "assistant",
                "requestId": "req-1",
                "message": {
                    "id": "msg-1",
                    "model": "claude-opus-5-5",
                    "usage": {"input_tokens": 100, "cache_read_input_tokens": 50, "cache_creation_input_tokens": 10, "output_tokens": 20}
                }
            }),
            // Two entries with neither id nor requestId: both counted.
            json!({
                "type": "assistant",
                "message": {
                    "model": "claude-opus-5-5",
                    "usage": {"input_tokens": 200, "output_tokens": 30}
                }
            }),
            json!({
                "type": "assistant",
                "message": {
                    "model": "claude-opus-5-5",
                    "usage": {"input_tokens": 300, "output_tokens": 40}
                }
            }),
        ]
        .iter()
        .map(|v| format!("{v}\n"))
        .collect::<String>();
        fs::write(&log, content).unwrap();
        let mut by = BTreeMap::new();
        claude_code(0.0, &mut by, Some(dir.path()));
        let t = by.get("Claude Code|claude-opus-5-5").expect("claude usage recorded");
        assert_eq!(t.calls, 3);
        assert_eq!(t.input, (100 + 50 + 10) + 200 + 300);
        assert_eq!(t.cached, 50);
        assert_eq!(t.written, 10);
        assert_eq!(t.output, 20 + 30 + 40);
    }

    #[test]
    fn drakon_counts_tokens_and_ignores_costs_saved_by_older_versions() {
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        crate::home::with_home_override(home.path(), || {
            let dir = crate::session::create(
                Some(project.path().to_path_buf()),
                crate::session::CreateOptions::default(),
            )
            .unwrap();
            fs::write(dir.join("config.json"), json!({"model": "gpt-6-astra"}).to_string()).unwrap();
            fs::create_dir_all(dir.join(".state")).unwrap();
            // Sessions from before costs were removed still carry them; they are not read.
            fs::write(
                dir.join(".state").join("meta.json"),
                json!({
                    "turn": 1,
                    "model_calls": 1,
                    "input_tokens": 1_000_000,
                    "cached_tokens": 0,
                    "cache_write_tokens": 0,
                    "output_tokens": 0,
                    "cost_usd": 10.0,
                    "cost_known": true
                })
                .to_string(),
            )
            .unwrap();
            let mut by = BTreeMap::new();
            drakon(0.0, &mut by);
            let t = by.get("Drakon|gpt-6-astra").expect("drakon session recorded");
            assert_eq!(t.calls, 1);
            assert_eq!(t.input, 1_000_000);
            assert!(report(&by, false).iter().all(|row| !row.contains('$')));
        });
    }

    #[cfg(unix)]
    #[test]
    fn unset_home_does_not_scan_cwd_for_codex_or_claude_logs() {
        let mut env = crate::test_env::EnvGuard::new();
        env.remove("HOME");
        // Verify calling with root=None returns cleanly when HOME is unset without touching anything.
        let mut by = BTreeMap::new();
        codex(0.0, &mut by, None);
        claude_code(0.0, &mut by, None);
        // On Unix, dirs::home_dir() may fall back to passwd entry if HOME is unset; regardless,
        // if dirs::home_dir() is None, neither codex nor claude_code scans CWD.
        if dirs::home_dir().is_none() {
            assert!(by.is_empty());
        }
    }
}
