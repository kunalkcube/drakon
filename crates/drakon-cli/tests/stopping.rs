//! Stopping Drakon stops the command it is running, however Drakon ends and however deep it runs.

use serde_json::json;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_drakon");
const LIMIT: Duration = Duration::from_secs(30);

/// LEAD runs a second Drakon. WORKER leaves a job in the background with one command, then runs a long one.
fn next_command(body: &str) -> String {
    if body.contains("LEAD") {
        format!("'{BIN}' -q -p WORKER")
    } else if !body.contains("function_call_output") {
        "nohup sleep 300 > /dev/null 2>&1 & echo $! > job".into()
    } else {
        "echo $$ > running; sleep 300; true".into()
    }
}

fn serve(stream: TcpStream) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut length = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line.trim().is_empty() {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    let command = next_command(&String::from_utf8_lossy(&body));
    let reply: String = [
        json!({"type": "response.created", "response": {"id": "r"}}),
        json!({"type": "response.output_item.done", "output_index": 0,
               "item": {"type": "function_call", "id": "fc", "call_id": "call", "name": "bash",
                        "arguments": json!({"command": command}).to_string()}}),
        json!({"type": "response.completed", "response": {
               "id": "r", "status": "completed", "model": "fake", "usage": {"input_tokens": 1, "output_tokens": 1}}}),
    ]
    .iter()
    .map(|event| format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap()))
    .collect();
    write!(
        &stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
        reply.len()
    )
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < LIMIT, "gave up waiting until {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn pid_in(file: &Path) -> Option<String> {
    let text = std::fs::read_to_string(file).ok()?;
    text.ends_with('\n').then(|| text.trim().to_owned())
}

fn is_running(pid: &str) -> bool {
    let out = Command::new("ps").args(["-o", "stat=", "-p", pid]).output().unwrap();
    let state = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    !state.is_empty() && !state.starts_with('Z')
}

fn kill(signal: &str, pid: &str) {
    let _ = Command::new("kill").args([signal, pid]).status();
}

/// Start *task*, end that Drakon with *stop* during the long command, and look at what is left.
fn check(task: &str, stop: impl FnOnce(&mut Child)) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || serve(stream));
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let (home, work) = (dir.path().join("home"), dir.path().join("work"));
    std::fs::create_dir(&home).unwrap();
    std::fs::create_dir(&work).unwrap();
    let config = json!({"provider": "openai-responses", "api_base": format!("http://{address}/v1"),
                        "api_key_env": "FAKE_KEY", "auth": "api_key", "model": "fake"});
    std::fs::write(home.join("config.json"), config.to_string()).unwrap();

    let mut drakon = Command::new(BIN)
        .args(["-q", "-p", task])
        .current_dir(&work)
        .env("DRAKON_HOME", &home)
        .env("FAKE_KEY", "fake")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_until("the long command runs", || pid_in(&work.join("running")).is_some());
    let (job, running) = (
        pid_in(&work.join("job")).unwrap(),
        pid_in(&work.join("running")).unwrap(),
    );
    assert!(is_running(&job) && is_running(&running));

    stop(&mut drakon);
    drakon.wait().unwrap();
    let started = Instant::now();
    while is_running(&running) && started.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(20));
    }
    let (left, job_kept) = (is_running(&running), is_running(&job));
    kill("-KILL", &format!("-{running}"));
    kill("-KILL", &job);
    assert!(!left, "the command outlived Drakon");
    assert!(job_kept, "a finished command's background job was killed");
}

#[test]
fn killing_drakon_ends_its_command() {
    check("WORKER", |drakon| drakon.kill().unwrap());
}

#[test]
fn interrupting_drakon_ends_the_command_of_a_drakon_it_runs() {
    check("LEAD", |drakon| kill("-INT", &drakon.id().to_string()));
}
