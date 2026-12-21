//! Malformed and whitespace-padded API keys: trimmed for requests, rejected by setting name, never sent.

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Response};
use axum::routing::post;
use axum::Router;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

static ENV_LOCK: Mutex<()> = Mutex::new(());

#[derive(Clone, Default)]
struct Seen {
    headers: Arc<Mutex<Vec<BTreeMap<String, String>>>>,
    reply: Arc<Mutex<String>>,
}

async fn chat(State(seen): State<Seen>, headers: HeaderMap, _body: String) -> Response<Body> {
    let mut map = BTreeMap::new();
    for (k, v) in headers.iter() {
        map.insert(k.to_string(), v.to_str().unwrap_or_default().to_string());
    }
    seen.headers.lock().unwrap().push(map);
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(Body::from(seen.reply.lock().unwrap().clone()))
        .unwrap()
}

async fn start(seen: Seen) -> String {
    let app = Router::new().route("/v1/chat/completions", post(chat)).with_state(seen);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}/v1")
}

fn chat_sse() -> String {
    concat!(
        "data: {\"model\":\"chat-model\",\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":1}}\n\n",
        "data: [DONE]\n\n"
    )
    .to_string()
}

fn session(dir: &tempfile::TempDir, base: &str, work: &std::path::Path) -> drakon_runtime::agent::Agent {
    std::fs::write(dir.path().join("task.md"), "hi").unwrap();
    std::fs::write(dir.path().join("prompt.md"), drakon_runtime::DEFAULT_PROMPT).unwrap();
    let config = json!({
        "model": "fake", "api_base": base, "provider": "openai-chat", "auth": "api_key",
        "api_key_env": "DRAKON_TEST_OTHER_KEY", "workdir": work,
        "stream_idle_timeout_ms": 5000, "request_max_retries": 1, "stream_max_retries": 1,
        "unbounded_connection_retries": false,
    });
    std::fs::write(dir.path().join("config.json"), serde_json::to_string(&config).unwrap()).unwrap();
    let mut agent = drakon_runtime::agent::Agent::new(dir.path()).unwrap();
    agent.log_to_stderr = false;
    agent
}

fn with_home(home: &std::path::Path) -> Option<std::ffi::OsString> {
    let prev = std::env::var_os("DRAKON_HOME");
    std::env::set_var("DRAKON_HOME", home);
    prev
}

fn restore_home(prev: Option<std::ffi::OsString>) {
    match prev {
        Some(v) => std::env::set_var("DRAKON_HOME", v),
        None => std::env::remove_var("DRAKON_HOME"),
    }
}

#[test]
fn key_whitespace_is_trimmed_for_requests() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    let prev_home = with_home(home.path());
    let session_dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let seen = Seen::default();
    *seen.reply.lock().unwrap() = chat_sse();
    let base = drakon_runtime::agent::Agent::runtime_handle()
        .unwrap()
        .block_on(start(seen.clone()));

    // Both an environment value and a saved one are trimmed the same way.
    struct Saved(Option<std::ffi::OsString>);
    impl Drop for Saved {
        fn drop(&mut self) {
            match &self.0 {
                Some(v) => std::env::set_var("DRAKON_TEST_OTHER_KEY", v),
                None => std::env::remove_var("DRAKON_TEST_OTHER_KEY"),
            }
        }
    }
    let _saved = Saved(std::env::var_os("DRAKON_TEST_OTHER_KEY"));
    for source in ["saved", "environment"] {
        let value = "  sk-other  \r\n";
        if source == "saved" {
            std::env::remove_var("DRAKON_TEST_OTHER_KEY");
            let store = drakon_runtime::auth::AuthStore::default();
            std::fs::create_dir_all(&store.root).unwrap();
            std::fs::write(
                store.path(),
                json!({"api_keys": {"DRAKON_TEST_OTHER_KEY": value}}).to_string(),
            )
            .unwrap();
        } else {
            std::env::set_var("DRAKON_TEST_OTHER_KEY", value);
        }
        let mut agent = session(&session_dir, &base, work.path());
        agent.start().unwrap();
        let (status, text) = agent.submit("hi", None, true).unwrap();
        assert_eq!((status.as_str(), text.as_str()), ("replied", "ok"));
        let headers = seen.headers.lock().unwrap();
        assert_eq!(
            headers.last().unwrap().get("authorization").map(String::as_str),
            Some("Bearer sk-other"),
            "{source}"
        );
    }
    restore_home(prev_home);
}

#[test]
fn an_invalid_selected_key_is_rejected_by_setting_name_without_a_request() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    let prev_home = with_home(home.path());
    let session_dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let seen = Seen::default();
    *seen.reply.lock().unwrap() = chat_sse();
    let base = drakon_runtime::agent::Agent::runtime_handle()
        .unwrap()
        .block_on(start(seen.clone()));
    struct Saved(Option<std::ffi::OsString>);
    impl Drop for Saved {
        fn drop(&mut self) {
            match &self.0 {
                Some(v) => std::env::set_var("DRAKON_TEST_OTHER_KEY", v),
                None => std::env::remove_var("DRAKON_TEST_OTHER_KEY"),
            }
        }
    }
    let _saved = Saved(std::env::var_os("DRAKON_TEST_OTHER_KEY"));
    std::env::set_var("DRAKON_TEST_OTHER_KEY", "sk-other\ninvalid");
    let mut agent = session(&session_dir, &base, work.path());
    agent.start().unwrap();
    let (status, text) = agent.submit("hi", None, true).unwrap();
    assert_eq!(status, "error");
    assert!(text.contains("DRAKON_TEST_OTHER_KEY"), "{text}");
    assert!(!text.contains("sk-other"), "{text}");
    assert!(seen.headers.lock().unwrap().is_empty(), "no request may be sent");
    restore_home(prev_home);
    let _ = Value::Null;
}
