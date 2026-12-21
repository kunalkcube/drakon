//! A lossless record of what the model was sent and what came back, cheap enough to keep for every call.
//!
//! The trace lives outside every directory the model reads or edits ([`trace_dir`]): it holds the context the model
//! removed, so the model must not be able to look it up there. Two files:
//!
//! ```text
//! blobs.jsonl      every distinct JSON value once, keyed by the sha256 of its JSON: {"h": ..., "v": ...}
//! requests.jsonl   per attempt to call the model, a request line and then its outcome:
//!     {"n": 7, "kind": "request", "ts": ..., "turn": 5, "frame": h, "key": "input", "keep": 41, "add": [h, ...],
//!      "items": 43, "sha": ..., "bytes": ...}
//!     {"n": 7, "kind": "response", "ts": ..., "ok": true, "latency_s": ..., "output": [h, ...], "usage": {...}}
//!     {"n": 8, "kind": "response", "ts": ..., "ok": false, "status": 429, "error": "<the whole error body>"}
//!     {"kind": "edit", "ts": ..., "turn": 9, "when": "mid-turn", "removed": [h, ...], "added": [h, ...],
//!      "after": [...]}
//!     {"n": 7, "kind": "summary", "ts": ..., "text": "**Checking the tests** ..."}
//! ```
//!
//! A request is its frame (everything but the item list: model, instructions, tools, settings) with the item list
//! put back under `key`; the list is the first `keep` items of the previous request's list followed by `add`.
//! Retries and the usual append-only growth therefore cost a few hashes per call, and the transcript's items are
//! stored once however often they are sent. `sha` is the sha256 of the JSON text sent over HTTP, so
//! [`Reader::check`] can verify a rebuilt request.
//!
//! Nothing here is shown to the model; the record only grows (resumed sessions continue it).

use crate::support::{json_text, now, sha256_hex};
use serde::ser::{SerializeMap, SerializeSeq};
use serde::Serialize;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// Where the item list sits in a stored frame.
pub const HOLE: &str = "<items>";

/// Where the trace of a run rooted at *root* goes: beside it, never inside. A Drakon session
/// (`$DRAKON_HOME/sessions/<id>`) uses `$DRAKON_HOME/trace/<id>`; anything else a hidden sibling,
/// `.<name>.trace`.
pub fn trace_dir(root: &Path) -> PathBuf {
    let parent = root.parent().unwrap_or(Path::new("."));
    let name = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if parent.file_name().map(|n| n == "sessions").unwrap_or(false) {
        return parent.parent().unwrap_or(Path::new(".")).join("trace").join(name);
    }
    parent.join(format!(".{name}.trace"))
}

fn mark_single_item(item: &Value) -> Value {
    let mut cloned = item.clone();
    if let Some(last_obj) = cloned
        .as_object_mut()
        .and_then(|o| o.get_mut("content"))
        .and_then(Value::as_array_mut)
        .and_then(|c| c.last_mut())
        .and_then(Value::as_object_mut)
    {
        last_obj.insert("cache_control".into(), serde_json::json!({"type": "ephemeral"}));
    }
    cloned
}

/// *items* with a prompt-cache breakpoint on the last content block of each item in *points*; the items passed in
/// are not changed.
pub fn mark_cache_points(items: &[Value], points: Option<&[usize]>) -> Vec<Value> {
    let Some(points) = points else {
        return items.to_vec();
    };
    if points.is_empty() {
        return items.to_vec();
    }
    let mut out = items.to_vec();
    for &i in points {
        if let Some(last_obj) = out
            .get_mut(i)
            .and_then(Value::as_object_mut)
            .and_then(|o| o.get_mut("content"))
            .and_then(Value::as_array_mut)
            .and_then(|c| c.last_mut())
            .and_then(Value::as_object_mut)
        {
            last_obj.insert("cache_control".into(), serde_json::json!({"type": "ephemeral"}));
        }
    }
    out
}

/// Every record of a JSON-lines file; a line cut by a crash mid-write is skipped.
pub fn lines(path: &Path) -> Vec<Value> {
    let Ok(file) = File::open(path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                if let Ok(val) = serde_json::from_str::<Value>(&line) {
                    out.push(val);
                }
            }
            Err(_) => break,
        }
    }
    out
}

/// Stream a JSONL file line-by-line, validating the final line and repairing crash truncation:
/// - If the final line is invalid JSON, truncate the file back to the last complete `\n` (leaving `offset`).
/// - If the final line is valid JSON but lacks a trailing `\n`, append `\n` so subsequent appends stay well-formed.
fn scan_and_repair_jsonl<F>(path: &Path, mut on_line: F) -> io::Result<()>
where
    F: FnMut(&str, bool),
{
    if !path.exists() {
        return Ok(());
    }
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    let mut reader = BufReader::new(file.try_clone()?);
    let mut buf = Vec::new();
    let mut offset = 0u64;
    let mut truncate_to: Option<u64> = None;
    let mut append_newline = false;
    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        let is_last = reader.fill_buf()?.is_empty();
        let has_newline = buf.ends_with(b"\n");
        let slice = if has_newline { &buf[..buf.len() - 1] } else { &buf[..] };
        let slice = slice.strip_suffix(b"\r").unwrap_or(slice);
        if is_last {
            if slice.is_empty() && has_newline {
                break;
            }
            let valid = std::str::from_utf8(slice)
                .ok()
                .filter(|s| serde_json::from_str::<Value>(s).is_ok());
            if let Some(text) = valid {
                on_line(text, true);
                if !has_newline {
                    append_newline = true;
                }
            } else {
                truncate_to = Some(offset);
            }
            break;
        }
        if let Ok(text) = std::str::from_utf8(slice) {
            on_line(text, false);
        }
        offset += n as u64;
    }
    drop(reader);
    if let Some(len) = truncate_to {
        file.set_len(len)?;
    } else if append_newline {
        file.seek(SeekFrom::End(0))?;
        file.write_all(b"\n")?;
    }
    Ok(())
}

struct CountingSha {
    hasher: Sha256,
    bytes: usize,
}

impl CountingSha {
    fn new() -> Self {
        Self {
            hasher: Sha256::new(),
            bytes: 0,
        }
    }

    fn finish(self) -> (String, usize) {
        (hex::encode(self.hasher.finalize()), self.bytes)
    }
}

impl Write for CountingSha {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.hasher.update(buf);
        self.bytes += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Serializes *items* with cache breakpoints at *points* without cloning unmarked items.
struct MarkedItems<'a> {
    items: &'a [Value],
    points: &'a [usize],
}

impl Serialize for MarkedItems<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.items.len()))?;
        for (i, item) in self.items.iter().enumerate() {
            if self.points.contains(&i) {
                seq.serialize_element(&mark_single_item(item))?;
            } else {
                seq.serialize_element(item)?;
            }
        }
        seq.end()
    }
}

/// Serializes a request body with *key* optionally replaced by marked items or `HOLE`, without cloning *body*.
struct BodyView<'a> {
    body: &'a Map<String, Value>,
    key: &'a str,
    replacement: BodyReplacement<'a>,
}

enum BodyReplacement<'a> {
    Marked(&'a [Value], &'a [usize]),
    Hole,
}

impl Serialize for BodyView<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.body.len()))?;
        for (k, v) in self.body {
            if k == self.key {
                match self.replacement {
                    BodyReplacement::Marked(items, points) => {
                        map.serialize_entry(k, &MarkedItems { items, points })?;
                    }
                    BodyReplacement::Hole => {
                        map.serialize_entry(k, HOLE)?;
                    }
                }
            } else {
                map.serialize_entry(k, v)?;
            }
        }
        map.end()
    }
}

/// Appends one request/response after another to a trace directory.
#[derive(Debug)]
pub struct Trace {
    blobs_path: PathBuf,
    requests_path: PathBuf,
    blobs_file: Option<File>,
    requests_file: Option<File>,
    seen: BTreeSet<String>,
    /// The last request's number.
    pub n: u64,
    last: Vec<String>,
    /// Cached `(item, hash)` from the previous request so unchanged prefix items skip JSON serialization & SHA-256.
    last_items: Vec<(Value, String)>,
}

impl Trace {
    /// Open (or continue) the trace in *directory*.
    pub fn open(directory: &Path) -> std::io::Result<Self> {
        fs::create_dir_all(directory)?;
        let mut trace = Self {
            blobs_path: directory.join("blobs.jsonl"),
            requests_path: directory.join("requests.jsonl"),
            blobs_file: None,
            requests_file: None,
            seen: BTreeSet::new(),
            n: 0,
            last: Vec::new(),
            last_items: Vec::new(),
        };
        scan_and_repair_jsonl(&trace.blobs_path, |line, is_last| {
            if !is_last
                && line.starts_with("{\"h\":\"")
                && line.len() >= 71
                && line.is_char_boundary(6)
                && line.is_char_boundary(70)
                && line.as_bytes().get(70) == Some(&b'"')
                && line.ends_with('}')
            {
                trace.seen.insert(line[6..70].to_string());
            } else if let Ok(rec) = serde_json::from_str::<Value>(line) {
                if let Some(h) = rec.get("h").and_then(Value::as_str) {
                    trace.seen.insert(h.to_string());
                }
            }
        })?;
        scan_and_repair_jsonl(&trace.requests_path, |line, _is_last| {
            let Ok(rec) = serde_json::from_str::<Value>(line) else {
                return;
            };
            if rec.get("kind").and_then(Value::as_str) == Some("request") {
                let keep = rec.get("keep").and_then(Value::as_u64).unwrap_or(0) as usize;
                let mut list: Vec<String> = trace.last.iter().take(keep).cloned().collect();
                if let Some(add) = rec.get("add").and_then(Value::as_array) {
                    for h in add {
                        if let Some(h) = h.as_str() {
                            list.push(h.to_string());
                        }
                    }
                }
                trace.n = rec.get("n").and_then(Value::as_u64).unwrap_or(0);
                trace.last = list;
            }
        })?;
        Ok(trace)
    }

    fn blobs_writer(&mut self) -> Option<&mut File> {
        if self.blobs_file.is_none() {
            self.blobs_file = OpenOptions::new().create(true).append(true).open(&self.blobs_path).ok();
        }
        self.blobs_file.as_mut()
    }

    fn requests_writer(&mut self) -> Option<&mut File> {
        if self.requests_file.is_none() {
            self.requests_file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.requests_path)
                .ok();
        }
        self.requests_file.as_mut()
    }

    fn put_json_text(&mut self, text: &str) -> String {
        let h = sha256_hex(text.as_bytes());
        if !self.seen.contains(&h) {
            let mut line = String::with_capacity(text.len() + 80);
            line.push_str("{\"h\":\"");
            line.push_str(&h);
            line.push_str("\",\"v\":");
            line.push_str(text);
            line.push_str("}\n");
            if let Some(f) = self.blobs_writer() {
                if f.write_all(line.as_bytes()).is_ok() {
                    self.seen.insert(h.clone());
                }
            }
        }
        h
    }

    /// Store *value* once and return the hash it is filed under.
    pub fn put(&mut self, value: &Value) -> String {
        let text = json_text(value);
        self.put_json_text(&text)
    }

    /// Record a request about to be sent (its items unmarked, *cache_points* beside them); returns its number for
    /// [`Trace::response`].
    pub fn request(&mut self, body: &Map<String, Value>, key: &str, turn: i64, cache_points: Option<&[usize]>) -> u64 {
        let items: &[Value] = match body.get(key) {
            Some(Value::Array(items)) => items.as_slice(),
            _ => &[],
        };
        let mut hs = Vec::with_capacity(items.len());
        let mut next_cache: Vec<(Value, String)> = Vec::with_capacity(items.len());
        let prev_items = std::mem::take(&mut self.last_items);
        let mut prev_iter = prev_items.into_iter();
        for item in items {
            let prev = prev_iter.next();
            let h = match prev {
                Some((prev_val, prev_hash)) if prev_val == *item && self.seen.contains(&prev_hash) => {
                    next_cache.push((prev_val, prev_hash.clone()));
                    prev_hash
                }
                _ => {
                    let h = self.put(item);
                    next_cache.push((item.clone(), h.clone()));
                    h
                }
            };
            hs.push(h);
        }
        self.last_items = next_cache;

        let mut keep = 0;
        while keep < hs.len().min(self.last.len()) && hs[keep] == self.last[keep] {
            keep += 1;
        }
        let mut counter = CountingSha::new();
        let points = cache_points.unwrap_or(&[]);
        if !points.is_empty() {
            let view = BodyView {
                body,
                key,
                replacement: BodyReplacement::Marked(items, points),
            };
            let _ = serde_json::to_writer(&mut counter, &view);
        } else {
            let _ = serde_json::to_writer(&mut counter, body);
        }
        let (sent_sha, sent_bytes) = counter.finish();

        let frame_view = BodyView {
            body,
            key,
            replacement: BodyReplacement::Hole,
        };
        let frame_text = serde_json::to_string(&frame_view).unwrap_or_default();
        let frame_hash = self.put_json_text(&frame_text);

        self.n += 1;
        let mut rec = Map::new();
        rec.insert("n".into(), Value::from(self.n));
        rec.insert("kind".into(), Value::from("request"));
        rec.insert("ts".into(), Value::from(round3(now())));
        rec.insert("turn".into(), Value::from(turn));
        rec.insert("frame".into(), Value::from(frame_hash));
        rec.insert("key".into(), Value::from(key));
        rec.insert("keep".into(), Value::from(keep));
        rec.insert("add".into(), Value::from(hs[keep..].to_vec()));
        rec.insert("items".into(), Value::from(hs.len()));
        rec.insert("sha".into(), Value::from(sent_sha));
        rec.insert("bytes".into(), Value::from(sent_bytes));
        if !points.is_empty() {
            rec.insert("cache_points".into(), Value::from(points.to_vec()));
        }
        self.write(&rec);
        self.last = hs;
        self.n
    }

    /// Record what came of request *n*: `output` items are stored and only their hashes kept.
    pub fn response(&mut self, n: u64, ok: bool, mut fields: Map<String, Value>) {
        if let Some(Value::Array(output)) = fields.remove("output") {
            let hashes: Vec<Value> = output.iter().map(|it| Value::from(self.put(it))).collect();
            fields.insert("output".into(), Value::Array(hashes));
        }
        let mut rec = Map::new();
        rec.insert("n".into(), Value::from(n));
        rec.insert("kind".into(), Value::from("response"));
        rec.insert("ts".into(), Value::from(round3(now())));
        rec.insert("ok".into(), Value::from(ok));
        rec.extend(fields);
        self.write(&rec);
    }

    /// Something else about request *n*, e.g. a streamed reasoning summary (`"summary"`, `text=...`).
    pub fn note(&mut self, n: Option<u64>, kind: &str, mut fields: Map<String, Value>) {
        let mut rec = Map::new();
        rec.insert("n".into(), n.map(Value::from).unwrap_or(Value::Null));
        rec.insert("kind".into(), Value::from(kind));
        rec.insert("ts".into(), Value::from(round3(now())));
        rec.append(&mut fields);
        self.write(&rec);
    }

    /// A context edit: the items before it (*old*, without this turn's tail) and after it (*new*).
    pub fn edit(&mut self, turn: i64, when: &str, old: &[Value], new: &[Value]) {
        let before: Vec<String> = old.iter().map(|it| self.put(it)).collect();
        let after: Vec<String> = new.iter().map(|it| self.put(it)).collect();
        let in_before: BTreeSet<&String> = before.iter().collect();
        let in_after: BTreeSet<&String> = after.iter().collect();
        let removed: Vec<String> = before.iter().filter(|h| !in_after.contains(h)).cloned().collect();
        let added: Vec<String> = after.iter().filter(|h| !in_before.contains(h)).cloned().collect();
        let mut rec = Map::new();
        rec.insert("kind".into(), Value::from("edit"));
        rec.insert("ts".into(), Value::from(round3(now())));
        rec.insert("turn".into(), Value::from(turn));
        rec.insert("when".into(), Value::from(when));
        rec.insert("removed".into(), Value::from(removed));
        rec.insert("added".into(), Value::from(added));
        rec.insert("after".into(), Value::from(after));
        self.write(&rec);
    }

    fn write(&mut self, rec: &Map<String, Value>) {
        let mut buf = Vec::new();
        if serde_json::to_writer(&mut buf, rec).is_ok() {
            buf.push(b'\n');
            if let Some(f) = self.requests_writer() {
                let _ = f.write_all(&buf);
            }
        }
    }
}

fn round3(seconds: f64) -> f64 {
    (seconds * 1000.0).round() / 1000.0
}

/// Rebuilds what a run's model calls sent and received, and what its context edits did, from its trace dir.
#[derive(Debug)]
pub struct Reader {
    blobs: BTreeMap<String, Value>,
    /// Request records by number.
    pub requests: BTreeMap<u64, Map<String, Value>>,
    /// Response records by request number.
    pub responses: BTreeMap<u64, Vec<Map<String, Value>>>,
    /// Context edits, in order.
    pub edits: Vec<Map<String, Value>>,
    /// Everything else, e.g. reasoning summaries.
    pub notes: Vec<Map<String, Value>>,
}

impl Reader {
    /// Read every record of the trace in *directory*.
    pub fn open(directory: &Path) -> Self {
        let mut blobs = BTreeMap::new();
        for rec in lines(&directory.join("blobs.jsonl")) {
            if let (Some(h), Some(v)) = (rec.get("h").and_then(Value::as_str), rec.get("v")) {
                blobs.insert(h.to_string(), v.clone());
            }
        }
        let mut reader = Self {
            blobs,
            requests: BTreeMap::new(),
            responses: BTreeMap::new(),
            edits: Vec::new(),
            notes: Vec::new(),
        };
        let mut last: Vec<String> = Vec::new();
        for rec in lines(&directory.join("requests.jsonl")) {
            let Some(obj) = rec.as_object() else {
                continue;
            };
            match obj.get("kind").and_then(Value::as_str) {
                Some("request") => {
                    let keep = obj.get("keep").and_then(Value::as_u64).unwrap_or(0) as usize;
                    let mut list: Vec<String> = last.iter().take(keep).cloned().collect();
                    if let Some(add) = obj.get("add").and_then(Value::as_array) {
                        for h in add {
                            if let Some(h) = h.as_str() {
                                list.push(h.to_string());
                            }
                        }
                    }
                    last = list.clone();
                    let mut rec = obj.clone();
                    rec.insert("list".into(), Value::from(list));
                    if let Some(n) = obj.get("n").and_then(Value::as_u64) {
                        reader.requests.insert(n, rec);
                    }
                }
                Some("edit") => reader.edits.push(obj.clone()),
                Some("response") => {
                    if let Some(n) = obj.get("n").and_then(Value::as_u64) {
                        reader.responses.entry(n).or_default().push(obj.clone());
                    }
                }
                _ => reader.notes.push(obj.clone()),
            }
        }
        reader
    }

    /// Request *n* exactly as it was sent.
    pub fn body(&self, n: u64) -> Option<Value> {
        let rec = self.requests.get(&n)?;
        let frame = rec
            .get("frame")
            .and_then(Value::as_str)
            .and_then(|h| self.blobs.get(h))?;
        let mut frame = frame.as_object()?.clone();
        let key = rec.get("key").and_then(Value::as_str)?;
        let list: Vec<Value> = rec
            .get("list")?
            .as_array()?
            .iter()
            .filter_map(|h| h.as_str().and_then(|h| self.blobs.get(h)).cloned())
            .collect();
        let points: Vec<usize> = rec
            .get("cache_points")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|v| v.as_u64().map(|v| v as usize)).collect())
            .unwrap_or_default();
        frame.insert(key.to_string(), Value::Array(mark_cache_points(&list, Some(&points))));
        Some(Value::Object(frame))
    }

    /// Whether the rebuilt request *n* hashes to the sha recorded when it was sent.
    pub fn check(&self, n: u64) -> bool {
        let Some(body) = self.body(n) else {
            return false;
        };
        let recorded = self
            .requests
            .get(&n)
            .and_then(|r| r.get("sha"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        sha256_hex(json_text(&body).as_bytes()) == recorded
    }

    /// The output items of the first successful response to request *n*.
    pub fn output(&self, n: u64) -> Option<Vec<Value>> {
        let records = self.responses.get(&n)?;
        for rec in records {
            if rec.get("ok").and_then(Value::as_bool) == Some(true) {
                if let Some(Value::Array(hashes)) = rec.get("output") {
                    return Some(
                        hashes
                            .iter()
                            .filter_map(|h| h.as_str().and_then(|h| self.blobs.get(h)).cloned())
                            .collect(),
                    );
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn trace_dir_is_never_inside_the_session() {
        let session = Path::new("/home/u/.drakon/sessions/abc");
        assert_eq!(trace_dir(session), Path::new("/home/u/.drakon/trace/abc"));
        assert_eq!(trace_dir(Path::new("/app")), Path::new("/.app.trace"));
    }

    #[test]
    fn round_trip_request_and_response() {
        let dir = tempfile::tempdir().unwrap();
        let trace_dir = dir.path().join("t");
        let mut trace = Trace::open(&trace_dir).unwrap();
        let items = vec![json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]})];
        let body = serde_json::json!({"model": "gpt-6-astra", "input": items, "stream": true});
        let n = trace.request(body.as_object().unwrap(), "input", 1, None);
        assert_eq!(n, 1);
        trace.response(
            n,
            true,
            Map::from_iter([
                ("output".into(), json!([{"type": "message"}])),
                ("usage".into(), json!({"input_tokens": 3})),
            ]),
        );
        trace.note(Some(n), "summary", Map::from_iter([("text".into(), json!("thinking"))]));
        trace.edit(1, "mid-turn", &items, &[]);

        let reader = Reader::open(&trace_dir);
        assert_eq!(reader.body(n).unwrap(), body);
        assert!(reader.check(n));
        assert_eq!(reader.output(n).unwrap(), vec![json!({"type": "message"})]);
        assert_eq!(reader.edits.len(), 1);
        assert_eq!(reader.edits[0]["when"], "mid-turn");
        assert_eq!(reader.edits[0]["removed"].as_array().unwrap().len(), 1);
        assert_eq!(reader.notes.len(), 1);
        assert_eq!(reader.notes[0]["text"], "thinking");
    }

    #[test]
    fn append_only_growth_costs_only_the_new_items() {
        let dir = tempfile::tempdir().unwrap();
        let mut trace = Trace::open(dir.path()).unwrap();
        let first = json!({"input": [{"a": 1}, {"b": 2}]});
        trace.request(first.as_object().unwrap(), "input", 1, None);
        let second = json!({"input": [{"a": 1}, {"b": 2}, {"c": 3}]});
        trace.request(second.as_object().unwrap(), "input", 2, None);
        let reader = Reader::open(dir.path());
        let rec = &reader.requests[&2];
        assert_eq!(rec["keep"], 2);
        assert_eq!(rec["add"].as_array().unwrap().len(), 1);
        assert!(reader.check(2));
    }

    #[test]
    fn resumed_trace_continues_numbering() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut trace = Trace::open(dir.path()).unwrap();
            let body = json!({"input": [{"x": 1}]});
            trace.request(body.as_object().unwrap(), "input", 1, None);
        }
        let mut trace = Trace::open(dir.path()).unwrap();
        assert_eq!(trace.n, 1);
        let body = json!({"input": [{"x": 1}, {"y": 2}]});
        assert_eq!(trace.request(body.as_object().unwrap(), "input", 2, None), 2);
        // The blob already stored the first time is not written again.
        let text = fs::read_to_string(dir.path().join("blobs.jsonl")).unwrap();
        assert_eq!(text.lines().filter(|l| l.contains("\"x\"")).count(), 1);
    }

    #[test]
    fn trace_open_handles_multibyte_blobs_line_without_panicking() {
        let dir = tempfile::tempdir().unwrap();
        // Byte 70 falls in the middle of a multi-byte UTF-8 character (`é` is 2 bytes).
        let non_ascii = format!("{{\"h\":\"{}\",\"v\":1}}\n", "é".repeat(40));
        fs::write(dir.path().join("blobs.jsonl"), non_ascii).unwrap();
        let trace = Trace::open(dir.path()).unwrap();
        assert!(trace.seen.contains(&"é".repeat(40)));
    }

    #[test]
    fn trace_open_repairs_crash_truncated_tail_and_rewrites_blob() {
        let dir = tempfile::tempdir().unwrap();
        let val = json!({"hello": "world"});
        let text = json_text(&val);
        let h = sha256_hex(text.as_bytes());
        // Simulate a crash mid-write after byte 70 (the hash is present, but the JSON value is truncated).
        let truncated = format!("{{\"h\":\"{h}\",\"v\":{{\"hello\":\"wor");
        fs::write(dir.path().join("blobs.jsonl"), &truncated).unwrap();
        fs::write(dir.path().join("requests.jsonl"), "{\"n\":1,\"kind\":\"req").unwrap();

        let mut trace = Trace::open(dir.path()).unwrap();
        assert!(!trace.seen.contains(&h), "truncated blob must not poison seen");
        let body = json!({"input": [val.clone()]});
        let n = trace.request(body.as_object().unwrap(), "input", 1, None);
        assert_eq!(n, 1);

        let reader = Reader::open(dir.path());
        assert_eq!(reader.body(n).unwrap(), body);
        assert!(reader.check(n));
    }

    #[test]
    fn cache_points_are_recorded_beside_unmarked_items() {
        let dir = tempfile::tempdir().unwrap();
        let mut trace = Trace::open(dir.path()).unwrap();
        let items = vec![
            json!({"role": "user", "content": [{"type": "text", "text": "a"}]}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "b"}]}),
        ];
        let body = json!({"messages": items, "model": "claude-opus-5"});
        let n = trace.request(body.as_object().unwrap(), "messages", 3, Some(&[0]));
        let reader = Reader::open(dir.path());
        // The stored items are unmarked, so an unchanged item does not look edited when the breakpoint moves.
        assert!(reader.blobs.values().any(|v| v == &items[0]));
        let rebuilt = reader.body(n).unwrap();
        assert_eq!(
            rebuilt["messages"][0]["content"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert!(reader.check(n));
    }
}
