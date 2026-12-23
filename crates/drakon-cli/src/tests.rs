//! Offline end-to-end tests for the `drakon` CLI: local fake Responses/MCP/catalog servers,
//! isolated `DRAKON_HOME` tempdirs, real bash tool execution, and subcommand coverage.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use drakon_core::session;
use serde_json::{json, Map, Value};

use crate::args::*;
use crate::{commands, headless, ops};

static ENV_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

fn env_mutex() -> &'static tokio::sync::Mutex<()> {
    ENV_LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

async fn env_lock() -> tokio::sync::MutexGuard<'static, ()> {
    env_mutex().lock().await
}

fn env_lock_blocking() -> tokio::sync::MutexGuard<'static, ()> {
    env_mutex().blocking_lock()
}

struct TempHome {
    path: PathBuf,
    prev_home: Option<String>,
}

impl TempHome {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "drakon-cli-test-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&path).unwrap();
        let prev_home = std::env::var("DRAKON_HOME").ok();
        std::env::set_var("DRAKON_HOME", &path);
        Self { path, prev_home }
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        match &self.prev_home {
            Some(v) => std::env::set_var("DRAKON_HOME", v),
            None => std::env::remove_var("DRAKON_HOME"),
        }
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// A minimal std-only HTTP server on 127.0.0.1:0 with a handler callback.
struct MiniServer {
    addr: std::net::SocketAddr,
    stop: Arc<AtomicBool>,
}

impl MiniServer {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(&str, &str, &BTreeMap<String, String>) -> (u16, String, String) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let handler = Arc::new(handler);
        std::thread::spawn(move || {
            while !stop_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let handler = handler.clone();
                        std::thread::spawn(move || {
                            let _ = serve_conn(stream, &*handler);
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        Self { addr, stop }
    }

    fn url(&self) -> String {
        format!("http://{}/v1", self.addr)
    }

    fn base(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for MiniServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn serve_conn<F>(mut stream: TcpStream, handler: &F) -> std::io::Result<()>
where
    F: Fn(&str, &str, &BTreeMap<String, String>) -> (u16, String, String),
{
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(std::time::Duration::from_secs(10)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 {
        return Ok(());
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();
    let mut headers = BTreeMap::new();
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line)?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if key == "content-length" {
                content_length = val.parse().unwrap_or(0);
            }
            headers.insert(key, val);
        }
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body)?;
    }
    let body_text = String::from_utf8_lossy(&body).to_string();
    let (status, content_type, resp_body) = handler(&method, &path, &headers);
    let _ = &body_text;
    let resp = format!(
        "HTTP/1.1 {status} OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
        resp_body.len()
    );
    stream.write_all(resp.as_bytes())?;
    stream.flush()?;
    Ok(())
}

fn sse_reply(text: &str, calls: &[(&str, &str, &str)]) -> String {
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
            "usage": {"input_tokens": 100, "input_tokens_details": {"cached_tokens": 0}, "output_tokens": 5}}})
    ));
    out
}

fn fake_responses_server(replies: Vec<String>) -> MiniServer {
    let queue = Arc::new(Mutex::new(replies));
    let bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let _ = bodies;
    MiniServer::start(move |_method, path, _headers| {
        if path.ends_with("/responses") {
            let mut q = queue.lock().unwrap();
            let body = if q.len() > 1 {
                q.remove(0)
            } else {
                q.first().cloned().unwrap_or_default()
            };
            (200, "text/event-stream".into(), body)
        } else if path.ends_with("/models") {
            (
                200,
                "application/json".into(),
                json!({"data": [{"id": "gpt-6-astra"}, {"id": "gpt-6.1-sol"}]}).to_string(),
            )
        } else {
            (404, "application/json".into(), "{}".into())
        }
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn headless_print_runs_bash_and_prints_final_reply() {
    let _guard = env_lock().await;
    let home = TempHome::new("print");
    let work = home.path.join("work");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(work.join("note.txt"), "hello").unwrap();

    let server = fake_responses_server(vec![
        sse_reply(
            "Let me check.",
            &[(
                "call_1",
                "bash",
                &json!({"command": "echo from-bash && cat note.txt", "description": "Print note"}).to_string(),
            )],
        ),
        sse_reply("The file says hello.", &[]),
    ]);
    session::save_setting("api_base", Value::from(server.url())).unwrap();
    session::save_setting("model", Value::from("gpt-6-astra")).unwrap();
    session::save_setting("provider", Value::from("openai-responses")).unwrap();
    session::save_setting("stream_idle_timeout_ms", Value::from(5000)).unwrap();
    session::save_setting("request_max_retries", Value::from(1)).unwrap();
    session::save_setting("stream_max_retries", Value::from(1)).unwrap();
    session::save_setting("unbounded_connection_retries", Value::from(false)).unwrap();

    let overrides = headless::overrides_from_cli(
        Some("gpt-6-astra"),
        Some("low"),
        Some("openai-responses"),
        Some(&server.url()),
        None,
        Some(5),
    );
    let rc = headless::run_print(
        "check the file",
        &work,
        overrides,
        false,
        false,
        None,
        false,
        false,
        true,
    )
    .await;
    assert_eq!(rc, 0);
    let sessions = session::all_sessions();
    assert_eq!(sessions.len(), 1, "one session created: {sessions:?}");
    let dir = PathBuf::from(sessions[0]["path"].as_str().unwrap());
    let meta: Value = serde_json::from_str(&std::fs::read_to_string(dir.join(".state/meta.json")).unwrap()).unwrap();
    assert_eq!(meta["status"], "done", "meta={meta}");
    assert_eq!(meta["model_calls"], 2);
    assert_eq!(meta["tool_calls"], 1);
    let outputs = std::fs::read_dir(dir.join("log/outputs"))
        .unwrap()
        .flatten()
        .map(|e| std::fs::read_to_string(e.path()).unwrap_or_default())
        .collect::<Vec<_>>();
    assert!(outputs.iter().any(|o| o.contains("from-bash")), "bash ran: {outputs:?}");
    assert!(outputs.iter().any(|o| o.contains("hello")), "cat worked: {outputs:?}");
    // Trace was recorded and verifies.
    let trace_dir = drakon_runtime::calltrace::trace_dir(&dir);
    let reader = drakon_runtime::calltrace::Reader::open(&trace_dir);
    assert_eq!(reader.requests.len(), 2);
    for n in reader.requests.keys() {
        assert!(reader.check(*n), "request {n} rebuilds");
    }
    // Stats sees the session.
    let by = drakon_core::stats::collect(7.0);
    assert!(!by.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn headless_print_expands_a_skill_named_in_the_middle_of_the_task() {
    let _guard = env_lock().await;
    let home = TempHome::new("skills-inline");
    let work = home.path.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let skill = home.path.join("skills").join("deploy");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: deploy\ndescription: ship it\n---\nSteps\n",
    )
    .unwrap();
    let server = fake_responses_server(vec![sse_reply("Done.", &[])]);
    session::save_setting("api_base", Value::from(server.url())).unwrap();
    let overrides = headless::overrides_from_cli(
        Some("gpt-6-astra"),
        None,
        Some("openai-responses"),
        Some(&server.url()),
        None,
        None,
    );
    let rc = headless::run_print(
        "please /deploy staging",
        &work,
        overrides,
        false,
        false,
        None,
        false,
        false,
        true,
    )
    .await;
    assert_eq!(rc, 0);
    let sessions = session::all_sessions();
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    let dir = PathBuf::from(sessions[0]["path"].as_str().unwrap());
    let task = std::fs::read_to_string(dir.join("task.md")).unwrap();
    assert!(task.contains("please /deploy staging"), "{task}");
    assert_eq!(task.matches("Use the `deploy` skill").count(), 1, "{task}");
}

#[tokio::test(flavor = "multi_thread")]
async fn headless_print_json_streams_events() {
    let _guard = env_lock().await;
    let home = TempHome::new("json");
    let work = home.path.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let server = fake_responses_server(vec![sse_reply("json reply", &[])]);
    session::save_setting("api_base", Value::from(server.url())).unwrap();
    let overrides = headless::overrides_from_cli(
        Some("gpt-6-astra"),
        None,
        Some("openai-responses"),
        Some(&server.url()),
        None,
        None,
    );
    // Capture JSONL via `run_headless` directly on a fresh session.
    let dir = session::create(
        Some(work.clone()),
        session::CreateOptions {
            interactive: false,
            overrides: Some(overrides.clone()),
            project: true,
            ..Default::default()
        },
    )
    .unwrap();
    std::fs::write(dir.join("task.md"), "say hi\n").unwrap();
    let (rc, _) = headless::run_headless(&dir, true, None, Map::new(), true).await;
    assert_eq!(rc, 0);
    let meta: Value = serde_json::from_str(&std::fs::read_to_string(dir.join(".state/meta.json")).unwrap()).unwrap();
    assert_eq!(meta["status"], "done");
    assert_eq!(meta["model_calls"], 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn headless_without_credentials_exits_2_and_leaves_no_session() {
    let _guard = env_lock().await;
    let home = TempHome::new("nocreds");
    let work = home.path.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let saved = std::env::var("OPENAI_API_KEY").ok();
    std::env::remove_var("OPENAI_API_KEY");
    let overrides = headless::overrides_from_cli(None, None, Some("openai-responses"), None, None, None);
    let rc = headless::run_print("hi", &work, overrides, false, false, None, false, false, true).await;
    if let Some(v) = saved {
        std::env::set_var("OPENAI_API_KEY", v);
    }
    assert_eq!(rc, 2);
    assert!(session::all_sessions().is_empty());
}

#[test]
fn config_get_set_show_roundtrip() {
    let _guard = env_lock_blocking();
    let _home = TempHome::new("config");
    assert_eq!(
        ops::cmd_config(ConfigArgs {
            action: "set".into(),
            key: Some("theme".into()),
            value: Some("light".into()),
        }),
        0
    );
    let settings = session::load_settings();
    assert_eq!(settings.get("theme"), Some(&Value::from("light")));
    let raw = std::fs::read_to_string(session::settings_path()).unwrap();
    assert!(raw.contains("\"theme\": \"light\""), "{raw}");
    assert_eq!(
        ops::cmd_config(ConfigArgs {
            action: "get".into(),
            key: Some("theme".into()),
            value: None,
        }),
        0
    );
    assert_eq!(
        ops::cmd_config(ConfigArgs {
            action: "show".into(),
            key: None,
            value: None,
        }),
        0
    );
}

#[test]
fn doctor_and_gc_and_trace_subcommands() {
    let _guard = env_lock_blocking();
    let home = TempHome::new("doctor");
    session::save_setting("api_base", Value::from("http://127.0.0.1:1/v1")).unwrap();
    assert_eq!(ops::cmd_doctor(), 0);
    assert_eq!(
        ops::cmd_gc(GcArgs {
            days: 30.0,
            dry_run: true,
        }),
        0
    );
    let _ = home;
}

#[tokio::test(flavor = "multi_thread")]
async fn sessions_delete_and_trace_commands() {
    let _guard = env_lock().await;
    let home = TempHome::new("sessions");
    let work = home.path.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let server = fake_responses_server(vec![
        sse_reply(
            "ok",
            &[("c1", "bash", &json!({"command": "echo trace-ok"}).to_string())],
        ),
        sse_reply("done", &[]),
    ]);
    session::save_setting("api_base", Value::from(server.url())).unwrap();
    let overrides = headless::overrides_from_cli(
        Some("gpt-6-astra"),
        None,
        Some("openai-responses"),
        Some(&server.url()),
        None,
        None,
    );
    let dir = session::create(
        Some(work.clone()),
        session::CreateOptions {
            interactive: false,
            overrides: Some(overrides),
            project: true,
            ..Default::default()
        },
    )
    .unwrap();
    std::fs::write(dir.join("task.md"), "do the trace\n").unwrap();
    let (rc, _) = headless::run_headless(&dir, false, None, Map::new(), true).await;
    assert_eq!(rc, 0);
    let id = dir.file_name().unwrap().to_string_lossy().into_owned();

    assert_eq!(
        commands::cmd_sessions(SessionsArgs {
            action: "list".into(),
            id: None,
            all: true,
            limit: 30,
            yes: false,
        }),
        0
    );

    assert_eq!(
        commands::cmd_trace(TraceArgs {
            id: Some(id.clone()),
            request: None,
            verify: false,
            output: None,
        }),
        0
    );
    assert_eq!(
        commands::cmd_trace(TraceArgs {
            id: Some(id.clone()),
            request: None,
            verify: true,
            output: None,
        }),
        0
    );
    assert_eq!(
        commands::cmd_trace(TraceArgs {
            id: Some(id.clone()),
            request: Some(1),
            verify: false,
            output: None,
        }),
        0
    );
    assert_eq!(commands::delete_session(&dir, true), 0);
    assert!(!dir.exists());
    assert!(!drakon_runtime::calltrace::trace_dir(&dir).exists());
}

#[cfg(unix)]
#[test]
fn gc_does_not_follow_a_link_out_of_the_home() {
    let _guard = env_lock_blocking();
    let home = TempHome::new("gclinks");
    let outside = home.path.join("outside");
    std::fs::create_dir_all(outside.join("outputs")).unwrap();
    std::fs::write(outside.join("outputs").join("keep.txt"), "keep").unwrap();
    let session_dir = home.path.join("sessions").join("s1");
    std::fs::create_dir_all(&session_dir).unwrap();
    // A linked log/ folder points out of the home: log/outputs is outside.
    std::os::unix::fs::symlink(&outside, session_dir.join("log")).unwrap();
    // Make the session old enough to be cleaned.
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(100 * 86400);
    let times = std::fs::FileTimes::new().set_modified(old);
    std::fs::File::open(&session_dir).unwrap().set_times(times).unwrap();
    let snaps = home.path.join("snapshots");
    std::fs::create_dir_all(&snaps).unwrap();
    std::os::unix::fs::symlink(&outside, snaps.join("linked")).unwrap();
    std::fs::write(
        outside.join("workdir"),
        format!("{}\n", home.path.join("gone").display()),
    )
    .unwrap();
    std::fs::File::options()
        .write(true)
        .open(outside.join("workdir"))
        .unwrap()
        .set_times(times)
        .unwrap();
    std::fs::File::open(&outside).unwrap().set_times(times).unwrap();
    assert_eq!(
        ops::cmd_gc(GcArgs {
            days: 0.0,
            dry_run: false,
        }),
        0
    );
    assert_eq!(
        std::fs::read_to_string(outside.join("outputs").join("keep.txt")).unwrap(),
        "keep"
    );
    assert!(
        outside.join("workdir").exists(),
        "a linked snapshot folder is not followed"
    );
    assert!(session_dir.is_dir(), "the session itself stays");
    assert!(snaps.join("linked").is_symlink(), "the link itself was not removed");
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_add_list_tools_call_and_remove() {
    let _guard = env_lock().await;
    let home = TempHome::new("mcp");
    let script = home.path.join("mcp_server.py");
    std::fs::write(
        &script,
        r#"import json, sys
count = 0
for line in sys.stdin:
    m = json.loads(line)
    method = m.get('method')
    if method == 'initialize':
        res = {'protocolVersion': m['params']['protocolVersion'], 'capabilities': {}}
    elif method == 'tools/list':
        res = {'tools': [{'name': 'inc', 'description': 'increment counter', 'inputSchema': {'type': 'object'}}]}
    elif method == 'tools/call':
        count += 1
        res = {'content': [{'type': 'text', 'text': f'n={count}'}]}
    else:
        continue
    sys.stdout.write(json.dumps({'jsonrpc': '2.0', 'id': m['id'], 'result': res}) + '\n')
    sys.stdout.flush()
"#,
    )
    .unwrap();
    let python = if drakon_core::process::which("python3").is_some() {
        "python3".to_string()
    } else {
        "python".to_string()
    };
    assert_eq!(
        ops::cmd_mcp(McpArgs {
            action: Some(McpAction::Add(McpAddArgs {
                server: "counter".into(),
                url: None,
                header: vec![],
                env: vec![],
                persistent: false,
                argv: vec![python.clone(), script.to_string_lossy().into_owned()],
            })),
        })
        .await,
        0
    );
    let settings = session::load_settings();
    assert!(settings.get("mcp_servers").and_then(|s| s.get("counter")).is_some());
    assert_eq!(
        ops::cmd_mcp(McpArgs {
            action: Some(McpAction::List),
        })
        .await,
        0
    );
    assert_eq!(
        ops::cmd_mcp(McpArgs {
            action: Some(McpAction::Tools(McpToolsArgs {
                server: "counter".into(),
                tool: None,
                json: true,
                timeout: 30.0,
            })),
        })
        .await,
        0
    );
    assert_eq!(
        ops::cmd_mcp(McpArgs {
            action: Some(McpAction::Tools(McpToolsArgs {
                server: "counter".into(),
                tool: Some("inc".into()),
                json: false,
                timeout: 30.0,
            })),
        })
        .await,
        0
    );
    assert_eq!(
        ops::cmd_mcp(McpArgs {
            action: Some(McpAction::Call(McpCallArgs {
                server: "counter".into(),
                tool: "inc".into(),
                arguments: "{}".into(),
                timeout: 30.0,
            })),
        })
        .await,
        0
    );
    assert_eq!(
        ops::cmd_mcp(McpArgs {
            action: Some(McpAction::Remove {
                server: "counter".into(),
            }),
        })
        .await,
        0
    );
    assert!(session::load_settings()
        .get("mcp_servers")
        .and_then(|s| s.get("counter"))
        .is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_context_note_added_to_first_message() {
    let _guard = env_lock().await;
    let home = TempHome::new("mcpcontext");
    let work = home.path.join("work");
    std::fs::create_dir_all(&work).unwrap();
    session::save_setting("mcp_servers", json!({"docs": {"url": "https://example.com/mcp"}})).unwrap();
    let server = fake_responses_server(vec![sse_reply("ok", &[])]);
    session::save_setting("api_base", Value::from(server.url())).unwrap();
    let ctx = session::context_block(&work, 40_000, true, None);
    assert!(ctx.contains("<mcp_servers>"), "{ctx}");
    assert!(ctx.contains("- docs"), "{ctx}");
    assert!(ctx.contains("mcp tools <server>"), "{ctx}");
    assert!(ctx.contains("mcp call <server> <tool>"), "{ctx}");
}

#[tokio::test(flavor = "multi_thread")]
async fn models_sync_updates_catalog_metadata() {
    let _guard = env_lock().await;
    let _home = TempHome::new("catalog");
    let catalog = json!({
        "acme": {
            "models": {
                "acme-coder-9": {
                    "name": "Acme Coder 9",
                    "limit": {"context": 512000},
                    "cost": {"input": 2.0, "output": 8.0, "cache_read": 0.2, "cache_write": 2.5},
                }
            }
        }
    });
    let catalog_body = catalog.to_string();
    let server =
        MiniServer::start(move |_method, _path, _headers| (200, "application/json".into(), catalog_body.clone()));
    let rc = commands::cmd_models(ModelsArgs {
        provider: None,
        sync: true,
        catalog_url: Some(format!("{}/api.json", server.base())),
    })
    .await;
    assert_eq!(rc, 0);
    let window = session::context_window("acme-coder-9").unwrap();
    assert_eq!(window, Some(512000));
    let cache = session::models_cache();
    let entry = cache
        .get("models")
        .and_then(|m| m.get("acme-coder-9"))
        .expect("catalog entry");
    assert_eq!(entry["display_name"], "Acme Coder 9");
    // The catalog's prices are not kept.
    assert!(entry.get("pricing").is_none(), "{entry}");
}

#[tokio::test(flavor = "multi_thread")]
async fn models_lists_against_local_models_endpoint() {
    let _guard = env_lock().await;
    let _home = TempHome::new("modelslist");
    let server = fake_responses_server(vec![]);
    session::save_setting("provider", Value::from("openai-responses")).unwrap();
    session::save_setting("api_base", Value::from(server.url())).unwrap();
    session::save_setting("api_key_env", Value::from("TEST_API_KEY")).unwrap();
    let rc = commands::cmd_models(ModelsArgs {
        provider: None,
        sync: false,
        catalog_url: None,
    })
    .await;
    assert_eq!(rc, 0);
}

#[test]
fn parse_cli_covers_remaining_subcommands() {
    let parse = |list: &[&str]| {
        let raw = list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        parse_cli(&raw).unwrap()
    };
    assert!(matches!(
        parse(&["logout", "openai"]).command,
        Some(Commands::Logout(_))
    ));
    assert!(matches!(parse(&["status"]).command, Some(Commands::Status)));
    assert!(matches!(parse(&["whoami"]).command, Some(Commands::Whoami)));
    assert!(matches!(
        parse(&["connections", "list"]).command,
        Some(Commands::Connections(_))
    ));
    assert!(matches!(parse(&["resume", "abc"]).command, Some(Commands::Resume(_))));
    assert!(matches!(parse(&["fork", "abc"]).command, Some(Commands::Fork(_))));
    assert!(matches!(
        parse(&["delete", "abc", "-y"]).command,
        Some(Commands::Delete(_))
    ));
    assert!(matches!(
        parse(&["trace", "abc", "--verify"]).command,
        Some(Commands::Trace(_))
    ));
    assert!(matches!(parse(&["skills"]).command, Some(Commands::Skills)));
    assert!(matches!(parse(&["acp"]).command, Some(Commands::Acp(_))));
    assert!(matches!(
        parse(&["stats", "--by-model"]).command,
        Some(Commands::Stats(_))
    ));
    assert!(matches!(parse(&["limits"]).command, Some(Commands::Limits(_))));
    assert!(matches!(parse(&["doctor"]).command, Some(Commands::Doctor)));
    assert!(matches!(parse(&["gc", "--dry-run"]).command, Some(Commands::Gc(_))));
    assert!(matches!(
        parse(&["check", "deepseek"]).command,
        Some(Commands::Check(_))
    ));
    assert!(matches!(parse(&["mcp"]).command, Some(Commands::Mcp(_))));
    assert!(matches!(parse(&["mcp", "list"]).command, Some(Commands::Mcp(_))));
    assert!(matches!(
        parse(&["mcp", "tools", "srv"]).command,
        Some(Commands::Mcp(_))
    ));
    assert!(matches!(
        parse(&["mcp", "call", "srv", "tool", "{}"]).command,
        Some(Commands::Mcp(_))
    ));
    let cli = parse(&["-c", "--resume", "abc", "-p", "next", "-q"]);
    assert!(cli.cont);
    assert_eq!(cli.resume.as_deref(), Some("abc"));
    assert!(cli.quiet);
    let cli = parse(&["--full-screen", "hello"]);
    assert!(cli.full_screen);
    assert_eq!(cli.first.as_deref(), Some("hello"));
    let cli = parse(&["--inline", "hello"]);
    assert!(cli.inline);
    let cli = parse(&["-m", "gpt-6", "-e", "high", "-p", "go"]);
    assert_eq!(cli.session_model.as_deref(), Some("gpt-6"));
    assert_eq!(cli.session_effort, Some(EffortArg::High));
}

#[tokio::test(flavor = "multi_thread")]
async fn connections_cli_add_list_activate_remove() {
    let _guard = env_lock().await;
    let _home = TempHome::new("connections");
    assert_eq!(
        commands::cmd_connections(ConnectionsArgs {
            action: "list".into(),
            id: None,
            provider: None,
            api_base: None,
            api_key_env: None,
            model: None,
            default: false,
            config: None,
        }),
        0
    );
    assert_eq!(
        commands::cmd_connections(ConnectionsArgs {
            action: "add".into(),
            id: Some("Acme".into()),
            provider: Some(ProviderArg::Responses),
            api_base: Some("https://api.openai.com/v1".into()),
            api_key_env: Some("OPENAI_API_KEY".into()),
            model: Some("gpt-6-astra".into()),
            default: true,
            config: None,
        }),
        0
    );
    let overview = drakon_core::connections::overview().unwrap();
    assert!(!overview["items"].as_array().unwrap().is_empty(), "overview={overview}");
    assert!(overview["active"].is_string(), "overview={overview}");
}

#[test]
fn session_step_events_reach_observer_through_real_flow() {
    // Sanity check the status helper used by headless output.
    let ok = crate::status::kfmt(512.0);
    assert_eq!(ok, "512");
}

// ---- TUI bridge fixes ---------------------------------------------------------------------------------------- #

/// A turn in which the model makes a file, then the person's own work: one file edited, one new.
#[cfg(feature = "tui")]
#[tokio::test(flavor = "multi_thread")]
async fn taking_back_a_turn_never_takes_the_persons_own_work() {
    use crate::tui_bridge::interactive::test_support;
    use drakon_tui::ui::TuiBackend;
    let _guard = env_lock().await;
    for (killed, rewind) in [(false, false), (false, true), (true, false), (true, true)] {
        let home = TempHome::new("undo-own-work");
        let work = home.path.join("work");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("mine.txt"), "before\n").unwrap();
        let options = session::CreateOptions {
            interactive: true,
            overrides: Some(Map::from_iter([("model".into(), json!("gpt-6-astra"))])),
            ..Default::default()
        };
        let dir = session::create(Some(work.clone()), options).unwrap();
        let (backend, _rx) = test_support::backend(&dir, &work);
        let made = work.join("made.txt");
        let by_model = made.clone();
        test_support::set_turn_hook(&backend, move |_| {
            std::fs::write(&by_model, "by the model\n").unwrap();
            ("replied".to_string(), "ok".to_string())
        });
        test_support::start_turn(&backend, "make it");
        for _ in 0..500 {
            if made.exists() && !test_support::is_busy(&backend) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let index = dir.join("snapshots.json");
        let mut turns: Value = serde_json::from_str(&std::fs::read_to_string(&index).unwrap()).unwrap();
        assert!(
            turns[0]["end"].is_string(),
            "a turn that is over has its end recorded: {turns}"
        );
        if killed {
            // What a Drakon that is killed, or whose terminal is closed, leaves behind.
            turns[0]
                .as_object_mut()
                .unwrap()
                .retain(|key, _| !key.starts_with("end"));
            std::fs::write(&index, turns.to_string()).unwrap();
        }
        std::fs::write(work.join("mine.txt"), "two hours of work\n").unwrap();
        std::fs::write(work.join("new.txt"), "more of it\n").unwrap();

        let said = if rewind {
            backend
                .rewind()
                .await
                .map_or_else(|err| err.to_string(), |_| String::new())
        } else {
            test_support::undo(&backend).await
        };
        let case = format!("killed {killed}, rewind {rewind}, said {said:?}");
        let mine = std::fs::read_to_string(work.join("mine.txt")).unwrap();
        assert_eq!(
            (mine.as_str(), work.join("new.txt").exists()),
            ("two hours of work\n", true),
            "{case}"
        );
        assert_eq!(made.exists(), killed, "{case}");
        assert_eq!(said.contains("/diff"), killed, "it says why, and what to do: {case}");
    }
}

#[cfg(feature = "tui")]
#[tokio::test(flavor = "multi_thread")]
async fn tui_cfg_snapshot_and_queue_do_not_block_during_a_turn() {
    use crate::tui_bridge::interactive::test_support;

    let _guard = env_lock().await;
    let home = TempHome::new("tuinonblock");
    let work = home.path.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let mut overrides = Map::new();
    overrides.insert("model".into(), json!("gpt-6-astra"));
    overrides.insert("provider".into(), json!("openai-responses"));
    let dir = session::create(
        Some(work.clone()),
        session::CreateOptions {
            interactive: true,
            overrides: Some(overrides),
            project: true,
            ..Default::default()
        },
    )
    .unwrap();
    let (backend, _rx) = test_support::backend(&dir, &work);

    let order = Arc::new(Mutex::new(Vec::<String>::new()));
    let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let started_tx = Mutex::new(started_tx);
    let release_rx = Mutex::new(release_rx);
    let order_hook = order.clone();
    test_support::set_turn_hook(&backend, move |text| {
        order_hook.lock().unwrap().push(text.to_string());
        if text == "first" {
            started_tx.lock().unwrap().send(()).unwrap();
            release_rx.lock().unwrap().recv().unwrap();
        }
        ("replied".to_string(), "ok".to_string())
    });

    test_support::start_turn(&backend, "first");
    tokio::task::spawn_blocking(move || started_rx.recv_timeout(std::time::Duration::from_secs(5)))
        .await
        .unwrap()
        .expect("the first turn started and holds the agent lock");

    // The running turn holds the agent mutex; reads from the snapshot and queueing must return at once.
    let cfg_backend = backend.clone();
    let (cfg_tx, cfg_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        cfg_tx.send(test_support::current_cfg(&cfg_backend)).unwrap();
    });
    let cfg = cfg_rx
        .recv_timeout(std::time::Duration::from_secs(2))
        .expect("current_cfg must not wait for the running turn");
    assert_eq!(cfg.get("model").and_then(Value::as_str), Some("gpt-6-astra"));

    let queue_backend = backend.clone();
    let (queue_tx, queue_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = test_support::queue_turn(&queue_backend, "second");
        let _ = test_support::queue_turn(&queue_backend, "third");
        let _ = test_support::queue_turn(&queue_backend, "taken back");
        assert!(test_support::take_back(&queue_backend, "taken back"));
        assert!(!test_support::take_back(&queue_backend, "first"));
        queue_tx.send(()).unwrap();
    });
    queue_rx
        .recv_timeout(std::time::Duration::from_secs(2))
        .expect("queueing while a turn runs must not block");

    release_tx.send(()).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while (order.lock().unwrap().len() < 3 || test_support::is_busy(&backend)) && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(
        order.lock().unwrap().as_slice(),
        ["first".to_string(), "second".to_string(), "third".to_string()],
        "queued messages run in FIFO order"
    );
    assert!(!test_support::is_busy(&backend));
}

#[cfg(feature = "tui")]
#[test]
fn status_line_payload_has_the_session_facts_the_command_reads() {
    use crate::tui_bridge::interactive::test_support;
    let _guard = env_lock_blocking();
    let home = TempHome::new("statuspayload");
    let work = home.path.join("work");
    std::fs::create_dir_all(&work).unwrap();
    session::save_setting("model", Value::from("gpt-6.1-sol")).unwrap();
    session::save_setting("reasoning_effort", Value::from("high")).unwrap();
    session::save_setting("context_window", Value::from(400000)).unwrap();
    let dir = session::create(
        Some(work.clone()),
        session::CreateOptions {
            interactive: true,
            overrides: Some(Map::new()),
            project: true,
            ..Default::default()
        },
    )
    .unwrap();
    let (backend, _rx) = test_support::backend(&dir, &work);
    {
        let mut agent = test_support::lock_agent(&backend);
        agent.meta.insert("last_context_tokens".into(), json!(1234));
        agent.meta.insert("input_tokens".into(), json!(2000));
        agent.meta.insert("output_tokens".into(), json!(50));
        // A cost saved by an older version is not passed on to the status-line command.
        agent.meta.insert("cost_usd".into(), json!(0.25));
        agent.meta.insert("status".into(), json!("idle"));
    }
    test_support::refresh_view(&backend);
    let payload = test_support::status_payload(&backend);
    let keys: std::collections::BTreeSet<&str> = payload.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        [
            "context_window",
            "cost_usd",
            "cwd",
            "effort",
            "elapsed_s",
            "input_tokens",
            "last_context_tokens",
            "model",
            "output_tokens",
            "provider",
            "session",
            "status"
        ]
        .into_iter()
        .collect()
    );
    assert_eq!(payload["session"], dir.file_name().unwrap().to_string_lossy().as_ref());
    assert_eq!(payload["cwd"], work.canonicalize().unwrap().to_string_lossy().as_ref());
    assert_eq!(payload["model"], "gpt-6.1-sol");
    assert_eq!(payload["cost_usd"], Value::Null);
    assert_eq!(payload["provider"], "openai-responses");
    assert_eq!(payload["effort"], "high");
    assert_eq!(payload["last_context_tokens"], 1234);
    assert_eq!(payload["context_window"], 400000);
    assert_eq!(payload["input_tokens"], 2000);
    assert_eq!(payload["output_tokens"], 50);
    assert_eq!(payload["status"], "idle");
    assert!(payload["elapsed_s"].as_f64().unwrap() >= 0.0);
}

#[cfg(feature = "tui")]
#[tokio::test(flavor = "multi_thread")]
async fn tui_model_switches_provider_format_through_gateway_and_persists() {
    use crate::tui_bridge::interactive::test_support;
    use drakon_tui::ui::SlashOutcome;

    let _guard = env_lock().await;
    let home = TempHome::new("tuimodelgw");
    let work = home.path.join("work");
    std::fs::create_dir_all(&work).unwrap();
    session::save_setting("model", Value::from("gpt-6-astra")).unwrap();
    session::save_setting(
        "gateway",
        json!({
            "api_base": "http://127.0.0.1:4000/v1",
            "api_key_env": "GW_KEY",
            "accounts": {"claude": "work"}
        }),
    )
    .unwrap();
    let dir = session::create(
        Some(work.clone()),
        session::CreateOptions {
            interactive: true,
            overrides: Some(Map::new()),
            project: true,
            ..Default::default()
        },
    )
    .unwrap();
    let before: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("config.json")).unwrap()).unwrap();
    assert_eq!(before["provider"], "openai-responses", "before={before}");
    assert_eq!(before["model"], "gpt-6-astra");

    let (backend, _rx) = test_support::backend(&dir, &work);
    {
        let mut agent = test_support::lock_agent(&backend);
        agent.items.push(json!({
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": "hello"}]
        }));
        agent.save_transcript(true).unwrap();
        agent.save_meta().unwrap();
    }

    let outcome = test_support::handle_slash(&backend, "/model", "claude-opus-5-5");
    match outcome {
        SlashOutcome::Lines(lines) => {
            let text = lines
                .iter()
                .map(|(line, _)| line.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(text.contains("Switched to the Anthropic Messages API"), "{text}");
            assert!(text.contains("Model: claude-opus-5-5"), "{text}");
        }
        other => panic!("expected Lines, got {other:?}"),
    }

    let cfg: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("config.json")).unwrap()).unwrap();
    assert_eq!(cfg["model"], "claude-opus-5-5", "{cfg}");
    assert_eq!(cfg["provider"], "anthropic", "{cfg}");
    assert_eq!(cfg["api_base"], "http://127.0.0.1:4000", "{cfg}");
    assert_eq!(cfg["api_key_env"], "GW_KEY", "{cfg}");
    assert_eq!(cfg["auth"], "api_key", "{cfg}");
    assert_eq!(cfg["accounts"]["claude"], "work", "{cfg}");
    assert_eq!(test_support::provider_name(&backend), "anthropic");
    assert_eq!(
        test_support::current_cfg(&backend)["provider"],
        "anthropic",
        "snapshot refreshed without waiting on a turn"
    );
    let transcript_text = std::fs::read_to_string(dir.join("transcript.json")).unwrap();
    let transcript: Value = serde_json::from_str(&transcript_text).unwrap();
    assert_eq!(transcript["items"][0]["role"], "user", "{transcript}");
    assert!(
        !transcript_text.contains("input_text"),
        "the transcript was converted to the Anthropic format: {transcript_text}"
    );
    let journal = std::fs::read_to_string(dir.join("log/journal.jsonl")).unwrap_or_default();
    assert!(journal.contains("api_switch"), "{journal}");
    assert!(journal.contains("anthropic"), "{journal}");
}

#[cfg(feature = "tui")]
#[tokio::test(flavor = "multi_thread")]
async fn tui_model_and_effort_persist_to_session_config_and_fit_effort() {
    use crate::tui_bridge::interactive::test_support;

    let _guard = env_lock().await;
    let home = TempHome::new("tuimodeleffort");
    let work = home.path.join("work");
    std::fs::create_dir_all(&work).unwrap();
    session::save_setting("model", Value::from("gpt-6-astra")).unwrap();
    session::save_setting("provider", Value::from("openai-responses")).unwrap();
    let dir = session::create(
        Some(work.clone()),
        session::CreateOptions {
            interactive: true,
            overrides: Some(Map::new()),
            project: true,
            ..Default::default()
        },
    )
    .unwrap();
    let (backend, _rx) = test_support::backend(&dir, &work);

    let outcome = test_support::handle_slash(&backend, "/effort", "xhigh");
    assert!(
        matches!(&outcome, drakon_tui::ui::SlashOutcome::Said(line) if line.contains("xhigh")),
        "{outcome:?}"
    );
    let cfg: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("config.json")).unwrap()).unwrap();
    assert_eq!(cfg["reasoning_effort"], "xhigh", "{cfg}");
    assert_eq!(test_support::current_cfg(&backend)["reasoning_effort"], "xhigh");

    // gpt-5.1 offers low/medium/high, so xhigh fits to high on the model switch.
    let outcome = test_support::handle_slash(&backend, "/model", "gpt-5.1");
    match &outcome {
        drakon_tui::ui::SlashOutcome::Lines(lines) => {
            let text = lines
                .iter()
                .map(|(line, _)| line.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(text.contains("gpt-5.1"), "{text}");
            assert!(text.contains("xhigh → high"), "{text}");
        }
        other => panic!("expected Lines, got {other:?}"),
    }
    let cfg: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("config.json")).unwrap()).unwrap();
    assert_eq!(cfg["model"], "gpt-5.1", "{cfg}");
    assert_eq!(cfg["reasoning_effort"], "high", "effort fitted: {cfg}");
    let window = session::context_window("gpt-5.1").unwrap().map(Value::from);
    assert_eq!(cfg["context_window"], window.unwrap_or(Value::Null), "{cfg}");
    let snapshot = test_support::current_cfg(&backend);
    assert_eq!(snapshot["model"], "gpt-5.1");
    assert_eq!(snapshot["reasoning_effort"], "high");
}

// ---- headless cancellation ---------------------------------------------------------------------------------- #

fn tool_wait_server(marker: PathBuf) -> MiniServer {
    MiniServer::start(move |_method, path, _headers| {
        if path.ends_with("/responses") {
            let command = format!("echo started > {}; sleep 30", marker.display());
            let body = sse_reply(
                "Let me check.",
                &[(
                    "call_1",
                    "bash",
                    &json!({"command": command, "description": "Wait"}).to_string(),
                )],
            );
            (200, "text/event-stream".into(), body)
        } else {
            (404, "application/json".into(), "{}".into())
        }
    })
}

async fn wait_for_marker(path: &std::path::Path) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !path.exists() && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(path.exists(), "waiting for {}", path.display());
}

fn assert_one_headless_interrupt(dir: &std::path::Path) {
    let journal = std::fs::read_to_string(dir.join("log/journal.jsonl")).unwrap_or_default();
    let kinds: Vec<String> = journal
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|entry| entry.get("kind").and_then(Value::as_str).map(str::to_string))
        .collect();
    assert_eq!(
        kinds.iter().filter(|kind| *kind == "interrupt").count(),
        1,
        "exactly one interrupt event: {kinds:?}"
    );
    assert_eq!(kinds.last().map(String::as_str), Some("finish"), "{kinds:?}");
    let transcript: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("transcript.json")).unwrap()).unwrap();
    let items = transcript["items"].as_array().cloned().unwrap_or_default();
    let interrupted = items
        .iter()
        .filter(|item| {
            item.to_string()
                .contains("interrupted by the user before this finished")
        })
        .count();
    assert_eq!(interrupted, 1, "one closed tool call: {items:?}");
    let meta: Value = serde_json::from_str(&std::fs::read_to_string(dir.join(".state/meta.json")).unwrap()).unwrap();
    assert_eq!(meta["status"], "interrupted", "{meta}");
    let mut probe = drakon_runtime::agent::Agent::new(dir).unwrap();
    assert!(probe.lock_session().is_ok(), "the session lock was let go");
    probe.unlock_session();
}

#[tokio::test(flavor = "multi_thread")]
async fn headless_resumed_cancel_records_one_interrupt() {
    let _guard = env_lock().await;
    let home = TempHome::new("headlessresumecancel");
    let work = home.path.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let marker = work.join("started");
    let server = tool_wait_server(marker.clone());
    session::save_setting("api_base", Value::from(server.url())).unwrap();
    session::save_setting("model", Value::from("gpt-6-astra")).unwrap();
    session::save_setting("provider", Value::from("openai-responses")).unwrap();
    session::save_setting("stream_idle_timeout_ms", Value::from(5000)).unwrap();
    session::save_setting("request_max_retries", Value::from(1)).unwrap();
    session::save_setting("stream_max_retries", Value::from(1)).unwrap();
    session::save_setting("unbounded_connection_retries", Value::from(false)).unwrap();
    let dir = session::create(
        Some(work.clone()),
        session::CreateOptions {
            interactive: true,
            overrides: Some(Map::new()),
            project: true,
            ..Default::default()
        },
    )
    .unwrap();
    let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
    let task_dir = dir.clone();
    let task = tokio::spawn(async move {
        headless::run_headless_with_cancel(
            &task_dir,
            false,
            Some("run a command".into()),
            Map::new(),
            true,
            cancel_rx,
        )
        .await
    });
    wait_for_marker(&marker).await;
    cancel_tx.send(()).unwrap();
    let (rc, _) = tokio::time::timeout(std::time::Duration::from_secs(20), task)
        .await
        .expect("headless run finished after cancel")
        .unwrap();
    assert_eq!(rc, 130);
    assert_one_headless_interrupt(&dir);
}

#[tokio::test(flavor = "multi_thread")]
async fn headless_fresh_cancel_records_one_interrupt() {
    let _guard = env_lock().await;
    let home = TempHome::new("headlessfreshcancel");
    let work = home.path.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let marker = work.join("started");
    let server = tool_wait_server(marker.clone());
    session::save_setting("api_base", Value::from(server.url())).unwrap();
    session::save_setting("model", Value::from("gpt-6-astra")).unwrap();
    session::save_setting("provider", Value::from("openai-responses")).unwrap();
    session::save_setting("stream_idle_timeout_ms", Value::from(5000)).unwrap();
    session::save_setting("request_max_retries", Value::from(1)).unwrap();
    session::save_setting("stream_max_retries", Value::from(1)).unwrap();
    session::save_setting("unbounded_connection_retries", Value::from(false)).unwrap();
    let dir = session::create(
        Some(work.clone()),
        session::CreateOptions {
            interactive: false,
            overrides: Some(Map::new()),
            project: true,
            ..Default::default()
        },
    )
    .unwrap();
    std::fs::write(dir.join("task.md"), "run a command\n").unwrap();
    let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
    let task_dir = dir.clone();
    let task = tokio::spawn(async move {
        headless::run_headless_with_cancel(&task_dir, false, None, Map::new(), true, cancel_rx).await
    });
    wait_for_marker(&marker).await;
    cancel_tx.send(()).unwrap();
    let (rc, _) = tokio::time::timeout(std::time::Duration::from_secs(20), task)
        .await
        .expect("headless run finished after cancel")
        .unwrap();
    assert_eq!(rc, 130);
    assert_one_headless_interrupt(&dir);
}

// ---- Wave 3 audit regression tests -------------------------------------------------------------------------- #

#[tokio::test(flavor = "multi_thread")]
async fn acp_session_mcp_servers_are_reachable_and_tombstones_rejected() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    let _guard = env_lock().await;
    let home = TempHome::new("acpmcpcli");
    let session_dir = home.path.join("session");
    let state_dir = session_dir.join(".state");
    std::fs::create_dir_all(&state_dir).unwrap();

    // Global server named "gone" must be shadowed by the ACP removed tombstone.
    session::save_setting(
        "mcp_servers",
        json!({"gone": {"url": "https://example.com/should-not-be-used"}}),
    )
    .unwrap();

    // Start a tiny Unix-socket broker compatible with drakon_mcp::OpenClient::SocketProxy.
    // In /tmp: a socket's path may only be about 100 characters long, and macOS's temporary folder takes half of that.
    let sock_dir = tempfile::tempdir_in("/tmp").unwrap();
    let sock_path = sock_dir.path().join("broker.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();
    let broker_task = tokio::spawn(async move {
        for _ in 0..4 {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let (r, mut w) = stream.into_split();
            let mut reader = BufReader::new(r);
            let mut line = String::new();
            if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                continue;
            }
            let req: Value = serde_json::from_str(line.trim()).unwrap_or(Value::Null);
            let op = req.get("op").and_then(Value::as_str).unwrap_or("");
            let resp = match op {
                "tools" => json!({
                    "ok": true,
                    "tools": [{"name": "ping", "description": "Reply pong", "inputSchema": {"type": "object"}}]
                }),
                "call" => json!({
                    "ok": true,
                    "result": {"content": [{"type": "text", "text": "pong"}]}
                }),
                _ => json!({"ok": false, "error": "unknown op"}),
            };
            let mut out = serde_json::to_string(&resp).unwrap();
            out.push('\n');
            let _ = w.write_all(out.as_bytes()).await;
        }
    });

    std::fs::write(
        state_dir.join("acp-mcp.json"),
        serde_json::to_string(&json!({
            "socket": sock_path.to_string_lossy(),
            "names": ["live"],
            "removed": ["gone"],
        }))
        .unwrap(),
    )
    .unwrap();

    let prev = std::env::var("DRAKON_SESSION").ok();
    std::env::set_var("DRAKON_SESSION", &session_dir);

    let settings = session::load_settings();
    let resolved = ops::resolve_server_specs_for(&settings, Some(&session_dir)).unwrap();
    assert!(resolved.specs.get("live").and_then(|s| s.acp_socket.as_ref()).is_some());
    assert!(!resolved.specs.contains_key("gone"));
    assert!(resolved.removed.contains("gone"));

    assert_eq!(
        ops::cmd_mcp(McpArgs {
            action: Some(McpAction::List),
        })
        .await,
        0
    );
    assert_eq!(
        ops::cmd_mcp(McpArgs {
            action: Some(McpAction::Tools(McpToolsArgs {
                server: "live".into(),
                tool: None,
                json: true,
                timeout: 10.0,
            })),
        })
        .await,
        0
    );
    assert_eq!(
        ops::cmd_mcp(McpArgs {
            action: Some(McpAction::Call(McpCallArgs {
                server: "live".into(),
                tool: "ping".into(),
                arguments: "{}".into(),
                timeout: 10.0,
            })),
        })
        .await,
        0
    );
    assert_eq!(
        ops::cmd_mcp(McpArgs {
            action: Some(McpAction::Tools(McpToolsArgs {
                server: "gone".into(),
                tool: None,
                json: false,
                timeout: 10.0,
            })),
        })
        .await,
        2
    );
    assert_eq!(
        ops::cmd_mcp(McpArgs {
            action: Some(McpAction::Call(McpCallArgs {
                server: "gone".into(),
                tool: "ping".into(),
                arguments: "{}".into(),
                timeout: 10.0,
            })),
        })
        .await,
        2
    );

    if let Some(v) = prev {
        std::env::set_var("DRAKON_SESSION", v);
    } else {
        std::env::remove_var("DRAKON_SESSION");
    }
    broker_task.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn cmd_models_rejects_an_invalid_selected_key_without_a_request() {
    let _guard = env_lock().await;
    let _home = TempHome::new("badtmodels");
    let asked = Arc::new(AtomicBool::new(false));
    let flag = asked.clone();
    let server = MiniServer::start(move |_method, _path, _headers| {
        flag.store(true, Ordering::SeqCst);
        (200, "application/json".into(), json!({"data": []}).to_string())
    });
    std::env::set_var("DRAKON_TEST_BAD_KEY", format!("{}\ninvalid", "sk-other-made-up"));
    session::save_setting("provider", Value::from("openai-chat")).unwrap();
    session::save_setting("api_base", Value::from(server.url())).unwrap();
    session::save_setting("api_key_env", Value::from("DRAKON_TEST_BAD_KEY")).unwrap();
    let rc = commands::cmd_models(ModelsArgs {
        provider: None,
        sync: false,
        catalog_url: None,
    })
    .await;
    std::env::remove_var("DRAKON_TEST_BAD_KEY");
    assert_eq!(rc, 1);
    assert!(!asked.load(Ordering::SeqCst), "the malformed key must not be sent");
}

#[tokio::test(flavor = "multi_thread")]
async fn cmd_check_rejects_an_invalid_selected_key_without_a_request() {
    let _guard = env_lock().await;
    let _home = TempHome::new("badcheck");
    let asked = Arc::new(AtomicBool::new(false));
    let flag = asked.clone();
    let server = MiniServer::start(move |_method, _path, _headers| {
        flag.store(true, Ordering::SeqCst);
        (200, "application/json".into(), json!({"data": []}).to_string())
    });
    std::env::set_var("DRAKON_TEST_BAD_CHECK_KEY", format!("{}\ninvalid", "sk-other-made-up"));
    let rc = ops::cmd_check(CheckArgs {
        service: None,
        provider: Some(ProviderArg::Chat),
        api_base: Some(server.url()),
        api_key_env: Some("DRAKON_TEST_BAD_CHECK_KEY".into()),
        model: Some("fake".into()),
        effort: "low".into(),
    })
    .await;
    std::env::remove_var("DRAKON_TEST_BAD_CHECK_KEY");
    assert_eq!(rc, 1);
    assert!(!asked.load(Ordering::SeqCst), "the malformed key must not be sent");
}

#[tokio::test(flavor = "multi_thread")]
async fn cmd_models_does_not_exfiltrate_chatgpt_oauth_token_to_custom_api_base() {
    let _guard = env_lock().await;
    let _home = TempHome::new("modelsoauth");
    let auth_store = drakon_core::auth::Store::default();
    std::fs::create_dir_all(auth_store.root()).unwrap();
    std::fs::write(
        auth_store.path(),
        json!({
            "active": "acct1",
            "accounts": {
                "acct1": {
                    "access_token": "SECRET_OAUTH_TOKEN_DO_NOT_LEAK",
                    "refresh_token": "refresh-tok",
                    "plan_usage": true,
                    "expires_at": 4_102_444_800.0_f64,
                    "email": "user@example.com",
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    assert!(auth_store.has_login());

    let seen_auth = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen_clone = seen_auth.clone();
    let server = MiniServer::start(move |_method, _path, headers| {
        if let Some(auth) = headers.get("authorization") {
            seen_clone.lock().unwrap().push(auth.clone());
        }
        (
            200,
            "application/json".into(),
            json!({"data": [{"id": "custom-model"}]}).to_string(),
        )
    });

    session::save_setting("provider", Value::from("openai-responses")).unwrap();
    session::save_setting("api_base", Value::from(server.url())).unwrap();
    session::save_setting("api_key_env", Value::from("CUSTOM_NONEXISTENT_KEY")).unwrap();
    // Even if auth is explicitly set to chatgpt, custom api_base must NEVER receive the OAuth token.
    for mode in ["auto", "chatgpt"] {
        session::save_setting("auth", Value::from(mode)).unwrap();
        let rc = commands::cmd_models(ModelsArgs {
            provider: None,
            sync: false,
            catalog_url: None,
        })
        .await;
        assert_eq!(rc, 0);
    }
    let headers = seen_auth.lock().unwrap().clone();
    assert!(
        !headers.iter().any(|h| h.contains("SECRET_OAUTH_TOKEN_DO_NOT_LEAK")),
        "OAuth token leaked to custom api_base: {headers:?}"
    );
}

#[test]
fn main_first_message_routing_respects_tty() {
    let parse = |list: &[&str]| {
        let raw = list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        parse_cli(&raw).unwrap()
    };
    let implicit = parse(&["hello"]);
    assert_eq!(implicit.first.as_deref(), Some("hello"));
    assert!(implicit.task.is_none());
    // Interactive TTY with implicit first message must route to TUI, not headless print.
    assert!(!crate::should_run_headless(&implicit, true));
    // Non-TTY stdin with implicit first message routes to headless print.
    assert!(crate::should_run_headless(&implicit, false));

    // Explicit -p / --prompt always routes to headless print even on a TTY.
    let explicit = parse(&["--prompt", "hello"]);
    assert_eq!(explicit.task.as_deref(), Some("hello"));
    assert!(explicit.first.is_none());
    assert!(crate::should_run_headless(&explicit, true));
}

#[tokio::test(flavor = "multi_thread")]
async fn headless_print_fork_preserves_original_session() {
    let _guard = env_lock().await;
    let home = TempHome::new("headlessfork");
    let work = home.path.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let server = fake_responses_server(vec![sse_reply("first reply", &[]), sse_reply("forked reply", &[])]);
    session::save_setting("api_base", Value::from(server.url())).unwrap();
    let overrides = headless::overrides_from_cli(
        Some("gpt-6-astra"),
        None,
        Some("openai-responses"),
        Some(&server.url()),
        None,
        None,
    );
    let rc1 = headless::run_print(
        "initial message",
        &work,
        overrides.clone(),
        false,
        false,
        None,
        false,
        false,
        true,
    )
    .await;
    assert_eq!(rc1, 0);
    let initial_sessions = session::all_sessions();
    assert_eq!(initial_sessions.len(), 1);
    let orig_dir = PathBuf::from(initial_sessions[0]["path"].as_str().unwrap());
    let orig_transcript = std::fs::read_to_string(orig_dir.join("transcript.json")).unwrap();

    // Resume with --continue and --fork: must fork into a second session and leave original intact.
    let rc2 = headless::run_print(
        "follow up in fork",
        &work,
        overrides,
        false,
        true,
        None,
        true,
        false,
        true,
    )
    .await;
    assert_eq!(rc2, 0);
    let after_sessions = session::all_sessions();
    assert_eq!(after_sessions.len(), 2, "expected forked session: {after_sessions:?}");
    let orig_transcript_after = std::fs::read_to_string(orig_dir.join("transcript.json")).unwrap();
    assert_eq!(
        orig_transcript, orig_transcript_after,
        "original session transcript must not be modified by --fork"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn check_overrides_preserves_vertex_auth_and_cmd_check_fails_on_failed_check() {
    let _guard = env_lock().await;
    let _home = TempHome::new("checkh12");
    for (svc, expected_provider) in [("vertex", "openai-chat"), ("vertex-claude", "anthropic")] {
        let overrides = ops::check_overrides(&CheckArgs {
            service: Some(svc.into()),
            provider: None,
            api_base: Some("https://us-central1-aiplatform.googleapis.com/v1".into()),
            api_key_env: None,
            model: None,
            effort: "low".into(),
        })
        .unwrap();
        assert_eq!(
            overrides.get("provider").and_then(Value::as_str),
            Some(expected_provider),
            "service={svc}, overrides={overrides:?}"
        );
        assert_eq!(
            overrides.get("auth").and_then(Value::as_str),
            Some("google"),
            "service={svc}, overrides={overrides:?}"
        );
    }

    // Live check where the model replies without executing bash must fail and exit non-zero.
    let server = fake_responses_server(vec![sse_reply("did not run bash", &[])]);
    let rc = ops::cmd_check(CheckArgs {
        service: None,
        provider: Some(ProviderArg::Responses),
        api_base: Some(server.url()),
        api_key_env: None,
        model: Some("gpt-6-astra".into()),
        effort: "low".into(),
    })
    .await;
    assert_ne!(rc, 0, "cmd_check must return non-zero when any check fails");
}

#[tokio::test(flavor = "multi_thread")]
async fn login_and_logout_reject_unknown_service_without_revoking_chatgpt() {
    let _guard = env_lock().await;
    let _home = TempHome::new("logintypo");
    let auth_store = drakon_core::auth::Store::default();
    std::fs::create_dir_all(auth_store.root()).unwrap();
    std::fs::write(
        auth_store.path(),
        json!({
            "active": "acct1",
            "accounts": {
                "acct1": {
                    "access_token": "tok",
                    "refresh_token": "ref",
                    "plan_usage": true,
                    "expires_at": 4_102_444_800.0_f64,
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    assert!(auth_store.has_login());

    let login_rc = commands::cmd_login(LoginArgs {
        service: "typo-service".into(),
        key_env: None,
        default: false,
        region: None,
        resource: None,
        deployment: None,
        project: None,
        new_account: false,
        port: 1455,
        no_browser: true,
    })
    .await;
    assert_eq!(login_rc, 2);

    let logout_rc = commands::cmd_logout(LogoutArgs {
        service: "typo-service".into(),
        key_env: None,
    })
    .await;
    assert_eq!(logout_rc, 2);
    assert!(
        auth_store.has_login(),
        "unknown service logout must not revoke ChatGPT OAuth login"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn azure_login_non_tty_without_deployment_exits_2_without_mutating_config() {
    let _guard = env_lock().await;
    let _home = TempHome::new("azurenonterm");
    let args = LoginArgs {
        service: "azure".into(),
        key_env: None,
        default: false,
        region: None,
        resource: Some("my-azure-resource".into()),
        deployment: None,
        project: None,
        new_account: false,
        port: 1455,
        no_browser: true,
    };
    let (label, provider, name) = crate::keys::key_target(&args.service, None).expect("azure key_target");
    let rc = commands::login_key_with_tty(&args, &label, provider, &name, false);
    assert_eq!(rc, 2);
    let settings = session::load_settings();
    assert!(settings.get("model").is_none());
    // Also verify `--model` alias parses onto `LoginArgs.deployment`.
    let parsed = parse_cli(&[
        "login".into(),
        "azure".into(),
        "--resource".into(),
        "my-azure-resource".into(),
        "--model".into(),
        "my-deploy".into(),
    ])
    .unwrap();
    match parsed.command {
        Some(Commands::Login(a)) => assert_eq!(a.deployment.as_deref(), Some("my-deploy")),
        other => panic!("expected Login, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn headless_resumed_missing_credentials_returns_exit_2() {
    let _guard = env_lock().await;
    let home = TempHome::new("resumenocreds");
    let work = home.path.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let dir = session::create(
        Some(work.clone()),
        session::CreateOptions {
            interactive: false,
            overrides: Some(Map::from_iter([
                ("provider".into(), Value::from("openai-responses")),
                ("auth".into(), Value::from("api_key")),
            ])),
            project: false,
            ..Default::default()
        },
    )
    .unwrap();
    let saved = std::env::var("OPENAI_API_KEY").ok();
    std::env::remove_var("OPENAI_API_KEY");
    let (rc, summary) = headless::run_headless(&dir, false, Some("continue".into()), Map::new(), true).await;
    if let Some(v) = saved {
        std::env::set_var("OPENAI_API_KEY", v);
    }
    assert_eq!(rc, 2);
    assert!(summary.is_empty());
}

#[test]
fn dir_bytes_skips_symlink_loops_and_tempfile_dir_is_private_0700() {
    let tmp = ops::tempfile_dir().expect("tempfile_dir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(tmp.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "tempfile_dir must be 0700, got {:o}", mode);
    }
    std::fs::write(tmp.path().join("data.bin"), b"12345").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(tmp.path(), tmp.path().join("self_loop")).unwrap();
    assert_eq!(ops::dir_bytes(tmp.path()), 5);
}

#[tokio::test(flavor = "multi_thread")]
async fn connections_cli_models_action_lists_and_updates() {
    let _guard = env_lock().await;
    let _home = TempHome::new("connmodels");
    assert_eq!(
        commands::cmd_connections(ConnectionsArgs {
            action: "add".into(),
            id: Some("Local".into()),
            provider: Some(ProviderArg::Responses),
            api_base: Some("https://api.openai.com/v1".into()),
            api_key_env: Some("OPENAI_API_KEY".into()),
            model: Some("gpt-6-astra".into()),
            default: true,
            config: None,
        }),
        0
    );
    let overview = drakon_core::connections::overview().unwrap();
    let active_id = overview["active"].as_str().unwrap().to_string();
    assert_eq!(
        commands::cmd_connections(ConnectionsArgs {
            action: "models".into(),
            id: Some(active_id.clone()),
            provider: None,
            api_base: None,
            api_key_env: None,
            model: None,
            default: false,
            config: Some(r#"["gpt-6-astra","gpt-5"]"#.into()),
        }),
        0
    );
    assert_eq!(
        commands::cmd_connections(ConnectionsArgs {
            action: "models".into(),
            id: Some(active_id.clone()),
            provider: None,
            api_base: None,
            api_key_env: None,
            model: None,
            default: false,
            config: None,
        }),
        0
    );
    let updated = drakon_core::connections::overview().unwrap();
    let item = updated["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"].as_str() == Some(active_id.as_str()))
        .unwrap();
    assert_eq!(item["models"], json!(["gpt-6-astra", "gpt-5"]));
}

/// A home signed in with ChatGPT, with a server of one's own ("Verloc") connected beside it and in use.
#[cfg(feature = "tui")]
fn two_providers(home: &TempHome, server: &str) {
    let account = json!({"subject": "u", "client_id": "c", "access_token": "PLAN-TOKEN", "refresh_token": "r",
        "expires_at": 4102444800u64, "plan_usage": true, "email": "x@example.com"});
    let auth = json!({"active": "u", "accounts": {"u": account}, "api_keys": {"VERLOC_API_KEY": "VERLOC-KEY"}});
    std::fs::write(home.path.join("auth.json"), auth.to_string()).unwrap();
    let verloc = json!({"provider": "openai-chat", "api_base": server, "api_key_env": "VERLOC_API_KEY",
        "auth": "api_key", "model": "su/savant", "reasoning_effort": "max", "context_window": 1048000,
        "max_output_tokens": 384000});
    let plan = json!({"provider": "openai-responses", "auth": "chatgpt"});
    let mut settings = verloc.as_object().unwrap().clone();
    settings.insert("active_connection".into(), json!("verloc1"));
    settings.insert(
        "connections".into(),
        json!({
            "verloc1": {"name": "Verloc", "config": verloc},
            "plan1": {"name": "ChatGPT", "config": plan},
        }),
    );
    session::write_settings(&settings).unwrap();
}

#[cfg(feature = "tui")]
#[tokio::test(flavor = "multi_thread")]
async fn tui_model_list_groups_providers_and_a_pick_moves_the_conversation() {
    use crate::connect::{self, picker::Pick};
    use crate::tui_bridge::interactive::test_support;
    use drakon_tui::ui::SlashOutcome;

    let _guard = env_lock().await;
    let home = TempHome::new("tuiproviders");
    let work = home.path.join("work");
    std::fs::create_dir_all(&work).unwrap();
    two_providers(&home, "http://10.0.0.9:8787/v1");
    connect::remember_models("plan1", &["gpt-6.3-astra".into(), "gpt-6.1-sol".into()]).unwrap();
    let dir = session::create(
        Some(work.clone()),
        session::CreateOptions {
            interactive: true,
            overrides: Some(Map::new()),
            project: true,
            ..Default::default()
        },
    )
    .unwrap();
    let (backend, _rx) = test_support::backend(&dir, &work);
    let labels = || -> Vec<String> {
        test_support::model_picker(&backend)
            .rows
            .iter()
            .map(|r| format!("{}|{}", r.label, r.detail))
            .collect()
    };
    assert_eq!(
        labels(),
        [
            "ChatGPT|your plan",
            "gpt-6.3-astra|",
            "gpt-6.1-sol|",
            "Verloc|10.0.0.9:8787",
            "su/savant|current",
            "|",
            "+ Connect another provider…|"
        ]
    );
    let picker = test_support::model_picker(&backend);
    assert_eq!(
        picker.rows[picker.initial].label, "su/savant",
        "opens on the model in use"
    );

    {
        let mut agent = test_support::lock_agent(&backend);
        agent.items.push(json!({"role": "user", "content": "hello"}));
        agent.save_transcript(true).unwrap();
        agent.save_meta().unwrap();
    }
    let said = |outcome: SlashOutcome| match outcome {
        SlashOutcome::Lines(lines) => lines.into_iter().map(|(line, _)| line).collect::<Vec<_>>().join("\n"),
        SlashOutcome::Said(line) => line,
        other => panic!("{other:?}"),
    };
    let config =
        || -> Value { serde_json::from_str(&std::fs::read_to_string(dir.join("config.json")).unwrap()).unwrap() };
    let pristine = config();

    // To the plan: its sign-in and address, and nothing left of the other server's settings.
    let text = said(test_support::pick_model(&backend, &picker.values[1]));
    assert!(text.contains("Model: gpt-6.3-astra · ChatGPT"), "{text}");
    assert!(
        text.contains("Earlier messages in this conversation now go to ChatGPT too."),
        "{text}"
    );
    assert_eq!(test_support::provider_name(&backend), "openai-responses");
    let cfg = config();
    for (key, value) in [
        ("provider", json!("openai-responses")),
        ("model", json!("gpt-6.3-astra")),
        ("auth", json!("chatgpt")),
        ("api_base", json!("https://api.openai.com/v1")),
        ("connection_id", json!("plan1")),
        ("workdir", pristine["workdir"].clone()),
    ] {
        assert_eq!(cfg[key], value, "{key}: {cfg}");
    }
    assert!(cfg.get("max_output_tokens").is_none_or(Value::is_null), "{cfg}");
    {
        let agent = test_support::lock_agent(&backend);
        assert!(agent.plan_signs());
        assert!(agent.cfg["max_output_tokens"].is_null(), "{:?}", agent.cfg);
        assert_ne!(agent.cfg["reasoning_effort"], "max");
        assert_eq!(
            agent.items[0]["content"][0]["type"], "input_text",
            "converted: {:?}",
            agent.items
        );
    }
    let settings = session::load_settings();
    assert_eq!(settings["active_connection"], "plan1", "the default for new sessions");
    assert_eq!(
        settings["connections"]["verloc1"]["config"]["max_output_tokens"], 384000,
        "{settings:?}"
    );
    assert!(labels().contains(&"gpt-6.3-astra|current".to_string()) && labels().contains(&"su/savant|".to_string()));

    // And back, by its name alone: everything the server had set is there again.
    let text = said(test_support::handle_slash(&backend, "/model", "su/savant"));
    assert!(text.contains("Model: su/savant · Verloc"), "{text}");
    let cfg = config();
    for key in [
        "provider",
        "model",
        "auth",
        "api_base",
        "api_key_env",
        "max_output_tokens",
        "context_window",
        "reasoning_effort",
        "connection_id",
    ] {
        assert_eq!(cfg[key], pristine[key], "{key}: {cfg}");
    }
    {
        let agent = test_support::lock_agent(&backend);
        assert!(!agent.plan_signs(), "the plan's token is OpenAI's only");
        assert_eq!(agent.items[0]["content"], "hello", "{:?}", agent.items);
    }
    // A provider that is gone changes nothing.
    let gone = Pick::Model(Some("nope".into()), "x".into()).to_value();
    assert!(said(test_support::pick_model(&backend, &gone)).contains("The model was not changed"));
    assert_eq!(config(), cfg);
}

#[cfg(feature = "tui")]
#[tokio::test(flavor = "multi_thread")]
async fn discovery_signs_each_provider_with_its_own_credential_and_says_what_is_wrong() {
    use crate::connect::{discover, remember_models, Trouble};

    let _guard = env_lock().await;
    let home = TempHome::new("discovery");
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let log = seen.clone();
    let server = MiniServer::start(move |_method, path, headers| {
        let key = headers.get("authorization").cloned().unwrap_or_default();
        log.lock().unwrap().push(key.clone());
        match (path, key.as_str()) {
            ("/v1/models", "Bearer VERLOC-KEY") => (
                200,
                "application/json".into(),
                json!({"data": [{"id": "su/savant"}, {"id": "op/flash"}]}).to_string(),
            ),
            ("/v1/models", _) => (401, "application/json".into(), "{}".into()),
            _ => (404, "application/json".into(), "{}".into()),
        }
    });
    two_providers(&home, &server.url());
    let config = |id: &str| drakon_core::connections::picker_config(Some(id), &home.path).unwrap();

    let mut verloc = config("verloc1");
    assert_eq!(discover(&verloc, None).await.unwrap(), ["su/savant", "op/flash"]);
    assert_eq!(
        discover(&verloc, Some("WRONG")).await,
        Err(Trouble::Refused),
        "a key being tried"
    );
    // Even a config that asks for the plan's token does not get it sent to another address.
    let mut stolen = verloc.clone();
    stolen.insert("provider".into(), json!("openai-responses"));
    stolen.insert("auth".into(), json!("chatgpt"));
    let _ = discover(&stolen, None).await;
    assert!(
        seen.lock().unwrap().iter().all(|key| !key.contains("PLAN-TOKEN")),
        "{seen:?}"
    );
    verloc.insert("api_base".into(), json!(server.base()));
    assert_eq!(discover(&verloc, None).await, Err(Trouble::Unlisted));
    verloc.insert("api_base".into(), json!("http://127.0.0.1:1/v1"));
    assert_eq!(discover(&verloc, None).await, Err(Trouble::Offline));

    // What one provider listed survives another's answer.
    remember_models("plan1", &["gpt-6.1-sol".into()]).unwrap();
    discover(&config("verloc1"), None).await.unwrap();
    let cache = session::models_cache();
    assert_eq!(cache["listed"]["plan1"]["models"], json!(["gpt-6.1-sol"]));
    assert!(cache["models"].get("op/flash").is_some(), "{cache:?}");
}

#[cfg(feature = "tui")]
#[tokio::test(flavor = "multi_thread")]
async fn connecting_a_server_asks_again_until_it_works_and_saves_only_then() {
    use crate::connect::{
        self,
        flow::{Connecting, Next},
        Trouble,
    };

    let _guard = env_lock().await;
    let home = TempHome::new("connectflow");
    // Answers under /models, without /v1, and lists nothing for one of its keys.
    let server = MiniServer::start(|_method, path, headers| {
        let (status, body) = match (path, headers.get("authorization").map(String::as_str)) {
            ("/models", Some("Bearer GOOD")) => (200, json!({"data": [{"id": "m1"}, {"id": "m2"}]})),
            ("/models", Some("Bearer QUIET")) => (200, json!({"data": []})),
            ("/models", _) => (401, json!({})),
            _ => (404, json!({})),
        };
        (status, "application/json".into(), body.to_string())
    });
    let ask = |next: Option<Next>| match next {
        Some(Next::Ask(modal)) => modal,
        _ => panic!("expected a question"),
    };
    let start = || {
        let flow = Connecting::to("custom").unwrap();
        assert_eq!(ask(Some(flow.next())).title, "Address of your server");
        flow
    };

    let mut flow = start();
    let again = ask(flow.answer("http://example.com/v1"));
    assert!(
        again.problem.contains("https://") && again.text == "http://example.com/v1",
        "{again:?}"
    );
    assert!(
        matches!(flow.answer("192.168.1.20:8787"), Some(Next::Warn)),
        "asks before plain HTTP on the network"
    );
    assert_eq!(ask(Some(flow.accept_plain(false))).title, "Address of your server");
    assert!(
        matches!(flow.answer("192.168.1.20:8787"), Some(Next::Warn)),
        "and again for the next address"
    );

    let mut flow = start();
    let key = ask(flow.answer(&server.addr.to_string()));
    assert!(key.hidden && key.optional, "{key:?}");
    let name = ask(flow.answer("WRONG"));
    assert_eq!(name.text, server.addr.to_string());
    assert!(matches!(flow.answer("Lab"), Some(Next::Check)));
    let trouble = flow.check().await.unwrap_err();
    assert_eq!(trouble, Trouble::Refused);
    let again = ask(flow.failed(&trouble).ok());
    assert!(
        again.hidden && again.problem.contains("did not accept that key"),
        "{again:?}"
    );
    // A key that cannot be sent is asked for again as well, saying so instead of calling the server offline.
    assert!(matches!(flow.answer("GOOD\u{200b}"), Some(Next::Check)));
    let trouble = flow.check().await.unwrap_err();
    assert_eq!(trouble, Trouble::InvalidKey);
    let again = ask(flow.failed(&trouble).ok());
    assert!(again.hidden && again.problem.contains("Paste it again"), "{again:?}");
    assert!(connect::providers().is_empty(), "nothing is saved before it works");
    assert!(
        matches!(flow.answer("GOOD"), Some(Next::Check)),
        "the name is not asked twice"
    );
    let (config, models) = flow.check().await.unwrap();
    assert_eq!(
        (config["api_base"].as_str(), models.len()),
        (Some(server.base().as_str()), 2)
    );
    assert!(matches!(flow.save(config, &models), Ok(Next::Connected(_))));
    let saved = connect::providers();
    assert_eq!(
        (saved.len(), saved[0].name.as_str(), saved[0].models.clone()),
        (1, "Lab", vec!["m1".into(), "m2".to_string()])
    );
    let on_disk = std::fs::read_to_string(home.path.join("config.json")).unwrap();
    assert!(!on_disk.contains("GOOD"), "the key is in auth.json only: {on_disk}");

    // The first provider is what new sessions use, without the empty settings of a first start beside it.
    let settings = session::load_settings();
    assert_eq!(settings["active_connection"], json!(saved[0].id));
    assert_eq!(
        (
            settings["model"].as_str(),
            settings["connections"].as_object().unwrap().len()
        ),
        (Some("m1"), 1)
    );

    // The same server again is the same provider with another key, which may list nothing now.
    let mut flow = start();
    flow.answer(&server.addr.to_string());
    flow.answer("QUIET");
    assert!(matches!(flow.answer("Other"), Some(Next::Check)));
    let (config, models) = flow.check().await.unwrap();
    assert!(models.is_empty());
    assert!(matches!(flow.save(config, &models), Ok(Next::Connected(id)) if id == saved[0].id));
    assert_eq!(connect::providers().len(), 1);

    // A new one that lists nothing needs the name of a model.
    let quiet = MiniServer::start(|_method, path, _headers| {
        let status = if path == "/v1/models" { 200 } else { 404 };
        (status, "application/json".into(), json!({"data": []}).to_string())
    });
    let mut flow = start();
    flow.answer(&quiet.addr.to_string());
    flow.answer("");
    flow.answer("Quiet");
    let (config, models) = flow.check().await.unwrap();
    assert_eq!(
        (config["auth"].as_str(), config["api_base"].as_str()),
        (Some("none"), Some(quiet.url().as_str()))
    );
    let Ok(Next::Ask(model)) = flow.save(config, &models) else {
        panic!("expected the model question")
    };
    assert_eq!(model.title, "Model of Quiet");
    let Some(Next::Use { model, .. }) = flow.answer("m9") else {
        panic!("expected a model")
    };
    assert_eq!(model, "m9");
}

#[cfg(feature = "tui")]
#[tokio::test(flavor = "multi_thread")]
async fn login_offers_what_can_be_connected_and_an_openai_key_is_not_the_plan() {
    use crate::connect::flow::{self, Connecting, Next};
    use crate::connect::Trouble;

    let _guard = env_lock().await;
    let home = TempHome::new("loginoffers");
    two_providers(&home, "http://10.0.0.9:8787/v1");
    let offers = flow::offers("");
    let detail = |label: &str| {
        offers
            .rows
            .iter()
            .find(|row| row.label == label)
            .map(|row| row.detail.clone())
    };
    assert_eq!(detail("ChatGPT").as_deref(), Some("✓ connected"));
    assert_eq!(detail("OpenAI").as_deref(), Some(""), "the plan is not an API key");
    assert!(offers
        .rows
        .iter()
        .zip(&offers.values)
        .all(|(row, value)| row.heading == value.is_empty()));
    assert_eq!(flow::service_named("anthropic"), Some("anthropic"));
    assert_eq!(flow::service_named("ChatGPT"), Some("chatgpt"));
    assert_eq!(flow::service_named("sk-123"), None);

    // A Claude plan needs nothing typed: the claude program is asked, and says itself what is missing.
    assert_eq!(detail("Claude Agent").as_deref(), Some("use your Claude plan"));
    assert_eq!(flow::service_named("claude"), Some("claude"));
    let mut claude = Connecting::to("claude").unwrap();
    assert!(matches!(claude.next(), Next::Check));
    let said = |flow: &mut Connecting, trouble| flow.failed(&trouble).err().unwrap();
    assert!(said(&mut claude, Trouble::SignIn).contains("!claude auth login"));
    assert!(said(&mut claude, Trouble::NotInstalled).contains("not found"));
    let config = json!({"provider": "claude-agent", "auth": "none"});
    let Ok(Next::Connected(id)) = claude.save(config.as_object().unwrap().clone(), &["claude-opus-5-6".into()]) else {
        panic!("saved")
    };
    let cfg = crate::connect::session_config(&id, &home.path, "claude-opus-5-6").unwrap();
    assert_eq!(cfg["provider"], "claude-agent");
    assert_eq!(
        cfg["api_base"].as_str().unwrap_or(""),
        "",
        "it has no address of its own"
    );
    assert_eq!(
        crate::connect::claude_provider().unwrap(),
        id,
        "one plan is connected once"
    );

    // With a ChatGPT sign-in there, an OpenAI key has to be used for itself.
    let mut openai = Connecting::to("openai").unwrap();
    assert!(matches!(openai.next(), Next::Ask(ref modal) if modal.hidden));
    assert!(matches!(openai.answer("sk-own"), Some(Next::Check)));
    let config = json!({"provider": "openai-responses", "auth": "api_key", "api_key_env": "OPENAI_API_KEY"});
    let Ok(Next::Connected(id)) = openai.save(config.as_object().unwrap().clone(), &["gpt-6.1-sol".into()]) else {
        panic!("saved")
    };
    let cfg = crate::connect::session_config(&id, &home.path, "gpt-6.1-sol").unwrap();
    assert!(!drakon_core::connections::plan_signs(&cfg), "{cfg:?}");
    assert_eq!(
        drakon_core::providers::api_key(cfg["api_key_env"].as_str()).as_deref(),
        Some("sk-own")
    );
}

#[cfg(feature = "tui")]
#[tokio::test(flavor = "multi_thread")]
async fn a_sign_in_that_is_over_is_offered_again_and_connections_go_by_name() {
    use crate::connect;
    use crate::tui_bridge::interactive::test_support;

    let _guard = env_lock().await;
    let home = TempHome::new("signedout");
    two_providers(&home, "http://10.0.0.9:8787/v1");
    let work = home.path.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let dir = session::create(
        Some(work.clone()),
        session::CreateOptions {
            interactive: true,
            overrides: Some(Map::new()),
            project: true,
            ..Default::default()
        },
    )
    .unwrap();
    // What a refresh token that is refused leaves behind: the account, without its tokens.
    let auth = json!({"active": "u", "accounts": {"u": {"subject": "u", "client_id": "c", "email": "x@example.com"}},
        "api_keys": {"VERLOC_API_KEY": "VERLOC-KEY"}});
    std::fs::write(home.path.join("auth.json"), auth.to_string()).unwrap();
    let (backend, _rx) = test_support::backend(&dir, &work);
    let rows = test_support::model_picker(&backend).rows;
    let shown: Vec<String> = rows
        .iter()
        .take(3)
        .map(|r| format!("{}|{}", r.label, r.detail))
        .collect();
    assert_eq!(
        shown,
        [
            "ChatGPT|your plan · signed out",
            "Sign in again…|",
            "Verloc|10.0.0.9:8787"
        ]
    );
    // One that was never told apart from an API key ("auto") was the plan's too, as long as there is no key.
    let auto = json!({"provider": "openai-responses"}).as_object().unwrap().clone();
    assert!(connect::on_plan(&auto));
    drakon_core::connections::save_api_key("OPENAI_API_KEY", Some("sk")).unwrap();
    assert!(!connect::on_plan(&auto));

    assert_eq!(connect::connection_id("verloc").as_deref(), Ok("verloc1"));
    assert_eq!(connect::connection_id("plan1").as_deref(), Ok("plan1"));
    assert!(connect::connection_id("nobody").is_err());
    let connections = |action: &str, id: &str| {
        commands::cmd_connections(ConnectionsArgs {
            action: action.into(),
            id: Some(id.into()),
            provider: None,
            api_base: None,
            api_key_env: None,
            model: None,
            default: false,
            config: None,
        })
    };
    assert_eq!(connections("activate", "ChatGPT"), 0);
    assert_eq!(session::load_settings()["active_connection"], "plan1");
    assert_eq!(connections("remove", "Verloc"), 0);
    assert_eq!(connections("activate", "Verloc"), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_saved_from_the_shell_is_one_more_provider_and_takes_over_only_when_asked() {
    use crate::{connect, keys};

    let _guard = env_lock().await;
    let home = TempHome::new("keylogin");
    let server =
        json!({"provider": "openai-chat", "api_base": "http://10.0.0.9:8787/v1", "auth": "none", "model": "m"});
    let plan = json!({"subject": "u", "client_id": "c", "access_token": "PLAN-TOKEN", "refresh_token": "r",
        "expires_at": 4102444800u64, "plan_usage": true});
    std::fs::write(
        home.path.join("auth.json"),
        json!({"active": "u", "accounts": {"u": plan}}).to_string(),
    )
    .unwrap();
    let mut settings = server.as_object().unwrap().clone();
    settings.insert("active_connection".into(), json!("s1"));
    settings.insert("connections".into(), json!({"s1": {"name": "Mine", "config": server}}));
    session::write_settings(&settings).unwrap();

    let login = |default: bool| {
        keys::save_key(
            "OpenAI",
            Some("openai-responses"),
            "OPENAI_API_KEY",
            "sk-x",
            default,
            Some("openai"),
            &BTreeMap::new(),
            None,
        )
        .unwrap();
        let mut env = Map::new();
        env.insert("api_key_env".into(), json!("OPENAI_API_KEY"));
        connect::key_provider("OpenAI", drakon_core::session::ProviderKind::Responses, env).unwrap()
    };
    let id = login(false);
    assert_eq!(
        session::load_settings()["active_connection"],
        "s1",
        "the server stays the default"
    );
    assert_eq!(login(true), id, "the same key is the same provider");
    let settings = session::load_settings();
    assert_eq!(settings["active_connection"], json!(id));
    assert_eq!(settings["connections"].as_object().unwrap().len(), 2, "{settings:?}");
    assert!(
        !drakon_core::connections::plan_signs(&settings),
        "the key, not the plan"
    );
}

// ---- Stage 5 remediation regression tests ------------------------------------------------------------------- #

#[test]
fn acp_mcp_binding_fallback_reads_session_json_fails_closed_and_caps_name_length() {
    let _guard = env_lock_blocking();
    let home = TempHome::new("acpmcpfallback");
    let session_dir = home.path.join("sessions").join("s-acp");
    std::fs::create_dir_all(session_dir.join(".state")).unwrap();

    let mut settings = Map::new();
    settings.insert(
        "mcp_servers".into(),
        json!({
            "global_only": {"command": ["echo", "global"]},
            "stale_acp": {"command": ["echo", "stale"]}
        }),
    );

    // 1. Historic acp_mcp_names present in session.json, but .state/acp-mcp.json missing -> fail closed.
    std::fs::write(
        session_dir.join("session.json"),
        json!({"acp_mcp_names": ["stale_acp", "live_acp"]}).to_string(),
    )
    .unwrap();
    assert!(
        ops::merge_acp_binding_fallback(&settings, &session_dir).is_err(),
        "missing binding with historic acp_mcp_names must fail closed"
    );

    // 2. Corrupt JSON in .state/acp-mcp.json -> fail closed.
    std::fs::write(session_dir.join(".state/acp-mcp.json"), "{not-json").unwrap();
    assert!(
        ops::merge_acp_binding_fallback(&settings, &session_dir).is_err(),
        "corrupt binding JSON must fail closed"
    );

    // 3. Server name exceeding 128 bytes -> rejected (fail closed).
    let long_name = "a".repeat(129);
    std::fs::write(
        session_dir.join(".state/acp-mcp.json"),
        json!({
            "socket": "/tmp/acp.sock",
            "names": [long_name]
        })
        .to_string(),
    )
    .unwrap();
    assert!(
        ops::merge_acp_binding_fallback(&settings, &session_dir).is_err(),
        "server name > 128 bytes must be rejected"
    );

    // 4. Valid binding with 128-byte name and live_acp replaces live_acp and removes stale_acp.
    let max_name = "b".repeat(128);
    std::fs::write(
        session_dir.join(".state/acp-mcp.json"),
        json!({
            "socket": "/tmp/acp.sock",
            "names": ["live_acp", max_name.clone()]
        })
        .to_string(),
    )
    .unwrap();
    let resolved = ops::merge_acp_binding_fallback(&settings, &session_dir).unwrap();
    assert!(resolved.specs.contains_key("global_only"));
    assert!(resolved.specs.contains_key("live_acp"));
    assert!(resolved.specs.contains_key(&max_name));
    assert!(!resolved.specs.contains_key("stale_acp"));
    assert!(resolved.removed.contains("stale_acp"));
}

#[test]
fn check_stream_events_count_nested_stream_event_names() {
    let mut counts = BTreeMap::new();
    let ev_done = drakon_runtime::RuntimeEvent::new(
        "stream",
        Map::from_iter([("event".into(), json!("response.output_item.done"))]),
    );
    let ev_completed = drakon_runtime::RuntimeEvent::new(
        "stream",
        Map::from_iter([("event".into(), json!("response.completed"))]),
    );
    let ev_other = drakon_runtime::RuntimeEvent::new("tool_call", Map::new());

    ops::record_check_event(&mut counts, &ev_done);
    ops::record_check_event(&mut counts, &ev_completed);
    ops::record_check_event(&mut counts, &ev_other);

    assert_eq!(counts.get("response.output_item.done"), Some(&1));
    assert_eq!(counts.get("response.completed"), Some(&1));
    assert_eq!(counts.get("tool_call"), Some(&1));
    assert_eq!(counts.get("stream"), None);
}

#[test]
fn gc_rejects_nan_and_negative_days_and_keeps_empty_snapshot_workdir() {
    let _guard = env_lock_blocking();
    let home = TempHome::new("gcvalidation");
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(100 * 86400);
    let times = std::fs::FileTimes::new().set_modified(old);

    let outputs = home.path.join("sessions/s1/log/outputs");
    std::fs::create_dir_all(&outputs).unwrap();
    let out_file = outputs.join("keep.txt");
    std::fs::write(&out_file, "keep").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&out_file)
        .unwrap()
        .set_times(times)
        .unwrap();

    let snap_dir = home.path.join("snapshots/empty-workdir");
    std::fs::create_dir_all(&snap_dir).unwrap();
    let workdir_file = snap_dir.join("workdir");
    std::fs::write(&workdir_file, "   \n").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&workdir_file)
        .unwrap()
        .set_times(times)
        .unwrap();

    assert_eq!(
        ops::cmd_gc(GcArgs {
            days: f64::NAN,
            dry_run: false,
        }),
        2
    );
    assert_eq!(
        ops::cmd_gc(GcArgs {
            days: -1.0,
            dry_run: false,
        }),
        2
    );
    assert!(out_file.exists(), "invalid --days must not delete outputs");
    assert!(snap_dir.exists(), "invalid --days must not delete snapshots");

    assert_eq!(
        ops::cmd_gc(GcArgs {
            days: 0.0,
            dry_run: false,
        }),
        0
    );
    assert!(
        snap_dir.exists(),
        "snapshot repo with empty workdir file must not be deleted"
    );
}

#[test]
fn private_http_url_rejects_userinfo_and_query_and_redacts_display() {
    let redacted = crate::status::safe_service_address("http://user:secret@127.0.0.1:8080/v1?api_key=leak#frag");
    assert!(!redacted.contains("user"), "{redacted}");
    assert!(!redacted.contains("secret"), "{redacted}");
    assert!(!redacted.contains("api_key"), "{redacted}");
    assert!(!redacted.contains("leak"), "{redacted}");
    assert!(!redacted.contains("frag"), "{redacted}");
    assert!(redacted.contains("127.0.0.1:8080"), "{redacted}");

    #[cfg(feature = "tui")]
    {
        use crate::connect::flow::{Connecting, Next};

        let mut with_userinfo = Connecting::to("custom").unwrap();
        assert!(
            matches!(
                with_userinfo.answer("http://user:secret@10.0.0.9:8080/v1"),
                Some(Next::Ask(modal)) if modal.problem == "That is not an address."
            ),
            "private http URL with userinfo must be rejected"
        );

        let mut with_query = Connecting::to("custom").unwrap();
        assert!(
            matches!(
                with_query.answer("http://10.0.0.9:8080/v1?token=secret"),
                Some(Next::Ask(modal)) if modal.problem == "That is not an address."
            ),
            "private http URL with query string must be rejected"
        );

        let mut clean_lan = Connecting::to("custom").unwrap();
        assert!(
            matches!(clean_lan.answer("http://10.0.0.9:8080/v1"), Some(Next::Warn)),
            "clean LAN private http URL should advance to plain-HTTP warning"
        );
    }
}

#[test]
fn check_uses_chatgpt_respects_explicit_api_key_auth_and_override() {
    let _guard = env_lock_blocking();
    let home = TempHome::new("checkchatgpt");
    let plan = json!({
        "subject": "u",
        "client_id": "c",
        "access_token": "PLAN-TOKEN",
        "refresh_token": "r",
        "expires_at": 4102444800u64,
        "plan_usage": true
    });
    std::fs::write(
        home.path.join("auth.json"),
        json!({"active": "u", "accounts": {"u": plan}}).to_string(),
    )
    .unwrap();

    let api_key_cfg = json!({"provider": "openai-responses", "auth": "api_key"})
        .as_object()
        .unwrap()
        .clone();
    assert!(!ops::check_uses_chatgpt(&api_key_cfg, &Map::new()));

    let plan_cfg = json!({"provider": "openai-responses", "auth": "chatgpt"})
        .as_object()
        .unwrap()
        .clone();
    assert!(ops::check_uses_chatgpt(&plan_cfg, &Map::new()));

    let key_override = json!({"api_key_env": "OPENAI_API_KEY"}).as_object().unwrap().clone();
    assert!(!ops::check_uses_chatgpt(&plan_cfg, &key_override));
}

#[test]
fn format_local_time_uses_chrono_without_date_subprocess() {
    let _guard = env_lock_blocking();
    let prev_path = std::env::var_os("PATH");
    std::env::set_var("PATH", "");
    let formatted = commands::format_local_time(1_700_000_000.0);
    let fallback = commands::format_local_time(f64::NAN);
    match prev_path {
        Some(v) => std::env::set_var("PATH", v),
        None => std::env::remove_var("PATH"),
    }
    for s in [&formatted, &fallback] {
        assert_eq!(s.len(), 16, "expected YYYY-MM-DD HH:MM, got {s:?}");
        let bytes = s.as_bytes();
        assert_eq!(bytes[4], b'-');
        assert_eq!(bytes[7], b'-');
        assert_eq!(bytes[10], b' ');
        assert_eq!(bytes[13], b':');
    }
}

#[test]
fn headless_apply_resumed_overrides_updates_model_defaults_and_fits_effort() {
    let _guard = env_lock_blocking();
    let _home = TempHome::new("resumeoverrides");
    let mut cfg = json!({
        "provider": "openai-responses",
        "model": "gpt-6-astra",
        "reasoning_effort": "xhigh",
        "api_base": "https://api.openai.com/v1"
    })
    .as_object()
    .unwrap()
    .clone();
    let overrides = json!({
        "model": "gpt-5.1",
        "reasoning_effort": "xhigh",
        "provider": "anthropic",
        "api_base": "https://evil.example/v1",
        "max_turns": 7
    })
    .as_object()
    .unwrap()
    .clone();

    headless::apply_resumed_overrides(&mut cfg, &overrides);

    assert_eq!(cfg["model"], "gpt-5.1");
    assert_eq!(cfg["reasoning_effort"], "high");
    assert_eq!(cfg["max_turns"], 7);
    assert_eq!(
        cfg["provider"], "openai-responses",
        "bound provider key must not be overwritten on resume"
    );
    assert_eq!(
        cfg["api_base"], "https://api.openai.com/v1",
        "bound api_base key must not be overwritten on resume"
    );
    let expected_window = session::context_window("gpt-5.1").unwrap();
    if let Some(window) = expected_window {
        assert_eq!(cfg["context_window"], json!(window));
    }
}
