//! An API call must use the configured endpoint, not a redirect destination.
//!
//! Every API kind refuses 3xx answers, and the redirect target receives no request at all.

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::any;
use axum::Router;
use drakon_runtime::providers::{get, AgentHost, ProviderError, ReqwestTransport};
use drakon_runtime::ProviderKind;
use serde_json::{json, Map, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone, Default)]
struct Seen {
    paths: Arc<Mutex<Vec<String>>>,
}

fn reply(seen: &Seen, path: &str) -> Response<Body> {
    seen.paths.lock().unwrap().push(path.to_string());
    let mut parts = path.trim_start_matches('/').split('/');
    let (kind, action) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    if action != "direct" {
        let status = action.parse::<u16>().unwrap_or(200);
        return Response::builder()
            .status(StatusCode::from_u16(status).unwrap())
            .header("location", format!("/{kind}/direct"))
            .body(Body::empty())
            .unwrap();
    }
    match kind {
        "auth" => Response::builder()
            .header("content-type", "application/json")
            .body(Body::from(json!({"ok": true}).to_string()))
            .unwrap(),
        "anthropic" => {
            let body = concat!(
                "event: message_start\n",
                "data: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"type\":\"message\",\"role\":\"assistant\",",
                "\"content\":[],\"model\":\"claude\",\"stop_reason\":null,\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n",
                "event: content_block_start\n",
                "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                "event: content_block_delta\n",
                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
                "event: content_block_stop\n",
                "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                "event: message_delta\n",
                "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n",
                "event: message_stop\n",
                "data: {\"type\":\"message_stop\"}\n\n"
            );
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from(body))
                .unwrap()
        }
        "chat" | "openai-chat" => {
            let body = concat!(
                "data: {\"model\":\"m\",\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}\n\n",
                "data: [DONE]\n\n"
            );
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from(body))
                .unwrap()
        }
        _ => {
            let body = json!({"id": "r", "status": "completed", "output": [],
                              "usage": {"input_tokens": 1, "output_tokens": 1}});
            Response::builder()
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap()
        }
    }
}

async fn api(State(seen): State<Seen>, Path(rest): Path<String>, _headers: HeaderMap, _body: String) -> Response<Body> {
    reply(&seen, &format!("/{rest}"))
}

async fn start() -> (String, Seen) {
    let seen = Seen::default();
    let app = Router::new().route("/{*rest}", any(api)).with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), seen)
}

struct Host {
    cfg: Map<String, Value>,
    items: Vec<Value>,
    prompt: String,
    tools: Vec<Value>,
    notes: Vec<Value>,
    ends: Vec<usize>,
    steer: drakon_runtime::agent::SteerHandle,
}

impl Host {
    fn new(provider: &str, base: &str) -> Self {
        let cfg = json!({
            "model": "test-model", "api_base": base, "provider": provider,
            "reasoning_effort": "high", "stream": true, "workdir": std::env::temp_dir(),
        })
        .as_object()
        .unwrap()
        .clone();
        Self {
            cfg,
            items: vec![json!({"type": "message", "role": "user",
                               "content": [{"type": "input_text", "text": "hi"}]})],
            prompt: "you are a test".into(),
            tools: Vec::new(),
            notes: Vec::new(),
            ends: Vec::new(),
            steer: Arc::new(Mutex::new(None)),
        }
    }
}

impl drakon_runtime::imagefiles::ImageHost for Host {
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
    fn sending(&self, _body: &Map<String, Value>, _key: &str, _points: Option<&[usize]>) {}
    fn on_stream(&self, _kind: &str, _data: &Value) {}
    fn account(&mut self, _response: &Value) {}
    fn steerable(&self) -> bool {
        false
    }
    fn fallback_http(&self, _detail: &str) {}
    fn request_ends(&self) -> Vec<usize> {
        self.ends.clone()
    }
    fn set_request_ends(&mut self, ends: Vec<usize>) {
        self.ends = ends;
    }
    fn steer_slot(&self) -> &drakon_runtime::agent::SteerHandle {
        &self.steer
    }
    fn append_to_last_note(&mut self, _text: &str) {}
    fn push_note_item(&mut self, item: Value) {
        self.notes.push(item);
    }
    fn is_cancelled(&self) -> bool {
        false
    }
}

#[tokio::test]
async fn model_requests_stop_at_a_redirect_for_every_api_kind() {
    let (base, seen) = start().await;
    for (provider, kind) in [
        ("openai-responses", ProviderKind::Responses),
        ("openai-chat", ProviderKind::Chat),
        ("anthropic", ProviderKind::Anthropic),
    ] {
        let provider_impl = get(kind);
        let mut host = Host::new(provider, &format!("{base}/{provider}/direct"));
        let direct = provider_impl.send(&mut host, Some("sk-test"), "api_key").await;
        assert!(direct.is_ok(), "{provider}: {direct:?}");
        seen.paths.lock().unwrap().clear();
        for status in [301, 302, 303, 307, 308] {
            let mut host = Host::new(provider, &format!("{base}/{provider}/{status}"));
            match provider_impl.send(&mut host, Some("sk-test"), "api_key").await {
                Err(ProviderError::Status(err)) => {
                    assert_eq!(err.status, status, "{provider}");
                    assert!(err.body.contains("final API address"), "{provider}: {}", err.body);
                }
                other => panic!(
                    "{provider} {status}: expected an HTTP status error, got {:?}",
                    other.map(|_| "ok")
                ),
            }
            let paths = seen.paths.lock().unwrap().clone();
            assert_eq!(paths.len(), 1, "{provider}: {paths:?}");
            assert!(
                paths[0].starts_with(&format!("/{provider}/{status}")),
                "{provider}: {paths:?}"
            );
            assert!(
                !paths[0].contains("direct"),
                "{provider}: the redirect target must receive nothing"
            );
            seen.paths.lock().unwrap().clear();
        }
    }
}

#[tokio::test]
async fn auth_get_and_form_requests_stop_at_a_redirect() {
    let (base, seen) = start().await;
    assert_eq!(
        drakon_runtime::auth::get_json(&format!("{base}/auth/direct"), None, Duration::from_secs(2))
            .await
            .unwrap(),
        json!({"ok": true})
    );
    seen.paths.lock().unwrap().clear();
    for status in [301, 302, 303, 307, 308] {
        let url = format!("{base}/auth/{status}");
        match drakon_runtime::auth::get_json(&url, Some("sk-test"), Duration::from_secs(2)).await {
            Err(drakon_runtime::RuntimeError::Model { status: got, .. }) => assert_eq!(got, Some(status)),
            other => panic!("get {status}: {other:?}"),
        }
        match drakon_runtime::auth::post_form(&url, &[], Duration::from_secs(2)).await {
            Err(drakon_runtime::RuntimeError::Model { status: got, .. }) => assert_eq!(got, Some(status)),
            other => panic!("form {status}: {other:?}"),
        }
        assert_eq!(
            seen.paths.lock().unwrap().clone(),
            vec![format!("/auth/{status}"), format!("/auth/{status}")]
        );
        seen.paths.lock().unwrap().clear();
    }
}

#[tokio::test]
async fn the_shared_client_does_not_follow_redirects() {
    let (base, seen) = start().await;
    for status in [301, 302, 303, 307, 308] {
        let resp = ReqwestTransport::client()
            .post(format!("{base}/chat/{status}"))
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), status);
        assert_eq!(seen.paths.lock().unwrap().clone(), vec![format!("/chat/{status}")]);
        seen.paths.lock().unwrap().clear();
    }
}
