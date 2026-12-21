//! The interactive terminal session and the activity display shared with headless runs.
//!
//! The display is an observer on the runtime: it never changes what the model sees. What happened scrolls up as
//! items: your messages (`> …`), the model's replies (`● …`, rendered Markdown), each tool call as `● Bash(…)` with
//! its output under `⎿`, edits as coloured diffs, and the model's context edits. Interactively, the input area at
//! the bottom shows what the model is doing right now; Esc or Ctrl-C stops the turn and Ctrl-D quits.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::time::{Duration, Instant};

use drakon_runtime::RuntimeEvent;
use futures_util::stream::BoxStream;
use ratatui::crossterm::event::{Event as CrosstermEvent, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::Terminal;
use serde_json::{Map, Value};

use crate::composer::Composer;
use crate::dragon::Dragon;
use crate::markdown;
use crate::meter::{self, MeterKind, Slam};
use crate::stats::{FooterStyle, Receipt, TurnStats, Usage};
use crate::style::{fit, width, Palette, Theme};
use crate::tui::{self, History, InputArea, InputOutcome, InputScreen, Key, Row, ScreenLog};
use crate::Result;

// ---- text helpers ---------------------------------------------------------------------------------------------- #

fn needs_clean(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if (b < 0x20 && b != b'\n' && b != b'\t')
            || b == 0x7f
            || (b == 0xc2 && i + 1 < bytes.len() && (0x80..=0x9f).contains(&bytes[i + 1]))
        {
            return true;
        }
        i += 1;
    }
    false
}

/// Text from the model or a command with terminal control sequences removed: written raw, they act on the
/// terminal (clear the screen, move the cursor, set the clipboard) instead of being read. Newlines and tabs stay.
pub fn clean(text: &str) -> Cow<'_, str> {
    if !needs_clean(text) {
        return Cow::Borrowed(text);
    }
    static ESCAPES: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = ESCAPES.get_or_init(|| {
        regex::Regex::new(
            r"\x1b\[[0-9;?<>=]*[ -/]*[@-~]|\x1b[\]P_^X][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[\]P_^X][^\x07\x1b\n]*|\x1b[()][A-Z0-9]|[\x00-\x08\x0b-\x1f\x7f\u{0080}-\u{009f}]",
        )
        .expect("a valid pattern")
    });
    re.replace_all(text, "")
}

/// `n` as people read it: "512", "12.1K", "3.4M".
pub fn kfmt(n: f64) -> String {
    if n >= 1e6 {
        format!("{:.1}M", n / 1e6)
    } else if n >= 1e3 {
        format!("{:.1}K", n / 1e3)
    } else {
        format!("{}", n as i64)
    }
}

/// A file's size as people read it: "512 bytes", "12 KB", "3.4 MB".
pub fn size_text(n: usize) -> String {
    if n < 1024 {
        format!("{n} bytes")
    } else if n < 1024 * 1024 {
        format!("{} KB", n / 1024)
    } else {
        format!("{:.1} MB", n as f64 / 1024.0 / 1024.0)
    }
}

// ---- verbs ----------------------------------------------------------------------------------------------------- #

const IRREGULAR: &[(&str, &str)] = &[
    ("being", "was"),
    ("beginning", "began"),
    ("breaking", "broke"),
    ("bringing", "brought"),
    ("building", "built"),
    ("buying", "bought"),
    ("catching", "caught"),
    ("choosing", "chose"),
    ("coming", "came"),
    ("cutting", "cut"),
    ("dealing", "dealt"),
    ("digging", "dug"),
    ("doing", "did"),
    ("drawing", "drew"),
    ("feeling", "felt"),
    ("finding", "found"),
    ("getting", "got"),
    ("giving", "gave"),
    ("going", "went"),
    ("having", "had"),
    ("hitting", "hit"),
    ("holding", "held"),
    ("keeping", "kept"),
    ("knowing", "knew"),
    ("laying", "laid"),
    ("leading", "led"),
    ("leaving", "left"),
    ("letting", "let"),
    ("losing", "lost"),
    ("making", "made"),
    ("meaning", "meant"),
    ("meeting", "met"),
    ("paying", "paid"),
    ("putting", "put"),
    ("reading", "read"),
    ("running", "ran"),
    ("saying", "said"),
    ("seeing", "saw"),
    ("seeking", "sought"),
    ("selling", "sold"),
    ("sending", "sent"),
    ("setting", "set"),
    ("shooting", "shot"),
    ("showing", "showed"),
    ("sitting", "sat"),
    ("speaking", "spoke"),
    ("spending", "spent"),
    ("splitting", "split"),
    ("standing", "stood"),
    ("sticking", "stuck"),
    ("taking", "took"),
    ("teaching", "taught"),
    ("telling", "told"),
    ("thinking", "thought"),
    ("understanding", "understood"),
    ("winning", "won"),
    ("writing", "wrote"),
];

const NOT_VERBS: &[&str] = &[
    "anything",
    "billing",
    "ceiling",
    "evening",
    "everything",
    "morning",
    "nothing",
    "pricing",
    "something",
    "spring",
    "string",
    "thing",
    "things",
];

/// "Clarifying the task" -> "Clarified the task": a reasoning step's title once the step is over. Only a leading
/// -ing word changes (and one joined to it by "and" or "or"); anything else is left as it is.
pub fn past_tense(title: &str) -> String {
    let mut words: Vec<String> = title.split(' ').map(str::to_string).collect();
    let past = |word: &str| -> Option<String> {
        let low = word.to_lowercase();
        if !low.ends_with("ing")
            || low.chars().count() < 5
            || !low.chars().all(char::is_alphabetic)
            || NOT_VERBS.contains(&low.as_str())
        {
            return None;
        }
        let mut done = None;
        for prefix in ["", "re", "un", "over", "out", "mis", "under"] {
            if let Some(rest) = low.strip_prefix(prefix) {
                if let Some((_, irregular)) = IRREGULAR.iter().find(|(k, _)| *k == rest) {
                    done = Some(format!("{prefix}{irregular}"));
                    break;
                }
            }
        }
        let mut done = done.unwrap_or_else(|| {
            let stem = &low[..low.len() - 3];
            let last = stem.chars().last().unwrap_or(' ');
            let before_last = stem.chars().rev().nth(1).unwrap_or(' ');
            if last == 'y' && !"aeiou".contains(before_last) {
                format!("{}ied", &stem[..stem.len() - 1])
            } else if last == 'e' {
                format!("{stem}d")
            } else {
                format!("{stem}ed")
            }
        });
        if word.chars().next().map(char::is_uppercase).unwrap_or(false) {
            let mut chars = done.chars();
            done = match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => return Some(done),
            };
        }
        Some(done)
    };
    let Some(first) = words.first().cloned() else {
        return title.to_string();
    };
    let Some(done) = past(&first) else {
        return title.to_string();
    };
    words[0] = done;
    for i in 1..words.len().saturating_sub(1) {
        if words[i] == "and" || words[i] == "or" {
            if let Some(joined) = past(&words[i + 1].clone()) {
                words[i + 1] = joined;
            }
        }
    }
    words.join(" ")
}

// ---- context edits --------------------------------------------------------------------------------------------- #

fn number(data: &Map<String, Value>, key: &str) -> Option<f64> {
    data.get(key).and_then(|v| match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    })
}

/// What a context edit did, in tokens: "48.2K → ≈9.6K tokens (-80%)"; in items when no request has reported
/// usage yet.
pub fn edit_note(data: &Map<String, Value>) -> String {
    let t0 = number(data, "tokens_before").unwrap_or(0.0);
    let t1 = number(data, "tokens_after_est");
    let mut note = match (t0 > 0.0, t1) {
        (true, Some(t1)) => format!("{} → ≈{} tokens ({:+.0}%)", kfmt(t0), kfmt(t1), 100.0 * (t1 - t0) / t0),
        _ => format!(
            "{} → {} items",
            number(data, "before").unwrap_or(0.0) as i64,
            number(data, "after").unwrap_or(0.0) as i64
        ),
    };
    let images = number(data, "images_after").unwrap_or(0.0) - number(data, "images_before").unwrap_or(0.0);
    if images != 0.0 {
        note.push_str(&format!(
            " · {:+} image{}",
            images as i64,
            if images.abs() != 1.0 { "s" } else { "" }
        ));
    }
    note
}

/// The images a model put into its context to view them: "2 images · 1400×954, 1400×954".
pub fn viewed_note(viewed: &[Value]) -> String {
    let sizes: Vec<String> = viewed
        .iter()
        .map(|v| match v.get("w").and_then(|w| w.as_u64()) {
            Some(w) => format!("{}×{}", w, v.get("h").and_then(|h| h.as_u64()).unwrap_or(0)),
            None => format!("{} KB", v.get("kb").and_then(|k| k.as_u64()).unwrap_or(0)),
        })
        .collect();
    let mut shown = sizes.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
    if sizes.len() > 3 {
        shown.push_str(&format!(", +{}", sizes.len() - 3));
    }
    format!(
        "{} image{} · {}",
        viewed.len(),
        if viewed.len() != 1 { "s" } else { "" },
        shown
    )
}

/// A note about a compaction.
pub fn compaction_note(data: &Map<String, Value>) -> String {
    if let Some(error) = data.get("error").and_then(|e| e.as_str()) {
        return format!("Context compaction skipped: {error}");
    }
    let head = if data.get("fallback").and_then(|f| f.as_bool()).unwrap_or(false) {
        "Context nearly full, compacted as a fallback"
    } else {
        "Context compacted"
    };
    let before = number(data, "tokens_before").unwrap_or(0.0) as i64;
    let after = number(data, "estimated_tokens_after").unwrap_or(0.0) as i64;
    format!(
        "{head}: {} → ~{} tokens; original transcript archived",
        drakon_core::session::thousands(before),
        drakon_core::session::thousands(after)
    )
}

// ---- commands -------------------------------------------------------------------------------------------------- #

/// The commands as /help groups them; the `/` menu lists them in this order.
pub const COMMAND_GROUPS: &[(&str, &[(&str, &str)])] = &[
    (
        "Conversation",
        &[
            (
                "/diff",
                "file changes since your last message (/diff all: since the first; /diff PATH: one file)",
            ),
            ("/undo", "put the files back as they were before your last message"),
            (
                "/copy",
                "copy the model's last reply (/copy 2: the one before it; /copy code: a code block in it)",
            ),
            (
                "/fork",
                "copy this conversation into a new session and go on there (also /branch)",
            ),
            ("/context", "open the model's editable transcript in $EDITOR"),
            (
                "/thinking",
                "show the model's reasoning summaries (full) or leave them out",
            ),
        ],
    ),
    (
        "Session",
        &[
            ("/new", "start a new session in this directory"),
            ("/resume", "switch to an earlier session in this folder"),
            ("/rename", "give this session a title"),
            ("/status", "model, credentials and context of this session"),
            ("/quit", "leave (Ctrl-D also works)"),
        ],
    ),
    (
        "Model",
        &[
            ("/model", "switch the model, to one of any provider you connected"),
            ("/effort", "reasoning effort, among those the model takes"),
            ("/usage", "this session's tokens (and your ChatGPT plan's page)"),
        ],
    ),
    (
        "Setup",
        &[
            (
                "/login",
                "connect a provider: your ChatGPT plan, an API key or your own server",
            ),
            ("/logout", "disconnect a provider"),
            ("/mcp", "your MCP servers and their tools"),
            ("/skills", "the skills a new session here is told about"),
            ("/footer", "bottom bar: minimal, compact or detailed"),
            ("/stats", "per-turn statistics: off, compact or detailed"),
            ("/theme", "dark or light colours, or auto (the terminal's)"),
            ("/vim", "vim keys in the input, or back to the usual ones"),
            (
                "/mouse",
                "turn mouse capture off (the terminal selects) or back on (wheel scrolls, drag copies)",
            ),
            ("/help", "commands and keys"),
        ],
    ),
];

/// Every command, by name, in menu order.
pub fn commands() -> Vec<(&'static str, &'static str)> {
    COMMAND_GROUPS
        .iter()
        .flat_map(|(_, group)| group.iter().copied())
        .collect()
}

/// The command names.
pub fn command_names() -> Vec<&'static str> {
    commands().into_iter().map(|(name, _)| name).collect()
}

/// The commands that take something after them.
pub const NEEDS_ARG: &[&str] = &["/rename"];

/// The words other coding agents use for these, so that habit does not end in "no command"; not in the menu.
pub const ALIASES: &[(&str, &str)] = &[("/exit", "/quit"), ("/clear", "/new"), ("/branch", "/fork")];

/// The commands that can run while the model works.
pub const BUSY_OK: &[&str] = &[
    "/help",
    "/status",
    "/usage",
    "/thinking",
    "/footer",
    "/stats",
    "/theme",
    "/skills",
    "/diff",
    "/copy",
    "/quit",
    "/vim",
    "/mouse",
];

/// A command as it is read: its name (after aliases), its argument, and the line it stands for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedCommand {
    pub name: String,
    pub arg: String,
    pub line: String,
    /// Whether it is one of the interface's own commands (not a skill or a command of the person's).
    pub known: bool,
}

/// Read a line as a command, following the aliases; None when it is not a command line (a message).
pub fn parse_command(text: &str) -> Option<ParsedCommand> {
    if text.starts_with(char::is_whitespace) {
        return None;
    }
    let stripped = text.trim();
    if stripped.is_empty() {
        return None;
    }
    let mut name = stripped.split_whitespace().next().unwrap_or("").to_string();
    if !name.starts_with('/') || name == "/" {
        return None;
    }
    let mut line = stripped.to_string();
    if let Some((_, to)) = ALIASES.iter().find(|(from, _)| *from == name) {
        line = format!("{to}{}", &stripped[name.len()..]);
        name = to.to_string();
    }
    let known = command_names().contains(&name.as_str());
    let arg = line[name.len()..].trim().to_string();
    Some(ParsedCommand { name, arg, line, known })
}

/// Whether a line that is no command of the interface's is still worth a "did you mean": a bare word after `/`.
pub fn is_bare_command(name: &str) -> bool {
    static BARE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = BARE.get_or_init(|| regex::Regex::new(r"^/[a-z0-9_-]+$").expect("a valid pattern"));
    re.is_match(name)
}

/// The closest command to `word`, when one is close enough (a "did you mean" for a mistyped `/quitt`).
pub fn suggest_command(word: &str, names: &[&str]) -> Option<String> {
    let mut best: Option<(f64, &str)> = None;
    for name in names {
        let score = similarity(word, name);
        if score > 0.6 && best.map(|(b, _)| score > b).unwrap_or(true) {
            best = Some((score, name));
        }
    }
    best.map(|(_, name)| name.to_string())
}

/// What difflib's SequenceMatcher makes of two short strings, near enough: matching characters over the total,
/// with a shared run counted for more than scattered coincidences.
fn similarity(a: &str, b: &str) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let lcs = longest_common(a.len(), b.len(), |i, j| a[i] == b[j]);
    let mut run = 0;
    for i in 0..a.len() {
        for j in 0..b.len() {
            let mut n = 0;
            while i + n < a.len() && j + n < b.len() && a[i + n] == b[j + n] {
                n += 1;
            }
            run = run.max(n);
        }
    }
    let matching = lcs as f64 + run.saturating_sub(1) as f64;
    2.0 * matching / (a.len() + b.len()) as f64
}

fn longest_common(n: usize, m: usize, same: impl Fn(usize, usize) -> bool) -> usize {
    let mut previous = vec![0usize; m + 1];
    for i in 0..n {
        let mut current = vec![0usize; m + 1];
        for j in 0..m {
            current[j + 1] = if same(i, j) {
                previous[j] + 1
            } else {
                previous[j + 1].max(current[j])
            };
        }
        previous = current;
    }
    previous[m]
}

// ---- the thread's marks ---------------------------------------------------------------------------------------- #

/// The thread: a turn hangs off one vertical line; each step is a branch, the turn's receipt closes it.
pub const PIPE: &str = " │";
pub const BRANCH: &str = " ├─ ";
pub const CLOSE: &str = " ╰─ ";
/// Tool output and diffs, under the thread.
pub const INDENT: &str = " │    ";

// ---- commands run in a row ------------------------------------------------------------------------------------- #

/// One shell command and what came of it (None while it runs).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Call {
    pub command: String,
    pub args: Map<String, Value>,
    pub result: Option<String>,
}

/// The shell commands between two other things on the thread, shown as one summary line once they are done.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Commands {
    pub calls: Vec<Call>,
}

/// The result of a command the person stopped with Esc, which never sent one.
pub const STOPPED: &str = "[stopped]";

/// A bash result as (output, succeeded, status such as "2.0s" or "exit 1 · 2.0s").
pub fn bash_parts(result: &str) -> (String, bool, String) {
    let (body, tail) = match result.rfind('\n') {
        Some(at) => (&result[..at], &result[at + 1..]),
        None if result.starts_with('[') => ("", result),
        None => (result, ""),
    };
    if !tail.starts_with('[') {
        return (result.to_string(), false, "not run".to_string());
    }
    let ok = tail.starts_with("[exit 0");
    let parts: Vec<&str> = tail.trim_matches(['[', ']']).split(", ").collect();
    let status = parts[if ok { 1.min(parts.len()) } else { 0 }..].join(" · ");
    (body.to_string(), ok, status)
}

const SEARCH: &[&str] = &["grep", "rg", "ag", "ack", "find", "fd"];
const READ: &[&str] = &["cat", "head", "tail", "less", "more", "nl", "wc", "bat"];
const LIST: &[&str] = &["ls", "tree", "du", "exa", "eza"];

/// search, read, list or run, from the first command that is not a cd or an export. What writes a file is run.
pub fn command_kind(command: &str) -> &'static str {
    if writes(command) {
        return "run";
    }
    for segment in command.trim().split([';', '|', '\n', '&']) {
        let words: Vec<&str> = segment.split_whitespace().collect();
        if words.is_empty() || matches!(words[0], "cd" | "export" | "set" | "source" | "." | "pushd" | "popd") {
            continue;
        }
        if words.len() >= 2 && words[0] == "git" && words[1] == "grep" {
            return "search";
        }
        let first = words[0];
        return if SEARCH.contains(&first) {
            "search"
        } else if READ.contains(&first) {
            "read"
        } else if LIST.contains(&first) {
            "list"
        } else {
            "run"
        };
    }
    "run"
}

/// Whether a command writes a file (a redirect that is not to /dev/null, tee, sed -i, find -delete/-exec).
fn writes(command: &str) -> bool {
    let words: Vec<&str> = command.split_whitespace().collect();
    for (i, word) in words.iter().enumerate() {
        if *word == "tee" {
            return true;
        }
        if word.starts_with('>') && !word.starts_with(">&") {
            let target = word.trim_start_matches('>');
            let target = if target.is_empty() {
                words.get(i + 1).copied().unwrap_or("")
            } else {
                target
            };
            if !target.is_empty() && !target.starts_with("/dev/null") {
                return true;
            }
        }
        if word.starts_with("-i") && i > 0 && words[i - 1] == "sed" {
            return true;
        }
        if (*word == "-delete" || *word == "-exec") && words.first() == Some(&"find") {
            return true;
        }
    }
    false
}

/// How a kind of command is named: while it runs, once it did, one of them, many.
struct Kind {
    name: &'static str,
    doing: &'static str,
    did: &'static str,
    one: &'static str,
    many: &'static str,
}

/// The kinds of command, in the order they are named.
const KINDS: &[Kind] = &[
    Kind {
        name: "search",
        doing: "Searching for",
        did: "Searched for",
        one: "pattern",
        many: "patterns",
    },
    Kind {
        name: "read",
        doing: "Reading",
        did: "Read",
        one: "file",
        many: "files",
    },
    Kind {
        name: "list",
        doing: "Listing",
        did: "Listed",
        one: "directory",
        many: "directories",
    },
    Kind {
        name: "run",
        doing: "Running",
        did: "Ran",
        one: "shell command",
        many: "shell commands",
    },
];

/// "Read 2 files, ran 1 shell command", or while one runs "Reading 2 files, running 1 shell command…".
pub fn summary_text(commands: &[String], active: bool) -> String {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for c in commands {
        *counts.entry(command_kind(c)).or_default() += 1;
    }
    let mut out = String::new();
    for (i, kind) in KINDS.iter().filter(|kind| counts.contains_key(kind.name)).enumerate() {
        let verb = if active { kind.doing } else { kind.did };
        let n = counts[kind.name];
        if i == 0 {
            out.push_str(verb);
        } else {
            out.push_str(", ");
            let mut chars = verb.chars();
            if let Some(first) = chars.next() {
                out.extend(first.to_lowercase());
                out.push_str(chars.as_str());
            }
        }
        out.push(' ');
        out.push_str(&n.to_string());
        out.push(' ');
        out.push_str(if n == 1 { kind.one } else { kind.many });
    }
    if active {
        out.push('…');
    }
    out
}

/// The last `limit` lines of a command's output, where a failure says why; what is left out is counted first.
pub fn tail_lines(body: &str, limit: usize, hint: &str) -> Vec<String> {
    if limit == 0 {
        return Vec::new();
    }
    let lines: Vec<&str> = body.trim_end_matches('\n').lines().collect();
    if lines.len() <= limit {
        return lines.iter().map(|l| l.to_string()).collect();
    }
    let mut out = vec![format!("… +{} earlier lines{hint}", lines.len() - limit + 1)];
    out.extend(lines[lines.len() - (limit - 1)..].iter().map(|l| l.to_string()));
    out
}

// ---- the backend the app talks to ------------------------------------------------------------------------------ #

/// A future a backend method hands back, so the trait stays usable behind a `dyn`.
pub type BackendFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// What the interface asks of a session, since it owns none of it: the agent loop, the session's files, the
/// settings. `drakon-cli` implements it over the runtime and core crates; tests implement it with canned answers.
pub trait TuiBackend: Send + Sync {
    /// The model and effort, for the footer.
    fn model(&self) -> String;
    /// The share of the context window the last request used (0..1), or None before the first one.
    fn context_level(&self) -> Option<f64>;
    /// The turn's events, as they happen. The default is an empty turn.
    fn events(&self) -> BoxStream<'static, RuntimeEvent> {
        Box::pin(futures_util::stream::empty())
    }
    /// Send a message: the model starts a turn.
    fn submit(&self, message: String) -> BackendFuture<'_, Result<()>>;
    /// Stop the turn that is running.
    fn interrupt(&self) -> BackendFuture<'_, Result<()>>;
    /// Run a slash command. The ones that are a message to the model are [`TuiBackend::submit`] instead.
    fn slash(&self, name: String, arg: String) -> BackendFuture<'_, Result<SlashOutcome>>;
    /// Go back to before the last message: the transcript and the files. The message comes back, if there is one.
    fn rewind(&self) -> BackendFuture<'_, Result<Option<String>>>;
    /// The models to offer in the picker.
    fn models(&self) -> BackendFuture<'_, Result<Vec<Row>>>;
    /// Switch the model.
    fn set_model(&self, model: String) -> BackendFuture<'_, Result<()>>;
    /// The sessions to offer in the picker.
    fn sessions(&self) -> BackendFuture<'_, Result<Vec<Row>>>;
    /// Go on in another session.
    fn resume(&self, session: String) -> BackendFuture<'_, Result<()>>;
    /// Files matching a prefix, for the `@` menu.
    fn files(&self, prefix: String) -> BackendFuture<'_, Result<Vec<String>>>;
}

/// What a slash command did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SlashOutcome {
    Help,
    Status(Vec<(String, String, &'static str)>),
    Diff {
        files: Vec<Value>,
        patch: String,
        since: String,
    },
    /// Done, with a line to show.
    Said(String),
    /// Done, with lines each drawn with a role style (`dim`, `warn`, `err`, `ok`, `info`).
    Lines(Vec<(String, &'static str)>),
    /// Nothing to show.
    Silent,
    /// Leave.
    Quit,
    /// The text to put in the input (a message to the model, or one to correct).
    Prefill(String),
    /// A picker to open.
    Pick(Picker),
    /// Switch to another session (already opened by the backend): a new one, a fork, or a resume.
    ResetSession(String),
    /// A line to ask for, as connecting a provider does for its key.
    Ask(tui::TextModal),
    /// Start editing the session transcript in `$EDITOR`.
    EditContext,
    /// Copy text to the clipboard (already resolved); the line says what was copied.
    Copy(String, String),
    /// Confirm undoing the last checkpoint (`/undo`).
    ConfirmUndo,
    /// Reopen the session after `/new` or `/fork`, redrawing the banner.
    Banner,
}

/// A picker a command opens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Picker {
    pub title: String,
    pub rows: Vec<Row>,
    pub values: Vec<String>,
    /// What a row means: "model", "session", "theme", "effort", "thinking", "mcp", "resume", "undo".
    pub kind: &'static str,
    pub subtitle: String,
    pub initial: usize,
    pub typed: Option<(String, String)>,
    pub filterable: bool,
    pub actions: Vec<(char, String)>,
    pub keys: String,
}

impl Picker {
    pub fn new(title: impl Into<String>, rows: Vec<Row>, kind: &'static str) -> Self {
        Self {
            title: title.into(),
            rows,
            values: Vec::new(),
            kind,
            subtitle: String::new(),
            initial: 0,
            typed: None,
            filterable: true,
            actions: Vec::new(),
            keys: String::new(),
        }
    }

    pub fn values(mut self, values: Vec<String>) -> Self {
        self.values = values;
        self
    }

    pub fn subtitle(mut self, text: impl Into<String>) -> Self {
        self.subtitle = text.into();
        self
    }

    pub fn initial(mut self, at: usize) -> Self {
        self.initial = at;
        self
    }

    pub fn typed(mut self, label: impl Into<String>, detail: impl Into<String>) -> Self {
        self.typed = Some((label.into(), detail.into()));
        self
    }

    pub fn unfiltered(mut self) -> Self {
        self.filterable = false;
        self
    }

    pub fn action(mut self, key: char, name: impl Into<String>) -> Self {
        self.actions.push((key, name.into()));
        self
    }

    pub fn keys(mut self, keys: impl Into<String>) -> Self {
        self.keys = keys.into();
        self
    }
}

// ---- the renderer ---------------------------------------------------------------------------------------------- #

/// How the model's thinking shows: one line a step (its title in the past tense), the paragraph too, or nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Thinking {
    #[default]
    Titles,
    Full,
    Off,
}

impl Thinking {
    pub fn parse(name: &str) -> Self {
        match name {
            "full" => Thinking::Full,
            "off" => Thinking::Off,
            _ => Thinking::Titles,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Thinking::Titles => "titles",
            Thinking::Full => "full",
            Thinking::Off => "off",
        }
    }
}

/// A style by role, as the thread names them.
pub fn role_style(p: &Palette, role: &str) -> Style {
    let base = Style::default();
    match role {
        "rule" => base.fg(p.rule.to_color()),
        "dim" => base.fg(p.dim.to_color()),
        "accent" => base.fg(p.accent.to_color()),
        "accent.bold" => base.fg(p.accent.to_color()).add_modifier(Modifier::BOLD),
        "shell" => base.fg(p.shell.to_color()),
        "shell.bold" => base.fg(p.shell.to_color()).add_modifier(Modifier::BOLD),
        "ok" => base.fg(p.ok.to_color()),
        "err" => base.fg(p.err.to_color()),
        "warn" => base.fg(p.warn.to_color()),
        "bold" => base.add_modifier(Modifier::BOLD),
        "band" => base.bg(p.band.to_color()),
        "code" => base.fg(p.code.to_color()),
        "diff.add" => base.bg(p.add_bg.to_color()),
        "diff.del" => base.bg(p.del_bg.to_color()),
        "diff.add.sign" => base.fg(p.add.to_color()).bg(p.add_bg.to_color()),
        "diff.del.sign" => base.fg(p.del.to_color()).bg(p.del_bg.to_color()),
        "diff.hunk" => base.fg(p.accent.to_color()),
        "diff.file" => base.add_modifier(Modifier::BOLD),
        "title" => base.add_modifier(Modifier::BOLD),
        _ => base,
    }
}

/// One item of the conversation, as it is kept.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Entry {
    /// A message of yours, on a band across the width. The second field is the attachment labels shown under it
    /// (`[Image #1] shot.png · 12 KB`).
    User(String, Vec<String>),
    /// The model's reply, as Markdown. Subsequent blocks in the same reply keep `continuation: true`
    /// so completed paragraphs stay cached without re-parsing earlier blocks.
    Reply {
        text: String,
        continuation: bool,
    },
    /// A reasoning step, by its title.
    Thought(String),
    ThoughtBody(String),
    FoldedThought(String),
    /// A run of shell commands, folded into one line.
    Commands(Commands),
    /// A notice in the thread, with its role.
    Notice(String, &'static str),
    /// A slash command as it was typed.
    Command(String),
    /// A tool call, its header and the head of its result.
    Tool(String, Vec<String>),
    /// The turn's receipt, or what went wrong.
    Close(String, &'static str),
    Receipt(Receipt),
    /// A context edit.
    Edit(String),
    /// A line with no thread (between turns).
    Plain(String),
    /// A command's answer, indented under the thread, with a role style (`info`, `dim`, `warn`, `err`, `ok`).
    Info(String, &'static str),
    /// The welcome banner rows at the top of a clean page.
    Banner {
        model: String,
        extras: Vec<String>,
        directory: String,
    },
    Help(bool),
    Status(Vec<(String, String, &'static str)>, bool),
    Diff {
        files: Vec<Value>,
        patch: String,
        since: String,
        in_turn: bool,
    },
}

struct ToolTail {
    path: std::path::PathBuf,
    size: u64,
    modified: Option<std::time::SystemTime>,
    checked: Instant,
    lines: Vec<String>,
}

/// Shows what the agent does: a tool call is printed once it ends, with its outcome, while the input area shows
/// it running.
pub struct Renderer {
    pub palette: Palette,
    pub theme: Theme,
    pub width: usize,
    /// The terminal's height, which only decides whether the welcome's mark is drawn.
    height: usize,
    pub thinking: Thinking,
    pub turn_stats: TurnStats,
    entries: Vec<Entry>,
    // The prefix before this index has already been laid out in the viewport.
    dirty: usize,
    /// "text" or "reasoning" while streamed lines are in progress.
    open: Option<&'static str>,
    partial: String,
    md: Vec<String>,
    fence: bool,
    in_reply: bool,
    summary: String,
    summary_shown: usize,
    title: Option<String>,
    printed: bool,
    in_turn: bool,
    /// thinking | writing | tool, for the live activity line.
    pub phase: Option<&'static str>,
    pub phase_t0: Instant,
    pub tool: Option<(String, Map<String, Value>)>,
    group: Option<Commands>,
    /// Where the group's summary line sits in the entries.
    group_at: Option<usize>,
    /// Where the turn's first entry is: what a retry takes back.
    call_state: Option<usize>,
    stream_chars: usize,
    retrying: Option<String>,
    retry_until: Option<Instant>,
    heard: bool,
    /// Why the last model call was cut off and started again.
    pub last_retry: Option<String>,
    /// Who is waited for, by its host name (e.g. `127.0.0.1:4000`), shown in the connection-refused retry.
    pub server: String,
    /// In the interactive conversation, thinking is left out unless `thinking` is Full (as Python's `live`).
    pub live: bool,
    /// Ctrl-O on the full screen: every command shown whole, with its output.
    pub expanded: bool,
    /// Where a running bash command's output is being written (for the live tail and ctrl+o).
    pub tool_file: Option<std::path::PathBuf>,
    tail_cache: Option<ToolTail>,
}

impl Renderer {
    pub fn new(palette: Palette, width: usize) -> Self {
        Self {
            theme: if palette.is_dark() { Theme::Dark } else { Theme::Light },
            palette,
            width,
            height: 24,
            thinking: Thinking::Titles,
            turn_stats: TurnStats::Compact,
            entries: Vec::new(),
            dirty: 0,
            open: None,
            partial: String::new(),
            md: Vec::new(),
            fence: false,
            in_reply: false,
            summary: String::new(),
            summary_shown: 0,
            title: None,
            printed: false,
            in_turn: false,
            phase: None,
            phase_t0: Instant::now(),
            tool: None,
            group: None,
            group_at: None,
            call_state: None,
            stream_chars: 0,
            retrying: None,
            retry_until: None,
            heard: false,
            last_retry: None,
            server: "the server".to_string(),
            live: false,
            expanded: false,
            tool_file: None,
            tail_cache: None,
        }
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn set_width(&mut self, width: usize) {
        if self.width != width {
            self.dirty = 0;
        }
        self.width = width;
    }

    /// Take the terminal's height. True when the welcome is drawn differently at it, so the log needs a new layout.
    fn set_height(&mut self, height: usize) -> bool {
        let before = crate::brand::fits(self.width, self.height);
        self.height = height;
        let changed = crate::brand::fits(self.width, height) != before;
        if changed {
            self.dirty = 0;
        }
        changed
    }

    pub fn stream_chars(&self) -> usize {
        self.stream_chars
    }

    pub fn retrying(&self) -> Option<&str> {
        self.retrying.as_deref()
    }

    pub fn in_turn(&self) -> bool {
        self.in_turn
    }

    /// What the model is doing right now, for the activity line: the reasoning step under way by its title, else
    /// writing, running a command, or thinking. A call tried again counts down to its next attempt and says why; a
    /// call nothing has come back for yet says it waits for the server.
    pub fn doing(&self, now: Instant) -> String {
        if let Some((name, _)) = &self.tool {
            if name == "bash" {
                return "Running".to_string();
            }
        }
        if let Some(reason) = &self.retrying {
            let left = self
                .retry_until
                .map(|until| until.saturating_duration_since(now).as_secs_f64().ceil() as i64)
                .unwrap_or(0);
            return if left > 0 {
                format!("Retrying in {left}s · {reason}")
            } else {
                format!("Retrying now · {reason}")
            };
        }
        if self.phase == Some("thinking") && !self.heard && now.duration_since(self.phase_t0).as_secs_f64() > 5.0 {
            return format!("Waiting for {} to answer", self.server);
        }
        match &self.title {
            Some(title) => title.clone(),
            None => match self.phase {
                Some("writing") => "Writing".to_string(),
                _ => "Thinking".to_string(),
            },
        }
    }

    fn push(&mut self, entry: Entry) -> usize {
        self.entries.push(entry);
        self.printed = true;
        self.entries.len() - 1
    }

    fn gap(&mut self) {
        self.gap_kind("", false);
    }

    fn gap_kind(&mut self, kind: &str, aside: bool) {
        let running_group = aside
            && self
                .group
                .as_ref()
                .is_some_and(|g| g.calls.iter().any(|c| c.result.is_none()));
        if !running_group {
            self.end_group();
        }
        if kind != "reply" {
            self.in_reply = false;
        }
        if self.printed {
            self.push(Entry::Plain(if self.in_turn {
                PIPE.to_string()
            } else {
                String::new()
            }));
        }
        self.printed = true;
    }

    fn close_line(&mut self) {
        if let Some(open) = self.open.take() {
            if !self.partial.is_empty() {
                let partial = std::mem::take(&mut self.partial);
                self.emit(&partial, open);
            }
        }
        self.flush_md();
    }

    fn flush_md(&mut self) {
        if self.md.is_empty() {
            return;
        }
        let text = self.md.join("\n");
        self.md.clear();
        self.fence = false;
        self.reply(&text);
    }

    fn reply(&mut self, text: &str) {
        if self.in_reply {
            self.push(Entry::Reply {
                text: text.to_string(),
                continuation: true,
            });
            return;
        }
        self.gap_kind("reply", false);
        self.in_reply = true;
        self.push(Entry::Reply {
            text: text.to_string(),
            continuation: false,
        });
    }

    /// Streamed text is shown a line at a time, as each line completes.
    pub fn write(&mut self, text: &str, kind: &'static str) {
        if self.open != Some(kind) {
            self.close_line();
            self.open = Some(kind);
        }
        if kind == "text" {
            self.phase = Some("writing");
        }
        self.partial.push_str(text);
        while let Some(at) = self.partial.find('\n') {
            let line: String = self.partial.drain(..=at).collect();
            let line = line.trim_end_matches('\n').to_string();
            self.emit(&line, kind);
        }
    }

    /// Reply text is rendered as Markdown a block at a time: at a blank line, or when a code fence closes.
    fn emit(&mut self, line: &str, kind: &'static str) {
        if kind == "reasoning" {
            self.flush_md();
            if !line.trim().is_empty() {
                self.push(Entry::ThoughtBody(clean(line).into_owned()));
            }
            return;
        }
        let stripped = line.trim();
        if stripped.starts_with("```") || stripped.starts_with("~~~") {
            self.md.push(line.to_string());
            self.fence = !self.fence;
            if !self.fence {
                self.flush_md();
            }
        } else if self.fence {
            self.md.push(line.to_string());
        } else if stripped.is_empty() {
            self.flush_md();
        } else {
            self.md.push(line.to_string());
        }
    }

    fn find_title(&mut self, final_step: bool) {
        if self.title.is_some() {
            return;
        }
        let trimmed = self.summary.trim_start();
        if let Some(rest) = trimmed.strip_prefix("**") {
            if let Some(end) = rest.find("**") {
                self.title = Some(rest[..end].trim().to_string());
                self.summary_shown = self.summary.find("**").unwrap_or(0) + end + 4;
                return;
            }
        }
        if final_step {
            let first = self.summary.trim().lines().next().unwrap_or("");
            if !first.trim().is_empty() {
                self.title = Some(first.chars().take(100).collect());
                let at = self.summary.find(first).unwrap_or(0);
                self.summary_shown = at + first.len();
            }
        }
    }

    /// A reasoning step has ended: titles mode leaves one line in the past tense, full mode adds the paragraph, off
    /// shows nothing. A step cut short keeps its -ing title.
    pub fn settle(&mut self, finished: bool) {
        self.find_title(true);
        let title = self.title.take();
        let body = self.summary[self.summary_shown.min(self.summary.len())..]
            .trim()
            .to_string();
        self.summary.clear();
        self.summary_shown = 0;
        let Some(title) = title else { return };
        if self.thinking == Thinking::Off {
            return;
        }
        self.close_line();
        let shown = if finished { past_tense(&title) } else { title };
        if self.live && self.thinking == Thinking::Titles {
            self.push(Entry::FoldedThought(clean(&format!("{shown}\n{body}")).into_owned()));
            return;
        }
        self.gap_kind("reasoning", false);
        self.push(Entry::Thought(clean(&shown).into_owned()));
        if self.thinking == Thinking::Full {
            for line in body.lines() {
                if !line.trim().is_empty() {
                    self.push(Entry::ThoughtBody(clean(line).into_owned()));
                }
            }
        }
    }

    /// A message you sent.
    pub fn user(&mut self, text: &str) {
        self.user_with_attachments(text, &[]);
    }

    /// A message you sent, with its attachment labels shown under it.
    pub fn user_with_attachments(&mut self, text: &str, attachments: &[String]) {
        self.close_line();
        self.gap();
        let lines: Vec<&str> = text.lines().collect();
        let lines: Vec<String> = if lines.len() > 12 {
            // the end stays in sight: a question asked after a long paste is there
            let mut shown: Vec<String> = lines[..6].iter().map(|l| clean(l).into_owned()).collect();
            shown.push(format!("… {} more lines", lines.len() - 9));
            shown.extend(lines[lines.len() - 3..].iter().map(|l| clean(l).into_owned()));
            shown
        } else {
            lines.iter().map(|l| clean(l).into_owned()).collect()
        };
        let body = lines.join("\n");
        let labels: Vec<String> = attachments.iter().map(|l| clean(l).into_owned()).collect();
        self.push(Entry::User(body, labels));
        self.in_turn = true;
    }

    /// A slash command as it was typed (not the start of a turn).
    pub fn command(&mut self, text: &str) {
        self.close_line();
        self.gap_kind("command", true);
        self.push(Entry::Command(clean(text).into_owned()));
    }

    /// A run of your own commands, with what it printed.
    pub fn shell(&mut self, command: &str, rc: i32, output: &str) {
        self.gap();
        let mut lines: Vec<String> = output.trim_end_matches('\n').lines().map(|l| l.to_string()).collect();
        if lines.is_empty() {
            lines.push("(no output)".to_string());
        }
        if rc != 0 {
            lines.push(format!("exit {rc}"));
        }
        self.push(Entry::Tool(format!(" ! {command}"), lines));
    }

    /// A command's answer.
    pub fn info(&mut self, text: &str) {
        self.info_styled(text, "info");
    }

    /// A command's answer with a role style (`dim`, `warn`, `err`, `ok`).
    pub fn info_styled(&mut self, text: &str, kind: &'static str) {
        self.close_line();
        self.push(Entry::Info(clean(text).into_owned(), kind));
    }

    /// The welcome banner rows at the top of a clean page.
    pub fn banner(&mut self, model: &str, extras: Vec<String>, directory: &str) {
        self.close_line();
        self.gap();
        self.push(Entry::Banner {
            model: clean(model).into_owned(),
            extras: extras.iter().map(|extra| clean(extra).into_owned()).collect(),
            directory: clean(directory).into_owned(),
        });
    }

    pub fn help(&mut self) {
        self.close_line();
        self.push(Entry::Help(self.in_turn));
    }

    pub fn status(&mut self, rows: Vec<(String, String, &'static str)>) {
        self.close_line();
        let rows = rows
            .into_iter()
            .map(|(label, text, role)| (clean(&label).into_owned(), clean(&text).into_owned(), role))
            .collect();
        self.push(Entry::Status(rows, self.in_turn));
    }

    pub fn diff(&mut self, files: Vec<Value>, patch: String, since: String) {
        self.close_line();
        self.push(Entry::Diff {
            files,
            patch,
            since,
            in_turn: self.in_turn,
        });
    }

    /// Forget the whole conversation (a new session on the screen): entries are cleared and the banner is redrawn.
    pub fn reset(&mut self) {
        self.entries.clear();
        self.dirty = 0;
        self.tail_cache = None;
        self.open = None;
        self.partial.clear();
        self.md.clear();
        self.fence = false;
        self.in_reply = false;
        self.summary.clear();
        self.summary_shown = 0;
        self.title = None;
        self.printed = false;
        self.in_turn = false;
        self.phase = None;
        self.tool = None;
        self.group = None;
        self.group_at = None;
        self.call_state = None;
        self.stream_chars = 0;
        self.retrying = None;
        self.retry_until = None;
        self.heard = false;
        self.last_retry = None;
        self.tool_file = None;
    }

    pub fn notice(&mut self, text: &str, kind: &'static str) {
        self.close_line();
        self.gap_kind("notice", true);
        self.push(Entry::Notice(clean(text).into_owned(), kind));
    }

    pub fn interrupted(&mut self) {
        if let Some(group) = self.group.as_mut() {
            if let Some(last) = group.calls.last_mut() {
                if last.result.is_none() {
                    last.result = Some(STOPPED.to_string());
                }
            }
        }
        self.end_group();
        self.settle(false);
        self.close_turn("Interrupted · tell the model what to do instead", "err");
    }

    /// Close the thread with its receipt (or how the turn ended): `✓ Worked for 2s` in dim, or a failure in err.
    pub fn close_turn(&mut self, text: &str, kind: &'static str) {
        self.close_entry(Entry::Close(text.to_string(), if kind == "ok" { "dim" } else { kind }));
    }

    fn close_entry(&mut self, entry: Entry) {
        self.tool = None;
        self.tool_file = None;
        self.tail_cache = None;
        self.phase = None;
        self.stream_chars = 0;
        self.retrying = None;
        self.retry_until = None;
        self.summary.clear();
        self.summary_shown = 0;
        self.title = None;
        self.call_state = None;
        self.heard = false;
        self.end_group();
        self.close_line();
        if !matches!(entry, Entry::Receipt(_)) {
            self.gap_kind("done", false);
        }
        self.in_reply = false;
        self.push(entry);
        self.in_turn = false;
        self.group = None;
        self.group_at = None;
    }

    /// The header of a tool call: `$ command` for bash, `Name(args)` otherwise.
    pub fn header_parts(&self, name: &str, args: &Map<String, Value>, mut room: usize) -> Vec<(String, String)> {
        if name == "bash" {
            let command = clean(args.get("command").and_then(|c| c.as_str()).unwrap_or(""));
            let lines: Vec<&str> = command.trim().lines().collect();
            let first = lines.first().copied().unwrap_or("");
            let mut notes: Vec<(String, String)> = Vec::new();
            if lines.len() > 1 {
                notes.push((
                    "dim".to_string(),
                    format!(" +{} line{}", lines.len() - 1, if lines.len() > 2 { "s" } else { "" }),
                ));
            }
            if let Some(timeout) = args.get("timeout_s").and_then(|v| v.as_f64()) {
                if timeout > 0.0 {
                    notes.push(("dim".to_string(), format!(" · timeout {}", tui::duration(timeout))));
                }
            }
            room = room.saturating_sub(2 + notes.iter().map(|(_, t)| t.chars().count()).sum::<usize>());
            let mut out = vec![("shell".to_string(), "$ ".to_string())];
            out.push((String::new(), fit(first, room.max(12))));
            out.extend(notes);
            return out;
        }
        let shown = fit(
            &clean(&Value::Object(args.clone()).to_string()),
            room.saturating_sub(name.chars().count() + 2).max(12),
        );
        vec![
            ("bold".to_string(), name.to_string()),
            (String::new(), format!("({shown})")),
        ]
    }

    /// A branch of the thread: the tool call, and on its right what came of it. On a very wide terminal the right
    /// edge is taken as column 110, so the outcome stays within sight of the call.
    pub fn header(&self, name: &str, args: &Map<String, Value>, meta: Option<&str>) -> String {
        let edge = self.width.min(110).saturating_sub(1);
        let room = edge
            .saturating_sub(width(BRANCH))
            .saturating_sub(meta.map(|m| width(m) + 2).unwrap_or(0));
        let mut out = BRANCH.to_string();
        for (_, piece) in self.header_parts(name, args, room) {
            out.push_str(&piece);
        }
        if let Some(meta) = meta {
            let used = width(&out);
            out.push_str(&" ".repeat(2.max(edge.saturating_sub(used + width(meta)))));
            out.push_str(meta);
        }
        out
    }

    pub fn tool_start(&mut self, name: &str, args: &Map<String, Value>) {
        self.close_line();
        self.tool = Some((name.to_string(), args.clone()));
        self.phase = Some("tool");
        self.stream_chars = 0;
        self.phase_t0 = Instant::now();
        if name == "bash" {
            if self.group.is_none() {
                self.gap();
                self.group = Some(Commands::default());
                let at = self.push(Entry::Commands(Commands::default()));
                self.group_at = Some(at);
            }
            let group = self.group.as_mut().expect("just made");
            group.calls.push(Call {
                command: args.get("command").and_then(|c| c.as_str()).unwrap_or("").to_string(),
                args: args.clone(),
                result: None,
            });
            self.refresh_group();
        }
    }

    fn refresh_group(&mut self) {
        let (Some(group), Some(at)) = (self.group.clone(), self.group_at) else {
            return;
        };
        if at < self.entries.len() {
            self.dirty = self.dirty.min(at);
            self.entries[at] = Entry::Commands(group);
        }
    }

    pub fn tool_end(&mut self, name: &str, args: &Map<String, Value>, result: &str) {
        self.tool = None;
        self.tail_cache = None;
        self.phase = Some("thinking");
        self.phase_t0 = Instant::now();
        self.heard = true;
        if name == "bash" {
            if let Some(group) = self.group.as_mut() {
                if let Some(running) = group.calls.iter_mut().find(|c| c.result.is_none()) {
                    running.result = Some(result.to_string());
                }
                self.refresh_group();
                return;
            }
            let (body, ok, status) = bash_parts(result);
            let head = self.header(name, args, Some(&status));
            let mut lines: Vec<String> = body.trim_end_matches('\n').lines().map(|l| l.to_string()).collect();
            if lines.is_empty() {
                lines.push("(no output)".to_string());
            }
            let keep = 6;
            if lines.len() > keep && ok {
                let head_n = keep / 2;
                let tail_n = keep - keep / 2 - 1;
                let more = format!("… +{} lines (ctrl+o for all of it)", lines.len() - head_n - tail_n);
                let mut folded = lines[..head_n].to_vec();
                folded.push(more);
                folded.extend(lines[lines.len() - tail_n..].to_vec());
                lines = folded;
            }
            self.gap_kind("tool", false);
            self.push(Entry::Tool(head, lines));
        } else {
            let lines: Vec<String> = if result.trim().is_empty() {
                Vec::new()
            } else {
                result.lines().take(3).map(|l| l.to_string()).collect()
            };
            let head = self.header(name, args, None);
            self.gap_kind("tool", false);
            self.push(Entry::Tool(head, lines));
        }
    }

    /// The run of commands is over: it stays one summary line.
    fn end_group(&mut self) {
        if self.group.is_some() {
            self.refresh_group();
        }
        self.group = None;
        self.group_at = None;
    }

    fn cached_tail(&self, limit: usize) -> &[String] {
        let Some(tail) = &self.tail_cache else { return &[] };
        &tail.lines[tail.lines.len().saturating_sub(limit)..]
    }

    // Animation frames are much more frequent than preview updates. Keep the lines in one place and
    // invalidate the expanded log only when the output changes, not whenever the spinner ticks.
    fn refresh_tail(&mut self) -> bool {
        let Some(path) = &self.tool_file else {
            return self.tail_cache.take().is_some();
        };
        let checked = Instant::now();
        let cached = self.tail_cache.as_mut().filter(|tail| tail.path == *path);
        if cached
            .as_ref()
            .is_some_and(|tail| checked.duration_since(tail.checked) < Duration::from_millis(200))
        {
            return false;
        }
        let Ok(meta) = path.metadata() else {
            return self.tail_cache.take().is_some();
        };
        let size = meta.len();
        let modified = meta.modified().ok();
        if let Some(tail) = cached {
            tail.checked = checked;
            if tail.size == size && tail.modified == modified {
                return false;
            }
        }
        use std::io::{Read, Seek, SeekFrom};
        let mut buf = Vec::new();
        let Ok(mut file) = std::fs::File::open(path) else {
            return self.tail_cache.take().is_some();
        };
        if file.seek(SeekFrom::Start(size.saturating_sub(16384))).is_err()
            || file.take(16384).read_to_end(&mut buf).is_err()
        {
            return self.tail_cache.take().is_some();
        }
        let decoded = String::from_utf8_lossy(&buf);
        let mut text = decoded.as_ref();
        if size <= 16384 {
            if let Some((_, args)) = &self.tool {
                let cmd = args.get("command").and_then(Value::as_str).unwrap_or("");
                text = text.strip_prefix(&format!("$ {cmd}\n")).unwrap_or(text);
            }
        }
        let lines = text
            .trim_end_matches('\n')
            .replace("\r\n", "\n")
            .split('\n')
            .map(|l| l.rsplit('\r').next().unwrap_or(l))
            .filter(|l| !l.trim().is_empty())
            .map(str::to_string)
            .collect();
        self.tail_cache = Some(ToolTail {
            path: path.clone(),
            size,
            modified,
            checked,
            lines,
        });
        true
    }

    /// The shell run as plain text, using the same layout as the interactive transcript.
    #[cfg(test)]
    pub(crate) fn group_text(&self, group: &Commands) -> String {
        let mut lines = Vec::new();
        self.render_calls(group, &mut lines);
        lines
            .iter()
            .map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The receipt of a successful turn: `✓ Worked for 2s`.
    #[cfg(test)]
    pub(crate) fn worked_for(&mut self, elapsed_s: f64) {
        self.close_turn(&format!("✓ Worked for {}", tui::duration(elapsed_s)), "ok");
    }

    /// A context edit, as the stage's closing line reads.
    pub fn context_edit(&mut self, data: &Map<String, Value>) {
        self.close_line();
        self.gap_kind("edit", false);
        let you = data.get("when").and_then(|w| w.as_str()) == Some("between turns");
        let label = if you {
            "You edited the context"
        } else {
            "The model edited its own context"
        };
        self.push(Entry::Edit(format!(" ◆ {label} · {}", edit_note(data))));
    }

    /// A transcript edit that only put images in, as a branch of the thread like a tool call.
    pub fn images_viewed(&mut self, data: &Map<String, Value>) {
        self.close_line();
        self.gap_kind("tool", false);
        let viewed = data
            .get("viewed")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let t0 = number(data, "tokens_before").unwrap_or(0.0);
        let t1 = number(data, "tokens_after_est");
        let meta = match (t0 > 0.0, t1) {
            (true, Some(t1)) => Some(format!(
                "≈{}{} tokens",
                if t1 >= t0 { '+' } else { '-' },
                kfmt((t1 - t0).abs())
            )),
            _ => None,
        };
        let head = self.header("view_image", &Map::new(), meta.as_deref());
        self.push(Entry::Tool(
            format!("{head} ◉ Viewed {}", viewed_note(&viewed)),
            Vec::new(),
        ));
    }

    fn rollback_call(&mut self) -> bool {
        self.stream_chars = 0;
        let mut streamed = self.open.is_some() || !self.md.is_empty();
        self.partial.clear();
        self.open = None;
        self.md.clear();
        self.fence = false;
        self.summary.clear();
        self.summary_shown = 0;
        self.title = None;
        if let Some(mark) = self.call_state {
            self.entries.truncate(mark);
            self.dirty = self.dirty.min(mark);
            if self.group_at.is_some_and(|at| at >= mark) {
                self.group = None;
                self.group_at = None;
            }
            self.tool = None;
            self.tool_file = None;
            self.tail_cache = None;
            self.in_reply = false;
            self.printed = !self.entries.is_empty();
            streamed = false;
        }
        streamed
    }

    /// A retry: what the failed attempt had streamed comes off, and what was printed for the turn is taken back.
    pub fn retry(&mut self, data: &Map<String, Value>) {
        let streamed = self.rollback_call();
        let reason = data.get("reason").and_then(|r| r.as_str()).unwrap_or("");
        let status = match data.get("status").and_then(|s| s.as_u64()) {
            Some(status) => format!("HTTP {status}"),
            None if reason.contains("cut") => "connection cut".to_string(),
            None if reason.contains("refused") => "connection refused".to_string(),
            None if reason.contains("answer") || reason.contains("reach") => "no answer".to_string(),
            None if reason.is_empty() => "failed".to_string(),
            None => reason.to_string(),
        };
        let mut detail = data.get("detail").and_then(|d| d.as_str()).unwrap_or("").to_string();
        if reason.contains("refused") && data.get("status").is_none() {
            detail = format!("is the server running at {}?", self.server);
        }
        let mut said = if detail.is_empty() {
            status
        } else {
            format!("{status}: {detail}")
        };
        if data
            .get("waiting_for_network")
            .map(drakon_core::home::Truthy::is_truthy)
            .unwrap_or(false)
        {
            said = format!("Waiting for network · {said}");
        }
        let attempt = data.get("attempt").and_then(|a| a.as_u64()).unwrap_or(1);
        let layer = data.get("layer").and_then(|l| l.as_str()).unwrap_or("stream");
        match data.get("max_retries").and_then(|m| m.as_u64()) {
            Some(maximum) => said.push_str(&format!(" · {layer} retry {attempt}/{maximum}")),
            None => said.push_str(&format!(" · attempt {}", attempt + 1)),
        }
        self.last_retry = Some(said.clone());
        self.retrying = Some(said);
        let raw_wait = data.get("wait_s").and_then(|w| w.as_f64()).unwrap_or(0.0);
        let wait = if raw_wait.is_finite() {
            raw_wait.clamp(0.0, 86_400.0)
        } else {
            0.0
        };
        self.retry_until = Instant::now().checked_add(Duration::from_secs_f64(wait));
        if streamed {
            self.push(Entry::Notice(
                "The reply was cut off; it starts again below.".to_string(),
                "dim",
            ));
        }
    }

    /// A transport fallback notice (WebSockets -> HTTPS): shown once, with no retry count.
    pub fn transport_fallback(&mut self, data: &Map<String, Value>) {
        let message = data.get("message").and_then(|m| m.as_str()).unwrap_or("");
        let detail = data.get("detail").and_then(|d| d.as_str()).unwrap_or("");
        let retry = data.get("retry").and_then(|r| r.as_object());
        let streamed = self.rollback_call();
        self.retrying = None;
        self.retry_until = None;
        let reason = retry
            .and_then(|r| r.get("reason"))
            .and_then(|r| r.as_str())
            .unwrap_or(message);
        let mut status = if reason.is_empty() {
            "failed".to_string()
        } else {
            reason.to_string()
        };
        if let Some(code) = retry.and_then(|r| r.get("status")).and_then(|s| s.as_u64()) {
            status = format!("HTTP {code}");
        }
        let mut said = if detail.is_empty() {
            status
        } else {
            format!("{status}: {detail}")
        };
        if retry
            .and_then(|r| r.get("waiting_for_network"))
            .map(drakon_core::home::Truthy::is_truthy)
            .unwrap_or(false)
        {
            said = format!("Waiting for network · {said}");
        }
        self.last_retry = Some(said.clone());
        self.notice(&said, "warn");
        if streamed {
            self.notice("The reply was cut off; it starts again below.", "dim");
        }
    }

    /// One runtime event.
    pub fn handle(&mut self, event: &RuntimeEvent) {
        let data = &event.data;
        match event.kind.as_str() {
            "model_call" => {
                self.stream_chars = 0;
                self.settle(true);
                self.in_reply = false;
                self.retrying = None;
                self.retry_until = None;
                self.heard = false;
                self.phase = Some("thinking");
                self.phase_t0 = Instant::now();
                self.call_state = Some(self.entries.len());
            }
            "retry" => self.retry(data),
            "transport_fallback" => self.transport_fallback(data),
            "stream" => {
                self.retrying = None;
                self.retry_until = None;
                self.heard = true;
                let name = data.get("event").and_then(|e| e.as_str()).unwrap_or("");
                let inner = data.get("data");
                match name {
                    "response.output_text.delta" => {
                        self.settle(true);
                        let delta = inner
                            .and_then(|d| d.get("delta"))
                            .and_then(|d| d.as_str())
                            .unwrap_or("");
                        self.stream_chars += delta.chars().count();
                        self.write(delta, "text");
                    }
                    "response.reasoning_summary_part.added" => {
                        self.settle(true);
                    }
                    "response.reasoning_summary_text.delta" => {
                        let delta = inner
                            .and_then(|d| d.get("delta"))
                            .and_then(|d| d.as_str())
                            .unwrap_or("");
                        self.stream_chars += delta.chars().count();
                        self.summary.push_str(delta);
                        self.find_title(false);
                    }
                    "response.reasoning_summary_part.done" => self.find_title(true),
                    "response.output_item.done" | "response.completed" => {
                        self.settle(true);
                        if self.open.is_some() {
                            self.close_line();
                        }
                    }
                    _ => {}
                }
            }
            "tool_start" => {
                self.settle(true);
                let name = data.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string();
                let args = data
                    .get("args")
                    .and_then(|a| a.as_object())
                    .cloned()
                    .unwrap_or_default();
                self.tool_file = data
                    .get("output")
                    .and_then(|o| o.as_str())
                    .filter(|s| !s.is_empty())
                    .map(std::path::PathBuf::from);
                self.tail_cache = None;
                self.tool_start(&name, &args);
            }
            "tool_end" => {
                let name = data.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string();
                let args = data
                    .get("args")
                    .and_then(|a| a.as_object())
                    .cloned()
                    .unwrap_or_default();
                self.tool_file = None;
                self.tail_cache = None;
                let result = data
                    .get("result")
                    .map(|r| match r {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    })
                    .unwrap_or_default();
                self.tool_end(&name, &args, &result);
            }
            "compaction" | "compaction_failed" => {
                let note = compaction_note(data);
                let kind = if data.get("error").is_some() { "warn" } else { "dim" };
                self.notice(&note, kind);
            }
            "transcript_edit" => {
                if data.get("viewed").map(|v| !v.is_null()).unwrap_or(false) {
                    self.images_viewed(data);
                } else {
                    self.context_edit(data);
                }
            }
            "delivered" => {
                let text = data.get("text").and_then(|t| t.as_str()).unwrap_or("").to_string();
                let images = data
                    .get("images")
                    .and_then(|v| v.as_array())
                    .map(|a| a.len())
                    .unwrap_or(0);
                if images > 0 {
                    let label = format!("{images} image{}", if images == 1 { "" } else { "s" });
                    self.user_with_attachments(&text, &[label]);
                } else {
                    self.user(&text);
                }
            }
            "turn_end" | "done" => {
                self.close_line();
                self.in_turn = false;
            }
            _ => {}
        }
    }

    /// The Markdown of a reply as terminal lines, at the width.
    pub fn reply_lines(&self, text: &str) -> Vec<Line<'static>> {
        let room = self.width.saturating_sub(width(BRANCH)).max(1);
        markdown::render(text, room, &self.palette)
    }

    pub fn lines(&self) -> Vec<Line<'static>> {
        let mut out = Vec::new();
        for entry in &self.entries {
            self.render_entry(entry, &mut out);
        }
        self.render_pending(&mut out);
        out
    }

    fn render_pending(&self, out: &mut Vec<Line<'static>>) {
        let reply_partial = if self.open == Some("text") {
            self.partial.as_str()
        } else {
            ""
        };
        if !self.md.is_empty() || !reply_partial.is_empty() {
            let mut block = self.md.join("\n");
            if !block.is_empty() && !reply_partial.is_empty() {
                block.push('\n');
            }
            block.push_str(reply_partial);
            self.render_entry(
                &Entry::Reply {
                    text: block,
                    continuation: self.in_reply,
                },
                out,
            );
        }
        let show_thinking = (self.expanded || self.thinking == Thinking::Full) && self.thinking != Thinking::Off;
        if self.open == Some("reasoning") && !self.partial.trim().is_empty() && show_thinking {
            self.render_entry(&Entry::ThoughtBody(clean(&self.partial).into_owned()), out);
        }
        if !self.summary.is_empty() && show_thinking {
            self.render_entry(&Entry::ThoughtBody(clean(&self.summary).into_owned()), out);
        }
    }

    fn render_entry(&self, entry: &Entry, out: &mut Vec<Line<'static>>) {
        let p = &self.palette;
        let style = |kind| role_style(p, kind);
        let room = self.width.max(1);
        let mut wrapped = |prefix: &'static str, text: &str, body: Style| {
            for part in crate::style::wrap_text(&clean(text), room.saturating_sub(width(prefix))) {
                out.push(Line::from(vec![
                    Span::styled(prefix, style("rule")),
                    Span::styled(part, body),
                ]));
            }
        };
        match entry {
            Entry::User(text, labels) => {
                let band = style("band");
                let room = room.saturating_sub(3);
                let body = crate::style::wrap_text(text, room.max(1));
                let attachments = labels
                    .iter()
                    .flat_map(|label| crate::style::wrap_text(&format!("⎿  {label}"), room.max(1)));
                for (i, (line, body_style)) in body
                    .into_iter()
                    .map(|line| (line, style("bold")))
                    .chain(attachments.map(|line| (line, style("dim"))))
                    .enumerate()
                {
                    out.push(
                        Line::from(vec![
                            Span::styled(if i == 0 { " › " } else { "   " }, style("accent.bold")),
                            Span::styled(crate::style::pad(&line, room), body_style),
                        ])
                        .style(band),
                    );
                }
            }
            Entry::Reply { text, continuation } => {
                let rendered = self.reply_lines(text);
                if rendered.is_empty() {
                    return;
                }
                if *continuation {
                    out.push(Line::styled(" │  ", style("rule")));
                }
                for (i, mut line) in rendered.into_iter().enumerate() {
                    let lead = if !*continuation && i == 0 { BRANCH } else { " │  " };
                    line.spans.insert(0, Span::styled(lead, style("rule")));
                    out.push(line);
                }
            }
            Entry::FoldedThought(_) if !self.expanded => {}
            Entry::Thought(text) => wrapped(" ◇ ", text, Style::default()),
            Entry::ThoughtBody(text) => wrapped(" │ ", text, style("dim").add_modifier(Modifier::ITALIC)),
            Entry::FoldedThought(text) => {
                let (title, body) = text.split_once('\n').unwrap_or((text, ""));
                wrapped(" ◇ ", title, Style::default());
                if !body.is_empty() {
                    wrapped(" │ ", body, style("dim").add_modifier(Modifier::ITALIC));
                }
            }
            Entry::Commands(group) => self.render_calls(group, out),
            Entry::Notice(text, kind) => wrapped(" │ ", text, style(kind)),
            Entry::Command(text) => {
                for (i, line) in crate::style::wrap_text(text, room.saturating_sub(3))
                    .into_iter()
                    .enumerate()
                {
                    out.push(Line::from(vec![
                        Span::styled(if i == 0 { " › " } else { "   " }, style("accent.bold")),
                        Span::raw(line),
                    ]));
                }
            }
            Entry::Tool(head, lines) => {
                out.push(Line::styled(fit(&clean(head), room), style("shell")));
                let limit = if self.expanded { 500 } else { 8 };
                for line in lines.iter().take(limit) {
                    out.push(Line::styled(
                        format!("{INDENT}{}", fit(&clean(line), room.saturating_sub(width(INDENT)))),
                        style("dim"),
                    ));
                }
                if lines.len() > limit {
                    out.push(Line::styled(
                        format!("{INDENT}… {} more lines", lines.len() - limit),
                        style("dim"),
                    ));
                }
            }
            Entry::Receipt(receipt) => {
                if self.turn_stats != TurnStats::Off {
                    out.push(Line::styled(PIPE, style("rule")));
                    receipt.render(room, self.expanded || self.turn_stats == TurnStats::Detailed, p, out);
                }
            }
            Entry::Close(text, kind) => {
                if let Some(rest) = text.strip_prefix("✓ ") {
                    let body_room = room.saturating_sub(width(CLOSE) + 2);
                    for (i, part) in crate::style::wrap_text(&clean(rest), body_room).into_iter().enumerate() {
                        let mut spans = vec![Span::styled(if i == 0 { CLOSE } else { "    " }, style("rule"))];
                        if i == 0 {
                            spans.push(Span::styled("✓ ", style("ok")));
                        } else {
                            spans.push(Span::raw("  "));
                        }
                        spans.push(Span::styled(part, style(kind)));
                        out.push(Line::from(spans));
                    }
                } else {
                    wrapped(CLOSE, text, style(kind));
                }
            }
            Entry::Edit(text) => wrapped("  ", text, style("accent")),
            Entry::Plain(text) => out.push(Line::styled(clean(text).into_owned(), style("rule"))),
            Entry::Info(text, kind) => wrapped("  ", text, style(kind)),
            Entry::Banner {
                model,
                extras,
                directory,
            } => {
                let drawn = crate::brand::fits(room, self.height) && std::env::var("TERM").as_deref() != Ok("dumb");
                let gap = if drawn { crate::brand::WIDTH + 5 } else { 2 };
                let available = room.saturating_sub(gap + 1);
                let mut extras = extras.as_slice();
                let mut about = model.clone();
                while !extras.is_empty() {
                    let line = format!("{model} · {}", extras.join(" · "));
                    if width(&line) <= available {
                        about = line;
                        break;
                    }
                    extras = &extras[..extras.len() - 1];
                }
                let directory_width = width(directory);
                let directory = if directory_width > available && available > 0 {
                    format!(
                        "…{}",
                        crate::style::cells(directory, directory_width - available + 1, directory_width)
                    )
                } else {
                    fit(directory, available)
                };
                let lines = vec![
                    Line::styled(fit(&about, available), style("dim")),
                    Line::styled(directory, style("dim")),
                ];
                out.extend(crate::brand::banner(p, drakon_runtime::VERSION, lines, drawn));
            }
            Entry::Help(in_turn) => self.render_help(*in_turn, out),
            Entry::Diff {
                files,
                patch,
                since,
                in_turn,
            } => {
                self.render_diff(files, patch, since, *in_turn, out);
            }
            Entry::Status(rows, in_turn) => {
                let lead = if *in_turn { " │  " } else { "  " };
                let label_width = rows.iter().map(|(label, _, _)| width(label)).max().unwrap_or(0) + 3;
                let available = room.saturating_sub(width(lead) + label_width).max(1);
                for (label, body, kind) in rows {
                    let parts = if label == "Session" {
                        vec![fit(body, available)]
                    } else {
                        crate::style::wrap_text(body, available)
                    };
                    for (i, line) in parts.into_iter().enumerate() {
                        out.push(Line::from(vec![
                            Span::styled(lead, style("rule")),
                            Span::styled(
                                crate::style::pad(if i == 0 { label } else { "" }, label_width),
                                style("dim"),
                            ),
                            Span::styled(line, style(kind)),
                        ]));
                    }
                }
            }
        }
    }

    fn render_diff(&self, files: &[Value], patch: &str, since: &str, in_turn: bool, out: &mut Vec<Line<'static>>) {
        let style = |kind| role_style(&self.palette, kind);
        let lead = if in_turn { " │  " } else { "  " };
        let prefix = || Span::styled(lead, style("rule"));
        let room = self.width.saturating_sub(width(lead));
        let count = |file: &Value, field: &str| file.get(field).and_then(Value::as_i64).unwrap_or(0);
        let added: i64 = files.iter().map(|file| count(file, "added")).sum();
        let removed: i64 = files.iter().map(|file| count(file, "deleted")).sum();
        let plural = if files.len() == 1 { "" } else { "s" };
        let header = format!("{} file{plural} changed {} · ", files.len(), clean(since));
        out.push(Line::from(vec![
            prefix(),
            Span::styled(header, style("dim")),
            Span::styled(format!("+{added}"), style("ok")),
            Span::raw(" "),
            Span::styled(format!("−{removed}"), style("err")),
        ]));
        fn file_name(file: &Value) -> Cow<'_, str> {
            clean(file.get("path").and_then(Value::as_str).unwrap_or(""))
        }
        let column_width = files
            .iter()
            .map(|file| width(&file_name(file)))
            .max()
            .unwrap_or(0)
            .min(room.saturating_sub(22).max(20));
        let change = |number: i64, sign: char| {
            if number == 0 {
                String::new()
            } else {
                format!("{sign}{number}")
            }
        };
        for file in files {
            let mark = file.get("status").and_then(Value::as_str).unwrap_or("M");
            let mark_style = match mark {
                "A" => "ok",
                "D" => "err",
                _ => "warn",
            };
            let binary = file.get("binary") == Some(&Value::Bool(true));
            out.push(Line::from(vec![
                prefix(),
                Span::styled(clean(mark).into_owned(), style(mark_style)),
                Span::raw(format!(
                    "  {}  ",
                    crate::style::pad(&fit(&file_name(file), column_width), column_width)
                )),
                Span::styled(
                    if binary {
                        "binary".into()
                    } else {
                        change(count(file, "added"), '+')
                    },
                    style("ok"),
                ),
                Span::raw("  "),
                Span::styled(change(count(file, "deleted"), '−'), style("err")),
            ]));
        }
        const DIFF_LIMIT: usize = 400;
        let mut shown = 0;
        for line in patch.lines() {
            if line.starts_with("diff --git ") {
                let name = line.split_once(" b/").map(|(_, name)| name).unwrap_or(line);
                out.push(Line::from(prefix()));
                out.push(Line::from(vec![
                    prefix(),
                    Span::styled(fit(&clean(name), room), style("diff.file")),
                ]));
                continue;
            }
            if [
                "index ",
                "--- ",
                "+++ ",
                "new file mode",
                "deleted file mode",
                "old mode",
                "new mode",
                "similarity index",
            ]
            .iter()
            .any(|marker| line.starts_with(marker))
            {
                continue;
            }
            shown += 1;
            if shown > DIFF_LIMIT {
                let left = patch
                    .lines()
                    .filter(|line| line.starts_with(['+', '-', ' ', '@']))
                    .count()
                    .saturating_sub(DIFF_LIMIT)
                    .max(1);
                out.push(Line::from(vec![
                    prefix(),
                    Span::styled(
                        format!("… about {left} more lines · /diff PATH shows one file or folder"),
                        style("dim"),
                    ),
                ]));
                break;
            }
            let text = fit(&clean(line).replace('\t', "    "), room);
            let mut spans = vec![prefix()];
            if let Some(sign) = text.chars().next().filter(|sign| *sign == '+' || *sign == '-') {
                let (role, sign_role) = if sign == '+' {
                    ("diff.add", "diff.add.sign")
                } else {
                    ("diff.del", "diff.del.sign")
                };
                spans.push(Span::styled(sign.to_string(), style(sign_role)));
                spans.push(Span::styled(
                    crate::style::pad(&text[1..], room.saturating_sub(1)),
                    style(role),
                ));
            } else {
                let role = if line.starts_with("@@") {
                    "diff.hunk"
                } else if line.starts_with('\\') || line.starts_with("Binary") {
                    "dim"
                } else {
                    ""
                };
                spans.push(Span::styled(text, style(role)));
            }
            out.push(Line::from(spans));
        }
    }

    fn render_help(&self, in_turn: bool, out: &mut Vec<Line<'static>>) {
        let p = &self.palette;
        let lead = if in_turn { " │  " } else { "  " };
        let prefix = || Span::styled(lead, role_style(p, "rule"));
        let command_width = commands().iter().map(|(cmd, _)| width(cmd)).max().unwrap_or(0) + 5;
        let room = self.width.saturating_sub(width(lead));
        let description_width = room.saturating_sub(command_width + 2).max(1);
        for (i, (group, commands)) in COMMAND_GROUPS.iter().enumerate() {
            if i > 0 {
                out.push(Line::from(prefix()));
            }
            out.push(Line::from(vec![prefix(), Span::styled(*group, role_style(p, "title"))]));
            for (name, description) in *commands {
                for (i, part) in crate::style::wrap_text(description, description_width)
                    .into_iter()
                    .enumerate()
                {
                    let label = if i == 0 { format!("  {name}") } else { String::new() };
                    out.push(Line::from(vec![
                        prefix(),
                        Span::styled(crate::style::pad(&label, command_width), role_style(p, "accent")),
                        Span::styled(part, role_style(p, "dim")),
                    ]));
                }
            }
        }
        out.push(Line::from(prefix()));
        out.push(Line::from(vec![prefix(), Span::styled("Keys", role_style(p, "title"))]));
        let mut keys = tui::SHORTCUTS.to_vec();
        keys.extend([(r"\ enter", "new line"), ("?", "these keys")]);
        for mut line in tui::shortcut_lines(&keys, room, p, 2) {
            line.spans.insert(0, prefix());
            out.push(line);
        }
    }

    fn render_calls(&self, group: &Commands, out: &mut Vec<Line<'static>>) {
        let style = |kind| role_style(&self.palette, kind);
        if self.expanded {
            for (i, call) in group.calls.iter().enumerate() {
                if i > 0 {
                    out.push(Line::styled(PIPE, style("rule")));
                }
                let (body, status, role) = match call.result.as_deref() {
                    None => (
                        if i + 1 == group.calls.len() {
                            self.cached_tail(500).join("\n")
                        } else {
                            String::new()
                        },
                        "running".to_string(),
                        "accent",
                    ),
                    Some(STOPPED) => (String::new(), "stopped".to_string(), "dim"),
                    Some(result) => {
                        let (body, ok, status) = bash_parts(result);
                        (body, status, if ok { "dim" } else { "err" })
                    }
                };
                out.push(self.bash_header(call, BRANCH, &status, role));
                for line in call.command.trim().lines().skip(1) {
                    out.push(self.tool_output(" │    ", &line.replace('\t', "    "), ""));
                }
                if call.result.is_none() && body.trim().is_empty() {
                    continue;
                }
                let lines: Vec<_> = body.trim_end_matches('\n').lines().collect();
                if lines.is_empty() {
                    out.push(self.tool_output(INDENT, "(no output)", "dim"));
                }
                for line in lines.iter().take(500) {
                    out.push(self.tool_output(INDENT, line, "dim"));
                }
                if lines.len() > 500 {
                    out.push(self.tool_output(INDENT, &format!("… +{} lines", lines.len() - 500), "dim"));
                }
            }
            return;
        }

        let names = group.calls.iter().map(|c| c.command.clone()).collect::<Vec<_>>();
        let active = group.calls.last().is_some_and(|c| c.result.is_none());
        let summary = summary_text(&names, active);
        let failed: Vec<_> = group
            .calls
            .iter()
            .filter_map(|call| {
                let result = call.result.as_deref().filter(|result| *result != STOPPED)?;
                let (body, ok, status) = bash_parts(result);
                (!ok).then_some((call, body, status))
            })
            .collect();
        let mut spans = vec![
            Span::styled(BRANCH, style("rule")),
            Span::styled(summary, style(if active { "" } else { "dim" })),
        ];
        if !failed.is_empty() {
            spans.push(Span::styled(format!(" · {} failed", failed.len()), style("err")));
        }
        if group.calls.iter().any(|call| call.result.as_deref() == Some(STOPPED)) {
            spans.push(Span::styled(" · stopped", style("dim")));
        }
        out.push(Line::from(spans));
        let hint = if !self.live {
            ""
        } else if self.width >= 56 {
            " (ctrl+o for all of it)"
        } else {
            " (ctrl+o)"
        };
        for (call, body, status) in failed.iter().take(3) {
            out.push(self.bash_header(call, INDENT, status, "err"));
            for line in tail_lines(body, 8, hint) {
                out.push(self.tool_output(" │      ", &line, "dim"));
            }
        }
        if failed.len() > 3 {
            let hint = if self.live { " (ctrl+o for every command)" } else { "" };
            out.push(self.tool_output(INDENT, &format!("… and {} more failed{hint}", failed.len() - 3), "dim"));
        }
    }

    fn tool_output(&self, lead: &'static str, text: &str, role: &str) -> Line<'static> {
        Line::from(vec![
            Span::styled(lead, role_style(&self.palette, "rule")),
            Span::styled(
                fit(&clean(text), self.width.saturating_sub(width(lead))),
                role_style(&self.palette, role),
            ),
        ])
    }

    fn bash_header(&self, call: &Call, lead: &'static str, status: &str, role: &str) -> Line<'static> {
        let status = clean(status);
        let edge = self.width.min(110).saturating_sub(1);
        let status_width = if status.is_empty() { 0 } else { width(&status) + 2 };
        let room = edge.saturating_sub(width(lead) + status_width);
        let mut spans = vec![Span::styled(lead, role_style(&self.palette, "rule"))];
        for (style, piece) in self.header_parts("bash", &call.args, room) {
            spans.push(Span::styled(piece, role_style(&self.palette, &style)));
        }
        if !status.is_empty() {
            let used = spans.iter().map(Span::width).sum::<usize>();
            let spaces = edge.saturating_sub(used + width(&status)).max(2);
            spans.push(Span::styled(
                format!("{}{status}", " ".repeat(spaces)),
                role_style(&self.palette, role),
            ));
        }
        Line::from(spans)
    }
}

// ---- the app --------------------------------------------------------------------------------------------------- #

/// What the input loop asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Nothing: a key handled by the editor.
    None,
    /// A message to send.
    Send(String),
    /// Leave.
    Quit,
    /// Esc Esc on an empty input: go back to before a message.
    Rewind,
    /// Esc while the model works: stop it.
    Interrupt,
    /// Ctrl-R: open the history picker.
    HistorySearch,
    /// Alt-P: open the model picker.
    ModelPicker,
    /// ↑ on an empty input while busy: ask the backend to take back the last queued message.
    TakeBack,
}

struct Progress {
    before: Usage,
    tools: u64,
    request: Option<Instant>,
    ttft_ms: Option<u64>,
}

/// The interactive app: the input at the bottom while the model works, the log above it.
pub struct InteractiveApp {
    pub renderer: Renderer,
    pub log: ScreenLog,
    rendered_ends: Vec<usize>,
    pub input: InputArea,
    pub history: History,
    pub busy: bool,
    pub stopping: bool,
    pub queued: Vec<String>,
    pub turn_t0: Instant,
    pub model: String,
    pub level: Option<f64>,
    pub footer: crate::footer::Footer,
    progress: Option<Progress>,
    pub theme: Theme,
    pub theme_setting: String,
    pub bar_kind: MeterKind,
    pub slam: Option<Slam>,
    pub bar_origin: (usize, usize),
    /// The dragon over the message box, where it is wanted.
    pub dragon: Option<Dragon>,
    pub expanded: bool,
    pub vim: bool,
    normal: bool,
    history_draft: Option<String>,
    pub mouse: bool,
    pub refresh_background: bool,
    pub shell: Option<String>,
    pub edit_context: bool,
    menu: Vec<Row>,
    menu_at: usize,
    help: bool,
    search_input: Option<InputArea>,
    search_position: (usize, usize),
    search_moving: bool,
    last_esc: Option<Instant>,
    last_ctrl_c: Option<Instant>,
    last_ctrl_d: Option<Instant>,
    flash: Option<(String, Instant)>,
    pub files: Vec<String>,
    /// User commands discovered for the current session, after the built-in slash commands.
    pub message_commands: Vec<Row>,
    /// The `/name` of each skill, offered in the middle of a message.
    pub skills: Vec<String>,
    /// The user's status line from their status-line command, shown above the footer.
    pub status_line: Option<String>,
    pub help_page: usize,
    /// Collapsed pastes and image attachments shared across messages in this session.
    pub composer: Composer,
    /// The working folder, for finding image files pasted into the input.
    pub cwd: Option<std::path::PathBuf>,
    /// Image byte budget for attachments (from the session config).
    pub image_budget: usize,
    /// The context window in tokens, for the near-full warning.
    pub context_window: Option<f64>,
}

impl InteractiveApp {
    pub fn new(palette: Palette, width: usize) -> Self {
        let theme = if palette.is_dark() { Theme::Dark } else { Theme::Light };
        let mut log = ScreenLog::new();
        log.reflow(width);
        Self {
            renderer: Renderer::new(palette, width),
            log,
            rendered_ends: Vec::new(),
            input: InputArea::new(),
            history: History::new(),
            busy: false,
            stopping: false,
            queued: Vec::new(),
            turn_t0: Instant::now(),
            model: String::new(),
            level: None,
            footer: crate::footer::Footer::default(),
            progress: None,
            theme,
            theme_setting: "auto".to_string(),
            bar_kind: MeterKind::Line,
            slam: None,
            bar_origin: (0, 12),
            dragon: None,
            expanded: false,
            vim: false,
            normal: false,
            history_draft: None,
            mouse: true,
            refresh_background: true,
            shell: None,
            edit_context: false,
            menu: Vec::new(),
            menu_at: 0,
            help: false,
            search_input: None,
            search_position: (0, 0),
            search_moving: false,
            last_esc: None,
            last_ctrl_c: None,
            last_ctrl_d: None,
            flash: None,
            files: Vec::new(),
            message_commands: Vec::new(),
            skills: Vec::new(),
            status_line: None,
            help_page: 0,
            composer: Composer::new(),
            cwd: None,
            image_budget: drakon_core::attachments::OUTPUT_MAX,
            context_window: None,
        }
    }

    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = model.into();
        self
    }

    pub fn palette(&self) -> Palette {
        self.renderer.palette
    }

    /// Set (or clear) the user's status line above the footer.
    pub fn set_status_line(&mut self, line: Option<String>) {
        self.status_line = line.filter(|l| !l.is_empty());
    }

    /// Put text in the input (a prefill, a queued message taken back).
    pub fn prefill(&mut self, text: &str) {
        self.input.set_text(text);
    }

    /// The last message waiting for the model (for take-back).
    pub fn last_queued(&self) -> Option<String> {
        self.queued.last().cloned()
    }

    /// Remove the last queued message (after the backend confirmed it can be taken back).
    pub fn pop_queued(&mut self) -> Option<String> {
        self.queued.pop()
    }

    /// Keep the composer, input placeholder cwd and attachment budget in step with the session config.
    pub fn set_attachment_context(&mut self, cwd: Option<std::path::PathBuf>, cfg: &Map<String, Value>) {
        if self.cwd != cwd {
            self.footer.directory = cwd
                .as_deref()
                .map(|path| crate::footer::label(&crate::composer::short_path(path)))
                .unwrap_or_default();
            self.footer.repo = None;
            self.cwd = cwd;
        }
        self.image_budget = drakon_core::attachments::budget(cfg);
        self.context_window = cfg.get("context_window").and_then(|v| v.as_f64());
        self.footer.window = self.context_window.map(|n| n as u64);
    }

    /// Switch the palette (from `/theme` or an auto appearance report).
    pub fn apply_theme(&mut self, theme: Theme) {
        self.theme = theme;
        let palette = theme.palette();
        self.renderer.palette = palette;
        self.renderer.theme = theme;
        self.renderer.dirty = 0;
        self.sync_log();
    }

    pub fn begin_turn(&mut self, before: Usage, at: Instant) {
        self.turn_t0 = at;
        self.progress = Some(Progress {
            before,
            tools: 0,
            request: None,
            ttft_ms: None,
        });
    }

    /// Only completed turns have a receipt. Stopping and errors keep their own closing message.
    pub fn finish_turn(&mut self, status: &str, summary: &str, mut receipt: Receipt) {
        receipt.ttft_ms = self.progress.take().and_then(|p| p.ttft_ms);
        if status == "interrupted" {
            self.renderer.interrupted();
        } else if matches!(status, "replied" | "done") {
            self.renderer.close_entry(Entry::Receipt(receipt));
        } else if status == "context_full" {
            self.renderer.close_turn(
                &format!(
                    "The conversation no longer fits: {summary}. /context opens the transcript so you can cut it \
                     down (the model's own edits work the same way), /new starts a fresh session, /model can \
                     switch to a model with a larger window."
                ),
                "err",
            );
        } else {
            self.renderer.close_turn(&format!("{status}: {summary}"), "err");
        }
        if let Some(window) = self.context_window {
            let used = self.level.map(|share| share * window).unwrap_or(0.0);
            if used >= 0.85 * window && status != "context_full" {
                self.renderer.notice(
                    &format!(
                        "The context is {:.0}% full. The model sees this too and can trim its transcript; /context \
                         lets you do it.",
                        100.0 * used / window
                    ),
                    "warn",
                );
            }
        }
        self.sync_log();
    }

    fn history_choices(&self) -> impl Iterator<Item = &String> {
        let mut seen = std::collections::HashSet::new();
        self.history
            .strings()
            .iter()
            .rev()
            .filter(move |text| seen.insert(text.as_str()))
    }

    pub fn search_history_rows(&self) -> Vec<Row> {
        self.history_choices()
            .map(|text| {
                let lines = text.lines().count();
                let detail = if lines > 1 {
                    format!("+{} lines", lines - 1)
                } else {
                    String::new()
                };
                Row::new(clean(text.lines().next().unwrap_or("")), detail)
            })
            .collect()
    }

    fn push_history(&mut self, text: &str) {
        if text.trim().is_empty() {
            return;
        }
        let kept = self.composer.for_history(text);
        if kept.trim().is_empty() {
            self.history.push(text);
        } else {
            self.history.push(&kept);
        }
    }

    fn submit_text(&mut self, text: String) -> Action {
        if text.trim().is_empty() {
            return Action::None;
        }
        self.push_history(&text);
        self.input.set_text("");
        self.history_draft = None;
        self.normal = false;
        self.menu.clear();
        self.help_page = 0;
        Action::Send(text)
    }

    pub fn apply_history_pick(&mut self, pick: Option<usize>) {
        let chosen = pick.and_then(|i| self.history_choices().nth(i).cloned());
        if let Some(text) = chosen {
            let current = self.input.text();
            self.push_history(&current);
            self.history_draft = None;
            self.input.set_text(&text);
            self.menu.clear();
        }
    }

    pub fn flash(&mut self, text: &str, now: Instant) {
        self.flash = Some((text.to_string(), now));
    }

    /// Do what a key asks, the way the Python input area does.
    pub fn press(&mut self, key: Key, now: Instant) -> Action {
        if key != Key::Escape {
            self.last_esc = None;
        }
        if key != Key::CtrlC {
            self.last_ctrl_c = None;
        }
        if key != Key::CtrlD {
            self.last_ctrl_d = None;
        }
        if self.help {
            match key {
                Key::Escape | Key::CtrlC | Key::Help | Key::Char('?') => self.set_help(false),
                Key::Up | Key::PageUp => self.help_page = self.help_page.saturating_sub(1),
                Key::Down | Key::PageDown => self.help_page += 1,
                _ => {}
            }
            return Action::None;
        }
        if let Some(search) = self.search_input.as_mut() {
            let step = match key {
                Key::Escape | Key::CtrlC => {
                    self.search_input = None;
                    self.log.end_search();
                    return Action::None;
                }
                Key::Enter | Key::CtrlF | Key::Up | Key::CtrlP => -1,
                Key::Down | Key::CtrlN => 1,
                Key::Char('n') if self.search_moving => -1,
                Key::Char('N') if self.search_moving => 1,
                Key::Paste(text) => {
                    search.insert_text(&clean(&text).replace(['\n', '\r'], " "));
                    self.search_moving = false;
                    0
                }
                key => {
                    search.key(key, false, false);
                    self.search_moving = false;
                    0
                }
            };
            self.search_moving |= step != 0;
            self.search_position = self.log.search(&search.text(), step);
            return Action::None;
        }
        if key == Key::CtrlF {
            self.search_input = Some(InputArea::new());
            self.search_position = (0, 0);
            self.search_moving = false;
            self.menu.clear();
            return Action::None;
        }
        if key == Key::Help || (key == Key::Char('?') && self.input.is_empty()) {
            self.set_help(true);
            return Action::None;
        }
        if key == Key::Escape && !self.menu.is_empty() {
            self.menu.clear();
            return Action::None;
        }
        if key == Key::CtrlC && !self.busy && !self.input.is_empty() {
            let text = self.input.text();
            self.push_history(&text);
            self.input.set_text("");
            if self.queued.is_empty() {
                self.composer.forget_inputs();
            }
            self.history_draft = None;
            self.menu.clear();
            self.normal = false;
            self.flash("Cleared · ↑ brings it back", now);
            return Action::None;
        }
        if self.vim && !self.normal && key == Key::Escape && !self.busy {
            self.normal = true;
            return Action::None;
        }
        let key = if self.vim && self.normal {
            match key {
                Key::Char('i') => {
                    self.normal = false;
                    return Action::None;
                }
                Key::Char('a') => {
                    self.normal = false;
                    Key::Right
                }
                Key::Char('A') => {
                    self.normal = false;
                    Key::End
                }
                Key::Char('I') => {
                    self.normal = false;
                    Key::Home
                }
                Key::Char('h') => Key::Left,
                Key::Char('l') => Key::Right,
                Key::Char('j') => Key::Down,
                Key::Char('k') => Key::Up,
                Key::Char('b') => Key::WordLeft,
                Key::Char('w') => Key::WordRight,
                Key::Char('0') => Key::Home,
                Key::Char('$') => Key::End,
                Key::Char('x') => Key::Delete,
                Key::Char('u') => Key::CtrlZ,
                Key::Char(_) => return Action::None,
                other => other,
            }
        } else {
            key
        };
        let pressed = key.clone();
        if key == Key::End && self.input.is_empty() && self.log.offset() > 0 {
            self.log.bottom();
            return Action::None;
        }
        // The menu takes Up/Down/Ctrl-P/Ctrl-N, Enter and Tab while it is open.
        if !self.menu.is_empty() {
            match pressed {
                Key::Up | Key::CtrlP | Key::BackTab => {
                    let len = self.menu.len();
                    if len > 0 {
                        self.menu_at = (self.menu_at + len - 1) % len;
                    }
                    return Action::None;
                }
                Key::Down | Key::CtrlN => {
                    let len = self.menu.len();
                    if len > 0 {
                        self.menu_at = (self.menu_at + 1) % len;
                    }
                    return Action::None;
                }
                Key::Tab => {
                    self.accept_menu();
                    return Action::None;
                }
                Key::Enter => {
                    let insert = self.menu.get(self.menu_at).map(|r| r.label.clone()).unwrap_or_default();
                    if insert.starts_with('/') {
                        let needs_arg = NEEDS_ARG.contains(&insert.as_str());
                        let before = self.input.text_before_cursor();
                        let last = before.split_whitespace().last().unwrap_or("");
                        if needs_arg || before.chars().count() > last.chars().count() {
                            self.accept_menu();
                            let after = self.input.text_after_cursor();
                            if !after.chars().next().map(|c| c.is_whitespace()).unwrap_or(false) {
                                self.input.insert_text(" ");
                            }
                            return Action::None;
                        }
                        self.accept_menu();
                        let text = self.input.text();
                        return self.submit_text(text);
                    }
                    self.accept_menu();
                    return Action::None;
                }
                _ => {}
            }
        }
        // A backslash before the cursor starts a new line on Enter.
        if key == Key::Enter {
            let before = self.input.text_before_cursor();
            if before.ends_with('\\') {
                self.input.backspace();
                self.input.key(Key::NewLine, self.busy, !self.queued.is_empty());
                return Action::None;
            }
        }
        // Alt-P (or Esc-p) opens the model picker while idle, or explains why not while busy.
        if key == Key::AltP {
            if self.busy {
                self.flash("Alt-P switches the model once it is done (esc stops it)", now);
                return Action::None;
            }
            return Action::ModelPicker;
        }
        // Ctrl-V pastes a clipboard image as a placeholder token.
        if key == Key::CtrlV {
            match self.composer.paste_image(self.image_budget) {
                Ok(token) => {
                    self.input.key(Key::Paste(token), self.busy, false);
                    self.suggest();
                }
                Err(message) => self.flash(&message, now),
            }
            return Action::None;
        }
        // A bracketed paste turns an image path into `[Image #n]` and a long block into `[Pasted text #n +N lines]`.
        if let Key::Paste(raw) = &key {
            let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
            let (text, flash) = self
                .composer
                .on_paste(&normalized, self.cwd.as_deref(), self.image_budget);
            self.input.key(Key::Paste(clean(&text).into_owned()), self.busy, false);
            if let Some(message) = flash {
                self.flash(&message, now);
            }
            self.suggest();
            return Action::None;
        }
        match self.input.key(key, self.busy, !self.queued.is_empty()) {
            InputOutcome::Submit(text) => self.submit_text(text),
            InputOutcome::TakeBack => Action::TakeBack,
            InputOutcome::HistoryPrev => {
                if let Some(text) = self.history.previous() {
                    self.history_draft.get_or_insert_with(|| self.input.text());
                    self.input.set_text(&text);
                }
                Action::None
            }
            InputOutcome::HistoryNext => {
                match self.history.next() {
                    Some(text) => self.input.set_text(&text),
                    None => {
                        if let Some(draft) = self.history_draft.take() {
                            self.input.set_text(&draft);
                        }
                    }
                }
                Action::None
            }
            InputOutcome::Escape => {
                // Ctrl-C twice with nothing typed, and nothing running, quits
                if pressed == Key::CtrlC && self.input.is_empty() && !self.busy {
                    match self.last_ctrl_c {
                        Some(at) if now.duration_since(at) < Duration::from_millis(1500) => return Action::Quit,
                        _ => {
                            self.last_ctrl_c = Some(now);
                            self.flash("Press Ctrl-C again to quit", now);
                            return Action::None;
                        }
                    }
                }
                if self.busy {
                    self.stopping = true;
                    return Action::Interrupt;
                }
                let twice = self
                    .last_esc
                    .map(|at| now.duration_since(at) < Duration::from_secs(1))
                    .unwrap_or(false);
                if twice {
                    self.last_esc = None;
                    if !self.input.is_empty() {
                        let text = self.input.text();
                        self.push_history(&text);
                        self.input.set_text("");
                        if self.queued.is_empty() {
                            self.composer.forget_inputs();
                        }
                        self.history_draft = None;
                        self.menu.clear();
                        self.normal = false;
                        self.flash("Cleared · ↑ brings it back", now);
                        return Action::None;
                    }
                    return Action::Rewind;
                }
                self.last_esc = Some(now);
                let said = if self.input.is_empty() {
                    "Esc again to rewind"
                } else {
                    "Esc again to clear the input"
                };
                self.flash(said, now);
                Action::None
            }
            InputOutcome::Quit => {
                // Ctrl-D with nothing typed: a second one within 3 s while the model works, else straight out
                if self.busy {
                    match self.last_ctrl_d {
                        Some(at) if now.duration_since(at) < Duration::from_secs(3) => Action::Quit,
                        _ => {
                            self.last_ctrl_d = Some(now);
                            self.flash(
                                "The model is working: Esc stops the turn; Ctrl-D again stops it and quits",
                                now,
                            );
                            Action::None
                        }
                    }
                } else {
                    Action::Quit
                }
            }
            InputOutcome::Ignored => {
                match pressed {
                    Key::CtrlO => {
                        self.expanded = !self.expanded;
                        self.renderer.expanded = self.expanded;
                        self.renderer.dirty = 0;
                        self.sync_log();
                        self.flash(
                            if self.expanded {
                                "Details expanded"
                            } else {
                                "Details collapsed"
                            },
                            now,
                        );
                    }
                    Key::AltUp | Key::Up => {
                        if !self.log.to_mark(-1) {
                            self.flash("No earlier message of yours", now);
                        }
                    }
                    Key::AltDown | Key::Down => {
                        self.log.to_mark(1);
                    }
                    Key::PageUp => {
                        let page = self.log.page();
                        self.log.scroll_back(page);
                    }
                    Key::PageDown => {
                        let page = self.log.page();
                        self.log.scroll_forward(page);
                    }
                    _ => {}
                }
                Action::None
            }
            InputOutcome::Handled | InputOutcome::NewLine => {
                self.suggest();
                Action::None
            }
            InputOutcome::Rewind => Action::Rewind,
            InputOutcome::HistorySearch => {
                self.flash("Search what you sent", now);
                Action::HistorySearch
            }
            InputOutcome::ModelPicker => Action::ModelPicker,
            InputOutcome::Flash(text) => {
                self.flash(&text, now);
                Action::None
            }
        }
    }

    /// Accept the highlighted suggestion: replace the token before the cursor with the row's insertion text.
    fn accept_menu(&mut self) {
        let Some(row) = self.menu.get(self.menu_at).cloned() else {
            return;
        };
        let insert = row.label;
        let before = self.input.text_before_cursor();
        let token = before.split_whitespace().last().unwrap_or("").to_string();
        self.input.delete_before_chars(token.chars().count());
        self.input.insert_text(&insert);
        if insert.ends_with('/') {
            self.suggest();
        } else {
            self.menu.clear();
        }
    }

    /// What the thread is doing now, for the activity line.
    pub fn activity(&self, now: Instant) -> Vec<Span<'static>> {
        if !self.busy {
            return Vec::new();
        }
        let p = self.renderer.palette;
        let pulse = 0.5
            + 0.5
                * ((now.duration_since(self.turn_t0).as_secs_f64() * 2.0 * std::f64::consts::PI / meter::BREATH).sin());
        let dot = meter::tint(p.dim, p.accent, 0.35 + 0.65 * pulse, 0.0);
        let mut parts = vec![tui::duration(now.duration_since(self.turn_t0).as_secs_f64())];
        let tokens = (self.renderer.stream_chars() as f64 / 4.0).round_ties_even();
        if tokens > 0.0 {
            parts.push(format!("↓ ≈{} tok", kfmt(tokens).to_lowercase()));
            let secs = now.saturating_duration_since(self.renderer.phase_t0).as_secs_f64();
            if secs >= 0.5 {
                parts.push(format!("≈{:.1} tok/s", tokens / secs));
            }
        } else if let Some(progress) = self.progress.as_ref().filter(|_| self.renderer.tool.is_some()) {
            let usage = self.footer.usage.since(progress.before);
            parts.push(format!(
                "{} call{}",
                usage.calls,
                if usage.calls == 1 { "" } else { "s" }
            ));
            let tools = progress.tools;
            parts.push(format!("{tools} tool{}", if tools == 1 { "" } else { "s" }));
        }
        if !self.stopping {
            parts.push("esc to interrupt".to_string());
        }
        let doing = if let Some(command) = &self.shell {
            format!("$ {command}")
        } else if self.stopping {
            "Stopping".to_string()
        } else {
            self.renderer.doing(now)
        };
        let cols = self.renderer.width.max(20);
        while parts.len() > 1 && width(&doing) + width(&parts.join(" · ")) + 7 > cols {
            parts.pop();
        }
        let tail = format!("  {}", parts.join(" · "));
        let room = cols.saturating_sub(width(&tail) + 6).max(12);
        let fitted = fit(&doing, room);
        let lit = if fitted.ends_with('…') {
            fitted
        } else {
            format!("{fitted}…")
        };
        let mut out = vec![Span::styled(" ● ", Style::default().fg(dot.to_color()))];
        let colours = meter::shimmer(
            lit.chars().count(),
            self.turn_t0.elapsed().as_secs_f64(),
            &p,
            p.is_dark(),
        );
        for (ch, colour) in lit.chars().zip(colours) {
            out.push(Span::styled(ch.to_string(), Style::default().fg(colour.to_color())));
        }
        out.push(Span::styled(tail, Style::default().fg(p.dim.to_color())));
        if let Some((name, args)) = &self.renderer.tool {
            if name == "bash" {
                let clock = format!(
                    " · {}",
                    tui::duration(now.duration_since(self.renderer.phase_t0).as_secs_f64())
                );
                let first = args
                    .get("command")
                    .and_then(|c| c.as_str())
                    .unwrap_or("")
                    .trim()
                    .lines()
                    .next()
                    .unwrap_or("");
                let room = cols.saturating_sub(8 + width(&clock)).max(12);
                out.push(Span::raw("\n"));
                out.push(Span::styled(
                    format!("{PIPE}  "),
                    Style::default().fg(p.rule.to_color()),
                ));
                out.push(Span::styled("$ ", Style::default().fg(p.shell.to_color())));
                out.push(Span::styled(fit(first, room), Style::default().fg(p.text.to_color())));
                out.push(Span::styled(clock, Style::default().fg(p.dim.to_color())));
                if !self.renderer.expanded {
                    for line in self.renderer.cached_tail(4) {
                        out.push(Span::raw("\n"));
                        out.push(Span::styled(INDENT, role_style(&p, "rule")));
                        out.push(Span::styled(
                            fit(&clean(line), cols.saturating_sub(8).max(12)),
                            role_style(&p, "dim"),
                        ));
                    }
                }
            }
        }
        for (n, text) in self.queued.iter().enumerate() {
            let first = text.lines().next().unwrap_or("");
            let mut note = " · at the next step".to_string();
            if n + 1 == self.queued.len() && width(first) + width(&note) + 26 <= cols {
                note.push_str(" · ↑ takes it back");
            }
            let room = cols.saturating_sub(8 + width(&note)).max(12);
            out.push(Span::raw("\n"));
            out.push(Span::styled(
                format!("{PIPE}  "),
                Style::default().fg(p.rule.to_color()),
            ));
            out.push(Span::styled("↳ ", Style::default().fg(p.accent.to_color())));
            out.push(Span::styled(
                format!("{}{note}", fit(first, room)),
                Style::default().fg(p.dim.to_color()),
            ));
        }
        out
    }

    /// The hint at the left of the footer.
    pub fn hint(&self, now: Instant) -> Vec<Span<'static>> {
        let p = self.renderer.palette;
        if let Some(search) = &self.search_input {
            let (current, total) = self.search_position;
            let found = if search.is_empty() {
                "type to search".to_string()
            } else if total == 0 {
                "no match".to_string()
            } else {
                format!("{current} of {total}")
            };
            return vec![
                Span::styled(found, role_style(&p, "accent")),
                Span::styled(" · enter/n older · N newer · esc close", role_style(&p, "dim")),
            ];
        }
        if let Some((text, at)) = &self.flash {
            if now.duration_since(*at) < Duration::from_secs(4) {
                return vec![Span::styled(text.clone(), Style::default().fg(p.warn.to_color()))];
            }
        }
        if self.vim && self.normal {
            return vec![
                Span::styled("-- NORMAL --", role_style(&p, "accent")),
                Span::styled(" · i or a to type", role_style(&p, "dim")),
            ];
        }
        if self.input.text().starts_with('!') {
            return vec![
                Span::styled("! shell", role_style(&p, "shell.bold")),
                Span::styled(
                    " · the model sees the output · !! keeps it private",
                    Style::default().fg(p.dim.to_color()),
                ),
            ];
        }
        if self.busy {
            return vec![Span::styled(
                "enter queues a message",
                Style::default().fg(p.dim.to_color()),
            )];
        }
        if self.footer.style != FooterStyle::Compact {
            return Vec::new();
        }
        vec![Span::styled("? for shortcuts", Style::default().fg(p.dim.to_color()))]
    }

    pub fn file_query(&self) -> Option<String> {
        if self.search_input.is_some() {
            return None;
        }
        let text = self.input.text_before_cursor();
        if text.ends_with(char::is_whitespace) {
            return None;
        }
        Some(text.split_whitespace().last()?.strip_prefix('@')?.to_owned())
    }

    /// Fill the `/` and `@` menu from what is typed.
    pub fn suggest(&mut self) {
        if self.search_input.is_some() {
            self.menu.clear();
            return;
        }
        if self.vim && self.normal {
            self.menu.clear();
            return;
        }
        let before = self.input.text_before_cursor();
        if before.starts_with('/') && before == self.input.text() && !before.contains([' ', '\n']) {
            let all = commands()
                .into_iter()
                .map(|(name, about)| Row::new(name, about))
                .chain(self.message_commands.iter().cloned());
            let (starts, other): (Vec<_>, Vec<_>) = all.partition(|row| row.label.starts_with(&before));
            self.menu = starts
                .into_iter()
                .chain(other.into_iter().filter(|row| {
                    before.len() > 1 && row.label.strip_prefix('/').unwrap_or(&row.label).contains(&before[1..])
                }))
                .collect();
            self.menu_at = 0;
            return;
        }
        let word = match before.split_whitespace().last() {
            Some(word) if !before.ends_with(char::is_whitespace) => word,
            _ => "",
        };
        if word.starts_with('/') && before.chars().count() > word.chars().count() && !before.starts_with('!') {
            let visible = drakon_core::usercommands::prose(&before);
            if !visible.ends_with(word) {
                self.menu.clear();
                return;
            }
            // In the middle of a message only skills complete, and one already named is not offered again.
            let prefix = &visible[..visible.len() - word.len()];
            let named: Vec<String> = drakon_core::usercommands::inline_names_in(prefix)
                .into_iter()
                .map(|n| format!("/{n}"))
                .collect();
            let lower = word.to_lowercase();
            let rest = word.chars().skip(1).collect::<String>().to_lowercase();
            let starts: Vec<String> = self
                .skills
                .iter()
                .filter(|c| c.starts_with(&lower) && !named.contains(c))
                .cloned()
                .collect();
            let inside: Vec<String> = self
                .skills
                .iter()
                .filter(|c| {
                    word.chars().count() > 1
                        && c.chars().skip(1).collect::<String>().contains(&rest)
                        && !starts.contains(c)
                        && !named.contains(c)
                })
                .cloned()
                .collect();
            self.menu = starts
                .into_iter()
                .chain(inside)
                .map(|c| {
                    let detail = self
                        .message_commands
                        .iter()
                        .find(|r| r.label == c)
                        .map(|r| r.detail.clone())
                        .unwrap_or_default();
                    Row::new(c, detail)
                })
                .collect();
            self.menu_at = 0;
            return;
        }
        if let Some(prefix) = word.strip_prefix('@') {
            self.menu = self
                .files
                .iter()
                .filter(|f| {
                    let lower = f.to_lowercase();
                    let mut chars = lower.chars();
                    prefix.to_lowercase().chars().all(|c| chars.any(|v| v == c))
                })
                .take(30)
                .map(|f| {
                    Row::new(
                        format!("@{f}{}", if f.ends_with('/') { "" } else { " " }),
                        if f.ends_with('/') { "folder" } else { "" },
                    )
                })
                .collect();
            self.menu_at = 0;
            return;
        }
        self.menu.clear();
    }

    pub fn menu(&self) -> &[Row] {
        &self.menu
    }

    pub fn menu_at(&self) -> usize {
        self.menu_at
    }

    pub fn help(&self) -> bool {
        self.help
    }

    pub fn set_help(&mut self, on: bool) {
        self.help = on;
        self.help_page = 0;
    }

    pub fn set_turn_stats(&mut self, mode: TurnStats) {
        if self.renderer.turn_stats != mode {
            self.renderer.turn_stats = mode;
            self.renderer.dirty = 0;
            self.sync_log();
        }
    }

    /// The reasoning summary display (titles, full or off), as /thinking sets it.
    pub fn set_thinking(&mut self, mode: Thinking) {
        self.renderer.thinking = mode;
        self.renderer.dirty = 0;
        self.sync_log();
    }

    pub fn set_level(&mut self, level: Option<f64>) {
        self.level = level;
    }

    /// Start the slam animation from `before` to `after` (shares of the window), with a note that follows the
    /// label once it lands.
    #[cfg(test)]
    pub(crate) fn play_slam(&mut self, before: f64, after: f64, note: &str, by_model: bool) {
        self.slam = Some(Slam::new(before, after, note, by_model));
    }

    /// Advance the animations: a slam that is over is dropped. True when something still wants redrawing.
    pub fn needs_tick(&self) -> bool {
        self.animating() || self.flash.is_some()
    }

    pub fn tick(&mut self, now: Instant) -> bool {
        if self
            .flash
            .as_ref()
            .is_some_and(|(_, at)| now.saturating_duration_since(*at) >= Duration::from_secs(4))
        {
            self.flash = None;
        }
        if let Some(slam) = &self.slam {
            if slam.done(now) {
                self.slam = None;
            }
        }
        if self.renderer.tool.is_some() && self.renderer.refresh_tail() && self.renderer.expanded {
            if let Some(i) = self.renderer.group_at {
                self.renderer.dirty = self.renderer.dirty.min(i);
            }
            self.sync_log();
        }
        self.animating()
    }

    /// Whether an animation wants redrawing: a slam playing, or the working dot breathing.
    pub fn animating(&self) -> bool {
        self.slam.is_some() || self.busy
    }

    /// A runtime event: into the renderer, then into the log.
    pub fn observe(&mut self, event: &RuntimeEvent) {
        self.ingest(event);
        self.sync_log();
    }

    /// Ingest without painting so a burst of deltas costs one layout pass.
    pub fn ingest(&mut self, event: &RuntimeEvent) {
        self.ingest_at(event, Instant::now());
    }

    /// Time deltas at the observer, not when a busy terminal gets around to drawing them.
    pub fn ingest_at(&mut self, event: &RuntimeEvent, at: Instant) {
        if let Some(progress) = &mut self.progress {
            match event.kind.as_str() {
                "model_call" => progress.request = Some(at),
                "tool_start" => progress.tools += 1,
                "stream" if progress.ttft_ms.is_none() && progress.tools == 0 => {
                    let delta = event
                        .data
                        .get("data")
                        .and_then(|d| d.get("delta"))
                        .and_then(Value::as_str);
                    if delta.is_some_and(|s| !s.is_empty()) {
                        progress.ttft_ms = progress
                            .request
                            .map(|t| at.saturating_duration_since(t).as_millis() as u64);
                    }
                }
                _ => {}
            }
        }
        if event.kind == "delivered" && !self.queued.is_empty() {
            self.queued.remove(0);
        }
        self.renderer.handle(event);
    }

    pub fn sync_log(&mut self) {
        let r = &mut self.renderer;
        if r.tool.is_some() && r.refresh_tail() && r.expanded {
            if let Some(i) = r.group_at {
                r.dirty = r.dirty.min(i);
            }
        }
        self.rendered_ends.truncate(r.dirty);
        let start = self.rendered_ends.last().copied().unwrap_or(0);
        let mut lines = Vec::new();
        let mut marks = Vec::new();
        for entry in &r.entries[self.rendered_ends.len()..] {
            if matches!(entry, Entry::User(..)) {
                marks.push(start + lines.len());
            }
            r.render_entry(entry, &mut lines);
            self.rendered_ends.push(start + lines.len());
        }
        r.dirty = r.entries.len();
        r.render_pending(&mut lines);
        self.log.set_rendered(r.width, start, lines, marks);
    }

    /// Draw the screen.
    pub fn draw(&mut self, frame: &mut ratatui::Frame) {
        let now = Instant::now();
        let width = frame.area().width as usize;
        if self.help {
            self.help_page = self
                .help_page
                .min(tui::help_pages(width, frame.area().height as usize, self.busy) - 1);
        }
        let resized = self.renderer.width != width || self.log.width() != width;
        self.renderer.set_width(width);
        if self.renderer.set_height(frame.area().height as usize) || resized {
            self.sync_log();
        }
        let activity = self.activity(now);
        let hint = self.hint(now);
        let mut screen = InputScreen {
            palette: &self.renderer.palette,
            log: &mut self.log,
            input: self.search_input.as_ref().unwrap_or(&self.input),
            searching: self.search_input.is_some(),
            activity,
            busy: self.busy,
            slam: self.slam.as_ref(),
            bar_origin: self.bar_origin,
            bar_kind: self.bar_kind,
            model: self.model.clone(),
            level: self.level,
            hint,
            menu: self.menu.clone(),
            menu_at: self.menu_at,
            help: self.help,
            help_page: self.help_page,
            status_line: self.status_line.as_deref(),
        };
        let edge = screen.draw_with_footer(frame, Some(&mut self.footer));
        self.bar_origin = screen.bar_origin;
        if let Some(dragon) = &mut self.dragon {
            dragon.draw(frame, edge, &self.renderer.palette, self.busy, now);
        }
    }
}

// ---- keys from the terminal ------------------------------------------------------------------------------------ #

/// A crossterm event as a key the app knows, or None for the ones it does not act on.
pub fn key_of(event: &CrosstermEvent) -> Option<Key> {
    let CrosstermEvent::Key(key) = event else {
        return None;
    };
    let mods = key.modifiers;
    if key.kind == KeyEventKind::Release
        || mods.intersects(KeyModifiers::SUPER | KeyModifiers::HYPER | KeyModifiers::META)
    {
        return None;
    }
    let ctrl = mods.contains(KeyModifiers::CONTROL);
    let alt = mods.contains(KeyModifiers::ALT);
    let shift = mods.contains(KeyModifiers::SHIFT);
    if ctrl && alt {
        return None;
    }
    Some(match key.code {
        KeyCode::Enter if alt || shift => Key::NewLine,
        KeyCode::Enter => Key::Enter,
        KeyCode::Char(c) if ctrl => match c.to_ascii_lowercase() {
            'a' => Key::CtrlA,
            'b' => Key::Left,
            'c' => Key::CtrlC,
            'd' => Key::CtrlD,
            'e' => Key::CtrlE,
            'f' => Key::CtrlF,
            'g' => Key::CtrlG,
            'h' => Key::Backspace,
            'j' => Key::NewLine,
            'k' => Key::CtrlK,
            'l' => Key::CtrlL,
            'n' => Key::CtrlN,
            'o' => Key::CtrlO,
            'p' => Key::CtrlP,
            'r' => Key::CtrlR,
            'u' => Key::CtrlU,
            'v' => Key::CtrlV,
            'w' => Key::CtrlW,
            'y' => Key::CtrlY,
            'z' => Key::CtrlZ,
            _ => return None,
        },
        KeyCode::Char(c) if alt => match c.to_ascii_lowercase() {
            'p' => Key::AltP,
            'b' => Key::WordLeft,
            'f' => Key::WordRight,
            'd' => Key::KillWordForward,
            'y' => Key::YankPop,
            _ => return None,
        },
        KeyCode::Char('\n') => Key::NewLine,
        KeyCode::Char(c) if !c.is_control() => Key::Char(c),
        KeyCode::Up if alt => Key::AltUp,
        KeyCode::Down if alt => Key::AltDown,
        KeyCode::Left if ctrl || alt => Key::WordLeft,
        KeyCode::Right if ctrl || alt => Key::WordRight,
        KeyCode::Backspace if alt || ctrl => Key::KillWord,
        KeyCode::Delete if alt || ctrl => Key::KillWordForward,
        _ if ctrl || alt => return None,
        KeyCode::Up => Key::Up,
        KeyCode::Down => Key::Down,
        KeyCode::Left if shift => Key::ShiftLeft,
        KeyCode::Right if shift => Key::ShiftRight,
        KeyCode::Left => Key::Left,
        KeyCode::Right => Key::Right,
        KeyCode::Home => Key::Home,
        KeyCode::End => Key::End,
        KeyCode::PageUp => Key::PageUp,
        KeyCode::PageDown => Key::PageDown,
        KeyCode::Tab if shift => Key::BackTab,
        KeyCode::BackTab => Key::BackTab,
        KeyCode::Tab => Key::Tab,
        KeyCode::Backspace => Key::Backspace,
        KeyCode::Delete => Key::Delete,
        KeyCode::Esc => Key::Escape,
        KeyCode::F(1) => Key::Help,
        _ => return None,
    })
}

// ---- the terminal lifecycle ------------------------------------------------------------------------------------ #

/// Lines of the conversation written to the terminal on leaving the full screen.
pub const SCROLLBACK_LINES: usize = 5000;

/// Where a session draws: on the alternate screen (the terminal's own screen comes back on leaving), or inline in
/// the scrollback it was started from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ScreenMode {
    #[default]
    FullScreen,
    Inline,
}

impl ScreenMode {
    /// The mode for a terminal: full screen by default (or when `Some(true)`), inline when `Some(false)`.
    pub fn detect(requested: Option<bool>) -> Self {
        match requested {
            Some(true) => ScreenMode::FullScreen,
            Some(false) => ScreenMode::Inline,
            None => ScreenMode::FullScreen,
        }
    }
}

/// The terminal side effects of leaving a session, behind a trait so the restore order can be tested without a
/// terminal.
trait TerminalControl: Send {
    fn mouse(&mut self, _enabled: bool) -> Result<()> {
        Ok(())
    }
    fn enable_keyboard(&mut self) {}
    fn disable_input(&mut self) -> Result<()> {
        Ok(())
    }
    fn leave_alternate_screen(&mut self) -> Result<()>;
    fn show_cursor_and_wrap(&mut self) -> Result<()>;
    fn disable_raw_mode(&mut self) -> Result<()>;
    fn write_scrollback(&mut self, lines: &[String]) -> Result<()>;
}

#[derive(Default)]
struct CrosstermControl {
    mouse: bool,
    keyboard: bool,
    inline: bool,
}

impl TerminalControl for CrosstermControl {
    fn enable_keyboard(&mut self) {
        self.keyboard = true;
    }

    fn mouse(&mut self, enabled: bool) -> Result<()> {
        use crossterm::event::{DisableMouseCapture, EnableMouseCapture};
        if self.mouse != enabled {
            if enabled {
                self.mouse = true;
                execute!(std::io::stdout(), EnableMouseCapture)?;
            } else {
                execute!(std::io::stdout(), DisableMouseCapture)?;
                self.mouse = false;
            }
        }
        Ok(())
    }

    fn disable_input(&mut self) -> Result<()> {
        use crossterm::event::{DisableBracketedPaste, PopKeyboardEnhancementFlags};
        let mut stdout = std::io::stdout();
        let keyboard = if self.keyboard {
            let result = execute!(stdout, PopKeyboardEnhancementFlags);
            if result.is_ok() {
                self.keyboard = false;
            }
            result
        } else {
            Ok(())
        };
        let mouse = self.mouse(false);
        let paste = execute!(stdout, DisableBracketedPaste);
        if self.inline {
            use std::io::Write;
            let last = crossterm::terminal::size().unwrap_or((1, 1)).1.saturating_sub(1);
            execute!(stdout, crossterm::cursor::MoveTo(0, last))?;
            stdout.write_all(b"\r\n")?;
        }
        keyboard?;
        mouse?;
        paste?;
        Ok(())
    }

    fn leave_alternate_screen(&mut self) -> Result<()> {
        execute!(std::io::stdout(), LeaveAlternateScreen)?;
        Ok(())
    }

    fn show_cursor_and_wrap(&mut self) -> Result<()> {
        use std::io::Write;
        let mut out = std::io::stdout();
        out.write_all(b"\x1b[?7h\x1b[?25h")?;
        out.flush()?;
        Ok(())
    }

    fn disable_raw_mode(&mut self) -> Result<()> {
        disable_raw_mode()?;
        Ok(())
    }

    fn write_scrollback(&mut self, lines: &[String]) -> Result<()> {
        use std::io::Write;
        let mut out = std::io::stdout().lock();
        for line in lines {
            writeln!(out, "{}\x1b[0m", clean(line))?;
        }
        out.flush()?;
        Ok(())
    }
}

/// A terminal taken for a session, and given back with the conversation in its scrollback.
pub struct TerminalSession {
    pub terminal: Terminal<ratatui::backend::CrosstermBackend<std::io::Stdout>>,
    pub mode: ScreenMode,
    entered: bool,
    control: Box<dyn TerminalControl + Send>,
}

impl TerminalSession {
    /// Take the terminal: raw input, and in full-screen mode the alternate screen.
    pub fn enter(mode: ScreenMode) -> Result<Self> {
        use crossterm::event::{EnableBracketedPaste, KeyboardEnhancementFlags, PushKeyboardEnhancementFlags};
        use crossterm::terminal::DisableLineWrap;
        use std::io::Write;
        // Construct the guard before the first fallible mode change. Drop
        // also runs on setup failure, draw error and panic unwinding.
        let mut out = std::io::stdout();
        let terminal = Terminal::new(ratatui::backend::CrosstermBackend::new(out))?;
        enable_raw_mode()?;
        let mut session = Self {
            terminal,
            mode,
            entered: true,
            control: Box::new(CrosstermControl {
                inline: mode == ScreenMode::Inline,
                ..Default::default()
            }),
        };
        out = std::io::stdout();
        if mode == ScreenMode::FullScreen {
            execute!(out, EnterAlternateScreen)?;
        } else {
            // Keep the launching shell in scrollback, without a blocking DSR query.
            let height = session.terminal.size()?.height;
            out.write_all("\r\n".repeat(height as usize).as_bytes())?;
        }
        execute!(out, DisableLineWrap, EnableBracketedPaste)?;
        // Unsupported terminals ignore the push. Do not query support via
        // Crossterm: that would race the event decoder for the first keys.
        if cfg!(unix)
            && std::env::var("TERM").as_deref() != Ok("dumb")
            && execute!(
                out,
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
            )
            .is_ok()
        {
            session.control.enable_keyboard();
        }
        session.set_mouse(true)?;
        Ok(session)
    }

    pub fn set_mouse(&mut self, enabled: bool) -> Result<()> {
        self.control.mouse(enabled)
    }

    /// Restore the terminal's screen and input mode. `entered` is cleared only once every restore step succeeded, so
    /// `Drop` still tries to put the terminal back after an earlier error.
    fn restore(&mut self) -> Result<()> {
        if !self.entered {
            return Ok(());
        }
        let mut first_error: Option<crate::TuiError> = None;
        let mut note = |result: Result<()>| {
            if let Err(err) = result {
                if first_error.is_none() {
                    first_error = Some(err);
                }
            }
        };
        note(self.control.disable_input());
        if self.mode == ScreenMode::FullScreen {
            note(self.control.leave_alternate_screen());
        }
        note(self.control.show_cursor_and_wrap());
        note(self.control.disable_raw_mode());
        if let Some(err) = first_error {
            return Err(err);
        }
        self.entered = false;
        Ok(())
    }

    /// Give the terminal back: the alternate screen is left, the cursor and line wrapping are restored and raw mode
    /// is turned off before the conversation is written to the scrollback (the last `limit` lines of it).
    pub fn leave(&mut self, scrollback: &[String], limit: usize) -> Result<()> {
        if !self.entered {
            return Ok(());
        }
        self.restore()?;
        if self.mode == ScreenMode::FullScreen {
            let shown: Vec<String> = scrollback
                .iter()
                .skip(scrollback.len().saturating_sub(limit))
                .filter(|line| !line.is_empty())
                .map(|line| tui::visible(line))
                .collect();
            self.control.write_scrollback(&shown)?;
        }
        Ok(())
    }

    /// Draw a frame.
    pub fn draw<F>(&mut self, draw: F) -> Result<()>
    where
        F: FnOnce(&mut ratatui::Frame),
    {
        self.terminal.draw(draw)?;
        Ok(())
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        if self.entered {
            // the best that can be done from a Drop: put the terminal back without the scrollback
            let _ = self.restore();
        }
    }
}

// ---- the loop -------------------------------------------------------------------------------------------------- #

/// What the app does with an event, so the loop and its steps can be tested apart from a terminal.
#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// A key that changed nothing on screen.
    Ignored,
    /// A key that wants a redraw.
    Redraw,
    /// A message to send.
    Send(String),
    /// Leave.
    Quit,
    /// Go back to before a message.
    Rewind,
    /// Stop the turn.
    Interrupt,
    /// Ctrl-R: open the history picker.
    HistorySearch,
    /// Alt-P: open the model picker.
    ModelPicker,
    /// ↑ on an empty input while busy: ask the backend to take back the last queued message.
    TakeBack,
}

#[cfg(test)]
impl InteractiveApp {
    /// One terminal event: keys, pastes, the wheel.
    pub(crate) fn step(&mut self, event: CrosstermEvent, now: Instant) -> Step {
        match event {
            CrosstermEvent::Paste(text) => {
                let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
                self.press(Key::Paste(normalized), now);
                Step::Redraw
            }
            CrosstermEvent::Mouse(mouse) => {
                use ratatui::crossterm::event::{MouseButton, MouseEventKind};
                let (row, col) = (mouse.row as usize, mouse.column as usize);
                match mouse.kind {
                    MouseEventKind::ScrollUp => {
                        self.log.scroll_back(3);
                        Step::Redraw
                    }
                    MouseEventKind::ScrollDown => {
                        self.log.scroll_forward(3);
                        Step::Redraw
                    }
                    MouseEventKind::Down(MouseButton::Left) if row < self.log.viewport_height() => {
                        self.log.press(row, col, now);
                        Step::Redraw
                    }
                    MouseEventKind::Drag(MouseButton::Left) => {
                        self.log.drag(row, col);
                        Step::Redraw
                    }
                    MouseEventKind::Up(MouseButton::Left) => {
                        let _ = self.log.release();
                        Step::Redraw
                    }
                    _ => Step::Ignored,
                }
            }
            CrosstermEvent::Resize(width, _) => {
                self.renderer.set_width(width as usize);
                self.sync_log();
                Step::Redraw
            }
            other => match key_of(&other) {
                Some(key) => match self.press(key, now) {
                    Action::Send(text) => Step::Send(text),
                    Action::Quit => Step::Quit,
                    Action::Rewind => Step::Rewind,
                    Action::Interrupt => Step::Interrupt,
                    Action::HistorySearch => Step::HistorySearch,
                    Action::ModelPicker => Step::ModelPicker,
                    Action::TakeBack => Step::TakeBack,
                    Action::None => Step::Redraw,
                },
                None => Step::Ignored,
            },
        }
    }
}

impl InteractiveApp {
    /// What a sent line is: a slash command, a `!shell` line, or a message to the model.
    pub fn classify(&self, text: &str) -> SentLine {
        if let Some(parsed) = parse_command(text) {
            return SentLine::Slash(parsed);
        }
        if text.trim_start().starts_with('!') {
            return SentLine::Shell(text.trim_start().to_string());
        }
        SentLine::Message(text.to_string())
    }
}

/// A line as it is sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SentLine {
    /// A message to the model.
    Message(String),
    /// A slash command, parsed.
    Slash(ParsedCommand),
    /// A command for your own shell, `!` or `!!`.
    Shell(String),
}

#[cfg(test)]
mod tests;
