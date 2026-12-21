//! OpenAI-compatible Chat Completions (OpenRouter, Gemini, DeepSeek, Kimi, Qwen, vLLM, Ollama, ...).
//!
//! The transcript is the `messages` list without the system message, which comes from prompt.md. Vendors disagree
//! about how to ask for reasoning, so the effort is translated into each one's own field names.

use crate::imagefiles;
use crate::providers::*;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

/// Hosts whose models expect earlier reasoning back during tool-call turns.
const INTERLEAVED_HOSTS: &[&str] = &[
    "deepseek.com",
    "moonshot.ai",
    "moonshot.cn",
    "kimi.ai",
    "kimi.com",
    "bigmodel.cn",
    "z.ai",
    "minimax.io",
    "minimax.cn",
    "minimaxi.com",
    "aliyuncs.com",
    "qwencloud.com",
];

/// Exact or subdomain match against a domain label boundary (e.g. `z.ai` does NOT match `buzz.ai`,
/// and `openrouter.ai` does NOT match `openrouter.ai.evil.com`).
pub(crate) fn host_matches(host: &str, domain: &str) -> bool {
    host == domain
        || (host.len() > domain.len()
            && host.ends_with(domain)
            && host.as_bytes()[host.len() - domain.len() - 1] == b'.')
}

/// Model families that interleave reasoning with tool calls.
pub fn interleaved_model(slug: &str) -> bool {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(
            r"^(?:deepseek-(?:reasoner|r\d|v3\.2|v[4-9]|flash)|kimi-k[2-9]|glm-(?:4\.[5-9]|[5-9])|minimax-m[2-9]|qwen[3-9]|qwq)",
        )
        .expect("valid regex")
    });
    re.is_match(slug)
}

const MISTRAL_MODELS: &[&str] = &["mistral", "codestral", "devstral", "ministral", "pixtral"];

/// (host, the raw model name, its slug) of a Chat session.
pub fn chat_target(api_base: Option<&Value>, model: Option<&Value>) -> (String, String, String) {
    let host = api_base
        .and_then(Value::as_str)
        .and_then(|base| url::Url::parse(base).ok())
        .and_then(|u| u.host_str().map(str::to_lowercase))
        .unwrap_or_default();
    let raw = model.and_then(Value::as_str).unwrap_or_default().to_lowercase();
    let slug = raw
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .split('@')
        .next()
        .unwrap_or_default()
        .to_string();
    (host, raw, slug)
}

/// (send_reasoning, fill_empty_on_tool_calls).
///
/// DeepSeek, Moonshot/Kimi, Z.ai/GLM, MiniMax and Qwen expect earlier `reasoning_content` back during tool-call turns
/// (DeepSeek and Kimi reject a missing field with HTTP 400); OpenRouter verifies `reasoning_details`. Generic
/// compatible servers often reject unknown fields on assistant messages.
pub fn chat_sends_reasoning(setting: &Value, host: &str, slug: &str, items: &[Value]) -> (bool, bool) {
    static FILL_EMPTY_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let interleaved = INTERLEAVED_HOSTS.iter().any(|h| host_matches(host, h))
        || interleaved_model(slug)
        || items
            .iter()
            .any(|i| i.get("reasoning_details").map(truthy).unwrap_or(false));
    let fill_empty_re = FILL_EMPTY_RE.get_or_init(|| {
        regex::Regex::new(r"^(?:deepseek-(?:reasoner|r\d|v[4-9])|kimi-k[2-9]|glm-)").expect("valid regex")
    });
    let fill_empty = [
        "deepseek.com",
        "moonshot.ai",
        "moonshot.cn",
        "kimi.ai",
        "kimi.com",
        "bigmodel.cn",
        "z.ai",
    ]
    .iter()
    .any(|h| host_matches(host, h))
        || fill_empty_re.is_match(slug);
    match setting {
        Value::Bool(true) => return (true, fill_empty),
        Value::Bool(false) => return (false, false),
        Value::String(s) if matches!(s.as_str(), "on" | "true" | "always") => return (true, fill_empty),
        Value::String(s) if matches!(s.as_str(), "off" | "false" | "never") => return (false, false),
        _ => {}
    }
    (interleaved || host_matches(host, "openrouter.ai"), fill_empty)
}

/// Use the provider's field names without changing effort levels. `request_extra` overrides these fields.
/// None when neither the service nor the model is a known one, so that nobody can say which field it takes.
pub fn chat_effort(effort: Option<&Value>, host: &str, slug: &str) -> Option<Map<String, Value>> {
    let mut out = Map::new();
    let Some(effort) = effort.filter(|e| truthy(e)) else {
        return Some(out);
    };
    let eff = match effort {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let off = matches!(eff.as_str(), "none" | "off");
    let starts = |prefixes: &[&str]| prefixes.iter().any(|p| slug.starts_with(p));
    if host_matches(host, "openrouter.ai") {
        out.insert(
            "reasoning".into(),
            json!({"effort": if off { "none" } else { eff.as_str() }}),
        );
    } else if host_matches(host, "mistral.ai") && slug.starts_with("deepseek-v4") {
        // Hosted DeepSeek takes Mistral's effort field, not the native DeepSeek thinking toggle.
        out.insert(
            "reasoning_effort".into(),
            json!(if off { "none" } else { eff.as_str() }),
        );
    } else if host_matches(host, "deepseek.com") || starts(&["deepseek-reasoner", "deepseek-v3.2", "deepseek-v4"]) {
        if off {
            out.insert("thinking".into(), json!({"type": "disabled"}));
        } else {
            out.insert("thinking".into(), json!({"type": "enabled"}));
            if starts(&["deepseek-v4", "deepseek-flash"]) {
                out.insert("reasoning_effort".into(), json!(eff));
            }
        }
    } else if ["moonshot.ai", "moonshot.cn", "kimi.ai", "kimi.com"]
        .iter()
        .any(|h| host_matches(host, h))
        || starts(&["kimi-k2", "kimi-k3"])
    {
        if slug.starts_with("kimi-k3") {
            if !off {
                out.insert("reasoning_effort".into(), json!(eff));
            }
        } else if slug.starts_with("kimi-k2.7") {
            out.insert("thinking".into(), json!({"type": "enabled"}));
        } else if starts(&["kimi-k2.5", "kimi-k2.6"]) {
            out.insert(
                "thinking".into(),
                json!({"type": if off { "disabled" } else { "enabled" }}),
            );
        }
    } else if ["bigmodel.cn", "z.ai"].iter().any(|h| host_matches(host, h))
        || starts(&["glm-4.5", "glm-4.6", "glm-4.7", "glm-5"])
    {
        static LATE_GLM_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
        let late = LATE_GLM_RE
            .get_or_init(|| regex::Regex::new(r"glm-(?:5\.[3-9]|[6-9])").expect("valid regex"))
            .is_match(slug);
        if late {
            // GLM-5.3 and later always think; disabled -> error.
            out.insert("thinking".into(), json!({"type": "enabled"}));
            if !off {
                out.insert("reasoning_effort".into(), json!(eff));
            }
        } else if slug.starts_with("glm-5.2") && !off {
            out.insert("thinking".into(), json!({"type": "enabled"}));
            out.insert("reasoning_effort".into(), json!(eff));
        } else {
            out.insert(
                "thinking".into(),
                json!({"type": if off { "disabled" } else { "enabled" }}),
            );
        }
    } else if slug == "minimax-m4" && matches!(host, "api.minimax.io" | "api.minimax.cn" | "api.minimaxi.com") {
        // M4 always reasons adaptively; off/none are not valid effort values.
        if matches!(eff.as_str(), "low" | "medium" | "high" | "xhigh" | "max") {
            out.insert("reasoning_effort".into(), json!(eff));
        }
    } else if ["minimax.io", "minimax.cn", "minimaxi.com"]
        .iter()
        .any(|h| host_matches(host, h))
        || starts(&["minimax-m2", "minimax-m3"])
    {
        if slug.starts_with("minimax-m3.1") {
            // Always thinks, low to max; disabled/none -> 400.
            if !off {
                out.insert("reasoning_effort".into(), json!(eff));
            }
        } else if slug.starts_with("minimax-m3") {
            out.insert(
                "thinking".into(),
                json!({"type": if off { "disabled" } else { "adaptive" }}),
            );
        }
        // MiniMax-M2.x always thinks.
    } else if ["aliyuncs.com", "qwencloud.com"].iter().any(|h| host_matches(host, h)) {
        out.insert("enable_thinking".into(), json!(!off));
        if !off && starts(&["qwen3.8", "qwen4"]) {
            out.insert("reasoning_effort".into(), json!(eff));
        }
    } else if host_matches(host, "mistral.ai") || starts(&["mistral-large-4", "mistral-medium-26", "mistral-medium-3"])
    {
        if slug.starts_with("mistral-large-4") {
            if !off {
                out.insert("reasoning_effort".into(), json!(eff));
            }
        } else if starts(&["mistral-medium-26", "mistral-medium-3"]) {
            out.insert(
                "reasoning_effort".into(),
                json!(if off { "none" } else { eff.as_str() }),
            );
        }
    } else if host_matches(host, "groq.com") && starts(&["gpt-oss", "qwen3"]) {
        if off {
            if slug.starts_with("qwen3") {
                out.insert("reasoning_effort".into(), json!("none"));
            }
        } else {
            out.insert("reasoning_effort".into(), json!(eff));
        }
    } else if host_matches(host, "generativelanguage.googleapis.com")
        || starts(&[
            "gemini-2.5",
            "gemini-3",
            "gemini-4",
            "o1",
            "o3",
            "o4",
            "gpt-5",
            "gpt-6",
            "grok-3-mini",
            "grok-4",
            "qwen3",
            "qwen4",
        ])
    {
        if off && host_matches(host, "generativelanguage.googleapis.com") {
            return Some(out);
        }
        out.insert("reasoning_effort".into(), json!(eff));
    } else {
        return None;
    }
    Some(out)
}

/// A Mistral-legal tool call ID (9 alphanumerics), stable across a session.
pub fn mistral_id(raw: Option<&Value>, mapping: &mut BTreeMap<String, String>) -> String {
    let s = raw.and_then(Value::as_str).unwrap_or_default().to_string();
    if let Some(done) = mapping.get(&s) {
        return done.clone();
    }
    let clean: String = s.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    let digest = crate::support::sha256_hex(s.as_bytes());
    let mut cand = if clean.len() >= 9 {
        clean.chars().take(9).collect::<String>()
    } else {
        format!("{clean}{digest}").chars().take(9).collect()
    };
    if cand.is_empty() {
        cand = "call00001".into();
    }
    let used: std::collections::BTreeSet<String> = mapping.values().cloned().collect();
    while used.contains(&cand) {
        cand = crate::support::sha256_hex(format!("{cand}x").as_bytes())
            .chars()
            .take(9)
            .collect();
    }
    mapping.insert(s, cand.clone());
    cand
}

/// Accumulate streamed indexed dicts (such as OpenRouter `reasoning_details`).
pub fn merge_stream_list(acc: &mut Vec<Value>, incoming: Option<&Value>) {
    let Some(Value::Array(items)) = incoming else {
        return;
    };
    for item in items {
        let Some(obj) = item.as_object() else { continue };
        let idx = obj.get("index").and_then(Value::as_u64).map(|i| i as usize);
        match idx {
            Some(idx) if idx < acc.len() && acc[idx].get("type") == obj.get("type") => {
                let current = acc[idx].as_object_mut().expect("object");
                for (k, v) in obj {
                    if matches!(k.as_str(), "text" | "summary" | "data" | "signature") {
                        if let Some(text) = v.as_str() {
                            match current.get_mut(k) {
                                Some(Value::String(existing)) => existing.push_str(text),
                                _ => {
                                    current.insert(k.clone(), Value::String(text.to_string()));
                                }
                            }
                        }
                    } else if !v.is_null() {
                        current.insert(k.clone(), v.clone());
                    }
                }
            }
            _ => acc.push(Value::Object(obj.clone())),
        }
    }
}

/// OpenRouter forwards Anthropic `cache_control` breakpoints on `anthropic/*` models.
pub fn mark_anthropic_cache(messages: &[Value]) -> Vec<Value> {
    if messages.is_empty() {
        return Vec::new();
    }
    let mut out: Vec<Value> = messages.to_vec();
    let mut targets = vec![0];
    if out.len() > 1 {
        targets.push(out.len() - 1);
    }
    for idx in targets {
        let content = out[idx].get("content").cloned().unwrap_or(Value::Null);
        match content {
            Value::String(s) if !s.is_empty() => {
                let mut obj = out[idx].as_object().unwrap().clone();
                obj.insert(
                    "content".into(),
                    json!([{"type": "text", "text": s, "cache_control": {"type": "ephemeral"}}]),
                );
                out[idx] = Value::Object(obj);
            }
            Value::Array(mut blocks) if blocks.last().is_some_and(|b| b.get("cache_control").is_none()) => {
                let last = blocks.len() - 1;
                if let Some(obj) = blocks[last].as_object() {
                    let mut marked = obj.clone();
                    marked.insert("cache_control".into(), json!({"type": "ephemeral"}));
                    blocks[last] = Value::Object(marked);
                    let mut msg = out[idx].as_object().unwrap().clone();
                    msg.insert("content".into(), Value::Array(blocks));
                    out[idx] = Value::Object(msg);
                }
            }
            _ => {}
        }
    }
    out
}

/// OpenAI-compatible Chat Completions provider.
#[derive(Default)]
pub struct Chat {
    /// Injectable HTTP transport; `None` uses [`ReqwestTransport`].
    pub transport: Option<std::sync::Arc<dyn HttpTransport>>,
    /// Remembers when the endpoint rejected `stream_options` so subsequent calls omit it.
    no_stream_options: std::sync::atomic::AtomicBool,
    /// The service, model and effort of the last [`guessed_effort`] that was refused, so that it is not sent again.
    refused_effort: std::sync::Mutex<Option<String>>,
}

/// The `reasoning_effort` to try with a service or model Drakon does not know, or None. Most compatible servers take
/// this field or ignore it; [`Chat::send`] leaves it out again where one refuses it.
fn guessed_effort(cfg: &Map<String, Value>, host: &str, slug: &str) -> Option<String> {
    let effort = cfg.get("reasoning_effort");
    if chat_effort(effort, host, slug).is_some() {
        return None;
    }
    // Someone who set the service's own field knows better.
    let by_hand = cfg
        .get("request_extra")
        .and_then(Value::as_object)
        .is_some_and(|extra| {
            ["reasoning_effort", "reasoning", "thinking", "enable_thinking"]
                .iter()
                .any(|field| extra.contains_key(*field))
        });
    match effort.and_then(Value::as_str) {
        Some(_) if by_hand => None,
        Some("off") => Some("none".into()),
        effort => effort.map(str::to_string),
    }
}

impl Chat {
    /// A Chat provider using the real HTTP transport.
    pub fn new() -> Self {
        Self::default()
    }

    fn http(&self) -> std::sync::Arc<dyn HttpTransport> {
        self.transport
            .clone()
            .unwrap_or_else(|| std::sync::Arc::new(ReqwestTransport))
    }
    /// The tool specs in Chat shape.
    pub fn tools(&self, specs: &[Value]) -> Vec<Value> {
        tool_specs_for(specs, CHAT)
    }

    /// Repair known content-part wrappers on send; the editable transcript keeps the original attachments and block
    /// names.
    pub fn normalize_parts(items: &[Value]) -> Vec<Value> {
        fn part(block: &Value) -> Value {
            let Some(obj) = block.as_object() else {
                return block.clone();
            };
            let kind = obj.get("type").and_then(Value::as_str).unwrap_or("");
            let mut cache = Map::new();
            if let Some(c) = obj.get("cache_control") {
                cache.insert("cache_control".into(), c.clone());
            }
            if matches!(kind, "input_text" | "output_text") {
                if let Some(text) = obj.get("text").and_then(Value::as_str) {
                    let mut out =
                        Map::from_iter([("type".to_string(), json!("text")), ("text".to_string(), json!(text))]);
                    out.extend(cache);
                    return Value::Object(out);
                }
            }
            if !matches!(kind, "image_url" | "input_image" | "image") {
                return block.clone();
            }
            let raw = obj.get("image_url");
            if kind == "image_url" {
                if let Some(url) = raw.and_then(|r| r.get("url")).and_then(Value::as_str) {
                    if !url.is_empty() {
                        return block.clone();
                    }
                }
            }
            let mut detail = obj.get("detail").cloned();
            let mut raw = raw.cloned();
            if kind == "image" {
                let source = obj.get("source");
                raw = None;
                if Anthropic::valid_image_source(source) {
                    let source = source.expect("source");
                    raw = Some(match source.get("type").and_then(Value::as_str) {
                        Some("url") => source.get("url").cloned().unwrap_or(Value::Null),
                        _ => json!(format!(
                            "data:{};base64,{}",
                            source.get("media_type").and_then(Value::as_str).unwrap_or_default(),
                            source.get("data").and_then(Value::as_str).unwrap_or_default()
                        )),
                    });
                }
            }
            // Models sometimes paste an entire image block into its own image_url field.
            while let Some(Value::Object(obj)) = raw.clone() {
                if let Some(d) = obj.get("detail") {
                    detail = Some(d.clone());
                }
                match obj.get("url") {
                    Some(Value::String(url)) if !url.is_empty() => {
                        raw = Some(Value::String(url.clone()));
                        break;
                    }
                    _ => raw = obj.get("image_url").cloned(),
                }
            }
            if let Some(Value::String(url)) = raw {
                if !url.is_empty() {
                    let mut inner = Map::from_iter([("url".to_string(), json!(url))]);
                    if matches!(detail.as_ref().and_then(Value::as_str), Some("auto" | "low" | "high")) {
                        inner.insert("detail".into(), detail.clone().unwrap_or(Value::Null));
                    }
                    let mut out = Map::from_iter([
                        ("type".to_string(), json!("image_url")),
                        ("image_url".to_string(), Value::Object(inner)),
                    ]);
                    out.extend(cache);
                    return Value::Object(out);
                }
            }
            let mut out = Map::from_iter([
                ("type".to_string(), json!("text")),
                (
                    "text".to_string(),
                    json!("[harness] image not sent: missing or invalid image URL or source."),
                ),
            ]);
            out.extend(cache);
            Value::Object(out)
        }
        items
            .iter()
            .map(|m| match m.get("content").and_then(Value::as_array) {
                Some(content) => {
                    let mut obj = m.as_object().unwrap().clone();
                    obj.insert("content".into(), Value::Array(content.iter().map(part).collect()));
                    Value::Object(obj)
                }
                None => m.clone(),
            })
            .collect()
    }

    /// The request body for this agent.
    pub fn body(&self, agent: &dyn AgentHost, no_stream_options: bool) -> Map<String, Value> {
        let cfg = agent.cfg();
        let get = |key: &str| cfg.get(key).cloned().unwrap_or(Value::Null);
        let (host, raw, slug) = chat_target(cfg.get("api_base"), cfg.get("model"));
        let items = crate::imagefiles::ImageHost::items(agent);
        let (send_reasoning, fill_empty) = chat_sends_reasoning(&get("send_reasoning"), &host, &slug, items);
        let mistral = host_matches(&host, "mistral.ai") || MISTRAL_MODELS.iter().any(|m| slug.starts_with(m));
        let mut id_map: BTreeMap<String, String> = BTreeMap::new();
        let mut messages: Vec<Value> = vec![json!({"role": "system", "content": agent.prompt()})];
        for it in Chat::normalize_parts(&imagefiles::outgoing(agent, self.name())) {
            let Some(obj) = it.as_object() else { continue };
            let role = obj.get("role").and_then(Value::as_str).unwrap_or("");
            if role == "assistant" {
                let mut m: Map<String, Value> = if send_reasoning {
                    obj.clone()
                } else {
                    obj.iter()
                        .filter(|(k, _)| !matches!(k.as_str(), "reasoning_content" | "reasoning" | "reasoning_details"))
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect()
                };
                let has_reasoning = ["reasoning_content", "reasoning", "reasoning_details"]
                    .iter()
                    .any(|k| m.get(*k).map(truthy).unwrap_or(false));
                let empty_content = m.get("content").map(|c| !truthy(c)).unwrap_or(true);
                let no_calls = m.get("tool_calls").map(|c| !truthy(c)).unwrap_or(true);
                if empty_content && no_calls && !(send_reasoning && has_reasoning) {
                    // Nothing to send (a cut-off reply); most APIs reject it.
                    continue;
                }
                if m.get("content").map(Value::is_null).unwrap_or(true) {
                    // Several OpenAI-compatible gateways reject null assistant content.
                    m.insert("content".into(), json!(""));
                }
                if send_reasoning && fill_empty && !no_calls && !m.contains_key("reasoning_content") {
                    let reasoning = m.get("reasoning").and_then(Value::as_str).unwrap_or("").to_string();
                    m.insert("reasoning_content".into(), json!(reasoning));
                }
                if mistral {
                    if let Some(Value::Array(calls)) = m.get("tool_calls").cloned() {
                        let rewritten: Vec<Value> = calls
                            .iter()
                            .map(|tc| {
                                let mut tc = tc.as_object().cloned().unwrap_or_default();
                                let id = mistral_id(tc.get("id"), &mut id_map);
                                tc.insert("id".into(), json!(id));
                                Value::Object(tc)
                            })
                            .collect();
                        m.insert("tool_calls".into(), Value::Array(rewritten));
                    }
                }
                messages.push(Value::Object(m));
            } else if role == "tool" {
                // A tool result the model wrote as content parts is refused by gateways that want a string there;
                // the transcript keeps what the model wrote.
                let mut m = obj.clone();
                let content = plain(m.get("content"));
                m.insert("content".into(), json!(content));
                if mistral {
                    let id = mistral_id(m.get("tool_call_id"), &mut id_map);
                    m.insert("tool_call_id".into(), json!(id));
                }
                messages.push(Value::Object(m));
            } else {
                if mistral
                    && role == "user"
                    && messages.last().and_then(|l| l.get("role")).and_then(Value::as_str) == Some("tool")
                {
                    messages.push(json!({"role": "assistant", "content": "Done."}));
                }
                messages.push(it.clone());
            }
        }
        if host_matches(&host, "openrouter.ai") && (raw.contains("anthropic/") || slug.starts_with("claude-")) {
            messages = mark_anthropic_cache(&messages);
        }
        let stream = cfg.get("stream").map(truthy).unwrap_or(true);
        let mut body = Map::new();
        body.insert(
            "model".into(),
            Value::String(deployment(
                cfg.get("model").and_then(Value::as_str).unwrap_or_default(),
                cfg.get("accounts"),
            )),
        );
        body.insert("messages".into(), Value::Array(messages));
        body.insert("tools".into(), Value::Array(self.tools(&agent.tools())));
        body.insert("stream".into(), Value::Bool(stream));
        if stream && !no_stream_options {
            body.insert("stream_options".into(), json!({"include_usage": true}));
        }
        if let Some(max) = cfg.get("max_output_tokens").and_then(Value::as_i64) {
            let key = if ["o1", "o3", "o4", "gpt-5", "gpt-6"].iter().any(|p| slug.starts_with(p)) {
                "max_completion_tokens"
            } else {
                "max_tokens"
            };
            body.insert(key.into(), Value::from(max));
        }
        body.extend(chat_effort(cfg.get("reasoning_effort"), &host, &slug).unwrap_or_default());
        if let Some(effort) = guessed_effort(cfg, &host, &slug) {
            if !self.was_refused(&host, &slug, &effort) {
                body.insert("reasoning_effort".into(), json!(effort));
            }
        }
        if let Some(Value::Object(extra)) = cfg.get("request_extra") {
            // Explicit user fields always win.
            body.extend(extra.clone());
        }
        body
    }

    fn was_refused(&self, host: &str, slug: &str, effort: &str) -> bool {
        let refused = self.refused_effort.lock().unwrap_or_else(|e| e.into_inner());
        refused.as_deref() == Some(&format!("{host} {slug} {effort}"))
    }

    /// Turn a non-streamed Chat reply into the normalized response.
    pub fn from_json(&self, data: &Value) -> Value {
        let empty = Vec::new();
        let choice = data
            .get("choices")
            .and_then(Value::as_array)
            .unwrap_or(&empty)
            .first()
            .cloned()
            .unwrap_or(json!({}));
        let msg = choice.get("message").cloned().unwrap_or(json!({}));
        let mut out = Map::new();
        out.insert("role".into(), json!("assistant"));
        out.insert("content".into(), choice_content(&msg));
        if let Some(calls) = msg.get("tool_calls").filter(|c| truthy(c)) {
            out.insert("tool_calls".into(), calls.clone());
        }
        let reasoning = msg
            .get("reasoning_content")
            .filter(|r| truthy(r))
            .or_else(|| msg.get("reasoning").filter(|r| truthy(r)));
        if let Some(reasoning) = reasoning {
            out.insert("reasoning_content".into(), reasoning.clone());
        }
        if let Some(details) = msg.get("reasoning_details").filter(|d| truthy(d)) {
            out.insert("reasoning_details".into(), details.clone());
        }
        let finish = choice.get("finish_reason").and_then(Value::as_str).unwrap_or("");
        let refusal = truthy(msg.get("refusal").unwrap_or(&Value::Null)) || finish == "content_filter";
        json!({
            "output": Value::Object(out),
            "usage": Chat::usage(data.get("usage").unwrap_or(&json!({}))),
            "model": data.get("model"),
            "status": if finish == "length" { "incomplete" } else { "completed" },
            "refusal": if refusal { json!({"type": "refusal"}) } else { Value::Null },
            "incomplete_details": if finish == "length" { json!({"reason": "length"}) } else { Value::Null },
        })
    }

    /// Usage in the Responses shape.
    pub fn usage(u: &Value) -> Value {
        let num = |v: Option<&Value>| v.and_then(Value::as_i64).unwrap_or(0);
        let details = u.get("prompt_tokens_details").cloned().unwrap_or(json!({}));
        // The first field that has a value, as Python's `a or b or 0`.
        let cached = details
            .get("cached_tokens")
            .filter(|v| truthy(v))
            .or_else(|| u.get("prompt_cache_hit_tokens").filter(|v| truthy(v)))
            .map(|v| num(Some(v)))
            .unwrap_or(0);
        let written = num(details.get("cache_write_tokens"));
        let mut out = Map::new();
        out.insert("input_tokens".into(), json!(num(u.get("prompt_tokens"))));
        out.insert(
            "input_tokens_details".into(),
            json!({"cached_tokens": cached, "cache_write_tokens": written}),
        );
        out.insert("output_tokens".into(), json!(num(u.get("completion_tokens"))));
        out.insert(
            "output_tokens_details".into(),
            json!({"reasoning_tokens": num(u.get("completion_tokens_details").and_then(|d| d.get("reasoning_tokens")))}),
        );
        Value::Object(out)
    }

    /// Read a streamed Chat reply, relaying text and reasoning deltas as Responses events.
    pub fn read_stream(&self, events: &[SseEvent], agent: &mut dyn AgentHost) -> Result<Value, ProviderError> {
        self.read_stream_inner(events, agent, true)
    }

    fn read_stream_inner(
        &self,
        events: &[SseEvent],
        agent: &mut dyn AgentHost,
        emit_deltas: bool,
    ) -> Result<Value, ProviderError> {
        let parsed = parse_sse_events(events);
        self.read_stream_parsed(&parsed, agent, emit_deltas)
    }

    fn read_stream_parsed(
        &self,
        events: &[(Option<String>, Value)],
        agent: &mut dyn AgentHost,
        emit_deltas: bool,
    ) -> Result<Value, ProviderError> {
        let mut content = String::new();
        let mut reasoning = String::new();
        let mut model: Option<Value> = None;
        let mut finish: Option<String> = None;
        let mut reasoning_details: Vec<Value> = Vec::new();
        let mut calls: BTreeMap<i64, Map<String, Value>> = BTreeMap::new();
        let mut usage = json!({});
        let mut done = false;
        let mut started_reasoning = false;
        let mut refused = false;
        for (_event, chunk) in events {
            if agent.is_cancelled() {
                return Err(ProviderError::Cancelled);
            }
            if chunk.as_str() == Some("[DONE]") {
                done = true;
                break;
            }
            if !chunk.is_object() {
                continue;
            }
            if let Some(error) = chunk.get("error").filter(|e| truthy(e)) {
                let err = if error.is_object() {
                    error.clone()
                } else {
                    json!({"message": error.as_str().unwrap_or_default()})
                };
                let code = err
                    .get("code")
                    .or_else(|| err.get("type"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                return Err(StreamFailure::new(code, json_text(&json!({"error": err})), None).into());
            }
            if let Some(m) = chunk.get("model").filter(|m| truthy(m)) {
                model = Some(m.clone());
            }
            if let Some(u) = chunk.get("usage").filter(|u| truthy(u)) {
                usage = u.clone();
            }
            for choice in chunk.get("choices").and_then(Value::as_array).into_iter().flatten() {
                let delta = choice.get("delta").cloned().unwrap_or(json!({}));
                refused = refused || delta.get("refusal").map(truthy).unwrap_or(false);
                if let Some(details) = delta.get("reasoning_details").filter(|d| truthy(d)) {
                    merge_stream_list(&mut reasoning_details, Some(details));
                }
                let piece = delta
                    .get("reasoning_content")
                    .filter(|p| truthy(p))
                    .or_else(|| delta.get("reasoning").filter(|p| truthy(p)));
                if let Some(Value::String(piece)) = piece {
                    if !started_reasoning {
                        started_reasoning = true;
                        if emit_deltas {
                            agent.on_stream("response.reasoning_summary_part.added", &json!({}));
                        }
                    }
                    reasoning.push_str(piece);
                    if emit_deltas {
                        agent.on_stream("response.reasoning_summary_text.delta", &json!({"delta": piece}));
                    }
                }
                if let Some(Value::String(piece)) = delta.get("content").filter(|c| truthy(c)) {
                    content.push_str(piece);
                    if emit_deltas {
                        agent.on_stream("response.output_text.delta", &json!({"delta": piece}));
                    }
                }
                for tc in delta.get("tool_calls").and_then(Value::as_array).into_iter().flatten() {
                    let index = tc.get("index").and_then(Value::as_i64).unwrap_or(calls.len() as i64);
                    let slot = calls.entry(index).or_insert_with(|| {
                        Map::from_iter([
                            ("id".to_string(), Value::Null),
                            ("type".to_string(), json!("function")),
                            ("function".to_string(), json!({"name": "", "arguments": ""})),
                        ])
                    });
                    if let Some(id) = tc.get("id").filter(|i| truthy(i)) {
                        slot.insert("id".into(), id.clone());
                    }
                    if let Some(function) = tc.get("function").and_then(Value::as_object) {
                        if !slot.get("function").map(Value::is_object).unwrap_or(false) {
                            slot.insert("function".into(), json!({"name": "", "arguments": ""}));
                        }
                        if let Some(Value::Object(cur_fn)) = slot.get_mut("function") {
                            if let Some(piece) = function.get("name").and_then(Value::as_str) {
                                if !piece.is_empty() {
                                    match cur_fn.get_mut("name") {
                                        Some(Value::String(s)) => s.push_str(piece),
                                        _ => {
                                            cur_fn.insert("name".into(), Value::String(piece.to_string()));
                                        }
                                    }
                                }
                            }
                            if let Some(piece) = function.get("arguments").and_then(Value::as_str) {
                                if !piece.is_empty() {
                                    match cur_fn.get_mut("arguments") {
                                        Some(Value::String(s)) => s.push_str(piece),
                                        _ => {
                                            cur_fn.insert("arguments".into(), Value::String(piece.to_string()));
                                        }
                                    }
                                }
                            }
                        }
                    }
                    // Keep vendor tool-call fields (e.g. Gemini's extra_content.google.thought_signature).
                    for (k, v) in tc.as_object().into_iter().flatten() {
                        if matches!(k.as_str(), "index" | "id" | "type" | "function") || v.is_null() {
                            continue;
                        }
                        match (slot.get(k), v) {
                            (Some(Value::Object(existing)), Value::Object(new)) => {
                                let mut merged = existing.clone();
                                merged.extend(new.clone());
                                slot.insert(k.clone(), Value::Object(merged));
                            }
                            _ => {
                                slot.insert(k.clone(), v.clone());
                            }
                        }
                    }
                }
                if let Some(reason) = choice.get("finish_reason").filter(|r| truthy(r)) {
                    finish = reason.as_str().map(str::to_string).or(Some(reason.to_string()));
                }
            }
        }
        if !done && finish.is_none() {
            return Err(StreamInterrupted("the stream ended before its final chunk".into()).into());
        }
        if started_reasoning {
            agent.on_stream("response.reasoning_summary_part.done", &json!({}));
        }
        agent.on_stream("response.output_item.done", &json!({}));
        agent.on_stream("response.completed", &json!({}));
        let mut msg = Map::new();
        msg.insert("role".into(), json!("assistant"));
        msg.insert(
            "content".into(),
            if !content.is_empty() {
                json!(content)
            } else if calls.is_empty() {
                Value::Null
            } else {
                json!("")
            },
        );
        if !calls.is_empty() {
            let mut list: Vec<Value> = Vec::new();
            for (n, (_, mut call)) in std::mem::take(&mut calls).into_iter().enumerate() {
                if !truthy(call.get("id").unwrap_or(&Value::Null)) {
                    call.insert("id".into(), json!(format!("call_{n}")));
                }
                list.push(Value::Object(call));
            }
            msg.insert("tool_calls".into(), Value::Array(list));
        }
        if !reasoning.is_empty() {
            msg.insert("reasoning_content".into(), json!(reasoning));
        }
        if !reasoning_details.is_empty() {
            msg.insert("reasoning_details".into(), Value::Array(reasoning_details));
        }
        let finish = finish.unwrap_or_default();
        Ok(json!({
            "output": Value::Object(msg),
            "usage": Chat::usage(&usage),
            "model": model,
            "status": if finish == "length" { "incomplete" } else { "completed" },
            "refusal": if refused || finish == "content_filter" { json!({"type": "refusal"}) } else { Value::Null },
            "incomplete_details": if finish == "length" { json!({"reason": "length"}) } else { Value::Null },
        }))
    }
}

fn choice_content(msg: &Value) -> Value {
    match msg.get("content") {
        Some(v) if truthy(v) => v.clone(),
        _ => json!(""),
    }
}

impl Provider for Chat {
    fn name(&self) -> &'static str {
        CHAT
    }

    fn api_base(&self) -> &str {
        // No default: set api_base for the service you use.
        ""
    }

    fn api_key_env(&self) -> &str {
        "OPENAI_API_KEY"
    }

    fn image_part(&self) -> &'static str {
        "an image_url part"
    }

    fn user(&self, parts: Vec<Value>) -> Value {
        chat_user(&parts)
    }

    fn note(&self, text: &str) -> Value {
        json!({"role": "user", "content": text})
    }

    fn add_note(&self, agent: &mut dyn AgentHost, text: &str) {
        agent.push_note_item(self.note(text));
    }

    fn tool_result(&self, call_id: Option<&str>, output: &str) -> Value {
        json!({"role": "tool", "tool_call_id": call_id, "content": output})
    }

    fn pair_calls(&self, items: &mut Vec<Value>, text: &str) -> usize {
        // Missing tool messages go right after their assistant message, which must be followed by tool messages.
        let missing: std::collections::BTreeSet<String> = self.open_calls(items).into_iter().collect();
        if missing.is_empty() {
            return 0;
        }
        let mut out = Vec::with_capacity(items.len() + missing.len());
        let mut added = 0;
        for item in std::mem::take(items) {
            let missing_ids: Vec<String> = if item.get("role").and_then(Value::as_str) == Some("assistant") {
                item.get("tool_calls")
                    .and_then(Value::as_array)
                    .map(|calls| {
                        calls
                            .iter()
                            .filter_map(|c| c.get("id").and_then(Value::as_str))
                            .filter(|id| missing.contains(*id))
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            out.push(item);
            added += missing_ids.len();
            for id in missing_ids {
                out.push(json!({"role": "tool", "tool_call_id": id, "content": text}));
            }
        }
        *items = out;
        added
    }

    fn digest(&self, resp: &Value, keep_reasoning: bool) -> Digest {
        let mut msg = match resp.get("output") {
            Some(Value::Object(obj)) => obj.clone(),
            _ => Map::from_iter([
                ("role".to_string(), json!("assistant")),
                ("content".to_string(), json!("")),
            ]),
        };
        if !keep_reasoning {
            for k in ["reasoning_content", "reasoning", "reasoning_details"] {
                msg.remove(k);
            }
        }
        let calls: Vec<ToolCall> = msg
            .get("tool_calls")
            .and_then(Value::as_array)
            .map(|calls| {
                calls
                    .iter()
                    .map(|c| {
                        let function = c.get("function").cloned().unwrap_or(json!({}));
                        ToolCall {
                            call_id: c.get("id").and_then(Value::as_str).map(str::to_string),
                            name: function.get("name").and_then(Value::as_str).map(str::to_string),
                            arguments: function
                                .get("arguments")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .unwrap_or("{}")
                                .to_string(),
                            invalid: None,
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        let text = text_of(msg.get("content"));
        (vec![Value::Object(msg)], calls, text)
    }

    fn open_calls(&self, items: &[Value]) -> Vec<String> {
        let mut answered: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for it in items {
            if it.get("role").and_then(Value::as_str) == Some("tool") {
                if let Some(id) = it.get("tool_call_id").and_then(Value::as_str) {
                    answered.insert(id.to_string());
                }
            }
        }
        let mut open = Vec::new();
        for it in items {
            if it.get("role").and_then(Value::as_str) != Some("assistant") {
                continue;
            }
            for call in it.get("tool_calls").and_then(Value::as_array).into_iter().flatten() {
                if let Some(id) = call.get("id").and_then(Value::as_str) {
                    if !answered.contains(id) {
                        open.push(id.to_string());
                    }
                }
            }
        }
        open
    }

    fn strip_images(&self, items: &mut Vec<Value>) -> usize {
        let mut removed = 0;
        for it in items.iter_mut() {
            let Some(content) = it.get("content").and_then(Value::as_array).cloned() else {
                continue;
            };
            let mut new = Vec::new();
            for part in &content {
                if matches!(
                    part.get("type").and_then(Value::as_str),
                    Some("image_url" | "input_image" | "image")
                ) {
                    removed += 1;
                    new.push(json!({"type": "text", "text": IMAGE_REMOVED}));
                } else {
                    new.push(part.clone());
                }
            }
            if let Some(obj) = it.as_object_mut() {
                obj.insert("content".into(), Value::Array(new));
            }
        }
        removed
    }

    fn strip_reasoning(&self, items: &mut Vec<Value>) -> usize {
        let mut removed = 0;
        for it in items.iter_mut() {
            if let Some(obj) = it.as_object_mut() {
                for key in ["reasoning_content", "reasoning", "reasoning_details"] {
                    if obj.remove(key).is_some() {
                        removed += 1;
                    }
                }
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
        if agent
            .cfg()
            .get("api_base")
            .and_then(Value::as_str)
            .map(|b| b.trim().is_empty())
            .unwrap_or(true)
        {
            return Box::pin(async {
                Err(HTTPStatusError::new(
                    400,
                    json_text(
                        &json!({"error": {"message": "openai-chat needs api_base, e.g. https://openrouter.ai/api/v1"}}),
                    ),
                    None,
                )
                .into())
            });
        }
        let token = token.map(str::to_string);
        let url = format!(
            "{}/chat/completions",
            agent
                .cfg()
                .get("api_base")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim_end_matches('/')
        );
        let host = url::Url::parse(&url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_lowercase))
            .unwrap_or_default();
        let session = session_uuid(&agent.session_id());
        let timeout = std::time::Duration::from_secs_f64(response_timeout(agent.cfg()));
        let stall = std::time::Duration::from_secs_f64(stall_timeout(agent.cfg()));
        let transport = self.http();
        let no_stream_options = self.no_stream_options.load(std::sync::atomic::Ordering::Relaxed)
            || agent.cfg().get("_no_stream_options").map(truthy).unwrap_or(false);
        let mut body = self.body(agent, no_stream_options);
        let (target, raw_model, slug) = chat_target(agent.cfg().get("api_base"), agent.cfg().get("model"));
        let guessed = guessed_effort(agent.cfg(), &target, &slug).filter(|_| body.contains_key("reasoning_effort"));
        agent.sending(&body, "messages", None);
        Box::pin(async move {
            let mut headers = BTreeMap::new();
            headers.insert("Content-Type".into(), "application/json".into());
            if let Some(token) = &token {
                headers.insert("Authorization".into(), format!("Bearer {token}"));
            }
            if host_matches(&host, "openrouter.ai") {
                headers.insert("x-session-id".into(), session);
            }
            let cancel = agent.cancel_signal();
            let want_stream = body.get("stream").map(truthy).unwrap_or(true);
            let stall_opt = want_stream.then_some(stall);
            let mut streamed_live = false;
            let mut reply = post_chat_request(
                &*transport,
                agent,
                &url,
                headers.clone(),
                serde_json::to_string(&body).unwrap_or_default(),
                timeout,
                stall_opt,
                want_stream,
                cancel.clone(),
                &mut streamed_live,
            )
            .await?;
            if reply.status == 400 && reply.body.contains("stream_options") && body.contains_key("stream_options") {
                self.no_stream_options.store(true, std::sync::atomic::Ordering::Relaxed);
                body.remove("stream_options");
                agent.sending(&body, "messages", None);
                streamed_live = false;
                reply = post_chat_request(
                    &*transport,
                    agent,
                    &url,
                    headers.clone(),
                    serde_json::to_string(&body).unwrap_or_default(),
                    timeout,
                    stall_opt,
                    want_stream,
                    cancel.clone(),
                    &mut streamed_live,
                )
                .await?;
            }
            // Services refuse the guessed field in words of their own ("does not support thinking"), so any refusal
            // is tried once without it. Only a success then shows that the field was the reason.
            if let Some(effort) = guessed.filter(|_| matches!(reply.status, 400 | 422)) {
                body.remove("reasoning_effort");
                agent.sending(&body, "messages", None);
                streamed_live = false;
                reply = post_chat_request(
                    &*transport,
                    agent,
                    &url,
                    headers,
                    serde_json::to_string(&body).unwrap_or_default(),
                    timeout,
                    stall_opt,
                    want_stream,
                    cancel,
                    &mut streamed_live,
                )
                .await?;
                if (200..300).contains(&reply.status) {
                    *self.refused_effort.lock().unwrap_or_else(|e| e.into_inner()) =
                        Some(format!("{target} {slug} {effort}"));
                    agent.notice(&format!(
                        "The service does not accept reasoning effort \"{effort}\" for {raw_model}, so it is left out and the \
                         model uses its own default."
                    ));
                }
            }
            if !(200..300).contains(&reply.status) {
                return Err(reply_error(&reply).into());
            }
            let streaming = is_sse_headers(&reply.headers) || (want_stream && !is_json_headers(&reply.headers));
            if streaming {
                // The body is server-sent events: assemble them into the normalized response.
                if let Some(parsed) = reply.events {
                    return self.read_stream_parsed(&parsed, agent, !streamed_live);
                }
                let events = iter_sse(vec![reply.body.into_bytes()]);
                return self.read_stream_inner(&events, agent, !streamed_live);
            }
            let data: Value = serde_json::from_str(&reply.body).map_err(|e| {
                ProviderError::Other(format!("the API returned a response that could not be parsed ({e})"))
            })?;
            let data = check_json_reply(data, |d| {
                let choice = d
                    .get("choices")
                    .and_then(Value::as_array)
                    .and_then(|c| c.first())
                    .cloned()
                    .unwrap_or(json!({}));
                choice.get("message").map(Value::is_object).unwrap_or(false)
                    && choice.get("finish_reason").map(|f| !f.is_null()).unwrap_or(false)
            })?;
            Ok(self.from_json(&data))
        })
    }
}

#[allow(clippy::too_many_arguments)]
async fn post_chat_request(
    transport: &dyn HttpTransport,
    agent: &mut dyn AgentHost,
    url: &str,
    headers: BTreeMap<String, String>,
    body: String,
    timeout: std::time::Duration,
    stall_timeout: Option<std::time::Duration>,
    want_stream: bool,
    cancel: Option<CancelSignal>,
    streamed_live: &mut bool,
) -> Result<HttpReply, ProviderError> {
    let mut live_started_reasoning = false;
    let agent_ref: &mut dyn AgentHost = &mut *agent;
    let mut on_live = move |_kind: &str, chunk: &Value| {
        *streamed_live = true;
        for choice in chunk.get("choices").and_then(Value::as_array).into_iter().flatten() {
            let Some(delta) = choice.get("delta") else { continue };
            let piece = delta
                .get("reasoning_content")
                .filter(|p| truthy(p))
                .or_else(|| delta.get("reasoning").filter(|p| truthy(p)));
            if let Some(Value::String(piece)) = piece {
                if !live_started_reasoning {
                    live_started_reasoning = true;
                    agent_ref.on_stream("response.reasoning_summary_part.added", &json!({}));
                }
                agent_ref.on_stream("response.reasoning_summary_text.delta", &json!({"delta": piece}));
            }
            if let Some(Value::String(piece)) = delta.get("content").filter(|c| truthy(c)) {
                agent_ref.on_stream("response.output_text.delta", &json!({"delta": piece}));
            }
        }
    };
    let request = HttpRequest {
        url,
        headers,
        body,
        timeout,
        stall_timeout,
        stream: want_stream,
        listener: if want_stream { Some(&mut on_live) } else { None },
    };
    transport.post_cancelable(request, cancel).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effort_maps_to_the_vendors_own_field() {
        let fields = |effort: Option<&Value>, host: &str, slug: &str| chat_effort(effort, host, slug).unwrap();
        assert_eq!(
            fields(Some(&json!("high")), "openrouter.ai", "x"),
            Map::from_iter([("reasoning".to_string(), json!({"effort": "high"}))])
        );
        assert_eq!(
            fields(Some(&json!("none")), "openrouter.ai", "x")["reasoning"]["effort"],
            "none"
        );
        assert_eq!(
            fields(Some(&json!("high")), "api.deepseek.com", "deepseek-v4-pro")["reasoning_effort"],
            "high"
        );
        assert_eq!(
            fields(Some(&json!("none")), "api.deepseek.com", "deepseek-chat")["thinking"]["type"],
            "disabled"
        );
        assert!(fields(Some(&json!("high")), "api.moonshot.ai", "kimi-k2.5")["thinking"]["type"] == "enabled");
        assert_eq!(
            fields(Some(&json!("high")), "generativelanguage.googleapis.com", "gemini-3")["reasoning_effort"],
            "high"
        );
        assert_eq!(
            fields(Some(&json!("none")), "generativelanguage.googleapis.com", "gemini-3"),
            Map::new()
        );
        assert_eq!(fields(None, "x", "y"), Map::new());
        // A known vendor without such a setting gets nothing; an unknown one is for `guessed_effort`.
        assert_eq!(fields(Some(&json!("high")), "api.minimax.io", "minimax-m2"), Map::new());
        assert_eq!(chat_effort(Some(&json!("high")), "api.example.com", "some-model"), None);
    }

    #[test]
    fn reasoning_is_sent_back_only_where_expected() {
        let items = vec![json!({"role": "assistant", "content": "", "tool_calls": [{"id": "c"}]})];
        assert_eq!(
            chat_sends_reasoning(&json!("auto"), "api.deepseek.com", "deepseek-chat", &items),
            (true, true)
        );
        assert_eq!(
            chat_sends_reasoning(&json!("auto"), "api.example.com", "some-model", &items),
            (false, false)
        );
        assert_eq!(
            chat_sends_reasoning(&json!(true), "api.example.com", "some-model", &items),
            (true, false)
        );
        assert_eq!(
            chat_sends_reasoning(&json!("off"), "api.deepseek.com", "deepseek-chat", &items),
            (false, false)
        );
        let with_details = vec![json!({"role": "assistant", "reasoning_details": [{"type": "summary"}]})];
        assert!(chat_sends_reasoning(&json!("auto"), "api.example.com", "some-model", &with_details).0);
    }

    #[test]
    fn mistral_ids_are_nine_alphanumerics_and_stable() {
        let mut map = BTreeMap::new();
        let id = mistral_id(Some(&json!("call|weird-id-1")), &mut map);
        assert_eq!(id.len(), 9);
        assert!(id.chars().all(|c| c.is_alphanumeric()));
        assert_eq!(id, mistral_id(Some(&json!("call|weird-id-1")), &mut map));
        let second = mistral_id(Some(&json!("other")), &mut map);
        assert_ne!(id, second, "a collision is resolved by hashing");
    }

    #[test]
    fn usage_is_normalized() {
        let u = Chat::usage(&json!({"prompt_tokens": 100, "completion_tokens": 20, "cost": 0.5,
            "prompt_tokens_details": {"cached_tokens": 80},
            "completion_tokens_details": {"reasoning_tokens": 5}}));
        assert_eq!(u["input_tokens"], 100);
        assert_eq!(u["input_tokens_details"]["cached_tokens"], 80);
        assert_eq!(u["output_tokens_details"]["reasoning_tokens"], 5);
        // A vendor's own cost figure is not kept.
        assert!(u.get("cost_usd").is_none());
    }

    #[test]
    fn cached_tokens_are_the_first_reported_field() {
        // Python's `a or b or 0`: a present but zero cached_tokens falls through to the vendor field.
        let u = Chat::usage(&json!({"prompt_tokens": 10,
            "prompt_tokens_details": {"cached_tokens": 0}, "prompt_cache_hit_tokens": 7}));
        assert_eq!(u["input_tokens_details"]["cached_tokens"], 7);
        let u = Chat::usage(&json!({"prompt_tokens": 10,
            "prompt_tokens_details": {"cached_tokens": 3}, "prompt_cache_hit_tokens": 7}));
        assert_eq!(u["input_tokens_details"]["cached_tokens"], 3);
    }

    #[test]
    fn a_streamed_chat_reply_assembles_text_and_calls() {
        let chunks = concat!(
            "data: {\"model\":\"m\",\"choices\":[{\"delta\":{\"reasoning_content\":\"think\",\"content\":\"Hel\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"bash\",\"arguments\":\"{\\\"command\\\":\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"ls\\\"}\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":2}}\n\n",
            "data: [DONE]\n\n"
        );
        let events = iter_sse(vec![chunks.as_bytes().to_vec()]);
        let mut host = ChatTestHost::default();
        let resp = Chat::default().read_stream(&events, &mut host).unwrap();
        assert_eq!(resp["output"]["content"], "Hello");
        assert_eq!(resp["output"]["reasoning_content"], "think");
        let (items, calls, text) = Chat::default().digest(&resp, true);
        assert_eq!(text, "Hello");
        assert_eq!(calls[0].call_id.as_deref(), Some("c1"));
        assert_eq!(calls[0].arguments, "{\"command\":\"ls\"}");
        assert_eq!(items[0]["tool_calls"][0]["function"]["name"], "bash");
    }

    #[test]
    fn a_cut_chat_stream_is_an_interruption() {
        let events = iter_sse(vec![
            b"data: {\"choices\":[{\"delta\":{\"content\":\"half\"}}]}\n\n".to_vec()
        ]);
        let mut host = ChatTestHost::default();
        match Chat::default().read_stream(&events, &mut host) {
            Err(ProviderError::Interrupted(_)) => {}
            other => panic!("expected an interruption, got {:?}", other.map(|_| "ok")),
        }
    }

    #[test]
    fn an_error_chunk_fails_the_call() {
        let events = iter_sse(vec![
            b"data: {\"error\":{\"code\":\"overloaded\",\"message\":\"busy\"}}\n\n".to_vec(),
        ]);
        let mut host = ChatTestHost::default();
        match Chat::default().read_stream(&events, &mut host) {
            Err(ProviderError::Failure(f)) => assert_eq!(f.code.as_deref(), Some("overloaded")),
            other => panic!("expected a failure, got {:?}", other.map(|_| "ok")),
        }
    }

    #[test]
    fn user_messages_become_text_or_parts() {
        let text = Chat::default().user(vec![
            json!({"type": "input_text", "text": "a"}),
            json!({"type": "input_text", "text": "b"}),
        ]);
        assert_eq!(text["content"], "ab");
        let parts = Chat::default().user(vec![json!({"type": "input_image", "image_url": "data:x"})]);
        assert_eq!(parts["content"][0]["type"], "image_url");
    }

    #[test]
    fn normalize_parts_repairs_wrapped_images() {
        let items = vec![json!({"role": "user", "content": [
            {"type": "input_text", "text": "hi"},
            {"type": "image_url", "image_url": {"image_url": {"url": "data:image/png;base64,AA"}, "detail": "low"}},
            {"type": "image_url", "image_url": {}},
        ]})];
        let out = Chat::normalize_parts(&items);
        assert_eq!(out[0]["content"][0], json!({"type": "text", "text": "hi"}));
        assert_eq!(out[0]["content"][1]["image_url"]["url"], "data:image/png;base64,AA");
        assert_eq!(out[0]["content"][1]["image_url"]["detail"], "low");
        assert_eq!(out[0]["content"][2]["type"], "text");
    }

    #[test]
    fn openrouter_cache_marks_are_added_for_anthropic_models() {
        let messages = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": "hello"}),
        ];
        let marked = mark_anthropic_cache(&messages);
        assert_eq!(marked[0]["content"][0]["cache_control"], json!({"type": "ephemeral"}));
        assert_eq!(marked[1]["content"][0]["cache_control"], json!({"type": "ephemeral"}));
    }

    #[test]
    fn mark_anthropic_cache_handles_empty_slice() {
        assert!(mark_anthropic_cache(&[]).is_empty());
    }

    #[test]
    fn mistral_id_uses_ascii_alphanumerics_only() {
        let mut map = BTreeMap::new();
        let id = mistral_id(Some(&json!("call_éüñ_123")), &mut map);
        assert_eq!(id.len(), 9);
        assert!(id.chars().all(|c| c.is_ascii_alphanumeric()));
    }

    #[test]
    fn mistral_body_normalizes_tool_content_to_plain_string() {
        let mut host = ChatTestHost::default();
        host.cfg.insert("api_base".into(), json!("https://api.mistral.ai/v1"));
        host.cfg.insert("model".into(), json!("mistral-large-latest"));
        host.items = vec![json!({
            "role": "tool",
            "tool_call_id": "call_abc_123",
            "content": [{"type": "text", "text": "hello"}, {"type": "text", "text": "world"}]
        })];
        let body = Chat::default().body(&host, false);
        let msgs = body["messages"].as_array().unwrap();
        let tool_msg = msgs.iter().find(|m| m["role"] == "tool").unwrap();
        assert!(tool_msg["content"].is_string());
        assert_eq!(tool_msg["content"].as_str().unwrap(), "helloworld");
        let tid = tool_msg["tool_call_id"].as_str().unwrap();
        assert_eq!(tid.len(), 9);
        assert!(tid.chars().all(|c| c.is_ascii_alphanumeric()));
    }

    #[tokio::test]
    async fn non_streaming_chat_send_validates_raw_json_before_normalization() {
        struct ScriptedTransport {
            replies: std::sync::Mutex<Vec<HttpReply>>,
            seen_bodies: std::sync::Mutex<Vec<Value>>,
        }
        impl HttpTransport for ScriptedTransport {
            fn post<'a>(
                &'a self,
                request: HttpRequest<'a>,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<HttpReply, ProviderError>> + Send + 'a>>
            {
                if let Ok(v) = serde_json::from_str::<Value>(&request.body) {
                    self.seen_bodies.lock().unwrap().push(v);
                }
                let reply = self.replies.lock().unwrap().remove(0);
                Box::pin(async move { Ok(reply) })
            }
        }

        let transport = std::sync::Arc::new(ScriptedTransport {
            replies: std::sync::Mutex::new(vec![HttpReply {
                status: 200,
                headers: BTreeMap::from([("content-type".into(), "application/json".into())]),
                body: json!({
                    "model": "gpt-test",
                    "choices": [{
                        "message": {"role": "assistant", "content": "Non-streaming works"},
                        "finish_reason": "stop"
                    }],
                    "usage": {"prompt_tokens": 11, "completion_tokens": 5}
                })
                .to_string(),
                events: None,
            }]),
            seen_bodies: std::sync::Mutex::new(Vec::new()),
        });
        let chat = Chat {
            transport: Some(transport.clone()),
            ..Chat::default()
        };
        let mut host = ChatTestHost::default();
        host.cfg.insert("api_base".into(), json!("https://example.invalid/v1"));
        host.cfg.insert("model".into(), json!("gpt-test"));
        host.cfg.insert("stream".into(), json!(false));

        let resp = chat.send(&mut host, Some("sk-test"), "api_key").await.unwrap();
        assert_eq!(resp["status"], "completed");
        assert_eq!(resp["output"]["content"], "Non-streaming works");
        assert_eq!(resp["usage"]["input_tokens"], 11);
        assert_eq!(resp["usage"]["output_tokens"], 5);
    }

    struct ScriptedTransport {
        replies: std::sync::Mutex<Vec<HttpReply>>,
        seen_bodies: std::sync::Mutex<Vec<Value>>,
    }
    impl HttpTransport for ScriptedTransport {
        fn post<'a>(
            &'a self,
            request: HttpRequest<'a>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<HttpReply, ProviderError>> + Send + 'a>>
        {
            if let Ok(v) = serde_json::from_str::<Value>(&request.body) {
                self.seen_bodies.lock().unwrap().push(v);
            }
            let reply = self.replies.lock().unwrap().remove(0);
            Box::pin(async move { Ok(reply) })
        }
    }

    fn scripted(replies: Vec<HttpReply>) -> (std::sync::Arc<ScriptedTransport>, Chat) {
        let transport = std::sync::Arc::new(ScriptedTransport {
            replies: std::sync::Mutex::new(replies),
            seen_bodies: std::sync::Mutex::new(Vec::new()),
        });
        let chat = Chat {
            transport: Some(transport.clone()),
            ..Chat::default()
        };
        (transport, chat)
    }

    fn refusal(status: u16, body: &str) -> HttpReply {
        HttpReply {
            status,
            headers: BTreeMap::new(),
            body: body.into(),
            events: None,
        }
    }

    fn ok_reply() -> HttpReply {
        HttpReply {
            status: 200,
            headers: BTreeMap::from([("content-type".into(), "text/event-stream".into())]),
            body:
                "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
                    .into(),
            events: None,
        }
    }

    /// The effort each request carried, and what the person was told.
    async fn efforts_sent(
        cfg: Value,
        replies: Vec<HttpReply>,
        sends: usize,
    ) -> (Vec<Value>, Vec<String>, Vec<Result<Value, ProviderError>>) {
        let (transport, chat) = scripted(replies);
        let mut host = ChatTestHost {
            cfg: cfg.as_object().unwrap().clone(),
            ..ChatTestHost::default()
        };
        host.cfg.insert("api_base".into(), json!("https://example.invalid/v1"));
        let mut results = Vec::new();
        for _ in 0..sends {
            results.push(chat.send(&mut host, Some("sk-test"), "api_key").await);
        }
        let seen = transport.seen_bodies.lock().unwrap();
        let efforts = seen
            .iter()
            .map(|b| b.get("reasoning_effort").cloned().unwrap_or(Value::Null))
            .collect();
        let notices = host.notices.lock().unwrap().clone();
        (efforts, notices, results)
    }

    #[tokio::test]
    async fn an_unknown_service_is_sent_the_effort_that_was_chosen() {
        let cfg = json!({"model": "su/subq-savant-1.5", "reasoning_effort": "max"});
        let (efforts, notices, _) = efforts_sent(cfg, vec![ok_reply()], 1).await;
        assert_eq!(efforts, [json!("max")]);
        assert!(notices.is_empty());

        // Someone who set the service's own field is left alone.
        let cfg = json!({"model": "m", "reasoning_effort": "max", "request_extra": {"reasoning": {"effort": "low"}}});
        let (efforts, _, _) = efforts_sent(cfg, vec![ok_reply()], 1).await;
        assert_eq!(efforts, [Value::Null]);
    }

    #[tokio::test]
    async fn an_effort_the_service_refuses_is_left_out_and_said_once() {
        let cfg = json!({"model": "llama3", "reasoning_effort": "high"});
        let no = refusal(400, r#"{"error":{"message":"\"llama3\" does not support thinking"}}"#);
        let (efforts, notices, results) = efforts_sent(cfg, vec![no, ok_reply(), ok_reply()], 2).await;
        assert!(results.iter().all(Result::is_ok));
        assert_eq!(efforts, [json!("high"), Value::Null, Value::Null]);
        assert_eq!(notices.len(), 1);
        assert!(notices[0].contains("\"high\" for llama3"), "{notices:?}");
    }

    #[tokio::test]
    async fn a_refusal_for_another_reason_keeps_its_error_and_the_effort() {
        let cfg = json!({"model": "m", "reasoning_effort": "high"});
        let bad = || refusal(400, r#"{"error":{"message":"messages: too long"}}"#);
        let (efforts, notices, results) = efforts_sent(cfg, vec![bad(), bad(), ok_reply()], 2).await;
        match &results[0] {
            Err(ProviderError::Status(err)) => assert!(err.body.contains("too long")),
            other => panic!("expected the service's error, got {:?}", other.as_ref().map(|_| "ok")),
        }
        assert!(results[1].is_ok());
        assert_eq!(efforts, [json!("high"), Value::Null, json!("high")]);
        assert!(notices.is_empty());
    }

    #[tokio::test]
    async fn a_known_service_that_refuses_an_effort_is_not_asked_again() {
        let cfg = json!({"model": "gpt-6", "reasoning_effort": "high"});
        let (efforts, _, results) = efforts_sent(cfg, vec![refusal(400, "bad reasoning_effort")], 1).await;
        assert!(results[0].is_err());
        assert_eq!(efforts, [json!("high")]);
    }

    #[tokio::test]
    async fn chat_send_persists_no_stream_options_after_400() {
        let ok_sse = ok_reply();
        let transport = std::sync::Arc::new(ScriptedTransport {
            replies: std::sync::Mutex::new(vec![
                HttpReply {
                    status: 400,
                    headers: BTreeMap::new(),
                    body: "unknown parameter: stream_options".into(),
                    events: None,
                },
                ok_sse.clone(),
                ok_sse,
            ]),
            seen_bodies: std::sync::Mutex::new(Vec::new()),
        });
        let chat = Chat {
            transport: Some(transport.clone()),
            ..Chat::default()
        };
        let mut host = ChatTestHost::default();
        host.cfg.insert("api_base".into(), json!("https://example.invalid/v1"));
        host.cfg.insert("model".into(), json!("gpt-test"));

        let _ = chat.send(&mut host, Some("sk-test"), "api_key").await.unwrap();
        let _ = chat.send(&mut host, Some("sk-test"), "api_key").await.unwrap();
        let seen = transport.seen_bodies.lock().unwrap();
        assert_eq!(seen.len(), 3);
        assert!(seen[0].get("stream_options").is_some());
        assert!(seen[1].get("stream_options").is_none());
        // Second send remembers no_stream_options and skips the failing 400 round-trip.
        assert!(seen[2].get("stream_options").is_none());
    }

    #[derive(Default)]
    struct ChatTestHost {
        events: std::sync::Arc<std::sync::Mutex<Vec<(String, Value)>>>,
        cfg: Map<String, Value>,
        items: Vec<Value>,
        notices: std::sync::Mutex<Vec<String>>,
    }

    impl crate::imagefiles::ImageHost for ChatTestHost {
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
            "openai-chat"
        }
    }

    impl AgentHost for ChatTestHost {
        fn notice(&self, text: &str) {
            self.notices.lock().unwrap().push(text.to_string());
        }
        fn cfg(&self) -> &Map<String, Value> {
            &self.cfg
        }
        fn prompt(&self) -> &str {
            "p"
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
        fn append_to_last_note(&mut self, _text: &str) {}
        fn push_note_item(&mut self, _item: Value) {}
        fn is_cancelled(&self) -> bool {
            false
        }
    }

    #[test]
    fn host_matches_rejects_suffix_and_substring_spoofing() {
        assert!(host_matches("z.ai", "z.ai"));
        assert!(host_matches("api.z.ai", "z.ai"));
        assert!(!host_matches("buzz.ai", "z.ai"));
        assert!(!host_matches("quiz.ai", "z.ai"));
        assert!(host_matches("openrouter.ai", "openrouter.ai"));
        assert!(host_matches("api.openrouter.ai", "openrouter.ai"));
        assert!(!host_matches("openrouter.ai.evil.com", "openrouter.ai"));
        assert!(!host_matches("evilopenrouter.ai", "openrouter.ai"));
        assert_eq!(chat_effort(Some(&json!("high")), "buzz.ai", "custom-model"), None);
        assert_eq!(
            chat_effort(Some(&json!("high")), "openrouter.ai.evil.com", "custom-model"),
            None
        );
        assert_eq!(
            chat_sends_reasoning(&json!("auto"), "buzz.ai", "custom-model", &[]),
            (false, false)
        );
        assert_eq!(
            chat_sends_reasoning(&json!("auto"), "openrouter.ai.evil.com", "custom-model", &[]),
            (false, false)
        );
    }
}
