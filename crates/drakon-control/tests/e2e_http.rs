//! Deterministic offline E2E tests for `Controller`: real turns, streaming, steering,
//! interrupts, configuration, provider switching, image reading, history replay, and auto-titling
//! against a local scripted Responses HTTP server.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use drakon_control::Controller;
use serde_json::{json, Value};

static ENV_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    ENV_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

struct HomeGuard {
    path: PathBuf,
    prev: Option<String>,
}

impl HomeGuard {
    fn new() -> Self {
        Self::with_titles("off")
    }

    fn with_titles(session_titles: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "drakon-control-e2e-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(
            path.join("config.json"),
            json!({"session_titles": session_titles, "auth": "none"}).to_string(),
        )
        .unwrap();
        let prev = std::env::var("DRAKON_HOME").ok();
        std::env::set_var("DRAKON_HOME", &path);
        Self { path, prev }
    }
}

impl Drop for HomeGuard {
    fn drop(&mut self) {
        match &self.prev {
            Some(v) => std::env::set_var("DRAKON_HOME", v),
            None => std::env::remove_var("DRAKON_HOME"),
        }
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[derive(Clone)]
enum Step {
    Reply(Vec<Value>),
    Wait(Arc<(Mutex<bool>, std::sync::Condvar)>, Vec<Value>),
}

struct Script {
    steps: Mutex<Vec<Step>>,
    entered: Mutex<usize>,
    bodies: Mutex<Vec<Value>>,
    arrived: Arc<(Mutex<bool>, std::sync::Condvar)>,
}

fn say(text: &str) -> Value {
    json!({
        "type": "message",
        "id": "msg1",
        "role": "assistant",
        "status": "completed",
        "content": [{"type": "output_text", "text": text, "annotations": []}]
    })
}

fn call(id: &str, name: &str, args: Value) -> Value {
    json!({
        "type": "function_call",
        "id": format!("fc_{id}"),
        "call_id": id,
        "name": name,
        "arguments": args.to_string()
    })
}

fn sse_reply(items: &[Value]) -> String {
    let mut out =
        String::from("event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"r\"}}\n\n");
    let mut output: Vec<Value> = vec![json!({
        "type": "reasoning",
        "id": "rs1",
        "summary": [],
        "encrypted_content": "enc"
    })];
    for (i, item) in items.iter().enumerate() {
        out.push_str(&format!(
            "event: response.output_item.done\ndata: {}\n\n",
            json!({"type": "response.output_item.done", "output_index": i, "item": item})
        ));
        if item.get("type").and_then(Value::as_str) == Some("message") {
            if let Some(content) = item.get("content").and_then(Value::as_array) {
                for part in content {
                    if let Some(text) = part.get("text").and_then(Value::as_str) {
                        out.push_str(&format!(
                            "event: response.output_text.delta\ndata: {}\n\n",
                            json!({"type": "response.output_text.delta", "output_index": i, "delta": text})
                        ));
                    }
                }
            }
        }
        output.push(item.clone());
    }
    out.push_str(&format!(
        "event: response.completed\ndata: {}\n\n",
        json!({
            "type": "response.completed",
            "response": {
                "id": "r",
                "status": "completed",
                "model": "offline",
                "output": output,
                "usage": {
                    "input_tokens": 100 + items.len() as i64,
                    "input_tokens_details": {"cached_tokens": 10},
                    "output_tokens": 5
                }
            }
        })
    ));
    out
}

struct FakeServer {
    addr: std::net::SocketAddr,
    stop: Arc<AtomicBool>,
    script: Arc<Script>,
}

impl FakeServer {
    fn start(replies: Vec<Step>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let script = Arc::new(Script {
            steps: Mutex::new(replies),
            entered: Mutex::new(0),
            bodies: Mutex::new(Vec::new()),
            arrived: Arc::new((Mutex::new(false), std::sync::Condvar::new())),
        });
        let stop_t = stop.clone();
        let script_t = script.clone();
        std::thread::spawn(move || {
            while !stop_t.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let s = script_t.clone();
                        std::thread::spawn(move || {
                            let _ = handle_conn(stream, &s);
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self { addr, stop, script }
    }

    fn url(&self) -> String {
        format!("http://{}/v1", self.addr)
    }

    fn bodies(&self) -> Vec<Value> {
        self.script.bodies.lock().unwrap().clone()
    }

    fn wait_entered(&self, n: usize, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if *self.script.entered.lock().unwrap() >= n {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn handle_conn(mut stream: TcpStream, script: &Script) -> std::io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 {
        return Ok(());
    }
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line)?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse().unwrap_or(0);
            }
        }
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body)?;
    }
    let body_text = String::from_utf8_lossy(&body).to_string();
    if let Ok(parsed) = serde_json::from_str::<Value>(&body_text) {
        script.bodies.lock().unwrap().push(parsed);
    }
    {
        let mut n = script.entered.lock().unwrap();
        *n += 1;
    }
    {
        let (lock, cv) = &*script.arrived;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }
    let step = {
        let mut steps = script.steps.lock().unwrap();
        if steps.len() > 1 {
            steps.remove(0)
        } else {
            steps
                .first()
                .cloned()
                .unwrap_or(Step::Reply(vec![say("script exhausted")]))
        }
    };
    let items = match step {
        Step::Reply(items) => items,
        Step::Wait(gate, items) => {
            let (lock, cv) = &*gate;
            let mut done = lock.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(15);
            while !*done {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                let (g, _) = cv.wait_timeout(done, left).unwrap();
                done = g;
            }
            items
        }
    };
    let payload = sse_reply(&items);
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        payload.len(),
        payload
    );
    stream.write_all(response.as_bytes())?;
    stream.flush()?;
    Ok(())
}

fn make_session(home_work: &Path, base: &str) -> (PathBuf, PathBuf) {
    make_session_with(home_work, base, json!({}))
}

fn make_session_with(home_work: &Path, base: &str, overrides: Value) -> (PathBuf, PathBuf) {
    let work = home_work.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let dir = home_work.join("session");
    for sub in ["log/outputs", ".state"] {
        std::fs::create_dir_all(dir.join(sub)).unwrap();
    }
    std::fs::write(dir.join("prompt.md"), "You are a deterministic test agent.").unwrap();
    let mut cfg = json!({
        "provider": "openai-responses",
        "model": "offline",
        "api_base": base,
        "workdir": work.to_string_lossy(),
        "auth": "none",
        "api_key_env": null,
        "stream_idle_timeout_ms": 5000,
        "request_max_retries": 0,
        "stream_max_retries": 0,
        "unbounded_connection_retries": false,
        "status_line": false,
        "progress_updates": false,
        "max_turns": null,
        "session_titles": "off",
        "project_instructions": false,
    });
    if let (Some(cfg), Some(extra)) = (cfg.as_object_mut(), overrides.as_object()) {
        cfg.extend(extra.clone());
    }
    std::fs::write(dir.join("config.json"), cfg.to_string()).unwrap();
    (dir, work)
}

fn png() -> Vec<u8> {
    vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3]
}

fn wait_until(mut predicate: impl FnMut() -> bool, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if predicate() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

fn collect_events(ctl: &Arc<Controller>) -> Arc<Mutex<Vec<Value>>> {
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    let mut rx = ctl.subscribe();
    std::thread::spawn(move || {
        while let Ok(ev) = rx.blocking_recv() {
            sink.lock().unwrap().push(ev);
        }
    });
    events
}

fn has_idle(events: &Arc<Mutex<Vec<Value>>>, count: usize) -> bool {
    events
        .lock()
        .unwrap()
        .iter()
        .filter(|e| e.get("type").and_then(Value::as_str) == Some("idle"))
        .count()
        >= count
}

#[test]
fn turn_streams_deltas_runs_bash_and_replays_history_and_images() {
    let _g = env_lock();
    let _home = HomeGuard::new();
    let srv = FakeServer::start(vec![
        Step::Reply(vec![call(
            "c1",
            "bash",
            json!({"command": "printf hi > made.txt; printf live-output", "description": "Make file"}),
        )]),
        Step::Reply(vec![say("Made **made.txt**.")]),
    ]);
    let tmp = tempfile::tempdir().unwrap();
    let (dir, work) = make_session(tmp.path(), &srv.url());
    let ctl = Controller::new(dir.clone(), work.clone()).unwrap();
    let events = collect_events(&ctl);

    assert!(ctl.is_fresh());
    assert_eq!(
        ctl.send("write a file".into(), vec![("shot.png".into(), png())], "steer")
            .unwrap(),
        "started"
    );
    assert!(
        wait_until(|| has_idle(&events, 1), Duration::from_secs(20)),
        "turn idle"
    );
    assert!(!ctl.is_fresh());
    assert!(!ctl.is_busy());

    let evs = events.lock().unwrap().clone();
    let user = evs.iter().find(|e| e["type"] == "user").unwrap();
    assert_eq!(user["text"], "write a file");
    assert_eq!(user["images"], 1);
    assert!(evs.iter().any(|e| e["type"] == "model_call"));
    let text: String = evs
        .iter()
        .filter(|e| e["type"] == "text")
        .filter_map(|e| e["delta"].as_str())
        .collect();
    assert!(text.contains("Made"), "streamed text: {text}");
    assert!(evs.iter().any(|e| e["type"] == "tool_start" && e["name"] == "bash"));
    assert!(evs
        .iter()
        .any(|e| e["type"] == "tool_end" && e["ok"] == true && e["status"].as_str().unwrap().ends_with('s')));
    let live: String = evs
        .iter()
        .filter(|e| e["type"] == "tool_output")
        .filter_map(|e| e["delta"].as_str())
        .collect();
    if !live.is_empty() {
        assert!(
            !live.contains("$ printf"),
            "first line (the command) must be skipped: {live:?}"
        );
    }
    let end = evs.iter().find(|e| e["type"] == "turn_end").unwrap();
    assert_eq!(end["status"], "replied");
    assert!(end["elapsed_s"].as_f64().is_some());
    assert_eq!(std::fs::read_to_string(work.join("made.txt")).unwrap(), "hi");

    // History matches the ACP replay contract, including stored image access via `image_file`.
    let hist = drakon_control::history(&dir);
    let kinds: Vec<&str> = hist.iter().filter_map(|e| e["type"].as_str()).collect();
    assert_eq!(kinds.first(), Some(&"user"));
    assert!(kinds.contains(&"tool"), "kinds: {kinds:?}");
    assert!(kinds.contains(&"assistant"), "kinds: {kinds:?}");
    let tool = hist.iter().find(|e| e["type"] == "tool").unwrap();
    assert_eq!(tool["name"], "bash");
    assert_eq!(tool["ok"], true);
    assert_eq!(tool["output"], "live-output");

    let pic_name = hist[0]["pictures"][0].as_str().expect("stored picture name");
    let pic_path = ctl.dir().join("images").join(pic_name);
    let (pic_bytes, pic_mime) = ctl.image_file(&pic_path.to_string_lossy()).unwrap();
    assert_eq!(pic_bytes, png());
    assert_eq!(pic_mime, "image/png");
    ctl.shutdown();
}

#[test]
fn mid_turn_steer_reaches_the_next_model_call_of_the_same_turn() {
    let _g = env_lock();
    let _home = HomeGuard::new();
    let srv = FakeServer::start(vec![
        Step::Reply(vec![call(
            "c1",
            "bash",
            json!({"command": "sleep 0.6; echo step1", "description": "Slow step"}),
        )]),
        Step::Reply(vec![say("Final with steer.")]),
    ]);
    let tmp = tempfile::tempdir().unwrap();
    let (dir, work) = make_session(tmp.path(), &srv.url());
    let ctl = Controller::new(dir, work).unwrap();
    let events = collect_events(&ctl);

    assert_eq!(ctl.send("start".into(), Vec::new(), "steer").unwrap(), "started");
    assert!(
        wait_until(
            || events.lock().unwrap().iter().any(|e| e["type"] == "tool_start"),
            Duration::from_secs(10)
        ),
        "bash tool started"
    );
    assert_eq!(
        ctl.send("steer mid-turn".into(), Vec::new(), "steer").unwrap(),
        "queued"
    );
    assert!(
        wait_until(|| has_idle(&events, 1), Duration::from_secs(20)),
        "turn idle"
    );

    let bodies = srv.bodies();
    assert_eq!(bodies.len(), 2, "the steer joins the next call of the same turn");
    let second = bodies[1].to_string();
    assert!(second.contains("steer mid-turn"), "second call missing steer: {second}");
    let evs = events.lock().unwrap().clone();
    assert_eq!(evs.iter().filter(|e| e["type"] == "turn_end").count(), 1, "one turn");
    assert!(
        evs.iter()
            .any(|e| e["type"] == "user" && e["text"] == "steer mid-turn" && e["queued"] == true),
        "steer delivered as a queued user item: {evs:?}"
    );
    ctl.shutdown();
}

#[test]
fn interrupt_stops_a_running_turn_and_reports_dropped_steers() {
    let _g = env_lock();
    let _home = HomeGuard::new();
    let srv = FakeServer::start(vec![
        Step::Reply(vec![call(
            "c1",
            "bash",
            json!({"command": "echo started; sleep 60", "description": "Wait"}),
        )]),
        Step::Reply(vec![say("never")]),
    ]);
    let tmp = tempfile::tempdir().unwrap();
    let (dir, work) = make_session(tmp.path(), &srv.url());
    let ctl = Controller::new(dir, work).unwrap();
    let events = collect_events(&ctl);

    assert_eq!(ctl.send("wait".into(), Vec::new(), "steer").unwrap(), "started");
    assert!(
        wait_until(
            || events.lock().unwrap().iter().any(|e| e["type"] == "tool_start"),
            Duration::from_secs(10)
        ),
        "tool started"
    );
    assert_eq!(ctl.send("never sent".into(), Vec::new(), "steer").unwrap(), "queued");
    ctl.interrupt().unwrap();
    assert!(
        wait_until(|| has_idle(&events, 1), Duration::from_secs(15)),
        "stopped turn idle"
    );
    let evs = events.lock().unwrap().clone();
    assert!(evs.iter().any(|e| e["type"] == "stopping"));
    let end = evs.iter().find(|e| e["type"] == "turn_end").unwrap();
    assert_eq!(end["status"], "interrupted");
    assert_eq!(end["not_sent"], json!(["never sent"]));
    assert_eq!(end["kept"], false);
    assert!(!ctl.is_busy());
    assert_eq!(srv.bodies().len(), 1, "a stopped turn never makes another call");
    ctl.shutdown();
}

#[test]
fn auto_title_sets_session_title_after_first_reply() {
    let _g = env_lock();
    let _home = HomeGuard::with_titles("auto");
    let srv = FakeServer::start(vec![
        Step::Reply(vec![say("Hello from the assistant.")]),
        Step::Reply(vec![say("Greeting Assistant")]),
    ]);
    let tmp = tempfile::tempdir().unwrap();
    let (dir, work) = make_session_with(tmp.path(), &srv.url(), json!({"session_titles": "auto"}));
    std::fs::write(dir.join("session.json"), json!({"id": "test-session"}).to_string()).unwrap();
    let ctl = Controller::new(dir.clone(), work).unwrap();
    let events = collect_events(&ctl);

    assert_eq!(ctl.send("Say hello".into(), Vec::new(), "steer").unwrap(), "started");
    assert!(
        wait_until(|| has_idle(&events, 1), Duration::from_secs(20)),
        "turn idle"
    );
    assert!(
        wait_until(
            || {
                std::fs::read_to_string(dir.join("session.json"))
                    .ok()
                    .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                    .and_then(|v| v.get("title").and_then(Value::as_str).map(str::to_string))
                    .is_some_and(|t| !t.is_empty())
            },
            Duration::from_secs(15)
        ),
        "auto_title should populate session.json title"
    );
    let info = drakon_core::session::info(&dir);
    assert_eq!(info["title"], "Greeting Assistant");
    ctl.shutdown();
}

#[test]
fn configure_and_use_provider_serialize_with_turns() {
    let _g = env_lock();
    let _home = HomeGuard::new();
    let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let srv = FakeServer::start(vec![Step::Wait(gate.clone(), vec![say("done")])]);
    let tmp = tempfile::tempdir().unwrap();
    let (dir, work) = make_session(tmp.path(), &srv.url());
    let ctl = Controller::new(dir, work).unwrap();
    ctl.keep_choices_here();
    let events = collect_events(&ctl);

    assert_eq!(ctl.send("first".into(), Vec::new(), "steer").unwrap(), "started");
    assert!(srv.wait_entered(1, Duration::from_secs(10)));

    // `use_provider` is refused mid-turn; `configure` defers until turn completion.
    assert!(ctl.use_provider("missing-provider", "gpt-5.4").is_err());
    ctl.configure("progress_updates", json!(true)).unwrap();

    {
        let (lock, cv) = &*gate;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }
    assert!(
        wait_until(|| has_idle(&events, 1), Duration::from_secs(20)),
        "turn idle"
    );
    assert_eq!(ctl.config().get("progress_updates"), Some(&json!(true)));

    // Between turns, unknown provider still returns an error without corrupting config.
    assert!(ctl.use_provider("missing-provider", "gpt-5.4").is_err());
    assert_eq!(ctl.config().get("model"), Some(&json!("offline")));
    ctl.shutdown();
}

#[test]
fn concurrent_sends_configures_and_interrupts_do_not_race() {
    let _g = env_lock();
    let _home = HomeGuard::new();
    let srv = FakeServer::start(vec![Step::Reply(vec![say("ok")])]);
    let tmp = tempfile::tempdir().unwrap();
    let (dir, work) = make_session(tmp.path(), &srv.url());
    let ctl = Controller::new(dir, work).unwrap();
    ctl.keep_choices_here();
    let events = collect_events(&ctl);

    let mut handles = Vec::new();
    {
        let ctl = ctl.clone();
        handles.push(std::thread::spawn(move || {
            for i in 0..8 {
                let _ = ctl.send(format!("msg {i}"), Vec::new(), "steer");
            }
        }));
    }
    {
        let ctl = ctl.clone();
        handles.push(std::thread::spawn(move || {
            for i in 0..12 {
                let _ = ctl.configure("progress_updates", json!(i % 2 == 0));
                let _ = ctl.configure("model", json!("offline"));
                let _ = ctl.config();
            }
        }));
    }
    {
        let ctl = ctl.clone();
        handles.push(std::thread::spawn(move || {
            for _ in 0..8 {
                let _ = ctl.interrupt();
                let _ = ctl.use_provider("nonexistent", "offline");
                std::thread::sleep(Duration::from_millis(2));
            }
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }
    assert!(
        wait_until(
            || !ctl.is_busy() && events.lock().unwrap().iter().any(|e| e["type"] == "idle"),
            Duration::from_secs(30)
        ),
        "turns drained"
    );
    assert!(!ctl.is_busy());
    ctl.shutdown();
}

#[test]
fn concurrent_send_racing_work_completion_never_clobbers_turn2() {
    let _g = env_lock();
    let _home = HomeGuard::new();
    for iter in 0..8 {
        let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let srv = FakeServer::start(vec![
            Step::Wait(gate.clone(), vec![say(&format!("r1-{iter}"))]),
            Step::Reply(vec![say(&format!("r2-{iter}"))]),
        ]);
        let tmp = tempfile::tempdir().unwrap();
        let (dir, work) = make_session(tmp.path(), &srv.url());
        let ctl = Controller::new(dir, work).unwrap();
        let events = collect_events(&ctl);

        assert_eq!(ctl.send(format!("one-{iter}"), Vec::new(), "steer").unwrap(), "started");
        assert!(srv.wait_entered(1, Duration::from_secs(10)));

        let ctl2 = ctl.clone();
        let msg2 = format!("two-{iter}");
        let racer = std::thread::spawn(move || {
            let mut outcome = String::new();
            for _ in 0..50 {
                if !ctl2.is_busy() {
                    outcome = ctl2.send(msg2.clone(), Vec::new(), "steer").unwrap();
                    break;
                }
                std::thread::yield_now();
            }
            if outcome.is_empty() {
                outcome = ctl2.send(msg2, Vec::new(), "steer").unwrap();
            }
            outcome
        });
        {
            let (l, cv) = &*gate;
            *l.lock().unwrap() = true;
            cv.notify_all();
        }
        let outcome = racer.join().unwrap();

        let expected_idles = if outcome == "started" { 2 } else { 1 };
        assert!(
            wait_until(|| has_idle(&events, expected_idles), Duration::from_secs(20)),
            "iter {iter}: expected {expected_idles} idle events (outcome={outcome})"
        );
        assert!(wait_until(|| !ctl.is_busy(), Duration::from_secs(10)));

        let evs = events.lock().unwrap().clone();
        if outcome == "started" {
            let u1 = evs
                .iter()
                .position(|e| e["type"] == "user" && e["text"] == format!("one-{iter}"))
                .expect("user 1");
            let u2 = evs
                .iter()
                .position(|e| e["type"] == "user" && e["text"] == format!("two-{iter}"))
                .expect("user 2");
            let first_idle = evs.iter().position(|e| e["type"] == "idle").expect("idle 1");
            let first_turn_end = evs.iter().position(|e| e["type"] == "turn_end").expect("turn_end 1");
            assert!(
                u1 < first_turn_end && first_turn_end < first_idle && first_idle < u2,
                "iter {iter}: Turn 1 terminal events must precede Turn 2 user event: {evs:?}"
            );
            let second_turn_end = evs.iter().rposition(|e| e["type"] == "turn_end").expect("turn_end 2");
            let second_idle = evs.iter().rposition(|e| e["type"] == "idle").expect("idle 2");
            assert!(
                u2 < second_turn_end && second_turn_end < second_idle,
                "iter {iter}: Turn 2 must complete after its user event: {evs:?}"
            );
        }
        ctl.shutdown();
    }
}
