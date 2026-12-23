//! OpenAI Responses API provider (also the ChatGPT sign-in route). The transcript is the `input` item list.

use crate::imagefiles;
use crate::providers::*;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

/// OpenAI Responses API.
#[derive(Default, Clone)]
pub struct Responses {
    /// The HTTP client; None means the real network.
    pub transport: Option<std::sync::Arc<dyn HttpTransport>>,
}

impl Responses {
    pub fn new() -> Self {
        Self::default()
    }

    /// The request body for this agent's transcript.
    pub fn body(&self, agent: &dyn AgentHost, plan: bool) -> Map<String, Value> {
        let cfg = agent.cfg();
        let get = |key: &str| cfg.get(key).cloned().unwrap_or(Value::Null);
        let sendable = self.sendable(&imagefiles::outgoing(agent, self.name()));
        let mut items: Vec<Value> = sendable
            .iter()
            .map(|it| {
                let kind = it.get("type").and_then(Value::as_str);
                if Self::UNSENT_ID.contains(&kind.unwrap_or_default()) && it.get("id").is_some() {
                    if let Some(obj) = it.as_object() {
                        return Value::Object(
                            obj.iter()
                                .filter(|(k, _)| *k != "id")
                                .map(|(k, v)| (k.clone(), v.clone()))
                                .collect(),
                        );
                    }
                }
                it.clone()
            })
            .collect();
        let effort = cfg
            .get("reasoning_effort")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("medium");
        let mut body = Map::new();
        body.insert(
            "model".into(),
            Value::String(deployment(
                cfg.get("model").and_then(Value::as_str).unwrap_or_default(),
                cfg.get("accounts"),
            )),
        );
        // The prompt goes as the first message and not as `instructions`: models since GPT-6.2 put those after the input,
        // past everything the prompt cache can hold, and charge for them in full on every call. Earlier ones cache both
        // the same.
        items.insert(
            0,
            json!({"type": "message", "role": "developer",
                   "content": [{"type": "input_text", "text": agent.prompt()}]}),
        );
        body.insert("input".into(), Value::Array(items));
        body.insert("tools".into(), Value::Array(agent.tools()));
        body.insert(
            "parallel_tool_calls".into(),
            Value::Bool(cfg.get("parallel_tool_calls").map(truthy).unwrap_or(true)),
        );
        let mut reasoning = Map::new();
        reasoning.insert("effort".into(), Value::String(effort.to_string()));
        if let Some(summary) = cfg.get("reasoning_summary").filter(|s| truthy(s)) {
            reasoning.insert("summary".into(), summary.clone());
        }
        body.insert("reasoning".into(), Value::Object(reasoning));
        body.insert("store".into(), Value::Bool(false));
        body.insert("include".into(), json!(["reasoning.encrypted_content"]));
        // A ChatGPT sign-in requires streaming.
        body.insert(
            "stream".into(),
            Value::Bool(cfg.get("stream").map(truthy).unwrap_or(true) || plan),
        );
        if !get("service_tier").is_null() {
            body.insert("service_tier".into(), get("service_tier"));
        }
        if cfg.get("prompt_cache_key").map(truthy).unwrap_or(true) {
            body.insert("prompt_cache_key".into(), Value::String(agent.session_id()));
        }
        if let Some(max) = cfg.get("max_output_tokens").and_then(Value::as_i64) {
            // Rejected with a ChatGPT sign-in.
            if max > 0 && !plan {
                body.insert("max_output_tokens".into(), Value::from(max));
            }
        }
        body
    }

    /// Output items go back without their IDs: with `store: false` nothing refers to them, and an upstream that
    /// pools connections rejects an ID minted on another connection.
    pub const UNSENT_ID: &'static [&'static str] = &["message", "reasoning", "function_call"];

    /// What of the transcript can go out. With `store: false` a reasoning item verifies only by its encrypted
    /// content, so one without it (cut off, or written by hand) would fail every later request; it stays in the
    /// transcript.
    pub fn sendable(&self, items: &[Value]) -> Vec<Value> {
        items
            .iter()
            .filter(|it| {
                it.get("type").and_then(Value::as_str) != Some("reasoning")
                    || truthy(it.get("encrypted_content").unwrap_or(&Value::Null))
            })
            .cloned()
            .collect()
    }

    fn http(&self) -> std::sync::Arc<dyn HttpTransport> {
        self.transport
            .clone()
            .unwrap_or_else(|| std::sync::Arc::new(ReqwestTransport))
    }

    /// One model call over HTTP SSE (or plain JSON when the service ignores `stream`).
    pub async fn send_http(
        &self,
        agent: &mut dyn AgentHost,
        url: &str,
        headers: BTreeMap<String, String>,
        body: Map<String, Value>,
    ) -> Result<Value, ProviderError> {
        agent.sending(&body, "input", None);
        let timeout = std::time::Duration::from_secs_f64(response_timeout(agent.cfg()));
        let want_stream = truthy(body.get("stream").unwrap_or(&Value::Bool(true)));
        let stall = if want_stream {
            Some(std::time::Duration::from_secs_f64(stall_timeout(agent.cfg())))
        } else {
            None
        };
        let cancel = agent.cancel_signal();
        let serialized_body = serde_json::to_string(&body).unwrap_or_default();
        let mut live: Option<ResponseStream> = None;
        let reply = {
            let agent_ref: &mut dyn AgentHost = &mut *agent;
            let live_ref = &mut live;
            let mut on_live = move |kind: &str, data: &Value| {
                live_ref.get_or_insert_with(ResponseStream::default).push(kind, data);
                agent_ref.on_stream(kind, data);
            };
            let request = HttpRequest {
                url,
                headers,
                body: serialized_body,
                timeout,
                stall_timeout: stall,
                stream: want_stream,
                listener: if want_stream { Some(&mut on_live) } else { None },
            };
            self.http().post_cancelable(request, cancel).await?
        };
        if !(200..300).contains(&reply.status) {
            return Err(reply_error(&reply).into());
        }
        let out = if is_sse_headers(&reply.headers)
            || (truthy(body.get("stream").unwrap_or(&Value::Null)) && !is_json_headers(&reply.headers))
        {
            if reply.events.is_some() {
                live.unwrap_or_default().finish()?
            } else {
                let events = iter_sse(vec![reply.body.into_bytes()]);
                read_stream(&events, |kind, data| {
                    if live.is_none() {
                        agent.on_stream(kind, data);
                    }
                })?
            }
        } else {
            let data: Value = serde_json::from_str(&reply.body).map_err(|e| {
                ProviderError::Other(format!("the API returned a response that could not be parsed ({e})"))
            })?;
            data
        };
        check_json_reply(out, |d| {
            matches!(
                d.get("status").and_then(Value::as_str),
                Some("completed" | "incomplete")
            ) && d.get("output").map(Value::is_array).unwrap_or(true)
        })
    }
}

impl Provider for Responses {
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

    fn digest(&self, resp: &Value, keep_reasoning: bool) -> Digest {
        let mut kept: Vec<Value> = Vec::new();
        let mut text = String::new();
        let empty = Vec::new();
        let outputs = resp.get("output").and_then(Value::as_array).unwrap_or(&empty);
        for it in outputs {
            match it.get("type").and_then(Value::as_str) {
                Some("reasoning") => {
                    if keep_reasoning && truthy(it.get("encrypted_content").unwrap_or(&Value::Null)) {
                        let mut obj = Map::new();
                        for k in ["type", "id", "summary", "encrypted_content", "content"] {
                            if let Some(v) = it.get(k) {
                                obj.insert(k.to_string(), v.clone());
                            }
                        }
                        kept.push(Value::Object(obj));
                    }
                }
                Some("message") if it.get("role").and_then(Value::as_str) == Some("user") => {
                    // Steered in mid-turn: the person's words.
                    kept.push(it.clone());
                }
                Some("message") => {
                    kept.push(json!({"type": "message",
                        "role": it.get("role").unwrap_or(&json!("assistant")),
                        "id": it.get("id"),
                        "content": it.get("content").unwrap_or(&json!([]))}));
                    text.push_str(&text_of(it.get("content")));
                }
                Some("function_call") => {
                    let mut obj = Map::new();
                    for k in ["type", "id", "call_id", "name", "arguments"] {
                        if let Some(v) = it.get(k) {
                            obj.insert(k.to_string(), v.clone());
                        }
                    }
                    kept.push(Value::Object(obj));
                }
                _ => kept.push(it.clone()),
            }
        }
        let calls = outputs
            .iter()
            .filter(|it| it.get("type").and_then(Value::as_str) == Some("function_call"))
            .map(|it| ToolCall {
                call_id: it.get("call_id").and_then(Value::as_str).map(str::to_string),
                name: it.get("name").and_then(Value::as_str).map(str::to_string),
                arguments: it
                    .get("arguments")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("{}")
                    .to_string(),
                invalid: None,
            })
            .collect();
        (kept, calls, text)
    }

    fn open_calls(&self, items: &[Value]) -> Vec<String> {
        let mut answered: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for it in items {
            if it.get("type").and_then(Value::as_str) == Some("function_call_output") {
                if let Some(id) = it.get("call_id").and_then(Value::as_str) {
                    answered.insert(id.to_string());
                }
            }
        }
        items
            .iter()
            .filter(|it| it.get("type").and_then(Value::as_str) == Some("function_call"))
            .filter_map(|it| it.get("call_id").and_then(Value::as_str))
            .filter(|id| !answered.contains(*id))
            .map(str::to_string)
            .collect()
    }

    fn pair_calls(&self, items: &mut Vec<Value>, text: &str) -> usize {
        // Each output goes after the run of calls and outputs its call belongs to.
        let have: std::collections::BTreeSet<String> = items
            .iter()
            .filter(|it| it.get("type").and_then(Value::as_str) == Some("function_call_output"))
            .filter_map(|it| it.get("call_id").and_then(Value::as_str).map(str::to_string))
            .collect();
        let mut out: Vec<Value> = Vec::new();
        let mut pending: Vec<String> = Vec::new();
        let mut added = 0;
        let mut all: Vec<Value> = items.clone();
        all.push(json!({}));
        for it in &all {
            let kind = it.get("type").and_then(Value::as_str);
            if !pending.is_empty() && !matches!(kind, Some("function_call" | "function_call_output")) {
                for id in &pending {
                    out.push(json!({"type": "function_call_output", "call_id": id, "output": text}));
                }
                added += pending.len();
                pending.clear();
            }
            if truthy(it) {
                out.push(it.clone());
            }
            if kind == Some("function_call") {
                if let Some(id) = it.get("call_id").and_then(Value::as_str) {
                    if !have.contains(id) {
                        pending.push(id.to_string());
                    }
                }
            }
        }
        *items = out;
        added
    }

    fn strip_images(&self, items: &mut Vec<Value>) -> usize {
        let mut removed = 0;
        for it in items.iter_mut() {
            let Some(content) = it.get("content").and_then(Value::as_array).cloned() else {
                continue;
            };
            let mut kept: Vec<Value> = Vec::new();
            for part in &content {
                if part.get("type").and_then(Value::as_str) == Some("input_image") {
                    removed += 1;
                    kept.push(json!({"type": "input_text", "text": IMAGE_REMOVED}));
                } else {
                    kept.push(part.clone());
                }
            }
            if let Some(obj) = it.as_object_mut() {
                obj.insert("content".into(), Value::Array(kept));
            }
        }
        removed
    }

    fn strip_reasoning(&self, items: &mut Vec<Value>) -> usize {
        let before = items.len();
        items.retain(|it| it.get("type").and_then(Value::as_str) != Some("reasoning"));
        before - items.len()
    }

    fn send<'a>(
        &'a self,
        agent: &'a mut dyn AgentHost,
        token: Option<&str>,
        kind: &str,
    ) -> PinFuture<'a, Result<Value, ProviderError>> {
        let body = self.body(agent, kind == "chatgpt");
        let url = format!(
            "{}/responses",
            agent
                .cfg()
                .get("api_base")
                .and_then(Value::as_str)
                .unwrap_or(self.api_base())
                .trim_end_matches('/')
        );
        let mut headers = BTreeMap::new();
        headers.insert("Content-Type".into(), "application/json".into());
        if let Some(token) = token {
            headers.insert("Authorization".into(), format!("Bearer {token}"));
        }
        if agent.cfg().get("prompt_cache_key").map(truthy).unwrap_or(true) {
            // Session affinity. Without this header the ChatGPT sign-in route sent each call to a different cache.
            headers.insert("session_id".into(), session_uuid(&agent.session_id()));
        }
        Box::pin(async move { self.send_http(agent, &url, headers, body).await })
    }
}
