//! A session's history from its journal, for resume replay and session history.
//!
//! The journal records everything that happened, including what the model later cut from its own context. Attached
//! images are stored in the session's images/ directory in the order they were sent; each user entry says how many
//! it carried.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::attachments::image_mime;
use crate::home::Truthy;
use crate::session::{display_value, thousands};

/// Before 0.1 the journal kept this many characters of a reply.
pub const OLD_TEXT_CUT: usize = 4000;

/// A session's journal, line by line, skipping the lines that are not JSON.
pub fn journal(dir: &Path) -> Vec<Map<String, Value>> {
    let Ok(file) = fs::File::open(dir.join("log").join("journal.jsonl")) else {
        return Vec::new();
    };
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    let mut out = Vec::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&line) {
                    out.push(map);
                }
            }
        }
    }
    out
}

/// A tool call's arguments from the journal. Before 0.1 the journal kept only the first 3000 characters of their JSON
/// (with non-ASCII escaped); such a call is found whole in transcript.json when it is still there (`known`),
/// otherwise its first string value is read as far as it goes (`_partial`).
pub fn tool_args(raw: &str, known: Option<&BTreeMap<String, Value>>) -> Map<String, Value> {
    match serde_json::from_str::<Value>(if raw.is_empty() { "{}" } else { raw }) {
        Ok(Value::Object(args)) => return args,
        // Anything else that parses (a list, a string, a number) is not an arguments object: as in Python, {}.
        Ok(_) => return Map::new(),
        Err(_) => {}
    }
    if let Some(known) = known {
        if let Some(Value::Object(obj)) = known.get(raw) {
            return obj.clone();
        }
    }
    static HEAD: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let head = HEAD.get_or_init(|| regex::Regex::new(r#"^\{"(\w+)": ""#).unwrap());
    if let Some(caps) = head.captures(raw) {
        let key = caps[1].to_string();
        let body = &raw[caps.get(0).unwrap().end()..];
        // Back off past a half-written escape at the cut ("\" alone is not a whole one), then read as far as the
        // text goes. Walk character boundaries only: a byte index inside a multibyte character would panic.
        let mut ends: Vec<usize> = body.char_indices().rev().take(7).map(|(i, _)| i).collect();
        ends.insert(0, body.len());
        for end in ends {
            let kept = &body[..end];
            if end < body.len() && !candidate_is_complete(kept.as_bytes()) {
                continue;
            }
            let candidate = format!("\"{kept}\"");
            if let Ok(Value::String(text)) = serde_json::from_str::<Value>(&candidate) {
                let mut out = Map::new();
                out.insert(key.clone(), Value::from(text));
                out.insert("_partial".into(), Value::Bool(true));
                return out;
            }
        }
    }
    let mut out = Map::new();
    out.insert("_truncated".into(), Value::from(raw));
    out
}

/// Whether a slice ends on a whole escape (`\"` is complete, the `\` alone is not): a cut inside one would
/// otherwise read back as a different, shorter string.
fn candidate_is_complete(body: &[u8]) -> bool {
    let mut backslashes = 0;
    for byte in body.iter().rev() {
        if *byte != b'\\' {
            break;
        }
        backslashes += 1;
    }
    backslashes % 2 == 0
}

/// `json.dumps(value)` as the Python implementation writes it: ", " and ": " between parts, non-ASCII kept.
pub fn python_dumps(value: &Value) -> String {
    match value {
        Value::Null => "null".into(),
        Value::Bool(true) => "true".into(),
        Value::Bool(false) => "false".into(),
        Value::Number(n) => match (n.as_i64(), n.as_u64(), n.as_f64()) {
            (Some(i), _, _) => i.to_string(),
            (_, Some(u), _) => u.to_string(),
            (_, _, Some(f)) => {
                if f.fract() == 0.0 && f.is_finite() && f.abs() < 1e16 {
                    format!("{f:.1}")
                } else {
                    format!("{f}")
                }
            }
            _ => n.to_string(),
        },
        Value::String(s) => serde_json::to_string(s).unwrap_or_default(),
        Value::Array(items) => format!("[{}]", items.iter().map(python_dumps).collect::<Vec<_>>().join(", ")),
        Value::Object(map) => format!(
            "{{{}}}",
            map.iter()
                .map(|(k, v)| format!("{}: {}", serde_json::to_string(k).unwrap_or_default(), python_dumps(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// A message as the person wrote it: without the project context Drakon put before the first one (only there; a
/// `</context>` inside a pasted text stays).
pub fn user_text(text: &str) -> String {
    let text = if let Some(rest) = text.strip_prefix("<context>") {
        rest.split_once("</context>").map(|(_, after)| after).unwrap_or("")
    } else {
        text
    };
    text.trim().to_string()
}

/// Tool calls and replies still in transcript.json, keyed the way the old journal cut them, to restore them.
pub fn known_calls(dir: &Path) -> BTreeMap<String, Value> {
    let mut out = BTreeMap::new();
    let Ok(text) = fs::read_to_string(dir.join("transcript.json")) else {
        return out;
    };
    let Ok(data) = serde_json::from_str::<Value>(&text) else {
        return out;
    };
    let items = match data {
        Value::Object(mut obj) => obj.remove("items").unwrap_or(Value::Null),
        other => other,
    };
    let Value::Array(items) = items else { return out };
    for item in items {
        let Some(item) = item.as_object() else { continue };
        if item.get("role").and_then(Value::as_str) == Some("assistant") {
            if let Some(content) = item.get("content").and_then(Value::as_array) {
                let text: String = content
                    .iter()
                    .map(|c| c.get("text").and_then(Value::as_str).unwrap_or(""))
                    .collect();
                let chars = text.chars().count();
                if chars > OLD_TEXT_CUT {
                    let cut: String = text.chars().take(OLD_TEXT_CUT).collect();
                    out.insert(format!("text:{cut}"), Value::from(text));
                }
            }
        }
        if let Some(arguments) = item.get("arguments").and_then(Value::as_str) {
            let Ok(args) = serde_json::from_str::<Value>(arguments) else {
                continue;
            };
            if args.is_object() {
                // The journal was written by the Python implementation, whose json.dumps spacing (", ", ": ") is
                // what its 3000-character cut was made of.
                let encoded = python_dumps(&args);
                out.insert(encoded.chars().take(3000).collect(), args);
            }
        }
    }
    out
}

/// The journal as the interface would show it, with rewinds applied: entries are user, shared, assistant,
/// reasoning, bash, apply_patch, view_image, finish, edit, interrupt, refusal, changes, step, turn_end. A rewind
/// (Esc Esc) takes back everything from the message it went back before.
pub fn timeline(dir: &Path) -> Vec<Map<String, Value>> {
    let events = journal(dir);
    timeline_events(dir, &events, 0)
}

/// `timeline` over a slice of journal lines that starts at the person's message `first`, so rewinds count
/// from there rather than from the start of the session.
pub fn timeline_events(dir: &Path, events: &[Map<String, Value>], first: usize) -> Vec<Map<String, Value>> {
    let mut out: Vec<Map<String, Value>> = Vec::new();
    for entry in timeline_raw(dir, events) {
        let kind = entry.get("kind").and_then(Value::as_str).unwrap_or("");
        if kind != "rewind" {
            out.push(entry);
            continue;
        }
        let starts: Vec<usize> = out
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                e.get("kind").and_then(Value::as_str) == Some("user")
                    && !e.get("queued").map(|q| q.is_truthy()).unwrap_or(false)
            })
            .map(|(i, _)| i)
            .collect();
        let users = entry.get("users").and_then(Value::as_i64).unwrap_or(0);
        let n = (users.max(0) as usize).saturating_sub(first);
        let cut = starts.get(n).copied().unwrap_or(out.len());
        out.truncate(cut);
    }
    out
}

fn timeline_raw(dir: &Path, events: &[Map<String, Value>]) -> Vec<Map<String, Value>> {
    let mut out: Vec<Map<String, Value>> = Vec::new();
    let mut pending: Option<Map<String, Value>> = None;
    // Only old, clipped entries need the (potentially large) transcript to recover the missing text.
    let mut known: Option<BTreeMap<String, Value>> = None;
    for ev in events {
        let kind = ev.get("kind").and_then(Value::as_str).unwrap_or("").to_string();
        if matches!(kind.as_str(), "user" | "interrupt" | "assistant" | "rewind") {
            // A tool call that never got a result.
            if let Some(mut call) = pending.take() {
                call.insert("stopped".into(), Value::Bool(kind == "interrupt"));
                out.push(call);
            }
        }
        match kind.as_str() {
            "user" => {
                let text = ev.get("text").and_then(Value::as_str).unwrap_or("");
                if ev.get("context_only").map(|v| v.is_truthy()).unwrap_or(false) {
                    out.push(Map::from_iter([
                        ("kind".to_string(), Value::from("shared")),
                        ("text".to_string(), Value::from(text)),
                    ]));
                } else {
                    out.push(Map::from_iter([
                        ("kind".to_string(), Value::from("user")),
                        ("text".to_string(), Value::from(user_text(text))),
                        (
                            "queued".to_string(),
                            Value::Bool(ev.get("queued").map(|v| v.is_truthy()).unwrap_or(false)),
                        ),
                        (
                            "images".to_string(),
                            Value::from(ev.get("images").and_then(Value::as_i64).unwrap_or(0)),
                        ),
                        ("ts".to_string(), ev.get("ts").cloned().unwrap_or(Value::Null)),
                    ]));
                }
            }
            "assistant" => {
                let text = ev.get("text").and_then(Value::as_str).unwrap_or("");
                let whole = if text.chars().count() == OLD_TEXT_CUT {
                    let known = known.get_or_insert_with(|| known_calls(dir));
                    known
                        .get(&format!("text:{text}"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                } else {
                    None
                };
                out.push(Map::from_iter([
                    ("kind".to_string(), Value::from("assistant")),
                    (
                        "text".to_string(),
                        Value::from(whole.clone().unwrap_or_else(|| text.to_string())),
                    ),
                    (
                        "partial".to_string(),
                        Value::Bool(text.chars().count() == OLD_TEXT_CUT && whole.is_none()),
                    ),
                    ("ts".to_string(), ev.get("ts").cloned().unwrap_or(Value::Null)),
                ]));
            }
            "tool_call" => {
                if let Some(call) = pending.take() {
                    out.push(call);
                }
                let raw = ev.get("args").and_then(Value::as_str).unwrap_or("");
                let args = if raw.chars().count() == 3000 {
                    let known = known.get_or_insert_with(|| known_calls(dir));
                    tool_args(raw, Some(known))
                } else {
                    tool_args(raw, None)
                };
                let tool = ev.get("tool").and_then(Value::as_str).unwrap_or("");
                if tool == "finish" {
                    // Sessions recorded while the model ended a task with finish.
                    out.push(Map::from_iter([
                        ("kind".to_string(), Value::from("finish")),
                        (
                            "summary".to_string(),
                            Value::from(args.get("summary").and_then(Value::as_str).unwrap_or("")),
                        ),
                        (
                            "partial".to_string(),
                            Value::Bool(args.get("_partial").map(|v| v.is_truthy()).unwrap_or(false)),
                        ),
                        ("ts".to_string(), ev.get("ts").cloned().unwrap_or(Value::Null)),
                    ]));
                } else {
                    pending = Some(Map::from_iter([
                        ("kind".to_string(), Value::from(tool)),
                        ("args".to_string(), Value::Object(args)),
                        ("result".to_string(), Value::Null),
                    ]));
                }
            }
            "tool_result" => {
                let matches = pending
                    .as_ref()
                    .map(|p| p.get("kind") == ev.get("tool"))
                    .unwrap_or(false);
                if matches {
                    if let Some(mut call) = pending.take() {
                        call.insert("result".into(), Value::Object(ev.clone()));
                        out.push(call);
                    }
                }
            }
            "transcript_edit" => {
                let mut entry = Map::new();
                entry.insert("kind".into(), Value::from("edit"));
                entry.insert(
                    "you".into(),
                    Value::Bool(ev.get("when").and_then(Value::as_str) == Some("between turns")),
                );
                for (from, to) in [
                    ("items_before", "before"),
                    ("items_after", "after"),
                    ("tokens_before", "tokens_before"),
                    ("tokens_after_est", "tokens_after_est"),
                    ("images_before", "images_before"),
                    ("images_after", "images_after"),
                    ("viewed", "viewed"),
                ] {
                    entry.insert(to.to_string(), ev.get(from).cloned().unwrap_or(Value::Null));
                }
                out.push(entry);
            }
            "compaction" | "compaction_failed" => {
                let mut entry = Map::new();
                entry.insert("kind".into(), Value::from(kind));
                for key in [
                    "tokens_before",
                    "estimated_tokens_after",
                    "error",
                    "archive",
                    "fallback",
                ] {
                    entry.insert(key.to_string(), ev.get(key).cloned().unwrap_or(Value::Null));
                }
                out.push(entry);
            }
            "interrupt" => out.push(Map::from_iter([
                ("kind".to_string(), Value::from("interrupt")),
                ("ts".to_string(), ev.get("ts").cloned().unwrap_or(Value::Null)),
            ])),
            "reasoning" => out.push(Map::from_iter([
                ("kind".to_string(), Value::from("reasoning")),
                (
                    "text".to_string(),
                    Value::from(ev.get("text").and_then(Value::as_str).unwrap_or("")),
                ),
                ("ts".to_string(), ev.get("ts").cloned().unwrap_or(Value::Null)),
            ])),
            "changes" => out.push(Map::from_iter([
                ("kind".to_string(), Value::from("changes")),
                (
                    "files".to_string(),
                    ev.get("files").cloned().unwrap_or_else(|| json!([])),
                ),
                ("commit".to_string(), ev.get("commit").cloned().unwrap_or(Value::Null)),
                ("to".to_string(), ev.get("to").cloned().unwrap_or(Value::Null)),
            ])),
            "rewind" => out.push(Map::from_iter([
                ("kind".to_string(), Value::from("rewind")),
                ("users".to_string(), ev.get("users").cloned().unwrap_or(Value::Null)),
            ])),
            "refusal" => out.push(Map::from_iter([
                ("kind".to_string(), Value::from("refusal")),
                ("details".to_string(), ev.get("details").cloned().unwrap_or(Value::Null)),
            ])),
            "turn_end" => out.push(Map::from_iter([
                ("kind".to_string(), Value::from("turn_end")),
                ("status".to_string(), ev.get("status").cloned().unwrap_or(Value::Null)),
                (
                    "summary".to_string(),
                    Value::from(ev.get("summary").and_then(Value::as_str).unwrap_or("")),
                ),
                ("ts".to_string(), ev.get("ts").cloned().unwrap_or(Value::Null)),
            ])),
            "model_call" => {
                let mut entry = Map::new();
                entry.insert("kind".into(), Value::from("step"));
                for key in ["model", "input_tokens", "cached_tokens", "output_tokens"] {
                    entry.insert(key.to_string(), ev.get(key).cloned().unwrap_or(Value::Null));
                }
                out.push(entry);
            }
            _ => {}
        }
    }
    if let Some(call) = pending {
        out.push(call);
    }
    out
}

const MAX_BASH_OUTPUT_BYTES: u64 = 4 * 1024 * 1024;

/// The command's full output from its output file inside `session_dir`, without the `$ command` line the file
/// starts with. Paths outside `session_dir` or traversed through symlinks are rejected and return `""`.
pub fn bash_output(session_dir: &Path, entry: &Map<String, Value>) -> String {
    let result = entry.get("result").and_then(Value::as_object);
    let path = result
        .and_then(|r| r.get("output"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if path.is_empty() {
        return String::new();
    }
    let Ok(file) = crate::safepath::open_readonly_within(session_dir, Path::new(path)) else {
        return String::new();
    };
    let mut buf = Vec::new();
    if file.take(MAX_BASH_OUTPUT_BYTES).read_to_end(&mut buf).is_err() {
        return String::new();
    }
    let text = String::from_utf8_lossy(&buf).into_owned();
    let command = entry.get("args").and_then(|a| a.get("command")).and_then(Value::as_str);
    if let Some(command) = command {
        let prefix = format!("$ {command}\n");
        if text.starts_with(&prefix) {
            return text[prefix.len()..].to_string();
        }
    }
    if text.starts_with("$ ") {
        if let Some((_, rest)) = text.split_once('\n') {
            return rest.to_string();
        }
    }
    text
}

/// The images a session stored, in the order they were sent.
pub fn stored_images(dir: &Path) -> Vec<PathBuf> {
    let folder = dir.join("images");
    let Ok(entries) = fs::read_dir(&folder) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    found.sort();
    found
}

/// Store an image in the session's images/ under the next number, returning its path.
pub fn store_image(dir: &Path, data: &[u8]) -> std::io::Result<PathBuf> {
    let folder = dir.join("images");
    crate::home::private_dir(&folder)?;
    let ext = match image_mime(data) {
        "image/png" => ".png",
        "image/jpeg" => ".jpg",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        _ => ".bin",
    };
    // The stem is the number ("0002.png"): the extension is not part of it.
    let mut number = fs::read_dir(&folder)?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.split('.').next()?.parse::<u32>().ok()
        })
        .max()
        .unwrap_or(0)
        + 1;
    loop {
        let path = folder.join(format!("{number:04}{ext}"));
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&path) {
            Ok(mut file) => {
                if let Err(err) = file.write_all(data) {
                    drop(file);
                    let _ = fs::remove_file(&path);
                    return Err(err);
                }
                return Ok(path);
            }
            // Another writer may have chosen this number meanwhile.
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => number += 1,
            Err(err) => return Err(err),
        }
    }
}

fn num(value: Option<&Value>) -> i64 {
    value.and_then(Value::as_i64).unwrap_or(0)
}

fn kfmt(n: f64) -> String {
    if n >= 1e6 {
        format!("{:.1}M", n / 1e6)
    } else if n >= 1e3 {
        format!("{:.1}K", n / 1e3)
    } else {
        format!("{}", n as i64)
    }
}

/// What a context edit did, in tokens: "48.2K → ≈9.6K tokens (-80%)"; in items when no request has reported usage
/// yet.
pub fn edit_note(data: &Map<String, Value>) -> String {
    let t0 = num(data.get("tokens_before"));
    let t1 = data.get("tokens_after_est").and_then(Value::as_f64);
    let mut note = match t1 {
        Some(t1) if t0 != 0 => format!(
            "{} → ≈{} tokens ({:+.0}%)",
            kfmt(t0 as f64),
            kfmt(t1),
            100.0 * (t1 - t0 as f64) / t0 as f64
        ),
        _ => format!(
            "{} → {} items",
            display_value(data.get("before").unwrap_or(&Value::Null)),
            display_value(data.get("after").unwrap_or(&Value::Null))
        ),
    };
    let images = num(data.get("images_after")) - num(data.get("images_before"));
    if images != 0 {
        note.push_str(&format!(
            " · {images:+} image{}",
            if images.abs() != 1 { "s" } else { "" }
        ));
    }
    note
}

/// The images a model put into its context to view them: "2 images · 1400×954, 1400×954".
pub fn viewed_note(viewed: &Value) -> String {
    let items: Vec<&Map<String, Value>> = match viewed {
        Value::Object(map) => vec![map],
        Value::Array(items) => items.iter().filter_map(Value::as_object).collect(),
        _ => Vec::new(),
    };
    let sizes: Vec<String> = items
        .iter()
        .map(|v| match v.get("w").and_then(Value::as_i64) {
            Some(w) if w != 0 => format!("{w}×{}", v.get("h").and_then(Value::as_i64).unwrap_or(0)),
            _ => format!("{} KB", v.get("kb").and_then(Value::as_i64).unwrap_or(0)),
        })
        .collect();
    let mut shown = sizes.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
    if sizes.len() > 3 {
        shown.push_str(&format!(", +{}", sizes.len() - 3));
    }
    format!(
        "{} image{} · {shown}",
        items.len(),
        if items.len() != 1 { "s" } else { "" }
    )
}

/// What compaction did, formatted for display.
pub fn compaction_note(data: &Map<String, Value>) -> String {
    if let Some(error) = data.get("error").filter(|e| e.is_truthy()) {
        return format!("Context compaction skipped: {}", display_value(error));
    }
    let head = if data.get("fallback").map(|v| v.is_truthy()).unwrap_or(false) {
        "Context nearly full, compacted as a fallback"
    } else {
        "Context compacted"
    };
    format!(
        "{head}: {} → ~{} tokens; original transcript archived",
        thousands(num(data.get("tokens_before"))),
        thousands(num(data.get("estimated_tokens_after"))),
    )
}

#[cfg(test)]
mod tests;
