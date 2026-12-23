//! Offline tests of the providers against local axum servers that speak the three wire formats.
//!
//! Each server answers with a scripted SSE stream or JSON body; nothing leaves the machine.

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Response};
use axum::routing::post;
use axum::Router;
use drakon_runtime::imagefiles::ImageHost;
use drakon_runtime::providers::{
    get, get_named, iter_sse, key_env, AgentHost, Anthropic, CancelSignal, Chat, HttpReply, HttpRequest, HttpTransport,
    Provider, ProviderError, ReqwestTransport, Responses,
};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
struct Seen {
    bodies: Arc<Mutex<Vec<Value>>>,
    headers: Arc<Mutex<Vec<BTreeMap<String, String>>>>,
    /// The SSE body every stream route answers with.
    script: Arc<Mutex<String>>,
    /// The status and body of the plain JSON route.
    json_reply: Arc<Mutex<(u16, String)>>,
}

async fn sse(State(seen): State<Seen>, body: String) -> Response<Body> {
    if let Ok(value) = serde_json::from_str::<Value>(&body) {
        seen.bodies.lock().unwrap().push(value);
    }
    let script = seen.script.lock().unwrap().clone();
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(Body::from(script))
        .unwrap()
}

/// /v1/messages answers a stream for a call and plain JSON for the zero-output keepalive.
async fn messages(State(seen): State<Seen>, headers: HeaderMap, body: String) -> Response<Body> {
    let value: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    if value.get("max_tokens").and_then(Value::as_i64) == Some(0) {
        return json_reply(State(seen), headers, body).await;
    }
    sse(State(seen), body).await
}

async fn json_reply(State(seen): State<Seen>, headers: HeaderMap, body: String) -> Response<Body> {
    if let Ok(value) = serde_json::from_str::<Value>(&body) {
        seen.bodies.lock().unwrap().push(value);
    }
    let mut map = BTreeMap::new();
    for (k, v) in headers.iter() {
        map.insert(k.to_string(), v.to_str().unwrap_or_default().to_string());
    }
    seen.headers.lock().unwrap().push(map);
    let (status, body) = seen.json_reply.lock().unwrap().clone();
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap()
}

/// Start a server; the returned URLs are the Responses, Messages and Chat endpoints of one port.
async fn start(script: &str, json_status: u16, json_body: &str) -> (String, Seen) {
    let seen = Seen::default();
    *seen.script.lock().unwrap() = script.to_string();
    *seen.json_reply.lock().unwrap() = (json_status, json_body.to_string());
    let app = Router::new()
        .route("/v1/responses", post(sse))
        .route("/v1/messages", post(messages))
        .route("/v1/chat/completions", post(sse))
        .route("/plain", post(json_reply))
        .route("/api/accounts/oauth/token", post(json_reply))
        .with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), seen)
}

/// A minimal agent for provider calls.
struct Host {
    cfg: Map<String, Value>,
    items: Vec<Value>,
    prompt: String,
    tools: Vec<Value>,
    accounted: Vec<Value>,
    ends: Vec<usize>,
    cancelled: bool,
    cancel: Option<CancelSignal>,
    stream_events: Arc<Mutex<Vec<(String, Value)>>>,
    stream_notify: Option<Arc<tokio::sync::Notify>>,
    notes: Vec<Value>,
}

impl Host {
    fn new(base: &str, provider: &str) -> Self {
        let cfg = json!({"model": "test-model", "api_base": base, "provider": provider,
                         "reasoning_effort": "high", "stream": true,
                         "workdir": std::env::temp_dir()})
        .as_object()
        .unwrap()
        .clone();
        Self {
            cfg,
            items: Vec::new(),
            prompt: "you are a test".into(),
            tools: vec![json!({"type": "function", "name": "bash",
                               "parameters": {"type": "object", "properties": {"command": {"type": "string"}}}})],
            accounted: Vec::new(),
            ends: Vec::new(),
            cancelled: false,
            cancel: None,
            stream_events: Arc::new(Mutex::new(Vec::new())),
            stream_notify: None,
            notes: Vec::new(),
        }
    }
}

impl ImageHost for Host {
    fn items(&self) -> &[Value] {
        &self.items
    }
    fn home(&self) -> &std::path::Path {
        std::path::Path::new("/tmp")
    }
    fn workdir(&self) -> std::path::PathBuf {
        std::env::temp_dir()
    }
    fn image_max_bytes(&self) -> Option<i64> {
        None
    }
    fn provider_name(&self) -> &str {
        self.cfg
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or("openai-responses")
    }
}

impl AgentHost for Host {
    fn cfg(&self) -> &Map<String, Value> {
        &self.cfg
    }
    fn prompt(&self) -> &str {
        &self.prompt
    }
    fn tools(&self) -> Vec<Value> {
        self.tools.clone()
    }
    fn session_id(&self) -> String {
        "01234567-89ab-cdef-0123-456789abcdef".into()
    }
    fn sending(&self, _body: &Map<String, Value>, _key: &str, _points: Option<&[usize]>) {
        // Recorded by call_send through a mutable host instead; kept for signature completeness.
    }
    fn on_stream(&self, kind: &str, data: &Value) {
        self.stream_events
            .lock()
            .unwrap()
            .push((kind.to_string(), data.clone()));
        if let Some(notify) = &self.stream_notify {
            notify.notify_waiters();
        }
    }
    fn account(&mut self, response: &Value) {
        self.accounted.push(response.clone());
    }
    fn request_ends(&self) -> Vec<usize> {
        self.ends.clone()
    }
    fn set_request_ends(&mut self, ends: Vec<usize>) {
        self.ends = ends;
    }
    fn append_to_last_note(&mut self, _text: &str) {}
    fn push_note_item(&mut self, item: Value) {
        self.notes.push(item);
    }
    fn is_cancelled(&self) -> bool {
        self.cancelled || self.cancel.as_ref().map(CancelSignal::is_cancelled).unwrap_or(false)
    }
    fn cancel_signal(&self) -> Option<CancelSignal> {
        self.cancel.clone()
    }
}

fn responses_sse() -> String {
    concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\"}}\n\n",
        "event: response.output_item.done\n",
        "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"reasoning\",\"id\":\"rs_1\",",
        "\"summary\":[],\"encrypted_content\":\"gAAAA\"}}\n\n",
        "event: response.output_item.done\n",
        "data: {\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{\"type\":\"message\",\"id\":\"msg_1\",",
        "\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"Hello there\"}]}}\n\n",
        "event: response.output_item.done\n",
        "data: {\"type\":\"response.output_item.done\",\"output_index\":2,\"item\":{\"type\":\"function_call\",\"id\":\"fc_1\",",
        "\"call_id\":\"call_1\",\"name\":\"bash\",\"arguments\":\"{\\\"command\\\":\\\"ls\\\"}\"}}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\",\"model\":\"test-model\",",
        "\"usage\":{\"input_tokens\":120,\"input_tokens_details\":{\"cached_tokens\":100},\"output_tokens\":15}}}\n\n"
    )
    .to_string()
}

fn anthropic_sse() -> String {
    concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"model\":\"claude-opus-5\",\"content\":[],",
        "\"usage\":{\"input_tokens\":50,\"cache_read_input_tokens\":20,\"output_tokens\":0}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"hmm\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"Answer\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":3}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n"
    )
    .to_string()
}

fn chat_sse() -> String {
    concat!(
        "data: {\"model\":\"chat-model\",\"choices\":[{\"delta\":{\"content\":\"Hi\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":1}}\n\n",
        "data: [DONE]\n\n"
    )
    .to_string()
}

#[tokio::test]
async fn responses_sse_assemble_and_digest() {
    let (base, seen) = start(&responses_sse(), 200, "{}").await;
    let mut host = Host::new(&base, "openai-responses");
    host.items = vec![json!({"type": "message", "role": "user",
                             "content": [{"type": "input_text", "text": "hi"}]})];
    let provider = Responses::new();
    let body = provider.body(&host, false);
    let reply = provider
        .send_http(
            &mut host,
            &format!("{base}/v1/responses"),
            BTreeMap::from([("Authorization".into(), "Bearer test".into())]),
            body,
        )
        .await
        .unwrap();
    assert_eq!(reply["status"], "completed");
    let body = &seen.bodies.lock().unwrap()[0];
    assert_eq!(body["model"], "test-model");
    assert!(body.get("instructions").is_none());
    assert_eq!(body["input"][0]["content"][0]["text"], "you are a test");
    assert_eq!(body["store"], false);
    assert_eq!(body["include"][0], "reasoning.encrypted_content");
    assert_eq!(body["reasoning"]["effort"], "high");
    assert_eq!(body["prompt_cache_key"], "01234567-89ab-cdef-0123-456789abcdef");
    assert_eq!(body["stream"], true);

    let (items, calls, text) = provider.digest(&reply, true);
    assert_eq!(text, "Hello there");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].call_id.as_deref(), Some("call_1"));
    assert_eq!(calls[0].arguments, "{\"command\":\"ls\"}");
    // Reasoning is kept only with its encrypted content, and output IDs are dropped on the way back.
    assert_eq!(items[0]["type"], "reasoning");
    assert_eq!(items[1]["id"], "msg_1");
    let sent = provider.sendable(&[items[1].clone(), json!({"type": "reasoning", "id": "rs_2"})]);
    assert_eq!(sent.len(), 1, "reasoning without encrypted content cannot be sent");
}

#[tokio::test]
async fn a_content_type_in_any_case_is_read_as_a_stream() {
    // Header names are case-insensitive, and so is the media type's spelling.
    let (base, seen) = start(&responses_sse(), 200, "{}").await;
    let mut host = Host::new(&base, "openai-responses");
    let transport = Arc::new(Scripted(std::sync::Mutex::new(vec![HttpReply {
        status: 200,
        headers: BTreeMap::from([(
            "Content-Type".to_string(),
            "Text/Event-Stream; charset=utf-8".to_string(),
        )]),
        body: responses_sse(),
        events: None,
    }])));
    let provider = Responses {
        transport: Some(transport),
    };
    let body = provider.body(&host, false);
    let reply = provider
        .send_http(&mut host, &format!("{base}/v1/responses"), BTreeMap::new(), body)
        .await
        .unwrap();
    assert_eq!(reply["status"], "completed");
    assert!(
        seen.bodies.lock().unwrap().is_empty(),
        "the scripted transport answered"
    );
}

#[tokio::test]
async fn responses_failure_events_are_errors() {
    let script = concat!(
        "event: response.failed\n",
        "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"rate_limit_exceeded\",\"message\":\"slow down\"}}}\n\n"
    );
    let (base, _seen) = start(script, 200, "{}").await;
    let mut host = Host::new(&base, "openai-responses");
    let provider = Responses::new();
    let body = provider.body(&host, false);
    match provider
        .send_http(&mut host, &format!("{base}/v1/responses"), BTreeMap::new(), body)
        .await
    {
        Err(ProviderError::Failure(f)) => {
            assert_eq!(f.code.as_deref(), Some("rate_limit_exceeded"));
            assert!(f.body.contains("slow down"));
        }
        other => panic!("expected a stream failure, got {:?}", other.map(|_| "ok")),
    }
}

#[tokio::test]
async fn an_http_error_keeps_its_status_and_retry_after() {
    let (base, _seen) = start("", 429, "{\"error\":{\"message\":\"busy\"}}").await;
    let mut host = Host::new(&base, "openai-responses");
    let provider = Responses::new();
    match provider
        .send_http(&mut host, &format!("{base}/plain"), BTreeMap::new(), Map::new())
        .await
    {
        Err(ProviderError::Status(err)) => {
            assert_eq!(err.status, 429);
            assert!(err.body.contains("busy"));
        }
        other => panic!("expected an HTTP error, got {:?}", other.map(|_| "ok")),
    }
}

#[tokio::test]
async fn anthropic_sse_assemble_thinking_and_text() {
    let (base, seen) = start(&anthropic_sse(), 200, "{}").await;
    let mut host = Host::new(&base, "anthropic");
    host.items = vec![json!({"role": "user", "content": [{"type": "text", "text": "hi"}]})];
    let provider = Anthropic::new();
    let reply = provider.send(&mut host, Some("sk-ant"), "api_key").await.unwrap();
    assert_eq!(reply["stop_reason"], "end_turn");
    assert_eq!(reply["output"][0]["signature"], "sig");
    assert_eq!(reply["output"][1]["text"], "Answer");
    assert_eq!(reply["usage"]["output_tokens"], 3);
    // The shape every provider answers in: cache reads are part of the input, and the reply says it is complete.
    assert_eq!(
        (&reply["usage"]["input_tokens"], &reply["status"]),
        (&json!(70), &json!("completed"))
    );
    let body = &seen.bodies.lock().unwrap()[0];
    assert_eq!(body["stream"], true);
    assert_eq!(body["system"], "you are a test");
    assert_eq!(body["thinking"], json!({"type": "adaptive"}));
    assert_eq!(body["output_config"]["effort"], "high");
    assert_eq!(body["cache_control"], json!({"type": "ephemeral"}));
    assert_eq!(body["tools"][0]["eager_input_streaming"], true);
    let (items, calls, text) = provider.digest(&reply, true);
    assert!(calls.is_empty());
    assert_eq!(text, "Answer");
    assert_eq!(items[0]["role"], "assistant");
}

#[tokio::test]
async fn anthropic_without_a_key_is_a_401_with_the_variable_name() {
    let (base, _seen) = start("", 200, "{}").await;
    let mut host = Host::new(&base, "anthropic");
    // The official host is what decides whether ANTHROPIC_API_KEY stands in; here api_base is a gateway.
    match Anthropic::new().send(&mut host, None, "api_key").await {
        Err(ProviderError::Status(err)) => {
            assert_eq!(err.status, 401);
            assert!(err.body.contains("api_key_env"), "{}", err.body);
        }
        other => panic!("expected a 401, got {:?}", other.map(|_| "ok")),
    }
}

#[tokio::test]
async fn anthropic_keepalive_is_a_zero_output_call() {
    let (base, seen) = start(
        "",
        200,
        "{\"usage\":{\"input_tokens\":9,\"cache_read_input_tokens\":1,\"output_tokens\":0}}",
    )
    .await;
    let mut host = Host::new(&base, "anthropic");
    let wire = json!({"model": "claude-opus-5", "messages": [{"role": "user", "content": [{"type": "text", "text": "x"}]}],
                      "system": "s", "max_tokens": 100, "stream": true});
    let usage = Anthropic::new().keepalive(&mut host, "sk-ant", &wire).await.unwrap();
    assert_eq!(usage["input_tokens"], 10);
    let body = &seen.bodies.lock().unwrap()[0];
    assert_eq!(body["max_tokens"], 0);
    assert!(body.get("stream").is_none(), "keepalive must strip stream: {body}");
    assert_eq!(body["messages"][0]["role"], "user");
}

#[tokio::test]
async fn model_requests_name_drakon() {
    let (base, seen) = start("", 200, "{}").await;
    let url = format!("{base}/plain");
    ReqwestTransport::client_for(&url).post(&url).send().await.unwrap();
    let sent = seen.headers.lock().unwrap()[0].get("user-agent").cloned();
    assert_eq!(sent, Some(drakon_runtime::auth::user_agent()));
    let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
    assert_eq!(
        sent.unwrap(),
        format!("drakon/{} ({os}; {arch})", drakon_runtime::VERSION)
    );
}

#[tokio::test]
async fn chat_sse_assemble() {
    let (base, seen) = start(&chat_sse(), 200, "{}").await;
    let mut host = Host::new(&base, "openai-chat");
    host.cfg.insert("api_base".into(), json!(format!("{base}/v1")));
    host.items = vec![json!({"role": "user", "content": "hi"})];
    let reply = Chat::default().send(&mut host, Some("key"), "api_key").await.unwrap();
    assert_eq!(reply["output"]["content"], "Hi");
    let body = &seen.bodies.lock().unwrap()[0];
    assert_eq!(body["messages"][0]["role"], "system");
    assert_eq!(body["messages"][1]["content"], "hi");
    assert_eq!(body["stream_options"], json!({"include_usage": true}));
}

#[tokio::test]
async fn chat_without_api_base_says_what_to_set() {
    let mut host = Host::new("", "openai-chat");
    host.cfg.insert("api_base".into(), json!(""));
    match Chat::default().send(&mut host, None, "api_key").await {
        Err(ProviderError::Status(err)) => {
            assert_eq!(err.status, 400);
            assert!(err.body.contains("api_base"));
        }
        other => panic!("expected a 400, got {:?}", other.map(|_| "ok")),
    }
}

#[tokio::test]
async fn a_plain_json_reply_is_accepted_when_it_is_complete() {
    let (base, _seen) = start(
        "",
        200,
        &json!({"id": "resp_9", "status": "completed", "output": [],
                                               "usage": {"input_tokens": 1, "output_tokens": 1}})
        .to_string(),
    )
    .await;
    let mut host = Host::new(&base, "openai-responses");
    host.cfg.insert("stream".into(), json!(false));
    let provider = Responses::new();
    let body = provider.body(&host, false);
    let reply = provider
        .send_http(&mut host, &format!("{base}/plain"), BTreeMap::new(), body)
        .await
        .unwrap();
    assert_eq!(reply["id"], "resp_9");
}

#[tokio::test]
async fn an_unfinished_json_reply_is_retried_as_an_interruption() {
    let (base, _seen) = start("", 200, &json!({"id": "resp_9"}).to_string()).await;
    let mut host = Host::new(&base, "openai-responses");
    let provider = Responses::new();
    let body = provider.body(&host, false);
    match provider
        .send_http(&mut host, &format!("{base}/plain"), BTreeMap::new(), body)
        .await
    {
        Err(ProviderError::Interrupted(_)) => {}
        other => panic!("expected an interruption, got {:?}", other.map(|_| "ok")),
    }
}

#[tokio::test]
async fn an_error_body_with_a_200_is_a_stream_failure() {
    let (base, _seen) = start(
        "",
        200,
        &json!({"error": {"code": "server_error", "message": "boom"}}).to_string(),
    )
    .await;
    let mut host = Host::new(&base, "openai-responses");
    let provider = Responses::new();
    let body = provider.body(&host, false);
    match provider
        .send_http(&mut host, &format!("{base}/plain"), BTreeMap::new(), body)
        .await
    {
        Err(ProviderError::Failure(f)) => assert_eq!(f.code.as_deref(), Some("server_error")),
        other => panic!("expected a stream failure, got {:?}", other.map(|_| "ok")),
    }
}

#[test]
fn a_key_of_another_service_is_not_sent_to_this_one() {
    let responses = get_named(None).unwrap();
    let mut cfg = Map::new();
    // No api_base: the provider's own address, so its own key stands in.
    assert_eq!(key_env(&cfg, responses.as_ref()).as_deref(), Some("OPENAI_API_KEY"));
    // A gateway must name the key it is to be sent.
    cfg.insert("api_base".into(), json!("https://gateway.example/v1"));
    assert_eq!(key_env(&cfg, responses.as_ref()), None);
    cfg.insert("api_key_env".into(), json!("GATEWAY_KEY"));
    assert_eq!(key_env(&cfg, responses.as_ref()).as_deref(), Some("GATEWAY_KEY"));
    let anthropic = get_named(Some("anthropic")).unwrap();
    let mut cfg = Map::new();
    assert_eq!(key_env(&cfg, anthropic.as_ref()).as_deref(), Some("ANTHROPIC_API_KEY"));
    cfg.insert("api_base".into(), json!("https://api.anthropic.com/"));
    assert_eq!(key_env(&cfg, anthropic.as_ref()).as_deref(), Some("ANTHROPIC_API_KEY"));
}

#[test]
fn unknown_provider_names_are_refused_with_the_choices() {
    let err = get_named(Some("gemini")).err().unwrap();
    assert!(err.contains("unknown provider"), "{err}");
    assert!(err.contains("openai-responses"));
    assert_eq!(get_named(Some("openai-chat")).unwrap().name(), "openai-chat");
    assert_eq!(get(drakon_runtime::ProviderKind::Responses).name(), "openai-responses");
}

#[test]
fn sse_parsing_handles_comments_multiline_data_and_crlf() {
    let raw = concat!(
        ": a comment\r\n",
        "event: message\r\n",
        "data: {\"a\":\r\n",
        "data: 1}\r\n",
        "\r\n",
        "data: plain\n",
        "\n"
    );
    let events = iter_sse(vec![raw.as_bytes().to_vec()]);
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].0.as_deref(), Some("message"));
    assert_eq!(events[0].1, "{\"a\":\n1}");
    assert_eq!(events[1].0, None);
    assert_eq!(events[1].1, "plain");
}

#[test]
fn the_default_transport_is_reqwest() {
    // Constructing it must not require a network or a runtime.
    fn assert_transport<T: HttpTransport>() {}
    assert_transport::<ReqwestTransport>();
}

/// A transport that answers from a script, proving providers only need the trait.
struct Scripted(std::sync::Mutex<Vec<HttpReply>>);

impl HttpTransport for Scripted {
    fn post<'a>(
        &'a self,
        request: HttpRequest<'a>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<HttpReply, ProviderError>> + Send + 'a>> {
        let reply = self.0.lock().unwrap().remove(0);
        let body = request.body.clone();
        Box::pin(async move {
            assert!(!body.is_empty());
            Ok(reply)
        })
    }
}

#[tokio::test]
async fn a_scripted_transport_feeds_the_provider() {
    let transport = Arc::new(Scripted(std::sync::Mutex::new(vec![HttpReply {
        status: 200,
        headers: BTreeMap::from([("content-type".to_string(), "text/event-stream".to_string())]),
        body: responses_sse(),
        events: None,
    }])));
    let provider = Responses {
        transport: Some(transport),
    };
    let mut host = Host::new("http://127.0.0.1:9", "openai-responses");
    host.items = vec![json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "x"}]})];
    let body = provider.body(&host, false);
    let reply = provider
        .send_http(&mut host, "http://127.0.0.1:9/v1/responses", BTreeMap::new(), body)
        .await
        .unwrap();
    assert_eq!(reply["status"], "completed");
}

#[tokio::test]
async fn chat_non_streaming_validates_raw_json_and_errors() {
    let ok_json = json!({
        "model": "chat-model",
        "choices": [{
            "message": {"role": "assistant", "content": "Plain reply"},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 4, "completion_tokens": 2}
    });
    let seen = Seen::default();
    *seen.json_reply.lock().unwrap() = (200, ok_json.to_string());
    let app = Router::new()
        .route("/v1/chat/completions", post(json_reply))
        .with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let base = format!("http://{addr}/v1");

    let mut host = Host::new(&base, "openai-chat");
    host.cfg.insert("stream".into(), json!(false));
    host.items = vec![json!({"role": "user", "content": "hi"})];
    let reply = Chat::default().send(&mut host, Some("key"), "api_key").await.unwrap();
    assert_eq!(reply["output"]["content"], "Plain reply");
    assert_eq!(reply["usage"]["input_tokens"], 4);

    // HTTP 200 carrying a JSON error envelope must fail as ProviderError::Failure, not empty reply.
    *seen.json_reply.lock().unwrap() = (
        200,
        json!({"error": {"code": "rate_limit_exceeded", "message": "slow down"}}).to_string(),
    );
    match Chat::default().send(&mut host, Some("key"), "api_key").await {
        Err(ProviderError::Failure(f)) => {
            assert_eq!(f.code.as_deref(), Some("rate_limit_exceeded"));
        }
        other => panic!("expected ProviderError::Failure, got {:?}", other.map(|_| "ok")),
    }
}

#[tokio::test]
async fn reqwest_transport_streams_sse_live_without_double_emission() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let release_second = Arc::new(tokio::sync::Notify::new());
    let release_second_server = Arc::clone(&release_second);

    let server = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 4096];
        let _ = sock.read(&mut buf).await;
        let part1 = concat!(
            "HTTP/1.1 200 OK\r\n",
            "Content-Type: text/event-stream\r\n",
            "Connection: close\r\n",
            "\r\n",
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"live-chunk\"}\n\n"
        );
        sock.write_all(part1.as_bytes()).await.unwrap();
        sock.flush().await.unwrap();
        // Wait until the client has observed the first chunk live before finishing the response.
        release_second_server.notified().await;
        let part2 = concat!(
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"m1\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"live-chunk\"}]}}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n"
        );
        sock.write_all(part2.as_bytes()).await.unwrap();
        sock.flush().await.unwrap();
        let _ = sock.shutdown().await;
    });

    let base = format!("http://{addr}");
    let mut host = Host::new(&base, "openai-responses");
    let stream_notify = Arc::new(tokio::sync::Notify::new());
    host.stream_notify = Some(Arc::clone(&stream_notify));
    let events = Arc::clone(&host.stream_events);

    let watcher = tokio::spawn(async move {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if events
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(k, v)| k == "response.output_text.delta" && v["delta"] == "live-chunk")
                {
                    break;
                }
                stream_notify.notified().await;
            }
        })
        .await
        .expect("delta must arrive live before response finishes");
        release_second.notify_one();
    });

    let provider = Responses::new();
    let body = provider.body(&host, false);
    let reply = provider
        .send_http(&mut host, &format!("{base}/v1/responses"), BTreeMap::new(), body)
        .await
        .unwrap();
    watcher.await.unwrap();
    server.await.unwrap();

    assert_eq!(reply["status"], "completed");
    let text_events: Vec<_> = host
        .stream_events
        .lock()
        .unwrap()
        .iter()
        .filter(|(k, _)| k == "response.output_text.delta")
        .cloned()
        .collect();
    assert_eq!(
        text_events.len(),
        1,
        "delta must not be double-emitted: {text_events:?}"
    );
    assert_eq!(text_events[0].1["delta"], "live-chunk");
}

#[tokio::test]
async fn a_streamed_reply_is_not_kept_piece_by_piece() {
    let piece = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"x\"}}]}\n\n";
    let text = format!("{}data: [DONE]\n\n", piece.repeat(1000));
    let app = axum::Router::new().fallback(move || {
        let text = text.clone();
        async move { ([("content-type", "text/event-stream")], text) }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/chat/completions", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let mut heard = 0;
    let mut count = |_: &str, _: &Value| heard += 1;
    let request = HttpRequest {
        url: &url,
        headers: BTreeMap::new(),
        body: "{}".into(),
        timeout: std::time::Duration::from_secs(5),
        stall_timeout: None,
        stream: true,
        listener: Some(&mut count),
    };
    let reply = ReqwestTransport.post(request).await.unwrap();
    assert_eq!(heard, 1000);
    assert_eq!(reply.events, Some(vec![(None, Value::String("[DONE]".into()))]));
}

#[tokio::test]
async fn reqwest_transport_cancels_in_flight_stream() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let headers_sent = Arc::new(tokio::sync::Notify::new());
    let headers_sent_server = Arc::clone(&headers_sent);

    let _server = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 4096];
        let _ = sock.read(&mut buf).await;
        let head = concat!(
            "HTTP/1.1 200 OK\r\n",
            "Content-Type: text/event-stream\r\n",
            "Connection: close\r\n",
            "\r\n",
            ": keep-open\n\n"
        );
        let _ = sock.write_all(head.as_bytes()).await;
        let _ = sock.flush().await;
        headers_sent_server.notify_one();
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
    });

    let flag = Arc::new(AtomicBool::new(false));
    let notify = Arc::new(tokio::sync::Notify::new());
    let flag_cancel = Arc::clone(&flag);
    let notify_cancel = Arc::clone(&notify);
    tokio::spawn(async move {
        headers_sent.notified().await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        flag_cancel.store(true, Ordering::SeqCst);
        notify_cancel.notify_waiters();
    });

    let base = format!("http://{addr}");
    let mut host = Host::new(&base, "openai-responses");
    host.cancel = Some(CancelSignal::new(flag, notify));
    let provider = Responses::new();
    let body = provider.body(&host, false);
    let started = std::time::Instant::now();
    let res = provider
        .send_http(&mut host, &format!("{base}/v1/responses"), BTreeMap::new(), body)
        .await;
    assert!(
        matches!(res, Err(ProviderError::Cancelled)),
        "got {:?}",
        res.map(|_| "ok")
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
}

#[tokio::test]
async fn reqwest_transport_stalls_when_only_sse_comments_arrive() {
    use tokio::io::AsyncWriteExt;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut req = [0u8; 4096];
        let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut req).await;
        let head = concat!(
            "HTTP/1.1 200 OK\r\n",
            "Content-Type: text/event-stream\r\n",
            "Connection: close\r\n",
            "\r\n",
        );
        let _ = sock.write_all(head.as_bytes()).await;
        for _ in 0..40 {
            if sock.write_all(b": keep-alive\n\n").await.is_err() {
                break;
            }
            let _ = sock.flush().await;
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    });

    let base = format!("http://{addr}");
    let mut host = Host::new(&base, "openai-responses");
    // 60ms idle timeout -> 240ms stall timeout (KEEPALIVE_GRACE = 4.0); keep-alives every 20ms keep idle alive.
    host.cfg.insert("stream_idle_timeout_ms".into(), json!(60.0));
    let provider = Responses::new();
    let body = provider.body(&host, false);
    let started = std::time::Instant::now();
    let res = provider
        .send_http(&mut host, &format!("{base}/v1/responses"), BTreeMap::new(), body)
        .await;
    assert!(
        matches!(res, Err(ProviderError::Stalled(_))),
        "expected Stalled, got {:?}",
        res.map(|_| "ok")
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(3));
}

#[tokio::test]
async fn reqwest_transport_prefers_json_type_over_generic_event_message() {
    use tokio::io::AsyncWriteExt;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let sse = concat!(
        "event: message\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n",
        "event: message\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r1\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"hi\"}]}]}}\n\n",
    );
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut req = [0u8; 4096];
        let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut req).await;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            sse.len(),
            sse
        );
        let _ = sock.write_all(response.as_bytes()).await;
    });

    let base = format!("http://{addr}");
    let mut host = Host::new(&base, "openai-responses");
    let provider = Responses::new();
    let body = provider.body(&host, false);
    let reply = provider
        .send_http(&mut host, &format!("{base}/v1/responses"), BTreeMap::new(), body)
        .await
        .unwrap();
    assert_eq!(reply["status"], "completed");
    let kinds: Vec<String> = host
        .stream_events
        .lock()
        .unwrap()
        .iter()
        .map(|(k, _)| k.clone())
        .collect();
    assert_eq!(kinds, vec!["response.output_text.delta", "response.completed"]);
}
