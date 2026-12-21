//! Running external programs (git first of all) with a deadline, the environment cleaned the way Drakon runs them,
//! and their output captured without the pipes deadlocking.

use std::io::Read;
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// Maximum bytes retained per captured pipe (stdout or stderr). Remaining bytes are drained to avoid deadlocking
/// the child while preventing unbounded memory growth.
pub const MAX_OUTPUT_BYTES: usize = 32 * 1024 * 1024;

/// Why a command did not produce output.
#[derive(Debug)]
pub enum RunError {
    /// The program is not installed.
    NotFound,
    /// It ran longer than the deadline and was killed.
    Timeout(Duration),
    Io(std::io::Error),
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => f.write_str("the program is not installed"),
            Self::Timeout(d) => write!(f, "timed out after {}s", d.as_secs_f64()),
            Self::Io(e) => e.fmt(f),
        }
    }
}

impl From<std::io::Error> for RunError {
    fn from(err: std::io::Error) -> Self {
        if err.kind() == std::io::ErrorKind::NotFound {
            Self::NotFound
        } else {
            Self::Io(err)
        }
    }
}

/// A finished command.
#[derive(Debug)]
pub struct Ran {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl Ran {
    pub fn success(&self) -> bool {
        self.status.success()
    }

    pub fn out(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    pub fn err(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }

    /// The exit code, or the signal's negative number when it was killed (as Python reports it).
    pub fn code(&self) -> i32 {
        exit_code(self.status)
    }
}

/// Exit code or negative signal number on Unix, matching Python's `subprocess.returncode`.
pub(crate) fn exit_code(status: ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return -signal;
        }
    }
    -1
}

/// Read up to `max_bytes` from `pipe` while draining any remaining bytes to EOF so the child never blocks on a full
/// pipe buffer.
fn read_bounded<R: Read>(mut pipe: R, max_bytes: usize) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if buf.len() < max_bytes {
                    let take = n.min(max_bytes - buf.len());
                    buf.extend_from_slice(&chunk[..take]);
                }
            }
        }
    }
    buf
}

/// Run `command` (stdin closed, output captured) and wait at most `timeout`.
pub fn run(command: Command, timeout: Duration) -> Result<Ran, RunError> {
    run_bounded(command, timeout, MAX_OUTPUT_BYTES)
}

fn run_bounded(mut command: Command, timeout: Duration, max_bytes: usize) -> Result<Ran, RunError> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn()?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out = std::thread::spawn(move || stdout.map(|p| read_bounded(p, max_bytes)).unwrap_or_default());
    let err = std::thread::spawn(move || stderr.map(|p| read_bounded(p, max_bytes)).unwrap_or_default());
    let deadline = Instant::now().checked_add(timeout);
    let status: ExitStatus = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(e) => {
                drakon_runtime::agent::kill_group(child.id());
                let _ = child.kill();
                let _ = child.wait();
                let _ = out.join();
                let _ = err.join();
                return Err(RunError::Io(e));
            }
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            drakon_runtime::agent::kill_group(child.id());
            let _ = child.kill();
            let _ = child.wait();
            let _ = out.join();
            let _ = err.join();
            return Err(RunError::Timeout(timeout));
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    Ok(Ran {
        status,
        stdout: out.join().unwrap_or_default(),
        stderr: err.join().unwrap_or_default(),
    })
}

/// Remove every `GIT_*` variable from a command's environment: git run by Drakon must not inherit another
/// repository's directory, index or work tree from the shell that started it.
pub fn strip_git_env(command: &mut Command) {
    // The variables to drop are the process's now, plus any this command was given (a caller may set one to prove
    // it is dropped).
    let mut keys: Vec<std::ffi::OsString> = std::env::vars_os().map(|(key, _)| key).collect();
    for (key, _) in command.get_envs() {
        keys.push(key.to_os_string());
    }
    for key in keys {
        if key.to_string_lossy().starts_with("GIT_") {
            command.env_remove(&key);
        }
    }
}

/// `shutil.which(name)`: the first executable `name` on PATH.
pub fn which(name: &str) -> Option<std::path::PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if candidate.is_file() && is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

pub(crate) fn is_executable(path: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captures_output_and_status() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo out; echo err >&2; exit 4"]);
        let ran = run(cmd, Duration::from_secs(10)).unwrap();
        assert_eq!(ran.out().trim(), "out");
        assert_eq!(ran.err().trim(), "err");
        assert_eq!(ran.code(), 4);
        assert!(!ran.success());
    }

    #[test]
    fn a_missing_program_is_reported() {
        let cmd = Command::new("definitely-not-a-program-xyz");
        assert!(matches!(run(cmd, Duration::from_secs(5)), Err(RunError::NotFound)));
    }

    #[test]
    fn a_slow_program_is_killed_at_the_deadline() {
        let mut cmd = Command::new("sleep");
        cmd.arg("30");
        let started = Instant::now();
        assert!(matches!(
            run(cmd, Duration::from_millis(200)),
            Err(RunError::Timeout(_))
        ));
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[cfg(unix)]
    #[test]
    fn timeout_kills_process_group_including_grandchildren() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("child.pid");
        let mut cmd = Command::new("sh");
        cmd.args(["-c", &format!("sleep 60 & echo $! > {}; wait", pidfile.display())]);
        let started = Instant::now();
        assert!(matches!(
            run(cmd, Duration::from_millis(300)),
            Err(RunError::Timeout(_))
        ));
        assert!(started.elapsed() < Duration::from_secs(5));
        let pid: i32 = std::fs::read_to_string(&pidfile)
            .expect("grandchild pidfile should be written")
            .trim()
            .parse()
            .expect("valid pid");
        // Allow init/subreaper a brief window to reap the killed grandchild.
        let wait_until = Instant::now() + Duration::from_secs(1);
        while nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok() && Instant::now() < wait_until {
            std::thread::sleep(Duration::from_millis(10));
        }
        let alive = nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok();
        assert!(
            !alive,
            "grandchild pid {pid} should have been killed with its process group"
        );
    }

    #[test]
    fn large_output_does_not_deadlock() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "head -c 300000 /dev/zero | tr '\\0' 'x'"]);
        let ran = run(cmd, Duration::from_secs(30)).unwrap();
        assert_eq!(ran.stdout.len(), 300_000);
    }

    #[test]
    fn bounded_output_caps_memory_without_deadlocking() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "head -c 200000 /dev/zero | tr '\\0' 'x'"]);
        let ran = run_bounded(cmd, Duration::from_secs(10), 1024).unwrap();
        assert!(ran.success());
        assert_eq!(ran.stdout.len(), 1024);
    }

    #[cfg(unix)]
    #[test]
    fn signal_exit_reports_negative_signal_number() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "kill -9 $$"]);
        let ran = run(cmd, Duration::from_secs(10)).unwrap();
        assert_eq!(ran.code(), -9);
    }

    #[test]
    fn huge_timeout_does_not_panic_on_checked_add() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo ok"]);
        let ran = run(cmd, Duration::MAX).unwrap();
        assert_eq!(ran.out().trim(), "ok");
    }

    #[test]
    fn git_env_is_stripped() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo ${GIT_DIR:-unset}"]);
        cmd.env("GIT_DIR", "/somewhere");
        strip_git_env(&mut cmd);
        let ran = run(cmd, Duration::from_secs(10)).unwrap();
        assert_eq!(ran.out().trim(), "unset");
    }

    #[test]
    fn which_finds_a_shell() {
        assert!(which("sh").is_some());
        assert_eq!(which("definitely-not-a-program-xyz"), None);
    }
}
