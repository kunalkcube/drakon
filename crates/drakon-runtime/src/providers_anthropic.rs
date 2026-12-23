//! Claude through the Messages API. The transcript is the `messages` list (assistant turns are kept exactly as
//! returned, thinking blocks and signatures included).
//!
//! The request is built and the SSE reply is read here; the wire is plain JSON over HTTP, so no vendor SDK is needed.
//! Adaptive thinking (with an effort), prompt-cache breakpoints where the last requests ended, and mid-conversation
//! system messages are Claude's own features, kept as the Python runtime uses them.

use crate::imagefiles;
use crate::providers::*;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

/// The Anthropic Messages API.
#[derive(Default, Clone)]
pub struct Anthropic {
    /// The HTTP client; None means the real network.
    pub transport: Option<std::sync::Arc<dyn HttpTransport>>,
    /// A fingerprint of each message of the last answered request, to find the first one that changed since.
    sent: std::sync::Arc<std::sync::Mutex<Vec<u64>>>,
}

/// A fingerprint of each message, in order.
fn fingerprints(messages: &[Value]) -> Vec<u64> {
    use std::hash::{Hash, Hasher};
    messages
        .iter()
        .map(|message| {
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            json_text(message).hash(&mut hasher);
            hasher.finish()
        })
        .collect()
}

/// The request ends before the first message that differs between `sent` and `now`. The cache cannot be read past it.
fn ends_still_cached(ends: &[usize], sent: &[u64], now: &[u64]) -> Vec<usize> {
    let shared = sent.iter().zip(now).take_while(|(a, b)| a == b).count();
    ends.iter().copied().filter(|end| *end <= shared).collect()
}

impl Anthropic {
    pub fn new() -> Self {
        Self::default()
    }

    fn http(&self) -> std::sync::Arc<dyn HttpTransport> {
        self.transport
            .clone()
            .unwrap_or_else(|| std::sync::Arc::new(ReqwestTransport))
    }

    /// Whether a block is a usable image source for the Messages API.
    pub fn valid_image_source(source: Option<&Value>) -> bool {
        let Some(source) = source.and_then(Value::as_object) else {
            return false;
        };
        match source.get("type").and_then(Value::as_str) {
            Some("url") => source
                .get("url")
                .and_then(Value::as_str)
                .map(|u| !u.is_empty())
                .unwrap_or(false),
            Some("base64") => {
                matches!(
                    source.get("media_type").and_then(Value::as_str),
                    Some("image/png" | "image/jpeg" | "image/gif" | "image/webp")
                ) && source
                    .get("data")
                    .and_then(Value::as_str)
                    .map(|d| !d.is_empty())
                    .unwrap_or(false)
            }
            _ => false,
        }
    }

    /// Resolve local image blocks with an optional session home directory for `drakon-image:` / home-scoped files.
    pub fn materialize_images_in(
        &self,
        items: &[Value],
        workdir: &std::path::Path,
        home: Option<&std::path::Path>,
    ) -> Vec<Value> {
        self.materialize_images_limited(items, workdir, home, imagefiles::MAX_BYTES)
    }

    fn materialize_images_limited(
        &self,
        items: &[Value],
        workdir: &std::path::Path,
        home: Option<&std::path::Path>,
        max_bytes: u64,
    ) -> Vec<Value> {
        fn image(
            block: &Map<String, Value>,
            workdir: &std::path::Path,
            home: Option<&std::path::Path>,
            max_bytes: u64,
        ) -> Value {
            let source = block.get("source");
            if Anthropic::valid_image_source(source) {
                return Value::Object(block.clone());
            }
            let mut cache = Map::new();
            if let Some(c) = block.get("cache_control") {
                cache.insert("cache_control".into(), c.clone());
            }
            let unavailable = |reason: &str| -> Value {
                let mut out = Map::from_iter([
                    ("type".to_string(), json!("text")),
                    ("text".to_string(), json!(format!("[harness] image not sent: {reason}"))),
                ]);
                out.extend(cache.clone());
                Value::Object(out)
            };
            let raw = block.get("path").and_then(Value::as_str).unwrap_or_default();
            if raw.is_empty() {
                return unavailable("missing or invalid source and no local image path.");
            }
            match imagefiles::local_data(raw, workdir, home, max_bytes) {
                Err(reason) => unavailable(&reason),
                Ok(data) => {
                    let mime = imagefiles::image_mime(&data);
                    let mut out = Map::from_iter([
                        ("type".to_string(), json!("image")),
                        (
                            "source".to_string(),
                            json!({"type": "base64", "media_type": mime,
                            "data": base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &data)}),
                        ),
                    ]);
                    out.extend(cache);
                    Value::Object(out)
                }
            }
        }

        fn content(
            blocks: &[Value],
            workdir: &std::path::Path,
            home: Option<&std::path::Path>,
            max_bytes: u64,
        ) -> Vec<Value> {
            blocks
                .iter()
                .map(|b| {
                    if b.get("type").and_then(Value::as_str) == Some("image") {
                        image(b.as_object().unwrap(), workdir, home, max_bytes)
                    } else if b.get("type").and_then(Value::as_str) == Some("tool_result")
                        && b.get("content").map(Value::is_array).unwrap_or(false)
                    {
                        let mut out = b.as_object().unwrap().clone();
                        let nested = content(
                            out.get("content")
                                .and_then(Value::as_array)
                                .map(|v| v.as_slice())
                                .unwrap_or(&[]),
                            workdir,
                            home,
                            max_bytes,
                        );
                        out.insert("content".into(), Value::Array(nested));
                        Value::Object(out)
                    } else {
                        b.clone()
                    }
                })
                .collect()
        }

        items
            .iter()
            .map(|m| match m.get("content").and_then(Value::as_array) {
                Some(blocks) => {
                    let mut out = m.as_object().unwrap().clone();
                    out.insert(
                        "content".into(),
                        Value::Array(content(blocks, workdir, home, max_bytes)),
                    );
                    Value::Object(out)
                }
                None => m.clone(),
            })
            .collect()
    }

    /// The params of a Messages request for this agent.
    pub fn params(&self, agent: &dyn AgentHost) -> Map<String, Value> {
        let cfg = agent.cfg();
        let model = cfg.get("model").and_then(Value::as_str).unwrap_or_default();
        let old = NO_ADAPTIVE_THINKING.iter().any(|m| claude_name(model).starts_with(m));
        let max_tokens =
            cfg.get("max_output_tokens")
                .and_then(Value::as_i64)
                .unwrap_or(if old { 64000 } else { MAX_TOKENS });
        let workdir = imagefiles::ImageHost::workdir(agent);
        let max_bytes = match agent.image_max_bytes() {
            Some(n) if n > 0 => (n as u64).min(imagefiles::MAX_BYTES),
            _ => imagefiles::MAX_BYTES,
        };
        let messages = self.materialize_images_limited(
            &joined_results(&sendable(&imagefiles::outgoing(agent, self.name()))),
            &workdir,
            Some(imagefiles::ImageHost::home(agent)),
            max_bytes,
        );
        let system = takes_system(model);
        // A system message must precede an assistant message or end the list. One that does not (the person's next
        // message, or an item the model appended to its transcript, follows it), and every one on a model that takes
        // none, goes as user text on the wire; the transcript keeps it as it is.
        let messages: Vec<Value> = messages
            .iter()
            .enumerate()
            .map(|(i, m)| {
                let is_last = i + 1 == messages.len();
                let next_is_assistant =
                    messages.get(i + 1).and_then(|n| n.get("role")).and_then(Value::as_str) == Some("assistant");
                if m.get("role").and_then(Value::as_str) == Some("system")
                    && !(system && (is_last || next_is_assistant))
                {
                    let mut obj = m.as_object().unwrap().clone();
                    obj.insert("role".into(), json!("user"));
                    Value::Object(obj)
                } else {
                    m.clone()
                }
            })
            .collect();
        let mut params = Map::new();
        params.insert("model".into(), Value::String(deployment(model, cfg.get("accounts"))));
        params.insert("max_tokens".into(), Value::from(max_tokens));
        params.insert("system".into(), Value::String(agent.prompt().to_string()));
        params.insert("messages".into(), Value::Array(messages));
        params.insert("tools".into(), Value::Array(self.tools(&agent.tools())));
        params.insert("cache_control".into(), json!({"type": "ephemeral"}));
        let effort = cfg
            .get("reasoning_effort")
            .and_then(Value::as_str)
            .unwrap_or("medium")
            .to_string();
        if !old && matches!(effort.as_str(), "none" | "off") {
            // Claude has no "none" effort: thinking is turned off instead.
            params.insert("thinking".into(), json!({"type": "disabled"}));
        } else if !old {
            let mut thinking = Map::from_iter([("type".to_string(), json!("adaptive"))]);
            if cfg.get("reasoning_summary").map(truthy).unwrap_or(false) {
                thinking.insert("display".into(), json!("summarized"));
            }
            params.insert("thinking".into(), Value::Object(thinking));
            params.insert("output_config".into(), json!({"effort": effort}));
        }
        if !cfg.get("parallel_tool_calls").map(truthy).unwrap_or(true) {
            params.insert(
                "tool_choice".into(),
                json!({"type": "auto", "disable_parallel_tool_use": true}),
            );
        }
        params
    }

    /// The tool specs in the Messages API shape.
    pub fn tools(&self, specs: &[Value]) -> Vec<Value> {
        // Streamed requests: tool inputs (patches can be long) stream as generated; they are validated before running.
        specs
            .iter()
            .map(|t| {
                json!({"name": t.get("name"), "description": t.get("description"),
                       "input_schema": t.get("parameters"), "eager_input_streaming": true})
            })
            .collect()
    }

    /// Messages that get an explicit prompt-cache breakpoint: where each of the last three requests in `ends` ended.
    /// The caller leaves out the ends past an edit, so these are the last ones before it.
    ///
    /// The top-level automatic breakpoint caches every request whole, but a read only finds an entry written at an
    /// earlier breakpoint within about 20 blocks. When the transcript is edited near its end, the last request's entry
    /// no longer matches and the edit is usually further back than that, so the whole prefix would be written to the
    /// cache again. A breakpoint where each earlier request ended leaves an entry from before the edit.
    /// Breakpoints already in the transcript count against the API's limit.
    pub fn cache_points(ends: &[usize], messages: &[Value]) -> Vec<usize> {
        let cacheable = |m: &Value| -> bool {
            let role = m.get("role").and_then(Value::as_str);
            let Some(c) = m.get("content").and_then(Value::as_array) else {
                return false;
            };
            if !matches!(role, Some("user" | "assistant")) || c.is_empty() {
                return false;
            }
            let last = &c[c.len() - 1];
            let kind = last.get("type").and_then(Value::as_str);
            // A thinking block without its signature, or an empty text block, cannot be sent.
            !matches!(kind, Some("thinking" | "redacted_thinking"))
                && (kind != Some("text") || truthy(last.get("text").unwrap_or(&Value::Null)))
                && last.get("cache_control").is_none()
        };
        let used = messages
            .iter()
            .filter_map(|m| m.get("content").and_then(Value::as_array))
            .flatten()
            .filter(|b| b.get("cache_control").is_some())
            .count();
        let unique: BTreeSet<usize> = ends.iter().copied().collect();
        let mut points: Vec<usize> = Vec::new();
        for end in unique.iter().rev() {
            if points.len() >= CACHE_BREAKPOINTS.saturating_sub(1).saturating_sub(used) {
                break;
            }
            // `min(end - 1, len - 2)`; where Python would index negatively (an empty or one-message list), the
            // lookup finds nothing cacheable and no point is added.
            if messages.len() < 2 {
                continue;
            }
            let mut i = end.saturating_sub(1).min(messages.len() - 2);
            while i > 0 && !cacheable(&messages[i]) {
                i -= 1;
            }
            if cacheable(&messages[i]) && !points.contains(&i) {
                points.push(i);
            }
        }
        points.sort_unstable();
        points
    }

    /// Read a streamed Messages reply into a final message object.
    pub fn read_stream(&self, events: &[SseEvent], agent: &mut dyn AgentHost) -> Result<Value, ProviderError> {
        self.read_stream_inner(events, agent, true)
    }

    fn read_stream_inner(
        &self,
        events: &[SseEvent],
        agent: &mut dyn AgentHost,
        emit_stream: bool,
    ) -> Result<Value, ProviderError> {
        let mut reply = MessageStream::default();
        let mut kinds: BTreeMap<usize, String> = BTreeMap::new();
        for (event_name, d) in &parse_sse_events(events) {
            if agent.is_cancelled() {
                return Err(ProviderError::Cancelled);
            }
            let kind = sse_event_kind(event_name.as_deref(), d);
            if emit_stream {
                emit_anthropic_live_event(agent, kind, d, &mut kinds);
            }
            reply.push(kind, d);
            if reply.failure.is_some() {
                break;
            }
        }
        reply.finish()
    }

    /// A finished Messages reply in the shape the agent reads from every provider. Passed on raw, its cached tokens
    /// would go uncounted, a refusal or a cut-off answer unnoticed, and a summary would never count as completed.
    pub(crate) fn normalized(message: &Value) -> Value {
        let given = |key: &str| message.get(key).filter(|v| truthy(v)).cloned();
        let stop = message.get("stop_reason").and_then(Value::as_str).unwrap_or("");
        let refused = stop == "refusal";
        let cut = matches!(stop, "max_tokens" | "model_context_window_exceeded");
        let incomplete = (cut || refused).then(|| {
            let mut details = json!({"reason": stop});
            if let Some(more) = given("stop_details") {
                details["stop_details"] = more;
            }
            details
        });
        json!({
            "output": given("content").unwrap_or_else(|| json!([])),
            "model": given("model"),
            "stop_reason": given("stop_reason"),
            "status": if cut { "incomplete" } else { "completed" },
            "incomplete_details": incomplete,
            "refusal": refused.then(|| given("stop_details").unwrap_or_else(|| json!({"type": "refusal"}))),
            "input_transformations": given("input_transformations"),
            "usage": Anthropic::usage(message),
        })
    }

    /// The normalized usage of a Messages reply, in the Responses shape (input includes cache reads and writes).
    pub fn usage(data: &Value) -> Value {
        let u = data.get("usage").cloned().unwrap_or(json!({}));
        let num = |key: &str| u.get(key).and_then(Value::as_i64).unwrap_or(0);
        let read = num("cache_read_input_tokens");
        let written = num("cache_creation_input_tokens");
        let mut details = json!({"cached_tokens": read, "cache_write_tokens": written});
        // Writes kept for an hour cost more. The `claude` program asks for those.
        if let Some(hour) = u["cache_creation"]["ephemeral_1h_input_tokens"]
            .as_i64()
            .filter(|n| *n > 0)
        {
            details["cache_write_1h_tokens"] = json!(hour);
        }
        json!({
            "input_tokens": num("input_tokens") + read + written,
            "input_tokens_details": details,
            "output_tokens": num("output_tokens"),
            "output_tokens_details": {"reasoning_tokens": 0},
        })
    }
}

impl Provider for Anthropic {
    fn name(&self) -> &'static str {
        ANTHROPIC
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
        let content: Vec<Value> = parts
            .iter()
            .map(|p| {
                if p.get("type").and_then(Value::as_str) == Some("input_image") {
                    let url = p
                        .get("image_url")
                        .and_then(Value::as_str)
                        .or_else(|| p.get("path").and_then(Value::as_str))
                        .unwrap_or_default();
                    if let Some((media, data)) = data_url(url) {
                        return json!({"type": "image", "source": {"type": "base64", "media_type": media, "data": data}});
                    }
                    if url.starts_with(imagefiles::PREFIX)
                        || url.starts_with("http://")
                        || url.starts_with("https://")
                    {
                        return json!({"type": "image", "source": {"type": "url", "url": url}});
                    }
                    if !url.is_empty() {
                        return json!({"type": "image", "path": url});
                    }
                }
                json!({"type": "text", "text": p.get("text").unwrap_or(&json!(""))})
            })
            .collect();
        json!({"role": "user", "content": content})
    }

    fn note(&self, text: &str) -> Value {
        // A text block after the tool results, earlier copies left in place: append-only, so later thinking stays valid.
        json!({"role": "user", "content": [{"type": "text", "text": text}]})
    }

    fn add_note(&self, agent: &mut dyn AgentHost, text: &str) {
        // A mid-conversation system message where the model takes one: only after a user message (one right after a
        // system message is merged into it). Anywhere else the note is user text.
        let items = crate::imagefiles::ImageHost::items(agent);
        let last = items.last().cloned().unwrap_or(json!({}));
        let model = agent
            .cfg()
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let system = takes_system(&model);
        let last_role = last.get("role").and_then(Value::as_str).unwrap_or("");
        if system && last_role == "system" && last.get("content").map(Value::is_string).unwrap_or(false) {
            agent.append_to_last_note(text);
        } else if system && last_role == "user" {
            agent.push_note_item(json!({"role": "system", "content": text}));
        } else {
            let note = self.note(text);
            agent.push_note_item(note);
        }
    }

    fn tool_result(&self, call_id: Option<&str>, output: &str) -> Value {
        json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": call_id, "content": output}]})
    }

    fn digest(&self, resp: &Value, keep_reasoning: bool) -> Digest {
        let empty = Vec::new();
        // A normalized response carries the blocks under `output`; a raw Messages reply under `content`.
        let raw_blocks: Vec<&Value> = resp
            .get("output")
            .or_else(|| resp.get("content"))
            .and_then(Value::as_array)
            .unwrap_or(&empty)
            .iter()
            .filter(|b| {
                keep_reasoning
                    || !matches!(
                        b.get("type").and_then(Value::as_str),
                        Some("thinking" | "redacted_thinking")
                    )
            })
            .collect();
        let blocks: Vec<Value> = raw_blocks.iter().map(|b| clean_block(b)).collect();
        let text: String = blocks
            .iter()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .map(|b| b.get("text").and_then(Value::as_str).unwrap_or(""))
            .collect();
        let stop = resp.get("stop_reason").and_then(Value::as_str).unwrap_or("");
        let cut = matches!(stop, "max_tokens" | "refusal");
        let calls: Vec<ToolCall> = raw_blocks
            .iter()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
            .map(|b| ToolCall {
                call_id: b.get("id").and_then(Value::as_str).map(str::to_string),
                name: b.get("name").and_then(Value::as_str).map(str::to_string),
                arguments: match b.get("_raw_input").and_then(Value::as_str) {
                    Some(raw) => raw.to_string(),
                    None => json_text(b.get("input").unwrap_or(&json!({}))),
                },
                invalid: if cut {
                    Some("the response was cut off before this call was complete; it was not run".to_string())
                } else {
                    None
                },
            })
            .collect();
        let new_items = if blocks.is_empty() {
            Vec::new()
        } else {
            vec![json!({"role": "assistant", "content": blocks})]
        };
        (new_items, calls, text)
    }

    fn open_calls(&self, items: &[Value]) -> Vec<String> {
        let mut answered: BTreeSet<String> = BTreeSet::new();
        for item in items {
            if item.get("role").and_then(Value::as_str) != Some("user") {
                continue;
            }
            for block in item.get("content").and_then(Value::as_array).into_iter().flatten() {
                if block.get("type").and_then(Value::as_str) == Some("tool_result") {
                    if let Some(id) = block.get("tool_use_id").and_then(Value::as_str) {
                        answered.insert(id.to_string());
                    }
                }
            }
        }
        let mut open = Vec::new();
        for item in items {
            if item.get("role").and_then(Value::as_str) != Some("assistant") {
                continue;
            }
            for block in item.get("content").and_then(Value::as_array).into_iter().flatten() {
                if block.get("type").and_then(Value::as_str) == Some("tool_use") {
                    if let Some(id) = block.get("id").and_then(Value::as_str) {
                        if !answered.contains(id) {
                            open.push(id.to_string());
                        }
                    }
                }
            }
        }
        open
    }

    fn pair_calls(&self, items: &mut Vec<Value>, text: &str) -> usize {
        // Missing results go in a user message right after their assistant message. On the wire it is joined with
        // the results that follow, and the API merges it with a user message after it, so the tool_result blocks
        // come first, as they must.
        let missing: BTreeSet<String> = self.open_calls(items).into_iter().collect();
        if missing.is_empty() {
            return 0;
        }
        let mut out = Vec::with_capacity(items.len() + 4);
        let mut added = 0;
        for item in std::mem::take(items) {
            let blocks: Vec<Value> = if item.get("role").and_then(Value::as_str) == Some("assistant") {
                item.get("content")
                    .and_then(Value::as_array)
                    .map(|content| {
                        content
                            .iter()
                            .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
                            .filter_map(|b| b.get("id").and_then(Value::as_str))
                            .filter(|id| missing.contains(*id))
                            .map(|id| json!({"type": "tool_result", "tool_use_id": id, "content": text, "is_error": true}))
                            .collect()
                    })
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            out.push(item);
            if !blocks.is_empty() {
                added += blocks.len();
                out.push(json!({"role": "user", "content": blocks}));
            }
        }
        *items = out;
        added
    }

    fn strip_images(&self, items: &mut Vec<Value>) -> usize {
        fn clean(content: &[Value], removed: &mut usize) -> Vec<Value> {
            let mut out = Vec::new();
            for b in content {
                match b.get("type").and_then(Value::as_str) {
                    Some("image") => {
                        *removed += 1;
                        out.push(json!({"type": "text", "text": IMAGE_REMOVED}));
                    }
                    Some("tool_result") if b.get("content").map(Value::is_array).unwrap_or(false) => {
                        let mut obj = b.as_object().unwrap().clone();
                        let nested = clean(
                            obj.get("content")
                                .and_then(Value::as_array)
                                .map(|v| v.as_slice())
                                .unwrap_or(&[]),
                            removed,
                        );
                        obj.insert("content".into(), Value::Array(nested));
                        out.push(Value::Object(obj));
                    }
                    _ => out.push(b.clone()),
                }
            }
            out
        }
        let mut removed = 0;
        for it in items.iter_mut() {
            if let Some(content) = it.get("content").and_then(Value::as_array).cloned() {
                let cleaned = clean(&content, &mut removed);
                if let Some(obj) = it.as_object_mut() {
                    obj.insert("content".into(), Value::Array(cleaned));
                }
            }
        }
        removed
    }

    fn strip_reasoning(&self, items: &mut Vec<Value>) -> usize {
        let mut removed = 0;
        for it in items.iter_mut() {
            if it.get("role").and_then(Value::as_str) != Some("assistant") {
                continue;
            }
            let Some(content) = it.get("content").and_then(Value::as_array).cloned() else {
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
            if let Some(obj) = it.as_object_mut() {
                obj.insert("content".into(), Value::Array(kept));
            }
        }
        removed
    }

    fn send<'a>(
        &'a self,
        agent: &'a mut dyn AgentHost,
        token: Option<&str>,
        _kind: &str,
    ) -> PinFuture<'a, Result<Value, ProviderError>> {
        if token.is_none() {
            let env = key_env(agent.cfg(), self);
            let need = match env {
                Some(env) => format!("set {env}"),
                None => "name the variable that holds the key for this address (\"api_key_env\")".to_string(),
            };
            return Box::pin(async move {
                Err(HTTPStatusError::new(
                    401,
                    json_text(&json!({"error": {"type": "authentication_error", "message": need}})),
                    None,
                )
                .into())
            });
        }
        let token = token.unwrap_or_default().to_string();
        let mut wire_map = self.params(agent);
        let end = wire_map
            .get("messages")
            .and_then(Value::as_array)
            .map(|m| m.len())
            .unwrap_or(0);
        let now = fingerprints(
            wire_map
                .get("messages")
                .and_then(Value::as_array)
                .map(|v| v.as_slice())
                .unwrap_or(&[]),
        );
        let ends = {
            let sent = self.sent.lock().unwrap_or_else(|e| e.into_inner());
            ends_still_cached(&agent.request_ends(), &sent, &now)
        };
        let points = Anthropic::cache_points(
            &ends,
            wire_map
                .get("messages")
                .and_then(Value::as_array)
                .map(|v| v.as_slice())
                .unwrap_or(&[]),
        );
        agent.sending(&wire_map, "messages", Some(&points));
        if !points.is_empty() {
            let marked = mark_cache_points(
                wire_map
                    .get("messages")
                    .and_then(Value::as_array)
                    .map(|v| v.as_slice())
                    .unwrap_or(&[]),
                Some(&points),
            );
            wire_map.insert("messages".into(), Value::Array(marked));
        }
        wire_map.insert("stream".into(), Value::Bool(true));
        let wire = Value::Object(wire_map);
        let url = format!(
            "{}/v1/messages",
            agent
                .cfg()
                .get("api_base")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(self.api_base())
                .trim_end_matches('/')
        );
        let timeout = std::time::Duration::from_secs_f64(response_timeout(agent.cfg()));
        let stall = std::time::Duration::from_secs_f64(stall_timeout(agent.cfg()));
        let transport = self.http();
        let google = agent.cfg().get("auth").and_then(Value::as_str) == Some("google");
        let anthropic_version = "2023-06-01";
        Box::pin(async move {
            let mut headers = BTreeMap::new();
            headers.insert("Content-Type".into(), "application/json".into());
            headers.insert("anthropic-version".into(), anthropic_version.into());
            if google {
                headers.insert("Authorization".into(), format!("Bearer {token}"));
            } else {
                headers.insert("x-api-key".into(), token);
            }
            let cancel = agent.cancel_signal();
            let mut live: Option<MessageStream> = None;
            let mut live_kinds: BTreeMap<usize, String> = BTreeMap::new();
            let reply = {
                let agent_ref: &mut dyn AgentHost = &mut *agent;
                let live_ref = &mut live;
                let live_kinds_ref = &mut live_kinds;
                let mut on_live = move |kind: &str, d: &Value| {
                    live_ref.get_or_insert_with(MessageStream::default).push(kind, d);
                    emit_anthropic_live_event(agent_ref, kind, d, live_kinds_ref);
                };
                let request = HttpRequest {
                    url: &url,
                    headers,
                    body: json_text(&wire),
                    timeout,
                    stall_timeout: Some(stall),
                    stream: true,
                    listener: Some(&mut on_live),
                };
                transport.post_cancelable(request, cancel).await?
            };
            if !(200..300).contains(&reply.status) {
                return Err(reply_error(&reply).into());
            }
            let is_json = is_json_headers(&reply.headers)
                || (!is_sse_headers(&reply.headers) && reply.body.trim_start().starts_with('{'));
            let result = if is_json {
                let data: Value = serde_json::from_str(&reply.body).map_err(|e| {
                    ProviderError::Other(format!("the API returned a response that could not be parsed ({e})"))
                })?;
                check_json_reply(data, |d| {
                    d.get("content").map(Value::is_array).unwrap_or(false)
                        && d.get("stop_reason").map(|v| !v.is_null()).unwrap_or(false)
                })?
            } else if reply.events.is_some() {
                if agent.is_cancelled() {
                    return Err(ProviderError::Cancelled);
                }
                live.unwrap_or_default().finish()?
            } else {
                let events = iter_sse(vec![reply.body.into_bytes()]);
                self.read_stream_inner(&events, agent, live.is_none())?
            };
            if result.get("stop_reason").and_then(Value::as_str) == Some("tool_use")
                && agent.cfg().get("cache_keepalive_s").map(truthy).unwrap_or(false)
            {
                // While tools run, later commands can keep the prompt cache warm from this exact prefix.
                agent.set_last_wire(Some(wire.clone()));
                let usage = Anthropic::usage(&result);
                let tokens = usage
                    .get("input_tokens_details")
                    .map(|d| {
                        d.get("cached_tokens").and_then(Value::as_i64).unwrap_or(0)
                            + d.get("cache_write_tokens").and_then(Value::as_i64).unwrap_or(0)
                    })
                    .unwrap_or(0);
                agent.set_last_cache_tokens(tokens);
            }
            let mut ends = ends;
            ends.push(end);
            agent.set_request_ends(ends);
            *self.sent.lock().unwrap_or_else(|e| e.into_inner()) = now;
            Ok(Anthropic::normalized(&result))
        })
    }

    fn keepalive<'a>(
        &'a self,
        agent: &'a mut dyn AgentHost,
        token: &str,
        wire: &Value,
    ) -> PinFuture<'a, Result<Value, ProviderError>> {
        // The zero-output Messages API is non-streaming. Never fall back to generating a reply.
        let url = format!(
            "{}/v1/messages",
            agent
                .cfg()
                .get("api_base")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(self.api_base())
                .trim_end_matches('/')
        );
        let timeout = std::time::Duration::from_secs_f64(response_timeout(agent.cfg()).min(30.0));
        let transport = self.http();
        let google = agent.cfg().get("auth").and_then(Value::as_str) == Some("google");
        let token = token.to_string();
        let mut body = wire.as_object().cloned().unwrap_or_default();
        body.remove("stream");
        body.insert("max_tokens".into(), json!(0));
        let body = json_text(&Value::Object(body));
        let cancel = agent.cancel_signal();
        Box::pin(async move {
            let mut headers = BTreeMap::new();
            headers.insert("Content-Type".into(), "application/json".into());
            headers.insert("anthropic-version".into(), "2023-06-01".into());
            if google {
                headers.insert("Authorization".into(), format!("Bearer {token}"));
            } else {
                headers.insert("x-api-key".into(), token);
            }
            let request = HttpRequest {
                url: &url,
                headers,
                body,
                timeout,
                stall_timeout: None,
                stream: false,
                listener: None,
            };
            let reply = transport.post_cancelable(request, cancel).await?;
            if !(200..300).contains(&reply.status) {
                return Err(reply_error(&reply).into());
            }
            let data: Value = serde_json::from_str(&reply.body).map_err(|e| ProviderError::Other(e.to_string()))?;
            let data = check_json_reply(data, |d| d.get("usage").map(Value::is_object).unwrap_or(false))?;
            Ok(Anthropic::usage(&data))
        })
    }
}

/// A streamed Messages reply, put together event by event so that no event has to be kept.
#[derive(Default)]
pub(crate) struct MessageStream {
    message: Map<String, Value>,
    usage: Map<String, Value>,
    blocks: BTreeMap<usize, Map<String, Value>>,
    stop_reason: Option<Value>,
    saw_stop: bool,
    /// An error the service sent in place of the rest; nothing after it counts.
    failure: Option<ProviderError>,
}

impl MessageStream {
    pub(crate) fn push(&mut self, kind: &str, d: &Value) {
        if self.failure.is_some() || !d.is_object() {
            return;
        }
        match kind {
            "message_start" => {
                if let Some(msg) = d.get("message").and_then(Value::as_object) {
                    self.message = msg.clone();
                    if let Some(u) = msg.get("usage").and_then(Value::as_object) {
                        self.usage = u.clone();
                    }
                    self.blocks.clear();
                    if let Some(content) = msg.get("content").and_then(Value::as_array) {
                        for (idx, b) in content.iter().enumerate() {
                            if let Some(obj) = b.as_object() {
                                self.blocks.insert(idx, obj.clone());
                            }
                        }
                    }
                }
            }
            "content_block_start" => {
                let Some(slot) = d
                    .get("index")
                    .and_then(Value::as_i64)
                    .and_then(|i| usize::try_from(i).ok())
                else {
                    return;
                };
                let block = d.get("content_block").cloned().unwrap_or(json!({}));
                let mut obj = block.as_object().cloned().unwrap_or_default();
                // Text blocks arrive empty and grow by deltas.
                if obj.get("type").and_then(Value::as_str) == Some("text") && !obj.contains_key("text") {
                    obj.insert("text".into(), json!(""));
                }
                self.blocks.insert(slot, obj);
            }
            "content_block_delta" => {
                let Some(slot) = d
                    .get("index")
                    .and_then(Value::as_i64)
                    .and_then(|i| usize::try_from(i).ok())
                else {
                    return;
                };
                let Some(delta) = d.get("delta") else {
                    return;
                };
                let entry = self.blocks.entry(slot).or_default();
                match delta.get("type").and_then(Value::as_str) {
                    Some("text_delta") => {
                        let text = delta.get("text").and_then(Value::as_str).unwrap_or("");
                        append_str(entry, "text", text);
                    }
                    Some("thinking_delta") => {
                        let thinking = delta.get("thinking").and_then(Value::as_str).unwrap_or("");
                        append_str(entry, "thinking", thinking);
                    }
                    Some("signature_delta") => {
                        let signature = delta.get("signature").and_then(Value::as_str).unwrap_or("");
                        append_str(entry, "signature", signature);
                    }
                    Some("input_json_delta") => {
                        let piece = delta.get("partial_json").and_then(Value::as_str).unwrap_or("");
                        append_str(entry, "_partial_json", piece);
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                let Some(slot) = d
                    .get("index")
                    .and_then(Value::as_i64)
                    .and_then(|i| usize::try_from(i).ok())
                else {
                    return;
                };
                // A streamed tool input is assembled here: valid JSON object becomes `input`;
                // non-object or malformed JSON is kept verbatim in `_raw_input` so digest/agent
                // rejects it instead of corrupting the transcript or executing with `{}`.
                if let Some(entry) = self.blocks.get_mut(&slot) {
                    if let Some(partial) = entry.remove("_partial_json") {
                        let raw = partial.as_str().unwrap_or("");
                        if raw.trim().is_empty() {
                            entry.insert("input".into(), json!({}));
                        } else if let Ok(parsed) = serde_json::from_str::<Value>(raw) {
                            if parsed.is_object() {
                                entry.insert("input".into(), parsed);
                            } else {
                                entry.insert("input".into(), json!({}));
                                entry.insert("_raw_input".into(), Value::String(raw.to_string()));
                            }
                        } else {
                            entry.insert("input".into(), json!({}));
                            entry.insert("_raw_input".into(), Value::String(raw.to_string()));
                        }
                    }
                }
            }
            "message_delta" => {
                if let Some(delta) = d.get("delta").and_then(Value::as_object) {
                    if let Some(sr) = delta.get("stop_reason") {
                        self.stop_reason = Some(sr.clone());
                    }
                    if let Some(details) = delta.get("stop_details") {
                        self.message.insert("stop_details".into(), details.clone());
                    }
                }
                // Anthropic places message_delta usage at top-level `d["usage"]`; fall back to `delta["usage"]`.
                let delta_usage = d
                    .get("usage")
                    .and_then(Value::as_object)
                    .or_else(|| d.get("delta").and_then(|dl| dl.get("usage")).and_then(Value::as_object));
                if let Some(u) = delta_usage {
                    for (k, v) in u {
                        self.usage.insert(k.clone(), v.clone());
                    }
                }
            }
            "message_stop" => {
                self.saw_stop = true;
            }
            "error" => {
                let err = d.get("error").cloned().unwrap_or(Value::Null);
                let code = err.get("type").and_then(Value::as_str).map(str::to_string);
                self.failure = Some(StreamFailure::new(code, json_text(&json!({"error": err})), None).into());
            }
            _ => {}
        }
    }

    /// The final message object, once the stream is over.
    pub(crate) fn finish(mut self) -> Result<Value, ProviderError> {
        if let Some(failure) = self.failure {
            return Err(failure);
        }
        if !self.saw_stop && self.stop_reason.is_none() {
            // The stream ended before message_delta/message_stop: not a reply, retry rather than keep it.
            return Err(StreamInterrupted("the stream ended before message_stop (no stop_reason)".into()).into());
        }
        let content: Vec<Value> = self.blocks.into_values().map(Value::Object).collect();
        self.message.insert("content".into(), Value::Array(content));
        self.message
            .insert("stop_reason".into(), self.stop_reason.unwrap_or(Value::Null));
        self.message.insert("usage".into(), Value::Object(self.usage));
        Ok(Value::Object(self.message))
    }
}

fn append_str(entry: &mut Map<String, Value>, key: &str, piece: &str) {
    if piece.is_empty() {
        if !entry.contains_key(key) {
            entry.insert(key.to_string(), Value::String(String::new()));
        }
        return;
    }
    match entry.get_mut(key) {
        Some(Value::String(existing)) => existing.push_str(piece),
        _ => {
            entry.insert(key.to_string(), Value::String(piece.to_string()));
        }
    }
}

pub(crate) fn emit_anthropic_live_event(
    agent: &dyn AgentHost,
    kind: &str,
    d: &Value,
    kinds: &mut BTreeMap<usize, String>,
) {
    match kind {
        "content_block_start" => {
            if let Some(slot) = d
                .get("index")
                .and_then(Value::as_i64)
                .and_then(|i| usize::try_from(i).ok())
            {
                let block_type = d
                    .get("content_block")
                    .and_then(|b| b.get("type"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if block_type == "thinking" {
                    agent.on_stream("response.reasoning_summary_part.added", &json!({}));
                }
                kinds.insert(slot, block_type);
            }
        }
        "content_block_delta" => {
            if let Some(delta) = d.get("delta") {
                match delta.get("type").and_then(Value::as_str) {
                    Some("text_delta") => {
                        let text = delta.get("text").and_then(Value::as_str).unwrap_or("");
                        agent.on_stream("response.output_text.delta", &json!({"delta": text}));
                    }
                    Some("thinking_delta") => {
                        let thinking = delta.get("thinking").and_then(Value::as_str).unwrap_or("");
                        agent.on_stream("response.reasoning_summary_text.delta", &json!({"delta": thinking}));
                    }
                    _ => {}
                }
            }
        }
        "content_block_stop" => {
            if let Some(slot) = d
                .get("index")
                .and_then(Value::as_i64)
                .and_then(|i| usize::try_from(i).ok())
            {
                let block_kind = kinds.get(&slot).map(String::as_str);
                agent.on_stream(
                    if block_kind == Some("thinking") {
                        "response.reasoning_summary_part.done"
                    } else {
                        "response.output_item.done"
                    },
                    &json!({}),
                );
            }
        }
        "message_stop" => {
            agent.on_stream("response.completed", &json!({}));
        }
        _ => {}
    }
}

/// A block without its null fields (the API refuses nulls it did not send).
pub fn clean_block(block: &Value) -> Value {
    match block.as_object() {
        Some(obj) => Value::Object(
            obj.iter()
                .filter(|(k, v)| !v.is_null() && k.as_str() != "_raw_input")
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        ),
        None => block.clone(),
    }
}

/// What of the transcript can go out; the transcript itself keeps everything.
///
/// The API rejects a thinking block without its signature (a reply cut off mid-thinking), redacted thinking without
/// data and an empty text block, and a message left with no content; any of them would fail every later request of
/// the session.
pub fn sendable(items: &[Value]) -> Vec<Value> {
    let ok = |b: &Value| -> bool {
        match b.get("type").and_then(Value::as_str) {
            Some("thinking") => truthy(b.get("signature").unwrap_or(&Value::Null)),
            Some("redacted_thinking") => truthy(b.get("data").unwrap_or(&Value::Null)),
            Some("text") => truthy(b.get("text").unwrap_or(&Value::Null)),
            _ => true,
        }
    };
    let mut out = Vec::new();
    for m in items {
        match m.get("content") {
            Some(Value::Array(c)) => {
                let kept: Vec<Value> = c.iter().filter(|b| ok(b)).cloned().collect();
                if kept.is_empty() {
                    continue;
                }
                if kept.len() == c.len() {
                    out.push(m.clone());
                } else {
                    let mut obj = m.as_object().unwrap().clone();
                    obj.insert("content".into(), Value::Array(kept));
                    out.push(Value::Object(obj));
                }
            }
            Some(c) if truthy(c) => out.push(m.clone()),
            _ => continue,
        }
    }
    out
}

/// Consecutive user messages made only of tool results go out as one; the transcript keeps one per result.
///
/// Anthropic's API joins them itself. An Anthropic-compatible endpoint that does not finds the later results of
/// parallel calls missing from the message after the calls and refuses every request of the session.
pub fn joined_results(messages: &[Value]) -> Vec<Value> {
    let results = |m: &Value| -> bool {
        m.get("role").and_then(Value::as_str) == Some("user")
            && m.get("content")
                .and_then(Value::as_array)
                .map(|c| {
                    !c.is_empty()
                        && c.iter()
                            .all(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
                })
                .unwrap_or(false)
    };
    let mut out: Vec<Value> = Vec::new();
    for m in messages {
        if results(m) && out.last().map(results).unwrap_or(false) {
            let last = out.pop().unwrap();
            let mut joined = last.as_object().unwrap().clone();
            let mut content = joined
                .get("content")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            content.extend(m.get("content").and_then(Value::as_array).cloned().unwrap_or_default());
            joined.insert("content".into(), Value::Array(content));
            out.push(Value::Object(joined));
        } else {
            out.push(m.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_messages_are_only_for_models_that_take_them() {
        assert!(takes_system("claude-opus-5"));
        assert!(takes_system("gw-claude-sonnet-5-5"));
        assert!(takes_system("claude-opus-6"));
        assert!(!takes_system("claude-haiku-4-5"));
        assert!(!takes_system("gpt-6-astra"));
    }

    #[test]
    fn cache_points_stay_within_the_api_limit() {
        let messages: Vec<Value> = (0..10)
            .map(|i| {
                json!({"role": if i % 2 == 0 { "user" } else { "assistant" },
                             "content": [{"type": "text", "text": format!("m{i}")}]})
            })
            .collect();
        let points = Anthropic::cache_points(&[2, 4, 6, 8], &messages);
        assert!(points.len() < CACHE_BREAKPOINTS);
        // The most recent end first, and never the final message (it has the automatic breakpoint).
        assert!(points.iter().all(|p| *p < messages.len() - 1));
    }

    #[test]
    fn an_edit_far_back_keeps_the_cache_before_it() {
        let message = |i: usize, text: &str| {
            json!({"role": if i.is_multiple_of(2) { "user" } else { "assistant" },
                   "content": [{"type": "text", "text": text}]})
        };
        let mut messages: Vec<Value> = (0..40).map(|i| message(i, &format!("m{i}"))).collect();
        let sent = fingerprints(&messages);
        let ends: Vec<usize> = (1..=20).map(|n| n * 2).collect();
        messages.push(message(40, "m40"));
        // While the conversation only grows, the marks are where the last three requests ended, as before.
        let kept = ends_still_cached(&ends, &sent, &fingerprints(&messages));
        assert_eq!(kept, ends);
        assert_eq!(Anthropic::cache_points(&kept, &messages), [35, 37, 39]);
        // The model shortens a message ten requests back: the marks move to the last ends before it.
        messages[20] = message(20, "[removed]");
        let kept = ends_still_cached(&ends, &sent, &fingerprints(&messages));
        assert_eq!(kept.last(), Some(&20));
        assert_eq!(Anthropic::cache_points(&kept, &messages), [15, 17, 19]);
        // Nothing of another conversation is counted on.
        assert!(ends_still_cached(&ends, &[], &sent).is_empty());
    }

    #[test]
    fn cache_points_skip_breakpoints_already_in_the_transcript() {
        let mut messages: Vec<Value> = (0..6)
            .map(|i| {
                json!({"role": if i % 2 == 0 { "user" } else { "assistant" },
                             "content": [{"type": "text", "text": "x"}]})
            })
            .collect();
        if let Some(blocks) = messages[2].get_mut("content").and_then(Value::as_array_mut) {
            blocks[0] = json!({"type": "text", "text": "x", "cache_control": {"type": "ephemeral"}});
        }
        let points = Anthropic::cache_points(&[3, 5], &messages);
        assert!(points.len() < CACHE_BREAKPOINTS - 1);
    }

    #[test]
    fn cache_points_with_an_empty_message_list_add_nothing() {
        // Python's `min(end - 1, -2)` would index from the end; an empty list must simply yield no points.
        assert!(Anthropic::cache_points(&[0, 1], &[]).is_empty());
        assert!(Anthropic::cache_points(
            &[0],
            &[json!({"role": "user", "content": [{"type": "text", "text": "only"}]})]
        )
        .is_empty());
    }

    #[test]
    fn an_empty_list_has_no_cache_point_to_mark() {
        assert!(mark_cache_points(&[], Some(&[0])).is_empty());
        let items = vec![json!({"role": "user", "content": [{"type": "text", "text": "a"}]})];
        // An item with no content blocks keeps its first block, and a point past the end marks nothing.
        let no_content = vec![json!({"role": "user", "content": []})];
        assert_eq!(mark_cache_points(&no_content, Some(&[0])), no_content);
        assert_eq!(mark_cache_points(&items, Some(&[3])), items);
    }

    #[test]
    fn consecutive_tool_results_are_joined_on_the_wire() {
        let items = vec![
            json!({"role": "assistant", "content": [{"type": "tool_use", "id": "a"}]}),
            json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "a"}]}),
            json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "b"}]}),
            json!({"role": "user", "content": [{"type": "text", "text": "hi"}]}),
        ];
        let out = joined_results(&items);
        assert_eq!(out.len(), 3);
        assert_eq!(out[1]["content"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn usage_folds_cache_reads_and_writes_into_input() {
        let data = json!({"usage": {"input_tokens": 10, "cache_read_input_tokens": 100,
                                    "cache_creation_input_tokens": 5, "output_tokens": 7}});
        let u = Anthropic::usage(&data);
        assert_eq!(u["input_tokens"], 115);
        assert_eq!(u["input_tokens_details"]["cached_tokens"], 100);
        assert_eq!(u["input_tokens_details"]["cache_write_tokens"], 5);
        assert_eq!(u["output_tokens"], 7);
    }

    #[test]
    fn a_streamed_reply_assembles_blocks() {
        let events = iter_sse(vec![
            concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"model\":\"claude-opus-5\",\"content\":[],",
            "\"usage\":{\"input_tokens\":10,\"output_tokens\":0}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hel\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"lo\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},",
            "\"usage\":{\"output_tokens\":2}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n"
            )
            .as_bytes()
            .to_vec(),
        ]);
        let mut host = TestHost::default();
        let message = Anthropic::new().read_stream(&events, &mut host).unwrap();
        assert_eq!(message["content"][0], json!({"type": "text", "text": "Hello"}));
        assert_eq!(message["stop_reason"], "end_turn");
        assert_eq!(message["usage"]["output_tokens"], json!(2));
        let events = host.events.lock().unwrap();
        assert!(events.iter().any(|(kind, _)| kind == "response.output_text.delta"));
        assert!(events.iter().any(|(kind, _)| kind == "response.completed"));
    }

    #[test]
    fn a_cut_stream_is_an_interruption() {
        let events = iter_sse(vec![
            concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"content\":[]}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n"
            )
            .as_bytes()
            .to_vec(),
        ]);
        let mut host = TestHost::default();
        match Anthropic::new().read_stream(&events, &mut host) {
            Err(ProviderError::Interrupted(_)) => {}
            other => panic!("expected an interruption, got {:?}", other.map(|_| "ok")),
        }
    }

    #[test]
    fn streamed_tool_input_is_assembled_from_partials() {
        let events = iter_sse(vec![
            concat!(
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t1\",",
            "\"name\":\"bash\",\"input\":{}}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",",
            "\"partial_json\":\"{\\\"command\\\":\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",",
            "\"partial_json\":\"\\\"ls\\\"}\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n"
            )
            .as_bytes()
            .to_vec(),
        ]);
        let mut host = TestHost::default();
        let message = Anthropic::new().read_stream(&events, &mut host).unwrap();
        assert_eq!(message["content"][0]["input"], json!({"command": "ls"}));
        let (_items, calls, _text) = Anthropic::new().digest(&message, true);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name.as_deref(), Some("bash"));
        assert_eq!(calls[0].arguments, "{\"command\":\"ls\"}");
    }

    #[test]
    fn user_preserves_local_path_drakon_image_and_remote_urls() {
        let msg = Anthropic::new().user(vec![
            json!({"type": "input_image", "image_url": "photos/cat.png"}),
            json!({"type": "input_image", "image_url": "drakon-image:abc123"}),
            json!({"type": "input_image", "image_url": "https://example.com/a.png"}),
            json!({"type": "input_image", "image_url": "data:image/png;base64,AAAA"}),
        ]);
        assert_eq!(msg["content"][0], json!({"type": "image", "path": "photos/cat.png"}));
        assert_eq!(
            msg["content"][1],
            json!({"type": "image", "source": {"type": "url", "url": "drakon-image:abc123"}})
        );
        assert_eq!(
            msg["content"][2],
            json!({"type": "image", "source": {"type": "url", "url": "https://example.com/a.png"}})
        );
        assert_eq!(
            msg["content"][3],
            json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}})
        );
    }

    #[test]
    fn read_stream_handles_sparse_and_negative_indices_and_preserves_malformed_tool_json() {
        let sse = concat!(
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":-1,\"content_block\":{\"type\":\"text\",\"text\":\"bad\"}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":999999999,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"bash\",\"input\":{}}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":999999999,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"command\\\": \"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":999999999}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":7}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n"
        );
        let events = iter_sse(vec![sse.as_bytes().to_vec()]);
        let mut host = TestHost::default();
        let message = Anthropic::new().read_stream(&events, &mut host).unwrap();
        assert_eq!(message["usage"]["output_tokens"], json!(7));
        let (items, calls, _) = Anthropic::new().digest(&message, true);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].arguments, "{\"command\": ");
        // Transcript block must not carry internal `_raw_input`.
        assert!(items[0]["content"][0].get("_raw_input").is_none());
    }

    #[derive(Default)]
    pub struct TestHost {
        pub events: std::sync::Arc<std::sync::Mutex<Vec<(String, Value)>>>,
        pub cfg: Map<String, Value>,
        pub notes: Vec<Value>,
        pub last_cache_tokens: std::sync::Arc<std::sync::Mutex<i64>>,
    }

    impl crate::imagefiles::ImageHost for TestHost {
        fn items(&self) -> &[Value] {
            &self.notes
        }
        fn home(&self) -> &std::path::Path {
            std::path::Path::new("/tmp")
        }
        fn workdir(&self) -> std::path::PathBuf {
            std::path::PathBuf::from("/tmp")
        }
        fn image_max_bytes(&self) -> Option<i64> {
            None
        }
        fn provider_name(&self) -> &str {
            "anthropic"
        }
    }

    impl AgentHost for TestHost {
        fn cfg(&self) -> &Map<String, Value> {
            &self.cfg
        }
        fn prompt(&self) -> &str {
            "prompt"
        }
        fn tools(&self) -> Vec<Value> {
            Vec::new()
        }
        fn session_id(&self) -> String {
            "00000000-0000-4000-8000-000000000000".into()
        }
        fn sending(&self, _body: &Map<String, Value>, _key: &str, _points: Option<&[usize]>) {}
        fn on_stream(&self, kind: &str, data: &Value) {
            self.events.lock().unwrap().push((kind.to_string(), data.clone()));
        }
        fn account(&mut self, _response: &Value) {}
        fn request_ends(&self) -> Vec<usize> {
            Vec::new()
        }
        fn set_request_ends(&mut self, _ends: Vec<usize>) {}
        fn set_last_cache_tokens(&self, tokens: i64) {
            *self.last_cache_tokens.lock().unwrap() = tokens;
        }
        fn is_cancelled(&self) -> bool {
            false
        }
        fn append_to_last_note(&mut self, text: &str) {
            if let Some(last) = self.notes.last_mut() {
                if let Some(content) = last.get("content").and_then(Value::as_str) {
                    let joined = format!("{content}\n{text}");
                    *last = json!({"role": "system", "content": joined});
                }
            }
        }
        fn push_note_item(&mut self, item: Value) {
            self.notes.push(item);
        }
    }

    #[test]
    fn non_object_tool_use_input_json_delta_records_raw_input_and_empty_object() {
        let sse = concat!(
            "event: message\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"bash\",\"input\":{}}}\n\n",
            "event: message\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"[1,2,3]\"}}\n\n",
            "event: message\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":3}}\n\n",
            "event: message\n",
            "data: {\"type\":\"message_stop\"}\n\n"
        );
        let events = iter_sse(vec![sse.as_bytes().to_vec()]);
        let mut host = TestHost::default();
        let message = Anthropic::new().read_stream(&events, &mut host).unwrap();
        assert_eq!(message["content"][0]["input"], json!({}));
        assert_eq!(message["content"][0]["_raw_input"], json!("[1,2,3]"));
        let (items, calls, _) = Anthropic::new().digest(&message, true);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].arguments, "[1,2,3]");
        assert_eq!(items[0]["content"][0]["input"], json!({}));
        assert!(items[0]["content"][0].get("_raw_input").is_none());
    }

    #[tokio::test]
    async fn anthropic_send_handles_json_200_reply_error_and_keepalive_cache_tokens() {
        struct OneShot(HttpReply);
        impl HttpTransport for OneShot {
            fn post<'a>(
                &'a self,
                _request: HttpRequest<'a>,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<HttpReply, ProviderError>> + Send + 'a>>
            {
                let reply = self.0.clone();
                Box::pin(async move { Ok(reply) })
            }
        }

        // 1. JSON 200 tool_use reply populates last_cache_tokens from Anthropic::usage(&result)
        let ok_reply = HttpReply {
            status: 200,
            headers: BTreeMap::from([("content-type".into(), "application/json".into())]),
            body: json!({
                "id": "msg_1",
                "type": "message",
                "role": "assistant",
                "model": "claude-opus-4-6",
                "content": [{"type": "tool_use", "id": "tu_1", "name": "bash", "input": {"command": "echo hi"}}],
                "stop_reason": "tool_use",
                "usage": {
                    "input_tokens": 100,
                    "cache_read_input_tokens": 5000,
                    "cache_creation_input_tokens": 2500,
                    "output_tokens": 20
                }
            })
            .to_string(),
            events: None,
        };
        let anthropic = Anthropic {
            transport: Some(std::sync::Arc::new(OneShot(ok_reply))),
            ..Anthropic::default()
        };
        let mut host = TestHost::default();
        host.cfg.insert("model".into(), json!("claude-opus-4-6"));
        host.cfg.insert("cache_keepalive_s".into(), json!(240));
        let out = anthropic.send(&mut host, Some("sk-test"), "api_key").await.unwrap();
        assert_eq!(out["stop_reason"], "tool_use");
        assert_eq!(*host.last_cache_tokens.lock().unwrap(), 7500);

        // 2. JSON 200 error body is classified as StreamFailure (not StreamInterrupted)
        let err_reply = HttpReply {
            status: 200,
            headers: BTreeMap::from([("content-type".into(), "application/json".into())]),
            body: json!({"type": "error", "error": {"type": "overloaded_error", "message": "busy"}}).to_string(),
            events: None,
        };
        let anthropic_err = Anthropic {
            transport: Some(std::sync::Arc::new(OneShot(err_reply))),
            ..Anthropic::default()
        };
        let err = anthropic_err
            .send(&mut host, Some("sk-test"), "api_key")
            .await
            .unwrap_err();
        assert!(
            matches!(err, ProviderError::Failure(_)),
            "expected Failure, got {err:?}"
        );
    }
}
