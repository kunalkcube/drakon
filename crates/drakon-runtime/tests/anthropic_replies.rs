//! What the agent makes of a whole Messages reply: its cached tokens, a refusal, a cut-off answer, a summary.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::State;
use axum::http::Response;
use axum::routing::post;
use axum::Router;
use drakon_runtime::agent::Agent;
use serde_json::{json, Value};

type Replies = Arc<Mutex<VecDeque<String>>>;

/// One streamed reply of *text*, ending for the reason in *delta*.
fn reply(text: &str, delta: Value, usage: Value) -> String {
    [
        json!({"type": "message_start", "message": {"id": "m", "role": "assistant", "model": "fake", "content": [], "usage": usage}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": delta, "usage": {"output_tokens": 20}}),
        json!({"type": "message_stop"}),
    ]
    .iter()
    .map(|event| format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap()))
    .collect()
}

async fn answer(State(replies): State<Replies>, body: String) -> Response<Body> {
    // As the service does: thinking is signed for the exact conversation before it, so after a summary it is invalid.
    if body.contains("\"tools\"") && body.contains("old-signature") {
        let error = json!({"error": {"type": "invalid_request_error", "message": "Invalid thinking signature"}});
        return Response::builder()
            .status(400)
            .body(Body::from(error.to_string()))
            .unwrap();
    }
    let next = replies.lock().unwrap().pop_front();
    match next {
        Some(body) => Response::builder()
            .header("content-type", "text/event-stream")
            .body(Body::from(body))
            .unwrap(),
        None => Response::builder()
            .status(400)
            .body(Body::from("no reply left"))
            .unwrap(),
    }
}

fn agent(dir: &Path, replies: Vec<String>, compaction: Value) -> Agent {
    static KEY: std::sync::Once = std::sync::Once::new();
    KEY.call_once(|| std::env::set_var("DRAKON_TEST_CLAUDE_KEY", "made-up"));
    let app = Router::new()
        .route("/v1/messages", post(answer))
        .with_state(Arc::new(Mutex::new(VecDeque::from(replies))));
    let base = Agent::runtime_handle().unwrap().block_on(async move {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{address}")
    });
    std::fs::write(dir.join("prompt.md"), "a prompt").unwrap();
    let config = json!({
        "model": "fake", "api_base": base, "provider": "anthropic", "workdir": dir,
        "auth": "api_key", "api_key_env": "DRAKON_TEST_CLAUDE_KEY",
        "request_max_retries": 0, "stream_max_retries": 0, "unbounded_connection_retries": false,
        "compaction": compaction,
    });
    std::fs::write(dir.join("config.json"), config.to_string()).unwrap();
    let mut agent = Agent::new(dir).unwrap();
    agent.log_to_stderr = false;
    agent.start().unwrap();
    agent
}

fn off() -> Value {
    json!({"enabled": false})
}

#[test]
fn cached_tokens_count_towards_the_context() {
    let dir = tempfile::tempdir().unwrap();
    let usage = json!({"input_tokens": 100, "cache_read_input_tokens": 50_000, "cache_creation_input_tokens": 2_000, "output_tokens": 1});
    let mut agent = agent(
        dir.path(),
        vec![reply("hello", json!({"stop_reason": "end_turn"}), usage)],
        off(),
    );
    assert_eq!(
        agent.submit("hi", None, true).unwrap(),
        ("replied".to_string(), "hello".to_string())
    );
    for (key, want) in [
        ("input_tokens", 52_100),
        ("cached_tokens", 50_000),
        ("cache_write_tokens", 2_000),
        ("last_context_tokens", 52_100),
        ("output_tokens", 20),
    ] {
        assert_eq!(agent.meta[key], json!(want), "{key}");
    }
}

#[test]
fn a_refusal_ends_the_turn_and_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let stop = json!({"stop_reason": "refusal", "stop_details": {"type": "refusal", "category": "test"}});
    let mut agent = agent(
        dir.path(),
        vec![reply("half an answer", stop, json!({"input_tokens": 9}))],
        off(),
    );
    let (status, reason) = agent.submit("hi", None, true).unwrap();
    assert_eq!(status, "stopped_refusal", "{reason}");
    assert!(
        reason.ends_with("declined this turn (test); nothing from that response was kept or run"),
        "{reason}"
    );
    assert!(
        !json!(agent.items).to_string().contains("half an answer"),
        "nothing of a refused reply is kept"
    );
}

#[test]
fn a_cut_off_answer_is_recorded_as_incomplete() {
    let dir = tempfile::tempdir().unwrap();
    let cut = reply(
        "the first half",
        json!({"stop_reason": "max_tokens"}),
        json!({"input_tokens": 9}),
    );
    let done = reply(
        "the rest",
        json!({"stop_reason": "end_turn"}),
        json!({"input_tokens": 9}),
    );
    let mut agent = agent(dir.path(), vec![cut, done], off());
    agent.submit("hi", None, true).unwrap();
    let journal = std::fs::read_to_string(dir.path().join("log/journal.jsonl")).unwrap();
    let call = journal
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .find(|e| e["kind"] == "model_call")
        .unwrap();
    assert_eq!(
        (&call["status"], &call["incomplete"]["reason"]),
        (&json!("incomplete"), &json!("max_tokens"))
    );
}

#[test]
fn a_long_conversation_is_summarized() {
    let dir = tempfile::tempdir().unwrap();
    let end = json!({"stop_reason": "end_turn"});
    let replies = vec![
        reply("the checkpoint", end.clone(), json!({"input_tokens": 100})),
        reply("finished", end, json!({"input_tokens": 100})),
    ];
    let mut agent = agent(
        dir.path(),
        replies,
        json!({"enabled": true, "threshold_tokens": 2000, "keep_recent_tokens": 200}),
    );
    let text = |role: &str, text: String| json!({"role": role, "content": [{"type": "text", "text": text}]});
    agent.items = vec![
        text("user", format!("old request {}", "x".repeat(12_000))),
        text("assistant", format!("old progress {}", "y".repeat(6_000))),
    ];
    agent.save_transcript(true).unwrap();
    assert_eq!(
        agent
            .submit(&format!("go on {}", "z".repeat(1_200)), None, true)
            .unwrap(),
        ("replied".to_string(), "finished".to_string())
    );
    let kept = json!(agent.items).to_string();
    assert!(
        kept.contains("the checkpoint") && !kept.contains("old progress"),
        "{}",
        &kept[..kept.len().min(400)]
    );
}

#[test]
fn a_summary_leaves_old_thinking_out_of_the_conversation_but_not_out_of_the_archive() {
    let dir = tempfile::tempdir().unwrap();
    let end = json!({"stop_reason": "end_turn"});
    // The old history and the start of the current task are summarized on their own.
    let replies = ["checkpoint", "checkpoint", "finished"].map(|t| reply(t, end.clone(), json!({"input_tokens": 100})));
    let mut agent = agent(
        dir.path(),
        replies.to_vec(),
        json!({"enabled": true, "threshold_tokens": 2000, "keep_recent_tokens": 200}),
    );
    let text = |text: String| json!({"type": "text", "text": text});
    let call = json!({"type": "tool_use", "id": "call_1", "name": "bash", "input": {"command": "true"}});
    let result = agent.provider.tool_result(Some("call_1"), &"output".repeat(200));
    agent.items = vec![
        json!({"role": "user", "content": [text(format!("old request {}", "x".repeat(12_000)))]}),
        json!({"role": "assistant", "content": [text(format!("old progress {}", "y".repeat(6_000)))]}),
        json!({"role": "user", "content": [text(format!("recent request {}", "z".repeat(1_200)))]}),
        json!({"role": "assistant", "content": [
            {"type": "thinking", "thinking": "recent", "signature": "old-signature"},
            {"type": "redacted_thinking", "data": "old-redaction"}, text("progress".into()), call]}),
        result.clone(),
    ];
    agent.save_transcript(true).unwrap();
    let original = agent.items.clone();
    assert_eq!(
        agent.run_turn(true).unwrap(),
        ("replied".to_string(), "finished".to_string())
    );
    assert_eq!(agent.items[1]["content"], json!([text("progress".into()), call]));
    assert_eq!(agent.items[2], result);
    let archives: Vec<_> = std::fs::read_dir(dir.path().join("log/outputs"))
        .unwrap()
        .flatten()
        .filter(|f| f.file_name().to_string_lossy().starts_with("compaction-"))
        .collect();
    assert_eq!(archives.len(), 1);
    let archive: Value = serde_json::from_slice(&std::fs::read(archives[0].path()).unwrap()).unwrap();
    assert_eq!(
        archive["items"],
        json!(original),
        "the archive keeps everything as it was"
    );
}
