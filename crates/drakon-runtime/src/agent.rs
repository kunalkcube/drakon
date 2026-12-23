//! The agent loop: one ReAct loop; the model decides everything else, including what stays in its context.
//!
//! A run lives in a session directory (`$DRAKON_SESSION`, default `/drakon`). Only transcript edits are adopted
//! at run time:
//!
//! ```text
//! prompt.md         system prompt; loaded once at startup
//! config.json       runtime settings; loaded once at startup (each key documented in the file)
//! task.md           the task statement (first user message)
//! transcript.json   the input items sent to the model, rewritten after every turn; an edited file replaces the
//!                   in-memory transcript before the next call (reverted, with the error shown, if the API rejects it)
//! log/              journal.jsonl (every call/tool/note), harness.log, outputs/ (full tool outputs), result.md
//! .state/           meta.json (counters, hashes), transcript.last_good.json, last_error.txt
//! ```
//!
//! The call trace (every request as sent, every outcome, every context edit) is kept outside this tree, in
//! [`crate::calltrace::trace_dir`], where the model does not look for the context it removed.

use crate::auth::{self, AuthStore};
use crate::calltrace::Trace;
use crate::compaction;
use crate::imagefiles::{self, ImageHost};
use crate::progress::Reminder;
use crate::providers::{self, AgentHost, Provider, ProviderError, StreamInterrupted, ToolCall, RESPONSES};
use crate::readyshell::ReadyShell;
use crate::shellenv;
use crate::support::{clock, now, read_json, sha256_hex, write_json};
use crate::{Result, RuntimeError, RuntimeEvent};
use fs2::FileExt;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub const VERSION: &str = crate::VERSION;

/// Seconds before the first retry; each further retry doubles it (with jitter).
pub const RETRY_DELAY_S: f64 = 0.2;
/// Seconds before retrying a lost connection (doubling to a minute).
pub const CONNECTION_RETRY_DELAY_S: f64 = 5.0;

/// Error codes retrying cannot fix (Sign in with ChatGPT, API quota/auth, and rejected requests).
pub const NON_RETRYABLE_CODES: &[&str] = &[
    "subscription_sharing_usage_limit_exceeded",
    "subscription_sharing_user_not_eligible",
    "subscription_sharing_unsupported_capability",
    "subscription_sharing_route_not_supported",
    "subscription_sharing_invalid_user",
    "chatpass_v2_scope_not_authorized",
    "chatpass_v2_invalid_authorization_context",
    "insufficient_quota",
    "quota_exceeded",
    "usage_limit_reached",
    "billing_hard_limit_reached",
    "invalid_api_key",
    "authentication_error",
    "permission_error",
    "invalid_request_error",
    "context_length_exceeded",
    "model_not_found",
    "content_policy_violation",
    "invalid_prompt",
];

pub const USAGE_LIMIT_CODE: &str = "subscription_sharing_usage_limit_exceeded";

/// The default session directory when `DRAKON_SESSION` is unset.
pub fn default_session() -> PathBuf {
    match std::env::var("DRAKON_SESSION") {
        Ok(v) if !v.trim().is_empty() => PathBuf::from(v),
        _ => PathBuf::from("/drakon"),
    }
}

/// The session settings with their defaults and documentation.
pub fn default_config() -> Map<String, Value> {
    let mut cfg = Map::new();
    cfg.insert("model".into(), json!("gpt-6-astra"));
    cfg.insert("api_base".into(), json!("https://api.openai.com/v1"));
    cfg.insert("provider".into(), json!("openai-responses"));
    cfg.insert("api_key_env".into(), json!("OPENAI_API_KEY"));
    cfg.insert("auth".into(), json!("auto"));
    cfg.insert("stream".into(), json!(true));
    cfg.insert("prompt_cache_key".into(), json!(true));
    cfg.insert("reasoning_effort".into(), json!("high"));
    cfg.insert("reasoning_summary".into(), Value::Null);
    cfg.insert("service_tier".into(), Value::Null);
    cfg.insert("progress_updates".into(), json!(false));
    cfg.insert("max_output_tokens".into(), Value::Null);
    cfg.insert("parallel_tool_calls".into(), json!(true));
    cfg.insert("keep_reasoning_items".into(), json!(true));
    cfg.insert("compaction".into(), Value::Object(compaction::defaults()));
    cfg.insert("workdir".into(), json!("/app"));
    cfg.insert("bash_timeout_s".into(), json!(120));
    cfg.insert("cache_keepalive_s".into(), json!(240));
    cfg.insert("cache_keepalive_max".into(), Value::Null);
    cfg.insert("tool_output_max_chars".into(), json!(40000));
    cfg.insert("image_max_bytes".into(), json!(4000000));
    cfg.insert("status_line".into(), json!(true));
    cfg.insert("max_turns".into(), json!(1000));
    cfg.insert("context_window".into(), Value::Null);
    cfg.insert("price".into(), Value::Null);
    cfg.insert("shell_environment_policy".into(), Value::Null);
    cfg.insert("send_reasoning".into(), json!("auto"));
    cfg.insert("request_extra".into(), Value::Null);
    cfg.insert("accounts".into(), Value::Null);
    cfg.insert("retry_budget_s".into(), Value::Null);
    cfg.insert("request_max_retries".into(), json!(4));
    cfg.insert("stream_max_retries".into(), json!(5));
    cfg.insert("unbounded_connection_retries".into(), json!(true));
    cfg.insert("stream_idle_timeout_ms".into(), json!(300000));
    cfg.insert("_doc".into(), config_doc());
    cfg
}

fn config_doc() -> Value {
    json!({
        "model": "logical model name sent to the API (the proxy at api_base maps it to deployments)",
        "api_base": "OpenAI-compatible Responses API base URL including the version; POST {api_base}/responses",
        "provider": "openai-responses | anthropic | openai-chat: the API, and the native format of transcript.json",
        "api_key_env": "environment variable holding the API key; unset = no key (e.g. behind a proxy)",
        "auth": "auto | chatgpt | api_key | google | none: auto uses the ChatGPT sign-in (`drakon login`) when there is one, otherwise the API key from api_key_env, otherwise no Authorization header; google sends an access token from the Google Cloud sign-in (Vertex AI)",
        "stream": "stream responses as server-sent events; always on with a ChatGPT sign-in, which requires it",
        "prompt_cache_key": "send the session ID as prompt_cache_key and as the session_id header, so the provider routes every turn of the session to the same prompt cache",
        "reasoning_effort": "low | medium | high: reasoning effort of every model call",
        "reasoning_summary": "auto | concise | detailed: ask for reasoning summaries to show the person; null = none",
        "service_tier": "openai-responses: processing tier sent unchanged, e.g. priority; null = omit the field",
        "progress_updates": "progress instructions and bounded silence reminders; interactive sessions default to true",
        "max_output_tokens": "cap on output tokens per model call; null = no cap",
        "parallel_tool_calls": "whether the model may emit several tool calls in one turn (they run in order)",
        "keep_reasoning_items": "keep encrypted reasoning items in the transcript (continuity of reasoning across turns)",
        "workdir": "cwd of bash and the base for relative paths",
        "bash_timeout_s": "default seconds before a bash command is killed (bash may pass timeout_s per call)",
        "cache_keepalive_s": "anthropic: while a command runs, refresh the prompt cache this many seconds after the last request began, so that a wait longer than the cache's five-minute lifetime does not make the next call write the whole context again; null or 0 = never",
        "cache_keepalive_max": "most refreshes during one command; null = 11, beyond which the refreshes read more than writing the context again would",
        "tool_output_max_chars": "a tool result longer than this is truncated in the middle in the transcript; the full text is saved under log/outputs/",
        "image_max_bytes": "largest image file attached from the person's message (pasted, dropped or named)",
        "status_line": "append a one-line status (turn, context size, tokens, elapsed) after every turn",
        "max_turns": "maximum loop iterations per run or user message; null = unlimited",
        "context_window": "the model's context window in tokens, shown to you in the status line; null = not shown",
        "price": "what the model costs in USD per million tokens (input, output, cache_read, cache_write; `long` holds the rates above a context size, `modes` those of a tier), for the cost in the status line; null = not shown",
        "shell_environment_policy": "Subprocess env filter: inherit (all|core|none), ignore_default_excludes, exclude, include_only, set",
        "send_reasoning": "openai-chat: auto | true | false: send earlier reasoning back where the model expects it",
        "request_extra": "openai-chat: extra request fields for the service, e.g. {\"reasoning\": {\"effort\": \"high\"}}",
        "retry_budget_s": "optional cap on accumulated retry waits per model call, excluding request time; null = use retry counts and keep waiting for a lost network",
        "request_max_retries": "HTTP request retries (0-100, default 4)",
        "stream_max_retries": "stream reconnection retries (0-100, default 5)",
        "unbounded_connection_retries": "keep waiting for failed remote connections until cancelled",
        "stream_idle_timeout_ms": "milliseconds without response data before reconnecting (default 300000)",
        "accounts": "gateway prefix -> one account behind it, e.g. {\"gw-\": \"team-a\"}: gw-gpt-6-astra is requested as gw/gpt-6-astra@team-a (LiteLLM deployment names); null = the gateway picks",
    })
}

// ---- the tool ---------------------------------------------------------------------------------------------------- //

/// What Anthropic charges for a cache write that is kept for an hour, as a multiple of the input price. The catalog only
/// has the rate for five minutes.
const HOUR_CACHE_WRITE: f64 = 2.0;

/// The price that applies to this session's requests: that of a mode, such as a priority tier, when the settings select
/// one, else the normal price. None for a tier without a known price.
fn price_for_request(cfg: &Map<String, Value>) -> Option<&Value> {
    let price = cfg.get("price").filter(|price| price.is_object())?;
    let extra = |key: &str| cfg.get("request_extra").and_then(|extra| extra.get(key));
    let tier = extra("service_tier")
        .or_else(|| cfg.get("service_tier"))
        .filter(|tier| !tier.is_null());
    let asked = |(key, value): (&String, &Value)| match key.as_str() {
        "service_tier" => tier == Some(value),
        _ => extra(key) == Some(value),
    };
    let modes = price.get("modes").and_then(Value::as_array).into_iter().flatten();
    let mode = modes
        .into_iter()
        .find(|mode| mode["when"].as_object().is_some_and(|when| when.iter().all(asked)));
    match tier.and_then(Value::as_str) {
        _ if mode.is_some() => mode,
        None | Some("auto" | "default") => Some(price),
        Some(_) => None,
    }
}

/// The cost of one call in USD. None when the price is unknown or the reply did not report its token counts.
pub fn call_cost(cfg: &Map<String, Value>, usage: &Value) -> Option<f64> {
    let price = price_for_request(cfg)?;
    let count = |of: &Value, pointer: &str| of.pointer(pointer).and_then(Value::as_i64).unwrap_or(0);
    let input = Some(count(usage, "/input_tokens")).filter(|n| *n > 0)?;
    let details = &usage["input_tokens_details"];
    let (cached, written) = (count(details, "/cached_tokens"), count(details, "/cache_write_tokens"));
    let rates = price
        .get("long")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|long| long["above"].as_i64().is_some_and(|above| input > above))
        .max_by_key(|long| long["above"].as_i64())
        .unwrap_or(price);
    let rate = |key: &str| rates.get(key).and_then(Value::as_f64);
    let full = rate("input")?;
    let hour = count(details, "/cache_write_1h_tokens").min(written);
    let cost = (input - cached - written).max(0) as f64 * full
        + cached as f64 * rate("cache_read").unwrap_or(full)
        + (written - hour) as f64 * rate("cache_write").unwrap_or(full)
        + hour as f64 * full * HOUR_CACHE_WRITE
        + count(usage, "/output_tokens") as f64 * rate("output")?;
    Some(cost / 1e6)
}

/// Add the cost of a call to the session's total. The total becomes null at the first call with an unknown cost, because
/// a partial sum would look like the full one.
fn add_cost(meta: &mut Map<String, Value>, cost: Option<f64>) {
    let first = meta.get("model_calls").and_then(Value::as_i64).unwrap_or(0) == 0;
    let before = match meta.get("spent_usd") {
        None if first => Some(0.0),
        spent => spent.and_then(Value::as_f64),
    };
    let spent = before.zip(cost).map(|(before, cost)| before + cost);
    meta.insert("spent_usd".into(), spent.map(Value::from).unwrap_or(Value::Null));
}

/// The one tool, bash, as the model sees it. Its description names the account commands run as.
pub fn tool_specs(user: &str) -> Vec<Value> {
    tool_specs_with(user, true)
}

/// The tool specs for a session; headless runs omit the bash `description` argument.
pub fn tool_specs_with(user: &str, interactive: bool) -> Vec<Value> {
    let mut spec = vec![json!({
        "type": "function",
        "name": "bash",
        "description": format!(
            "Run a bash command (bash -lc) as {user} in the workdir from config.json. Returns combined stdout+stderr and the \
    exit code; the process group is killed after timeout_s seconds (default from config.json). For a job that should keep \
    running, start it detached and log to a file: nohup CMD > LOG 2>&1 &  then read LOG later."
        ),
        "parameters": {
            "type": "object",
            "properties": {
                "command": {"type": "string"},
                "timeout_s": {"type": "integer", "description": "seconds before the command is killed"}
            },
            "required": ["command"],
            "additionalProperties": false
        }
    })];
    if interactive {
        let params = &mut spec[0]["parameters"];
        params["properties"]["description"] = json!({
            "type": "string",
            "description": "Required: a clear, concise description of what this command does, in active voice and in \
        the person's language. Never use words like 'complex' or 'risk'; just describe what it does. Use plain words, not \
        internal reasoning. Do not echo the command's text, flags or file paths: the person often reads this description \
        without seeing the command. For simple commands (git, npm, standard CLI tools), keep it brief (about 5–10 English \
        words, or similarly concise in the person's language): ls → 'List files in current directory'; git status → 'Show \
        working tree status'; npm install → 'Install package dependencies'. For commands harder to parse at a glance (pipes, \
        obscure flags, etc.), add enough context to clarify what they do: find . -name '*.tmp' -delete → 'Find and delete \
        temporary files recursively'; git reset --hard origin/main → 'Discard all local changes and match remote main'; \
        curl -s url | jq '.data[]' → 'Fetch JSON from URL and extract data array elements'."
        });
        params["required"] = json!(["command", "description"]);
    }
    spec
}

/// Required arguments of each tool.
pub fn required_args(name: &str) -> &'static [&'static str] {
    match name {
        "bash" => &["command"],
        _ => &[],
    }
}

/// Why a tool call cannot run as given, or None. Streamed tool inputs can arrive truncated or mistyped.
pub fn invalid_arguments(name: Option<&str>, args: &Value) -> Option<String> {
    let name = name.unwrap_or("tool");
    let Some(obj) = args.as_object() else {
        return Some(format!("{name}: arguments must be a JSON object; nothing was run"));
    };
    let missing: Vec<&str> = required_args(name)
        .iter()
        .copied()
        .filter(|k| !obj.get(*k).map(Value::is_string).unwrap_or(false))
        .collect();
    if !missing.is_empty() {
        let text = json_text_short(args, 500);
        return Some(format!(
            "{name}: missing or invalid argument(s) {}; nothing was run. Received: {text}",
            missing.join(", ")
        ));
    }
    if name == "bash" {
        if let Some(t) = obj.get("timeout_s").filter(|t| !t.is_null()) {
            if !(t.is_number() || t.as_str().map(|s| s.trim().parse::<u64>().is_ok()).unwrap_or(false)) {
                return Some("bash: timeout_s must be a number of seconds; nothing was run".to_string());
            }
        }
    }
    None
}

/// `json.dumps(value)[:limit]`, as the runtime shows a received argument object.
fn json_text_short(value: &Value, limit: usize) -> String {
    let text = crate::support::python_json(value, false, true, true);
    text.chars().take(limit).collect()
}

// ---- text helpers ------------------------------------------------------------------------------------------------- //

pub const IMAGE_TOKENS_EST: i64 = 1500;
const IMAGE_TYPES: &[&str] = &["input_image", "image", "image_url"];
const TEXT_TYPES: [Option<&str>; 4] = [None, Some("text"), Some("input_text"), Some("output_text")];
/// Text a model may add beside the images it views ("[screenshot of ...]").
const VIEW_LABEL_CHARS: usize = 400;

/// (JSON characters without image data, number of images) of transcript items. An image is hundreds of KB of base64
/// but only a thousand or two tokens, so a context estimate scaled by bytes must leave images out.
pub fn text_size(value: &Value) -> (i64, i64) {
    use serde::ser::{Serialize, SerializeMap, SerializeSeq, Serializer};

    struct CharCountWriter(usize);

    impl std::io::Write for CharCountWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 += buf.iter().filter(|&&b| (b & 0xC0) != 0x80).count();
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    struct Stripped<'a>(&'a Value, &'a std::cell::Cell<i64>);

    impl Serialize for Stripped<'_> {
        fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
            match self.0 {
                Value::Object(obj) => {
                    if let Some(kind) = obj.get("type").and_then(Value::as_str) {
                        if matches!(kind, "input_image" | "image" | "image_url") {
                            self.1.set(self.1.get() + 1);
                            let mut map = serializer.serialize_map(Some(1))?;
                            map.serialize_entry("type", kind)?;
                            return map.end();
                        }
                    }
                    let mut map = serializer.serialize_map(Some(obj.len()))?;
                    for (k, v) in obj {
                        map.serialize_entry(k, &Stripped(v, self.1))?;
                    }
                    map.end()
                }
                Value::Array(items) => {
                    let mut seq = serializer.serialize_seq(Some(items.len()))?;
                    for item in items {
                        seq.serialize_element(&Stripped(item, self.1))?;
                    }
                    seq.end()
                }
                other => other.serialize(serializer),
            }
        }
    }

    let images = std::cell::Cell::new(0i64);
    let mut counter = CharCountWriter(0);
    let _ = serde_json::to_writer(&mut counter, &Stripped(value, &images));
    (counter.0 as i64, images.get())
}

/// The context after an edit, from the context before it (*t0* tokens): text scaled by its size, images counted.
/// Returns (estimate, images before, images after).
pub fn estimate_tokens(t0: i64, before: &Value, after: &Value) -> (Option<i64>, i64, i64) {
    let (b, bi) = text_size(before);
    let (a, ai) = text_size(after);
    if t0 == 0 || b == 0 {
        return (None, bi, ai);
    }
    let text = (t0 - bi * IMAGE_TOKENS_EST).max(0);
    let scaled = (text as f64 * a as f64 / b as f64).round() as i64;
    (Some(scaled + ai * IMAGE_TOKENS_EST), bi, ai)
}

/// An image part's data (a data: URL, base64, or a URL), whichever of the three formats it is in.
pub fn image_payload(part: &Value) -> String {
    match part.get("type").and_then(Value::as_str) {
        Some("image") => {
            let src = part.get("source").cloned().unwrap_or(json!({}));
            src.get("data")
                .and_then(Value::as_str)
                .or_else(|| src.get("url").and_then(Value::as_str))
                .unwrap_or_default()
                .to_string()
        }
        _ => {
            let url = part.get("image_url").cloned().unwrap_or(Value::Null);
            match url {
                Value::Object(obj) => obj.get("url").and_then(Value::as_str).unwrap_or_default().to_string(),
                Value::String(s) => s,
                _ => String::new(),
            }
        }
    }
}

/// `{"kb": size, "w": width, "h": height}` of a base64 image (width and height when the header gives them).
pub fn image_size(payload: &str) -> Map<String, Value> {
    use base64::Engine;
    let b64 = match payload.strip_prefix("data:") {
        Some(rest) => rest.split_once("base64,").map(|(_, d)| d).unwrap_or(rest),
        None => payload,
    };
    let mut out = Map::new();
    out.insert("kb".into(), json!(b64.len() * 3 / 4 / 1024));
    let mut cut = b64.len().min(87_384);
    while cut > 0 && !b64.is_char_boundary(cut) {
        cut -= 1;
    }
    let head = &b64[..cut];
    let padded = format!("{head}{}", "=".repeat((4 - head.len() % 4) % 4));
    let Ok(head) = base64::engine::general_purpose::STANDARD.decode(padded) else {
        return out;
    };
    if head.starts_with(b"\x89PNG\r\n\x1a\n") && head.len() >= 24 {
        out.insert(
            "w".into(),
            json!(u32::from_be_bytes([head[16], head[17], head[18], head[19]])),
        );
        out.insert(
            "h".into(),
            json!(u32::from_be_bytes([head[20], head[21], head[22], head[23]])),
        );
    } else if (head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a")) && head.len() >= 10 {
        out.insert("w".into(), json!(u16::from_le_bytes([head[6], head[7]])));
        out.insert("h".into(), json!(u16::from_le_bytes([head[8], head[9]])));
    } else if head.starts_with(b"\xff\xd8\xff") {
        let mut i = 2;
        while i + 9 < head.len() && head[i] == 0xFF {
            let marker = head[i + 1];
            let length = u16::from_be_bytes([head[i + 2], head[i + 3]]) as usize;
            if (0xC0..=0xCF).contains(&marker) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
                out.insert("h".into(), json!(u16::from_be_bytes([head[i + 5], head[i + 6]])));
                out.insert("w".into(), json!(u16::from_be_bytes([head[i + 7], head[i + 8]])));
                break;
            }
            i += 2 + length;
        }
    }
    out
}

/// A transcript flattened for comparing two versions of it.
fn edit_tokens(value: &Value, out: &mut Vec<(char, String)>) {
    match value {
        Value::String(s) => out.push(('t', s.clone())),
        Value::Array(items) => {
            for item in items {
                edit_tokens(item, out);
            }
        }
        Value::Object(obj) => {
            let kind = obj.get("type").and_then(Value::as_str);
            if kind.map(|k| IMAGE_TYPES.contains(&k)).unwrap_or(false) {
                out.push(('i', image_payload(value)));
            } else if TEXT_TYPES.contains(&kind)
                && obj.get("text").map(Value::is_string).unwrap_or(false)
                && !obj.contains_key("content")
            {
                out.push(('t', obj.get("text").and_then(Value::as_str).unwrap_or("").to_string()));
            } else {
                let own: Map<String, Value> = obj
                    .iter()
                    .filter(|(k, _)| *k != "content")
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                let role = own.get("role").and_then(Value::as_str);
                let tag = if role == Some("user")
                    && matches!(own.get("type").and_then(Value::as_str), None | Some("message"))
                {
                    'u'
                } else {
                    'o'
                };
                out.push((tag, crate::support::json_text(&Value::Object(own))));
                if let Some(content) = obj.get("content") {
                    edit_tokens(content, out);
                }
            }
        }
        Value::Null => {}
        other => out.push(('o', other.to_string())),
    }
}

/// When an edit only puts images into the transcript, the way the prompt tells the model to view one, the new
/// images' sizes; None when it changed anything else.
///
/// Short labels beside the images, a user message holding them, and images taken out at the same time (swapping a
/// screenshot for a newer one) still count as viewing.
pub fn viewed_images(before: &Value, after: &Value) -> Option<Vec<Map<String, Value>>> {
    let mut a: Vec<(char, String)> = Vec::new();
    let mut b: Vec<(char, String)> = Vec::new();
    edit_tokens(before, &mut a);
    edit_tokens(after, &mut b);
    let had: BTreeSet<String> = a.iter().filter(|(t, _)| *t == 'i').map(|(_, d)| d.clone()).collect();
    let added: Vec<String> = b
        .iter()
        .filter(|(t, d)| *t == 'i' && !had.contains(d))
        .map(|(_, d)| d.clone())
        .collect();
    if added.is_empty() {
        return None;
    }
    let a: Vec<&(char, String)> = a.iter().filter(|(t, _)| *t != 'i').collect();
    let b: Vec<&(char, String)> = b.iter().filter(|(t, _)| *t != 'i').collect();
    let mut i = 0;
    let mut label = 0;
    for token in &b {
        if i < a.len() && token == &a[i] {
            i += 1;
        } else if token.0 == 't' {
            label += token.1.chars().count();
        } else if token.0 != 'u' {
            return None;
        }
    }
    if i < a.len() || label > VIEW_LABEL_CHARS {
        return None;
    }
    Some(added.iter().map(|d| image_size(d)).collect())
}

/// Middle-truncate *text* to *limit* characters, naming where the full output is.
pub fn truncate_middle(text: &str, limit: usize, full_path: Option<&str>) -> String {
    truncate_counted(text, text.chars().count(), limit, full_path)
}

fn truncate_counted(text: &str, count: usize, limit: usize, full_path: Option<&str>) -> String {
    if limit == 0 || count <= limit {
        return text.to_string();
    }
    // Only locate the two cuts; collecting the whole output as chars can dwarf the log itself.
    let head = limit / 2;
    let tail = limit - head;
    let start = text.char_indices().nth(head).unwrap().0;
    let end = text.char_indices().rev().nth(tail - 1).unwrap().0;
    let removed = count - limit;
    let where_ = full_path.map(|p| format!("; full output: {p}")).unwrap_or_default();
    format!(
        "{}\n…[{removed} chars truncated{where_}]…\n{}",
        &text[..start],
        &text[end..]
    )
}

// ---- the agent --------------------------------------------------------------------------------------------------- //

#[derive(serde::Serialize)]
struct Transcript<'a> {
    items: &'a [Value],
}

/// What a turn ended with: a status and a summary or the model's reply.
pub type TurnOutcome = (String, String);

/// An observer of the runtime's events: the display.
pub type Observer = Arc<dyn Fn(RuntimeEvent) + Send + Sync>;
/// A listener that sees every streamed event: (event kind, data).
pub type StreamListener = Box<dyn Fn(&str, &Value) + Send + Sync>;
/// How the interface cuts a running network call.
pub type AbortHandle = Arc<Mutex<Option<Box<dyn Fn() + Send>>>>;
/// The message inbox: each message paired with its image parts.
pub type Inbox = Arc<Mutex<Vec<(String, Vec<Value>)>>>;

/// A cloneable handle on an agent's message inbox, safe to keep on another thread (the controller)
/// while the agent is busy in a turn. It mirrors `Agent::queue_message`/`unqueue`.
#[derive(Clone)]
pub struct InboxHandle {
    inbox: Inbox,
}

impl InboxHandle {
    /// Keep a whole message for the next call.
    pub fn queue_message(&self, text: &str, images: Option<Vec<Value>>) {
        let mut inbox = self.inbox.lock().unwrap_or_else(|e| e.into_inner());
        inbox.push((text.to_string(), images.unwrap_or_default()));
    }

    /// Whether any queued message carries image parts.
    pub fn has_images(&self) -> bool {
        let inbox = self.inbox.lock().unwrap_or_else(|e| e.into_inner());
        inbox.iter().any(|(_, parts)| !parts.is_empty())
    }

    /// Take back the latest matching message.
    pub fn unqueue(&self, text: &str) -> bool {
        let mut inbox = self.inbox.lock().unwrap_or_else(|e| e.into_inner());
        let found = inbox.iter().rposition(|(queued, _)| queued == text);
        found.map(|i| inbox.remove(i)).is_some()
    }

    /// Take queued messages with their image parts, in delivery order.
    pub fn take(&self, limit: Option<usize>) -> Vec<(String, Vec<Value>)> {
        let mut inbox = self.inbox.lock().unwrap_or_else(|e| e.into_inner());
        match limit {
            Some(n) => {
                let n = n.min(inbox.len());
                inbox.drain(..n).collect()
            }
            None => inbox.drain(..).collect(),
        }
    }

    /// Take every queued message.
    pub fn drain(&self) -> Vec<(String, Vec<Value>)> {
        self.take(None)
    }

    /// A copy of the queued messages, leaving them queued.
    pub fn snapshot(&self) -> Vec<(String, Vec<Value>)> {
        self.inbox.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn is_empty(&self) -> bool {
        self.inbox.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
    }
}

/// A lightweight mirror of an agent's config, metadata and transcript for readers running while the
/// turn worker holds `&mut Agent` (the web/ACP controller's `state()` and `context()`).
#[derive(Clone, Default)]
pub struct LiveSnapshot {
    inner: Arc<Mutex<LiveSnapshotState>>,
}

#[derive(Clone, Default)]
struct LiveSnapshotState {
    cfg: Map<String, Value>,
    meta: Map<String, Value>,
    items: Arc<Vec<Value>>,
}

/// Lock a mutex, recovering the inner value if a previous holder panicked.
fn lock_unpoison<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Upper bound on a server-supplied `Retry-After` wait (seconds).
const MAX_RETRY_AFTER_S: f64 = 300.0;

fn clamp_retry_after(seconds: f64) -> f64 {
    if !seconds.is_finite() || seconds <= 0.0 {
        0.0
    } else {
        seconds.min(MAX_RETRY_AFTER_S)
    }
}

impl LiveSnapshot {
    pub fn new() -> Self {
        Self::default()
    }

    fn update(&self, cfg: Option<&Map<String, Value>>, meta: Option<&Map<String, Value>>, items: Option<&[Value]>) {
        if Arc::strong_count(&self.inner) <= 1 {
            return;
        }
        self.update_force(cfg, meta, items);
    }

    fn update_force(
        &self,
        cfg: Option<&Map<String, Value>>,
        meta: Option<&Map<String, Value>>,
        items: Option<&[Value]>,
    ) {
        let cfg = cfg.cloned();
        let meta = meta.cloned();
        let items = items.map(|s| Arc::new(s.to_vec()));
        let mut state = lock_unpoison(&self.inner);
        if let Some(cfg) = cfg {
            state.cfg = cfg;
        }
        if let Some(meta) = meta {
            state.meta = meta;
        }
        if let Some(items) = items {
            state.items = items;
        }
    }

    pub fn cfg(&self) -> Map<String, Value> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).cfg.clone()
    }

    pub fn meta(&self) -> Map<String, Value> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).meta.clone()
    }

    pub fn items_len(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).items.len()
    }

    pub fn items(&self) -> Vec<Value> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .items
            .as_ref()
            .clone()
    }

    pub fn brief(&self) -> (Map<String, Value>, Map<String, Value>, usize) {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        (state.cfg.clone(), state.meta.clone(), state.items.len())
    }
}

/// A hook before a bash command; a returned text blocks it.
pub type PreBashHook = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;
/// A hook after a bash command: (command, exit code, seconds).
pub type PostBashHook = Arc<dyn Fn(&str, i32, f64) + Send + Sync>;

/// A model call that failed for good. Status 0 means no answer at all (the connection, not the service).
#[derive(Debug, Clone)]
pub struct ModelError {
    pub status: u16,
    pub body: String,
    pub code: Option<String>,
    pub retried_s: f64,
}

impl ModelError {
    pub fn new(status: u16, body: impl Into<String>) -> Self {
        let body = body.into();
        let code = auth::error_code(&body);
        Self {
            status,
            body,
            code,
            retried_s: 0.0,
        }
    }

    /// Whether the API's rejection points at the edited transcript rather than tools or settings.
    pub fn rejects_transcript_edit(&self) -> bool {
        if self.status == 400 {
            return true;
        }
        if self.status == 422 {
            // Only content-schema diagnostics identify the edited history, not tool definitions or model settings.
            let message = error_detail(&self.body);
            // No lookahead in Rust's regex: the separator after the path is matched and ignored.
            static PATH_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
            static KIND_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
            let path_re = PATH_RE.get_or_init(|| {
                regex::Regex::new(r"(?i)\b(?:messages|input)(?:\[\d+\]|\.\d+)(?:\.content)?(?:\s|:|$)")
                    .expect("valid regex")
            });
            let kind_re = KIND_RE.get_or_init(|| {
                regex::Regex::new(r"(?i)\b(?:missing field|invalid type|unknown variant|unknown field)\b")
                    .expect("valid regex")
            });
            return path_re.is_match(&message) && kind_re.is_match(&message);
        }
        // A gateway can accept the HTTP request and reject its tool history inside the stream.
        if self.status != 200 || !matches!(self.code.as_deref(), Some("validation_error" | "invalid_request_error")) {
            return false;
        }
        let message = error_detail(&self.body).to_lowercase();
        message.contains("no tool call found for function call output") || unpaired().is_match(&message)
    }
}

impl std::fmt::Display for ModelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let body: String = self.body.chars().take(2000).collect();
        if self.status == 0 {
            write!(f, "{body}")
        } else {
            write!(f, "HTTP {}: {body}", self.status)
        }
    }
}

impl std::error::Error for ModelError {}

impl RuntimeError {
    /// Wrap a model call's final failure as the runtime's model error.
    pub fn from_model(err: ModelError) -> Self {
        Self::Model {
            status: Some(err.status),
            code: err.code.clone(),
            message: err.body.clone(),
            retryable: !matches!(err.status, 401 | 402 | 403 | 404 | 413 | 422)
                && !err
                    .code
                    .as_deref()
                    .map(|c| NON_RETRYABLE_CODES.contains(&c))
                    .unwrap_or(false),
            retried_s: err.retried_s,
        }
    }
}

fn unpaired() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(
            r"(?i)`tool_use` ids were found without `tool_result` blocks|No tool output found for function call|must be followed by tool messages responding to each|number of function response parts|not the same number of function calls and responses",
        )
        .expect("valid regex")
    })
}

/// The message inside a service's error body, cut short.
pub fn error_detail(body: &str) -> String {
    let text = body.trim();
    let data: Option<Value> = serde_json::from_str(text).ok();
    let data = match data {
        Some(Value::Array(items)) if !items.is_empty() => Some(items[0].clone()),
        other => other,
    };
    if let Some(Value::Object(obj)) = data {
        let inner = obj.get("error").cloned().unwrap_or(Value::Object(obj.clone()));
        match inner {
            Value::String(message) => return innermost(&message),
            Value::Object(inner) => {
                for key in ["message", "detail", "error_description"] {
                    if let Some(Value::String(message)) = inner.get(key) {
                        if !message.trim().is_empty() {
                            return innermost(message);
                        }
                    }
                }
            }
            _ => {}
        }
        if let Some(Value::String(detail)) = obj.get("detail") {
            return innermost(detail);
        }
    }
    static TITLE_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static TAG_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static WS_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    if let Some(caps) = TITLE_RE
        .get_or_init(|| regex::Regex::new(r"(?is)<title>(.*?)</title>").expect("valid regex"))
        .captures(text)
    {
        return caps[1].trim().chars().take(200).collect();
    }
    let stripped = TAG_RE
        .get_or_init(|| regex::Regex::new(r"<[^>]+>").expect("valid regex"))
        .replace_all(text, " ")
        .into_owned();
    let collapsed = WS_RE
        .get_or_init(|| regex::Regex::new(r"\s+").expect("valid regex"))
        .replace_all(&stripped, " ")
        .trim()
        .to_string();
    if collapsed.is_empty() {
        "no details".to_string()
    } else {
        collapsed.chars().take(400).collect()
    }
}

/// A gateway (LiteLLM, say) puts the service's whole error body inside its own message; the service's message is the
/// one that says what is wrong.
fn innermost(message: &str) -> String {
    if let Some(start) = message.find('{') {
        if let Ok(inner) = serde_json::from_str::<Value>(&message[start..]) {
            if inner.is_object() || inner.is_array() {
                let deeper = error_detail(&crate::support::json_text(&inner));
                if deeper != "no details" && !deeper.starts_with('{') {
                    return deeper;
                }
            }
        }
    }
    static WS_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let collapsed = WS_RE
        .get_or_init(|| regex::Regex::new(r"\s+").expect("valid regex"))
        .replace_all(message, " ")
        .trim()
        .to_string();
    collapsed.chars().take(400).collect()
}

/// Some gateways report image validation as an HTTP 200 stream with an unknown error code.
pub fn image_input_error(body: &str) -> bool {
    // A generic processing failure can also be transient. Only treat an explicit input rejection as permanent.
    static EXPLICIT_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    if auth::error_code(body).as_deref() == Some("invalid_request_error")
        && EXPLICIT_RE
            .get_or_init(|| regex::Regex::new(r"(?i)\Acould not process (?:the )?image[.!]?\z").expect("valid regex"))
            .is_match(&error_detail(body))
    {
        return true;
    }
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(
            r"(?i)input_image image_url normalization error|\binvalid_image(?:_[a-z]+)?\b|\binvalid image\b|\bimage data\b.*\b(?:invalid|valid image|decode)\b",
        )
        .expect("valid regex")
    })
    .is_match(body)
}

/// What went wrong with a connection, in words rather than an exception's repr.
pub fn connection_problem(err: &ProviderError) -> String {
    match err {
        ProviderError::Interrupted(_) => "the connection was cut before the reply was finished".into(),
        ProviderError::Stalled(stalled) => format!("the service did not answer in time ({stalled})"),
        ProviderError::Network(detail) => {
            let lower = detail.to_lowercase();
            if lower.contains("connection refused") {
                "the connection was refused (is the service running at that address?)".into()
            } else if lower.contains("dns") || lower.contains("name or service not known") {
                "the service's address could not be found (DNS); check the network or api_base".into()
            } else if lower.contains("timed out") || lower.contains("timeout") {
                "the service did not answer in time".into()
            } else {
                format!("could not reach the service: {detail}")
            }
        }
        ProviderError::Status(status) => format!("HTTP {}", status.status),
        ProviderError::Failure(failure) => failure.to_string(),
        ProviderError::Cancelled => "cancelled".into(),
        ProviderError::Other(detail) => detail.clone(),
    }
}

/// A connection refused by an address on this machine: nothing listens there.
pub fn refused_here(err: &ProviderError, api_base: Option<&str>) -> bool {
    let ProviderError::Network(detail) = err else {
        return false;
    };
    let lower = detail.to_lowercase();
    let refused = lower.contains("connection refused")
        || lower.contains("errno 61")
        || lower.contains("errno 111")
        || lower.contains("os error 111");
    let host = api_base
        .and_then(|base| url::Url::parse(base).ok())
        .and_then(|u| u.host_str().map(str::to_lowercase))
        .unwrap_or_default();
    refused && (matches!(host.as_str(), "localhost" | "::1" | "0.0.0.0") || host.starts_with("127."))
}

/// Attempts at an address on this machine that refuses, before the turn says so.
pub const LOCAL_REFUSED_TRIES: u32 = 3;

/// `RETRY_DELAY_S` doubled per attempt, with jitter.
pub fn retry_delay(attempt: u32) -> f64 {
    use rand::Rng;
    RETRY_DELAY_S * 2f64.powi(attempt.min(32) as i32) * rand::rng().random_range(0.9..1.1)
}

/// Whether a transport error means the connection failed (rather than the service answering badly).
pub fn connection_failure(err: &ProviderError) -> bool {
    let ProviderError::Network(detail) = err else {
        return false;
    };
    let lower = detail.to_lowercase();
    [
        "connection refused",
        "connection reset",
        "broken pipe",
        "network is unreachable",
        "no route to host",
        "failed to lookup address",
        "dns error",
        "connection closed",
        "eof",
        "os error 101",
        "os error 113",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Whether an error is a network error at all (worth retrying until the budget runs out).
pub fn network_error(err: &ProviderError) -> bool {
    connection_failure(err)
        || matches!(
            err,
            ProviderError::Network(_) | ProviderError::Interrupted(_) | ProviderError::Stalled(_)
        )
}

/// One session: its files, transcript, settings and the loop over them.
pub struct Agent {
    /// The session directory.
    pub h: PathBuf,
    pub log_dir: PathBuf,
    pub state_dir: PathBuf,
    pub out_dir: PathBuf,
    /// The settings in effect (config.json merged over the defaults).
    pub cfg: Map<String, Value>,
    /// The system prompt with the session's paths filled in.
    pub prompt: String,
    /// The transcript items sent to the model, in the provider's native format.
    pub items: Vec<Value>,
    pub transcript_sha: String,
    /// Number of items in the transcript.json last written.
    pub saved_len: usize,
    /// Its size in bytes.
    pub saved_bytes: usize,
    /// An edited transcript has not yet been accepted by the API.
    pub edited_pending: bool,
    /// The estimated context after an edit, until a request reports usage.
    pub context_est: Option<i64>,
    /// Harness notes queued for the next turn.
    pub notes: Vec<String>,
    /// `start()` has read the session's transcript and metadata.
    pub state_loaded: bool,
    pub meta: Map<String, Value>,
    /// A listener that sees every streamed event.
    pub stream_listener: Option<StreamListener>,

    cancel: Arc<AtomicBool>,
    /// The running bash command, so `cancel()` can kill it.
    proc: Arc<Mutex<Option<u32>>>,
    /// The shell for the next command, reading the login files while the model thinks. Only during a turn.
    next_shell: Option<ReadyShell>,
    abort: AbortHandle,
    /// An event set once the files' snapshot is taken (see the interface).
    pub tools_gate: Option<Arc<(Mutex<bool>, Condvar)>>,
    inbox: Inbox,
    /// Live mirrors of config, meta and items for readers when `&mut Agent` is held by a turn.
    live: LiveSnapshot,
    /// What each call sent and got back; out of the model's view.
    pub trace: Trace,
    /// The request being sent in this attempt (trace number), shared with the provider's `&self` hooks.
    req: Arc<Mutex<Option<u64>>>,
    /// The reasoning summary part being streamed.
    summary: Arc<Mutex<String>>,
    /// Summaries of failed attempts, journaled when the call ends.
    pending: Arc<Mutex<Vec<String>>>,
    /// Trace writes made through `&self` (from `sending`/`on_stream`), applied by the call's owner in order.
    queued_trace: Arc<Mutex<Vec<QueuedTrace>>>,
    compacting: bool,
    /// Set while a compaction summary is being requested.
    summary_request: bool,
    /// The items of the summary request, which replace the transcript for that call only.
    summary_items: Vec<Value>,
    /// Message counts of the last requests (Claude cache points).
    pub request_ends: Vec<usize>,
    /// Exact cached prefix, only while running tools.
    /// The exact request of the last cacheable call (see `set_last_wire`).
    pub last_wire: Option<Value>,
    /// The same request, shared so a provider holding `&self` can forget it.
    last_wire_slot: Arc<Mutex<Option<Value>>>,
    cache_t0: Instant,
    cache_t0_slot: Arc<Mutex<Instant>>,
    last_cache_tokens: std::sync::atomic::AtomicI64,
    keepalive_off: bool,
    /// A display: model calls, tools, edits, logs.
    pub observer: Option<Observer>,
    /// Called before a bash command; a returned text blocks it.
    pub pre_bash_hook: Option<PreBashHook>,
    /// Called after a bash command with (command, exit code, seconds).
    pub post_bash_hook: Option<PostBashHook>,
    pub log_to_stderr: bool,
    /// How the person signs in again where they are (the interface says `/login`).
    pub login_hint: String,
    pub user: String,
    /// Set by the running turn: headless runs omit the bash description argument.
    interactive: bool,
    pub provider: Box<dyn Provider>,
    cancel_notify: Arc<tokio::sync::Notify>,
    retry_waited: Arc<Mutex<f64>>,
    response_started: bool,
    response_started_flag: Arc<AtomicBool>,
    /// Whether the last call streamed any reply text to the display.
    text_streamed: AtomicBool,
    session_lock: Option<std::fs::File>,
    event_tx: Option<Sender<RuntimeEvent>>,
}

impl Drop for Agent {
    fn drop(&mut self) {
        self.flush_trace();
    }
}

impl std::fmt::Debug for Agent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Agent")
            .field("h", &self.h)
            .field("provider", &self.provider.name())
            .field("items", &self.items.len())
            .finish()
    }
}

impl Agent {
    /// Open a session rooted at *root*: create its directories and load its settings, prompt and state.
    pub fn new(root: &Path) -> Result<Self> {
        let root = root.to_path_buf();
        let log_dir = root.join("log");
        let state_dir = root.join(".state");
        let out_dir = log_dir.join("outputs");
        for dir in [&log_dir, &state_dir, &out_dir] {
            std::fs::create_dir_all(dir)?;
        }
        let user = whoami();
        let trace = Trace::open(&crate::calltrace::trace_dir(&root)).map_err(|e| RuntimeError::Other(e.to_string()))?;
        let mut meta = Map::new();
        meta.insert("turn".into(), json!(0));
        meta.insert("t0".into(), json!(now()));
        meta.insert("status".into(), json!("running"));
        meta.insert("finish_summary".into(), Value::Null);
        meta.insert("model_calls".into(), json!(0));
        for key in [
            "input_tokens",
            "cached_tokens",
            "cache_write_tokens",
            "output_tokens",
            "reasoning_tokens",
        ] {
            meta.insert(key.into(), json!(0));
        }
        meta.insert("last_context_tokens".into(), json!(0));
        meta.insert("model_latency_s".into(), json!(0.0));
        meta.insert("throttle_waits".into(), json!(0));
        meta.insert("throttle_wait_s".into(), json!(0.0));
        meta.insert("tool_calls".into(), json!(0));
        meta.insert("bash_calls".into(), json!(0));
        meta.insert("patches".into(), json!(0));
        meta.insert("images".into(), json!(0));
        meta.insert("restarts".into(), json!(0));
        meta.insert("crashes".into(), json!(0));
        meta.insert("transcript_edits".into(), json!(0));
        meta.insert("config_reloads".into(), json!(0));
        meta.insert("prompt_reloads".into(), json!(0));
        meta.insert("src_hash".into(), json!(""));
        meta.insert("transcript_sha".into(), json!(""));
        meta.insert("version".into(), json!(VERSION));
        meta.insert("session_id".into(), json!(uuid::Uuid::new_v4().simple().to_string()));
        meta.insert("auth".into(), Value::Null);
        let agent = Self {
            h: root,
            log_dir,
            state_dir,
            out_dir,
            cfg: default_config(),
            prompt: String::new(),
            items: Vec::new(),
            transcript_sha: String::new(),
            saved_len: 0,
            saved_bytes: 0,
            edited_pending: false,
            context_est: None,
            notes: Vec::new(),
            state_loaded: false,
            meta,
            stream_listener: None,
            cancel: Arc::new(AtomicBool::new(false)),
            proc: Arc::new(Mutex::new(None)),
            next_shell: None,
            abort: Arc::new(Mutex::new(None)),
            tools_gate: None,
            inbox: Arc::new(Mutex::new(Vec::new())),
            live: LiveSnapshot::new(),
            trace,
            req: Arc::new(Mutex::new(None)),
            summary: Arc::new(Mutex::new(String::new())),
            pending: Arc::new(Mutex::new(Vec::new())),
            queued_trace: Arc::new(Mutex::new(Vec::new())),
            compacting: false,
            summary_request: false,
            summary_items: Vec::new(),
            request_ends: Vec::new(),
            last_wire: None,
            last_wire_slot: Arc::new(Mutex::new(None)),
            cache_t0: Instant::now(),
            cache_t0_slot: Arc::new(Mutex::new(Instant::now())),
            last_cache_tokens: std::sync::atomic::AtomicI64::new(0),
            keepalive_off: false,
            observer: None,
            pre_bash_hook: None,
            post_bash_hook: None,
            log_to_stderr: true,
            login_hint: "`drakon login`".into(),
            user,
            interactive: true,
            provider: providers::get(crate::ProviderKind::Responses),
            cancel_notify: Arc::new(tokio::sync::Notify::new()),
            retry_waited: Arc::new(Mutex::new(0.0)),
            response_started: false,
            response_started_flag: Arc::new(AtomicBool::new(false)),
            text_streamed: AtomicBool::new(false),
            session_lock: None,
            event_tx: None,
        };
        agent.refresh_live();
        Ok(agent)
    }

    /// The tool specs for this session's account.
    pub fn tools(&self) -> Vec<Value> {
        tool_specs_with(&self.user, self.interactive)
    }

    /// The config key *key* as a string, if it is one.
    pub fn cfg_str(&self, key: &str) -> Option<&str> {
        self.cfg.get(key).and_then(Value::as_str)
    }

    fn cfg_truthy(&self, key: &str, default: bool) -> bool {
        match self.cfg.get(key) {
            Some(value) => providers::truthy(value),
            None => default,
        }
    }

    // ---- events ------------------------------------------------------------------------------------------------- //
    /// Attach a receiver for the runtime's events (see [`RuntimeEvent`]).
    pub fn attach_events(&mut self) -> Receiver<RuntimeEvent> {
        let (tx, rx) = std::sync::mpsc::channel();
        self.event_tx = Some(tx);
        rx
    }

    /// Emit one observer event.
    pub fn emit(&self, kind: &str, data: Map<String, Value>) {
        if let Some(observer) = &self.observer {
            observer(RuntimeEvent::new(kind, data.clone()));
        }
        if let Some(tx) = &self.event_tx {
            let _ = tx.send(RuntimeEvent::new(kind, data));
        }
    }

    // ---- files -------------------------------------------------------------------------------------------------- //
    /// Append a line to harness.log and show it.
    pub fn log(&self, message: &str) {
        let line = format!("{} {message}", clock());
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.log_dir.join("harness.log"))
        {
            let _ = writeln!(f, "{line}");
        }
        if self.log_to_stderr {
            eprintln!("{line}");
        }
        self.emit("log", Map::from_iter([("message".to_string(), json!(message))]));
    }

    /// Append a record to journal.jsonl.
    pub fn journal(&self, kind: &str, fields: Map<String, Value>) {
        let mut rec = Map::new();
        rec.insert("ts".into(), json!((now() * 1000.0).round() / 1000.0));
        rec.insert("turn".into(), self.meta.get("turn").cloned().unwrap_or(json!(0)));
        rec.insert("kind".into(), json!(kind));
        rec.extend(fields);
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.log_dir.join("journal.jsonl"))
        {
            let _ = writeln!(f, "{}", crate::support::json_text(&Value::Object(rec)));
        }
    }

    /// The full path of the output of the *k*-th tool call of this turn.
    pub fn out_path(&self, k: usize) -> PathBuf {
        let turn = self.meta.get("turn").and_then(Value::as_i64).unwrap_or(0);
        self.out_dir.join(format!("t{turn:03}_c{k}.txt"))
    }

    // ---- control from another thread (interactive interface) ----------------------------------------------------- //
    /// Clear a previous cancel so the next turn can run.
    pub fn reset_cancel(&self) {
        self.cancel.store(false, Ordering::SeqCst);
    }

    /// Whether the turn has been cancelled.
    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    /// Stop the running turn: cut the model response, kill the running command.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        self.cancel_notify.notify_waiters();
        // The locks are taken one at a time (never both), as the runtime registers a command or a socket.
        if let Some(pid) = *self.proc.lock().unwrap_or_else(|e| e.into_inner()) {
            kill_group(pid);
        }
        // Cutting the socket unblocks a read that is waiting on the network even before headers arrive.
        if let Some(abort) = self.abort.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            abort();
        }
    }

    fn check_cancel(&self) -> Result<()> {
        if self.is_cancelled() {
            return Err(RuntimeError::Cancelled);
        }
        Ok(())
    }

    /// Sleep, unless the turn is cancelled first.
    fn sleep(&self, seconds: f64) -> Result<()> {
        if !seconds.is_finite() || seconds <= 0.0 {
            return self.check_cancel();
        }
        let Ok(duration) = Duration::try_from_secs_f64(seconds) else {
            return self.check_cancel();
        };
        let Some(deadline) = Instant::now().checked_add(duration) else {
            return self.check_cancel();
        };
        while Instant::now() < deadline {
            if self.is_cancelled() {
                return Err(RuntimeError::Cancelled);
            }
            std::thread::sleep(Duration::from_millis(20).min(deadline.saturating_duration_since(Instant::now())));
        }
        Ok(())
    }

    /// Keep a whole message for the next call.
    pub fn queue_message(&self, text: &str, images: Option<Vec<Value>>) {
        self.inbox_handle().queue_message(text, images);
    }

    /// Take back the latest matching message.
    pub fn unqueue(&self, text: &str) -> bool {
        self.inbox_handle().unqueue(text)
    }

    /// Take queued messages with their image parts, in delivery order.
    pub fn take_pending(&self, limit: Option<usize>) -> Vec<(String, Vec<Value>)> {
        self.inbox_handle().take(limit)
    }

    /// A cloneable handle on the message inbox, for an interface that queues while the agent is busy.
    pub fn inbox_handle(&self) -> InboxHandle {
        InboxHandle {
            inbox: self.inbox.clone(),
        }
    }

    /// A cloneable mirror of config, metadata and items that readers can check while a turn runs.
    pub fn live_snapshot(&self) -> LiveSnapshot {
        if Arc::strong_count(&self.live.inner) <= 1 {
            self.live
                .update_force(Some(&self.cfg), Some(&self.meta), Some(&self.items));
        }
        self.live.clone()
    }

    /// Publish this agent's config, metadata and transcript to its live mirror.
    pub fn refresh_live(&self) {
        self.live.update(Some(&self.cfg), Some(&self.meta), Some(&self.items));
    }

    /// Publish config and metadata (not the transcript) to the live mirror.
    pub fn refresh_live_cfg_meta(&self) {
        self.live.update(Some(&self.cfg), Some(&self.meta), None);
    }

    /// Publish metadata (not config or transcript) to the live mirror.
    pub fn refresh_live_meta(&self) {
        self.live.update(None, Some(&self.meta), None);
    }

    // ---- session lock ------------------------------------------------------------------------------------------- //
    /// Take the session's advisory lock (held until `unlock_session` or the agent is dropped).
    pub fn lock_session(&mut self) -> Result<()> {
        self.lock()
    }

    /// Release the session's advisory lock.
    pub fn unlock_session(&mut self) {
        self.unlock()
    }

    /// A cloneable `cancel` for another thread (the interface's stop button).
    pub fn cancel_handle(&self) -> impl Fn() + Send + 'static {
        let cancel = self.cancel.clone();
        let notify = self.cancel_notify.clone();
        let proc = self.proc.clone();
        let abort = self.abort.clone();
        move || {
            cancel.store(true, std::sync::atomic::Ordering::SeqCst);
            notify.notify_waiters();
            if let Some(pid) = *proc.lock().unwrap_or_else(|e| e.into_inner()) {
                kill_group(pid);
            }
            if let Some(abort) = abort.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                abort();
            }
        }
    }

    fn lock(&mut self) -> Result<()> {
        if self.session_lock.is_some() {
            return Ok(());
        }
        std::fs::create_dir_all(&self.state_dir)?;
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(nix::fcntl::OFlag::O_NOFOLLOW.bits());
        }
        let file = opts.open(self.state_dir.join("session.lock"))?;
        match file.try_lock_exclusive() {
            Ok(()) => {
                self.session_lock = Some(file);
                Ok(())
            }
            Err(_) => Err(RuntimeError::SessionBusy),
        }
    }

    fn unlock(&mut self) {
        if let Some(file) = self.session_lock.take() {
            #[allow(deprecated, clippy::incompatible_msrv)]
            let _ = file.unlock();
        }
    }
}

/// What a retry waits for and why.
#[derive(Debug, Clone, Default)]
pub struct Retry<'a> {
    pub wait: f64,
    pub reason: &'a str,
    pub attempt: u32,
    pub status: Option<u16>,
    pub detail: &'a str,
    pub layer: &'a str,
    pub max_retries: Option<u32>,
}

impl<'a> Retry<'a> {
    /// A retry with only the essentials set.
    pub fn new(wait: f64, reason: &'a str, attempt: u32) -> Self {
        Self {
            wait,
            reason,
            attempt,
            ..Self::default()
        }
    }

    pub fn status(mut self, status: Option<u16>) -> Self {
        self.status = status;
        self
    }

    pub fn detail(mut self, detail: &'a str) -> Self {
        self.detail = detail;
        self
    }

    pub fn layer(mut self, layer: &'a str, max_retries: Option<u32>) -> Self {
        self.layer = layer;
        self.max_retries = max_retries;
        self
    }
}

/// One trace write made through `&self`, applied later by the call's owner.
#[derive(Debug)]
pub enum QueuedTrace {
    /// A request about to be sent: (body, key, turn, cache points).
    Request(Map<String, Value>, String, i64, Option<Vec<usize>>),
    /// A note about request *n*.
    Note(u64, String, Map<String, Value>),
    /// A note recorded while the active request has not been flushed to the trace yet.
    PendingNote(String, Map<String, Value>),
    /// A context edit.
    Edit(i64, String, Vec<Value>, Vec<Value>),
}

fn whoami() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .ok()
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| "root".to_string())
}

/// `os.killpg(pid, SIGKILL)`: the command and everything it started.
pub fn kill_group(pid: u32) {
    #[cfg(unix)]
    {
        use nix::sys::signal::{killpg, Signal};
        use nix::unistd::Pid;
        let _ = killpg(Pid::from_raw(pid as i32), Signal::SIGKILL);
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
    }
}

// ---- the agent as the provider layer sees it --------------------------------------------------------------------- //

impl ImageHost for Agent {
    fn items(&self) -> &[Value] {
        if self.summary_request && !self.summary_items.is_empty() {
            return &self.summary_items;
        }
        &self.items
    }

    fn home(&self) -> &Path {
        &self.h
    }

    fn workdir(&self) -> PathBuf {
        PathBuf::from(self.cfg_str("workdir").unwrap_or("/app"))
    }

    fn image_max_bytes(&self) -> Option<i64> {
        self.cfg.get("image_max_bytes").and_then(Value::as_i64)
    }

    fn provider_name(&self) -> &str {
        self.provider.name()
    }
}

impl compaction::ContextHost for Agent {
    fn cfg(&self) -> &Map<String, Value> {
        &self.cfg
    }
    fn items(&self) -> &[Value] {
        &self.items
    }
    fn prompt(&self) -> &str {
        &self.prompt
    }
    fn tools(&self) -> Vec<Value> {
        Agent::tools(self)
    }
    fn provider_name(&self) -> &str {
        self.provider.name()
    }
    fn meta(&self) -> &Map<String, Value> {
        &self.meta
    }
}

impl AgentHost for Agent {
    fn cfg(&self) -> &Map<String, Value> {
        &self.cfg
    }

    fn prompt(&self) -> &str {
        // The summarizer gets its own instructions and no tools.
        if self.summary_request {
            return compaction::SYSTEM;
        }
        &self.prompt
    }

    fn tools(&self) -> Vec<Value> {
        if self.summary_request {
            return Vec::new();
        }
        Agent::tools(self)
    }

    fn session_id(&self) -> String {
        self.meta
            .get("session_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    }

    fn sending(&self, body: &Map<String, Value>, key: &str, cache_points: Option<&[usize]>) {
        self.record_sending(body, key, cache_points);
    }

    fn on_stream(&self, kind: &str, data: &Value) {
        Agent::on_stream_shared(self, kind, data);
    }

    fn notice(&self, text: &str) {
        self.log(text);
        self.emit("notice", Map::from_iter([("message".to_string(), json!(text))]));
    }

    fn account(&mut self, response: &Value) {
        Agent::account(self, response);
    }

    fn request_ends(&self) -> Vec<usize> {
        self.request_ends.clone()
    }

    fn set_request_ends(&mut self, ends: Vec<usize>) {
        self.request_ends = ends;
    }

    fn append_to_last_note(&mut self, text: &str) {
        if let Some(last) = self.items.last_mut() {
            if let Some(content) = last.get("content").and_then(Value::as_str) {
                let joined = format!("{content}\n{text}");
                if let Some(obj) = last.as_object_mut() {
                    obj.insert("content".into(), json!(joined));
                }
            }
        }
    }

    fn push_note_item(&mut self, item: Value) {
        self.items.push(item);
    }

    fn is_cancelled(&self) -> bool {
        Agent::is_cancelled(self)
    }

    fn last_wire(&self) -> Option<Value> {
        self.last_wire_slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .or_else(|| self.last_wire.clone())
    }

    fn set_last_wire(&self, wire: Option<Value>) {
        if wire.is_some() {
            *self.cache_t0_slot.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
        }
        *self.last_wire_slot.lock().unwrap_or_else(|e| e.into_inner()) = wire;
    }

    fn set_last_cache_tokens(&self, tokens: i64) {
        self.last_cache_tokens
            .store(tokens, std::sync::atomic::Ordering::SeqCst);
    }

    fn cancel_signal(&self) -> Option<crate::providers::CancelSignal> {
        Some(crate::providers::CancelSignal::new(
            self.cancel.clone(),
            self.cancel_notify.clone(),
        ))
    }
}

impl Agent {
    /// Queue the request record for the trace.
    fn record_sending(&self, body: &Map<String, Value>, key: &str, cache_points: Option<&[usize]>) {
        let turn = self.meta.get("turn").and_then(Value::as_i64).unwrap_or(0);
        lock_unpoison(&self.queued_trace).push(QueuedTrace::Request(
            body.clone(),
            key.to_string(),
            turn,
            cache_points.map(|p| p.to_vec()),
        ));
    }

    /// Queue a note about request *n* (or the active in-flight request when `None`).
    fn trace_note(&self, n: Option<u64>, kind: &str, fields: Map<String, Value>) {
        let mut q = self.queued_trace.lock().unwrap_or_else(|e| e.into_inner());
        match n {
            Some(n) => q.push(QueuedTrace::Note(n, kind.to_string(), fields)),
            None => q.push(QueuedTrace::PendingNote(kind.to_string(), fields)),
        }
    }

    /// Write the queued trace records, in order, and return the number of the last request.
    fn flush_trace(&mut self) -> Option<u64> {
        let records: Vec<QueuedTrace> = self
            .queued_trace
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect();
        let mut last = None;
        for record in records {
            match record {
                QueuedTrace::Request(body, key, turn, points) => {
                    let n = self.trace.request(&body, &key, turn, points.as_deref());
                    *lock_unpoison(&self.req) = Some(n);
                    last = Some(n);
                }
                QueuedTrace::Note(n, kind, fields) => self.trace.note(Some(n), &kind, fields),
                QueuedTrace::PendingNote(kind, fields) => {
                    let n = last.or_else(|| *self.req.lock().unwrap_or_else(|e| e.into_inner()));
                    self.trace.note(n, &kind, fields);
                }
                QueuedTrace::Edit(turn, when, old, new) => self.trace.edit(turn, &when, &old, &new),
            }
        }
        last
    }

    /// The stream hook: cancel check, reasoning summary capture, listener and observer.
    pub fn on_stream_shared(&self, kind: &str, data: &Value) {
        if self.is_cancelled() {
            return;
        }
        self.response_started_flag.store(true, Ordering::SeqCst);
        if kind == "response.output_text.delta" {
            self.text_streamed.store(true, Ordering::SeqCst);
        }
        if !self.compacting {
            match kind {
                "response.reasoning_summary_text.delta" => {
                    if let Some(delta) = data.get("delta").and_then(Value::as_str) {
                        self.summary.lock().unwrap_or_else(|e| e.into_inner()).push_str(delta);
                    }
                }
                "response.reasoning_summary_part.done" => {
                    let mut summary = self.summary.lock().unwrap_or_else(|e| e.into_inner());
                    if !summary.is_empty() {
                        let text = std::mem::take(&mut *summary);
                        drop(summary);
                        let n = *self.req.lock().unwrap_or_else(|e| e.into_inner());
                        self.trace_note(n, "summary", Map::from_iter([("text".to_string(), json!(text))]));
                        // A failed attempt's thoughts must not reappear after reloading the conversation.
                        let cut: String = text.chars().take(20000).collect();
                        lock_unpoison(&self.pending).push(cut);
                    }
                }
                _ => {}
            }
        }
        if let Some(listener) = &self.stream_listener {
            listener(kind, data);
        }
        self.emit(
            "stream",
            Map::from_iter([("event".to_string(), json!(kind)), ("data".to_string(), data.clone())]),
        );
    }
}

// ---- the model --------------------------------------------------------------------------------------------------- //

impl Agent {
    /// Whether the ChatGPT sign-in signs this config's calls. Only OpenAI's own address gets it, and not when the
    /// config names a key of its own (`--api-key-env`): a gateway or a local server set as api_base must never be
    /// sent the person's ChatGPT token. `auth: "chatgpt"` asks for it outright.
    pub fn plan_signs(&self) -> bool {
        let provider = self.cfg_str("provider").unwrap_or(RESPONSES);
        if provider != RESPONSES {
            return false;
        }
        let mode = self.cfg_str("auth").unwrap_or("auto");
        if mode != "auto" {
            return mode == "chatgpt";
        }
        let default = providers::get(crate::ProviderKind::Responses);
        let base = self.cfg_str("api_base").unwrap_or(default.api_base());
        if base.trim_end_matches('/') != default.api_base().trim_end_matches('/') {
            return false;
        }
        if let Some(env) = self.cfg_str("api_key_env").filter(|e| *e != default.api_key_env()) {
            if providers::api_key(Some(env)).is_some() {
                return false;
            }
        }
        AuthStore::default().has_login()
    }

    /// The secret for the next call and which credential it is: "chatgpt", "google", "api_key" or "none".
    pub async fn credentials(&self, force_refresh: bool) -> Result<(Option<String>, String)> {
        let mode = self.cfg_str("auth").unwrap_or("auto");
        if mode == "google" {
            let token = auth::google_token(force_refresh).await.map_err(RuntimeError::from)?;
            return Ok((Some(token), "google".into()));
        }
        if self.plan_signs() {
            let token = AuthStore::default()
                .access_token(force_refresh, Duration::from_secs(60))
                .await
                .map_err(RuntimeError::from)?;
            return Ok((Some(token), "chatgpt".into()));
        }
        if matches!(mode, "auto" | "api_key") {
            let env = providers::key_env(&self.cfg, self.provider.as_ref());
            if let Some(key) = providers::request_key(env.as_deref()).map_err(RuntimeError::from)? {
                return Ok((Some(key), "api_key".into()));
            }
        }
        Ok((None, "none".into()))
    }

    /// A runtime for the synchronous loop to drive the async provider call.
    ///
    /// Inside an async context (a test, or a server embedding the agent) that runtime is used and the call is driven
    /// on a helper thread, since `block_on` cannot nest. Otherwise the agent owns one.
    pub fn runtime_handle() -> Result<tokio::runtime::Handle> {
        static RUNTIME: std::sync::OnceLock<std::result::Result<tokio::runtime::Runtime, String>> =
            std::sync::OnceLock::new();
        let runtime = RUNTIME.get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .thread_name("drakon-runtime")
                .build()
                .map_err(|e| e.to_string())
        });
        match runtime {
            Ok(runtime) => Ok(runtime.handle().clone()),
            Err(err) => Err(RuntimeError::Other(err.clone())),
        }
    }

    /// One provider call, with its trace records written around it.
    fn send_once(&mut self, token: Option<&str>, kind: &str) -> std::result::Result<Value, ProviderError> {
        let started = Instant::now();
        struct AbortClear(AbortHandle);
        impl Drop for AbortClear {
            fn drop(&mut self) {
                *self.0.lock().unwrap_or_else(|e| e.into_inner()) = None;
            }
        }
        *self.req.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.summary.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.response_started = false;
        self.response_started_flag.store(false, Ordering::SeqCst);
        self.text_streamed.store(false, Ordering::SeqCst);
        let handle = match Self::runtime_handle() {
            Ok(handle) => handle,
            Err(err) => return Err(ProviderError::Other(err.to_string())),
        };
        let notify = self.cancel_notify.clone();
        *self.abort.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(move || {
            notify.notify_waiters();
        }));
        let _clear_abort = AbortClear(self.abort.clone());
        let result = {
            let provider = std::mem::replace(&mut self.provider, providers::get(crate::ProviderKind::Responses));
            let agent: &mut dyn AgentHost = self;
            let result = drive(&handle, provider.send(agent, token, kind));
            self.provider = provider;
            result
        };
        self.response_started = self.response_started_flag.load(Ordering::SeqCst);
        self.last_wire = self.last_wire_slot.lock().unwrap_or_else(|e| e.into_inner()).clone();
        self.cache_t0 = *self.cache_t0_slot.lock().unwrap_or_else(|e| e.into_inner());
        // Trace records queued during the call are written now, the outcome last.
        let latency = started.elapsed().as_secs_f64();
        let last = self.flush_trace();
        match &result {
            Ok(value) => {
                let mut fields = Map::new();
                fields.insert("latency_s".into(), json!((latency * 1000.0).round() / 1000.0));
                if let Some(status) = value.get("status").filter(|v| providers::truthy(v)) {
                    fields.insert("status".into(), status.clone());
                }
                if let Some(output) = value.get("output") {
                    fields.insert("output".into(), output.clone());
                }
                if let Some(usage) = value.get("usage").filter(|u| providers::truthy(u)) {
                    fields.insert("usage".into(), usage.clone());
                }
                for key in ["incomplete_details", "refusal", "stop_reason"] {
                    if let Some(v) = value.get(key).filter(|v| providers::truthy(v)) {
                        fields.insert(key.into(), v.clone());
                    }
                }
                if let Some(n) = last {
                    self.trace.response(n, true, fields);
                }
                let mut value = value.clone();
                if let Some(obj) = value.as_object_mut() {
                    obj.insert("_latency_s".into(), json!(latency));
                }
                let summaries: Vec<String> = lock_unpoison(&self.pending).drain(..).collect();
                for summary in summaries {
                    self.journal("reasoning", Map::from_iter([("text".to_string(), json!(summary))]));
                }
                Ok(value)
            }
            Err(err) => {
                let mut fields = Map::new();
                fields.insert("latency_s".into(), json!((latency * 1000.0).round() / 1000.0));
                fields.insert("error_type".into(), json!(provider_error_name(err)));
                if let Some(status) = err.status() {
                    fields.insert("status".into(), json!(status));
                }
                let body = match err {
                    ProviderError::Failure(f) => Some(f.body.clone()),
                    ProviderError::Status(s) => Some(s.body.clone()),
                    _ => None,
                };
                if let Some(body) = body {
                    fields.insert("error".into(), json!(body));
                } else {
                    fields.insert("error".into(), json!(err.to_string()));
                }
                if let Some(n) = last {
                    self.trace.response(n, false, fields);
                }
                Err(err.clone())
            }
        }
    }

    /// The HTTP request retry layer: retries a failing status, honors Retry-After, and gives up on what cannot be
    /// fixed by resending.
    fn send_request(&mut self, token: Option<&str>, kind: &str) -> std::result::Result<Value, ProviderError> {
        let limit = self.retry_limit("request_max_retries");
        let mut attempt = 0;
        loop {
            self.check_cancel().map_err(|_| ProviderError::Cancelled)?;
            match self.send_once(token, kind) {
                Ok(value) => return Ok(value),
                Err(err) => {
                    let local =
                        matches!(&err, ProviderError::Network(_)) && refused_here(&err, self.cfg_str("api_base"));
                    let non_retryable = match &err {
                        // The claude program retries by itself, and says so; what it reports is final.
                        ProviderError::Status(_) | ProviderError::Other(_)
                            if self.provider.name() == providers::CLAUDE_AGENT =>
                        {
                            true
                        }
                        ProviderError::Status(http) => {
                            let model = ModelError::new(http.status, http.body.clone());
                            http.status < 500
                                || model
                                    .code
                                    .as_deref()
                                    .map(|c| NON_RETRYABLE_CODES.contains(&c))
                                    .unwrap_or(false)
                                || compaction::overflow(Some(http.status), model.code.as_deref(), &http.body)
                        }
                        ProviderError::Cancelled => return Err(err),
                        // A stream that started and then failed is the stream layer's to retry, not the request's.
                        ProviderError::Interrupted(_) | ProviderError::Stalled(_) | ProviderError::Failure(_) => {
                            return Err(err)
                        }
                        ProviderError::Network(detail) if self.response_started => {
                            return Err(ProviderError::Interrupted(StreamInterrupted(connection_problem(
                                &ProviderError::Network(detail.clone()),
                            ))))
                        }
                        _ => false,
                    };
                    if non_retryable || attempt >= limit {
                        return Err(err);
                    }
                    // An address on this machine that refuses is tried a few times, then reported.
                    if local && attempt >= LOCAL_REFUSED_TRIES - 1 {
                        return Err(err);
                    }
                    let wait = match &err {
                        ProviderError::Status(http) => http
                            .retry_after
                            .map(clamp_retry_after)
                            .unwrap_or_else(|| retry_delay(attempt)),
                        _ => retry_delay(attempt),
                    };
                    let status = err.status();
                    let detail = match &err {
                        ProviderError::Status(http) => error_detail(&http.body),
                        other => connection_problem(other),
                    };
                    let reason = match status {
                        Some(status) => format!("HTTP {status}"),
                        None => connection_problem(&err),
                    };
                    let max_retries = if local { limit.min(2) } else { limit };
                    if !self.backoff(
                        Retry::new(wait, &reason, attempt)
                            .status(status)
                            .detail(&detail)
                            .layer("request", Some(max_retries)),
                    ) {
                        return Err(self.gave_up(Some(err), false));
                    }
                    attempt += 1;
                }
            }
        }
    }

    fn retry_limit(&self, key: &str) -> u32 {
        let default = match key {
            "request_max_retries" => 4,
            "stream_max_retries" => 5,
            _ => 0,
        };
        let value = self.cfg.get(key).and_then(Value::as_i64).unwrap_or(default);
        value.clamp(0, 100) as u32
    }

    /// Wait (cancellably) before a retry, logging why. Returns false when a configured budget is spent.
    fn backoff(&mut self, retry: Retry) -> bool {
        let Retry {
            wait,
            reason,
            attempt,
            status,
            detail,
            layer,
            max_retries,
        } = retry;
        let wait = if wait.is_finite() && wait >= 0.0 { wait } else { 0.0 };
        let waited = *lock_unpoison(&self.retry_waited);
        if let Some(budget) = self.cfg.get("retry_budget_s").and_then(Value::as_f64) {
            if waited + wait > budget {
                return false;
            }
        }
        self.log(&format!(
            "model call failed ({reason}); retrying in {}s ({layer} retry {})",
            py_num(wait),
            attempt + 1
        ));
        let mut data = Map::new();
        data.insert("reason".into(), json!(reason));
        data.insert("status".into(), status.map(Value::from).unwrap_or(Value::Null));
        data.insert("wait_s".into(), json!(wait));
        data.insert("attempt".into(), json!(attempt + 1));
        data.insert("detail".into(), json!(detail.chars().take(2000).collect::<String>()));
        data.insert("layer".into(), json!(layer));
        data.insert(
            "max_retries".into(),
            max_retries.map(Value::from).unwrap_or(Value::Null),
        );
        data.insert("retry_at".into(), json!(now() + wait));
        data.insert("waiting_for_network".into(), json!(layer == "connection"));
        self.emit("retry", data);
        if self.sleep(wait).is_err() {
            return false;
        }
        *lock_unpoison(&self.retry_waited) += wait;
        if let Some(status) = status {
            if status == 429 || status >= 500 {
                let waits = self.meta.get("throttle_waits").and_then(Value::as_i64).unwrap_or(0) + 1;
                let seconds = self.meta.get("throttle_wait_s").and_then(Value::as_f64).unwrap_or(0.0) + wait;
                self.meta.insert("throttle_waits".into(), json!(waits));
                self.meta.insert("throttle_wait_s".into(), json!(seconds));
            }
        }
        true
    }

    /// A final failure in words, logged with how long retrying took.
    fn gave_up(&self, last: Option<ProviderError>, local: bool) -> ProviderError {
        let waited = *lock_unpoison(&self.retry_waited);
        let after = if waited > 0.0 {
            format!("after retrying for {waited:.0}s")
        } else {
            "at once".to_string()
        };
        let out = match last {
            Some(ProviderError::Status(http)) => ProviderError::Status(http),
            Some(ProviderError::Failure(f)) => ProviderError::Other(f.body),
            Some(other) => {
                if local {
                    // An address on this machine that refuses: waiting will not start a server.
                    let where_ = self
                        .cfg_str("api_base")
                        .map(|base| {
                            url::Url::parse(base)
                                .map(|u| u[url::Position::BeforeHost..url::Position::AfterPort].to_string())
                                .unwrap_or_else(|_| base.to_string())
                        })
                        .unwrap_or_default();
                    ProviderError::Other(format!(
                        "nothing is listening at {where_} (the connection was refused). That address is on this \
machine: start the server there (a gateway such as LiteLLM, or Ollama), or point api_base at the right port. \
Not retried for longer, because waiting does not start a server"
                    ))
                } else {
                    ProviderError::Other(connection_problem(&other))
                }
            }
            None => ProviderError::Other("the model call failed".to_string()),
        };
        self.log(&format!("model call failed {after}: {out}"));
        out
    }
}

fn provider_error_name(err: &ProviderError) -> &'static str {
    match err {
        ProviderError::Status(_) => "HTTPStatusError",
        ProviderError::Failure(_) => "StreamFailure",
        ProviderError::Interrupted(_) => "StreamInterrupted",
        ProviderError::Stalled(_) => "StreamStalled",
        ProviderError::Cancelled => "Cancelled",
        ProviderError::Network(_) => "URLError",
        ProviderError::Other(_) => "Exception",
    }
}

// ---- the call with its layers of retries ------------------------------------------------------------------------ //

impl Agent {
    /// One model call with every retry layer: sign-in refresh, HTTP retries, stream reconnects, and
    /// waiting out a lost network.
    pub fn call_model(&mut self) -> Result<Value> {
        let mut force_refresh = false;
        let mut refreshed = false;
        let mut unreadable = 0;
        let mut retries = 0u32;
        let mut connection_retries = 0u32;
        let limit = self.retry_limit("stream_max_retries");
        *lock_unpoison(&self.retry_waited) = 0.0;
        let mut last: Option<ProviderError>;
        loop {
            self.check_cancel()?;
            let mut retry_after: Option<f64> = None;
            let mut status: Option<u16> = None;
            let detail;
            let reason;
            let (token, kind) = {
                let handle = Self::runtime_handle()?;
                match drive(&handle, self.credentials(force_refresh)) {
                    Ok(pair) => pair,
                    Err(RuntimeError::NeedLogin(message)) => return Err(RuntimeError::NeedLogin(message)),
                    Err(err) => {
                        self.check_cancel()?;
                        let reason = format!("sign-in refresh: {err}");
                        if retries >= limit
                            || !self.backoff(
                                Retry::new(retry_delay(retries), &reason, retries).layer("stream", Some(limit)),
                            )
                        {
                            return Err(RuntimeError::Other(reason));
                        }
                        retries += 1;
                        continue;
                    }
                }
            };
            force_refresh = false;
            self.meta.insert("auth".into(), json!(kind));
            match self.send_request(token.as_deref(), &kind) {
                Ok(value) => return Ok(value),
                Err(ProviderError::Cancelled) => return Err(RuntimeError::Cancelled),
                Err(ProviderError::Status(http)) => {
                    self.check_cancel()?;
                    if http.status == 401 && matches!(kind.as_str(), "chatgpt" | "google") && !refreshed {
                        refreshed = true;
                        force_refresh = true;
                        continue;
                    }
                    let model = ModelError::new(http.status, http.body.clone());
                    if model
                        .code
                        .as_deref()
                        .map(|c| NON_RETRYABLE_CODES.contains(&c))
                        .unwrap_or(false)
                    {
                        return Err(RuntimeError::from_model(self.model_error(model)));
                    }
                    // HTTP 5xx has already used its request retries. Only server advice permits another batch.
                    let rate_limit = matches!(model.code.as_deref(), Some("rate_limit_exceeded" | "rate_limit_error"));
                    let retryable = matches!(http.status, 408 | 409)
                        || (http.status == 429 && rate_limit)
                        || ((http.status == 429 || http.status >= 500) && http.retry_after.is_some());
                    if !retryable {
                        return Err(RuntimeError::from_model(self.model_error(model)));
                    }
                    retry_after = http.retry_after.map(clamp_retry_after);
                    status = Some(http.status);
                    reason = format!("HTTP {}", http.status);
                    detail = error_detail(&http.body);
                    last = Some(ProviderError::Status(http));
                }
                Err(ProviderError::Failure(failure)) => {
                    self.check_cancel()?;
                    let reported = if failure.code.as_deref() == Some(USAGE_LIMIT_CODE) {
                        429
                    } else {
                        200
                    };
                    let model = ModelError::new(reported, failure.body.clone());
                    if failure
                        .code
                        .as_deref()
                        .map(|c| NON_RETRYABLE_CODES.contains(&c))
                        .unwrap_or(false)
                        || image_input_error(&failure.body)
                        || compaction::overflow(Some(reported), model.code.as_deref(), &failure.body)
                        || (self.edited_pending && model.rejects_transcript_edit())
                    {
                        // A usage limit is reported as the 429 the service meant.
                        return Err(RuntimeError::from_model(self.model_error(model)));
                    }
                    retry_after = failure.retry_after.map(clamp_retry_after);
                    if matches!(
                        failure.code.as_deref(),
                        Some("server_overloaded" | "policy_capacity_unavailable")
                    ) && retry_after.is_none()
                    {
                        return Err(RuntimeError::from_model(self.model_error(model)));
                    }
                    status = Some(reported);
                    reason = format!("the stream failed ({})", failure.code.as_deref().unwrap_or("error"));
                    detail = error_detail(&failure.body);
                    last = Some(ProviderError::Failure(failure));
                }
                Err(ProviderError::Interrupted(interrupted)) => {
                    self.check_cancel()?;
                    reason = connection_problem(&ProviderError::Interrupted(interrupted.clone()));
                    detail = interrupted.0.clone();
                    last = Some(ProviderError::Interrupted(interrupted));
                }
                Err(ProviderError::Stalled(stalled)) => {
                    self.check_cancel()?;
                    reason = connection_problem(&ProviderError::Stalled(stalled.clone()));
                    detail = stalled.0.clone();
                    last = Some(ProviderError::Stalled(stalled));
                }
                Err(ProviderError::Network(detail_text)) => {
                    self.check_cancel()?;
                    let network = ProviderError::Network(detail_text.clone());
                    if refused_here(&network, self.cfg_str("api_base")) {
                        return Err(RuntimeError::Other(self.gave_up(Some(network), true).to_string()));
                    }
                    reason = connection_problem(&network);
                    // Timeouts have a bounded stream budget; a lost network can recover without a new user turn.
                    if connection_failure(&network) && self.cfg_truthy("unbounded_connection_retries", true) {
                        let wait = (CONNECTION_RETRY_DELAY_S * 2f64.powi(connection_retries.min(4) as i32)).min(60.0);
                        if !self.backoff(
                            Retry::new(wait, &reason, connection_retries)
                                .detail(&reason)
                                .layer("connection", None),
                        ) {
                            last = Some(network);
                            break;
                        }
                        connection_retries += 1;
                        continue;
                    }
                    detail = detail_text;
                    last = Some(network);
                }
                Err(ProviderError::Other(message)) => {
                    self.check_cancel()?;
                    if message.contains("could not be parsed") {
                        unreadable += 1;
                        let model = ModelError::new(200, "the API returned a response that could not be parsed");
                        if unreadable > 1 {
                            return Err(RuntimeError::from_model(self.model_error(model)));
                        }
                        last = Some(ProviderError::Other(message));
                        reason = "the response could not be read".into();
                        status = Some(200);
                        detail = String::new();
                    } else {
                        return Err(RuntimeError::Other(message));
                    }
                }
            }
            self.check_cancel()?;
            if retries >= limit {
                break;
            }
            let wait = retry_after.unwrap_or_else(|| retry_delay(retries));
            if !self.backoff(
                Retry::new(wait, &reason, retries)
                    .status(status)
                    .detail(&detail)
                    .layer("stream", Some(limit)),
            ) {
                break;
            }
            retries += 1;
        }
        // The failure keeps the shape the turn's recoveries read: a status error (or a stream failure, which is a
        // ModelError with status 200) is a Model error with its code; only a connection problem is an Other.
        match last {
            Some(ProviderError::Status(http)) => Err(RuntimeError::from_model(
                self.model_error(ModelError::new(http.status, http.body)),
            )),
            Some(ProviderError::Failure(failure)) => {
                let status = if failure.code.as_deref() == Some(USAGE_LIMIT_CODE) {
                    429
                } else {
                    200
                };
                Err(RuntimeError::from_model(
                    self.model_error(ModelError::new(status, failure.body)),
                ))
            }
            Some(err) => Err(RuntimeError::Other(self.gave_up(Some(err), false).to_string())),
            None => Err(RuntimeError::Other(self.gave_up(None, false).to_string())),
        }
    }

    /// Turn a provider failure into the agent's model error, classifying a 0 status when no reply came at all.
    fn model_error(&self, model: ModelError) -> ModelError {
        let mut model = model;
        model.retried_s = *lock_unpoison(&self.retry_waited);
        model
    }

    /// A failed model call in words the person can act on: who answered, what it means, the service's own message,
    /// and what to do; the raw body stays in the call trace.
    pub fn failure_text(&self, exc: &ModelError) -> String {
        let host = self
            .cfg_str("api_base")
            .and_then(|base| url::Url::parse(base).ok())
            .and_then(|u| u.host_str().map(str::to_string))
            .unwrap_or_else(|| "the service".to_string());
        let mut detail = if exc.status > 0 {
            error_detail(&exc.body)
        } else {
            exc.body.clone()
        };
        static URL_END_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
        let ends_sentence = URL_END_RE
            .get_or_init(|| regex::Regex::new(r"https?://\S+$").expect("valid regex"))
            .is_match(&detail);
        if !detail.ends_with(['.', '!', '?']) && !ends_sentence {
            detail.push('.');
        }
        if self.provider.name() == providers::CLAUDE_AGENT && exc.status > 0 {
            // The claude program's own words say what to do; there is no key or address of Drakon's to check.
            return format!("Claude could not answer: {detail}");
        }
        let chatgpt = self.meta.get("auth").and_then(Value::as_str) == Some("chatgpt");
        let env = providers::key_env(&self.cfg, self.provider.as_ref());
        let retried = if exc.retried_s > 0.0 {
            format!(", still after retrying for {:.0}s", exc.retried_s)
        } else {
            String::new()
        };
        let status = exc.status;
        if status == 0 {
            return format!("No answer from {host}{retried}: {detail}");
        }
        if status == 401 {
            if !chatgpt && env.is_none() {
                // Nothing was sent to refuse: the provider's own key stays with the provider's own address.
                return format!(
                    "{host} asked for an API key and none was sent (HTTP 401): {detail} Name the variable that holds \
the key for this address with --api-key-env (or \"api_key_env\" in config.json)."
                );
            }
            let fix = if chatgpt {
                format!("Run {} to sign in again.", self.login_hint)
            } else {
                format!(
                    "Check the key in ${}, or save a new one with {}.",
                    env.unwrap_or_default(),
                    self.login_hint
                )
            };
            let who = if chatgpt { "ChatGPT sign-in" } else { "API key" };
            return format!("{host} did not accept the {who} (HTTP 401): {detail} {fix}");
        }
        if status == 402 || exc.code.as_deref() == Some("insufficient_quota") {
            return format!("{host} says the account has no credit or quota left (HTTP {status}): {detail}");
        }
        if status == 403 {
            return format!("{host} refused the request (HTTP 403): {detail}");
        }
        if status == 404 {
            let model = self.cfg_str("model").unwrap_or_default();
            return format!(
                "{host} does not know the model {model} or the address (HTTP 404): {detail} Pick another model with \
/model, or check api_base."
            );
        }
        if status == 413 {
            return format!("The request is too large for {host} (HTTP 413): {detail}");
        }
        if status == 429 {
            return format!("{host} is limiting requests from this account (HTTP 429){retried}: {detail}");
        }
        if status >= 500 {
            return format!("{host} is failing (HTTP {status}){retried}: {detail}");
        }
        if status == 200 {
            return format!("{host} sent a reply that could not be read{retried}: {detail}");
        }
        format!("{host} answered HTTP {status}: {detail}")
    }
}

// ---- files ------------------------------------------------------------------------------------------------------ //

impl Agent {
    /// Load config.json (writing the defaults first when it is missing) and validate it.
    pub fn load_config(&mut self) -> Result<()> {
        let path = self.h.join("config.json");
        let raw = match std::fs::read(&path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                write_json(&path, &Value::Object(default_config()))?
            }
            Err(err) => return Err(err.into()),
        };
        let data: Value = match serde_json::from_slice(&raw) {
            Ok(Value::Object(obj)) => Value::Object(obj),
            Ok(_) => {
                self.notify("[harness] config.json is not a JSON object; the previous settings stay in effect.");
                return Ok(());
            }
            Err(err) => {
                self.notify(&format!(
                    "[harness] config.json is not valid JSON ({err}); the previous settings stay in effect."
                ));
                return Ok(());
            }
        };
        let obj = data.as_object().expect("object");
        if let Err(err) = compaction::validate(obj.get("compaction")) {
            self.notify(&format!(
                "[harness] config.json is not valid JSON ({err}); the previous settings stay in effect."
            ));
            return Ok(());
        }
        if let Some(progress) = obj.get("progress_updates") {
            if !progress.is_boolean() {
                self.notify("[harness] config.json is not valid JSON (progress_updates must be true or false); the previous settings stay in effect.");
                return Ok(());
            }
        }
        let mut cfg = default_config();
        cfg.extend(obj.clone());
        if !obj.get("api_key_env").map(providers::truthy).unwrap_or(false) {
            // Not the default OPENAI_API_KEY for a config that names none: key_env() decides, by the address.
            cfg.insert("api_key_env".into(), Value::Null);
        }
        self.cfg = cfg;
        self.drop_default_address();
        self.refresh_live_cfg_meta();
        Ok(())
    }

    /// The default address is OpenAI's; the claude program has its own, and shows as itself.
    fn drop_default_address(&mut self) {
        if self.cfg_str("provider") == Some(providers::CLAUDE_AGENT) {
            self.cfg.insert("api_base".into(), Value::Null);
            self.cfg.insert("api_key_env".into(), Value::Null);
        }
    }

    /// Queue a harness note for the model (bookkeeping only: no display event of its own).
    fn notify(&mut self, text: &str) {
        self.notes.push(text.to_string());
    }

    /// Load prompt.md (writing a minimal one when it is missing) and fill in the session's paths.
    pub fn load_prompt(&mut self) -> Result<()> {
        let path = self.h.join("prompt.md");
        let raw = match std::fs::read(&path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let raw = b"You are a coding agent.\n".to_vec();
                std::fs::write(&path, &raw)?;
                raw
            }
            Err(err) => return Err(err.into()),
        };
        // The prompt names the transcript by its real path, wherever this session lives, and an image in the words
        // of the API whose format transcript.json is in.
        let text = String::from_utf8_lossy(&raw);
        let mut prompt = text
            .replace("{transcript_path}", &self.h.join("transcript.json").to_string_lossy())
            .replace("{image_part}", self.provider.image_part());
        if self
            .cfg
            .get("progress_updates")
            .map(|p| p == &Value::Bool(true))
            .unwrap_or(false)
        {
            prompt.push_str(crate::progress::PROMPT);
        }
        self.prompt = prompt;
        Ok(())
    }

    /// Write transcript.json (after freezing local images) and remember its hash.
    ///
    /// A transcript an API has not accepted yet is marked in meta.json, and only an accepted one becomes
    /// "last good": a crashed turn never does.
    pub fn save_transcript(&mut self, good: bool) -> Result<()> {
        if let Some(frozen) = imagefiles::capture_changed(self) {
            self.items = frozen;
        }
        self.meta
            .insert("transcript_edit_pending".into(), json!(self.edited_pending));
        let data = Transcript { items: &self.items };
        let raw = write_json(&self.h.join("transcript.json"), &data)?;
        self.saved_bytes = raw.len();
        self.transcript_sha = sha256_hex(&raw);
        self.saved_len = self.items.len();
        self.meta.insert("transcript_sha".into(), json!(self.transcript_sha));
        if good && !self.edited_pending {
            crate::support::write_atomic(&self.state_dir.join("transcript.last_good.json"), &raw)?;
        }
        self.refresh_live();
        Ok(())
    }

    /// Adopt an edited transcript.json, keeping items appended since the file was written (this turn's model output
    /// and tool results, when the edit happened mid-turn through bash) after the edited items.
    pub fn load_transcript_if_edited(&mut self, when: &str) {
        let path = self.h.join("transcript.json");
        let raw = match std::fs::read(&path) {
            Ok(raw) => raw,
            Err(_) => return,
        };
        if sha256_hex(&raw) == self.transcript_sha {
            return;
        }
        let tail: Vec<Value> = self.items.get(self.saved_len..).unwrap_or(&[]).to_vec();
        let items: Vec<Value> = match Self::transcript_items(&raw) {
            Ok(items) => items,
            Err(err) => {
                self.notify(&format!(
                    "[harness] transcript.json was edited but could not be loaded ({err}); the previous transcript is used."
                ));
                self.transcript_sha = sha256_hex(&raw);
                return;
            }
        };
        let before = self.saved_len;
        let prev_bytes = self.saved_bytes;
        let old: Vec<Value> = self.items[..before.min(self.items.len())].to_vec();
        let turn = self.meta.get("turn").and_then(Value::as_i64).unwrap_or(0);
        lock_unpoison(&self.queued_trace).push(QueuedTrace::Edit(turn, when.to_string(), old.clone(), items.clone()));
        self.flush_trace();
        self.items = items.clone();
        self.items.extend(tail.iter().cloned());
        self.transcript_sha = sha256_hex(&raw);
        self.saved_len = items.len();
        self.saved_bytes = raw.len();
        self.edited_pending = true;
        let edits = self.meta.get("transcript_edits").and_then(Value::as_i64).unwrap_or(0) + 1;
        self.meta.insert("transcript_edits".into(), json!(edits));
        let kept = if tail.is_empty() {
            String::new()
        } else {
            format!(
                "; the {} items of the current turn were appended after them",
                tail.len()
            )
        };
        self.notify(&format!(
            "[harness] loaded your edited transcript.json ({before} -> {} items{kept}).",
            items.len()
        ));
        // Tokens: the context before the edit (the last request's real input, or the previous edit's estimate when
        // two edits come before the next request), and an estimate of the edited context until the next request.
        let t0 = self.context_est.unwrap_or_else(|| {
            self.meta
                .get("last_context_tokens")
                .and_then(Value::as_i64)
                .unwrap_or(0)
        });
        let (t1, images_before, images_after) =
            estimate_tokens(t0, &Value::Array(old.clone()), &Value::Array(items.clone()));
        self.context_est = t1;
        // The model viewing images (adding them, as the prompt says to) rather than editing what it has seen.
        let viewed = if when == "between turns" {
            None
        } else {
            viewed_images(&Value::Array(old), &Value::Array(items.clone()))
        };
        let mut data = Map::new();
        data.insert("when".into(), json!(when));
        data.insert("before".into(), json!(before));
        data.insert("after".into(), json!(items.len()));
        data.insert("tail".into(), json!(tail.len()));
        data.insert("bytes_before".into(), json!(prev_bytes));
        data.insert("bytes_after".into(), json!(raw.len()));
        data.insert("tokens_before".into(), if t0 == 0 { Value::Null } else { json!(t0) });
        data.insert("tokens_after_est".into(), t1.map(Value::from).unwrap_or(Value::Null));
        data.insert("images_before".into(), json!(images_before));
        data.insert("images_after".into(), json!(images_after));
        data.insert(
            "viewed".into(),
            viewed
                .map(|v| Value::Array(v.into_iter().map(Value::Object).collect()))
                .unwrap_or(Value::Null),
        );
        self.refresh_live();
        self.journal("transcript_edit", data.clone());
        self.emit("transcript_edit", data);
    }

    /// Between turns: take up what another Drakon process did with this session since this one last saved it
    /// (the terminal and the browser both open on it). That process saved its transcript and, with it, its hash in
    /// meta.json; a person's edit of transcript.json leaves meta.json as it was, and is taken up as an edit.
    pub fn sync(&mut self) -> bool {
        let disk = read_json(&self.state_dir.join("meta.json"), Value::Null);
        let theirs = disk.get("transcript_sha").and_then(Value::as_str).map(str::to_string);
        let Some(theirs) = theirs else { return false };
        if theirs == self.transcript_sha {
            return false;
        }
        match std::fs::read(self.h.join("transcript.json")) {
            Ok(raw) if sha256_hex(&raw) == theirs => {}
            _ => return false,
        }
        self.load_state();
        self.context_est = None;
        true
    }

    /// Write meta.json with the elapsed time refreshed.
    pub fn save_meta(&self) -> Result<()> {
        let mut meta = self.meta.clone();
        let t0 = meta.get("t0").and_then(Value::as_f64).unwrap_or(0.0);
        // Round to one decimal like `round(x, 1)`: one digit, not a float that prints as 1.1000000000000001.
        meta.insert("elapsed_s".into(), json!(((now() - t0) * 10.0).round() / 10.0));
        write_json(&self.state_dir.join("meta.json"), &Value::Object(meta))?;
        self.refresh_live_cfg_meta();
        Ok(())
    }

    /// The items of a transcript file: `{"items": [...]}` or a bare list, every item an object.
    fn transcript_items(raw: &[u8]) -> std::result::Result<Vec<Value>, String> {
        let data: Value = serde_json::from_slice(raw).map_err(|e| e.to_string())?;
        let list = match data {
            Value::Object(obj) => obj.get("items").cloned().unwrap_or(Value::Object(obj)),
            other => other,
        };
        match list {
            Value::Array(items) if items.iter().all(Value::is_object) => Ok(items),
            _ => Err("expected {\"items\": [ {...}, ... ]}".to_string()),
        }
    }

    /// The last turn seen in the output files or the journal: a crash can leave either ahead of meta.json.
    fn recover_turn(&self) -> i64 {
        fn output_turn(name: &str) -> Option<i64> {
            let rest = name.strip_prefix('t')?;
            let (turn, call) = rest.split_once("_c")?;
            let call = call.strip_suffix(".txt")?;
            if turn.is_empty()
                || call.is_empty()
                || !turn.bytes().all(|b| b.is_ascii_digit())
                || !call.bytes().all(|b| b.is_ascii_digit())
            {
                return None;
            }
            turn.parse::<i64>().ok()
        }
        let mut last = 0i64;
        if let Ok(entries) = std::fs::read_dir(&self.out_dir) {
            for entry in entries.flatten() {
                if let Some(turn) = entry.file_name().to_str().and_then(output_turn) {
                    last = last.max(turn);
                }
            }
        }
        if let Ok(raw) = std::fs::read(self.log_dir.join("journal.jsonl")) {
            for line in raw.split(|b| *b == b'\n') {
                let Ok(record) = serde_json::from_slice::<Value>(line) else {
                    continue;
                };
                if let Some(turn) = record.as_object().and_then(|o| o.get("turn")).and_then(Value::as_i64) {
                    last = last.max(turn);
                }
            }
        }
        last
    }

    fn load_state_result(&mut self) -> Result<bool> {
        let raw_meta = read_json(&self.state_dir.join("meta.json"), Value::Null);
        let meta = match raw_meta {
            Value::Object(map) => map,
            _ => Map::new(),
        };
        let had_meta = !meta.is_empty();
        for (k, v) in &meta {
            self.meta.insert(k.clone(), v.clone());
        }
        if meta.get("turn").and_then(Value::as_i64).map(|t| t < 0).unwrap_or(true) {
            let turn = self.recover_turn();
            self.meta.insert("turn".into(), json!(turn));
        }
        self.edited_pending = self
            .meta
            .get("transcript_edit_pending")
            .map(providers::truthy)
            .unwrap_or(false);
        let path = self.h.join("transcript.json");
        if !path.exists() {
            return Ok(had_meta);
        }
        let raw = std::fs::read(&path)?;
        match Self::transcript_items(&raw) {
            Ok(items) => {
                self.items = items;
                self.transcript_sha = sha256_hex(&raw);
                self.saved_bytes = raw.len();
            }
            Err(_) => {
                let good = self.state_dir.join("transcript.last_good.json");
                match std::fs::read(&good)
                    .ok()
                    .and_then(|b| Self::transcript_items(&b).ok().map(|items| (items, b.len())))
                {
                    Some((items, len)) => {
                        self.items = items;
                        self.transcript_sha.clear();
                        self.saved_bytes = len;
                    }
                    None => return Err(RuntimeError::Other(format!("{} could not be loaded", path.display()))),
                }
            }
        }
        self.saved_len = self.items.len();
        self.refresh_live();
        Ok(had_meta || !self.items.is_empty())
    }

    /// Resume after a restart. Returns true when a previous state existed.
    pub fn load_state(&mut self) -> bool {
        self.load_state_result().unwrap_or(false)
    }

    /// Load state, config and prompt. Returns whether an earlier run of this session was resumed.
    pub fn start(&mut self) -> Result<bool> {
        let resumed = self.load_state_result()?;
        self.state_loaded = true;
        self.load_config()?;
        let kind = crate::ProviderKind::parse(self.cfg_str("provider").unwrap_or(RESPONSES));
        match kind {
            Some(kind) => self.provider = providers::get(kind),
            None => {
                let name = self.cfg_str("provider").unwrap_or(RESPONSES).to_string();
                self.notify(&format!("[harness] unknown provider {name}; using openai-responses."));
                self.provider = providers::get(crate::ProviderKind::Responses);
            }
        }
        self.load_prompt()?;
        if resumed {
            self.repair_tool_pairs();
        }
        Ok(resumed)
    }
}

// ---- notes, pairs and accounting --------------------------------------------------------------------------------- //

/// The stand-in result of a tool call the process never returned.
pub const NO_RESULT: &str = "[harness] this tool call has no result: the agent process stopped before it returned";

impl Agent {
    /// A harness note to the model: a developer message, on Claude a mid-conversation system message where the model
    /// takes one (else user text), on Chat Completions user text.
    pub fn append_note(&mut self, text: &str) {
        let provider = std::mem::replace(&mut self.provider, providers::get(crate::ProviderKind::Responses));
        provider.add_note(self, text);
        self.provider = provider;
    }

    /// Append the queued notes as one note.
    pub fn flush_notes(&mut self) {
        if !self.notes.is_empty() {
            let text = self.notes.join("\n");
            self.notes.clear();
            self.append_note(&text);
        }
    }

    /// Give tool calls left without a result (a crash mid-turn) an error result, so the next request is valid.
    pub fn repair_tool_pairs(&mut self) -> usize {
        let added = self.provider.pair_calls(&mut self.items, NO_RESULT);
        if added > 0 {
            self.notes.push(format!(
                "[harness] {added} tool call(s) had no result because the agent process stopped before they \
returned; each got an error result. Re-run them if still needed."
            ));
            self.journal(
                "tool_result_repair",
                Map::from_iter([("added".to_string(), json!(added))]),
            );
            let _ = self.save_transcript(true);
            let _ = self.save_meta();
        }
        added
    }

    /// A response that a safety classifier stopped ends the turn: none of it is kept or run, and the request is not
    /// retried or sent to another model. Returns what the person is told, or None when it is not a refusal.
    pub fn handle_refusal(&mut self, resp: &Value) -> Option<String> {
        let mut details = resp.get("refusal").cloned().filter(|d| !d.is_null());
        if details.is_none() {
            if let Some(output) = resp.get("output").and_then(Value::as_array) {
                for item in output {
                    if item.get("type").and_then(Value::as_str) == Some("message")
                        && item
                            .get("content")
                            .and_then(Value::as_array)
                            .map(|parts| {
                                parts
                                    .iter()
                                    .any(|p| p.get("type").and_then(Value::as_str) == Some("refusal"))
                            })
                            .unwrap_or(false)
                    {
                        details = Some(json!({"type": "refusal"}));
                        break;
                    }
                }
            }
        }
        let details = details?;
        let category = details.get("category").and_then(Value::as_str).map(str::to_string);
        let discarded = resp
            .get("output")
            .and_then(Value::as_array)
            .map(|o| o.len())
            .unwrap_or(0);
        self.journal(
            "refusal",
            Map::from_iter([
                ("details".to_string(), details.clone()),
                ("discarded_blocks".to_string(), json!(discarded)),
            ]),
        );
        let req = *lock_unpoison(&self.req);
        if let Some(n) = req {
            self.trace_note(
                Some(n),
                "refusal",
                Map::from_iter([
                    (
                        "category".to_string(),
                        category.clone().map(Value::from).unwrap_or(Value::Null),
                    ),
                    ("discarded_blocks".to_string(), json!(discarded)),
                ]),
            );
            self.flush_trace();
        }
        let model = self.cfg_str("model").unwrap_or_default().to_string();
        self.log(&format!(
            "classifier refusal [{}] on {model}: stopped",
            category.as_deref().unwrap_or("unknown")
        ));
        Some(format!(
            "the model's safety classifier declined this turn{}; nothing from that response was kept or run",
            category.as_deref().map(|c| format!(" ({c})")).unwrap_or_default()
        ))
    }

    /// Count one response into the session's counters.
    pub fn account(&mut self, resp: &Value) {
        let usage = resp.get("usage").cloned().unwrap_or(json!({}));
        let num = |v: Option<&Value>| v.and_then(Value::as_i64).unwrap_or(0);
        let input = num(usage.get("input_tokens"));
        let details = usage.get("input_tokens_details").cloned().unwrap_or(json!({}));
        let cached = num(details.get("cached_tokens"));
        let written = num(details.get("cache_write_tokens"));
        let written_1h = num(details.get("cache_write_1h_tokens"));
        let output = num(usage.get("output_tokens"));
        let reasoning = num(usage
            .get("output_tokens_details")
            .and_then(|d| d.get("reasoning_tokens")));
        let mut meta = self.meta.clone();
        add_cost(&mut meta, call_cost(&self.cfg, &usage));
        // Counters stay integers, so meta.json reads like the Python runtime's.
        let mut bump = |key: &str, by: i64| {
            let current = meta.get(key).and_then(Value::as_i64).unwrap_or(0);
            meta.insert(key.to_string(), json!(current + by));
        };
        bump("input_tokens", input);
        bump("cached_tokens", cached);
        bump("cache_write_tokens", written);
        bump("output_tokens", output);
        bump("reasoning_tokens", reasoning);
        meta.insert(
            "model_calls".into(),
            json!(meta.get("model_calls").and_then(Value::as_i64).unwrap_or(0) + 1),
        );
        let context = resp
            .get("_provider_context_tokens")
            .and_then(Value::as_i64)
            .filter(|c| *c > 0);
        meta.insert("last_context_tokens".into(), json!(context.unwrap_or(input)));
        let latency = resp.get("_latency_s").and_then(Value::as_f64).unwrap_or(0.0);
        let latency_total = meta.get("model_latency_s").and_then(Value::as_f64).unwrap_or(0.0) + latency;
        meta.insert("model_latency_s".into(), json!((latency_total * 10.0).round() / 10.0));
        self.meta = meta;
        self.context_est = None;
        self.refresh_live_meta();
        let model = self.cfg_str("model").unwrap_or_default().to_string();
        self.journal(
            "model_call",
            Map::from_iter([
                (
                    "request".to_string(),
                    lock_unpoison(&self.req).map(Value::from).unwrap_or(Value::Null),
                ),
                ("model".to_string(), resp.get("model").cloned().unwrap_or(Value::Null)),
                ("request_model".to_string(), json!(model)),
                ("status".to_string(), resp.get("status").cloned().unwrap_or(Value::Null)),
                ("input_tokens".to_string(), json!(input)),
                ("cached_tokens".to_string(), json!(cached)),
                ("cache_write_tokens".to_string(), json!(written)),
                ("cache_write_1h_tokens".to_string(), json!(written_1h)),
                ("output_tokens".to_string(), json!(output)),
                ("reasoning_tokens".to_string(), json!(reasoning)),
                ("latency_s".to_string(), json!((latency * 10.0).round() / 10.0)),
                (
                    "incomplete".to_string(),
                    resp.get("incomplete_details").cloned().unwrap_or(Value::Null),
                ),
            ]),
        );
    }

    /// Count a prompt-cache refresh: it is not a model call, and a refresh that missed the cache is not worth
    /// another (Python's `account(..., keepalive=True)`).
    pub fn account_keepalive(&mut self, usage: &Value) {
        let input = usage.get("input_tokens").and_then(Value::as_i64).unwrap_or(0);
        let details = usage.get("input_tokens_details").cloned().unwrap_or(json!({}));
        let cached = details.get("cached_tokens").and_then(Value::as_i64).unwrap_or(0);
        let written = details.get("cache_write_tokens").and_then(Value::as_i64).unwrap_or(0);
        let written_1h = details
            .get("cache_write_1h_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let output = usage.get("output_tokens").and_then(Value::as_i64).unwrap_or(0);
        let cached_before = self.last_cache_tokens.load(std::sync::atomic::Ordering::SeqCst);
        let hit = cached >= cached_before && written == 0 && output == 0;
        if !hit {
            *self.last_wire_slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
            self.last_wire = None;
        }
        let mut meta = self.meta.clone();
        add_cost(&mut meta, call_cost(&self.cfg, usage));
        let mut bump = |key: &str, by: i64| {
            let current = meta.get(key).and_then(Value::as_i64).unwrap_or(0);
            meta.insert(key.to_string(), json!(current + by));
        };
        bump("input_tokens", input);
        bump("cached_tokens", cached);
        bump("cache_write_tokens", written);
        bump("output_tokens", output);
        bump("cache_keepalives", 1);
        self.meta = meta;
        self.refresh_live_meta();
        self.journal(
            "cache_keepalive",
            Map::from_iter([
                ("ok".to_string(), json!(true)),
                ("hit".to_string(), json!(hit)),
                ("input_tokens".to_string(), json!(input)),
                ("cached_tokens".to_string(), json!(cached)),
                ("cache_write_tokens".to_string(), json!(written)),
                ("cache_write_1h_tokens".to_string(), json!(written_1h)),
                ("output_tokens".to_string(), json!(output)),
            ]),
        );
    }

    /// The one-line status appended after each turn.
    pub fn status_line(&self) -> String {
        let m = &self.meta;
        let get = |key: &str| m.get(key).cloned().unwrap_or(json!(0));
        let window = self
            .cfg
            .get("context_window")
            .and_then(Value::as_i64)
            .map(|w| format!(" / {}", thousands(w)))
            .unwrap_or_default();
        let cost = m
            .get("spent_usd")
            .and_then(Value::as_f64)
            .map(|spent| format!(" | ${spent:.2}"))
            .unwrap_or_default();
        let used = get("last_context_tokens").as_i64().unwrap_or(0);
        let t0 = get("t0").as_f64().unwrap_or(0.0);
        format!(
            "[harness] turn {} | context {}{window} tokens | total in {} (cached {}) out {}{cost} | {:.1} min elapsed",
            get("turn").as_i64().unwrap_or(0),
            thousands(used),
            thousands(get("input_tokens").as_i64().unwrap_or(0)),
            thousands(get("cached_tokens").as_i64().unwrap_or(0)),
            thousands(get("output_tokens").as_i64().unwrap_or(0)),
            (now() - t0) / 60.0
        )
    }

    /// Write the result and finish the run.
    pub fn finish(&mut self, status: &str, summary: &str) -> Result<()> {
        self.meta.insert("status".into(), json!(status));
        self.meta.insert("finish_summary".into(), json!(summary));
        std::fs::write(self.log_dir.join("result.md"), format!("# {status}\n\n{summary}\n"))?;
        self.journal(
            "finish",
            Map::from_iter([
                ("status".to_string(), json!(status)),
                (
                    "summary".to_string(),
                    json!(summary.chars().take(2000).collect::<String>()),
                ),
            ]),
        );
        self.save_transcript(true)?;
        self.save_meta()?;
        let turns = self.meta.get("turn").and_then(Value::as_i64).unwrap_or(0);
        self.log(&format!("finished: {status} after {turns} turns"));
        Ok(())
    }

    /// Headless: work on task.md until the model replies without a tool call or a stop condition is reached.
    /// Returns the process exit code.
    pub fn run(&mut self) -> Result<i32> {
        self.lock()?;
        let outcome = (|| -> Result<i32> {
            let resumed = self.start()?;
            if !resumed {
                let task_path = self.h.join("task.md");
                let task = std::fs::read_to_string(&task_path).unwrap_or_else(|_| "No task given.".to_string());
                self.items = vec![self.provider.user(vec![json!({"type": "input_text", "text": task})])];
                self.save_transcript(true)?;
                let model = self.cfg_str("model").unwrap_or_default().to_string();
                let effort = self.cfg_str("reasoning_effort").unwrap_or_default().to_string();
                let api = self.cfg_str("api_base").unwrap_or_default().to_string();
                self.log(&format!("start: model={model} effort={effort} api={api}"));
            } else {
                let turn = self.meta.get("turn").and_then(Value::as_i64).unwrap_or(0);
                self.log(&format!("resumed at turn {turn} ({} items)", self.items.len()));
            }
            let (status, summary) = self.run_turn(false)?;
            self.finish(&status, &summary)?;
            Ok(if matches!(status.as_str(), "error" | "stopped_usage_limit") {
                1
            } else {
                0
            })
        })();
        self.unlock();
        outcome
    }

    /// Interactive, between turns: something the person shares without asking for a turn (e.g. `!command`).
    pub fn add_user_context(&mut self, text: &str) -> Result<()> {
        // Locked: unlocked, this save could land inside another process's turn and replace what it had written.
        self.lock()?;
        self.sync();
        self.load_transcript_if_edited("between turns");
        let message = self.provider.user(vec![json!({"type": "input_text", "text": text})]);
        self.items.push(message);
        self.journal(
            "user",
            Map::from_iter([
                ("text".to_string(), json!(text)),
                ("context_only".to_string(), json!(true)),
            ]),
        );
        let result = self.save_transcript(true);
        self.unlock();
        result
    }

    /// Add the person's message (and any images) and run one turn. Returns (status, summary or reply).
    pub fn submit(&mut self, text: &str, images: Option<Vec<Value>>, clear_cancel: bool) -> Result<TurnOutcome> {
        self.submit_with(text, images, clear_cancel, true)
    }

    /// Like [`Agent::submit`], with `interactive` false for a headless run in a resumable session.
    pub fn submit_with(
        &mut self,
        text: &str,
        images: Option<Vec<Value>>,
        clear_cancel: bool,
        interactive: bool,
    ) -> Result<TurnOutcome> {
        self.lock()?;
        let images = images.unwrap_or_default();
        let outcome = (|| -> Result<TurnOutcome> {
            self.sync();
            if clear_cancel {
                self.reset_cancel();
            }
            self.check_cancel()?;
            self.load_transcript_if_edited("between turns");
            self.flush_notes();
            let mut parts = vec![json!({"type": "input_text", "text": text})];
            parts.extend(images.iter().cloned());
            let message = self.provider.user(parts);
            self.items.push(message);
            self.journal(
                "user",
                Map::from_iter([
                    ("text".to_string(), json!(text)),
                    ("images".to_string(), json!(images.len())),
                ]),
            );
            self.meta.insert("status".into(), json!("running"));
            self.save_transcript(true)?;
            let (mut status, summary) = self.run_turn(interactive)?;
            if status == "done" {
                // A headless follow-up still replies within a resumable session.
                status = "replied".to_string();
            }
            Ok((status, summary))
        })();
        match outcome {
            Ok((status, summary)) => {
                let idle = matches!(status.as_str(), "replied" | "done");
                self.meta
                    .insert("status".into(), json!(if idle { "idle" } else { status.as_str() }));
                self.meta
                    .insert("finish_summary".into(), if idle { Value::Null } else { json!(summary) });
                if status == "error" {
                    self.journal(
                        "turn_end",
                        Map::from_iter([
                            ("status".to_string(), json!(status)),
                            ("summary".to_string(), json!(summary)),
                        ]),
                    );
                }
                let _ = self.save_meta();
                self.unlock();
                Ok((status, summary))
            }
            Err(err) => {
                // Saved while the lock is still held: once it is free another process may start a turn, and a save
                // from here after that would put this process's older transcript over that turn's.
                match &err {
                    RuntimeError::Cancelled => {
                        let interrupted = self.interrupted();
                        self.unlock();
                        interrupted?;
                        Err(RuntimeError::Cancelled)
                    }
                    _ => {
                        self.unlock();
                        Err(err)
                    }
                }
            }
        }
    }

    /// The person stopped the turn. Close tool calls left without a result so the transcript stays valid.
    pub fn interrupted(&mut self) -> Result<()> {
        let open = self.provider.open_calls(&self.items);
        for call_id in open {
            let result = self
                .provider
                .tool_result(Some(&call_id), "[interrupted by the user before this finished]");
            self.items.push(result);
        }
        self.notes
            .push("[harness] the user interrupted your previous turn.".to_string());
        self.journal("interrupt", Map::new());
        self.meta.insert("status".into(), json!("idle"));
        self.reset_cancel();
        self.save_transcript(true)?;
        self.save_meta()
    }

    /// Call the model and run its tools until the turn ends; returns (status, summary).
    ///
    /// A turn ends when the model replies without a tool call (summary = the reply; status "done" headless,
    /// "replied" interactive) or a stop condition is reached.
    pub fn run_turn(&mut self, interactive: bool) -> Result<TurnOutcome> {
        let outcome = self.turn_loop(interactive);
        // The person may take hours to answer, and change their setup meanwhile.
        self.next_shell = None;
        outcome
    }

    fn turn_loop(&mut self, interactive: bool) -> Result<TurnOutcome> {
        // A session can move between an interactive interface and a headless script.
        self.interactive = interactive;
        let start_turn = self.meta.get("turn").and_then(Value::as_i64).unwrap_or(0);
        let mut empty_replies = 0;
        let mut progress = if self
            .cfg
            .get("progress_updates")
            .map(|p| p == &Value::Bool(true))
            .unwrap_or(false)
        {
            Some(Reminder::new())
        } else {
            None
        };
        // The transcript and pending-edit flag from before a compaction, while the compacted continuation is unproven.
        let mut rollback: Option<(Vec<Value>, bool)> = None;
        loop {
            let max_turns = self
                .cfg
                .get("max_turns")
                .and_then(Value::as_i64)
                .unwrap_or(1_000_000_000);
            let turn = self.meta.get("turn").and_then(Value::as_i64).unwrap_or(0);
            if turn - start_turn >= max_turns {
                let configured = self.cfg.get("max_turns").cloned().unwrap_or(Value::Null);
                return Ok(("stopped_max_turns".into(), format!("max_turns={configured} reached")));
            }
            self.check_cancel()?;
            self.load_transcript_if_edited("before the call");
            // Older histories and offline edits may still refer to local files. Freeze them before the first send.
            if let Some(frozen) = imagefiles::capture_changed(self) {
                self.items = frozen;
                self.save_transcript(true)?;
            }
            self.flush_notes();
            for (text, images) in self.take_pending(None) {
                let mut parts = vec![json!({"type": "input_text", "text": text})];
                parts.extend(images.iter().cloned());
                let message = self.provider.user(parts);
                self.items.push(message.clone());
                if let Some((items, _)) = rollback.as_mut() {
                    // A message arrived while the forced summary was running.
                    items.push(message);
                }
                self.journal(
                    "user",
                    Map::from_iter([
                        ("text".to_string(), json!(text)),
                        ("queued".to_string(), json!(true)),
                        ("images".to_string(), json!(images.len())),
                    ]),
                );
                self.refresh_live();
                self.emit(
                    "delivered",
                    Map::from_iter([("text".to_string(), json!(text)), ("images".to_string(), json!(images))]),
                );
            }
            let turn = self.meta.get("turn").and_then(Value::as_i64).unwrap_or(0) + 1;
            self.meta.insert("turn".into(), json!(turn));
            if rollback.is_none() {
                rollback = self.compact_for_turn(false)?;
            }
            if let Some(progress) = progress.as_mut() {
                if let Some(note) = progress.note() {
                    let count = progress.sent;
                    self.append_note(note);
                    self.journal(
                        "progress_reminder",
                        Map::from_iter([("count".to_string(), json!(count))]),
                    );
                    self.save_transcript(true)?;
                }
            }
            let turn = self.meta.get("turn").and_then(Value::as_i64).unwrap_or(0);
            self.refresh_live();
            self.prepare_shell();
            self.emit("model_call", Map::from_iter([("turn".to_string(), json!(turn))]));
            let checkpoint = if compaction::settings(&self.cfg)
                .get("enabled")
                .map(|e| e == &Value::Bool(true))
                .unwrap_or(false)
            {
                Some(compaction::usage_checkpoint(self))
            } else {
                None
            };
            let resp = match self.call_model() {
                Ok(resp) => resp,
                Err(RuntimeError::Model {
                    status,
                    message: body,
                    code,
                    retried_s,
                    ..
                }) => {
                    let exc = ModelError {
                        status: status.unwrap_or(0),
                        body,
                        code,
                        retried_s,
                    };
                    if let Some(text) = self.recover_from(exc, &mut rollback)? {
                        return Ok(text);
                    }
                    continue;
                }
                Err(RuntimeError::NeedLogin(message)) => return Ok(("error".into(), message)),
                Err(RuntimeError::Cancelled) => return Err(RuntimeError::Cancelled),
                Err(err) => return Ok(("error".into(), err.to_string())),
            };
            self.edited_pending = false; // the API accepted what we sent
            self.account(&resp);
            rollback = None;
            if let Some(checkpoint) = checkpoint {
                let tokens = self.meta.get("last_context_tokens").cloned().unwrap_or(json!(0));
                let mut entry = checkpoint.as_object().cloned().unwrap_or_default();
                entry.insert("tokens".into(), tokens);
                self.meta.insert("compaction_usage".into(), Value::Object(entry));
            }
            if let Some(refused) = self.handle_refusal(&resp) {
                self.save_transcript(true)?;
                self.save_meta()?;
                return Ok(("stopped_refusal".into(), refused));
            }
            let keep_reasoning = self.cfg_truthy("keep_reasoning_items", true);
            let (new_items, calls, reply) = self.provider.digest(&resp, keep_reasoning);
            let incomplete = resp.get("status").and_then(Value::as_str) == Some("incomplete");
            if calls.is_empty() && reply.trim().is_empty() && !incomplete {
                // A completed API request can still contain no answer. Retry without adding empty assistant turns
                // or extra harness notes to the context; the trace and usage keep every attempt.
                empty_replies += 1;
                let users: Vec<Value> = new_items
                    .iter()
                    .filter(|item| item.get("role").and_then(Value::as_str) == Some("user"))
                    .cloned()
                    .collect();
                self.items.extend(users);
                self.save_transcript(true)?;
                self.save_meta()?;
                if empty_replies >= 3 {
                    return Ok((
                        "error".into(),
                        "the model returned no assistant text or tool calls in 3 consecutive responses; no final \
answer was received"
                            .into(),
                    ));
                }
                self.log(&format!(
                    "model returned no assistant text or tool calls; retrying in {}s ({empty_replies}/2)",
                    py_num(RETRY_DELAY_S)
                ));
                self.emit(
                    "retry",
                    Map::from_iter([
                        ("reason".to_string(), json!("the model sent an empty reply")),
                        ("status".to_string(), Value::Null),
                        ("wait_s".to_string(), json!(RETRY_DELAY_S)),
                        ("attempt".to_string(), json!(empty_replies)),
                        ("max_retries".to_string(), json!(2)),
                        ("layer".to_string(), json!("empty")),
                    ]),
                );
                self.sleep(RETRY_DELAY_S)?;
                continue;
            }
            empty_replies = 0;
            if !reply.is_empty() && !self.text_streamed.load(Ordering::SeqCst) {
                // The service sent the reply in one piece; displays draw replies from the stream.
                self.on_stream_shared("response.output_text.delta", &json!({"delta": reply}));
            }
            if let Some(progress) = progress.as_mut() {
                progress.observe(&reply);
            }
            self.items.extend(new_items);
            self.refresh_live();
            if incomplete {
                let details = resp.get("incomplete_details").cloned().unwrap_or(Value::Null);
                self.notes.push(format!(
                    "[harness] the model response was cut off: {}",
                    crate::support::python_json(&details, false, true, true)
                ));
            }
            if !reply.is_empty() {
                self.journal("assistant", Map::from_iter([("text".to_string(), json!(reply))]));
            }
            if let Some(transformations) = resp.get("input_transformations").filter(|t| providers::truthy(t)) {
                self.journal(
                    "input_transformations",
                    Map::from_iter([("entries".to_string(), transformations.clone())]),
                );
            }
            let call_count = calls.len();
            let calls_were_empty = calls.is_empty();
            for (k, call) in calls.into_iter().enumerate() {
                let k = k + 1;
                self.check_cancel()?;
                let name = call.name.clone().unwrap_or_default();
                let args: Value = match serde_json::from_str(&call.arguments) {
                    Ok(args) => args,
                    Err(err) => {
                        let result = format!("{name}: arguments are not valid JSON ({err})");
                        self.finish_call(&call, &name, json!({}), &result)?;
                        continue;
                    }
                };
                let invalid = call.invalid.clone().or_else(|| invalid_arguments(Some(&name), &args));
                let n = self.meta.get("tool_calls").and_then(Value::as_i64).unwrap_or(0) + 1;
                self.meta.insert("tool_calls".into(), json!(n));
                self.journal(
                    "tool_call",
                    Map::from_iter([
                        ("tool".to_string(), json!(name)),
                        (
                            "args".to_string(),
                            json!(crate::support::python_json(&args, false, true, true)),
                        ),
                    ]),
                );
                let output = if name == "bash" && invalid.is_none() {
                    Some(self.out_path(k).to_string_lossy().into_owned())
                } else {
                    None
                };
                self.emit(
                    "tool_start",
                    Map::from_iter([
                        ("name".to_string(), json!(name)),
                        ("args".to_string(), args.clone()),
                        ("output".to_string(), output.map(Value::from).unwrap_or(Value::Null)),
                    ]),
                );
                let result = match invalid {
                    Some(reason) => reason,
                    None => {
                        let outcome = if name == "bash" {
                            self.tool_bash(&args, k)
                        } else {
                            Ok(format!("unknown tool {name}"))
                        };
                        match outcome {
                            Ok(text) => text,
                            Err(RuntimeError::Cancelled) => return Err(RuntimeError::Cancelled),
                            Err(err) => {
                                let text = format!("{name}: the tool call failed ({err})");
                                self.journal(
                                    "tool_error",
                                    Map::from_iter([
                                        ("tool".to_string(), json!(name)),
                                        ("error".to_string(), json!(text.chars().take(3000).collect::<String>())),
                                    ]),
                                );
                                text
                            }
                        }
                    }
                };
                self.items
                    .push(self.provider.tool_result(call.call_id.as_deref(), &result));
                self.refresh_live();
                self.emit(
                    "tool_end",
                    Map::from_iter([
                        ("name".to_string(), json!(name)),
                        ("args".to_string(), args),
                        ("result".to_string(), json!(result)),
                    ]),
                );
            }
            self.load_transcript_if_edited("mid-turn");
            self.flush_notes(); // so transcript.json is exactly what the next call sends
            if self.cfg_truthy("status_line", true) {
                let line = self.status_line();
                self.append_note(&line);
            }
            self.save_transcript(true)?;
            self.save_meta()?;
            let line = self.status_line();
            let shown = line.strip_prefix("[harness] ").unwrap_or(&line).to_string();
            self.log(&format!(
                "{shown} | {call_count} tool calls | {} items",
                self.items.len()
            ));
            // A reply cut off by the output limit is not the model's decision to stop: it gets another call.
            if calls_were_empty && !incomplete {
                return Ok((if interactive { "replied".into() } else { "done".into() }, reply));
            }
        }
    }

    /// Append a tool result for a call whose arguments could not be read.
    fn finish_call(&mut self, call: &ToolCall, name: &str, args: Value, result: &str) -> Result<()> {
        self.journal(
            "tool_call",
            Map::from_iter([
                ("tool".to_string(), json!(name)),
                ("args".to_string(), json!(crate::support::json_text(&args))),
            ]),
        );
        self.items
            .push(self.provider.tool_result(call.call_id.as_deref(), result));
        self.refresh_live();
        Ok(())
    }

    /// The recoveries after a failed model call: transcript revert, tool pairs, images, reasoning, overflow,
    /// usage limit. Returns `Some((status, summary))` when the turn ends, None to continue the loop.
    fn recover_from(
        &mut self,
        exc: ModelError,
        rollback: &mut Option<(Vec<Value>, bool)>,
    ) -> Result<Option<TurnOutcome>> {
        static EFFORT_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
        let effort_error = exc.status == 400
            && EFFORT_RE
                .get_or_init(|| regex::Regex::new(r"(?i)\beffort\b|\breasoning_effort\b").expect("valid regex"))
                .is_match(&exc.body);
        if effort_error {
            return Ok(Some(("error".into(), self.failure_text(&exc))));
        }
        if compaction::overflow(Some(exc.status), exc.code.as_deref(), &exc.body) {
            if rollback.is_none() {
                *rollback = self.compact_for_turn(true)?;
                if rollback.is_some() {
                    return Ok(None);
                }
            }
            let window = self
                .cfg
                .get("context_window")
                .and_then(Value::as_i64)
                .map(|w| format!(" of {}", thousands(w)))
                .unwrap_or_default();
            let last = self
                .meta
                .get("last_context_tokens")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            return Ok(Some((
                "context_full".into(),
                format!(
                    "the context no longer fits the model's window{window} tokens (last request: {} tokens before this turn)",
                    thousands(last)
                ),
            )));
        }
        if let Some((items, edited)) = rollback.take() {
            if exc.rejects_transcript_edit() {
                // Retrying the restored, over-threshold history would pay for the same summary again.
                self.items = items;
                self.edited_pending = edited;
                self.context_est = Some(compaction::context_tokens(self));
                self.journal(
                    "transcript_revert",
                    Map::from_iter([
                        ("reason".to_string(), json!("compaction")),
                        (
                            "error".to_string(),
                            json!(exc.body.chars().take(1500).collect::<String>()),
                        ),
                    ]),
                );
                self.save_transcript(true)?;
                self.save_meta()?;
                return Ok(Some((
                    "error".into(),
                    format!(
                        "The service rejected the compacted conversation. Restored the original and stopped to avoid \
repeated summary charges. {}",
                        self.failure_text(&exc)
                    ),
                )));
            }
            *rollback = Some((items, edited));
        }
        let last_good = self.state_dir.join("transcript.last_good.json");
        if self.edited_pending && exc.rejects_transcript_edit() && last_good.is_file() {
            if let Some(items) = std::fs::read(&last_good)
                .ok()
                .and_then(|b| Self::transcript_items(&b).ok())
            {
                self.items = items;
                let reason = if matches!(exc.status, 400 | 422) {
                    format!("HTTP {}", exc.status)
                } else {
                    "stream validation".into()
                };
                let body: String = exc.body.chars().take(1500).collect();
                self.append_note(&format!(
                    "[harness] the API rejected your edited transcript ({reason}); the last accepted transcript was \
restored. Error: {body}"
                ));
                self.journal(
                    "transcript_revert",
                    Map::from_iter([("error".to_string(), json!(body))]),
                );
                self.edited_pending = false;
                self.save_transcript(true)?;
                self.save_meta()?;
                return Ok(None);
            }
        }
        if exc.status == 400 && unpaired().is_match(&exc.body) && self.repair_tool_pairs() > 0 {
            return Ok(None);
        }
        static IMAGE_WORD_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
        let image_word = IMAGE_WORD_RE
            .get_or_init(|| regex::Regex::new(r"(?i)\b(?:image|vision|multimodal)\b").expect("valid regex"))
            .is_match(&exc.body);
        let image_rejected = (matches!(exc.status, 400 | 422) && (image_word || image_input_error(&exc.body)))
            || (exc.status == 200 && image_input_error(&exc.body));
        if image_rejected && self.provider.strip_images(&mut self.items) > 0 {
            if matches!(exc.status, 400 | 422) {
                let body: String = exc.body.chars().take(1000).collect();
                self.append_note(&format!(
                    "[harness] the API rejected an attached image (HTTP {}), so every image attached so far was \
removed from your transcript. Inspect such files with bash before viewing them. Error: {body}",
                    exc.status
                ));
            }
            self.journal(
                "image_strip",
                Map::from_iter([(
                    "error".to_string(),
                    json!(exc.body.chars().take(1000).collect::<String>()),
                )]),
            );
            self.save_transcript(true)?;
            self.save_meta()?;
            return Ok(None);
        }
        static REASONING_WORD_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
        let reasoning_word = REASONING_WORD_RE
            .get_or_init(|| {
                regex::Regex::new(r"(?i)reasoning|encrypted|thinking|signature|thought").expect("valid regex")
            })
            .is_match(&exc.body);
        if exc.status == 400 && reasoning_word && self.provider.strip_reasoning(&mut self.items) > 0 {
            let body: String = exc.body.chars().take(1000).collect();
            self.append_note(&format!(
                "[harness] the API rejected earlier reasoning items (HTTP 400), so they were removed from your \
transcript. Error: {body}"
            ));
            self.journal("reasoning_strip", Map::from_iter([("error".to_string(), json!(body))]));
            self.save_transcript(true)?;
            self.save_meta()?;
            return Ok(None);
        }
        if exc.code.as_deref() == Some(USAGE_LIMIT_CODE) {
            return Ok(Some((
                "stopped_usage_limit".into(),
                format!(
                    "Usage limit reached on your ChatGPT plan (or on Drakon's share of it). Manage usage: {}",
                    auth::USAGE_URL
                ),
            )));
        }
        static CONTEXT_WORD_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
        let context_word = exc.code.as_deref() == Some("context_length_exceeded")
            || CONTEXT_WORD_RE
                .get_or_init(|| {
                    regex::Regex::new(
                        r"(?i)context (length|window)|maximum context|prompt is too long|input token count.*exceeds|exceeded the model's context size",
                    )
                    .expect("valid regex")
                })
                .is_match(&exc.body);
        if context_word {
            let window = self
                .cfg
                .get("context_window")
                .and_then(Value::as_i64)
                .map(|w| format!(" of {}", thousands(w)))
                .unwrap_or_default();
            let last = self
                .meta
                .get("last_context_tokens")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            return Ok(Some((
                "context_full".into(),
                format!(
                    "the context no longer fits the model's window{window} tokens (last request: {} tokens before this turn)",
                    thousands(last)
                ),
            )));
        }
        Ok(Some(("error".into(), self.failure_text(&exc))))
    }
}

/// Drive an async operation from synchronous code: on a helper thread inside a runtime (where `block_on` cannot
/// nest), directly otherwise.
///
/// Inside a runtime the *runtime* moves to the helper thread too: a `block_on` on the caller's thread would stop the
/// runtime from making progress (a test's own fake server lives on it), deadlocking both.
pub fn drive<T: Send>(handle: &tokio::runtime::Handle, future: impl std::future::Future<Output = T> + Send) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(_) => {
            let thread_handle = handle.clone();
            std::thread::scope(|scope| {
                scope
                    .spawn(move || thread_handle.block_on(future))
                    .join()
                    .expect("the helper thread")
            })
        }
        Err(_) => handle.block_on(future),
    }
}

/// A number as Python's `{x:g}` prints it: the shortest form, no trailing zeros.
pub fn py_num(value: f64) -> String {
    let text = format!("{value}");
    if text.contains('.') && !text.contains('e') {
        text.trim_end_matches('0').trim_end_matches('.').to_string()
    } else {
        text
    }
}

/// `1234567` -> `1,234,567`, as the status line shows counts.
pub fn thousands(n: i64) -> String {
    let negative = n < 0;
    let digits = n.unsigned_abs().to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    if negative {
        format!("-{out}")
    } else {
        out
    }
}

// ---- tools ------------------------------------------------------------------------------------------------------- //

/// The largest output read whole; larger ones are read from both ends around this.
const OUTPUT_WHOLE: u64 = 4_000_000;
/// The bytes kept from each end of a larger output.
const OUTPUT_END: u64 = 2_000_000;

/// Read at most the size observed after the command exited. A descendant may still be writing the file.
fn read_output(mut file: impl Read + Seek, size: u64, outfile: &Path) -> std::io::Result<Vec<u8>> {
    if size <= OUTPUT_WHOLE {
        let mut raw = Vec::with_capacity(size as usize);
        file.take(size).read_to_end(&mut raw)?;
        return Ok(raw);
    }
    let omitted = size - 2 * OUTPUT_END;
    let marker = format!(
        "\n…[{omitted} bytes omitted here; full output: {}]…\n",
        outfile.display()
    );
    let mut raw = Vec::with_capacity(2 * OUTPUT_END as usize + marker.len());
    file.by_ref().take(OUTPUT_END).read_to_end(&mut raw)?;
    raw.extend_from_slice(marker.as_bytes());
    file.seek(SeekFrom::Start(size - OUTPUT_END))?;
    file.take(OUTPUT_END).read_to_end(&mut raw)?;
    Ok(raw)
}

impl Agent {
    /// Run one bash command, writing its output to log/outputs and returning the (truncated) result for the model.
    pub fn tool_bash(&mut self, args: &Value, k: usize) -> Result<String> {
        // No command before the snapshot it could be undone to.
        if let Some(gate) = self.tools_gate.clone() {
            let (lock, condvar) = &*gate;
            let mut ready = lock_unpoison(lock);
            while !*ready {
                let (guard, _timeout) = condvar
                    .wait_timeout(ready, Duration::from_millis(200))
                    .unwrap_or_else(|e| e.into_inner());
                ready = guard;
                if !*ready {
                    drop(ready);
                    self.check_cancel()?;
                    ready = lock_unpoison(lock);
                }
            }
        }
        let command = args.get("command").and_then(Value::as_str).unwrap_or("").to_string();
        let raw_timeout = match args.get("timeout_s").filter(|t| !t.is_null()) {
            Some(value) => value.clone(),
            None => self
                .cfg
                .get("bash_timeout_s")
                .cloned()
                .filter(providers::truthy)
                .unwrap_or(json!(120)),
        };
        let timeout: i64 = match &raw_timeout {
            Value::Number(n) => n.as_f64().unwrap_or(0.0) as i64,
            Value::String(s) => match s.trim().parse::<f64>() {
                Ok(v) => v as i64,
                Err(_) => {
                    let shown = crate::support::python_json(&raw_timeout, false, true, true);
                    let shown: String = shown.chars().take(200).collect();
                    return Ok(format!(
                        "bash: timeout_s must be a number of seconds, got {shown}; the command was not run"
                    ));
                }
            },
            other => {
                let shown = crate::support::python_json(other, false, true, true);
                let shown: String = shown.chars().take(200).collect();
                return Ok(format!(
                    "bash: timeout_s must be a number of seconds, got {shown}; the command was not run"
                ));
            }
        };
        if !(1..=86400).contains(&timeout) {
            return Ok(format!(
                "bash: timeout_s must be between 1 and 86400 seconds, got {timeout}; the command was not run"
            ));
        }
        let (env, cwd) = self.shell_setting();
        let _ = std::fs::create_dir_all(&cwd);
        let outfile = self.out_path(k);
        if let Some(hook) = self.pre_bash_hook.clone() {
            if let Some(blocked) = hook(&command) {
                return Ok(format!("bash: blocked by hook: {blocked}"));
            }
        }
        let started = Instant::now();
        let prefix = format!("$ {command}\n");
        let ready = self.next_shell.take().filter(|shell| shell.fits(&env, &cwd));
        let mut child = match ready.and_then(|shell| shell.run(&command, &prefix, &outfile)) {
            Some(child) => child,
            None => start_command(&command, &prefix, &outfile, &env, &cwd)?,
        };
        let pid = child.id();
        let leash = crate::leash::hold(pid);
        *lock_unpoison(&self.proc) = Some(pid);
        if self.is_cancelled() {
            kill_group(pid);
        }
        let mut killed = false;
        let rc: i32 = match self.wait_command(&mut child, timeout) {
            Ok(rc) => rc,
            Err(_) => {
                killed = true;
                kill_group(pid);
                child.wait().map(exit_code).unwrap_or(-1)
            }
        };
        drop(leash);
        *lock_unpoison(&self.proc) = None;
        // cancel() killed it: the turn ends, the output is not shown to the model.
        self.check_cancel()?;
        let duration = started.elapsed().as_secs_f64();
        if let Some(hook) = self.post_bash_hook.clone() {
            hook(&command, rc, duration);
        }
        let file = std::fs::File::open(&outfile)?;
        let size = file.metadata()?.len();
        let raw = read_output(file, size, &outfile)?;
        let decoded = String::from_utf8_lossy(&raw);
        let text = decoded.strip_prefix(&prefix).unwrap_or(&decoded);
        let chars = text.chars().count();
        let n = self.meta.get("bash_calls").and_then(Value::as_i64).unwrap_or(0) + 1;
        self.meta.insert("bash_calls".into(), json!(n));
        self.journal(
            "tool_result",
            Map::from_iter([
                ("tool".to_string(), json!("bash")),
                ("exit_code".to_string(), json!(rc)),
                ("killed".to_string(), json!(killed)),
                ("duration_s".to_string(), json!((duration * 10.0).round() / 10.0)),
                ("chars".to_string(), json!(chars)),
                ("output".to_string(), json!(outfile.to_string_lossy())),
            ]),
        );
        let limit = self
            .cfg
            .get("tool_output_max_chars")
            .and_then(Value::as_i64)
            .filter(|n| *n > 0)
            .unwrap_or(40000) as usize;
        let shown = truncate_counted(text, chars, limit, Some(&outfile.to_string_lossy()));
        let tail = if killed {
            format!("[killed after {timeout}s timeout]")
        } else {
            format!("[exit {rc}, {duration:.1}s]")
        };
        Ok(if shown.trim().is_empty() {
            tail
        } else {
            format!("{}\n{tail}", shown.trim_end_matches('\n'))
        })
    }

    /// The environment and the folder of every command.
    fn shell_setting(&self) -> (BTreeMap<String, String>, PathBuf) {
        let env: BTreeMap<String, String> = std::env::vars().collect();
        let mut env = shellenv::filter_env(&env, self.cfg.get("shell_environment_policy"));
        env.insert("DRAKON_SESSION".into(), self.h.to_string_lossy().into_owned());
        (env, PathBuf::from(self.cfg_str("workdir").unwrap_or("/app")))
    }

    /// Have a shell ready for the model's next command.
    fn prepare_shell(&mut self) {
        if self.next_shell.is_none() {
            if let Some(bash) = which("bash") {
                let (env, cwd) = self.shell_setting();
                self.next_shell = ReadyShell::start(&bash, &env, &cwd, self.state_dir.join("next_output.txt"));
            }
        }
    }

    /// Wait for a command, keeping the Anthropic prompt cache warm while it runs when that can pay off.
    fn wait_command(&mut self, child: &mut std::process::Child, timeout: i64) -> Result<i32> {
        let deadline = Instant::now() + Duration::from_secs(timeout.max(0) as u64);
        let interval = self.cfg.get("cache_keepalive_s").and_then(Value::as_f64).unwrap_or(0.0);
        let cacheable =
            !self.keepalive_off && lock_unpoison(&self.last_wire_slot).is_some() && interval > 0.0 && interval < 300.0;
        if !cacheable {
            return wait_with_deadline(child, deadline).map_err(|_| RuntimeError::Other("timeout".into()));
        }
        // A refresh reads the cached context at a tenth of the input rate, and writing it again takes 1.25 times the
        // input rate: past about eleven refreshes they would add up to more than the write they save.
        let cap = self
            .cfg
            .get("cache_keepalive_max")
            .and_then(Value::as_u64)
            .unwrap_or(11);
        for _ in 0..cap {
            let due = self.cache_t0 + Duration::from_secs_f64(interval);
            let left = deadline.saturating_duration_since(Instant::now());
            if self.keepalive_off || lock_unpoison(&self.last_wire_slot).is_none() || due >= Instant::now() + left {
                break;
            }
            match wait_with_deadline(child, due.min(deadline)) {
                Ok(rc) => return Ok(rc),
                // A timeout only means the refresh is due; the command may still be running.
                Err(WaitEnd::Timeout) => {}
            }
            if self.cache_t0.elapsed().as_secs_f64() >= 300.0 {
                // Already expired: refreshing would buy another write.
                break;
            }
            if self.is_cancelled() || Instant::now() >= deadline {
                break;
            }
            if let Err(err) = self.refresh_cache(child, deadline) {
                *lock_unpoison(&self.last_wire_slot) = None;
                self.last_wire = None;
                let kind = match err {
                    RuntimeError::Other(text) => text,
                    other => other.to_string(),
                };
                self.log(&format!("prompt cache keep-alive failed ({kind})"));
            }
        }
        wait_with_deadline(child, deadline).map_err(|_| RuntimeError::Other("timeout".into()))
    }

    /// One prompt-cache refresh during a running command; a stalled request never delays killing the process.
    fn refresh_cache(&mut self, child: &mut std::process::Child, deadline: Instant) -> Result<()> {
        let Some(wire) = self.last_wire_slot.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
            return Ok(());
        };
        let handle = Self::runtime_handle()?;
        let cancel_flag = self.cancel.clone();
        let creds = {
            let cred_fut = self.credentials(false);
            let cancel_flag = cancel_flag.clone();
            let child_ref = &mut *child;
            drive(&handle, async move {
                tokio::pin!(cred_fut);
                loop {
                    if cancel_flag.load(Ordering::SeqCst) || Instant::now() >= deadline {
                        return None;
                    }
                    if matches!(child_ref.try_wait(), Ok(Some(_))) {
                        return None;
                    }
                    let step = deadline
                        .saturating_duration_since(Instant::now())
                        .min(Duration::from_millis(25));
                    tokio::select! {
                        biased;
                        res = &mut cred_fut => return Some(res),
                        _ = tokio::time::sleep(step) => {}
                    }
                }
            })
        };
        let Some(creds) = creds else {
            return Ok(());
        };
        let token = match creds {
            Ok((Some(token), _)) => token,
            _ => {
                *self.last_wire_slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
                self.last_wire = None;
                return Ok(());
            }
        };
        let now_inst = Instant::now();
        self.cache_t0 = now_inst;
        *self.cache_t0_slot.lock().unwrap_or_else(|e| e.into_inner()) = now_inst;
        let usage = {
            let provider = std::mem::replace(&mut self.provider, providers::get(crate::ProviderKind::Responses));
            let agent: &mut dyn AgentHost = self;
            let keepalive_fut = provider.keepalive(agent, &token, &wire);
            let outcome = drive(&handle, async move {
                tokio::pin!(keepalive_fut);
                loop {
                    if cancel_flag.load(Ordering::SeqCst) || Instant::now() >= deadline {
                        return None;
                    }
                    if matches!(child.try_wait(), Ok(Some(_))) {
                        return None;
                    }
                    let step = deadline
                        .saturating_duration_since(Instant::now())
                        .min(Duration::from_millis(25));
                    tokio::select! {
                        biased;
                        res = &mut keepalive_fut => return Some(res),
                        _ = tokio::time::sleep(step) => {}
                    }
                }
            });
            self.provider = provider;
            outcome
        };
        let Some(usage) = usage else {
            // Child exited, deadline expired, or turn was cancelled while keepalive was in flight.
            return Ok(());
        };
        match usage {
            Ok(usage) => {
                self.account_keepalive(&usage);
                Ok(())
            }
            Err(err) => {
                *self.last_wire_slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
                self.last_wire = None;
                let status = err.status();
                if matches!(status, Some(400 | 404 | 422)) {
                    self.keepalive_off = true;
                }
                self.journal(
                    "cache_keepalive",
                    Map::from_iter([
                        ("ok".to_string(), json!(false)),
                        ("status".to_string(), status.map(Value::from).unwrap_or(Value::Null)),
                    ]),
                );
                Ok(())
            }
        }
    }
}

/// Why waiting for a child ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitEnd {
    /// The deadline passed with the command still running.
    Timeout,
}

/// Start *command* in a login shell of its own, with the output in *outfile* after *header*.
fn start_command(
    command: &str,
    header: &str,
    outfile: &Path,
    env: &BTreeMap<String, String>,
    cwd: &Path,
) -> Result<std::process::Child> {
    let shell = which("bash")
        .or_else(|| which("sh"))
        .unwrap_or_else(|| "bash".to_string());
    let mut file = std::fs::File::create(outfile)?;
    file.write_all(header.as_bytes())?;
    file.flush()?;
    let mut command_line = std::process::Command::new(&shell);
    command_line
        .arg("-lc")
        .arg(command)
        .current_dir(cwd)
        // Both output streams share one open file description, as Python's stderr=subprocess.STDOUT does:
        // separate descriptors would write over each other at stale offsets.
        .stdout(std::process::Stdio::from(file.try_clone()?))
        .stderr(std::process::Stdio::from(file))
        .stdin(std::process::Stdio::null())
        .env_clear()
        .envs(env);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Its own process group, so a timeout or cancel kills the command and everything it started.
        command_line.process_group(0);
    }
    Ok(command_line.spawn()?)
}

/// Wait until the child exits or the deadline passes; the exit code on success.
pub fn wait_with_deadline(child: &mut std::process::Child, deadline: Instant) -> std::result::Result<i32, WaitEnd> {
    // Most commands take a few milliseconds: look often at first, then rarely.
    let mut pause = Duration::from_millis(1);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(exit_code(status)),
            Ok(None) => {}
            Err(_) => {
                return child.wait().map(exit_code).map_err(|_| WaitEnd::Timeout);
            }
        }
        if Instant::now() >= deadline {
            return Err(WaitEnd::Timeout);
        }
        std::thread::sleep(pause.min(deadline.saturating_duration_since(Instant::now())));
        pause = (pause * 2).min(Duration::from_millis(20));
    }
}

/// `128 + signal` for a signal death, as a shell reports it.
pub fn exit_code(status: std::process::ExitStatus) -> i32 {
    match status.code() {
        Some(code) => code,
        None => {
            #[cfg(unix)]
            {
                use std::os::unix::process::ExitStatusExt;
                status.signal().map(|s| 128 + s).unwrap_or(-1)
            }
            #[cfg(not(unix))]
            {
                -1
            }
        }
    }
}

/// The first executable named *name* on PATH.
pub fn which(name: &str) -> Option<String> {
    for dir in std::env::var("PATH").unwrap_or_default().split(':') {
        let candidate = Path::new(dir).join(name);
        if candidate.is_file() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if std::fs::metadata(&candidate)
                    .map(|m| m.permissions().mode() & 0o111 != 0)
                    .unwrap_or(false)
                {
                    return Some(candidate.to_string_lossy().into_owned());
                }
            }
            #[cfg(not(unix))]
            {
                return Some(candidate.to_string_lossy().into_owned());
            }
        }
    }
    None
}

// ---- compaction -------------------------------------------------------------------------------------------------- //

impl Agent {
    /// Emit a compaction event to both the journal and the display.
    pub fn compaction_event(&self, kind: &str, fields: Map<String, Value>) {
        self.journal(kind, fields.clone());
        self.emit(kind, fields);
    }

    /// Summarize earlier context into a rolling summary when it is worth it (or when forced at the window's edge).
    /// Returns whether the transcript was replaced.
    pub fn compact_context(&mut self, force: bool) -> Result<bool> {
        Ok(self.compact_for_turn(force)?.is_some())
    }

    /// Only a successful summary needs a rollback copy. The last accepted file may predate queued input or edits.
    fn compact_for_turn(&mut self, force: bool) -> Result<Option<(Vec<Value>, bool)>> {
        let opts = compaction::settings(&self.cfg);
        // Off, compaction is still a last resort at the window's edge: a turn that overflows is lost anyway, and a
        // model that keeps its own context short never gets there. The person's start point is for opting in.
        let limit = if opts.get("enabled").map(|e| e == &Value::Bool(true)).unwrap_or(false) {
            compaction::threshold(&self.cfg, &opts)
        } else {
            let mut adjusted = opts.clone();
            adjusted.insert("threshold_tokens".into(), Value::Null);
            compaction::threshold(&self.cfg, &adjusted)
        };
        if !force && limit.is_none() {
            return Ok(None);
        }
        let before = compaction::context_tokens(self);
        if !force && limit.is_some_and(|limit| before <= limit) {
            return Ok(None);
        }
        let keep = opts.get("keep_recent_tokens").and_then(Value::as_i64).unwrap_or(20000);
        let Some(prepared) = compaction::prepare(&self.items, keep) else {
            return Ok(None);
        };
        self.check_cancel()?;
        let edited = self.edited_pending;
        let original = self.items.clone();
        let last_context = self.meta.get("last_context_tokens").cloned().unwrap_or(json!(0));
        let context_est = self.context_est;
        let original_sha = self.transcript_sha.clone();
        let enabled = opts.get("enabled").map(|e| e == &Value::Bool(true)).unwrap_or(false);
        let reason = if force {
            "overflow"
        } else if enabled {
            "threshold"
        } else {
            "fallback"
        };
        self.emit(
            "compaction_start",
            Map::from_iter([
                ("tokens_before".to_string(), json!(before)),
                ("reason".to_string(), json!(reason)),
            ]),
        );
        let mut summary = String::new();
        // The summary is a request of its own: its settings must not outlive it in the session's config.
        let session_cfg = self.cfg.clone();
        let outcome = (|| -> Result<()> {
            self.compacting = true;
            self.summary_request = true;
            let mut parts: Vec<String> = Vec::new();
            let mut tasks: Vec<(Vec<Value>, String, bool)> = vec![(prepared.history, prepared.previous, false)];
            if !prepared.prefix.is_empty() {
                tasks.push((prepared.prefix, String::new(), true));
            }
            for (messages, previous, split) in tasks {
                if messages.is_empty() {
                    if !previous.is_empty() {
                        parts.push(previous);
                    }
                    continue;
                }
                let content = compaction::prompt(&messages, self.provider.name(), &previous, split);
                let items = vec![self.provider.user(vec![json!({"type": "input_text", "text": content})])];
                let cap = self
                    .cfg
                    .get("max_output_tokens")
                    .and_then(Value::as_i64)
                    .filter(|n| *n > 0)
                    .unwrap_or(16384);
                let window = self.cfg.get("context_window").and_then(Value::as_i64);
                let cap = match window {
                    Some(window) => cap.min(
                        window
                            - compaction::estimate_items(&items)
                            - compaction::estimate(&Value::String(compaction::SYSTEM.to_string()))
                            - 1024,
                    ),
                    None => cap,
                };
                if cap < 256 {
                    return Err(RuntimeError::Other(
                        "not enough context space to generate a summary".into(),
                    ));
                }
                let mut extra = self
                    .cfg
                    .get("request_extra")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                for key in [
                    "tools",
                    "tool_choice",
                    "parallel_tool_calls",
                    "messages",
                    "input",
                    "system",
                    "instructions",
                    "max_tokens",
                    "max_completion_tokens",
                    "max_output_tokens",
                    "response_format",
                    "text",
                ] {
                    extra.remove(key);
                }
                self.summary_items = items;
                self.cfg.insert("max_output_tokens".into(), json!(cap));
                self.cfg.insert("parallel_tool_calls".into(), json!(true));
                self.cfg.insert("request_extra".into(), Value::Object(extra));
                let resp = self.call_model()?;
                self.account(&resp);
                self.meta.insert("last_context_tokens".into(), last_context.clone());
                self.context_est = context_est;
                let (_items, calls, reply) = self.provider.digest(&resp, false);
                let refusal = resp.get("refusal").map(providers::truthy).unwrap_or(false)
                    || resp.get("stop_reason").and_then(Value::as_str) == Some("refusal")
                    || resp
                        .get("output")
                        .and_then(Value::as_array)
                        .map(|items| {
                            items.iter().any(|item| {
                                item.get("content")
                                    .and_then(Value::as_array)
                                    .map(|parts| {
                                        parts
                                            .iter()
                                            .any(|p| p.get("type").and_then(Value::as_str) == Some("refusal"))
                                    })
                                    .unwrap_or(false)
                            })
                        })
                        .unwrap_or(false);
                if resp.get("status").and_then(Value::as_str) != Some("completed")
                    || !calls.is_empty()
                    || reply.trim().is_empty()
                    || refusal
                {
                    return Err(RuntimeError::Other(
                        "the summary was empty, incomplete, refused, or contained tool calls".into(),
                    ));
                }
                let reply = reply.trim();
                parts.push(if split {
                    format!("## Current Task (Early Messages)\n{reply}")
                } else {
                    reply.to_string()
                });
            }
            summary = parts.join("\n\n");
            Ok(())
        })();
        self.compacting = false;
        self.summary_request = false;
        self.summary_items = Vec::new();
        self.cfg = session_cfg;
        self.meta.insert("last_context_tokens".into(), last_context);
        self.context_est = context_est;
        self.save_meta()?;
        if let Err(err) = outcome {
            let text = match &err {
                RuntimeError::Cancelled => return Err(err),
                RuntimeError::Model { .. } => {
                    let model = self.model_error_from(err);
                    self.failure_text(&model)
                }
                other => other.to_string(),
            };
            self.compaction_event(
                "compaction_failed",
                Map::from_iter([("error".to_string(), json!(text))]),
            );
            return Ok(None);
        }
        self.check_cancel()?;
        let marker = self.provider.user(vec![json!({
            "type": "input_text",
            "text": format!("{}{}{}", compaction::PREFIX, summary, compaction::SUFFIX)
        })]);
        let mut kept = prepared.kept;
        if providers::format_of(self.provider.name()) == providers::ANTHROPIC {
            // Thinking is bound to the old prefix. Strip it only on copies: the archive and rollback need the original.
            self.provider.strip_reasoning(&mut kept);
        }
        let mut replacement = vec![marker];
        replacement.extend(kept);
        if summary.is_empty() || compaction::estimate_items(&replacement) >= compaction::estimate_items(&original) {
            self.compaction_event(
                "compaction_failed",
                Map::from_iter([("error".to_string(), json!("the summary would not reduce the context"))]),
            );
            return Ok(None);
        }
        // A concurrent transcript edit must win over the summary of the old version.
        self.load_transcript_if_edited("before the call");
        if self.transcript_sha != original_sha {
            self.compaction_event(
                "compaction_failed",
                Map::from_iter([(
                    "error".to_string(),
                    json!("the transcript changed while summarizing; kept the edit"),
                )]),
            );
            return Ok(None);
        }
        let turn = self.meta.get("turn").and_then(Value::as_i64).unwrap_or(0);
        let archive = self.out_dir.join(format!(
            "compaction-{turn:04}-{}.json",
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        ));
        write_json(&archive, &Transcript { items: &original })?;
        lock_unpoison(&self.queued_trace).push(QueuedTrace::Edit(
            turn,
            "compaction".into(),
            original.clone(),
            replacement.clone(),
        ));
        self.flush_trace();
        self.items = replacement;
        self.request_ends.clear();
        self.meta.remove("compaction_usage");
        self.context_est = Some(compaction::context_tokens(self));
        self.edited_pending = true;
        self.save_transcript(true)?;
        self.save_meta()?;
        self.compaction_event(
            "compaction",
            Map::from_iter([
                ("tokens_before".to_string(), json!(before)),
                (
                    "estimated_tokens_after".to_string(),
                    self.context_est.map(Value::from).unwrap_or(Value::Null),
                ),
                ("old_items".to_string(), json!(original.len())),
                ("new_items".to_string(), json!(self.items.len())),
                ("archive".to_string(), json!(archive.to_string_lossy())),
                ("reason".to_string(), json!(reason)),
                ("fallback".to_string(), json!(!enabled)),
            ]),
        );
        Ok(Some((original, edited)))
    }

    fn model_error_from(&self, err: RuntimeError) -> ModelError {
        match err {
            RuntimeError::Model {
                status,
                message,
                code,
                retried_s,
                ..
            } => ModelError {
                status: status.unwrap_or(0),
                body: message,
                code,
                retried_s,
            },
            other => ModelError::new(0, other.to_string()),
        }
    }

    /// Between turns: move the session to another API, converting the transcript and telling the model.
    pub fn switch_api(&mut self, model: &str, provider_name: &str, settings: Map<String, Value>) -> Result<()> {
        self.load_transcript_if_edited("between turns");
        let old = self.provider.name().to_string();
        let captured = imagefiles::capture(self);
        let Some(items) = providers::convert(&captured, &old, provider_name) else {
            return Err(RuntimeError::Config(format!(
                "a session cannot move from {old} to {provider_name}; start a new one with /new"
            )));
        };
        let before = self.items.len();
        let previous = self.cfg_str("model").unwrap_or_default().to_string();
        self.items = items.clone();
        self.cfg.insert("model".into(), json!(model));
        self.cfg.insert("provider".into(), json!(provider_name));
        for (k, v) in settings {
            self.cfg.insert(k, v);
        }
        self.drop_default_address();
        self.provider = providers::get_named(Some(provider_name)).map_err(RuntimeError::Config)?;
        self.load_prompt()?;
        self.request_ends.clear();
        *self.last_wire_slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.last_wire = None;
        self.context_est = None;
        self.meta.remove("compaction_usage");
        self.keepalive_off = false;
        self.edited_pending = false;
        if before > 0 {
            let format = providers::FORMAT_NAMES
                .iter()
                .find(|(name, _)| *name == provider_name)
                .map(|(_, label)| *label)
                .unwrap_or(provider_name);
            let transcript = self.h.join("transcript.json");
            self.notes.push(format!(
                "[harness] the person switched the model from {previous} to {model}. {} was converted to the {format} \
API format; earlier reasoning could not be carried over.",
                transcript.display()
            ));
            self.flush_notes();
            self.journal(
                "api_switch",
                Map::from_iter([
                    ("model".to_string(), json!(model)),
                    ("before".to_string(), json!(old)),
                    ("after".to_string(), json!(provider_name)),
                    ("items_before".to_string(), json!(before)),
                    ("items_after".to_string(), json!(items.len())),
                ]),
            );
            self.save_transcript(true)?;
            self.save_meta()?;
        }
        self.refresh_live();
        Ok(())
    }
}

#[cfg(test)]
mod summary_probe {
    use super::*;
    use crate::providers::{Digest, PinFuture};

    /// A scripted provider: one streamed Responses reply, then nothing.
    struct Scripted(std::sync::Mutex<Vec<Value>>);

    impl Provider for Scripted {
        fn name(&self) -> &'static str {
            RESPONSES
        }
        fn api_base(&self) -> &str {
            "https://api.openai.com/v1"
        }
        fn api_key_env(&self) -> &str {
            "OPENAI_API_KEY"
        }
        fn image_part(&self) -> &'static str {
            "an input_image part"
        }
        fn user(&self, parts: Vec<Value>) -> Value {
            json!({"type": "message", "role": "user", "content": parts})
        }
        fn note(&self, text: &str) -> Value {
            json!({"type": "message", "role": "developer", "content": [{"type": "input_text", "text": text}]})
        }
        fn add_note(&self, agent: &mut dyn AgentHost, text: &str) {
            agent.push_note_item(self.note(text));
        }
        fn tool_result(&self, call_id: Option<&str>, output: &str) -> Value {
            json!({"type": "function_call_output", "call_id": call_id, "output": output})
        }
        fn digest(&self, resp: &Value, _keep: bool) -> Digest {
            let text = resp
                .get("output")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|i| i.get("content"))
                        .filter_map(Value::as_array)
                        .flatten()
                        .filter_map(|p| p.get("text").and_then(Value::as_str))
                        .collect::<String>()
                })
                .unwrap_or_default();
            (Vec::new(), Vec::new(), text)
        }
        fn open_calls(&self, _items: &[Value]) -> Vec<String> {
            Vec::new()
        }
        fn pair_calls(&self, _items: &mut Vec<Value>, _text: &str) -> usize {
            0
        }
        fn strip_images(&self, _items: &mut Vec<Value>) -> usize {
            0
        }
        fn strip_reasoning(&self, _items: &mut Vec<Value>) -> usize {
            0
        }
        fn send<'a>(
            &'a self,
            _agent: &'a mut dyn AgentHost,
            _token: Option<&str>,
            _kind: &str,
        ) -> PinFuture<'a, std::result::Result<Value, ProviderError>> {
            let next = self.0.lock().unwrap().remove(0);
            Box::pin(async move { Ok(next) })
        }
    }

    #[test]
    fn the_status_line_shows_the_cost_only_while_all_of_it_is_known() {
        let dir = tempfile::tempdir().unwrap();
        let mut agent = Agent::new(dir.path()).unwrap();
        let call = |input: i64, cached: i64, output: i64| {
            json!({"usage": {"input_tokens": input, "output_tokens": output,
                             "input_tokens_details": {"cached_tokens": cached, "cache_write_tokens": 0}}})
        };
        let long = json!([{"above": 200_000, "input": 4, "output": 20, "cache_read": 0.4, "cache_write": 5}]);
        let price = json!({"input": 2, "output": 10, "cache_read": 0.2, "cache_write": 2.5, "long": long});
        agent.cfg.insert("price".into(), price.clone());
        agent.account(&call(100_000, 50_000, 10_000));
        // 50,000 new tokens at $2, 50,000 cached at $0.20 and 10,000 written at $10 per million.
        assert!((agent.meta["spent_usd"].as_f64().unwrap() - 0.21).abs() < 1e-9);
        assert!(
            agent.status_line().contains(" out 10,000 | $0.21 | "),
            "{}",
            agent.status_line()
        );
        // A context over 200,000 tokens is charged at the higher rates, and a cache refresh counts too.
        agent.account(&call(300_000, 100_000, 0));
        assert!(agent.status_line().contains(" | $1.05 | "), "{}", agent.status_line());
        agent.account_keepalive(&call(100_000, 100_000, 0)["usage"]);
        assert!(agent.status_line().contains(" | $1.07 | "), "{}", agent.status_line());
        // One call without a price, and the sum would be too low from then on.
        agent.cfg.insert("price".into(), Value::Null);
        agent.account(&call(1, 0, 1));
        agent.cfg.insert("price".into(), price.clone());
        agent.account(&call(1, 0, 1));
        assert!(!agent.status_line().contains('$'), "{}", agent.status_line());
        // The same for a session that began before Drakon knew prices.
        agent.meta.remove("spent_usd");
        agent.account(&call(1, 0, 1));
        assert!(!agent.status_line().contains('$'), "{}", agent.status_line());
    }

    #[test]
    fn a_call_costs_what_its_tier_and_cache_lifetime_cost() {
        let rates = |input: f64| json!({"input": input, "output": 5.0 * input, "cache_read": 0.1 * input, "cache_write": 1.25 * input});
        let mut price = rates(2.0);
        let mut priority = rates(4.0);
        priority["when"] = json!({"service_tier": "priority"});
        let mut fast = rates(8.0);
        fast["when"] = json!({"speed": "fast"});
        price["modes"] = json!([priority, fast]);
        let cost = |settings: Value, details: Value| {
            let mut cfg = settings.as_object().unwrap().clone();
            cfg.insert("price".into(), price.clone());
            let usage = json!({"input_tokens": 1_000_000, "output_tokens": 0, "input_tokens_details": details});
            call_cost(&cfg, &usage).map(|usd| (usd * 1e6).round() / 1e6)
        };
        // A cache write for five minutes, for an hour, and half of each.
        assert_eq!(cost(json!({}), json!({"cache_write_tokens": 1_000_000})), Some(2.5));
        let hour = json!({"cache_write_tokens": 1_000_000, "cache_write_1h_tokens": 1_000_000});
        assert_eq!(cost(json!({}), hour), Some(4.0));
        let mixed = json!({"cache_write_tokens": 1_000_000, "cache_write_1h_tokens": 500_000});
        assert_eq!(cost(json!({}), mixed), Some(3.25));
        // The tier the session asks for, wherever it is set.
        for (settings, usd) in [
            (json!({"service_tier": null}), Some(2.0)),
            (json!({"service_tier": "default"}), Some(2.0)),
            (json!({"service_tier": "priority"}), Some(4.0)),
            (json!({"request_extra": {"service_tier": "priority"}}), Some(4.0)),
            (json!({"request_extra": {"speed": "fast"}}), Some(8.0)),
            (json!({"service_tier": "flex"}), None),
        ] {
            assert_eq!(cost(settings.clone(), json!({})), usd, "{settings}");
        }
        // A reply without token counts was not free.
        let cfg = Map::from_iter([("price".to_string(), price.clone())]);
        assert_eq!(call_cost(&cfg, &json!({"input_tokens": 0, "output_tokens": 0})), None);
        assert_eq!(call_cost(&cfg, &json!({})), None);
    }

    #[test]
    fn a_cache_refresh_is_counted_but_not_as_a_model_call() {
        let dir = tempfile::tempdir().unwrap();
        let mut agent = Agent::new(dir.path()).unwrap();
        agent.set_last_cache_tokens(10);
        agent.account_keepalive(&json!({
            "input_tokens": 10, "input_tokens_details": {"cached_tokens": 10, "cache_write_tokens": 0},
            "output_tokens": 0,
        }));
        assert_eq!(agent.meta["model_calls"], json!(0));
        assert_eq!(agent.meta["cache_keepalives"], json!(1));
        assert_eq!(agent.meta["cached_tokens"], json!(10));
        assert!(agent.meta.get("cost_usd").is_none() && agent.meta.get("cache_keepalive_cost_usd").is_none());
        let journal = std::fs::read_to_string(dir.path().join("log/journal.jsonl")).unwrap();
        assert!(journal.contains("\"kind\":\"cache_keepalive\""), "{journal}");
        assert!(journal.contains("\"hit\":true"), "{journal}");
        // A refresh that had to write the cache again is a miss, and the prefix is forgotten.
        let wire = json!({"model": "m", "messages": []});
        agent.set_last_wire(Some(wire));
        agent.account_keepalive(&json!({
            "input_tokens": 10, "input_tokens_details": {"cached_tokens": 0, "cache_write_tokens": 10},
            "output_tokens": 0,
        }));
        assert!(agent.last_wire_slot.lock().unwrap().is_none());
        assert_eq!(agent.meta["model_calls"], json!(0));
    }

    #[test]
    fn headless_tool_specs_omit_the_description_argument() {
        let interactive = tool_specs("someone");
        let params = &interactive[0]["parameters"];
        assert_eq!(params["required"], json!(["command", "description"]));
        assert_eq!(params["properties"]["description"]["type"], "string");
        let headless = tool_specs_with("someone", false);
        let params = &headless[0]["parameters"];
        assert_eq!(params["required"], json!(["command"]));
        assert!(params["properties"].get("description").is_none());
        assert_eq!(params["properties"].as_object().unwrap().len(), 2);
    }

    #[test]
    fn the_tool_description_is_the_prompt_text_verbatim() {
        let spec = tool_specs("root");
        let description = spec[0]["parameters"]["properties"]["description"]["description"]
            .as_str()
            .unwrap();
        // The en dash and arrow of the original, not ASCII stand-ins.
        assert!(description.contains("5\u{2013}10 English words"), "{description}");
        assert!(
            description.contains("ls \u{2192} 'List files in current directory'"),
            "{description}"
        );
    }

    #[test]
    fn an_image_part_without_a_base64_comma_keeps_its_length() {
        // `payload.split("base64,", 1)[1] if payload.startswith("data:") else payload` would fail on this; the
        // size is still reported.
        let size = image_size("data:image/png,not-base64");
        assert_eq!(size["kb"], json!("data:image/png,not-base64".len() * 3 / 4 / 1024));
        assert!(!size.contains_key("w"));
    }

    #[test]
    fn a_compaction_leaves_the_session_settings_as_they_were() {
        let dir = tempfile::tempdir().unwrap();
        let mut agent = Agent::new(dir.path()).unwrap();
        agent.log_to_stderr = false;
        agent.prompt = "a prompt".into();
        let old = "an old task with a long history ".repeat(400);
        agent.items = vec![
            json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": old}]}),
            json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "an old answer"}]}),
            json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "a new task"}]}),
        ];
        agent.provider = Box::new(Scripted(std::sync::Mutex::new(vec![json!({
            "status": "completed",
            "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "the summary"}]}],
            "usage": {},
        })])));
        agent.cfg.insert(
            "compaction".into(),
            json!({"enabled": true, "threshold_tokens": 1, "keep_recent_tokens": 1}),
        );
        agent.cfg.insert("request_extra".into(), json!({"temperature": 0}));
        let before = agent.cfg.clone();
        assert!(agent.compact_context(false).unwrap());
        assert_eq!(agent.cfg.get("request_extra"), before.get("request_extra"));
        assert_eq!(agent.cfg.get("max_output_tokens"), before.get("max_output_tokens"));
        assert_eq!(agent.cfg.get("parallel_tool_calls"), before.get("parallel_tool_calls"));
    }

    #[test]
    fn the_summary_path_accepts_a_plain_reply() {
        let dir = tempfile::tempdir().unwrap();
        let mut agent = Agent::new(dir.path()).unwrap();
        agent.log_to_stderr = false;
        agent.prompt = "a prompt".into();
        // The history must be much larger than the summary, as real history is.
        let old = "an old task with a long history ".repeat(400);
        agent.items = vec![
            json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": old}]}),
            json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "an old answer"}]}),
            json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "a new task"}]}),
        ];
        agent.provider = Box::new(Scripted(std::sync::Mutex::new(vec![json!({
            "status": "completed",
            "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "## Goal: the summary"}]}],
            "usage": {},
        })])));
        agent.cfg.insert(
            "compaction".into(),
            json!({"enabled": true, "threshold_tokens": 1, "keep_recent_tokens": 1}),
        );
        let events = agent.attach_events();
        let compacted = agent.compact_context(false).unwrap();
        let seen: Vec<String> = events
            .try_iter()
            .map(|e| format!("{} {:?}", e.kind, e.data.get("error")))
            .collect();
        assert!(compacted, "{seen:?}");
        // The transcript starts with the summary marker, the recent items follow it.
        let first = agent.items[0]["content"][0]["text"].as_str().unwrap();
        assert!(first.starts_with(compaction::PREFIX), "{first}");
        assert!(first.contains("## Goal: the summary"));
        assert!(first.ends_with(compaction::SUFFIX));
        assert_eq!(agent.items.len(), 2);
        // The original is archived under log/outputs and the trace records the edit.
        let archived: Vec<_> = std::fs::read_dir(dir.path().join("log/outputs"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with("compaction-"))
            .collect();
        assert_eq!(archived.len(), 1);
        assert!(agent.edited_pending);
    }

    /// A provider named "anthropic" whose replies are scripted and whose reasoning stripping drops thinking blocks.
    struct AnthropicStub(std::sync::Mutex<Vec<Value>>);

    impl Provider for AnthropicStub {
        fn name(&self) -> &'static str {
            providers::ANTHROPIC
        }
        fn api_base(&self) -> &str {
            "https://api.anthropic.com"
        }
        fn api_key_env(&self) -> &str {
            "ANTHROPIC_API_KEY"
        }
        fn image_part(&self) -> &'static str {
            "an image block"
        }
        fn user(&self, parts: Vec<Value>) -> Value {
            json!({"role": "user", "content": parts})
        }
        fn note(&self, text: &str) -> Value {
            json!({"role": "user", "content": [{"type": "text", "text": text}]})
        }
        fn add_note(&self, agent: &mut dyn AgentHost, text: &str) {
            agent.push_note_item(self.note(text));
        }
        fn tool_result(&self, call_id: Option<&str>, output: &str) -> Value {
            json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": call_id, "content": output}]})
        }
        fn digest(&self, resp: &Value, _keep: bool) -> Digest {
            let text = resp
                .get("output")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|i| i.get("content"))
                        .filter_map(Value::as_array)
                        .flatten()
                        .filter_map(|p| p.get("text").and_then(Value::as_str))
                        .collect::<String>()
                })
                .unwrap_or_default();
            (Vec::new(), Vec::new(), text)
        }
        fn open_calls(&self, _items: &[Value]) -> Vec<String> {
            Vec::new()
        }
        fn pair_calls(&self, _items: &mut Vec<Value>, _text: &str) -> usize {
            0
        }
        fn strip_images(&self, _items: &mut Vec<Value>) -> usize {
            0
        }
        fn strip_reasoning(&self, items: &mut Vec<Value>) -> usize {
            let mut removed = 0;
            for item in items.iter_mut() {
                if item.get("role").and_then(Value::as_str) != Some("assistant") {
                    continue;
                }
                let Some(content) = item.get("content").and_then(Value::as_array).cloned() else {
                    continue;
                };
                let kept: Vec<Value> = content
                    .iter()
                    .filter(|b| {
                        !matches!(
                            b.get("type").and_then(Value::as_str),
                            Some("thinking" | "redacted_thinking")
                        )
                    })
                    .cloned()
                    .collect();
                removed += content.len() - kept.len();
                if let Some(obj) = item.as_object_mut() {
                    obj.insert("content".into(), Value::Array(kept));
                }
            }
            removed
        }
        fn send<'a>(
            &'a self,
            _agent: &'a mut dyn AgentHost,
            _token: Option<&str>,
            _kind: &str,
        ) -> PinFuture<'a, std::result::Result<Value, ProviderError>> {
            let next = self.0.lock().unwrap().remove(0);
            Box::pin(async move { Ok(next) })
        }
    }

    #[test]
    fn compaction_omits_stale_thinking_from_the_continuation_but_keeps_it_in_the_archive() {
        let dir = tempfile::tempdir().unwrap();
        let mut agent = Agent::new(dir.path()).unwrap();
        agent.log_to_stderr = false;
        agent.prompt = "a prompt".into();
        agent.provider = Box::new(AnthropicStub(std::sync::Mutex::new(vec![json!({
            "status": "completed",
            "output": [{"type": "message", "role": "assistant",
                        "content": [{"type": "text", "text": "the summary"}]}],
            "usage": {},
        })])));
        let old = "an old task with a long history ".repeat(400);
        let tool = json!({"type": "tool_use", "id": "call_1", "name": "bash", "input": {"command": "true"}});
        agent.items = vec![
            json!({"role": "user", "content": [{"type": "text", "text": old}]}),
            json!({"role": "assistant", "content": [
                {"type": "thinking", "thinking": "recent", "signature": "old-signature"},
                {"type": "redacted_thinking", "data": "old-redaction"},
                {"type": "text", "text": "progress"},
                tool.clone(),
            ]}),
            json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "call_1", "content": "output".repeat(200)}]}),
        ];
        let original = agent.items.clone();
        agent.cfg.insert(
            "compaction".into(),
            json!({"enabled": true, "threshold_tokens": 1, "keep_recent_tokens": 1}),
        );
        assert!(agent.compact_context(false).unwrap());
        let active = serde_json::to_string(&agent.items).unwrap();
        assert!(!active.contains("old-signature"), "{active}");
        assert!(!active.contains("old-redaction"), "{active}");
        assert!(active.contains("progress"), "{active}");
        let archived: Vec<_> = std::fs::read_dir(dir.path().join("log/outputs"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with("compaction-"))
            .collect();
        assert_eq!(archived.len(), 1);
        let data: Value = serde_json::from_str(&std::fs::read_to_string(archived[0].path()).unwrap()).unwrap();
        assert_eq!(data["items"], json!(original));
    }

    #[test]
    fn settings_from_before_costs_were_removed_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let mut agent = Agent::new(dir.path()).unwrap();
        agent.log_to_stderr = false;
        agent.prompt = "a prompt".into();
        agent.provider = Box::new(Scripted(std::sync::Mutex::new(vec![
            json!({"status": "completed",
                   "output": [{"type": "function_call", "call_id": "c1", "name": "bash",
                               "arguments": "{\"command\":\"true\"}"}],
                   "usage": {"input_tokens": 10, "output_tokens": 1}}),
            json!({"status": "completed",
                   "output": [{"type": "message", "role": "assistant",
                               "content": [{"type": "output_text", "text": "done"}]}],
                   "usage": {"input_tokens": 10, "output_tokens": 1}}),
        ])));
        agent.cfg.insert("model".into(), json!("fake-model"));
        // An old session's spending cap of zero once stopped every turn; now it and its prices are just ignored.
        agent.cfg.insert("max_cost_usd".into(), json!(0));
        agent
            .cfg
            .insert("pricing_per_token".into(), json!({"input": 0.001, "output": 0.002}));
        agent.cfg.insert("compaction".into(), json!({"enabled": false}));
        let (status, reply) = agent.run_turn(false).unwrap();
        assert_eq!((status.as_str(), reply.as_str()), ("done", "done"));
        assert_eq!(agent.meta["input_tokens"], json!(20));
        assert!(agent.meta.get("cost_usd").is_none() && agent.meta.get("cost_known").is_none());
        assert!(!agent.status_line().contains('$'), "{}", agent.status_line());
    }
}

#[cfg(test)]
mod retry_layer_tests {
    use super::*;
    use crate::providers::PinFuture;
    use serde_json::json;

    /// A host that records what the request layer emitted and can script its sends.
    fn agent(dir: &tempfile::TempDir) -> Agent {
        let mut agent = Agent::new(dir.path()).unwrap();
        agent.log_to_stderr = false;
        agent
    }

    #[test]
    fn a_refused_local_address_is_not_retried_for_long() {
        let refused = ProviderError::Network("error sending request: Connection refused (os error 111)".into());
        assert!(refused_here(&refused, Some("http://127.0.0.1:9/v1")));
        assert!(refused_here(&refused, Some("http://localhost:9")));
        assert!(!refused_here(&refused, Some("https://api.openai.com/v1")));
        let other = ProviderError::Network("dns error: failed to lookup address".into());
        assert!(!refused_here(&other, Some("http://127.0.0.1:9/v1")));
    }

    #[test]
    fn a_certificate_failure_is_not_a_lost_network() {
        // rustls words a bad certificate this way; it is never retried as if the network were merely lost.
        let bad = ProviderError::Network("error sending request: invalid peer certificate: UnknownIssuer".into());
        assert!(!connection_failure(&bad));
        let offline = ProviderError::Network("error sending request: connection reset by peer".into());
        assert!(connection_failure(&offline));
    }

    #[test]
    fn a_lost_connection_after_the_reply_began_is_retried_by_the_stream_layer_not_the_request_layer() {
        let dir = tempfile::tempdir().unwrap();
        let mut agent = agent(&dir);
        agent.retry_waited = Arc::new(Mutex::new(0.0));
        agent.cfg.insert("request_max_retries".into(), json!(4));
        agent.cfg.insert("stream_max_retries".into(), json!(0));
        agent.cfg.insert("retry_budget_s".into(), json!(10.0));
        let calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        struct CountingCuttingProvider {
            calls: Arc<std::sync::atomic::AtomicU32>,
        }
        impl crate::providers::Provider for CountingCuttingProvider {
            fn name(&self) -> &'static str {
                "openai-responses"
            }
            fn image_part(&self) -> &'static str {
                "input_image"
            }
            fn api_base(&self) -> &str {
                "https://example.invalid"
            }
            fn api_key_env(&self) -> &str {
                "OPENAI_API_KEY"
            }
            fn user(&self, parts: Vec<Value>) -> Value {
                json!({"role": "user", "content": parts})
            }
            fn note(&self, text: &str) -> Value {
                json!({"role": "user", "content": text})
            }
            fn add_note(&self, agent: &mut dyn AgentHost, text: &str) {
                agent.push_note_item(self.note(text));
            }
            fn tool_result(&self, _id: Option<&str>, out: &str) -> Value {
                json!({"output": out})
            }
            fn digest(&self, _resp: &Value, _keep: bool) -> crate::providers::Digest {
                (vec![], vec![], String::new())
            }
            fn open_calls(&self, _items: &[Value]) -> Vec<String> {
                vec![]
            }
            fn pair_calls(&self, _items: &mut Vec<Value>, _text: &str) -> usize {
                0
            }
            fn strip_images(&self, _items: &mut Vec<Value>) -> usize {
                0
            }
            fn strip_reasoning(&self, _items: &mut Vec<Value>) -> usize {
                0
            }
            fn send<'a>(
                &'a self,
                agent: &'a mut dyn AgentHost,
                _token: Option<&str>,
                _kind: &str,
            ) -> PinFuture<'a, std::result::Result<Value, ProviderError>> {
                self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                agent.on_stream("response.output_text.delta", &json!({"delta": "partial"}));
                Box::pin(async move { Err(ProviderError::Network("connection reset by peer".into())) })
            }
        }
        agent.provider = Box::new(CountingCuttingProvider { calls: calls.clone() });
        // Once the response began, the request layer must NOT retry (request_max_retries=4 is bypassed);
        // it hands the cut to the stream layer (stream_max_retries=0), so exactly 1 attempt runs.
        let outcome = agent.call_model();
        assert!(outcome.is_err(), "{outcome:?}");
        assert!(agent.response_started);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn terminal_stream_error_codes_are_not_retried() {
        for code in ["invalid_prompt", "insufficient_quota"] {
            let dir = tempfile::tempdir().unwrap();
            let mut agent = agent(&dir);
            let sends = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            struct FailingProvider {
                code: String,
                sends: Arc<std::sync::atomic::AtomicUsize>,
            }
            impl crate::providers::Provider for FailingProvider {
                fn name(&self) -> &'static str {
                    RESPONSES
                }
                fn api_base(&self) -> &str {
                    "https://api.openai.com/v1"
                }
                fn api_key_env(&self) -> &str {
                    "OPENAI_API_KEY"
                }
                fn image_part(&self) -> &'static str {
                    "an input_image part"
                }
                fn user(&self, parts: Vec<Value>) -> Value {
                    json!({"type": "message", "role": "user", "content": parts})
                }
                fn note(&self, text: &str) -> Value {
                    json!({"type": "message", "role": "developer", "content": [{"type": "input_text", "text": text}]})
                }
                fn add_note(&self, agent: &mut dyn AgentHost, text: &str) {
                    agent.push_note_item(self.note(text));
                }
                fn tool_result(&self, call_id: Option<&str>, output: &str) -> Value {
                    json!({"type": "function_call_output", "call_id": call_id, "output": output})
                }
                fn digest(&self, _resp: &Value, _keep: bool) -> crate::providers::Digest {
                    (vec![], vec![], String::new())
                }
                fn open_calls(&self, _items: &[Value]) -> Vec<String> {
                    vec![]
                }
                fn pair_calls(&self, _items: &mut Vec<Value>, _text: &str) -> usize {
                    0
                }
                fn strip_images(&self, _items: &mut Vec<Value>) -> usize {
                    0
                }
                fn strip_reasoning(&self, _items: &mut Vec<Value>) -> usize {
                    0
                }
                fn send<'a>(
                    &'a self,
                    _agent: &'a mut dyn AgentHost,
                    _token: Option<&str>,
                    _kind: &str,
                ) -> PinFuture<'a, std::result::Result<Value, ProviderError>> {
                    self.sends.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let error =
                        json!({"type": "invalid_request_error", "code": self.code, "message": "Invalid prompt"});
                    let body = json!({"type": "error", "error": error}).to_string();
                    let code = Some(self.code.clone());
                    Box::pin(async move {
                        Err(ProviderError::Failure(crate::providers::StreamFailure::new(
                            code, body, None,
                        )))
                    })
                }
            }
            agent.provider = Box::new(FailingProvider {
                code: code.to_string(),
                sends: sends.clone(),
            });
            agent.cfg.insert("request_max_retries".into(), json!(4));
            agent.cfg.insert("stream_max_retries".into(), json!(5));
            let outcome = agent.call_model();
            assert!(outcome.is_err(), "{code}: {outcome:?}");
            assert_eq!(sends.load(std::sync::atomic::Ordering::SeqCst), 1, "{code} was retried");
            assert_eq!(*agent.retry_waited.lock().unwrap(), 0.0, "{code} waited");
        }
    }

    #[test]
    fn output_reads_stay_within_the_snapshot_even_if_the_file_changes() {
        use std::io::Cursor;
        let path = Path::new("out.txt");
        assert_eq!(read_output(Cursor::new(b"abc appended"), 3, path).unwrap(), b"abc");
        let size = OUTPUT_WHOLE + 1;
        assert!(read_output(Cursor::new(b"abc"), size, path).is_ok());
        let mut data = vec![b'a'; size as usize];
        data.extend_from_slice(b"appended");
        let raw = read_output(Cursor::new(data), size, path).unwrap();
        let marker = "\n…[1 bytes omitted here; full output: out.txt]…\n";
        assert_eq!(raw.len(), OUTPUT_WHOLE as usize + marker.len());
        assert!(raw[OUTPUT_END as usize..].starts_with(marker.as_bytes()));
        assert_eq!(raw.last(), Some(&b'a'));
    }

    #[test]
    fn truncation_counts_characters_and_keeps_the_odd_one_at_the_end() {
        let text = "界a🦀b𝄞é";
        assert_eq!(truncate_middle(text, 0, None), text);
        assert_eq!(truncate_middle(text, 6, None), text);
        assert_eq!(truncate_middle(text, 1, None), "\n…[5 chars truncated]…\né");
        assert_eq!(
            truncate_middle(text, 3, Some("out.txt")),
            "界\n…[3 chars truncated; full output: out.txt]…\n𝄞é"
        );
    }

    #[test]
    fn image_size_handles_truncated_gif_and_multibyte_non_ascii_without_panicking() {
        use base64::Engine;
        // Short GIF header (only 6 bytes, missing width/height bytes 6..10).
        let short_gif = base64::engine::general_purpose::STANDARD.encode(b"GIF89a");
        let sz = image_size(&short_gif);
        assert!(sz.get("w").is_none());
        assert!(sz.get("h").is_none());
        // Multi-byte payload longer than 87_384 bytes where byte 87_384 falls inside a UTF-8 char.
        let multibyte = "é".repeat(50_000);
        let sz2 = image_size(&multibyte);
        assert!(sz2.get("kb").is_some());
    }

    #[test]
    fn agent_host_last_wire_and_cache_t0_and_req_summary_are_wired() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = agent(&dir);
        let wire = json!({"model": "claude-opus-5", "messages": []});
        let before = a.cache_t0;
        std::thread::sleep(Duration::from_millis(5));
        AgentHost::set_last_wire(&a, Some(wire.clone()));
        assert_eq!(AgentHost::last_wire(&a), Some(wire));
        assert!(*a.cache_t0_slot.lock().unwrap() > before);

        // Reasoning summary emitted during a call must land in trace notes attached to the request.
        AgentHost::sending(&a, json!({"input": []}).as_object().unwrap(), "input", None);
        AgentHost::on_stream(
            &a,
            "response.reasoning_summary_text.delta",
            &json!({"delta": "thought"}),
        );
        AgentHost::on_stream(&a, "response.reasoning_summary_part.done", &json!({}));
        let req_id = a.flush_trace();
        assert!(req_id.is_some());
        let calls_jsonl = std::fs::read_to_string(crate::calltrace::trace_dir(&a.h).join("requests.jsonl")).unwrap();
        assert!(
            calls_jsonl.contains("\"summary\"") && calls_jsonl.contains("thought"),
            "{calls_jsonl}"
        );
    }

    #[test]
    fn switch_api_resets_context_est_and_flushes_switch_note() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = agent(&dir);
        a.items
            .push(json!({"role": "user", "content": [{"type": "input_text", "text": "hello"}]}));
        a.context_est = Some(12345);
        a.meta.insert("compaction_usage".into(), json!({"tokens": 999}));
        a.switch_api("claude-sonnet-5", "anthropic", Map::new()).unwrap();
        assert!(a.context_est.is_none());
        assert!(a.meta.get("compaction_usage").is_none());
        assert!(
            a.notes.is_empty(),
            "notes should be flushed into transcript before saving"
        );
        let saved = std::fs::read_to_string(a.h.join("transcript.json")).unwrap();
        assert!(saved.contains("switched the model"), "{saved}");
    }

    #[test]
    fn refresh_cache_does_not_delay_bash_timeout_when_keepalive_hangs() {
        struct HangingKeepaliveProvider;
        impl crate::providers::Provider for HangingKeepaliveProvider {
            fn name(&self) -> &'static str {
                "anthropic"
            }
            fn image_part(&self) -> &'static str {
                "image"
            }
            fn api_base(&self) -> &str {
                "https://example.invalid"
            }
            fn api_key_env(&self) -> &str {
                "ANTHROPIC_API_KEY"
            }
            fn user(&self, parts: Vec<Value>) -> Value {
                json!({"role": "user", "content": parts})
            }
            fn note(&self, text: &str) -> Value {
                json!({"role": "user", "content": text})
            }
            fn add_note(&self, agent: &mut dyn AgentHost, text: &str) {
                agent.push_note_item(self.note(text));
            }
            fn tool_result(&self, _id: Option<&str>, out: &str) -> Value {
                json!({"output": out})
            }
            fn digest(&self, _resp: &Value, _keep: bool) -> crate::providers::Digest {
                (vec![], vec![], String::new())
            }
            fn open_calls(&self, _items: &[Value]) -> Vec<String> {
                vec![]
            }
            fn pair_calls(&self, _items: &mut Vec<Value>, _text: &str) -> usize {
                0
            }
            fn strip_images(&self, _items: &mut Vec<Value>) -> usize {
                0
            }
            fn strip_reasoning(&self, _items: &mut Vec<Value>) -> usize {
                0
            }
            fn send<'a>(
                &'a self,
                _agent: &'a mut dyn AgentHost,
                _token: Option<&str>,
                _kind: &str,
            ) -> PinFuture<'a, std::result::Result<Value, ProviderError>> {
                Box::pin(async { Ok(json!({})) })
            }
            fn keepalive<'a>(
                &'a self,
                _agent: &'a mut dyn AgentHost,
                _token: &str,
                _wire: &Value,
            ) -> PinFuture<'a, std::result::Result<Value, ProviderError>> {
                Box::pin(async {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    Ok(json!({}))
                })
            }
        }
        let _env_guard = crate::support::ENV_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = std::env::var("ANTHROPIC_API_KEY").ok();
        std::env::set_var("ANTHROPIC_API_KEY", "sk-test-keepalive");
        let dir = tempfile::tempdir().unwrap();
        let mut a = agent(&dir);
        a.cfg.insert("provider".into(), json!("anthropic"));
        a.cfg.insert("auth".into(), json!("api_key"));
        a.provider = Box::new(HangingKeepaliveProvider);
        AgentHost::set_last_wire(&a, Some(json!({"model": "claude-opus-5", "messages": []})));
        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let started = Instant::now();
        let deadline = started + Duration::from_millis(120);
        let res = a.refresh_cache(&mut child, deadline);
        let elapsed = started.elapsed();
        let _ = child.kill();
        let _ = child.wait();
        match prev {
            Some(v) => std::env::set_var("ANTHROPIC_API_KEY", v),
            None => std::env::remove_var("ANTHROPIC_API_KEY"),
        }
        assert!(res.is_ok());
        assert!(
            elapsed < Duration::from_secs(2),
            "refresh_cache blocked past deadline: {elapsed:?}"
        );
    }

    #[test]
    fn the_retry_limit_is_clamped_to_the_config_documents_range() {
        let dir = tempfile::tempdir().unwrap();
        let mut agent = agent(&dir);
        assert_eq!(agent.retry_limit("request_max_retries"), 4);
        agent.cfg.insert("request_max_retries".into(), json!(900));
        assert_eq!(agent.retry_limit("request_max_retries"), 100);
        agent.cfg.insert("request_max_retries".into(), json!(-3));
        assert_eq!(agent.retry_limit("request_max_retries"), 0);
        agent.cfg.insert("request_max_retries".into(), Value::Null);
        assert_eq!(agent.retry_limit("request_max_retries"), 4);
    }

    #[test]
    fn inbox_handle_shares_the_agents_inbox_across_threads() {
        let dir = tempfile::tempdir().unwrap();
        let agent = agent(&dir);
        let inbox = agent.inbox_handle();
        inbox.queue_message("first", None);
        inbox.queue_message(
            "second",
            Some(vec![
                json!({"type": "input_image", "image_url": "data:image/png;base64,AA=="}),
            ]),
        );
        assert!(!inbox.is_empty());
        assert!(inbox.has_images());
        assert_eq!(inbox.snapshot().len(), 2);
        assert!(inbox.unqueue("first"));
        assert!(inbox.unqueue("second"));
        assert!(!inbox.unqueue("missing"));
        inbox.queue_message("one", None);
        inbox.queue_message("two", None);
        assert_eq!(inbox.take(Some(1)).len(), 1);
        assert_eq!(agent.take_pending(None).len(), 1, "the agent sees the same inbox");
        assert!(inbox.is_empty());
    }

    #[test]
    fn only_an_explicit_image_input_rejection_is_permanent() {
        let explicit =
            json!({"error": {"type": "invalid_request_error", "message": "Could not process image"}}).to_string();
        assert!(image_input_error(&explicit));
        let transient = json!({"error": {"message": "Could not process image"}}).to_string();
        assert!(!image_input_error(&transient));
        let other =
            json!({"error": {"type": "invalid_request_error", "message": "image service temporarily unavailable"}})
                .to_string();
        assert!(!image_input_error(&other));
    }

    #[test]
    fn live_snapshot_tracks_meta_and_items_while_running() {
        let dir = tempfile::tempdir().unwrap();
        let mut agent = agent(&dir);
        let live = agent.live_snapshot();
        agent.meta.insert("turn".into(), json!(1));
        agent.items.push(json!({"role": "user", "content": "hi"}));
        agent.refresh_live();
        let (_, meta, len) = live.brief();
        assert_eq!(meta["turn"], json!(1));
        assert_eq!(len, 1);
        assert_eq!(live.items()[0]["role"], "user");
        agent.meta.insert("turn".into(), json!(2));
        agent.refresh_live_meta();
        assert_eq!(live.meta()["turn"], json!(2));
        assert_eq!(live.items_len(), 1, "meta-only refresh keeps the items");
    }

    #[test]
    fn retry_after_is_clamped_and_sleep_handles_non_finite_and_overflow() {
        assert_eq!(clamp_retry_after(f64::NAN), 0.0);
        assert_eq!(clamp_retry_after(f64::INFINITY), 0.0);
        assert_eq!(clamp_retry_after(-5.0), 0.0);
        assert_eq!(clamp_retry_after(1e300), MAX_RETRY_AFTER_S);
        assert_eq!(clamp_retry_after(12.5), 12.5);

        let dir = tempfile::tempdir().unwrap();
        let a = agent(&dir);
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1.0, 0.0, 1e300] {
            assert!(a.sleep(bad).is_ok(), "sleep({bad}) must not panic or hang");
        }
    }

    #[test]
    fn sequential_transcript_edits_update_saved_len_and_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = agent(&dir);
        a.items = vec![
            json!({"role": "user", "content": "u1"}),
            json!({"role": "assistant", "content": "a1"}),
            json!({"role": "user", "content": "u2"}),
            json!({"role": "assistant", "content": "a2"}),
        ];
        a.save_transcript(true).unwrap();
        assert_eq!(a.saved_len, 4);

        // Shrink transcript on disk ("before the call") without calling save_transcript afterwards.
        let edited_before = json!({"items": [{"role": "user", "content": "shrunk"}]});
        let raw_before = serde_json::to_vec(&edited_before).unwrap();
        std::fs::write(a.h.join("transcript.json"), &raw_before).unwrap();
        a.load_transcript_if_edited("before the call");
        assert_eq!(a.saved_len, 1);
        assert_eq!(a.saved_bytes, raw_before.len());

        // Turn appends an assistant item and tool result in memory.
        a.items.push(json!({"role": "assistant", "content": "turn-reply"}));
        a.items.push(json!({"role": "tool", "content": "turn-output"}));

        // Second edit happens mid-turn: the 2 new turn items must be preserved as tail.
        let edited_mid = json!({"items": [{"role": "user", "content": "shrunk-2"}]});
        std::fs::write(a.h.join("transcript.json"), serde_json::to_vec(&edited_mid).unwrap()).unwrap();
        a.load_transcript_if_edited("mid-turn");
        assert_eq!(a.items.len(), 3);
        assert_eq!(a.items[0]["content"], "shrunk-2");
        assert_eq!(a.items[1]["content"], "turn-reply");
        assert_eq!(a.items[2]["content"], "turn-output");
    }

    #[test]
    fn model_error_retried_s_round_trips_through_runtime_error() {
        let dir = tempfile::tempdir().unwrap();
        let a = agent(&dir);
        let mut model = ModelError::new(429, "rate limited");
        model.retried_s = 14.0;
        let err = RuntimeError::from_model(model);
        let recovered = a.model_error_from(err);
        assert_eq!(recovered.retried_s, 14.0);
        assert!(a.failure_text(&recovered).contains("retrying for 14s"));
    }

    #[test]
    fn keepalive_off_disables_cache_keepalive_in_wait_command() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = agent(&dir);
        a.cfg.insert("cache_keepalive_s".into(), json!(0.05));
        a.keepalive_off = true;
        *lock_unpoison(&a.last_wire_slot) = Some(json!({"model": "claude"}));
        a.cache_t0 = Instant::now() - Duration::from_secs(10);
        let mut child = std::process::Command::new("sh")
            .args(["-c", "sleep 0.12"])
            .spawn()
            .unwrap();
        assert_eq!(a.wait_command(&mut child, 5).unwrap(), 0);
        // Because keepalive_off is true, wait_command must not touch last_wire_slot or attempt a refresh.
        assert!(lock_unpoison(&a.last_wire_slot).is_some());
    }

    #[test]
    fn text_size_matches_naive_stripped_char_count_with_utf8_and_images() {
        let sample = json!([
            {"role": "user", "content": [
                {"type": "input_text", "text": "héllo 世界 🚀"},
                {"type": "input_image", "image_url": "data:image/png;base64,AAAAABBBBBCCCCC"},
                {"type": "image", "source": {"data": "ZZZZZ"}},
                {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,YYYYY"}}
            ]}
        ]);
        let (chars, images) = text_size(&sample);
        assert_eq!(images, 3);
        let expected = json!([
            {"role": "user", "content": [
                {"type": "input_text", "text": "héllo 世界 🚀"},
                {"type": "input_image"},
                {"type": "image"},
                {"type": "image_url"}
            ]}
        ]);
        assert_eq!(chars, serde_json::to_string(&expected).unwrap().chars().count() as i64);
    }

    #[test]
    fn queued_trace_edit_is_flushed_immediately_and_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let trace_path = crate::calltrace::trace_dir(dir.path()).join("requests.jsonl");
        {
            let mut a = agent(&dir);
            a.items = vec![json!({"role": "user", "content": "orig"})];
            a.save_transcript(true).unwrap();
            std::fs::write(
                a.h.join("transcript.json"),
                serde_json::to_vec(&json!({"items": [{"role": "user", "content": "edited"}]})).unwrap(),
            )
            .unwrap();
            a.load_transcript_if_edited("between turns");
            let text = std::fs::read_to_string(&trace_path).unwrap_or_default();
            assert!(
                text.contains("\"kind\":\"edit\""),
                "edit must be flushed immediately: {text}"
            );
            a.trace_note(Some(1), "drop_check", Map::new());
        }
        let text = std::fs::read_to_string(&trace_path).unwrap_or_default();
        assert!(
            text.contains("\"kind\":\"drop_check\""),
            "Drop must flush remaining queued_trace: {text}"
        );
    }
}
