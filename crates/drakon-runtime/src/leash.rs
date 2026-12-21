//! Commands do not outlive the Drakon that runs them.
//!
//! A command has a process group of its own, so that a timeout or a cancel kills it with everything it started. What
//! ends Drakon itself therefore does not reach it: `kill`, a closed terminal, a crash, or another Drakon stopping the
//! `drakon -p` it runs. So one small shell per Drakon process, also in a group of its own, is told which commands are
//! running, and kills them when its input ends: that is when Drakon is gone, however it went. A job that a finished
//! command left in the background is not among them and keeps running.

use std::io::Write;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;

/// Reads `+ PID` when a command starts and `- PID` when it has ended.
const SCRIPT: &str = r#"held=
while read -r op pid; do
  case $op in
    +) held="$held $pid" ;;
    -) rest=; for p in $held; do [ "$p" = "$pid" ] || rest="$rest $p"; done; held=$rest ;;
  esac
done
for p in $held; do kill -s KILL -- "-$p"; done"#;

static KEEPER: Mutex<Option<Child>> = Mutex::new(None);

/// Holds a running command until dropped. Drop it as soon as the command has ended.
#[must_use]
pub struct Leash(u32);

/// Kill the process group *pid* if Drakon goes away before the returned value is dropped.
pub fn hold(pid: u32) -> Leash {
    // The second try starts a new shell, should something have ended the first.
    if !tell('+', pid) {
        tell('+', pid);
    }
    Leash(pid)
}

impl Drop for Leash {
    fn drop(&mut self) {
        tell('-', self.0);
    }
}

fn tell(op: char, pid: u32) -> bool {
    let mut keeper = KEEPER.lock().unwrap_or_else(|e| e.into_inner());
    if keeper.is_none() && op == '+' {
        *keeper = start().ok();
    }
    let told = keeper
        .as_mut()
        .and_then(|child| child.stdin.as_mut())
        .is_some_and(|input| input.write_all(format!("{op} {pid}\n").as_bytes()).is_ok());
    if !told {
        if let Some(mut gone) = keeper.take() {
            let _ = gone.kill();
            let _ = gone.wait();
        }
    }
    told
}

fn start() -> std::io::Result<Child> {
    let mut command = Command::new("sh");
    command
        .args(["-c", SCRIPT])
        .current_dir("/")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command.spawn()
}
