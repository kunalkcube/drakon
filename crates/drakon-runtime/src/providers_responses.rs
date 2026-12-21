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
    /// The WebSocket transport for steerable calls; None means the real network.
    pub ws: Option<std::sync::Arc<dyn WsTransport>>,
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
        let items: Vec<Value> = sendable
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
        body.insert("instructions".into(), Value::String(agent.prompt().to_string()));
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

    fn ws_transport(&self) -> std::sync::Arc<dyn WsTransport> {
        self.ws.clone().unwrap_or_else(|| std::sync::Arc::new(LiveWs))
    }

    /// One model call over HTTP SSE (or plain JSON when the service ignores `stream`).
    pub async fn send_http(
        &self,
        agent: &mut dyn AgentHost,
        url: &str,
        headers: BTreeMap<String, String>,
        body: Map<String, Value>,
    ) -> Result<Value, ProviderError> {
        agent.set_last_transport("http");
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
        let mut streamed_live = false;
        let reply = {
            let agent_ref: &mut dyn AgentHost = &mut *agent;
            let streamed_live_ref = &mut streamed_live;
            let mut on_live = move |kind: &str, data: &Value| {
                *streamed_live_ref = true;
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
            if let Some(parsed) = reply.events {
                read_stream_parsed(&parsed, |kind, data| {
                    if !streamed_live {
                        agent.on_stream(kind, data);
                    }
                })?
            } else {
                let events = iter_sse(vec![reply.body.into_bytes()]);
                read_stream(&events, |kind, data| {
                    if !streamed_live {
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

    /// One model call over the WebSocket mode, steerable while it runs.
    ///
    /// A message the person sends meanwhile goes out as `response.steer`; once accepted, the service ends the
    /// response at its current item and continues in a new one that has the message. The responses of such a chain
    /// come back as one: their output items in order, with each steered message as a user message where it went in
    /// (`_steered` lists them, so the agent takes them out of its inbox), and the last one's status and usage (the
    /// earlier ones are counted here). A response that ends in a tool call is not continued: what was steered at it
    /// stays in the inbox for the next call.
    pub async fn send_ws(
        &self,
        agent: &mut dyn AgentHost,
        url: &str,
        headers: BTreeMap<String, String>,
        body: Map<String, Value>,
    ) -> Result<Value, ProviderError> {
        async fn ws_send(
            socket: &mut dyn WsSocket,
            value: &Value,
            timeout: std::time::Duration,
            cancel: Option<&crate::providers::CancelSignal>,
        ) -> Result<(), ProviderError> {
            let fut = tokio::time::timeout(timeout, socket.send_json(value));
            let res = match cancel {
                Some(sig) => tokio::select! {
                    biased;
                    _ = sig.cancelled() => return Err(ProviderError::Cancelled),
                    r = fut => r,
                },
                None => fut.await,
            };
            match res {
                Ok(inner) => inner,
                Err(_) => Err(ProviderError::Stalled(StreamStalled(format!(
                    "WebSocket send timed out after {}s",
                    timeout.as_secs()
                )))),
            }
        }

        agent.set_last_transport("websocket");
        let cancel = agent.cancel_signal();
        if agent.is_cancelled() || cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
            return Err(ProviderError::Cancelled);
        }
        let transport = self.ws_transport();
        let ws_url = if let Some(rest) = url.strip_prefix("https://") {
            format!("wss://{rest}")
        } else if let Some(rest) = url.strip_prefix("http://") {
            format!("ws://{rest}")
        } else {
            url.to_string()
        };
        let timeout = std::time::Duration::from_secs_f64(response_timeout(agent.cfg()));
        let mut socket = match &cancel {
            Some(sig) => tokio::select! {
                biased;
                _ = sig.cancelled() => return Err(ProviderError::Cancelled),
                res = transport.connect(&ws_url, &headers, timeout) => res?,
            },
            None => transport.connect(&ws_url, &headers, timeout).await?,
        };
        agent.sending(&body, "input", None);
        let mut request = body;
        request.remove("stream");
        request.remove("background");
        request.insert("type".into(), Value::String("response.create".into()));
        let mut state = WsState::default();
        let mut received_any = false;
        // What the interface queued while this call runs: taken here, sent as response.steer once a response id exists.
        let outgoing: std::sync::Arc<std::sync::Mutex<Vec<String>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let steer_notify = std::sync::Arc::new(tokio::sync::Notify::new());
        let typed_queue = outgoing.clone();
        let steer_slot = agent.steer_slot().clone();
        {
            let outgoing = outgoing.clone();
            let notify = steer_notify.clone();
            let mut slot = steer_slot.lock().unwrap_or_else(|e| e.into_inner());
            *slot = Some(std::sync::Arc::new(move |text: &str| {
                outgoing
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(text.to_string());
                notify.notify_one();
                true
            }));
        }
        let clear_steer = SteerClear { slot: steer_slot };
        let mut output: Vec<Value> = Vec::new();
        let mut consumed: Vec<String> = Vec::new();
        let mut items: Vec<(i64, Value)> = Vec::new();
        let mut last: Option<Map<String, Value>> = None;
        let mut streaming = true;
        if let Err(err) = ws_send(&mut *socket, &Value::Object(request), timeout, cancel.as_ref()).await {
            socket.close().await;
            return Err(match err {
                ProviderError::Network(detail) => ProviderError::Interrupted(StreamInterrupted(detail)),
                other => other,
            });
        }
        loop {
            if agent.is_cancelled() || cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
                socket.close().await;
                return Err(ProviderError::Cancelled);
            }
            // A message typed meanwhile joins the running response immediately.
            let typed: Vec<String> = std::mem::take(&mut *typed_queue.lock().unwrap_or_else(|e| e.into_inner()));
            for text in typed {
                match &state.current {
                    Some(current) => {
                        let steer = json!({
                            "type": "response.steer",
                            "previous_response_id": current,
                            "input": text
                        });
                        match ws_send(&mut *socket, &steer, timeout, cancel.as_ref()).await {
                            Ok(()) => state.pending.push(text),
                            Err(ProviderError::Cancelled) => {
                                socket.close().await;
                                return Err(ProviderError::Cancelled);
                            }
                            Err(_) => {}
                        }
                    }
                    None => state.early.push(text),
                }
            }
            let next = match &cancel {
                Some(sig) => tokio::select! {
                    biased;
                    _ = sig.cancelled() => {
                        socket.close().await;
                        return Err(ProviderError::Cancelled);
                    }
                    _ = steer_notify.notified() => continue,
                    res = tokio::time::timeout(timeout, socket.recv_json()) => res,
                },
                None => tokio::select! {
                    biased;
                    _ = steer_notify.notified() => continue,
                    res = tokio::time::timeout(timeout, socket.recv_json()) => res,
                },
            };
            let d = match next {
                Ok(Ok(msg)) => {
                    received_any = true;
                    msg
                }
                Ok(Err(err)) => {
                    socket.close().await;
                    return Err(match err {
                        ProviderError::Network(detail) => {
                            let _ = received_any;
                            ProviderError::Interrupted(StreamInterrupted(detail))
                        }
                        other => other,
                    });
                }
                Err(_) => {
                    socket.close().await;
                    return Err(ProviderError::Stalled(StreamStalled(format!(
                        "the service stopped sending data for {}s",
                        timeout.as_secs()
                    ))));
                }
            };
            let Some(obj) = d.as_object() else { continue };
            let kind = obj.get("type").and_then(Value::as_str).unwrap_or("").to_string();
            let mut ended = false;
            match kind.as_str() {
                "response.steer.accepted" => {
                    if !state.pending.is_empty() {
                        let text = state.pending.remove(0);
                        state.accepted.push(text);
                    }
                }
                "response.steer.failed" => {
                    if !state.pending.is_empty() {
                        state.pending.remove(0);
                    }
                }
                _ => {
                    if kind == "response.created" {
                        if state.current.is_some() || !state.accepted.is_empty() {
                            // A continuation: the previous response's items are complete but were never followed by
                            // its own completed event (the service ends it at the steer), so they are flushed now,
                            // then the steered messages appear where they went in.
                            let mut previous: Vec<(i64, Value)> = std::mem::take(&mut items);
                            previous.sort_by_key(|(index, _)| *index);
                            output.extend(previous.into_iter().map(|(_, item)| item));
                            for text in &state.accepted {
                                output.push(self.user(vec![json!({"type": "input_text", "text": text})]));
                                consumed.push(text.clone());
                            }
                            state.accepted.clear();
                        }
                        state.current = obj
                            .get("response")
                            .and_then(|r| r.get("id"))
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        let early = std::mem::take(&mut state.early);
                        for text in early {
                            let mut steer = Map::new();
                            steer.insert("type".into(), json!("response.steer"));
                            if let Some(current) = &state.current {
                                steer.insert("previous_response_id".into(), json!(current));
                            }
                            steer.insert("input".into(), json!(text));
                            match ws_send(&mut *socket, &Value::Object(steer), timeout, cancel.as_ref()).await {
                                Ok(()) => state.pending.push(text),
                                Err(ProviderError::Cancelled) => {
                                    socket.close().await;
                                    return Err(ProviderError::Cancelled);
                                }
                                Err(_) => {}
                            }
                        }
                        items.clear();
                        streaming = true;
                    }
                    agent.on_stream(&kind, &d);
                    match kind.as_str() {
                        "response.output_item.done" => {
                            if let Some(item) = obj.get("item").filter(|i| i.is_object()) {
                                let index = obj
                                    .get("output_index")
                                    .and_then(Value::as_i64)
                                    .unwrap_or(items.len() as i64);
                                items.push((index, item.clone()));
                            }
                        }
                        "response.completed" | "response.incomplete" => {
                            let mut final_obj = match obj.get("response") {
                                Some(Value::Object(o)) => o.clone(),
                                _ => Map::new(),
                            };
                            if !items.is_empty() {
                                let mut done_items = std::mem::take(&mut items);
                                done_items.sort_by_key(|(index, _)| *index);
                                final_obj.insert(
                                    "output".into(),
                                    Value::Array(done_items.into_iter().map(|(_, it)| it).collect()),
                                );
                            }
                            if let Some(output_items) = final_obj.get("output").and_then(Value::as_array) {
                                output.extend(output_items.iter().cloned());
                            }
                            if let Some(previous) = last.take() {
                                agent.account(&Value::Object(previous));
                            }
                            last = Some(final_obj);
                            streaming = false;
                            ended = true;
                        }
                        "response.failed" => {
                            let err = obj
                                .get("response")
                                .and_then(|r| r.get("error"))
                                .cloned()
                                .unwrap_or(Value::Null);
                            let code = err.get("code").and_then(Value::as_str).map(str::to_string);
                            socket.close().await;
                            return Err(StreamFailure::new(code, json_text(&json!({"error": err})), None).into());
                        }
                        "error" => {
                            let code = obj.get("code").and_then(Value::as_str).map(str::to_string).or_else(|| {
                                obj.get("error")
                                    .and_then(|e| e.get("code"))
                                    .and_then(Value::as_str)
                                    .map(str::to_string)
                            });
                            socket.close().await;
                            return Err(StreamFailure::new(code, json_text(&d), None).into());
                        }
                        _ => {}
                    }
                }
            }
            if !streaming && (ended || kind.starts_with("response.steer.")) {
                let calls = last
                    .as_ref()
                    .and_then(|l| l.get("output"))
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .any(|it| it.get("type").and_then(Value::as_str) == Some("function_call"))
                    })
                    .unwrap_or(false);
                if calls || (state.pending.is_empty() && state.accepted.is_empty()) {
                    // What is left waits in the inbox.
                    state.current = None;
                    break;
                }
            }
        }
        drop(clear_steer);
        socket.close().await;
        let mut result = last.unwrap_or_default();
        result.insert("output".into(), Value::Array(output));
        result.insert("_steered".into(), json!(consumed));
        Ok(Value::Object(result))
    }

    /// Whether this call goes over the WebSocket mode, where a message typed while the model works steers the
    /// running response instead of waiting for the next call. Only for an interface someone types into, and by
    /// default only where it exists: the GPT-6 family at OpenAI itself. `mid_turn_steering`: "auto", true or false.
    pub fn steerable(&self, agent: &dyn AgentHost) -> bool {
        let cfg = agent.cfg();
        let setting = cfg.get("mid_turn_steering").cloned().unwrap_or_else(|| json!("auto"));
        let off = matches!(setting, Value::Bool(false)) || setting.as_str() == Some("off");
        let ws_off = cfg.get("_ws_off").map(truthy).unwrap_or(false) || agent.ws_off();
        if off || !agent.steerable() || ws_off {
            return false;
        }
        if matches!(setting, Value::Bool(true)) || matches!(setting.as_str(), Some("on")) {
            return true;
        }
        let host = cfg
            .get("api_base")
            .and_then(Value::as_str)
            .and_then(|base| url::Url::parse(base).ok())
            .and_then(|u| u.host_str().map(str::to_string));
        let slug = cfg
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .to_lowercase();
        static GPT6_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
        let re = GPT6_RE.get_or_init(|| regex::Regex::new(r"^gpt-(?:[6-9]|\d{2,})(?:[.\-]|$)").expect("valid regex"));
        host.as_deref() == Some("api.openai.com") && re.is_match(&slug)
    }
}

/// Clears the agent's steering transport when the call ends.
struct SteerClear {
    slot: crate::agent::SteerHandle,
}

impl Drop for SteerClear {
    fn drop(&mut self) {
        *self.slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// The steering state of one WebSocket call.
#[derive(Default)]
struct WsState {
    current: Option<String>,
    pending: Vec<String>,
    accepted: Vec<String>,
    early: Vec<String>,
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

    fn steerable(&self, agent: &dyn AgentHost) -> bool {
        Responses::steerable(self, agent)
    }

    fn send<'a>(
        &'a self,
        agent: &'a mut dyn AgentHost,
        token: Option<&str>,
        kind: &str,
    ) -> PinFuture<'a, Result<Value, ProviderError>> {
        let agent: &mut (dyn AgentHost + '_) = agent;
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
        let steerable = Responses::steerable(self, agent);
        let transport = self.transport.clone();
        let ws = self.ws.clone();
        let request_agent = agent as &mut dyn AgentHost;
        Box::pin(async move {
            let this = Responses { transport, ws };
            if steerable {
                match this.send_ws(request_agent, &url, headers.clone(), body.clone()).await {
                    Ok(value) => return Ok(value),
                    Err(ProviderError::Status(err)) if matches!(err.status, 401 | 429) || err.status >= 500 => {
                        return Err(ProviderError::Status(err))
                    }
                    Err(ProviderError::Status(err)) => {
                        if request_agent.is_cancelled() {
                            return Err(ProviderError::Cancelled);
                        }
                        request_agent.fallback_http(&format!("WebSocket mode refused (HTTP {}).", err.status));
                    }
                    Err(ProviderError::Network(detail)) => {
                        if request_agent.is_cancelled() {
                            return Err(ProviderError::Cancelled);
                        }
                        request_agent.fallback_http(&format!("WebSocket connection failed ({detail})."));
                    }
                    Err(ProviderError::Other(detail)) => {
                        if request_agent.is_cancelled() {
                            return Err(ProviderError::Cancelled);
                        }
                        request_agent.fallback_http(&format!("WebSocket mode refused ({detail})."));
                    }
                    Err(other) => return Err(other),
                }
            }
            this.send_http(request_agent, &url, headers, body).await
        })
    }
}

/// One WebSocket connection, as the Responses provider needs it.
pub trait WsTransport: Send + Sync {
    fn connect<'a>(
        &'a self,
        url: &'a str,
        headers: &'a BTreeMap<String, String>,
        timeout: std::time::Duration,
    ) -> PinFuture<'a, Result<Box<dyn WsSocket>, ProviderError>>;
}

/// A live WebSocket connection.
pub trait WsSocket: Send {
    fn send_json<'a>(&'a mut self, value: &'a Value) -> PinFuture<'a, Result<(), ProviderError>>;
    fn recv_json(&mut self) -> PinFuture<'_, Result<Value, ProviderError>>;
    fn close(&mut self) -> PinFuture<'_, ()>;
}

/// The real WebSocket, through [`crate::wsclient`].
#[derive(Debug, Default, Clone)]
pub struct LiveWs;

fn map_ws_connect_err(err: crate::wsclient::WsError) -> ProviderError {
    match err {
        crate::wsclient::WsError::Handshake(h) => {
            ProviderError::Status(HTTPStatusError::new(h.status, h.body, retry_after(Some(&h.headers))))
        }
        crate::wsclient::WsError::Connection(detail) => ProviderError::Network(detail),
    }
}

impl WsTransport for LiveWs {
    fn connect<'a>(
        &'a self,
        url: &'a str,
        headers: &'a BTreeMap<String, String>,
        timeout: std::time::Duration,
    ) -> PinFuture<'a, Result<Box<dyn WsSocket>, ProviderError>> {
        Box::pin(async move {
            let pairs: Vec<(&str, &str)> = headers.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
            let socket = crate::wsclient::WebSocket::connect(url, &pairs, timeout)
                .await
                .map_err(map_ws_connect_err)?;
            Ok(Box::new(LiveSocket { socket: Some(socket) }) as Box<dyn WsSocket>)
        })
    }
}

struct LiveSocket {
    socket: Option<crate::wsclient::WebSocket>,
}

impl WsSocket for LiveSocket {
    fn send_json<'a>(&'a mut self, value: &'a Value) -> PinFuture<'a, Result<(), ProviderError>> {
        Box::pin(async move {
            let Some(socket) = self.socket.as_mut() else {
                return Err(ProviderError::Interrupted(StreamInterrupted(
                    "WebSocket is closed".into(),
                )));
            };
            socket
                .send_json(value)
                .await
                .map_err(|e| ProviderError::Interrupted(StreamInterrupted(e.0)))
        })
    }

    fn recv_json(&mut self) -> PinFuture<'_, Result<Value, ProviderError>> {
        Box::pin(async move {
            let Some(socket) = self.socket.as_mut() else {
                return Err(ProviderError::Interrupted(StreamInterrupted(
                    "WebSocket is closed".into(),
                )));
            };
            socket
                .recv_json()
                .await
                .map_err(|e| ProviderError::Interrupted(StreamInterrupted(e.0)))
        })
    }

    fn close(&mut self) -> PinFuture<'_, ()> {
        Box::pin(async move {
            if let Some(socket) = self.socket.take() {
                socket.close().await;
            }
        })
    }
}

#[cfg(test)]
mod ws_tests {
    use super::*;
    use crate::providers::PinFuture;
    use crate::providers_responses::{WsSocket, WsTransport};
    use std::sync::{Arc, Mutex};

    /// A socket that replays scripted messages and records what was sent.
    struct ScriptedSocket {
        incoming: Arc<Mutex<Vec<Value>>>,
        sent: Arc<Mutex<Vec<Value>>>,
    }

    impl WsSocket for ScriptedSocket {
        fn send_json<'a>(&'a mut self, value: &'a Value) -> PinFuture<'a, Result<(), ProviderError>> {
            self.sent.lock().unwrap().push(value.clone());
            Box::pin(async { Ok(()) })
        }

        fn recv_json(&mut self) -> PinFuture<'_, Result<Value, ProviderError>> {
            let incoming = self.incoming.clone();
            Box::pin(async move {
                // Like a real service, there is a pause between messages: the window a person types in.
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                let mut guard = incoming.lock().unwrap();
                if guard.is_empty() {
                    Err(ProviderError::Interrupted(StreamInterrupted("closed".into())))
                } else {
                    Ok(guard.remove(0))
                }
            })
        }

        fn close(&mut self) -> PinFuture<'_, ()> {
            Box::pin(async {})
        }
    }

    struct ScriptedWs {
        incoming: Arc<Mutex<Vec<Value>>>,
        sent: Arc<Mutex<Vec<Value>>>,
    }

    impl WsTransport for ScriptedWs {
        fn connect<'a>(
            &'a self,
            _url: &'a str,
            _headers: &'a BTreeMap<String, String>,
            _timeout: std::time::Duration,
        ) -> PinFuture<'a, Result<Box<dyn WsSocket>, ProviderError>> {
            let socket = ScriptedSocket {
                incoming: self.incoming.clone(),
                sent: self.sent.clone(),
            };
            Box::pin(async move { Ok(Box::new(socket) as Box<dyn WsSocket>) })
        }
    }

    #[test]
    fn a_message_typed_mid_turn_is_steered_and_consumed() {
        let incoming = Arc::new(Mutex::new(vec![
            json!({"type": "response.created", "response": {"id": "resp_1"}}),
            json!({"type": "response.output_item.done", "output_index": 0,
                   "item": {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "working"}]}}),
            json!({"type": "response.steer.accepted"}),
            json!({"type": "response.created", "response": {"id": "resp_2"}}),
            json!({"type": "response.output_item.done", "output_index": 0,
                   "item": {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "done"}]}}),
            json!({"type": "response.completed", "response": {"id": "resp_2", "status": "completed", "usage": {}}}),
        ]));
        let sent = Arc::new(Mutex::new(Vec::new()));
        let provider = Responses {
            transport: None,
            ws: Some(Arc::new(ScriptedWs {
                incoming: incoming.clone(),
                sent: sent.clone(),
            })),
        };
        let mut host = WsHost::default();
        host.cfg.insert("mid_turn_steering".into(), json!(true));
        // The interface types into the call through the installed handle while it runs.
        let slot_holder = host.steer.clone();
        let typer = std::thread::spawn(move || {
            // Wait for the call to install its handle, then type.
            for _ in 0..200 {
                if slot_holder.lock().unwrap().is_some() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let slot = slot_holder.lock().unwrap();
            let sender = slot.as_ref().expect("a steerable call installs its handle");
            assert!(sender("please also check the tests"));
        });
        let handle = crate::agent::Agent::runtime_handle().unwrap();
        let body = json!({"model": "gpt-6-astra", "input": []})
            .as_object()
            .unwrap()
            .clone();
        let reply = crate::agent::drive(
            &handle,
            provider.send_ws(&mut host, "http://127.0.0.1:1/v1/responses", BTreeMap::new(), body),
        )
        .unwrap();
        typer.join().unwrap();
        assert_eq!(reply["_steered"], json!(["please also check the tests"]));
        assert_eq!(reply["status"], "completed");
        let sent = sent.lock().unwrap().clone();
        assert_eq!(sent[0]["type"], "response.create");
        assert!(
            sent.iter().any(|m| m["type"] == "response.steer"
                && m["input"] == "please also check the tests"
                && m["previous_response_id"] == "resp_1"),
            "{sent:?}"
        );
        // Both responses of the chain are in the output, the steered message as a user item.
        let output = reply["output"].as_array().unwrap();
        assert!(output
            .iter()
            .any(|i| i["role"] == "user" && i["content"][0]["text"] == "please also check the tests"));
        assert_eq!(output.iter().filter(|i| i["role"] == "assistant").count(), 2);
        // The steering handle is gone once the call is over.
        assert!(host.steer_slot().lock().unwrap().is_none());
    }

    #[test]
    fn handshake_error_maps_to_http_status_with_retry_after() {
        let mut headers = BTreeMap::new();
        headers.insert("Retry-After".into(), "7".into());
        let err = map_ws_connect_err(crate::wsclient::WsError::Handshake(crate::wsclient::HandshakeError {
            status: 429,
            body: "rate limited".into(),
            headers,
        }));
        match err {
            ProviderError::Status(status) => {
                assert_eq!(status.status, 429);
                assert_eq!(status.body, "rate limited");
                assert_eq!(status.retry_after, Some(7.0));
            }
            other => panic!("expected ProviderError::Status, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn ws_recv_stalls_on_timeout_and_cancels_promptly() {
        struct HangingSocket;
        impl WsSocket for HangingSocket {
            fn send_json<'a>(&'a mut self, _value: &'a Value) -> PinFuture<'a, Result<(), ProviderError>> {
                Box::pin(async { Ok(()) })
            }
            fn recv_json(&mut self) -> PinFuture<'_, Result<Value, ProviderError>> {
                Box::pin(async {
                    tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                    Err(ProviderError::Interrupted(StreamInterrupted("closed".into())))
                })
            }
            fn close(&mut self) -> PinFuture<'_, ()> {
                Box::pin(async {})
            }
        }
        struct HangingWs;
        impl WsTransport for HangingWs {
            fn connect<'a>(
                &'a self,
                _url: &'a str,
                _headers: &'a BTreeMap<String, String>,
                _timeout: std::time::Duration,
            ) -> PinFuture<'a, Result<Box<dyn WsSocket>, ProviderError>> {
                Box::pin(async { Ok(Box::new(HangingSocket) as Box<dyn WsSocket>) })
            }
        }
        let provider = Responses {
            transport: None,
            ws: Some(Arc::new(HangingWs)),
        };
        let mut host = WsHost::default();
        host.cfg.insert("stream_idle_timeout_ms".into(), json!(50));
        let body = json!({"model": "gpt-6-astra", "input": []})
            .as_object()
            .unwrap()
            .clone();
        let err = provider
            .send_ws(&mut host, "http://127.0.0.1:1/v1/responses", BTreeMap::new(), body)
            .await
            .unwrap_err();
        assert!(
            matches!(err, ProviderError::Stalled(_)),
            "expected Stalled, got {err:?}"
        );
        assert_eq!(host.last_transport.lock().unwrap().as_str(), "websocket");
    }

    #[tokio::test]
    async fn ws_early_steer_omits_previous_response_id_when_missing() {
        let incoming = Arc::new(Mutex::new(vec![
            json!({"type": "response.created", "response": {}}),
            json!({"type": "response.steer.accepted"}),
            json!({"type": "response.created", "response": {"id": "resp_2"}}),
            json!({"type": "response.completed", "response": {"id": "resp_2", "status": "completed", "usage": {}}}),
        ]));
        let sent = Arc::new(Mutex::new(Vec::new()));
        let provider = Responses {
            transport: None,
            ws: Some(Arc::new(ScriptedWs {
                incoming,
                sent: sent.clone(),
            })),
        };
        let mut host = WsHost::default();
        let slot_holder = host.steer.clone();
        let typer = tokio::spawn(async move {
            for _ in 0..100 {
                if let Some(sender) = slot_holder.lock().unwrap().clone() {
                    assert!(sender("early nudge"));
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        });
        let body = json!({"model": "gpt-6-astra", "input": []})
            .as_object()
            .unwrap()
            .clone();
        let _ = provider
            .send_ws(&mut host, "http://127.0.0.1:1/v1/responses", BTreeMap::new(), body)
            .await
            .unwrap();
        typer.await.unwrap();
        let sent = sent.lock().unwrap();
        let steer = sent
            .iter()
            .find(|m| m["type"] == "response.steer")
            .expect("expected early steer frame to be sent");
        assert!(
            steer.get("previous_response_id").is_none(),
            "unexpected null id: {steer}"
        );
    }

    #[derive(Default)]
    struct WsHost {
        cfg: Map<String, Value>,
        items: Vec<Value>,
        notes: Vec<Value>,
        steer: crate::agent::SteerHandle,
        last_transport: Arc<Mutex<String>>,
        fallback_calls: Arc<Mutex<Vec<String>>>,
    }

    impl crate::imagefiles::ImageHost for WsHost {
        fn items(&self) -> &[Value] {
            &self.items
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
            RESPONSES
        }
    }

    impl crate::providers::AgentHost for WsHost {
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
        fn on_stream(&self, _kind: &str, _data: &Value) {}
        fn account(&mut self, _response: &Value) {}
        fn steerable(&self) -> bool {
            true
        }
        fn fallback_http(&self, detail: &str) {
            self.fallback_calls.lock().unwrap().push(detail.to_string());
        }
        fn request_ends(&self) -> Vec<usize> {
            Vec::new()
        }
        fn set_request_ends(&mut self, _ends: Vec<usize>) {}
        fn steer_slot(&self) -> &crate::agent::SteerHandle {
            &self.steer
        }
        fn append_to_last_note(&mut self, _text: &str) {}
        fn push_note_item(&mut self, item: Value) {
            self.notes.push(item);
        }
        fn is_cancelled(&self) -> bool {
            false
        }
        fn set_last_transport(&self, transport: &str) {
            *self.last_transport.lock().unwrap() = transport.to_string();
        }
    }

    #[tokio::test]
    async fn ws_mid_stream_drop_returns_interrupted_without_http_fallback() {
        struct DroppingSocket {
            sent_first: bool,
        }
        impl WsSocket for DroppingSocket {
            fn send_json<'a>(&'a mut self, _value: &'a Value) -> PinFuture<'a, Result<(), ProviderError>> {
                Box::pin(async { Ok(()) })
            }
            fn recv_json(&mut self) -> PinFuture<'_, Result<Value, ProviderError>> {
                Box::pin(async move {
                    if !self.sent_first {
                        self.sent_first = true;
                        Ok(json!({"type": "response.created", "response": {"id": "resp_1"}}))
                    } else {
                        Err(ProviderError::Network("connection reset mid-stream".into()))
                    }
                })
            }
            fn close(&mut self) -> PinFuture<'_, ()> {
                Box::pin(async {})
            }
        }
        struct DroppingWs;
        impl WsTransport for DroppingWs {
            fn connect<'a>(
                &'a self,
                _url: &'a str,
                _headers: &'a BTreeMap<String, String>,
                _timeout: std::time::Duration,
            ) -> PinFuture<'a, Result<Box<dyn WsSocket>, ProviderError>> {
                Box::pin(async { Ok(Box::new(DroppingSocket { sent_first: false }) as Box<dyn WsSocket>) })
            }
        }
        let provider = Responses {
            transport: None,
            ws: Some(Arc::new(DroppingWs)),
        };
        let mut host = WsHost::default();
        host.cfg.insert("mid_turn_steering".into(), json!(true));
        host.cfg.insert("model".into(), json!("gpt-6-astra"));
        let err = provider.send(&mut host, None, "api_key").await.unwrap_err();
        assert!(
            matches!(err, ProviderError::Interrupted(_)),
            "expected Interrupted, got {err:?}"
        );
        assert!(
            host.fallback_calls.lock().unwrap().is_empty(),
            "mid-stream drop must not fallback_http"
        );
    }
}
