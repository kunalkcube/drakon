//! History normalization and context-edit payloads.

use std::path::Path;

use drakon_core::home::Truthy;
use drakon_core::timeline::{self, compaction_note, edit_note, viewed_note};
use serde_json::{json, Map, Value};

use crate::util::truthy;

/// Clip long text to `limit` characters, keeping the start and the end with a character-count marker.
pub fn clip_chars(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_string();
    }
    let total = text.chars().count();
    if total <= limit {
        return text.to_string();
    }
    let head_len = limit / 2;
    let tail_len = limit - head_len;
    let head_end = if head_len == 0 {
        0
    } else {
        text.char_indices().nth(head_len).map(|(i, _)| i).unwrap_or(text.len())
    };
    let tail_start = if tail_len == 0 {
        text.len()
    } else {
        text.char_indices()
            .rev()
            .nth(tail_len - 1)
            .map(|(i, _)| i)
            .unwrap_or(text.len())
    };
    let omitted = total - limit;
    format!(
        "{}\n… {} characters …\n{}",
        &text[..head_end],
        drakon_core::session::thousands(omitted as i64),
        &text[tail_start..],
    )
}

/// Format a transcript edit event payload.
pub fn edit_event(data: &Map<String, Value>, you: bool) -> Value {
    if let Some(viewed) = data.get("viewed").filter(|v| v.is_truthy()) {
        return json!({
            "type": "context_edit",
            "viewed": true,
            "note": viewed_note(viewed),
        });
    }
    let before = data.get("tokens_before").cloned().unwrap_or(Value::Null);
    let after = data.get("tokens_after_est").cloned().unwrap_or(Value::Null);
    json!({
        "type": "context_edit",
        "you": you,
        "note": edit_note(data),
        "tokens_before": before,
        "tokens_after": after,
    })
}

/// The session so far as the events an interface shows, from its journal.
pub fn history(dir: &Path) -> Vec<Value> {
    history_with(dir, None, 0, 0)
}

/// `history` over the journal lines of one slice that starts at the person's message `first`;
/// `image_offset` is how many stored images belong to the messages before it.
pub fn history_with(
    dir: &Path,
    records: Option<&[Map<String, Value>]>,
    first: usize,
    image_offset: usize,
) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let mut asked: usize = first;
    let owned;
    let records: &[Map<String, Value>] = match records {
        Some(records) => records,
        None => {
            owned = timeline::journal(dir);
            &owned
        }
    };
    let mut stored = timeline::stored_images(dir).into_iter().skip(image_offset);
    // Track per-user-message stored image filenames in journal order and maintain an index of
    // non-queued turn start positions so rewinds truncate in O(1) without rescanning.
    let mut user_pictures: Vec<Vec<String>> = Vec::new();
    let mut turn_starts: Vec<usize> = Vec::new();
    for ev in records {
        let kind = ev.get("kind").and_then(Value::as_str).unwrap_or("");
        if kind == "user" {
            let count = ev
                .get("images")
                .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
                .unwrap_or(0);
            let mut names = Vec::new();
            if count > 0 {
                for _ in 0..count {
                    let Some(path) = stored.next() else {
                        break;
                    };
                    if let Some(name) = path.file_name() {
                        names.push(name.to_string_lossy().into_owned());
                    }
                }
            }
            if !ev.get("context_only").map(|v| v.is_truthy()).unwrap_or(false) {
                let queued = ev.get("queued").map(|v| v.is_truthy()).unwrap_or(false);
                if !queued {
                    turn_starts.push(user_pictures.len());
                }
                user_pictures.push(names);
            }
        } else if kind == "rewind" {
            let users = ev.get("users").and_then(Value::as_i64).unwrap_or(0).max(0) as usize;
            let local = users.saturating_sub(first);
            if let Some(&cut) = turn_starts.get(local) {
                user_pictures.truncate(cut);
                turn_starts.truncate(local);
            }
        }
    }
    let mut pictures_iter = user_pictures.into_iter();
    for e in timeline::timeline_events(dir, records, first) {
        let k = e.get("kind").and_then(Value::as_str).unwrap_or("").to_string();
        let ts = e.get("ts").cloned().unwrap_or(Value::Null);
        match k.as_str() {
            "user" => {
                let queued = e.get("queued").map(|v| v.is_truthy()).unwrap_or(false);
                let pics = pictures_iter.next().unwrap_or_default();
                let mut entry = Map::new();
                entry.insert("type".into(), json!("user"));
                entry.insert("text".into(), e.get("text").cloned().unwrap_or(Value::from("")));
                entry.insert("queued".into(), json!(queued));
                entry.insert("images".into(), e.get("images").cloned().unwrap_or(json!(0)));
                entry.insert("at".into(), ts.clone());
                entry.insert(
                    "pictures".into(),
                    Value::Array(pics.into_iter().map(Value::from).collect()),
                );
                if !queued {
                    entry.insert("n".into(), json!(asked));
                    asked += 1;
                }
                out.push(Value::Object(entry));
            }
            "shared" => {
                let text = e.get("text").and_then(Value::as_str).unwrap_or("");
                out.push(json!({"type": "shared", "text": clip_chars(text, crate::OUTPUT_MAX)}));
            }
            "assistant" => {
                out.push(json!({
                    "type": "assistant",
                    "text": e.get("text").cloned().unwrap_or(Value::from("")),
                    "at": ts,
                }));
            }
            "reasoning" => {
                out.push(json!({
                    "type": "thought",
                    "text": e.get("text").cloned().unwrap_or(Value::from("")),
                    "at": ts,
                }));
            }
            "finish" => {
                out.push(json!({
                    "type": "finish",
                    "summary": e.get("summary").cloned().unwrap_or(Value::from("")),
                    "at": ts,
                }));
            }
            "edit" => {
                let mut data = Map::new();
                for key in [
                    "tokens_before",
                    "tokens_after_est",
                    "before",
                    "after",
                    "viewed",
                    "images_before",
                    "images_after",
                ] {
                    data.insert(key.to_string(), e.get(key).cloned().unwrap_or(Value::Null));
                }
                let you = e.get("you").map(|v| v.is_truthy()).unwrap_or(false);
                out.push(edit_event(&data, you));
            }
            "compaction" | "compaction_failed" => {
                out.push(json!({"type": "compaction", "note": compaction_note(&e)}));
            }
            "interrupt" => {
                if let Some(last) = out.last_mut().and_then(Value::as_object_mut) {
                    if last.get("type").and_then(Value::as_str) == Some("assistant") {
                        last.insert("cut".into(), Value::Bool(true));
                    }
                }
                out.push(json!({"type": "interrupt", "at": ts}));
            }
            "refusal" => {
                out.push(json!({"type": "turn_end", "status": "stopped_refusal", "summary": ""}));
            }
            "turn_end" => {
                out.push(json!({
                    "type": "turn_end",
                    "status": e.get("status").cloned().unwrap_or(Value::Null),
                    "summary": e.get("summary").cloned().unwrap_or(Value::from("")),
                    "at": ts,
                }));
            }
            "changes" => {
                out.push(json!({
                    "type": "changes",
                    "files": e.get("files").cloned().unwrap_or_else(|| json!([])),
                    "commit": e.get("commit").cloned().unwrap_or(Value::Null),
                    "to": e.get("to").cloned().unwrap_or(Value::Null),
                }));
            }
            "bash" | "apply_patch" | "view_image" => {
                let result = e
                    .get("result")
                    .and_then(Value::as_object)
                    .filter(|r| !r.is_empty())
                    .cloned();
                let args = match e.get("args") {
                    Some(Value::Object(args)) if !args.contains_key("_truncated") => Value::Object(args.clone()),
                    Some(Value::Object(args)) => {
                        json!({"command": args.get("_truncated").cloned().unwrap_or(Value::Null)})
                    }
                    Some(other) => other.clone(),
                    None => Value::Object(Map::new()),
                };
                let done = result.as_ref().map(|r| !r.is_empty()).unwrap_or(false);
                let mut entry = Map::new();
                entry.insert("type".into(), json!("tool"));
                entry.insert("name".into(), json!(k));
                entry.insert("args".into(), args);
                entry.insert("done".into(), json!(done));
                entry.insert("ok".into(), json!(true));
                entry.insert("status".into(), json!(""));
                entry.insert(
                    "at".into(),
                    result
                        .as_ref()
                        .and_then(|r| r.get("ts"))
                        .cloned()
                        .unwrap_or(Value::Null),
                );
                if let Some(r) = result.as_ref().filter(|_| k == "bash") {
                    let duration = r.get("duration_s").and_then(Value::as_f64).unwrap_or(0.0);
                    let took = format!("{duration:.1}s");
                    let killed = truthy(r.get("killed"));
                    let exit_code = r.get("exit_code").and_then(Value::as_i64);
                    let ok = exit_code == Some(0) && !killed;
                    let body = timeline::bash_output(dir, &e);
                    entry.insert(
                        "output".into(),
                        json!(clip_chars(body.trim_end_matches('\n'), crate::OUTPUT_MAX)),
                    );
                    entry.insert("ok".into(), json!(ok));
                    let status = if killed {
                        format!("killed after {took}")
                    } else if ok {
                        took
                    } else {
                        let shown = match r.get("exit_code") {
                            Some(Value::Null) | None => "None".to_string(),
                            Some(v) => crate::util::py_str(v),
                        };
                        format!("exit {shown} · {took}")
                    };
                    entry.insert("status".into(), json!(status));
                } else if result.is_none() {
                    let stopped = truthy(e.get("stopped"));
                    entry.insert("ok".into(), json!(false));
                    entry.insert("status".into(), json!(if stopped { "stopped" } else { "no result" }));
                }
                out.push(Value::Object(entry));
            }
            _ => {}
        }
    }
    out
}
