//! A login shell started ahead of the command it will run.
//!
//! `bash -lc` reads the login files every time, which takes 170 ms on an ordinary Ubuntu desktop (and far more with a
//! version manager in them) while the command itself often takes 3. The files must still run for every command: one may
//! have installed a tool that they add to `PATH`. So the next shell reads them while the model is thinking, and then
//! waits for its command.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

static CMD_SEQ: AtomicU64 = AtomicU64::new(0);

/// Takes the pipe off stdin, so that the login files and the command see the same empty input as ever.
const START: &str = r#"exec 3<&0 </dev/null; exec "$0" -lc "$1""#;
/// Waits for the command handoff paths (NUL-delimited) on fd 3, closes fd 3, appends login output to the claimed
/// output file, switches stdout/stderr there, and evaluates the command from its temp file on line 1.
/// When Drakon goes away instead, `read` hits EOF and the shell exits 0.
const WAIT: &str = r#"if IFS= read -r -d '' _drakon_out <&3 && IFS= read -r -d '' _drakon_log <&3 && IFS= read -r -d '' _drakon_cmd <&3; then exec 3<&-; { command -p cat -- "$_drakon_log" >> "$_drakon_out" 2>/dev/null || true; }; { command -p rm -f -- "$_drakon_log" || true; }; exec >> "$_drakon_out" 2>&1; exec 4< "$_drakon_cmd"; { command -p rm -f -- "$_drakon_cmd" || true; }; unset _drakon_out _drakon_log _drakon_cmd; eval "$(</dev/fd/4)" 4<&-; else exit 0; fi"#;

/// What a shell was started with. When any of it has changed since, the shell is not the one to run the command.
#[derive(PartialEq)]
struct Setting {
    env: BTreeMap<String, String>,
    cwd: PathBuf,
    /// The folder itself, which can be replaced under the same name.
    folder: Option<(u64, u64)>,
    login_files: Vec<Option<(SystemTime, u64)>>,
}

impl Setting {
    fn now(env: &BTreeMap<String, String>, cwd: &Path) -> Self {
        #[cfg(unix)]
        let folder = {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(cwd).ok().map(|m| (m.dev(), m.ino()))
        };
        #[cfg(not(unix))]
        let folder = None;
        let home = PathBuf::from(env.get("HOME").map(String::as_str).unwrap_or("/"));
        let login_files = ["/etc/profile", "/etc/profile.d"]
            .iter()
            .map(PathBuf::from)
            .chain(
                [".bash_profile", ".bash_login", ".profile", ".bashrc"]
                    .iter()
                    .map(|name| home.join(name)),
            )
            .map(|path| {
                std::fs::metadata(path)
                    .ok()
                    .and_then(|m| Some((m.modified().ok()?, m.len())))
            })
            .collect();
        Self {
            env: env.clone(),
            cwd: cwd.to_path_buf(),
            folder,
            login_files,
        }
    }
}

pub struct ReadyShell {
    /// None once the command runs or the shell is already reaped: the caller owns the process once claimed.
    child: Option<Child>,
    input: Option<ChildStdin>,
    path: PathBuf,
    claimed: bool,
    setting: Setting,
}

impl ReadyShell {
    /// Start one in the background. Its login output goes to *path* until a command claims it. None when that is not
    /// possible; the command then starts a shell of its own.
    pub fn start(bash: &str, env: &BTreeMap<String, String>, cwd: &Path, path: PathBuf) -> Option<Self> {
        if !cfg!(unix) {
            return None;
        }
        let setting = Setting::now(env, cwd);
        let output = File::create(&path).ok()?;
        let mut command = Command::new("sh");
        command
            .args(["-c", START, bash, WAIT])
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(output.try_clone().ok()?)
            .stderr(output)
            .env_clear()
            .envs(env);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let mut child = command.spawn().ok()?;
        let input = child.stdin.take();
        Some(Self {
            child: Some(child),
            input,
            path,
            claimed: false,
            setting,
        })
    }

    /// Run *command* in it, with the output in *outfile* after *header*. None when the shell no longer fits or is gone.
    pub fn run(mut self, command: &str, header: &str, outfile: &Path) -> Option<Child> {
        if self.setting != Setting::now(&self.setting.env, &self.setting.cwd) || command.contains('\0') {
            return None;
        }
        // The login files can end the shell. If already exited/reaped, clear `self.child` so Drop never kills a
        // reaped (and possibly reused) PID.
        match self.child.as_mut()?.try_wait() {
            Ok(None) => {}
            Ok(Some(_)) => {
                self.child = None;
                return None;
            }
            Err(_) => return None,
        }
        // Prepare outfile with header and a private temp file for the command text so we never rewrite the shell's
        // active login-output file in place or push large commands through the pipe (where a background process
        // inheriting fd 3 could keep the pipe open).
        if std::fs::write(outfile, header.as_bytes()).is_err() {
            return None;
        }
        let cmd_path = self.write_command_file(command).ok()?;
        let mut payload = Vec::new();
        payload.extend_from_slice(outfile.as_os_str().as_encoded_bytes());
        payload.push(0);
        payload.extend_from_slice(self.path.as_os_str().as_encoded_bytes());
        payload.push(0);
        payload.extend_from_slice(cmd_path.as_os_str().as_encoded_bytes());
        payload.push(0);
        let mut input = self.input.take()?;
        if input.write_all(&payload).is_err() {
            let _ = std::fs::remove_file(&cmd_path);
            let _ = std::fs::remove_file(outfile);
            return None;
        }
        drop(input);
        self.claimed = true;
        self.child.take()
    }

    fn write_command_file(&self, command: &str) -> std::io::Result<PathBuf> {
        let dir = self.path.parent().unwrap_or_else(|| Path::new("."));
        let seq = CMD_SEQ.fetch_add(1, Ordering::Relaxed);
        let cmd_path = dir.join(format!(".ready-cmd-{}-{seq}.sh", std::process::id()));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&cmd_path)?;
        f.write_all(command.as_bytes())?;
        Ok(cmd_path)
    }

    /// Whether it was started with this environment and folder.
    pub fn fits(&self, env: &BTreeMap<String, String>, cwd: &Path) -> bool {
        self.setting.env == *env && self.setting.cwd == cwd
    }
}

impl Drop for ReadyShell {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            if matches!(child.try_wait(), Ok(None)) {
                crate::agent::kill_group(child.id());
                let _ = child.wait();
            }
        }
        if !self.claimed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    struct Place {
        dir: tempfile::TempDir,
        env: BTreeMap<String, String>,
        bash: String,
    }

    impl Place {
        fn new(profile: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            for name in ["home", "work"] {
                std::fs::create_dir(dir.path().join(name)).unwrap();
            }
            std::fs::write(dir.path().join("home/.bash_profile"), profile).unwrap();
            let home = dir.path().join("home").to_string_lossy().into_owned();
            let env = BTreeMap::from([("HOME".into(), home), ("PATH".into(), std::env::var("PATH").unwrap())]);
            Self {
                dir,
                env,
                bash: crate::agent::which("bash").unwrap(),
            }
        }

        fn at(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        fn ready(&self) -> ReadyShell {
            ReadyShell::start(&self.bash, &self.env, &self.at("work"), self.at("next")).unwrap()
        }

        fn run(&self, shell: ReadyShell, command: &str) -> Option<(Option<i32>, String)> {
            let status = shell.run(command, "$ header\n", &self.at("out"))?.wait().unwrap();
            let text = std::fs::read_to_string(self.at("out")).unwrap();
            assert!(!self.at("next").exists());
            Some((
                status.code(),
                text.strip_prefix("$ header\n")
                    .expect("the header comes first")
                    .to_string(),
            ))
        }

        /// What `bash -lc` does with it.
        fn plain(&self, command: &str) -> (Option<i32>, String) {
            let file = File::create(self.at("plain")).unwrap();
            let status = Command::new(&self.bash)
                .args(["-lc", command])
                .current_dir(self.at("work"))
                .env_clear()
                .envs(&self.env)
                .stdin(Stdio::null())
                .stdout(file.try_clone().unwrap())
                .stderr(file)
                .status()
                .unwrap();
            (status.code(), std::fs::read_to_string(self.at("plain")).unwrap())
        }
    }

    const PROFILE: &str =
        "export ADDED=yes\nprivate=kept\nhelper() { echo \"helped $1\"; }\nshopt -s extglob\numask 027\n";

    #[test]
    fn a_command_runs_as_in_a_login_shell_of_its_own() {
        let place = Place::new(PROFILE);
        for command in [
            "echo out; echo err >&2; echo $ADDED $private; helper me; umask; pwd",
            "nosuchcommand\necho line $LINENO",
            "cat <<'X'\nit's \"quoted\" $HOME \\n ü\nX",
            "cat; echo nothing to read; [ -t 0 ] || echo no terminal",
            "echo \"$0 $# $SHLVL\"; shopt login_shell extglob; echo $-",
            "set -e; false; echo not reached",
            "trap 'echo bye' EXIT; exit 7",
            "exec echo replaced",
            "# only a comment",
            "",
        ] {
            assert_eq!(
                place.run(place.ready(), command).unwrap(),
                place.plain(command),
                "{command}"
            );
        }
        let (code, text) = place.run(place.ready(), "echo 'never closed").unwrap();
        // Bash 3.2, which macOS ships, ends with 1 for a syntax error inside eval and 2 for one in -c.
        let plain = place.plain("echo 'never closed").0;
        assert!(
            code == plain || (cfg!(target_os = "macos") && code == Some(1)),
            "{code:?} {plain:?}"
        );
        assert!(text.contains("unexpected EOF") && !text.contains("/dev/fd"), "{text}");
        let inherited = place.run(place.ready(), "cat /dev/fd/3 || echo no pipe").unwrap().1;
        assert!(
            inherited.ends_with("no pipe\n"),
            "the command has the pipe it came through: {inherited}"
        );
    }

    #[test]
    fn what_the_login_files_print_stays_before_the_command() {
        let place = Place::new("echo welcome\n");
        let shell = place.ready();
        let deadline = Instant::now() + Duration::from_secs(10);
        while std::fs::read(place.at("next")).unwrap().is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            place.run(shell, "echo hi").unwrap(),
            (Some(0), "welcome\nhi\n".to_string())
        );
        assert_eq!(
            place.run(place.ready(), "echo hi").unwrap(),
            (Some(0), "welcome\nhi\n".to_string()),
            "still starting"
        );
    }

    #[test]
    fn a_shell_from_before_a_change_is_not_used() {
        let place = Place::new(PROFILE);
        let shell = place.ready();
        std::fs::write(place.at("home/.bashrc"), "export NEW=1\n").unwrap();
        assert!(place.run(shell, "true").is_none(), "a login file appeared");

        let shell = place.ready();
        std::fs::rename(place.at("work"), place.at("old")).unwrap();
        std::fs::create_dir(place.at("work")).unwrap();
        assert!(place.run(shell, "true").is_none(), "another folder has the name now");

        let shell = place.ready();
        let mut env = place.env.clone();
        assert!(shell.fits(&env, &place.at("work")));
        env.insert("ADDED_LATER".into(), "1".into());
        assert!(!shell.fits(&env, &place.at("work")));
        assert!(!shell.fits(&place.env, &place.at("old")));
        drop(shell);
        assert!(!place.at("next").exists());
    }

    #[test]
    fn a_long_command_does_not_wait_for_slow_login_files() {
        let place = Place::new("sleep 2\n");
        let shell = place.ready();
        let command = format!("cat <<'X' | wc -c\n{}\nX", "x".repeat(300_000));
        let started = Instant::now();
        let mut child = shell.run(&command, "", &place.at("out")).unwrap();
        assert!(started.elapsed() < Duration::from_secs(1), "{:?}", started.elapsed());
        assert!(child.wait().unwrap().success());
        assert_eq!(std::fs::read_to_string(place.at("out")).unwrap().trim(), "300001");
    }

    #[test]
    fn an_unused_shell_ends_when_dropped_and_when_drakon_goes_away() {
        use nix::sys::signal::kill;
        use nix::unistd::Pid;
        let place = Place::new("sleep 30\n");
        let shell = place.ready();
        let pid = Pid::from_raw(shell.child.as_ref().unwrap().id() as i32);
        assert!(kill(pid, None).is_ok());
        drop(shell);
        assert!(kill(pid, None).is_err(), "the shell is still there");

        let place = Place::new("");
        let mut shell = place.ready();
        // What the system does with the pipe when Drakon is killed.
        shell.input = None;
        assert!(shell.child.as_mut().unwrap().wait().unwrap().success());
    }

    #[test]
    fn early_exiting_login_shell_returns_none_and_cleans_up_without_killing_reaped_pid() {
        let place = Place::new("exit 0\n");
        let shell = place.ready();
        // Wait for the login shell to exit on its own.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Some(child) = shell.child.as_ref() {
                let pid = nix::unistd::Pid::from_raw(child.id() as i32);
                if nix::sys::signal::kill(pid, None).is_err() {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        // Sleep a touch so the zombie is ready for try_wait.
        std::thread::sleep(Duration::from_millis(20));
        assert!(shell.run("echo hi", "$ header\n", &place.at("out")).is_none());
        assert!(!place.at("next").exists());
    }
}
