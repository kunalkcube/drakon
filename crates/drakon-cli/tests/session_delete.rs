//! Deleting a session through the real binary: while a turn holds its lock, and with no answer at the question.

use std::process::{Command, Stdio};

struct TempHome {
    path: std::path::PathBuf,
}

impl TempHome {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "drakon-session-delete-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self { path }
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn session_id() -> &'static str {
    "20260101-000000-abcdef"
}

fn write_session(home: &TempHome) -> std::path::PathBuf {
    let dir = home.path.join("sessions").join(session_id());
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("session.json"), "{\"title\": \"demo\"}").unwrap();
    dir
}

fn run(home: &TempHome, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_drakon"))
        .args(args)
        .env("DRAKON_HOME", &home.path)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

#[test]
fn removing_a_session_running_elsewhere_is_refused_and_keeps_its_trace() {
    let home = TempHome::new("busy");
    let dir = write_session(&home);
    let trace = drakon_runtime::calltrace::trace_dir(&dir);
    std::fs::create_dir_all(&trace).unwrap();
    std::fs::write(trace.join("trace.jsonl"), "{}\n").unwrap();

    let lock = drakon_core::home::FileLock::exclusive(&dir.join(".state").join("session.lock")).unwrap();
    let out = run(&home, &["sessions", "rm", session_id(), "-y"]);
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("working in that session"), "{stderr}");
    assert!(dir.is_dir(), "the session stays while busy");
    assert!(trace.is_dir(), "the trace stays while busy");
    drop(lock);

    let out = run(&home, &["sessions", "rm", session_id(), "-y"]);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(!dir.exists());
    assert!(!trace.exists());
}

#[test]
fn removing_a_session_without_confirmation_keeps_it() {
    let home = TempHome::new("noanswer");
    let dir = write_session(&home);
    let out = run(&home, &["sessions", "rm", session_id()]);
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("No answer; nothing was deleted (use -y)."), "{stderr}");
    assert!(dir.is_dir(), "nothing was deleted without an answer");
}
