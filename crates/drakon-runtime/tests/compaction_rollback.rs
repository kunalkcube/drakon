//! Compaction rollback and stale Anthropic thinking, against scripted local servers.

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Response};
use axum::routing::post;
use axum::Router;
use drakon_runtime::agent::Agent;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

type Hook = Arc<dyn Fn(usize) + Send + Sync>;

#[derive(Clone, Default)]
struct Script {
    /// One response per request: `(status, content_type, body)`. The last entry repeats.
    replies: Arc<Mutex<Vec<(u16, String, String)>>>,
    bodies: Arc<Mutex<Vec<Value>>>,
    /// Runs with the number of each request before it is answered (queues messages mid-summary).
    on_request: Option<Hook>,
}

async fn answer(State(script): State<Script>, _headers: HeaderMap, body: String) -> Response<Body> {
    let parsed: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    let index = {
        let mut bodies = script.bodies.lock().unwrap();
        bodies.push(parsed.clone());
        bodies.len() - 1
    };
    if let Some(hook) = &script.on_request {
        hook(index);
    }
    let mut replies = script.replies.lock().unwrap();
    let (status, content_type, body) = if replies.len() > 1 {
        replies.remove(0)
    } else {
        replies
            .first()
            .cloned()
            .unwrap_or((500, "text/plain".into(), "script exhausted".into()))
    };
    Response::builder()
        .status(status)
        .header("content-type", content_type)
        .body(Body::from(body))
        .unwrap()
}

fn block_on<T: Send + 'static>(future: impl std::future::Future<Output = T> + Send + 'static) -> T {
    use std::sync::mpsc;
    static HANDLE: std::sync::OnceLock<tokio::runtime::Handle> = std::sync::OnceLock::new();
    let handle = HANDLE.get_or_init(|| {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        std::mem::forget(runtime);
        handle
    });
    let (tx, rx) = mpsc::channel();
    handle.spawn(async move {
        let _ = tx.send(future.await);
    });
    rx.recv().expect("setup future")
}

async fn start(script: Script) -> String {
    let app = Router::new()
        .route("/v1/responses", post(answer))
        .route("/v1/messages", post(answer))
        .with_state(script);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}/v1")
}

fn sse(items: &[Value], usage: Value) -> String {
    let mut out =
        String::from("event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"r\"}}\n\n");
    for (i, item) in items.iter().enumerate() {
        out.push_str(&format!(
            "event: response.output_item.done\ndata: {}\n\n",
            json!({"type": "response.output_item.done", "output_index": i, "item": item})
        ));
    }
    out.push_str(&format!(
        "event: response.completed\ndata: {}\n\n",
        json!({"type": "response.completed", "response": {
            "id": "r", "status": "completed", "model": "m", "usage": usage}})
    ));
    out
}

fn say(text: &str) -> Value {
    json!({"type": "message", "id": "m1", "role": "assistant", "status": "completed",
           "content": [{"type": "output_text", "text": text}]})
}

fn call(command: &str) -> Value {
    json!({"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "bash",
           "arguments": json!({"command": command}).to_string()})
}

fn user(text: &str) -> Value {
    json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]})
}

fn history() -> Vec<Value> {
    vec![
        user(&format!("old user request\n{}", "x".repeat(12000))),
        say(&format!("old progress\n{}", "y".repeat(6000))),
        user(&format!("recent request\n{}", "z".repeat(1200))),
    ]
}

fn make_agent(dir: &std::path::Path, base: &str, extra: Value) -> Agent {
    std::fs::write(dir.join("task.md"), "task").unwrap();
    std::fs::write(dir.join("prompt.md"), "a prompt").unwrap();
    let mut config = json!({
        "model": "m", "api_base": base, "provider": "openai-responses", "workdir": dir,
        "stream_idle_timeout_ms": 5000, "request_max_retries": 0, "stream_max_retries": 0,
        "unbounded_connection_retries": false, "api_key_env": "TEST_KEY",
        "compaction": {"enabled": true, "threshold_tokens": 2000, "keep_recent_tokens": 200},
    });
    if let (Some(c), Some(e)) = (config.as_object_mut(), extra.as_object()) {
        for (k, v) in e {
            if k == "compaction" {
                if let (Some(base), Some(over)) =
                    (c.get_mut("compaction").and_then(Value::as_object_mut), v.as_object())
                {
                    for (ck, cv) in over {
                        base.insert(ck.clone(), cv.clone());
                    }
                    continue;
                }
            }
            c.insert(k.clone(), v.clone());
        }
    }
    std::fs::write(dir.join("config.json"), serde_json::to_string_pretty(&config).unwrap()).unwrap();
    let mut agent = Agent::new(dir).unwrap();
    agent.log_to_stderr = false;
    agent
}

fn transcript(dir: &std::path::Path) -> Vec<Value> {
    let data: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("transcript.json")).unwrap()).unwrap();
    data["items"].as_array().cloned().unwrap_or_default()
}

fn archives(dir: &std::path::Path) -> Vec<Value> {
    std::fs::read_dir(dir.join("log/outputs"))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("compaction-"))
        .map(|e| serde_json::from_str(&std::fs::read_to_string(e.path()).unwrap()).unwrap())
        .collect()
}

#[test]
fn rejected_compaction_restores_history_and_stops_before_paying_again() {
    for mode in ["threshold", "fallback", "overflow"] {
        let session_dir = tempfile::tempdir().unwrap();
        let script = Script::default();
        let invalid = (
            400,
            "application/json".to_string(),
            json!({"error": {"type": "invalid_request_error", "message": "messages.1.content: invalid type"}})
                .to_string(),
        );
        *script.replies.lock().unwrap() = if mode == "overflow" {
            vec![
                (
                    400,
                    "application/json".into(),
                    json!({"error": {"type": "invalid_request_error", "message": "prompt is too long"}}).to_string(),
                ),
                (
                    200,
                    "text/event-stream".into(),
                    sse(&[say("checkpoint")], json!({"input_tokens": 100})),
                ),
                invalid,
            ]
        } else {
            vec![
                (
                    200,
                    "text/event-stream".into(),
                    sse(&[say("checkpoint")], json!({"input_tokens": 100})),
                ),
                invalid,
            ]
        };
        let base = block_on(start(script.clone()));
        let mut extra = json!({"compaction": {"enabled": mode == "threshold"}});
        if mode == "fallback" {
            // The threshold comes from the window when compaction is off: just above the current history.
            extra["context_window"] = json!(3600 + 1000);
        }
        let mut agent = make_agent(session_dir.path(), &base, extra);
        agent.load_config().unwrap();
        agent.items = history();
        agent.save_transcript(true).unwrap();
        agent.save_meta().unwrap();
        if mode == "fallback" {
            let before = drakon_runtime::compaction::context_tokens(&agent);
            agent.cfg.insert("context_window".into(), json!(before + 1000));
        }
        let original = agent.items.clone();
        agent.queue_message("first follow-up", None);
        let (status, reason) = agent.run_turn(true).unwrap();
        assert_eq!(status, "error", "mode={mode}: {reason}");
        assert!(reason.contains("compact"), "mode={mode}: {reason}");
        assert!(reason.contains("invalid type"), "mode={mode}: {reason}");
        let expected = {
            let mut expected = original.clone();
            expected.push(user("first follow-up"));
            expected
        };
        assert_eq!(transcript(session_dir.path()), expected, "mode={mode}");
        assert_eq!(agent.items, expected, "mode={mode}");
        assert!(!agent.edited_pending, "mode={mode}");
        assert_eq!(agent.meta.get("model_calls"), Some(&json!(1)), "mode={mode}");
        assert_eq!(archives(session_dir.path()).len(), 1, "mode={mode}");
        assert_eq!(archives(session_dir.path())[0]["items"], json!(expected), "mode={mode}");
        let mut resumed = make_agent(session_dir.path(), &base, json!({}));
        assert!(resumed.start().unwrap(), "mode={mode}");
        assert_eq!(resumed.items, expected, "mode={mode}");
        assert!(!resumed.edited_pending, "mode={mode}");
    }
}

#[test]
fn rejected_compaction_does_not_promote_a_pending_manual_edit() {
    let session_dir = tempfile::tempdir().unwrap();
    let script = Script::default();
    *script.replies.lock().unwrap() = vec![
        (200, "text/event-stream".into(), sse(&[say("checkpoint")], json!({}))),
        (
            422,
            "application/json".into(),
            json!({"error": {"type": "invalid_request_error", "message": "messages.1.content: invalid type"}})
                .to_string(),
        ),
    ];
    let base = block_on(start(script.clone()));
    let mut agent = make_agent(session_dir.path(), &base, json!({"max_turns": 3}));
    agent.load_config().unwrap();
    agent.items = history();
    agent.save_transcript(true).unwrap();
    agent.save_meta().unwrap();
    let accepted = agent.items.clone();
    let mut edited = accepted.clone();
    edited.push(user("unverified edit"));
    std::fs::write(
        session_dir.path().join("transcript.json"),
        json!({"items": edited}).to_string(),
    )
    .unwrap();
    let (status, _) = agent.run_turn(false).unwrap();
    assert_eq!(status, "error");
    assert!(agent.edited_pending);
    let after = transcript(session_dir.path());
    assert_eq!(&after[..edited.len()], &edited[..]);
    assert!(after.len() > edited.len());
    let good: Value = serde_json::from_str(
        &std::fs::read_to_string(session_dir.path().join(".state/transcript.last_good.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(good["items"], json!(accepted));
}

#[test]
fn rejected_compaction_keeps_a_message_queued_during_the_forced_summary() {
    let session_dir = tempfile::tempdir().unwrap();
    let script = Script::default();
    let base = block_on(start(script.clone()));
    let mut agent = make_agent(session_dir.path(), &base, json!({"compaction": {"enabled": false}}));
    agent.load_config().unwrap();
    agent.items = history();
    agent.save_transcript(true).unwrap();
    agent.save_meta().unwrap();
    let original = agent.items.clone();
    // 0: the real call overflows; 1: the forced summary queues a message; 2: the compacted continuation is rejected.
    *script.replies.lock().unwrap() = vec![
        (
            400,
            "application/json".into(),
            json!({"error": {"type": "invalid_request_error", "message": "prompt is too long"}}).to_string(),
        ),
        (
            200,
            "text/event-stream".into(),
            sse(&[say("checkpoint")], json!({"input_tokens": 100})),
        ),
        (
            400,
            "application/json".into(),
            json!({"error": {"type": "invalid_request_error", "message": "messages.1.content: invalid type"}})
                .to_string(),
        ),
    ];
    let inbox = agent.inbox_handle();
    let hooked = Script {
        replies: script.replies.clone(),
        bodies: script.bodies.clone(),
        on_request: Some(Arc::new(move |index| {
            if index == 1 {
                inbox.queue_message("during forced summary", None);
            }
        })),
    };
    let hooked_base = block_on(start(hooked));
    agent.cfg.insert("api_base".into(), json!(hooked_base));
    let (status, reason) = agent.run_turn(true).unwrap();
    assert_eq!(status, "error", "{reason}");
    assert!(reason.contains("compact"), "{reason}");
    let mut expected = original;
    expected.push(user("during forced summary"));
    assert_eq!(agent.items, expected);
    assert_eq!(transcript(session_dir.path()), expected);
}

#[test]
fn accepted_continuation_allows_compaction_again_after_progress() {
    let session_dir = tempfile::tempdir().unwrap();
    let script = Script::default();
    let base = block_on(start(script.clone()));
    let mut agent = make_agent(session_dir.path(), &base, json!({"max_turns": 3}));
    agent.load_config().unwrap();
    agent.items = history();
    agent.save_transcript(true).unwrap();
    agent.save_meta().unwrap();
    let long = format!("next request{}", "x".repeat(1200));
    // 0: summary; 1: tool call (queues a long follow-up); 2: summary again; 3: final reply.
    *script.replies.lock().unwrap() = vec![
        (200, "text/event-stream".into(), sse(&[say("checkpoint")], json!({}))),
        (
            200,
            "text/event-stream".into(),
            sse(&[call("true")], json!({"input_tokens": 3000})),
        ),
        (200, "text/event-stream".into(), sse(&[say("checkpoint")], json!({}))),
        (
            200,
            "text/event-stream".into(),
            sse(&[say("finished")], json!({"input_tokens": 3000})),
        ),
    ];
    let inbox = agent.inbox_handle();
    let queued = long.clone();
    let hooked = Script {
        replies: script.replies.clone(),
        bodies: script.bodies.clone(),
        on_request: Some(Arc::new(move |index| {
            if index == 1 {
                inbox.queue_message(&queued, None);
            }
        })),
    };
    let hooked_base = block_on(start(hooked));
    agent.cfg.insert("api_base".into(), json!(hooked_base));
    let (status, reply) = agent.run_turn(false).unwrap();
    assert_eq!((status.as_str(), reply.as_str()), ("done", "finished"));
    // The summary ran twice: the continuation was accepted and compaction ran again after progress.
    let journal = std::fs::read_to_string(session_dir.path().join("log/journal.jsonl")).unwrap();
    assert_eq!(journal.matches("\"kind\":\"compaction\"").count(), 2, "{journal}");
    let sent = serde_json::to_string(&*script.bodies.lock().unwrap()).unwrap();
    assert!(sent.contains(&long), "the queued message was delivered");
}
