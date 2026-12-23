//! End-to-end tests of the agent loop against a local axum server that speaks the Responses API.
//!
//! Each test gets its own tempdir session, a real bash command, and a scripted server; nothing leaves the machine.

use axum::body::Body;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::post;
use axum::Router;
use drakon_runtime::agent::{Agent, NO_RESULT};
use drakon_runtime::RuntimeError;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
struct Script {
    /// One SSE body per /responses call, in order; the last one repeats.
    replies: Arc<Mutex<Vec<String>>>,
    /// The request bodies received.
    bodies: Arc<Mutex<Vec<Value>>>,
    /// The request headers received.
    headers: Arc<Mutex<Vec<BTreeMap<String, String>>>>,
}

async fn responses(State(script): State<Script>, headers: HeaderMap, body: String) -> Response<Body> {
    let parsed: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    script.bodies.lock().unwrap().push(parsed);
    let mut map = BTreeMap::new();
    for (k, v) in headers.iter() {
        map.insert(k.to_string(), v.to_str().unwrap_or_default().to_string());
    }
    script.headers.lock().unwrap().push(map);
    let mut replies = script.replies.lock().unwrap();
    let reply = if replies.len() > 1 {
        replies.remove(0)
    } else {
        replies.first().cloned().unwrap_or_default()
    };
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(Body::from(reply))
        .unwrap()
}

/// Drive a short setup future on a runtime kept for the whole process: the fake server it starts must outlive the
/// call (the agent loop itself is synchronous and blocks).
///
/// The runtime runs on its own thread, so a caller inside a runtime of its own (a #[tokio::test]) can still block on
/// it, and tests running in parallel never enter one runtime from two threads.
fn block_on<T>(future: impl std::future::Future<Output = T> + Send + 'static) -> T
where
    T: Send + 'static,
{
    use std::sync::mpsc;
    static HANDLE: std::sync::OnceLock<tokio::runtime::Handle> = std::sync::OnceLock::new();
    let handle = HANDLE.get_or_init(|| {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        // The runtime lives on its own thread for the rest of the process.
        std::mem::forget(runtime);
        handle
    });
    let (tx, rx) = mpsc::channel();
    handle.spawn(async move {
        let value = future.await;
        let _ = tx.send(value);
    });
    rx.recv().expect("the setup future")
}

async fn start(script: Script) -> String {
    let app = Router::new().route("/v1/responses", post(responses)).with_state(script);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}/v1")
}

/// A completed Responses stream carrying one message (and optional function calls).
fn reply(text: &str, calls: &[(&str, &str, &str)]) -> String {
    let mut out =
        String::from("event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"r\"}}\n\n");
    out.push_str(&format!(
        "event: response.output_item.done\ndata: {}\n\n",
        json!({"type": "response.output_item.done", "output_index": 0,
               "item": {"type": "message", "id": "m1", "role": "assistant",
                        "content": [{"type": "output_text", "text": text}]}})
    ));
    for (i, (call_id, name, args)) in calls.iter().enumerate() {
        out.push_str(&format!(
            "event: response.output_item.done\ndata: {}\n\n",
            json!({"type": "response.output_item.done", "output_index": i + 1,
                   "item": {"type": "function_call", "id": format!("fc_{i}"), "call_id": call_id,
                            "name": name, "arguments": args}})
        ));
    }
    out.push_str(&format!(
        "event: response.completed\ndata: {}\n\n",
        json!({"type": "response.completed", "response": {
            "id": "r", "status": "completed", "model": "gpt-6-astra",
            "usage": {"input_tokens": 100, "input_tokens_details": {"cached_tokens": 40}, "output_tokens": 5}}})
    ));
    out
}

fn session(dir: &tempfile::TempDir, base: &str, workdir: &std::path::Path) -> Agent {
    session_with(dir, base, workdir, json!({}))
}

/// A session whose config.json carries *extra* settings on top of the test defaults.
fn session_with(dir: &tempfile::TempDir, base: &str, workdir: &std::path::Path, extra: Value) -> Agent {
    std::fs::write(dir.path().join("task.md"), "List the files.").unwrap();
    // The repository's real prompt, so its placeholders are exercised.
    std::fs::write(dir.path().join("prompt.md"), drakon_runtime::DEFAULT_PROMPT).unwrap();
    let mut config = json!({
        "model": "gpt-6-astra", "api_base": base, "provider": "openai-responses",
        "workdir": workdir, "stream_idle_timeout_ms": 5000, "request_max_retries": 1,
        "stream_max_retries": 1, "unbounded_connection_retries": false,
        "api_key_env": "TEST_KEY",
    });
    if let (Some(config), Some(extra)) = (config.as_object_mut(), extra.as_object()) {
        config.extend(extra.clone());
    }
    std::fs::write(
        dir.path().join("config.json"),
        serde_json::to_string_pretty(&config).unwrap(),
    )
    .unwrap();
    let mut agent = Agent::new(dir.path()).unwrap();
    agent.log_to_stderr = false;
    agent
}

#[test]
fn a_headless_turn_calls_the_model_runs_bash_and_finishes() {
    let session_dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    std::fs::write(work.path().join("hello.txt"), "hi").unwrap();
    let script = Script::default();
    *script.replies.lock().unwrap() = vec![
        reply(
            "Let me look.",
            &[(
                "call_1",
                "bash",
                &json!({"command": "ls", "description": "List files"}).to_string(),
            )],
        ),
        reply("There is hello.txt.", &[]),
    ];
    let base = block_on(start(script.clone()));
    let mut agent = session(&session_dir, &base, work.path());
    let code = agent.run().unwrap();
    if code != 0 {
        eprintln!(
            "{}",
            std::fs::read_to_string(session_dir.path().join("log/result.md")).unwrap_or_default()
        );
        eprintln!(
            "{}",
            std::fs::read_to_string(session_dir.path().join("log/harness.log")).unwrap_or_default()
        );
    }
    assert_eq!(code, 0, "a finished run exits 0");

    let bodies = script.bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2);
    // The system prompt names the real transcript path and this API's image part.
    assert!(bodies[0]["input"][0]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains(&session_dir.path().join("transcript.json").to_string_lossy().to_string()));
    assert!(bodies[0]["input"][0]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("an input_image part"));
    assert_eq!(bodies[0]["tools"][0]["name"], "bash");
    // A headless run omits the bash description argument.
    assert_eq!(bodies[0]["tools"][0]["parameters"]["required"], json!(["command"]));
    assert!(bodies[0]["tools"][0]["parameters"]["properties"]
        .get("description")
        .is_none());
    // The tool result of the first call is in the second request, and the status line is appended after it.
    let second = bodies[1]["input"].as_array().unwrap();
    let tool_output = second
        .iter()
        .find(|i| i["type"] == "function_call_output")
        .expect("tool output");
    assert!(tool_output["output"].as_str().unwrap().contains("hello.txt"));
    assert!(tool_output["output"].as_str().unwrap().contains("[exit 0,"));
    let status = second
        .iter()
        .rfind(|i| i["type"] == "message" && i["role"] == "developer")
        .unwrap();
    assert!(status["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("[harness] turn 1 | context"));

    // The session files say how it ended.
    let result = std::fs::read_to_string(session_dir.path().join("log/result.md")).unwrap();
    assert!(result.starts_with("# done\n"));
    assert!(result.contains("There is hello.txt."));
    let meta: Value =
        serde_json::from_str(&std::fs::read_to_string(session_dir.path().join(".state/meta.json")).unwrap()).unwrap();
    assert_eq!(meta["status"], "done");
    assert_eq!(meta["turn"], 2);
    assert_eq!(meta["model_calls"], 2);
    assert_eq!(meta["input_tokens"], 200);
    assert_eq!(meta["cached_tokens"], 80);
    assert!(
        meta.get("cost_usd").is_none() && meta.get("cost_known").is_none(),
        "{meta}"
    );

    // A full output file is kept under log/outputs.
    let output = std::fs::read_to_string(session_dir.path().join("log/outputs/t001_c1.txt")).unwrap();
    assert!(output.starts_with("$ ls\n"));
    assert!(output.contains("hello.txt"));

    // The call trace is outside the session and verifies.
    let trace = drakon_runtime::calltrace::trace_dir(session_dir.path());
    let reader = drakon_runtime::calltrace::Reader::open(&trace);
    assert_eq!(reader.requests.len(), 2);
    for n in reader.requests.keys() {
        assert!(reader.check(*n), "request {n} rebuilds exactly");
    }
    assert!(reader.output(1).is_some());
}

#[test]
fn the_bash_tool_is_the_only_one_and_unknown_tools_are_reported() {
    let session_dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let script = Script::default();
    *script.replies.lock().unwrap() = vec![reply("", &[("call_1", "patch", "{}")]), reply("done", &[])];
    let base = block_on(start(script.clone()));
    let mut agent = session(&session_dir, &base, work.path());
    assert_eq!(agent.run().unwrap(), 0);
    let bodies = script.bodies.lock().unwrap().clone();
    let output = bodies[1]["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "function_call_output")
        .unwrap();
    assert_eq!(output["output"], "unknown tool patch");
}

#[test]
fn a_second_process_cannot_use_a_busy_session() {
    let session_dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let script = Script::default();
    *script.replies.lock().unwrap() = vec![reply("done", &[])];
    let base = block_on(start(script));
    let mut first = session(&session_dir, &base, work.path());
    first.lock_session().unwrap();
    let mut second = session(&session_dir, &base, work.path());
    assert!(matches!(second.run(), Err(RuntimeError::SessionBusy)));
    first.unlock_session();
    // Once released, the session can be used again.
    assert_eq!(second.run().unwrap(), 0);
}

#[test]
fn an_edited_transcript_is_adopted_and_the_tail_kept() {
    let session_dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let script = Script::default();
    *script.replies.lock().unwrap() = vec![reply("first", &[]), reply("second", &[])];
    let base = block_on(start(script.clone()));
    let mut agent = session(&session_dir, &base, work.path());
    assert_eq!(agent.run().unwrap(), 0);
    let path = session_dir.path().join("transcript.json");
    let data: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let items = data["items"].as_array().unwrap();
    // The person removed the assistant's reply.
    let edited: Vec<Value> = items
        .iter()
        .filter(|i| i["role"] != json!("assistant"))
        .cloned()
        .collect();
    std::fs::write(&path, serde_json::to_string(&json!({"items": edited})).unwrap()).unwrap();
    agent.load_transcript_if_edited("between turns");
    assert!(agent.edited_pending);
    assert_eq!(agent.items.len(), edited.len());
    assert_eq!(agent.meta["transcript_edits"], 1);
    // The note for the model says what happened.
    assert!(agent
        .notes
        .iter()
        .any(|n| n.contains("loaded your edited transcript.json")));
}

#[test]
fn a_broken_transcript_edit_keeps_the_previous_one() {
    let session_dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let script = Script::default();
    *script.replies.lock().unwrap() = vec![reply("done", &[])];
    let base = block_on(start(script));
    let mut agent = session(&session_dir, &base, work.path());
    assert_eq!(agent.run().unwrap(), 0);
    let before = agent.items.len();
    std::fs::write(session_dir.path().join("transcript.json"), "{\"items\": 3}").unwrap();
    agent.load_transcript_if_edited("between turns");
    assert_eq!(agent.items.len(), before);
    assert!(agent.notes.iter().any(|n| n.contains("could not be loaded")));
    assert!(!agent.edited_pending);
}

#[test]
fn a_failed_call_is_retried_once_and_then_reported() {
    let session_dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let script = Script::default();
    // A 500 with no Retry-After: the request layer retries it once (request_max_retries=1), then gives up.
    *script.replies.lock().unwrap() = vec![
        "event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"server_error\",\"message\":\"boom\"}}}\n\n".into(),
        "event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"server_error\",\"message\":\"boom\"}}}\n\n".into(),
    ];
    let base = block_on(start(script.clone()));
    let mut agent = session(&session_dir, &base, work.path());
    let code = agent.run().unwrap();
    assert_eq!(code, 1, "an error run exits 1");
    assert!(script.bodies.lock().unwrap().len() >= 2, "the call was retried");
    let result = std::fs::read_to_string(session_dir.path().join("log/result.md")).unwrap();
    assert!(result.starts_with("# error\n"), "{result}");
    assert!(result.contains("boom"));
}

#[test]
fn max_turns_stops_the_loop() {
    let session_dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let script = Script::default();
    // Always a tool call: only the turn budget ends this.
    *script.replies.lock().unwrap() = vec![reply(
        "again",
        &[("c", "bash", "{\"command\":\"true\",\"description\":\"noop\"}")],
    )];
    let base = block_on(start(script.clone()));
    // The setting comes from config.json, which run() reads.
    let mut agent = session_with(&session_dir, &base, work.path(), json!({"max_turns": 2}));
    let code = agent.run().unwrap();
    assert_eq!(code, 0);
    let result = std::fs::read_to_string(session_dir.path().join("log/result.md")).unwrap();
    assert!(result.starts_with("# stopped_max_turns"), "{result}");
    assert_eq!(script.bodies.lock().unwrap().len(), 2);
}

#[test]
fn an_empty_reply_is_retried_and_then_accepted() {
    let session_dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let script = Script::default();
    *script.replies.lock().unwrap() = vec![reply("", &[]), reply("finally", &[])];
    let base = block_on(start(script.clone()));
    let mut agent = session(&session_dir, &base, work.path());
    assert_eq!(agent.run().unwrap(), 0);
    assert_eq!(script.bodies.lock().unwrap().len(), 2);
    let result = std::fs::read_to_string(session_dir.path().join("log/result.md")).unwrap();
    assert!(result.contains("finally"));
}

#[test]
fn three_empty_replies_are_an_error() {
    let session_dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let script = Script::default();
    *script.replies.lock().unwrap() = vec![reply("", &[])];
    let base = block_on(start(script));
    let mut agent = session(&session_dir, &base, work.path());
    assert_eq!(agent.run().unwrap(), 1);
    let result = std::fs::read_to_string(session_dir.path().join("log/result.md")).unwrap();
    assert!(result.contains("3 consecutive responses"), "{result}");
}

#[test]
fn a_timeout_kills_the_command_group() {
    let session_dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let script = Script::default();
    *script.replies.lock().unwrap() = vec![
        reply(
            "",
            &[(
                "c1",
                "bash",
                &json!({"command": "sleep 30", "description": "Sleep", "timeout_s": 1}).to_string(),
            )],
        ),
        reply("done", &[]),
    ];
    let base = block_on(start(script.clone()));
    let mut agent = session(&session_dir, &base, work.path());
    let started = std::time::Instant::now();
    assert_eq!(agent.run().unwrap(), 0);
    assert!(
        started.elapsed().as_secs_f64() < 10.0,
        "the command was killed, not waited for"
    );
    let bodies = script.bodies.lock().unwrap().clone();
    let output = bodies[1]["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "function_call_output")
        .unwrap();
    assert!(
        output["output"].as_str().unwrap().contains("[killed after 1s timeout]"),
        "{}",
        output["output"]
    );
}

#[test]
fn invalid_arguments_are_not_run() {
    let session_dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let script = Script::default();
    *script.replies.lock().unwrap() = vec![
        reply("", &[("c1", "bash", "{\"description\":\"no command\"}")]),
        reply("done", &[]),
    ];
    let base = block_on(start(script.clone()));
    let mut agent = session(&session_dir, &base, work.path());
    assert_eq!(agent.run().unwrap(), 0);
    let bodies = script.bodies.lock().unwrap().clone();
    let output = bodies[1]["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "function_call_output")
        .unwrap();
    assert!(output["output"]
        .as_str()
        .unwrap()
        .contains("missing or invalid argument(s) command"));
}

#[test]
fn a_resumed_session_repairs_unanswered_calls() {
    let session_dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let script = Script::default();
    *script.replies.lock().unwrap() = vec![reply("done", &[])];
    let base = block_on(start(script.clone()));
    {
        let mut agent = session(&session_dir, &base, work.path());
        // A crashed turn left a call without its result.
        agent.items = vec![
            json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "go"}]}),
            json!({"type": "function_call", "call_id": "lost", "name": "bash", "arguments": "{}"}),
        ];
        agent.save_transcript(false).unwrap();
        agent.save_meta().unwrap();
    }
    let mut agent = session(&session_dir, &base, work.path());
    let code = agent.run().unwrap();
    assert_eq!(code, 0);
    let bodies = script.bodies.lock().unwrap().clone();
    let repaired = bodies[0]["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "function_call_output")
        .unwrap();
    assert_eq!(repaired["call_id"], "lost");
    assert_eq!(repaired["output"], NO_RESULT);
}

#[test]
fn session_affinity_headers_are_sent() {
    let session_dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let script = Script::default();
    *script.replies.lock().unwrap() = vec![reply("done", &[])];
    let base = block_on(start(script.clone()));
    let mut agent = session(&session_dir, &base, work.path());
    agent.run().unwrap();
    let headers = script.headers.lock().unwrap().clone();
    let session_id = headers[0].get("session_id").expect("session_id header");
    // The Responses API wants a UUID there, not the hex session id.
    assert_eq!(session_id.len(), 36, "{session_id}");
    assert_eq!(
        headers[0].get("content-type").map(String::as_str),
        Some("application/json")
    );
}

#[test]
fn cancel_stops_a_turn() {
    let session_dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let script = Script::default();
    *script.replies.lock().unwrap() = vec![reply(
        "",
        &[(
            "c1",
            "bash",
            &json!({"command": "sleep 30", "description": "Sleep"}).to_string(),
        )],
    )];
    let base = block_on(start(script));
    let mut agent = session(&session_dir, &base, work.path());
    agent.start().unwrap();
    let cancel = agent.cancel_handle();
    let started = std::time::Instant::now();
    let stopper = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        cancel();
    });
    let outcome = agent.run_turn(false);
    stopper.join().unwrap();
    assert!(started.elapsed().as_secs_f64() < 10.0);
    assert!(matches!(outcome, Err(RuntimeError::Cancelled)), "{outcome:?}");
}

#[test]
fn a_reply_reaches_the_display_once_whether_or_not_it_was_streamed() {
    let whole = |text: &str, calls: &[(&str, &str, &str)]| reply(text, calls);
    let streamed = |text: &str| {
        let delta = json!({"type": "response.output_text.delta", "output_index": 0, "delta": text});
        format!(
            "event: response.output_text.delta\ndata: {delta}\n\n{}",
            reply(text, &[])
        )
    };
    let script = Script::default();
    script.replies.lock().unwrap().extend([
        whole("Looking.", &[("c1", "bash", r#"{"command": "true"}"#)]),
        streamed("All done."),
    ]);
    let base = block_on(start(script));
    let dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let mut agent = session(&dir, &base, work.path());
    let shown = Arc::new(Mutex::new(Vec::new()));
    let log = shown.clone();
    agent.observer = Some(Arc::new(move |event: drakon_runtime::RuntimeEvent| {
        if event.kind == "tool_start" {
            log.lock().unwrap().push("(command)".to_string());
        } else if event.data.get("event").and_then(Value::as_str) == Some("response.output_text.delta") {
            log.lock()
                .unwrap()
                .push(event.data["data"]["delta"].as_str().unwrap().to_string());
        }
    }));
    agent.run().unwrap();
    assert_eq!(*shown.lock().unwrap(), ["Looking.", "(command)", "All done."]);
}

#[test]
fn queued_messages_are_delivered_before_the_next_call() {
    let session_dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let script = Script::default();
    *script.replies.lock().unwrap() = vec![
        reply(
            "working",
            &[("c1", "bash", "{\"command\":\"true\",\"description\":\"noop\"}")],
        ),
        reply("done", &[]),
    ];
    let base = block_on(start(script.clone()));
    let mut agent = session(&session_dir, &base, work.path());
    agent.queue_message("also check this", None);
    agent.queue_message("again", None);
    assert!(agent.unqueue("again"));
    assert!(!agent.unqueue("nothing queued"));
    assert_eq!(agent.run().unwrap(), 0);
    let bodies = script.bodies.lock().unwrap().clone();
    let text = serde_json::to_string(&bodies[1]).unwrap();
    assert!(text.contains("also check this"));
    assert!(!text.contains("again"));
}

#[test]
fn hooks_can_block_and_observe_a_command() {
    let session_dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let script = Script::default();
    *script.replies.lock().unwrap() = vec![
        reply(
            "",
            &[(
                "c1",
                "bash",
                &json!({"command": "ls", "description": "List"}).to_string(),
            )],
        ),
        reply("done", &[]),
    ];
    let base = block_on(start(script.clone()));
    let mut agent = session(&session_dir, &base, work.path());
    agent.pre_bash_hook = Some(std::sync::Arc::new(|command: &str| {
        if command == "ls" {
            Some("listing is not allowed here".to_string())
        } else {
            None
        }
    }));
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen_hook = seen.clone();
    agent.post_bash_hook = Some(std::sync::Arc::new(move |command: &str, code: i32, seconds: f64| {
        seen_hook.lock().unwrap().push((command.to_string(), code, seconds));
    }));
    assert_eq!(agent.run().unwrap(), 0);
    let bodies = script.bodies.lock().unwrap().clone();
    let output = bodies[1]["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "function_call_output")
        .unwrap();
    assert_eq!(output["output"], "bash: blocked by hook: listing is not allowed here");
    // A blocked command never ran, so the post hook never saw it.
    assert!(seen.lock().unwrap().is_empty());
}

#[test]
fn the_post_hook_sees_the_exit_code_and_duration() {
    let session_dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let script = Script::default();
    *script.replies.lock().unwrap() = vec![
        reply(
            "",
            &[(
                "c1",
                "bash",
                &json!({"command": "exit 7", "description": "Fail"}).to_string(),
            )],
        ),
        reply("done", &[]),
    ];
    let base = block_on(start(script.clone()));
    let mut agent = session(&session_dir, &base, work.path());
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen_hook = seen.clone();
    agent.post_bash_hook = Some(std::sync::Arc::new(move |command: &str, code: i32, seconds: f64| {
        seen_hook.lock().unwrap().push((command.to_string(), code, seconds));
    }));
    assert_eq!(agent.run().unwrap(), 0);
    let calls = seen.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "exit 7");
    assert_eq!(calls[0].1, 7);
    assert!(calls[0].2 >= 0.0);
    let bodies = script.bodies.lock().unwrap().clone();
    let output = bodies[1]["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "function_call_output")
        .unwrap();
    assert!(
        output["output"].as_str().unwrap().contains("[exit 7,"),
        "{}",
        output["output"]
    );
}

#[test]
fn long_tool_output_is_truncated_in_the_middle_with_a_pointer_to_the_file() {
    let session_dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let script = Script::default();
    *script.replies.lock().unwrap() = vec![
        reply(
            "",
            &[(
                "c1",
                "bash",
                &json!({"command": "seq 1 200000", "description": "Numbers"}).to_string(),
            )],
        ),
        reply("done", &[]),
    ];
    let base = block_on(start(script.clone()));
    let mut agent = session_with(&session_dir, &base, work.path(), json!({"tool_output_max_chars": 200}));
    assert_eq!(agent.run().unwrap(), 0);
    let bodies = script.bodies.lock().unwrap().clone();
    let output = bodies[1]["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "function_call_output")
        .unwrap();
    let text = output["output"].as_str().unwrap();
    assert!(text.contains("chars truncated"), "{text}");
    assert!(text.contains("t001_c1.txt"), "{text}");
    assert!(text.len() < 400, "{}", text.len());
    // The file keeps everything the model did not see.
    let full = std::fs::read_to_string(session_dir.path().join("log/outputs/t001_c1.txt")).unwrap();
    assert!(full.contains("200000"));
}

#[test]
fn the_shell_environment_policy_limits_what_a_command_sees() {
    let session_dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let script = Script::default();
    *script.replies.lock().unwrap() = vec![
        reply(
            "",
            &[(
                "c1",
                "bash",
                &json!({"command": "echo \"[$SECRET_VALUE][$KEPT_VALUE]\"", "description": "Env"}).to_string(),
            )],
        ),
        reply("done", &[]),
    ];
    let base = block_on(start(script.clone()));
    // The policy is process-wide, so this test sets its own variables for the command.
    let mut agent = session_with(
        &session_dir,
        &base,
        work.path(),
        json!({
            "shell_environment_policy": {"inherit": "all", "ignore_default_excludes": false, "set": {"KEPT_VALUE": "kept"}}
        }),
    );
    // Serialize process-wide environment mutations in this test binary.
    static ENV_LOCK: Mutex<()> = Mutex::new(());
    let code = {
        let _env_guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        struct ClearSecret;
        impl Drop for ClearSecret {
            fn drop(&mut self) {
                std::env::remove_var("SECRET_VALUE");
            }
        }
        std::env::set_var("SECRET_VALUE", "must-not-appear");
        let _clear = ClearSecret;
        agent.run().unwrap()
    };
    assert_eq!(code, 0);
    let bodies = script.bodies.lock().unwrap().clone();
    let output = bodies[1]["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "function_call_output")
        .unwrap();
    let text = output["output"].as_str().unwrap();
    assert!(!text.contains("must-not-appear"), "{text}");
    assert!(text.contains("[kept]"), "{text}");
}

#[test]
fn the_status_line_counts_the_context() {
    let session_dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let script = Script::default();
    *script.replies.lock().unwrap() = vec![reply("done", &[])];
    let base = block_on(start(script));
    let mut agent = session_with(&session_dir, &base, work.path(), json!({"context_window": 200000}));
    agent.run().unwrap();
    agent.meta.insert("last_context_tokens".into(), json!(1234));
    agent.meta.insert("input_tokens".into(), json!(1234567));
    let line = agent.status_line();
    assert!(
        line.starts_with("[harness] turn 1 | context 1,234 / 200,000 tokens"),
        "{line}"
    );
    assert!(line.contains("total in 1,234,567"), "{line}");
    assert!(line.contains(" min elapsed"), "{line}");
    assert_eq!(drakon_runtime::agent::thousands(1234567), "1,234,567");
    assert_eq!(drakon_runtime::agent::thousands(999), "999");
}

#[test]
fn bash_merges_stdout_and_stderr_without_overwriting_each_other() {
    let session_dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let script = Script::default();
    *script.replies.lock().unwrap() = vec![
        reply(
            "",
            &[(
                "c1",
                "bash",
                &json!({"command": "echo out1; echo err1 >&2; echo out2", "description": "Mixed output"}).to_string(),
            )],
        ),
        reply("done", &[]),
    ];
    let base = block_on(start(script.clone()));
    let mut agent = session(&session_dir, &base, work.path());
    assert_eq!(agent.run().unwrap(), 0);
    let bodies = script.bodies.lock().unwrap().clone();
    let output = bodies[1]["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "function_call_output")
        .unwrap();
    let shown = output["output"].as_str().unwrap();
    assert!(
        shown.contains("out1\nerr1\nout2\n"),
        "tool output lost a line: {shown:?}"
    );
    let file = std::fs::read_to_string(session_dir.path().join("log/outputs/t001_c1.txt")).unwrap();
    assert!(file.starts_with("$ echo out1; echo err1 >&2; echo out2\n"), "{file:?}");
    assert!(file.contains("out1\nerr1\nout2\n"), "output file lost a line: {file:?}");
}

#[test]
fn the_workdir_is_where_bash_runs() {
    let session_dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let script = Script::default();
    *script.replies.lock().unwrap() = vec![
        reply(
            "",
            &[(
                "c1",
                "bash",
                &json!({"command": "pwd", "description": "Where"}).to_string(),
            )],
        ),
        reply("done", &[]),
    ];
    let base = block_on(start(script.clone()));
    let mut agent = session(&session_dir, &base, work.path());
    assert_eq!(agent.run().unwrap(), 0);
    let bodies = script.bodies.lock().unwrap().clone();
    let output = bodies[1]["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "function_call_output")
        .unwrap();
    let printed = output["output"].as_str().unwrap();
    let expected = work.path().canonicalize().unwrap();
    assert!(printed.contains(expected.to_str().unwrap()), "{printed}");
}

#[test]
fn a_refusal_stops_the_turn_without_keeping_the_response() {
    let session_dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let script = Script::default();
    let refusal = concat!(
        "event: response.output_item.done\n",
        "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"message\",\"role\":\"assistant\",",
        "\"content\":[{\"type\":\"refusal\",\"refusal\":\"I cannot help with that.\"}]}}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"refusal\":{\"type\":\"refusal\",\"category\":\"cyber\"},",
        "\"output\":[],\"usage\":{}}}\n\n"
    );
    *script.replies.lock().unwrap() = vec![refusal.to_string()];
    let base = block_on(start(script.clone()));
    let mut agent = session(&session_dir, &base, work.path());
    assert_eq!(agent.run().unwrap(), 0);
    let result = std::fs::read_to_string(session_dir.path().join("log/result.md")).unwrap();
    assert!(result.starts_with("# stopped_refusal"), "{result}");
    assert!(result.contains("(cyber)"), "{result}");
    // The refused response is not in the transcript.
    let data: Value =
        serde_json::from_str(&std::fs::read_to_string(session_dir.path().join("transcript.json")).unwrap()).unwrap();
    let text = data.to_string();
    assert!(!text.contains("I cannot help with that."), "{text}");
}

#[test]
fn an_incomplete_reply_gets_another_call() {
    let session_dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let script = Script::default();
    let incomplete = concat!(
        "event: response.output_item.done\n",
        "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"message\",\"role\":\"assistant\",",
        "\"content\":[{\"type\":\"output_text\",\"text\":\"half\"}]}}\n\n",
        "event: response.incomplete\n",
        "data: {\"type\":\"response.incomplete\",\"response\":{\"status\":\"incomplete\",\"incomplete_details\":{\"reason\":\"max_output_tokens\"},",
        "\"usage\":{}}}\n\n"
    );
    *script.replies.lock().unwrap() = vec![incomplete.to_string(), reply("the rest", &[])];
    let base = block_on(start(script.clone()));
    let mut agent = session(&session_dir, &base, work.path());
    assert_eq!(agent.run().unwrap(), 0);
    assert_eq!(script.bodies.lock().unwrap().len(), 2);
    let result = std::fs::read_to_string(session_dir.path().join("log/result.md")).unwrap();
    assert!(result.contains("the rest"), "{result}");
    // The model was told its reply was cut off.
    let bodies = script.bodies.lock().unwrap().clone();
    assert!(bodies[1].to_string().contains("the model response was cut off"));
}

#[test]
fn compaction_is_off_by_default() {
    let session_dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let script = Script::default();
    *script.replies.lock().unwrap() = vec![reply("done", &[])];
    let base = block_on(start(script));
    let mut agent = session(&session_dir, &base, work.path());
    agent.start().unwrap();
    assert!(!agent.compact_context(false).unwrap());
}

#[derive(Clone, Default)]
struct ChatScript {
    bodies: Arc<Mutex<Vec<Value>>>,
}

async fn chat_completions(State(script): State<ChatScript>, body: String) -> Response<Body> {
    let parsed: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    script.bodies.lock().unwrap().push(parsed.clone());
    let has_image = parsed["messages"]
        .as_array()
        .map(|messages| {
            messages.iter().any(|m| {
                m.get("content")
                    .and_then(Value::as_array)
                    .map(|parts| parts.iter().any(|p| p["type"] == "image_url"))
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false);
    let reply = if has_image {
        "data: {\"error\":{\"type\":\"invalid_request_error\",\"message\":\"Could not process image\"}}\n\n".to_string()
    } else {
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"accepted\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".to_string()
    };
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(Body::from(reply))
        .unwrap()
}

async fn start_chat(script: ChatScript) -> String {
    let app = Router::new()
        .route("/v1/chat/completions", post(chat_completions))
        .with_state(script);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}/v1")
}

#[test]
fn a_chat_stream_rejecting_an_image_recovers_and_stays_usable_after_restart() {
    let session_dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let script = ChatScript::default();
    let base = block_on(start_chat(script.clone()));
    let mut agent = session_with(&session_dir, &base, work.path(), json!({"provider": "openai-chat"}));
    agent.start().unwrap();
    let image = json!({"type": "input_image", "image_url": "data:image/png;base64,iVBORw0KGgo="});
    let (status, summary) = agent.submit("keep this text", Some(vec![image]), true).unwrap();
    assert_eq!(status, "replied");
    assert_eq!(summary, "accepted");
    let mut restarted = session_with(&session_dir, &base, work.path(), json!({"provider": "openai-chat"}));
    assert_eq!(restarted.run().unwrap(), 0);
    let bodies = script.bodies.lock().unwrap().clone();
    let sent_images: Vec<bool> = bodies
        .iter()
        .map(|body| {
            body["messages"]
                .as_array()
                .map(|ms| {
                    ms.iter().any(|m| {
                        m.get("content")
                            .and_then(Value::as_array)
                            .map(|parts| parts.iter().any(|p| p["type"] == "image_url"))
                            .unwrap_or(false)
                    })
                })
                .unwrap_or(false)
        })
        .collect();
    let summary: Vec<String> = bodies
        .iter()
        .map(|b| {
            b["messages"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| serde_json::to_string(m).unwrap())
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect();
    assert_eq!(sent_images, vec![true, false, false], "{summary:#?}");
    for body in &bodies[1..] {
        let messages = body["messages"].as_array().unwrap();
        assert!(Value::Array(messages[1..].to_vec())
            .to_string()
            .contains("keep this text"));
    }
}

#[test]
fn a_headless_follow_up_omits_the_description_and_still_replies() {
    let session_dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let script = Script::default();
    *script.replies.lock().unwrap() = vec![reply("First", &[]), reply("Second", &[]), reply("Third", &[])];
    let base = block_on(start(script.clone()));
    let mut agent = session(&session_dir, &base, work.path());
    agent.start().unwrap();
    assert_eq!(
        agent.submit("interactive", None, true).unwrap(),
        ("replied".to_string(), "First".to_string())
    );
    assert_eq!(
        agent.submit_with("script", None, true, false).unwrap(),
        ("replied".to_string(), "Second".to_string())
    );
    assert_eq!(
        agent.submit("interactive again", None, true).unwrap(),
        ("replied".to_string(), "Third".to_string())
    );
    let bodies = script.bodies.lock().unwrap().clone();
    let params: Vec<&Value> = bodies.iter().map(|b| &b["tools"][0]["parameters"]).collect();
    let has_description: Vec<bool> = params
        .iter()
        .map(|p| p["properties"].get("description").is_some())
        .collect();
    assert_eq!(has_description, vec![true, false, true]);
    assert_eq!(params[1]["required"], json!(["command"]));
}

#[test]
fn history_is_recovered_without_counters() {
    for counters in [
        None,
        Some(json!({})),
        Some(json!([])),
        Some(json!([1])),
        Some(json!({"turn": 2})),
    ] {
        let session_dir = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let script = Script::default();
        *script.replies.lock().unwrap() = vec![reply("continued", &[])];
        let base = block_on(start(script.clone()));
        let mut first = session(&session_dir, &base, work.path());
        first.start().unwrap();
        first.items = vec![
            json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "original question"}]}),
            json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "prior work"}]}),
        ];
        first.save_transcript(true).unwrap();
        if let Some(counters) = counters {
            std::fs::write(session_dir.path().join(".state/meta.json"), counters.to_string()).unwrap();
        }
        let mut resumed = session(&session_dir, &base, work.path());
        assert_eq!(resumed.run().unwrap(), 0);
        let bodies = script.bodies.lock().unwrap().clone();
        let input = bodies[0]["input"].to_string();
        assert!(input.contains("prior work"), "{input}");
        assert!(!input.contains("List the files."), "{input}");
        let meta: Value =
            serde_json::from_str(&std::fs::read_to_string(session_dir.path().join(".state/meta.json")).unwrap())
                .unwrap();
        assert_eq!(meta["status"], "done");
    }
}

#[test]
fn recovery_accepts_an_edited_list_but_never_overwrites_invalid_history() {
    let session_dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let script = Script::default();
    let base = block_on(start(script));
    let path = session_dir.path().join("transcript.json");
    for wrapped in [true, false] {
        let items =
            vec![json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "kept"}]})];
        let text = if wrapped {
            json!({"items": items}).to_string()
        } else {
            Value::Array(items.clone()).to_string()
        };
        std::fs::write(&path, &text).unwrap();
        let mut agent = session(&session_dir, &base, work.path());
        assert!(agent.start().unwrap());
        assert_eq!(agent.items, items);
        let invalid = if wrapped {
            json!({"items": [1]}).to_string()
        } else {
            json!([1]).to_string()
        };
        std::fs::write(&path, &invalid).unwrap();
        assert!(agent.run().is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), invalid);
    }
}

#[test]
fn last_good_copy_is_validated_when_counters_are_missing() {
    let session_dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let script = Script::default();
    let base = block_on(start(script));
    let mut original = session(&session_dir, &base, work.path());
    original.start().unwrap();
    original.items = vec![
        json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "last accepted"}]}),
    ];
    original.save_transcript(true).unwrap();
    std::fs::write(session_dir.path().join("transcript.json"), "{").unwrap();
    let mut resumed = session(&session_dir, &base, work.path());
    assert!(resumed.start().unwrap());
    assert_eq!(resumed.items, original.items);
}

#[test]
fn recovery_keeps_previous_command_output_and_recovers_the_turn() {
    for journal in [true, false] {
        let session_dir = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let script = Script::default();
        *script.replies.lock().unwrap() = vec![
            reply(
                "",
                &[(
                    "c1",
                    "bash",
                    &json!({"command": "printf previous", "description": "Print"}).to_string(),
                )],
            ),
            reply("first reply", &[]),
            reply(
                "",
                &[(
                    "c1",
                    "bash",
                    &json!({"command": "printf next", "description": "Print"}).to_string(),
                )],
            ),
            reply("second reply", &[]),
        ];
        let base = block_on(start(script));
        let mut agent = session(&session_dir, &base, work.path());
        assert_eq!(agent.run().unwrap(), 0);
        let old = session_dir.path().join("log/outputs/t001_c1.txt");
        let saved = std::fs::read(&old).unwrap();
        let original: Value =
            serde_json::from_str(&std::fs::read_to_string(session_dir.path().join("transcript.json")).unwrap())
                .unwrap();
        let original_items = original["items"].as_array().unwrap().clone();
        std::fs::remove_file(session_dir.path().join(".state/meta.json")).unwrap();
        let journal_path = session_dir.path().join("log/journal.jsonl");
        if journal {
            let mut existing = std::fs::read(&journal_path).unwrap();
            existing.extend_from_slice(b"{\"turn\":");
            std::fs::write(&journal_path, existing).unwrap();
        } else {
            std::fs::remove_file(&journal_path).unwrap();
        }
        let mut resumed = session(&session_dir, &base, work.path());
        assert_eq!(resumed.run().unwrap(), 0);
        let after: Value =
            serde_json::from_str(&std::fs::read_to_string(session_dir.path().join("transcript.json")).unwrap())
                .unwrap();
        let after_items = after["items"].as_array().unwrap();
        assert_eq!(&after_items[..original_items.len()], &original_items[..]);
        assert_eq!(std::fs::read(&old).unwrap(), saved);
        let new = session_dir.path().join(format!(
            "log/outputs/{}",
            if journal { "t003_c1.txt" } else { "t002_c1.txt" }
        ));
        assert!(std::fs::read_to_string(&new).unwrap().contains("next"));
        let meta: Value =
            serde_json::from_str(&std::fs::read_to_string(session_dir.path().join(".state/meta.json")).unwrap())
                .unwrap();
        assert_eq!(meta["status"], "done");
    }
}

#[test]
fn every_command_sees_the_login_files_as_the_last_one_left_them() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir(&home).unwrap();
    std::fs::write(home.join(".bash_profile"), "[ -f ~/tool/env ] && . ~/tool/env\n").unwrap();
    let bash = |id: &'static str, args: &'static str| [(id, "bash", args)];
    let script = Script::default();
    *script.replies.lock().unwrap() = vec![
        reply(
            "",
            &bash(
                "c1",
                r#"{"command": "echo \"first: $TOOL\"; mkdir ~/tool; echo export TOOL=installed > ~/tool/env"}"#,
            ),
        ),
        reply("", &bash("c2", r#"{"command": "echo \"second: $TOOL\""}"#)),
        reply("done", &[]),
    ];
    let base = block_on(start(script.clone()));
    let policy = json!({"shell_environment_policy": {"set": {"HOME": home}}});
    let mut agent = session_with(&dir, &base, dir.path(), policy);
    agent.start().unwrap();
    agent.submit("install it", None, true).unwrap();
    let last = script.bodies.lock().unwrap().last().unwrap().to_string();
    assert!(last.contains("first: \\n"), "{last}");
    assert!(last.contains("second: installed"), "{last}");
    assert!(
        !dir.path().join(".state/next_output.txt").exists(),
        "a shell was left waiting after the turn"
    );
}
