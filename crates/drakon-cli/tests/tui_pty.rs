#![cfg(unix)]

//! Real terminal coverage for the interactive CLI. The Python driver uses only the standard library's `pty` module;
//! each test gets an isolated home and project directory, and the CLI is started with no task so no provider is called.

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const DRIVER: &str = r#"
import fcntl, json, os, pty, select, signal, struct, subprocess, sys, termios, time

binary, mode = sys.argv[1:3]
commands = json.loads(os.environ['DRAKON_PTY_COMMANDS'])
master, slave = pty.openpty()
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 24, 80, 0, 0))
original = termios.tcgetattr(slave)
env = os.environ.copy()
def controlling_tty():
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)

args = [binary, '--no-project', '--inline' if mode == 'inline' else '--full-screen']
if os.environ.get('DRAKON_PTY_BANNER') != '1':
    args.append('-q')
child = subprocess.Popen(args, stdin=slave, stdout=slave, stderr=slave,
                         cwd=os.environ['DRAKON_PTY_CWD'], env=env,
                         close_fds=True, preexec_fn=controlling_tty)
os.close(slave)
captured = bytearray()
def drain(wait):
    end = time.monotonic() + wait
    while time.monotonic() < end:
        ready, _, _ = select.select([master], [], [], min(0.04, max(0, end-time.monotonic())))
        if ready:
            try: captured.extend(os.read(master, 65536))
            except OSError: return

drain(0.8)
for item in commands:
    time.sleep(item.get('wait', 0.12))
    payload = bytes.fromhex(item['hex'])
    os.write(master, payload)
    drain(0.16)
# Read while waiting: on macOS a process cannot finish exiting until its last terminal output has been read.
def exited(wait):
    end = time.monotonic() + wait
    while child.poll() is None and time.monotonic() < end:
        drain(0.05)
        time.sleep(0.01)
    return child.poll() is not None
if not exited(1.5):
    child.terminate()
    if not exited(1):
        child.kill()
        if not exited(5): sys.exit('the CLI did not exit after SIGKILL')
drain(0.3)
restored = termios.tcgetattr(master)
print(json.dumps({'code': child.returncode,
                  'restored': restored == original,
                  'output': captured.decode('utf-8', 'replace')}))
"#;

struct Fixture {
    root: PathBuf,
    cwd: PathBuf,
    home: PathBuf,
    binary: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("drakon-tui-pty-{name}-{}-{nonce}", std::process::id()));
        let cwd = root.join("project");
        let home = root.join("home");
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir_all(&home).unwrap();
        // Trust is recorded for the folder with links resolved (macOS keeps its temporary folder behind one).
        let cwd = cwd.canonicalize().unwrap();
        // Starting an interactive session asks for trust on first use. Pre-seed only this disposable project's
        // decision so the test never has to answer an unrelated prompt.
        let settings = serde_json::json!({ "projects": { cwd.to_string_lossy().as_ref(): "trusted" } });
        fs::write(home.join("config.json"), serde_json::to_vec(&settings).unwrap()).unwrap();
        let binary = binary().into();
        Self {
            root,
            cwd,
            home,
            binary,
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn run(name: &str, mode: &str, commands: &[(&str, f64)]) -> String {
    run_inner(name, mode, commands, true)
}

fn run_inner(name: &str, mode: &str, commands: &[(&str, f64)], expect_clean_exit: bool) -> String {
    run_with_banner(name, mode, commands, expect_clean_exit, false)
}

fn run_with_banner(name: &str, mode: &str, commands: &[(&str, f64)], expect_clean_exit: bool, banner: bool) -> String {
    drive(&Fixture::new(name), mode, commands, expect_clean_exit, banner)
}

fn drive(fixture: &Fixture, mode: &str, commands: &[(&str, f64)], expect_clean_exit: bool, banner: bool) -> String {
    let serialized: Vec<_> = commands
        .iter()
        .map(|(bytes, wait)| serde_json::json!({ "hex": bytes, "wait": wait }))
        .collect();
    let output = Command::new("python3")
        .arg("-c")
        .arg(DRIVER)
        .arg(&fixture.binary)
        .arg(mode)
        .env("DRAKON_HOME", &fixture.home)
        .env("DRAKON_PTY_CWD", &fixture.cwd)
        .env("DRAKON_PTY_BANNER", if banner { "1" } else { "0" })
        // Connected to something, or the session would open by asking what to connect.
        .env("OPENAI_API_KEY", "test")
        .env("TERM", "xterm-256color")
        .env_remove("NO_COLOR")
        .env("COLORFGBG", "15;0")
        .env("DRAKON_PTY_COMMANDS", serde_json::to_string(&serialized).unwrap())
        .env("HTTPS_PROXY", "http://127.0.0.1:9")
        .env("https_proxy", "http://127.0.0.1:9")
        .env("HTTP_PROXY", "http://127.0.0.1:9")
        .env("http_proxy", "http://127.0.0.1:9")
        .env("ALL_PROXY", "http://127.0.0.1:9")
        .env("all_proxy", "http://127.0.0.1:9")
        .env("NO_PROXY", "")
        .env("no_proxy", "")
        .output()
        .expect("Python 3 is required for Unix PTY integration tests");
    assert!(
        output.status.success(),
        "PTY driver failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!(
            "invalid PTY driver report ({err}): {}",
            String::from_utf8_lossy(&output.stdout)
        )
    });
    if expect_clean_exit {
        assert_eq!(
            report["code"],
            0,
            "CLI exited unexpectedly: {}",
            report["output"]
                .as_str()
                .unwrap_or_default()
                .chars()
                .take(1200)
                .collect::<String>()
        );
        assert_eq!(report["restored"], true, "CLI did not restore terminal modes");
    }
    report["output"].as_str().unwrap().to_owned()
}

fn binary() -> String {
    std::env::var("DRAKON_PTY_BIN").unwrap_or_else(|_| env!("CARGO_BIN_EXE_drakon").to_owned())
}

fn visible(output: &str) -> String {
    let mut clean = String::with_capacity(output.len());
    let mut chars = output.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.next() {
                Some('[') => {
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && chars.next() == Some('\\') {
                            break;
                        }
                    }
                }
                Some(_) | None => {}
            }
        } else if ch != '\r' {
            clean.push(ch);
        }
    }
    clean
}

fn cursor_rows_before(output: &str, text: &str) -> Vec<usize> {
    output
        .match_indices(text)
        .filter_map(|(index, _)| {
            let prefix = &output[..index];
            for (pos, _) in prefix.rmatch_indices("\x1b[") {
                let rest = &prefix[pos + 2..];
                let Some(end_offset) = rest.find(|c: char| ('@'..='~').contains(&c)) else {
                    continue;
                };
                if rest.as_bytes()[end_offset] != b'H' {
                    continue;
                }
                let params = &rest[..end_offset];
                if let Some(row) = params.split(';').next().and_then(|r| r.parse::<usize>().ok()) {
                    return Some(row);
                }
            }
            None
        })
        .collect()
}

#[test]
fn decodes_raw_alt_p_and_ctrl_r_and_ctrl_o_and_page_scroll_keys() {
    // Alt-P opens the model picker; Ctrl-R opens history; Ctrl-O toggles the expanded conversation. Esc closes each
    // overlay. Page navigation and wheel input must remain harmless on an empty transcript.
    let output = run(
        "shortcuts",
        "inline",
        &[
            ("1b70", 0.2), // raw Alt-P
            ("1b", 0.2),
            ("12", 0.2), // Ctrl-R
            ("1b", 0.2),
            ("0f", 0.2),                   // Ctrl-O
            ("1b5b357e", 0.1),             // PageUp
            ("1b5b367e", 0.1),             // PageDown
            ("1b5b3c36343b313b314d", 0.1), // SGR mouse wheel down
            ("04", 0.2),                   // Ctrl-D quits
        ],
    );
    let text = visible(&output);
    assert!(
        text.contains("model") || text.contains("Model"),
        "Alt-P did not open the model picker: {text}"
    );
    assert!(
        text.contains("history") || text.contains("History"),
        "Ctrl-R did not open history: {text}"
    );
}

#[test]
fn a_session_says_when_there_is_a_newer_release() {
    let mut fixture = Fixture::new("update");
    // Found today, so nobody is asked now.
    let checked = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    let found = |latest: &str| serde_json::json!({ "checked": checked, "latest": latest }).to_string();
    let quit = [("04", 0.2)];
    let seen = fixture.home.join("update.json");
    fs::write(&seen, found("9.8.7")).unwrap();
    let screen = visible(&drive(&fixture, "full", &quit, true, true));
    assert!(
        !screen.contains("9.8.7"),
        "a build in its own checkout is left alone: {screen}"
    );

    // Beside the build, so that the binary, a large file, is linked and not copied.
    let bin = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let installed = bin.path().join("bin/drakon");
    fs::create_dir(bin.path().join("bin")).unwrap();
    fs::hard_link(&fixture.binary, &installed).unwrap();
    fixture.binary = installed;
    let screen = visible(&drive(&fixture, "full", &quit, true, true));
    assert!(screen.contains("9.8.7") && screen.contains("drakon update"), "{screen}");

    fs::write(&seen, found(env!("CARGO_PKG_VERSION"))).unwrap();
    let screen = visible(&drive(&fixture, "full", &quit, true, true));
    assert!(!screen.contains("drakon update"), "nothing newer: {screen}");

    fs::write(&seen, found("9.8.7")).unwrap();
    let config = fixture.home.join("config.json");
    let mut settings: serde_json::Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    settings["update_check"] = false.into();
    fs::write(&config, settings.to_string()).unwrap();
    let screen = visible(&drive(&fixture, "full", &quit, true, true));
    assert!(!screen.contains("9.8.7"), "turned off: {screen}");
}

#[test]
fn welcome_rules_and_help_draw_in_a_real_terminal() {
    let output = run_with_banner(
        "reference-layout",
        "full",
        &[
            ("3f", 0.12), // ? shows the shortcuts below the composer.
            ("1b", 0.2),
            ("2f68656c700d", 0.2), // /help writes the commands into the transcript.
            ("04", 0.2),
        ],
        true,
        true,
    );
    let screen = visible(&output);
    assert!(screen.contains("Drakon  v"), "{screen}");
    assert!(screen.contains("Give the model full rein!"), "{screen}");
    // The logo: its horn tips, and the jaw.
    assert!(screen.contains("⠐⢶⣄⡀                ⢀⣠⡶⠂"), "{screen}");
    assert!(screen.contains("⠹⡶⠶⠶⢶⠏"), "{screen}");
    assert!(screen.contains(&"─".repeat(80)), "{screen}");
    assert!(output.contains("\x1b[38;2;96;108;107;49m"), "missing dark rule colour");
    assert!(
        output.contains("\x1b[38;2;84;214;201;49m"),
        "missing dark accent colour"
    );
    assert!(screen.contains("Ask anything · / commands · @ files"), "{screen}");
    assert!(screen.contains("mention a file"), "{screen}");
    assert!(
        screen.contains("Conversation") && screen.contains("Setup") && screen.contains("Keys"),
        "{screen}"
    );
    assert!(!screen.contains("Help · shortcuts & commands"), "{screen}");
}

#[test]
fn accepts_shift_enter_csi_u_alt_enter_and_ctrl_j_as_newlines() {
    // A broken newline decoder may submit the draft and start a provider turn. The driver bounds that turn and
    // terminates the CLI after capturing the rendered state; lifecycle tests separately check graceful restoration.
    let output = run_inner(
        "newline-keys",
        "inline",
        &[
            ("616263", 0.1),
            ("1b5b31333b3275", 0.2), // Shift-Enter, CSI-u
            ("646566", 0.1),
            ("1b0d", 0.2), // Alt-Enter
            ("676869", 0.1),
            ("0a", 0.2),  // Ctrl-J in raw mode
            ("03", 0.15), // Ctrl-C clears the non-empty composer
            ("04", 0.2),  // Ctrl-D quits cleanly
        ],
        true,
    );
    let text = visible(&output);
    let abc_rows = cursor_rows_before(&output, "abc");
    let def_rows = cursor_rows_before(&output, "def");
    let ghi_rows = cursor_rows_before(&output, "ghi");
    assert!(
        text.contains("abc") && text.contains("def") && text.contains("ghi"),
        "composer text was lost: {text}"
    );
    assert!(
        abc_rows.iter().any(|row| def_rows.iter().any(|other| row != other)),
        "Shift-Enter did not start a new composer row"
    );
    assert!(
        def_rows.iter().any(|row| ghi_rows.iter().any(|other| row != other)),
        "Alt-Enter or Ctrl-J did not start a new composer row"
    );
}

#[test]
fn preserves_utf8_split_between_terminal_reads_and_bracketed_paste_over_256_bytes() {
    let long = "paste-".to_owned() + &"0123456789".repeat(31) + "-end";
    let paste_hex = format!("1b5b3230307e{}1b5b3230317e", hex(long.as_bytes()));
    let output = run(
        "split-input",
        "inline",
        &[
            ("e2", 0.1), // first byte of the UTF-8 encoding of '€'
            ("82ac", 0.15),
            (&paste_hex, 0.2),
            ("03", 0.15), // Ctrl-C clears the non-empty composer
            ("04", 0.2),  // Ctrl-D quits cleanly
        ],
    );
    let text = visible(&output);
    assert!(text.contains('€'), "split UTF-8 input was lost or corrupted: {text}");
    let compact: String = text.chars().filter(|c| !c.is_whitespace() && *c != '│').collect();
    assert!(
        text.contains("Pasted text #1") || compact.contains(&long),
        "long bracketed paste was truncated: {text}"
    );
}

#[test]
fn full_screen_and_inline_modes_exit_with_terminal_restored() {
    let full = run("full-screen", "full", &[("04", 0.2)]);
    let inline = run("inline", "inline", &[("04", 0.2)]);
    assert!(
        full.contains("\x1b[?1049h"),
        "full-screen mode did not enter the alternate screen"
    );
    assert!(
        full.contains("\x1b[?1049l"),
        "full-screen mode did not leave the alternate screen"
    );
    assert!(
        !inline.contains("\x1b[?1049h"),
        "inline mode unexpectedly entered the alternate screen"
    );
}

#[test]
fn raw_ctrl_c_and_escape_are_delivered_as_keys() {
    // Ctrl-C in an empty composer is a two-press quit. A lone ESC is a key too and must not kill the terminal loop.
    run("ctrl-c", "inline", &[("03", 0.1), ("03", 0.2)]);
    run("escape", "inline", &[("1b", 0.1), ("04", 0.2)]);
}

#[test]
fn resize_updates_the_running_pty_and_keeps_the_ui_alive() {
    let fixture = Fixture::new("resize");
    let script = DRIVER.replace(
        "for item in commands:",
        "for item in commands:\n    if item.get('resize'):\n        fcntl.ioctl(master, termios.TIOCSWINSZ, struct.pack('HHHH', 36, 112, 0, 0))\n        os.kill(child.pid, signal.SIGWINCH)\n        drain(0.25)",
    );
    let commands = serde_json::json!([
        { "hex": "1b5b357e", "wait": 0.1, "resize": true },
        { "hex": "04", "wait": 0.2 }
    ]);
    let output = Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(binary())
        .arg("inline")
        .env("DRAKON_HOME", &fixture.home)
        .env("DRAKON_PTY_CWD", &fixture.cwd)
        .env("OPENAI_API_KEY", "test")
        .env("DRAKON_PTY_COMMANDS", commands.to_string())
        .env("HTTPS_PROXY", "http://127.0.0.1:9")
        .env("https_proxy", "http://127.0.0.1:9")
        .env("HTTP_PROXY", "http://127.0.0.1:9")
        .env("http_proxy", "http://127.0.0.1:9")
        .env("ALL_PROXY", "http://127.0.0.1:9")
        .env("all_proxy", "http://127.0.0.1:9")
        .env("NO_PROXY", "")
        .env("no_proxy", "")
        .output()
        .expect("Python 3 is required for Unix PTY integration tests");
    assert!(
        output.status.success(),
        "PTY driver failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["code"], 0, "CLI exited unexpectedly: {}", report["output"]);
    assert_eq!(
        report["restored"], true,
        "CLI did not restore terminal modes after resize"
    );
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[test]
fn sigterm_exits_and_restores_terminal_modes() {
    let fixture = Fixture::new("sigterm");
    let script = DRIVER.replace(
        "for item in commands:",
        "os.kill(child.pid, signal.SIGTERM)\nfor item in commands:",
    );
    let output = Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(binary())
        .arg("full")
        .env("DRAKON_HOME", &fixture.home)
        .env("DRAKON_PTY_CWD", &fixture.cwd)
        .env("DRAKON_PTY_COMMANDS", "[]")
        .env("HTTPS_PROXY", "http://127.0.0.1:9")
        .env("https_proxy", "http://127.0.0.1:9")
        .env("HTTP_PROXY", "http://127.0.0.1:9")
        .env("http_proxy", "http://127.0.0.1:9")
        .env("ALL_PROXY", "http://127.0.0.1:9")
        .env("all_proxy", "http://127.0.0.1:9")
        .env("NO_PROXY", "")
        .env("no_proxy", "")
        .output()
        .expect("Python 3 is required for Unix PTY integration tests");
    assert!(
        output.status.success(),
        "PTY driver failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        report["code"], 143,
        "SIGTERM did not exit with 143 (128 + SIGTERM): {}",
        report["output"]
    );
    assert_eq!(report["restored"], true, "SIGTERM did not restore terminal modes");
    assert!(
        report["output"].as_str().unwrap_or("").contains("\x1b[?1049l"),
        "SIGTERM did not leave the alternate screen"
    );
}

#[test]
fn a_status_line_command_is_drawn_above_the_footer_and_does_not_wake_the_terminal_while_unchanged() {
    let fixture = Fixture::new("status-line");
    let counter = fixture.root.join("status-count.txt");
    fs::write(&counter, "0").unwrap();
    let script = fixture.root.join("status.sh");
    fs::write(
        &script,
        format!(
            "p='{p}'; n=$(( $(cat \"$p\") + 1 )); echo $n > \"$p\"; cat >/dev/null; echo \"status-row\"",
            p = counter.display()
        ),
    )
    .unwrap();
    let settings: serde_json::Value =
        serde_json::from_slice(&fs::read(fixture.home.join("config.json")).unwrap()).unwrap();
    let mut settings = settings;
    settings["status_line"] = serde_json::json!({
        "command": format!("sh {}", script.display()),
        "timeout_s": 5,
        "refresh_s": 1
    });
    fs::write(fixture.home.join("config.json"), serde_json::to_vec(&settings).unwrap()).unwrap();
    let raw = drive(&fixture, "full", &[("04", 2.6)], true, false);
    let text = visible(&raw);
    assert!(text.contains("status-row"), "the status line was not drawn: {text}");
    // The status process can finish after the first paint. Compare cursor rows, not arrival order:
    // an unchanged footer need not be emitted again when the status result arrives.
    let row_of = |label: &str| {
        let (before, _) = raw
            .split_once(label)
            .unwrap_or_else(|| panic!("missing {label}: {text}"));
        let (cursor, _) = before.rsplit_once('H').unwrap();
        let (_, position) = cursor.rsplit_once("\x1b[").unwrap();
        position.split(';').next().unwrap().parse::<u16>().unwrap()
    };
    assert_eq!(row_of("status-row") + 2, row_of("CTX "), "{text}");
    // The idle refresh ran the command more than once but only drew when the line changed.
    let runs: usize = fs::read_to_string(&counter).unwrap().trim().parse().unwrap();
    assert!(runs >= 2, "idle refresh did not run the command again: {runs}");
    assert_eq!(
        raw.matches("status-row").count(),
        1,
        "an unchanged status line was redrawn"
    );
}

#[test]
fn the_status_line_command_runs_again_when_the_session_changes() {
    let fixture = Fixture::new("status-session");
    let seen = fixture.root.join("sessions.txt");
    let script = fixture.root.join("status.sh");
    fs::write(
        &script,
        format!(
            "sed 's/.*\"session\":\"\\([^\"]*\\)\".*/\\1/' | tee -a '{}'",
            seen.display()
        ),
    )
    .unwrap();
    let config = fixture.home.join("config.json");
    let mut settings: serde_json::Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    // No refresh_s: it runs on events only, so a second session in the file means /new was one.
    settings["status_line"] = serde_json::json!({ "command": format!("sh {}", script.display()) });
    fs::write(&config, serde_json::to_vec(&settings).unwrap()).unwrap();
    drive(
        &fixture,
        "full",
        &[(&hex(b"/new"), 0.4), ("0d", 0.2), ("04", 2.0)],
        true,
        false,
    );
    let text = fs::read_to_string(&seen).unwrap();
    let sessions: std::collections::BTreeSet<&str> = text.lines().collect();
    assert_eq!(sessions.len(), 2, "the first session and the one /new opened: {text:?}");
    assert!(
        sessions.iter().all(|id| !id.is_empty() && !id.contains('{')),
        "{text:?}"
    );
}

#[test]
fn footer_and_turn_stats_are_independent_persistent_display_settings() {
    let fixture = Fixture::new("footer-modes");
    let send = |text: &str| text.bytes().map(|b| format!("{b:02x}")).collect::<String>();
    let raw = drive(
        &fixture,
        "full",
        &[
            (&send("/footer minimal\r"), 0.12),
            (&send("/stats detailed\r"), 0.12),
            (&send("/stats invalid\r"), 0.12),
            ("04", 0.12),
        ],
        true,
        false,
    );
    let saved: serde_json::Value =
        serde_json::from_slice(&fs::read(fixture.home.join("config.json")).unwrap()).unwrap();
    assert_eq!(saved["footer_style"], "minimal");
    assert_eq!(saved["turn_stats"], "detailed");
    assert!(visible(&raw).contains("use one of:"));
}
