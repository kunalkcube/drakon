//! The interface's tests, kept beside the module they drive.

use std::time::{Duration, Instant};

use drakon_runtime::RuntimeEvent;
use ratatui::backend::TestBackend;
use ratatui::Terminal;
use serde_json::{json, Map, Value};

use super::*;
use crate::tui::{Key, Row};

/// Drive a future that never waits to its end (the fakes answer at once).
fn run<F: std::future::Future>(future: F) -> F::Output {
    use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
    fn raw() -> RawWaker {
        fn nothing(_: *const ()) {}
        fn clone(_: *const ()) -> RawWaker {
            raw()
        }
        static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, nothing, nothing, nothing);
        RawWaker::new(std::ptr::null(), &VTABLE)
    }
    let waker = unsafe { Waker::from_raw(raw()) };
    let mut context = Context::from_waker(&waker);
    let mut future = std::pin::pin!(future);
    loop {
        if let Poll::Ready(out) = future.as_mut().poll(&mut context) {
            return out;
        }
    }
}

fn event(kind: &str, data: Value) -> RuntimeEvent {
    let map: Map<String, Value> = data.as_object().cloned().unwrap_or_default();
    RuntimeEvent::new(kind, map)
}

fn text_delta(delta: &str) -> RuntimeEvent {
    event(
        "stream",
        json!({"event": "response.output_text.delta", "data": {"delta": delta}}),
    )
}

fn reasoning_delta(delta: &str) -> RuntimeEvent {
    event(
        "stream",
        json!({"event": "response.reasoning_summary_text.delta", "data": {"delta": delta}}),
    )
}

fn renderer() -> Renderer {
    let mut r = Renderer::new(Palette::dark(), 100);
    r.handle(&event("model_call", json!({"turn": 1})));
    r
}

fn text_of(lines: &[ratatui::text::Line<'static>]) -> Vec<String> {
    lines
        .iter()
        .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>())
        .collect()
}

// ---- the renderer ---------------------------------------------------------------------------------------- #

#[test]
fn streamed_text_is_a_reply_when_its_block_ends() {
    let mut r = renderer();
    r.handle(&text_delta("Hello"));
    r.handle(&text_delta(" world"));
    assert!(r.entries().is_empty(), "a partial line waits for its end");
    r.handle(&text_delta("\n\n"));
    let entries = r.entries();
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert!(matches!(&entries[0], Entry::Reply { text, continuation: false } if text == "Hello world"));
}

#[test]
fn a_code_fence_is_one_markdown_block() {
    let mut r = renderer();
    for line in ["```rust\n", "fn main() {}\n", "```\n"] {
        r.handle(&text_delta(line));
    }
    let entries = r.entries();
    assert_eq!(entries.len(), 1, "{entries:?}");
    match &entries[0] {
        Entry::Reply { text, .. } => {
            assert!(text.contains("```rust"));
            assert!(text.contains("fn main() {}"));
            assert!(text.ends_with("```"));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_reasoning_step_is_one_line_in_the_past_tense() {
    let mut r = renderer();
    r.handle(&reasoning_delta("**Clarifying the task**"));
    assert_eq!(r.doing(Instant::now()), "Clarifying the task");
    r.handle(&event(
        "stream",
        json!({"event": "response.reasoning_summary_part.done", "data": {}}),
    ));
    // the step is only drawn once it is over (the title is known before that, for the activity line)
    assert!(r.entries().is_empty());
    r.handle(&event(
        "stream",
        json!({"event": "response.output_item.done", "data": {}}),
    ));
    let entries = r.entries();
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert!(matches!(&entries[0], Entry::Thought(title) if title == "Clarified the task"));
    // the full text is kept for full mode, but not shown in titles mode
    let mut r = Renderer::new(Palette::dark(), 100);
    r.thinking = Thinking::Full;
    r.handle(&reasoning_delta("**Reading files**"));
    r.handle(&reasoning_delta(" two of them\n"));
    r.handle(&event(
        "stream",
        json!({"event": "response.output_item.done", "data": {}}),
    ));
    let entries: Vec<String> = r
        .entries()
        .iter()
        .map(|e| match e {
            Entry::Thought(text) | Entry::ThoughtBody(text) => text.clone(),
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(entries, ["Read files", "two of them"]);
    // off shows nothing
    let mut r = Renderer::new(Palette::dark(), 100);
    r.thinking = Thinking::Off;
    r.handle(&reasoning_delta("**Reading files**"));
    r.handle(&event(
        "stream",
        json!({"event": "response.output_item.done", "data": {}}),
    ));
    assert!(r.entries().is_empty());
}

#[test]
fn a_step_cut_short_keeps_its_ing_title() {
    let mut r = renderer();
    r.handle(&reasoning_delta("**Running the tests**"));
    r.interrupted();
    let entries = r.entries();
    assert!(
        matches!(&entries[0], Entry::Thought(title) if title == "Running the tests"),
        "{entries:?}"
    );
}

#[test]
fn commands_collapse_into_one_summary_line() {
    let mut r = renderer();
    for (command, result) in [
        ("ls src", "a.rs\nb.rs\n[exit 0, 0.1s]"),
        ("cat a.rs", "fn a() {}\n[exit 0, 0.1s]"),
        ("grep -r todo src", "x\n[exit 1, 0.2s]"),
    ] {
        r.tool_start("bash", &json!({"command": command}).as_object().unwrap().clone());
        r.tool_end(
            "bash",
            &json!({"command": command}).as_object().unwrap().clone(),
            result,
        );
    }
    let entries = r.entries().to_vec();
    let commands = entries
        .iter()
        .find_map(|e| match e {
            Entry::Commands(group) => Some(group),
            _ => None,
        })
        .expect("a run of commands");
    assert_eq!(commands.calls.len(), 3);
    let text = r.group_text(commands);
    assert!(
        text.starts_with(" ├─ Searched for 1 pattern, read 1 file, listed 1 directory"),
        "{text:?}"
    );
    assert!(text.contains("1 failed"), "{text:?}");
    assert!(
        text.contains("grep -r todo src"),
        "the failed one stays in sight: {text:?}"
    );
    // one entry for the whole run
    assert_eq!(entries.iter().filter(|e| matches!(e, Entry::Commands(_))).count(), 1);
}

#[test]
fn a_retry_takes_back_what_the_failed_attempt_streamed() {
    let mut r = renderer();
    r.handle(&text_delta("half a repl"));
    assert!(r.entries().is_empty());
    r.handle(&event(
        "retry",
        json!({"reason": "connection cut", "attempt": 1, "max_retries": 3, "wait_s": 2}),
    ));
    assert_eq!(r.retrying(), Some("connection cut · stream retry 1/3"));
    assert!(
        r.doing(Instant::now()).starts_with("Retrying in"),
        "{}",
        r.doing(Instant::now())
    );
    // the retry streams the whole reply again, and only it is kept
    r.handle(&text_delta("a whole reply\n\n"));
    let replies: Vec<&Entry> = r
        .entries()
        .iter()
        .filter(|e| matches!(e, Entry::Reply { .. }))
        .collect();
    assert_eq!(replies.len(), 1, "{:?}", r.entries());
    assert!(
        matches!(replies[0], Entry::Reply { text, .. } if text == "a whole reply"),
        "{:?}",
        r.entries()
    );
}

#[test]
fn a_retry_takes_a_finished_reply_back_too() {
    let mut r = renderer();
    r.handle(&text_delta("first try\n\n"));
    assert_eq!(r.entries().len(), 1);
    r.handle(&event("retry", json!({"reason": "no answer", "wait_s": 0})));
    assert!(
        !r.entries().iter().any(|e| matches!(e, Entry::Reply { .. })),
        "the reply comes off: {:?}",
        r.entries()
    );
    r.handle(&text_delta("second try\n\n"));
    assert!(
        r.entries()
            .iter()
            .any(|e| matches!(e, Entry::Reply { text, .. } if text == "second try")),
        "{:?}",
        r.entries()
    );
}

#[test]
fn a_retry_with_a_status_says_it() {
    let mut r = renderer();
    r.handle(&event(
        "retry",
        json!({"reason": "model error", "status": 529, "detail": "overloaded", "wait_s": 1}),
    ));
    assert_eq!(r.retrying(), Some("HTTP 529: overloaded · attempt 2"));
    let mut r = renderer();
    r.handle(&event("retry", json!({"reason": "connection refused", "wait_s": 1})));
    assert_eq!(
        r.retrying(),
        Some("connection refused: is the server running at the server? · attempt 2")
    );
}

#[test]
fn your_messages_are_user_entries() {
    let mut r = renderer();
    r.user("hello");
    assert!(matches!(&r.entries()[0], Entry::User(text, _) if text == "hello"));
    let mut r = renderer();
    r.handle(&event("delivered", json!({"text": "queued message"})));
    assert!(matches!(&r.entries()[0], Entry::User(text, _) if text == "queued message"));
}

#[test]
fn a_context_edit_says_what_it_did() {
    let data = json!({"before": 4, "after": 2, "tokens_before": 48200,
                      "tokens_after_est": 9600, "images_before": 0, "images_after": 1})
    .as_object()
    .unwrap()
    .clone();
    assert_eq!(edit_note(&data), "48.2K → ≈9.6K tokens (-80%) · +1 image");
    let data = json!({"before": 4, "after": 2}).as_object().unwrap().clone();
    assert_eq!(edit_note(&data), "4 → 2 items");
    let mut r = renderer();
    r.handle(&event(
        "transcript_edit",
        json!({"tokens_before": 100, "tokens_after_est": 20}),
    ));
    assert!(matches!(&r.entries()[0], Entry::Edit(text) if text.contains("The model edited its own context")));
    let mut r = renderer();
    r.handle(&event(
        "transcript_edit",
        json!({"when": "between turns", "before": 1, "after": 2}),
    ));
    assert!(matches!(&r.entries()[0], Entry::Edit(text) if text.contains("You edited the context")));
}

#[test]
fn viewed_images_are_a_tool_like_branch() {
    let mut r = renderer();
    r.handle(&event(
        "transcript_edit",
        json!({"viewed": [{"w": 1400, "h": 954}, {"w": 1400, "h": 954}], "tokens_before": 1000,
               "tokens_after_est": 2200}),
    ));
    let entries = r.entries();
    match &entries[0] {
        Entry::Tool(head, _) => {
            assert!(head.contains("◉ Viewed 2 images · 1400×954, 1400×954"), "{head:?}");
            assert!(head.contains("≈+1.2K tokens"), "{head:?}");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_compaction_is_a_notice() {
    let note = compaction_note(
        &json!({"tokens_before": 100000, "estimated_tokens_after": 20000})
            .as_object()
            .unwrap()
            .clone(),
    );
    assert_eq!(
        note,
        "Context compacted: 100,000 → ~20,000 tokens; original transcript archived"
    );
    let note = compaction_note(&json!({"error": "too big"}).as_object().unwrap().clone());
    assert_eq!(note, "Context compaction skipped: too big");
    let mut r = renderer();
    r.handle(&event("compaction_failed", json!({"error": "too big"})));
    assert!(matches!(&r.entries()[0], Entry::Notice(_, "warn")));
}

#[test]
fn the_thread_is_drawn_as_lines() {
    let mut r = renderer();
    r.user("do it");
    r.handle(&text_delta("done\n\n"));
    r.tool_start("bash", &json!({"command": "ls"}).as_object().unwrap().clone());
    r.tool_end(
        "bash",
        &json!({"command": "ls"}).as_object().unwrap().clone(),
        "a\n[exit 0, 0.1s]",
    );
    let text = text_of(&r.lines());
    assert!(text.iter().any(|l| l.starts_with(" › do it")), "{text:?}");
    assert!(text.iter().any(|l| l.starts_with(" ├─ done")), "{text:?}");
    assert!(text.iter().any(|l| l.contains("Listed 1 directory")), "{text:?}");
    // a reply renders its Markdown
    let mut r = renderer();
    r.handle(&text_delta("# Title\n\n"));
    let text = text_of(&r.lines());
    assert!(text.iter().any(|l| l.contains("Title") && !l.contains('#')), "{text:?}");
}

#[test]
fn interrupted_closes_the_turn() {
    let mut r = renderer();
    r.user("go");
    r.handle(&text_delta("part of a reply"));
    r.interrupted();
    let entries = r.entries();
    assert!(matches!(entries.last(), Some(Entry::Close(text, "err")) if text.starts_with("Interrupted")));
}

#[test]
fn a_past_tense_only_changes_a_leading_ing_word() {
    assert_eq!(past_tense("Clarifying the task"), "Clarified the task");
    assert_eq!(past_tense("Reading and writing files"), "Read and wrote files");
    assert_eq!(past_tense("Running tests"), "Ran tests");
    assert_eq!(past_tense("Setting up"), "Set up");
    assert_eq!(past_tense("Making a plan"), "Made a plan");
    assert_eq!(past_tense("Checking"), "Checked");
    assert_eq!(past_tense("Seeing"), "Saw");
    assert_eq!(past_tense("Everything looks fine"), "Everything looks fine");
    assert_eq!(past_tense("A title"), "A title");
    assert_eq!(past_tense(""), "");
    assert_eq!(past_tense("Billing"), "Billing");
}

#[test]
fn sizes_and_counts_read_as_people_say_them() {
    assert_eq!(size_text(512), "512 bytes");
    assert_eq!(size_text(12 * 1024), "12 KB");
    assert_eq!(size_text(3 * 1024 * 1024 + 512 * 1024), "3.5 MB");
    assert_eq!(kfmt(999.0), "999");
    assert_eq!(kfmt(1200.0), "1.2K");
    assert_eq!(kfmt(1_500_000.0), "1.5M");
}

// ---- commands -------------------------------------------------------------------------------------------- #

#[test]
fn commands_are_read_with_their_aliases() {
    let parsed = parse_command("/exit").unwrap();
    assert_eq!(parsed.name, "/quit");
    assert_eq!(parsed.line, "/quit");
    assert!(parsed.known);
    let parsed = parse_command("/clear now").unwrap();
    assert_eq!(parsed.name, "/new");
    assert_eq!(parsed.arg, "now");
    let parsed = parse_command("/branch").unwrap();
    assert_eq!(parsed.name, "/fork");
    let parsed = parse_command("/rename a title").unwrap();
    assert_eq!(parsed.name, "/rename");
    assert_eq!(parsed.arg, "a title");
    // not a command
    assert!(parse_command("hello").is_none());
    assert!(parse_command(" /exit").is_none(), "a space first: sent to the model");
    assert!(parse_command("").is_none());
    assert!(parse_command("/").is_none());
    // a word after / that is no command of ours is still read (to say the nearest)
    let parsed = parse_command("/quitt").unwrap();
    assert!(!parsed.known);
    assert_eq!(parsed.name, "/quitt");
}

#[test]
fn built_in_commands_are_listed_and_reserved() {
    let names = command_names();
    for expected in [
        "/quit",
        "/new",
        "/fork",
        "/model",
        "/effort",
        "/thinking",
        "/footer",
        "/stats",
        "/theme",
        "/resume",
        "/rename",
        "/help",
        "/status",
        "/usage",
        "/login",
        "/logout",
        "/mcp",
        "/skills",
        "/diff",
        "/copy",
        "/context",
        "/undo",
        "/vim",
        "/mouse",
    ] {
        assert!(names.contains(&expected), "{expected} missing");
    }
    assert_eq!(names.len(), 24);
    assert_eq!(commands()[0].0, "/diff", "in menu order");
    assert!(BUSY_OK.contains(&"/help"));
    assert!(!BUSY_OK.contains(&"/model"));
    assert_eq!(NEEDS_ARG, ["/rename"]);
    assert_eq!(ALIASES[0], ("/exit", "/quit"));
}

#[test]
fn an_unknown_command_gets_the_nearest() {
    let names = command_names();
    assert_eq!(suggest_command("/quitt", &names), Some("/quit".to_string()));
    assert_eq!(suggest_command("/hepl", &names), Some("/help".to_string()));
    assert_eq!(suggest_command("/modle", &names), Some("/model".to_string()));
    assert_eq!(suggest_command("/zzzzzzzz", &names), None);
    assert!(is_bare_command("/init"));
    assert!(is_bare_command("/my-command"));
    assert!(!is_bare_command("/init now"));
    assert!(!is_bare_command("init"));
}

// ---- commands run in a row --------------------------------------------------------------------------------- #

#[test]
fn commands_are_summed_up_by_their_kind() {
    assert_eq!(command_kind("ls -la"), "list");
    assert_eq!(command_kind("cat a.txt"), "read");
    assert_eq!(command_kind("grep -r x ."), "search");
    assert_eq!(command_kind("git grep x"), "search");
    assert_eq!(command_kind("cargo test"), "run");
    assert_eq!(command_kind("cd src && ls"), "list");
    assert_eq!(command_kind("cat > out.txt << EOF"), "run", "a redirect writes");
    assert_eq!(command_kind("echo hi > /dev/null"), "run");
    assert_eq!(command_kind("sed -i s/a/b/ f"), "run");
    assert_eq!(command_kind("find . -delete"), "run");
    assert_eq!(command_kind("echo hi | tee log"), "run");
    assert_eq!(command_kind("  "), "run");
    assert_eq!(summary_text(&["ls".into()], false), "Listed 1 directory");
    assert_eq!(
        summary_text(
            &["ls".into(), "cat a".into(), "cat b".into(), "cargo test".into()],
            false
        ),
        "Read 2 files, listed 1 directory, ran 1 shell command"
    );
    assert_eq!(summary_text(&["ls".into()], true), "Listing 1 directory…");
    assert_eq!(summary_text(&[], false), "");
}

#[test]
fn a_bash_result_splits_into_its_parts() {
    let (body, ok, status) = bash_parts("out\nmore\n[exit 0, 1.2s]");
    assert_eq!(body, "out\nmore");
    assert!(ok);
    assert_eq!(status, "1.2s");
    let (body, ok, status) = bash_parts("oops\n[exit 2, 0.5s]");
    assert_eq!(body, "oops");
    assert!(!ok);
    assert_eq!(status, "exit 2 · 0.5s");
    let (body, ok, status) = bash_parts("just output");
    assert_eq!(body, "just output");
    assert!(!ok);
    assert_eq!(status, "not run");
}

#[test]
fn a_failed_commands_tail_is_counted_first() {
    let body: String = (1..=20).map(|i| format!("line {i}\n")).collect();
    let tail = tail_lines(&body, 5, " (ctrl+o)");
    assert_eq!(tail.len(), 5);
    assert_eq!(tail[0], "… +16 earlier lines (ctrl+o)");
    assert_eq!(tail[4], "line 20");
    assert_eq!(tail_lines("one\ntwo\n", 5, ""), ["one", "two"]);
}

// ---- the app --------------------------------------------------------------------------------------------- #

fn app() -> InteractiveApp {
    InteractiveApp::new(Palette::dark(), 80).with_model("gpt-5 · high")
}

#[test]
fn typing_goes_into_the_input_and_enter_sends_it() {
    let mut app = app();
    let now = Instant::now();
    for ch in "hi".chars() {
        app.press(Key::Char(ch), now);
    }
    assert_eq!(app.input.text(), "hi");
    assert_eq!(app.press(Key::Enter, now), Action::Send("hi".into()));
    assert!(app.input.is_empty(), "the input is cleared on send");
    assert_eq!(app.history.strings(), ["hi"]);
}

#[test]
fn enter_on_an_empty_input_sends_nothing() {
    let mut app = app();
    assert_eq!(app.press(Key::Enter, Instant::now()), Action::None);
}

#[test]
fn a_worker_is_stopped_or_quit_from_the_keys() {
    let mut app = app();
    let now = Instant::now();
    app.busy = true;
    assert_eq!(app.press(Key::Escape, now), Action::Interrupt);
    assert!(app.stopping);
    let mut idle = self::app();
    assert_eq!(idle.press(Key::CtrlD, Instant::now()), Action::Quit);
    let mut working = self::app();
    working.busy = true;
    assert_eq!(
        working.press(Key::CtrlD, now),
        Action::None,
        "the first is said, not done"
    );
    assert_eq!(working.press(Key::CtrlD, now + Duration::from_secs(1)), Action::Quit);
}

#[test]
fn esc_twice_clears_the_input_or_rewinds() {
    let mut app = app();
    let now = Instant::now();
    app.input.set_text("half written");
    assert_eq!(app.press(Key::Escape, now), Action::None);
    assert_eq!(app.input.text(), "half written");
    assert_eq!(app.press(Key::Escape, now + Duration::from_millis(300)), Action::None);
    assert!(app.input.is_empty());
    assert_eq!(app.history.strings(), ["half written"], "cleared, not lost");
    // empty: the second one rewinds
    assert_eq!(app.press(Key::Escape, now + Duration::from_secs(5)), Action::None);
    assert_eq!(app.press(Key::Escape, now + Duration::from_secs(5)), Action::Rewind);
    // a slow second press only says it again
    assert_eq!(app.press(Key::Escape, now), Action::None);
    assert_eq!(app.press(Key::Escape, now + Duration::from_secs(2)), Action::None);
}

#[test]
fn a_queued_message_is_taken_back_with_up() {
    let mut app = app();
    app.busy = true;
    app.queued.push("queued text".into());
    assert_eq!(app.press(Key::Up, Instant::now()), Action::TakeBack);
    assert_eq!(app.last_queued().as_deref(), Some("queued text"));
    assert_eq!(app.pop_queued().as_deref(), Some("queued text"));
    assert!(app.queued.is_empty());
}

#[test]
fn up_and_down_walk_the_history() {
    let mut app = app();
    app.history.push("first");
    app.history.push("second");
    let now = Instant::now();
    app.press(Key::Up, now);
    assert_eq!(app.input.text(), "second");
    app.press(Key::Up, now);
    assert_eq!(app.input.text(), "first");
    app.press(Key::Down, now);
    assert_eq!(app.input.text(), "second");
    app.press(Key::Down, now);
    assert!(app.input.is_empty(), "past the newest: back to what was typed");
}

#[test]
fn the_menu_follows_what_is_typed() {
    let mut app = app();
    app.files = vec!["src/main.rs".into(), "src/lib.rs".into(), "docs/usage.md".into()];
    app.input.set_text("/");
    app.suggest();
    assert_eq!(app.menu().len(), command_names().len());
    assert_eq!(app.menu()[0].label, "/diff", "in menu order");
    app.input.set_text("/he");
    app.suggest();
    assert_eq!(app.menu().first().map(|r| r.label.clone()), Some("/help".to_string()));
    app.input.set_text("@src");
    app.suggest();
    let labels: Vec<&str> = app.menu().iter().map(|r| r.label.as_str()).collect();
    assert_eq!(labels, ["@src/main.rs ", "@src/lib.rs "]);
    app.input.set_text("@sr");
    app.suggest();
    assert_eq!(app.menu().len(), 2);
    // a folder goes in without the space after it
    app.files = vec!["src/".into()];
    app.input.set_text("@s");
    app.suggest();
    assert_eq!(app.menu()[0].label, "@src/");
    assert_eq!(app.menu()[0].detail, "folder");
    app.input.set_text("plain text");
    app.suggest();
    assert!(app.menu().is_empty());
}

#[test]
fn a_line_is_classified_as_it_is_sent() {
    let app = app();
    assert!(matches!(app.classify("hello"), SentLine::Message(text) if text == "hello"));
    assert!(matches!(app.classify("/exit"), SentLine::Slash(cmd) if cmd.name == "/quit"));
    assert!(matches!(app.classify("!ls"), SentLine::Shell(text) if text == "!ls"));
    assert!(matches!(app.classify("!!ls"), SentLine::Shell(text) if text == "!!ls"));
    assert!(
        matches!(app.classify(" /exit"), SentLine::Message(_)),
        "a space first: to the model"
    );
}

#[test]
fn events_land_in_the_log() {
    let mut app = app();
    app.observe(&event("model_call", json!({})));
    app.observe(&event("delivered", json!({"text": "hello"})));
    app.observe(&text_delta("an answer\n\n"));
    let log: String = app.log.lines().join("\n");
    assert!(log.contains("hello"), "{log}");
    assert!(log.contains("an answer"), "{log}");
    // and the marks are your messages' lines
    assert_eq!(app.log.marks().len(), 1);
}

#[test]
fn the_screen_draws_input_footer_and_log() {
    let mut app = app();
    app.observe(&event("delivered", json!({"text": "hello"})));
    app.input.set_text("typing");
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal.draw(|f| app.draw(f)).unwrap();
    let buffer = terminal.backend().buffer();
    let area = *buffer.area();
    let text: Vec<String> = (0..area.height)
        .map(|y| (0..area.width).map(|x| buffer[(x, y)].symbol().to_string()).collect())
        .collect();
    let joined = text.join("\n");
    assert!(joined.contains("hello"), "{joined}");
    assert!(joined.contains("› typing"), "{joined}");
    assert!(joined.contains("gpt-5 · high"), "{joined}");
}

#[test]
fn context_edits_go_straight_to_the_log_without_animating_a_bar() {
    let mut app = app();
    app.set_level(Some(0.8));
    app.footer.window = Some(100_000);
    app.context_window = Some(100_000.0);
    app.observe(&event(
        "transcript_edit",
        json!({"tokens_before":80000,"tokens_after_est":30000}),
    ));
    assert!(!app.animating());
    assert!(app.log.lines().join("\n").contains("80.0K → ≈30.0K"));
}

#[test]
fn the_slam_plays_and_ends() {
    let mut app = app();
    let now = Instant::now();
    app.play_slam(0.8, 0.3, "80K → 30K", true);
    assert!(app.animating());
    assert!(app.tick(now));
    assert!(!app.tick(now + Duration::from_secs(10)));
    assert!(!app.animating(), "the slam is over and dropped");
}

#[test]
fn the_activity_line_names_what_runs_and_what_waits() {
    let mut app = app();
    app.busy = true;
    app.turn_t0 = Instant::now();
    app.queued.push("later".into());
    let spans = app.activity(Instant::now());
    let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
    assert!(text.contains("Thinking…"), "{text}");
    assert!(text.contains("esc to interrupt"), "{text}");
    assert!(text.contains("↳ later · at the next step · ↑ takes it back"), "{text}");
    // not busy: nothing
    app.busy = false;
    assert!(app.activity(Instant::now()).is_empty());
}

#[test]
fn keys_from_the_terminal() {
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let key = |code, modifiers| KeyEvent::new(code, modifiers);
    assert_eq!(
        key_of(&CrosstermEvent::Key(key(KeyCode::Char('a'), KeyModifiers::NONE))),
        Some(Key::Char('a'))
    );
    assert_eq!(
        key_of(&CrosstermEvent::Key(key(KeyCode::Char('o'), KeyModifiers::CONTROL))),
        Some(Key::CtrlO)
    );
    assert_eq!(
        key_of(&CrosstermEvent::Key(key(KeyCode::Enter, KeyModifiers::ALT))),
        Some(Key::NewLine)
    );
    assert_eq!(
        key_of(&CrosstermEvent::Key(key(KeyCode::Enter, KeyModifiers::SHIFT))),
        Some(Key::NewLine)
    );
    assert_eq!(
        key_of(&CrosstermEvent::Key(key(KeyCode::Enter, KeyModifiers::NONE))),
        Some(Key::Enter)
    );
    assert_eq!(
        key_of(&CrosstermEvent::Key(key(KeyCode::Up, KeyModifiers::ALT))),
        Some(Key::AltUp)
    );
    assert_eq!(
        key_of(&CrosstermEvent::Key(key(KeyCode::Left, KeyModifiers::CONTROL))),
        Some(Key::WordLeft)
    );
    assert_eq!(
        key_of(&CrosstermEvent::Key(key(KeyCode::Char('p'), KeyModifiers::ALT))),
        Some(Key::AltP)
    );
    assert_eq!(key_of(&CrosstermEvent::Resize(10, 10)), None);
    // a key released is not pressed again
    let mut released = key(KeyCode::Char('a'), KeyModifiers::NONE);
    released.kind = ratatui::crossterm::event::KeyEventKind::Release;
    assert_eq!(key_of(&CrosstermEvent::Key(released)), None);
}

#[test]
fn a_step_reads_a_paste_and_a_resize() {
    let mut app = app();
    let now = Instant::now();
    let step = app.step(CrosstermEvent::Paste("one\ntwo\r\nthree".into()), now);
    assert_eq!(step, Step::Redraw);
    // a paste goes in as text, line endings normalised
    assert_eq!(app.input.text(), "one\ntwo\nthree");
    let step = app.step(CrosstermEvent::Resize(120, 40), now);
    assert_eq!(step, Step::Redraw);
    assert_eq!(app.log.width(), 120);
    let step = app.step(
        CrosstermEvent::Key(ratatui::crossterm::event::KeyEvent::new(
            ratatui::crossterm::event::KeyCode::Char('x'),
            ratatui::crossterm::event::KeyModifiers::NONE,
        )),
        now,
    );
    assert_eq!(step, Step::Redraw);
    assert_eq!(app.input.text(), "one\ntwo\nthreex");
}

#[test]
fn the_screen_mode_is_the_full_screen_unless_asked() {
    assert_eq!(ScreenMode::detect(None), ScreenMode::FullScreen);
    assert_eq!(ScreenMode::detect(Some(true)), ScreenMode::FullScreen);
    assert_eq!(ScreenMode::detect(Some(false)), ScreenMode::Inline);
    assert_eq!(ScreenMode::default(), ScreenMode::FullScreen);
    assert_eq!(SCROLLBACK_LINES, 5000);
}

#[derive(Clone, Default)]
struct FakeTerminalControl {
    events: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    fail_next: std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<String>>>,
}

impl FakeTerminalControl {
    fn fail_next(&self, step: &str) {
        self.fail_next.lock().unwrap().push_back(step.to_string());
    }

    fn step(&self, name: &str) -> Result<()> {
        self.events.lock().unwrap().push(name.to_string());
        let fail = self
            .fail_next
            .lock()
            .unwrap()
            .front()
            .map(|next| next == name)
            .unwrap_or(false);
        if fail {
            self.fail_next.lock().unwrap().pop_front();
            return Err(crate::TuiError::Io(std::io::Error::other("simulated")));
        }
        Ok(())
    }
}

impl TerminalControl for FakeTerminalControl {
    fn leave_alternate_screen(&mut self) -> Result<()> {
        self.step("leave_alt")
    }

    fn show_cursor_and_wrap(&mut self) -> Result<()> {
        self.step("cursor_wrap")
    }

    fn disable_raw_mode(&mut self) -> Result<()> {
        self.step("raw_off")
    }

    fn write_scrollback(&mut self, lines: &[String]) -> Result<()> {
        let mut events = self.events.lock().unwrap();
        events.push("scrollback".to_string());
        for line in lines {
            events.push(format!("line:{line}"));
        }
        Ok(())
    }
}

fn session_with_control(mode: ScreenMode, control: FakeTerminalControl) -> TerminalSession {
    let terminal = Terminal::with_options(
        ratatui::backend::CrosstermBackend::new(std::io::stdout()),
        ratatui::TerminalOptions {
            viewport: ratatui::Viewport::Fixed(ratatui::layout::Rect::new(0, 0, 10, 10)),
        },
    )
    .expect("a fixed-viewport terminal needs no tty");
    TerminalSession {
        terminal,
        mode,
        entered: true,
        control: Box::new(control),
    }
}

#[test]
fn leaving_restores_raw_mode_and_cursor_before_writing_scrollback() {
    let fake = FakeTerminalControl::default();
    let mut session = session_with_control(ScreenMode::FullScreen, fake.clone());
    session.leave(&["one".into(), String::new(), "two".into()], 10).unwrap();
    assert_eq!(
        fake.events.lock().unwrap().as_slice(),
        [
            "leave_alt".to_string(),
            "cursor_wrap".to_string(),
            "raw_off".to_string(),
            "scrollback".to_string(),
            "line:one".to_string(),
            "line:two".to_string(),
        ]
    );
    // Leaving again does nothing.
    let seen = fake.events.lock().unwrap().len();
    session.leave(&["three".into()], 10).unwrap();
    assert_eq!(fake.events.lock().unwrap().len(), seen);
}

#[test]
fn a_failed_restore_keeps_entered_true_and_drop_tries_again() {
    let fake = FakeTerminalControl::default();
    fake.fail_next("raw_off");
    let mut session = session_with_control(ScreenMode::FullScreen, fake.clone());
    assert!(session.leave(&["scrollback line".into()], 10).is_err());
    assert!(session.entered, "entered stays true until restore succeeds");
    assert!(!fake.events.lock().unwrap().iter().any(|event| event == "scrollback"));
    drop(session);
    let events = fake.events.lock().unwrap();
    assert_eq!(events.iter().filter(|e| *e == "leave_alt").count(), 2);
    assert_eq!(events.iter().filter(|e| *e == "cursor_wrap").count(), 2);
    assert_eq!(events.iter().filter(|e| *e == "raw_off").count(), 2);
    assert!(!events.iter().any(|event| event == "scrollback"));
}

#[test]
fn the_backend_trait_is_usable_behind_a_dyn() {
    struct Fake {
        said: std::sync::Mutex<Vec<String>>,
    }
    impl TuiBackend for Fake {
        fn model(&self) -> String {
            "fake".into()
        }
        fn context_level(&self) -> Option<f64> {
            Some(0.5)
        }
        fn submit(&self, message: String) -> BackendFuture<'_, Result<()>> {
            self.said.lock().unwrap().push(message);
            Box::pin(async { Ok(()) })
        }
        fn interrupt(&self) -> BackendFuture<'_, Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn slash(&self, name: String, _arg: String) -> BackendFuture<'_, Result<SlashOutcome>> {
            Box::pin(async move { Ok(SlashOutcome::Said(name)) })
        }
        fn rewind(&self) -> BackendFuture<'_, Result<Option<String>>> {
            Box::pin(async { Ok(None) })
        }
        fn models(&self) -> BackendFuture<'_, Result<Vec<Row>>> {
            Box::pin(async { Ok(vec![Row::new("m", "")]) })
        }
        fn set_model(&self, _model: String) -> BackendFuture<'_, Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn sessions(&self) -> BackendFuture<'_, Result<Vec<Row>>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn resume(&self, _session: String) -> BackendFuture<'_, Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn files(&self, _prefix: String) -> BackendFuture<'_, Result<Vec<String>>> {
            Box::pin(async { Ok(Vec::new()) })
        }
    }
    let fake: Box<dyn TuiBackend> = Box::new(Fake {
        said: std::sync::Mutex::new(Vec::new()),
    });
    assert_eq!(fake.model(), "fake");
    assert_eq!(fake.context_level(), Some(0.5));
    let outcome = run(fake.slash("/help".into(), String::new())).unwrap();
    assert_eq!(outcome, SlashOutcome::Said("/help".into()));
    run(fake.submit("go".into())).unwrap();
    let mut events = fake.events();
    assert!(
        run(futures_util::StreamExt::next(&mut events)).is_none(),
        "an empty turn"
    );
}

#[test]
fn the_menu_in_the_middle_of_a_message_offers_skills_only() {
    let mut app = app();
    app.message_commands = vec![Row::new("/model", "m"), Row::new("/deploy", "ship")];
    app.skills = vec!["/deploy".into(), "/debug".into()];
    let labels = |app: &mut InteractiveApp, text: &str| -> Vec<String> {
        app.input.set_text(text);
        app.suggest();
        app.menu().iter().map(|r| r.label.clone()).collect()
    };
    assert_eq!(labels(&mut app, "run /de"), ["/deploy", "/debug"]);
    assert_eq!(labels(&mut app, "use /deploy then /de"), ["/debug"]);
    assert!(labels(&mut app, "run /mo").is_empty());
    let bare = labels(&mut app, "/mo");
    assert_eq!(bare.first().map(String::as_str), Some("/model"));
    assert!(bare.iter().all(|l| l.starts_with("/mo")), "{bare:?}");
    assert_eq!(labels(&mut app, "/deploy then /de"), ["/debug"]);
    assert!(labels(&mut app, "example `run /de").is_empty());
    assert!(labels(&mut app, "example\n```sh\nrun /de").is_empty());
    assert_eq!(labels(&mut app, "`run /deploy` then /de"), ["/deploy", "/debug"]);
    // Non-ASCII text before and after the cursor counts characters, not bytes.
    assert_eq!(labels(&mut app, "café /de"), ["/deploy", "/debug"]);
    app.input.set_text("café /de then ü");
    for _ in 0.." then ü".chars().count() {
        app.input.left();
    }
    app.suggest();
    let found: Vec<&str> = app.menu().iter().map(|r| r.label.as_str()).collect();
    assert_eq!(found, ["/deploy", "/debug"]);
}

#[test]
fn enter_completes_an_inline_skill_without_sending_the_message() {
    let mut app = app();
    app.message_commands = vec![Row::new("/deploy", "ship it (skill)")];
    app.skills = vec!["/deploy".into()];
    let now = Instant::now();
    app.input.set_text("Please /dep");
    app.suggest();
    assert_eq!(app.menu()[0].label, "/deploy");
    assert_eq!(app.press(Key::Enter, now), Action::None);
    assert_eq!(app.input.text(), "Please /deploy ");
    // No second space when one already follows the cursor.
    app.input.set_text("Please /dep staging");
    app.input.home();
    for _ in 0..11 {
        app.input.right();
    }
    app.suggest();
    assert_eq!(app.menu()[0].label, "/deploy");
    assert_eq!(app.press(Key::Enter, now), Action::None);
    assert_eq!(app.input.text(), "Please /deploy staging");
    assert_eq!(app.input.cursor(), "Please /deploy".len());
}

// ---- parity additions ------------------------------------------------------------------------------------- #

#[test]
fn menu_keys_move_and_accept_the_highlighted_row() {
    let mut app = app();
    let now = Instant::now();
    app.input.set_text("/");
    app.suggest();
    assert_eq!(app.menu()[0].label, "/diff");
    assert_eq!(app.press(Key::Down, now), Action::None);
    assert_eq!(app.menu_at(), 1);
    assert_eq!(app.press(Key::CtrlN, now), Action::None);
    assert_eq!(app.menu_at(), 2);
    assert_eq!(app.press(Key::Up, now), Action::None);
    assert_eq!(app.menu_at(), 1);
    // Tab accepts the row into the input
    assert_eq!(app.press(Key::Tab, now), Action::None);
    assert_eq!(app.input.text(), "/undo");
    // /rename needs an argument: accepting it inserts a space and waits
    app.input.set_text("/ren");
    app.suggest();
    assert_eq!(app.press(Key::Enter, now), Action::None);
    assert_eq!(app.input.text(), "/rename ");
    // any other command submits on Enter and sends it
    app.input.set_text("/hel");
    app.suggest();
    assert_eq!(app.press(Key::Enter, now), Action::Send("/help".into()));
}

#[test]
fn a_placeholder_is_removed_whole_and_typing_inside_moves_past_it() {
    let mut input = InputArea::from_text("see [Image #1] here");
    // place the cursor inside the placeholder
    input.home();
    for _ in 0..8 {
        input.right();
    }
    input.insert_text("X");
    assert_eq!(input.text(), "see [Image #1]X here");
    // Backspace at the end of the token removes the whole token
    input.home();
    for _ in 0..14 {
        input.right();
    }
    input.backspace();
    assert_eq!(input.text(), "see X here");
    // Delete at the start of a placeholder removes it whole too
    let mut input = InputArea::from_text("a [Pasted text #1 +3 lines] b");
    input.home();
    input.right();
    input.right();
    input.delete();
    assert_eq!(input.text(), "a  b");
}

#[test]
fn a_backslash_before_the_cursor_starts_a_new_line() {
    let mut app = app();
    let now = Instant::now();
    app.input.set_text("ab\\cd");
    for _ in 0..2 {
        app.press(Key::Left, now);
    }
    assert_eq!(app.press(Key::Enter, now), Action::None);
    assert_eq!(app.input.text(), "ab\ncd");
}

#[test]
fn transport_fallback_is_shown_once_without_a_retry_count() {
    let mut r = renderer();
    r.handle(&text_delta("unfinished output"));
    r.handle(&event(
        "transport_fallback",
        json!({"message": "Falling back from WebSockets to HTTPS transport.", "detail": "The connection closed."}),
    ));
    let text: String = r
        .entries()
        .iter()
        .map(|e| format!("{e:?}"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("Falling back from WebSockets"), "{text}");
    assert!(text.contains("The connection closed."), "{text}");
    assert!(!text.contains("attempt"), "{text}");
    assert!(r.entries().iter().any(|e| matches!(e, Entry::Notice(_, "warn"))));
}

#[test]
fn live_thinking_is_hidden_unless_full() {
    let mut r = Renderer::new(Palette::dark(), 100);
    r.live = true;
    r.handle(&reasoning_delta("**Reading files**"));
    r.handle(&reasoning_delta(" two of them\n"));
    r.handle(&event(
        "stream",
        json!({"event": "response.output_item.done", "data": {}}),
    ));
    assert!(r.lines().is_empty(), "titles mode leaves live thinking out");
    r.expanded = true;
    assert!(text_of(&r.lines()).join(" ").contains("two of them"));
    let mut r = Renderer::new(Palette::dark(), 100);
    r.live = true;
    r.thinking = Thinking::Full;
    r.handle(&reasoning_delta("**Reading files**"));
    r.handle(&reasoning_delta(" two of them\n"));
    r.handle(&event(
        "stream",
        json!({"event": "response.output_item.done", "data": {}}),
    ));
    assert!(
        matches!(&r.entries()[0], Entry::Thought(t) if t == "Read files"),
        "{:?}",
        r.entries()
    );
}

#[test]
fn retry_with_a_retry_layer_and_network_wait_says_it() {
    let mut r = renderer();
    r.handle(&event(
        "retry",
        json!({"reason": "connection refused", "detail": "connect failed", "layer": "request", "attempt": 1,
               "max_retries": 4, "wait_s": 2, "waiting_for_network": true}),
    ));
    assert_eq!(
        r.retrying(),
        Some("Waiting for network · connection refused: is the server running at the server? · request retry 1/4")
    );
}

#[test]
fn a_network_wait_flags_a_refused_connection_to_the_configured_server() {
    let mut r = renderer();
    r.server = "127.0.0.1:4000".to_string();
    r.handle(&event("retry", json!({"reason": "connection refused", "wait_s": 1})));
    assert_eq!(
        r.retrying(),
        Some("connection refused: is the server running at 127.0.0.1:4000? · attempt 2")
    );
}

#[test]
fn user_attachments_are_listed_under_the_message() {
    let mut r = renderer();
    r.user_with_attachments("look [Image #1]", &["[Image #1] shot.png · 12 KB".into()]);
    let text = text_of(&r.lines());
    assert!(text.iter().any(|l| l.contains("look [Image #1]")), "{text:?}");
    assert!(
        text.iter().any(|l| l.contains("⎿  [Image #1] shot.png · 12 KB")),
        "{text:?}"
    );
    // a delivered event with images shows the count in words
    let mut r = renderer();
    r.handle(&event(
        "delivered",
        json!({"text": "look", "images": [json!({}), json!({})]}),
    ));
    let text = text_of(&r.lines());
    assert!(text.iter().any(|l| l.contains("2 images")), "{text:?}");
}

#[test]
fn help_pages_with_the_arrow_keys() {
    let mut app = app();
    let now = Instant::now();
    app.input.set_text("/");
    app.suggest();
    assert_eq!(app.press(Key::Char('?'), now), Action::None);
    // on a non-empty input '?' is typed, not help
    assert!(!app.help());
    app.input = InputArea::new();
    app.menu.clear();
    assert_eq!(app.press(Key::Char('?'), now), Action::None);
    assert!(app.help());
    assert_eq!(app.press(Key::Down, now), Action::None);
    assert_eq!(app.help_page, 1);
    assert_eq!(app.press(Key::Up, now), Action::None);
    assert_eq!(app.help_page, 0);
    assert_eq!(app.press(Key::Escape, now), Action::None);
    assert!(!app.help());
}

#[test]
fn ctrl_r_and_alt_p_ask_for_their_pickers() {
    let mut app = app();
    let now = Instant::now();
    assert_eq!(app.press(Key::CtrlR, now), Action::HistorySearch);
    app.busy = true;
    assert_eq!(app.press(Key::AltP, now), Action::None);
    app.busy = false;
    assert_eq!(app.press(Key::AltP, now), Action::ModelPicker);
    // history search rows list what was sent, newest first
    app.history.push("first");
    app.history.push("second\nline");
    let rows = app.search_history_rows();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].label, "second");
    assert_eq!(rows[0].detail, "+1 lines");
    assert_eq!(rows[1].label, "first");
}

#[test]
fn a_queued_message_taken_back_restores_prefill() {
    let mut app = app();
    app.busy = true;
    app.queued.push("queued text".into());
    assert_eq!(app.press(Key::Up, Instant::now()), Action::TakeBack);
    let text = app.pop_queued().unwrap();
    app.prefill(&text);
    assert_eq!(app.input.text(), "queued text");
}

// ---- terminal input regressions --------------------------------------------------------------------------- #

#[test]
fn terminal_key_conversion_keeps_control_and_alt_bindings_distinct() {
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let event = |code, modifiers| CrosstermEvent::Key(KeyEvent::new(code, modifiers));

    assert_eq!(
        key_of(&event(KeyCode::Char('b'), KeyModifiers::CONTROL)),
        Some(Key::Left)
    );
    assert_eq!(
        key_of(&event(KeyCode::Char('f'), KeyModifiers::CONTROL)),
        Some(Key::CtrlF)
    );
    assert_eq!(
        key_of(&event(KeyCode::Char('j'), KeyModifiers::CONTROL)),
        Some(Key::NewLine)
    );
    assert_eq!(
        key_of(&event(KeyCode::BackTab, KeyModifiers::SHIFT)),
        Some(Key::BackTab)
    );
    assert_eq!(
        key_of(&event(KeyCode::Left, KeyModifiers::CONTROL)),
        Some(Key::WordLeft)
    );
    assert_eq!(key_of(&event(KeyCode::Char('P'), KeyModifiers::ALT)), Some(Key::AltP));
    assert_eq!(
        key_of(&event(KeyCode::Char('q'), KeyModifiers::CONTROL | KeyModifiers::ALT,)),
        None
    );
    assert_eq!(
        key_of(&event(KeyCode::Char('B'), KeyModifiers::CONTROL)),
        Some(Key::Left)
    );
}

#[test]
fn app_step_preserves_menu_selection_and_dismisses_it_with_escape() {
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let mut app = app();
    let now = Instant::now();
    app.input.set_text("/");
    app.suggest();
    app.press(Key::Down, now);
    assert_eq!(app.menu_at(), 1);

    assert_eq!(
        app.step(
            CrosstermEvent::Key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL,)),
            now,
        ),
        Step::Redraw
    );
    assert_eq!(app.menu_at(), 2);

    assert_eq!(
        app.step(
            CrosstermEvent::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            now,
        ),
        Step::Redraw
    );
    assert!(app.menu().is_empty());
}

#[test]
fn app_step_ctrl_c_clears_input_and_ctrl_o_toggles_expanded_rendering() {
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let mut app = app();
    let now = Instant::now();
    app.input.set_text("unfinished");
    assert_eq!(
        app.step(
            CrosstermEvent::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL,)),
            now,
        ),
        Step::Redraw
    );
    assert!(app.input.is_empty());

    for expected in [true, false] {
        assert_eq!(
            app.step(
                CrosstermEvent::Key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL,)),
                now,
            ),
            Step::Redraw
        );
        assert_eq!(app.renderer.expanded, expected);
    }
}

#[test]
fn multiline_history_round_trips_even_with_matching_first_lines() {
    let mut app = app();
    app.history.push("same first line\nolder tail");
    app.history.push("same first line\nnewer tail");
    app.input.set_text("draft text");
    let now = Instant::now();

    app.press(Key::CtrlP, now);
    assert_eq!(app.input.text(), "same first line\nnewer tail");
    app.press(Key::CtrlP, now);
    assert_eq!(app.input.text(), "same first line\nolder tail");
    app.press(Key::CtrlN, now);
    assert_eq!(app.input.text(), "same first line\nnewer tail");
    app.press(Key::CtrlN, now);
    assert_eq!(app.input.text(), "draft text", "history preserves the draft");
    app.input.set_text("");
    app.apply_history_pick(Some(1));
    assert_eq!(app.input.text(), "same first line\nolder tail");
}

#[test]
fn a_partial_reply_is_drawn_before_the_stream_finishes() {
    let mut renderer = renderer();
    renderer.handle(&text_delta("Visible before newline"));

    let lines = text_of(&renderer.lines()).join("\n");
    assert!(lines.contains("Visible before newline"), "{lines:?}");
}

#[test]
fn scrolling_stays_anchored_when_stream_output_adds_lines() {
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let mut app = app();
    let initial = [
        "line one",
        "line two",
        "line three",
        "line four",
        "line five",
        "line six",
    ]
    .into_iter()
    .map(Line::raw)
    .collect();
    app.log.set_rendered(80, 0, initial, Vec::new());
    let now = Instant::now();
    assert_eq!(
        app.step(
            CrosstermEvent::Key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE)),
            now,
        ),
        Step::Redraw
    );
    assert!(app.log.offset() > 0);
    let anchored = app.log.view(4);

    let extra = ["streamed line seven", "streamed line eight"]
        .into_iter()
        .map(Line::raw)
        .collect();
    app.log.set_rendered(80, 6, extra, Vec::new());
    let after_growth = app.log.view(4);
    assert_eq!(after_growth[0], anchored[0]);
    assert_eq!(after_growth[1], anchored[1]);
}

#[test]
fn tail_lines_handles_zero_and_one_limits_without_underflow() {
    assert!(tail_lines("a\nb\nc\n", 0, "").is_empty());
    assert_eq!(tail_lines("a\nb\nc\n", 1, ""), vec!["… +3 earlier lines"]);
}

#[test]
fn bash_parts_parses_single_line_status_and_command_kind_distinguishes_git_grep() {
    assert_eq!(bash_parts("[exit 0, 0.2s]"), (String::new(), true, "0.2s".to_string()));
    assert_eq!(bash_parts("[exit 0]"), (String::new(), true, String::new()));
    assert_eq!(command_kind("git status"), "run");
    assert_eq!(command_kind("git diff"), "run");
    assert_eq!(command_kind("git grep needle"), "search");
}

#[test]
fn render_pending_never_leaks_reasoning_deltas_into_reply() {
    let mut renderer = renderer();
    renderer.thinking = Thinking::Off;
    renderer.write("secret thought", "reasoning");
    let lines = text_of(&renderer.lines()).join("\n");
    assert!(!lines.contains("secret thought"), "{lines:?}");

    renderer.thinking = Thinking::Full;
    let lines = text_of(&renderer.lines()).join("\n");
    assert!(lines.contains("│ secret thought"), "{lines:?}");
    assert!(!lines.contains("├─ secret thought"), "{lines:?}");
}

#[test]
fn retry_clears_truncated_command_group_state() {
    let mut renderer = renderer();
    renderer.handle(&event("model_call", json!({})));
    renderer.handle(&event(
        "tool_start",
        json!({"name": "bash", "args": {"command": "echo hi"}}),
    ));
    assert!(renderer.group_at.is_some());
    assert!(renderer.tool.is_some());
    assert!(!renderer.entries().is_empty());

    renderer.handle(&event("retry", json!({"status": 502, "wait_s": 1.0, "attempt": 1})));
    assert!(renderer.retry_until.is_some());
    assert!(renderer.entries().is_empty());
    assert!(renderer.group_at.is_none());
    assert!(renderer.group.is_none());
    assert!(renderer.tool.is_none());
    // Follow-up tool_start must not panic on stale group_at.
    renderer.handle(&event(
        "tool_start",
        json!({"name": "bash", "args": {"command": "echo again"}}),
    ));
    assert!(renderer.group_at.is_some());
}

#[test]
fn tick_refreshes_running_tool_live_tail() {
    let dir = std::env::temp_dir().join(format!("drakon-tui-live-tail-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let out_file = dir.join("bash.out");
    std::fs::write(&out_file, "$ sleep 1\nfirst line\n").unwrap();

    let mut app = app();
    app.busy = true;
    app.observe(&event(
        "tool_start",
        json!({
            "name": "bash",
            "args": {"command": "sleep 1"},
            "output": out_file.to_string_lossy(),
        }),
    ));
    std::fs::write(&out_file, "$ sleep 1\nfirst line\nsecond live line\n").unwrap();
    app.renderer.tail_cache.as_mut().unwrap().checked -= Duration::from_secs(1);
    app.tick(Instant::now());
    let shown: String = app
        .activity(Instant::now())
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert!(shown.contains("second live line"), "{shown:?}");
    assert!(!app.log.lines().join("\n").contains("second live line"));

    app.press(Key::CtrlO, Instant::now());
    assert!(app.log.lines().join("\n").contains("second live line"));
    // Progress displays can rewrite their last line without changing the file size.
    std::fs::write(&out_file, "$ sleep 1\nfirst line\nnewest live line\n").unwrap();
    std::fs::File::open(&out_file)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH)
        .unwrap();
    app.renderer.tail_cache.as_mut().unwrap().checked -= Duration::from_secs(1);
    app.tick(Instant::now());
    let log = app.log.lines().join("\n");
    assert!(
        log.contains("newest live line") && !log.contains("second live line"),
        "{log:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn role_style_applies_bold_modifier_to_bold_roles() {
    let p = Palette::dark();
    assert!(!role_style(&p, "accent").add_modifier.contains(Modifier::BOLD));
    assert!(role_style(&p, "accent.bold").add_modifier.contains(Modifier::BOLD));
    assert!(!role_style(&p, "shell").add_modifier.contains(Modifier::BOLD));
    assert!(role_style(&p, "shell.bold").add_modifier.contains(Modifier::BOLD));
}

#[test]
fn turns_and_banner_have_freehand_gaps_and_closing_pipe() {
    let mut r = renderer();
    r.banner("gpt-6.2-sol", vec!["high".into()], "/tmp/project");
    r.user("first");
    r.handle(&text_delta("hello\n\n"));
    r.worked_for(0.0);
    r.user("second");
    r.handle(&text_delta("world\n\n"));
    r.worked_for(1.0);
    let rendered = r.lines();
    let lines = text_of(&rendered);
    let first_user = lines
        .iter()
        .position(|l| l.trim_end() == " › first")
        .expect("first user");
    assert_eq!(lines[first_user - 1], "", "blank gap after banner: {lines:?}");
    assert_eq!(lines[first_user + 1], " │", "pipe between user and reply: {lines:?}");
    assert_eq!(lines[first_user + 2], " ├─ hello", "{lines:?}");
    assert_eq!(lines[first_user + 3], " │", "pipe before turn close: {lines:?}");
    assert_eq!(lines[first_user + 4], " ╰─ ✓ Worked for 0s", "{lines:?}");
    assert_eq!(lines[first_user + 5], "", "blank gap after finished turn: {lines:?}");
    assert_eq!(lines[first_user + 6].trim_end(), " › second", "{lines:?}");
    assert_eq!(lines[first_user + 7], " │", "{lines:?}");
    assert_eq!(lines[first_user + 8], " ├─ world", "{lines:?}");
    assert_eq!(lines[first_user + 9], " │", "{lines:?}");
    assert_eq!(lines[first_user + 10], " ╰─ ✓ Worked for 1s", "{lines:?}");
    // The receipt's checkmark uses the ok role color, with the text in dim.
    let close_line = &rendered[first_user + 4];
    assert_eq!(close_line.spans[1].content, "✓ ");
    assert_eq!(close_line.spans[1].style.fg, Some(Palette::dark().ok.to_color()));
    assert_eq!(close_line.spans[2].style.fg, Some(Palette::dark().dim.to_color()));
}

#[test]
fn turn_receipts_expand_reflow_and_hide_without_losing_the_error() {
    let mut app = app();
    let now = Instant::now();
    app.begin_turn(Usage::default(), now);
    app.observe(&event("delivered", json!({"text":"test"})));
    app.ingest_at(&event("model_call", json!({})), now);
    app.ingest_at(&text_delta(""), now + Duration::from_millis(20));
    app.ingest_at(&text_delta("done"), now + Duration::from_millis(300));
    let usage = Usage::read(
        json!({"input_tokens":900,"output_tokens":100,"model_latency_s":2,"model_calls":1,"cost_usd":0.002})
            .as_object()
            .unwrap(),
    );
    app.finish_turn("replied", "", Receipt::new(usage, 6.0));
    let compact = app.log.lines().to_vec();
    let text = compact.join("\n");
    // The usage still has the cost an older version saved; the receipt shows none.
    assert!(
        text.contains("6.0s · 1.0k tok · 50.0 tok/s") && !text.contains('$'),
        "{text}"
    );
    assert!(!text.contains("TTFT"));
    app.press(Key::CtrlO, Instant::now());
    assert!(app.log.lines().join("\n").contains("TTFT 0.3s"));
    app.press(Key::CtrlO, Instant::now());
    assert_eq!(app.log.lines(), &compact);
    app.set_turn_stats(TurnStats::Detailed);
    app.renderer.set_width(40);
    app.sync_log();
    assert!(app.log.lines().join("\n").contains("TTFT 0.3s"));
    assert!(app
        .log
        .lines()
        .iter()
        .all(|s| width(s) <= 40 && !s.trim().starts_with('·') && !s.trim().ends_with('·')));
    app.set_turn_stats(TurnStats::Off);
    app.finish_turn("error", "could not connect", Receipt::default());
    let text = app.log.lines().join("\n");
    assert!(text.contains("could not connect") && text.contains("done"), "{text}");
    assert!(!text.contains("TTFT") && !text.contains("tok/s"));
}

#[test]
fn detailed_footer_keeps_the_custom_row_and_fits_the_context_at_each_width() {
    let mut app = app();
    app.set_status_line(Some("custom status".into()));
    app.footer.directory = "~/Projects/drakon".into();
    app.footer.connection = "local".into();
    app.footer.repo = Some(drakon_core::gitflow::RepoBrief {
        branch: "main".into(),
        added: 7,
        deleted: 2,
    });
    app.footer.usage = Usage::read(json!({"input_tokens":20000,"cached_tokens":17500,"cache_write_tokens":10,"output_tokens":300,"cost_usd":0.003}).as_object().unwrap());
    app.footer.window = Some(1_000_000);
    app.set_level(Some(0.082));
    let rows = |app: &mut InteractiveApp, cols| {
        let mut terminal = Terminal::new(TestBackend::new(cols, 20)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        let buffer = terminal.backend().buffer();
        (0..20)
            .map(|y| (0..cols).map(|x| buffer[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
    };
    for cols in [120, 80, 40] {
        let r = rows(&mut app, cols);
        assert!(r[17].contains("custom status"));
        assert!(r[18].contains("drakon") && r[18].contains("main"), "{r:?}");
        assert!(
            r[19].contains("↑") && r[19].contains("↓") && r[19].contains("CTX 8.2%/1.0M") && !r[19].contains('━'),
            "{r:?}"
        );
        if cols == 120 {
            for part in ["+7 -2", "(local) gpt-5 · high", "R 17.5k", "W 10", "CH 87.5%"] {
                assert!(r.join("\n").contains(part), "{part}: {r:?}");
            }
            assert!(!r.join("\n").contains("$0.003"), "{r:?}");
            assert!(!r[18].contains("? for shortcuts"));
        }
    }
    app.footer.style = FooterStyle::Compact;
    let compact = rows(&mut app, 80);
    assert!(
        compact[18].contains("custom status")
            && compact[19].contains("? for shortcuts")
            && compact[19].contains("CTX 8%")
    );
    app.footer.style = FooterStyle::Minimal;
    let minimal = rows(&mut app, 80);
    assert!(minimal[19].contains("CTX 8%") && !minimal[19].contains("? for shortcuts"));
    app.footer.style = FooterStyle::Detailed;
    app.set_help(true);
    let help = rows(&mut app, 80).join("\n");
    assert!(!help.contains("custom status") && !help.contains("CH 87.5%"));
}

#[test]
fn clean_strips_c1_controls_and_dcs_apc_pm_sos_payloads() {
    assert!(matches!(clean("plain\ttext\nunicode é漢"), Cow::Borrowed(_)));
    let dirty = concat!(
        "a",
        "\x1bP+q544e\x1b\\",
        "b",
        "\x1b_Gi=1;AAAA\x1b\\",
        "c",
        "\x1b^privacy\x1b\\",
        "d",
        "\x1bXsos\x07",
        "e",
        "\u{0080}\u{009b}\u{009d}\u{009f}",
        "f\n",
        "\x1bPunterminated payload\n",
        "after"
    );
    assert_eq!(clean(dirty), "abcdef\n\nafter");
}

#[test]
fn close_entry_and_transport_fallback_clear_stale_retry_and_reasoning_state() {
    let mut r = renderer();
    r.handle(&event("model_call", json!({})));
    r.handle(&event(
        "stream",
        json!({
            "event": "response.reasoning_summary_text.delta",
            "data": {"delta": "**Investigating** details"}
        }),
    ));
    r.handle(&event("retry", json!({"reason": "timeout", "wait_s": 5.0})));
    assert!(r.retrying.is_some());
    assert!(r.retry_until.is_some());
    assert!(r.call_state.is_some());

    r.handle(&event(
        "transport_fallback",
        json!({"message": "ws down", "detail": "using https"}),
    ));
    assert!(r.retrying.is_none());
    assert!(r.retry_until.is_none());

    // Simulate turn end with retry & reasoning state active.
    r.handle(&event(
        "stream",
        json!({
            "event": "response.reasoning_summary_text.delta",
            "data": {"delta": "**Leftover** summary"}
        }),
    ));
    r.handle(&event("retry", json!({"reason": "timeout", "wait_s": 5.0})));
    r.close_turn("Done", "ok");
    assert!(r.retrying.is_none());
    assert!(r.retry_until.is_none());
    assert!(r.summary.is_empty());
    assert_eq!(r.summary_shown, 0);
    assert!(r.title.is_none());
    assert!(r.call_state.is_none());
    assert!(!r.heard);
}

#[test]
fn ctrl_c_and_esc_esc_route_history_through_for_history_and_forget_inputs() {
    let mut app = app();
    let now = Instant::now();
    let big_paste = (1..=25).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");

    // Paste collapsed block then clear with Ctrl-C: history stores expanded text, composer forgets paste.
    app.press(Key::Paste(big_paste.clone()), now);
    let token = app.input.text().trim().to_string();
    assert!(token.starts_with("[Pasted text #1"), "{token:?}");
    app.press(Key::CtrlC, now);
    assert!(app.input.is_empty());
    assert_eq!(app.history.strings().last().map(|s| s.trim()), Some(big_paste.as_str()));
    let expanded_after_clear = app.composer.compose(&token, None, app.image_budget).text;
    assert_eq!(expanded_after_clear, token);

    // Paste collapsed block then clear with Esc-Esc: same behavior.
    app.press(Key::Paste(big_paste.clone()), now);
    let token2 = app.input.text().trim().to_string();
    assert!(token2.starts_with("[Pasted text #1"), "{token2:?}");
    app.press(Key::Escape, now);
    app.press(Key::Escape, now + Duration::from_millis(100));
    assert!(app.input.is_empty());
    assert_eq!(app.history.strings().last().map(|s| s.trim()), Some(big_paste.as_str()));
    let expanded_after_esc = app.composer.compose(&token2, None, app.image_budget).text;
    assert_eq!(expanded_after_esc, token2);
}

#[test]
fn suggest_does_not_panic_on_empty_or_non_ascii_message_commands() {
    let mut app = app();
    app.message_commands = vec![
        Row::new("", "empty label"),
        Row::new("émoji", "leading non-ascii without slash"),
        Row::new("/déploy", "slash with non-ascii"),
    ];
    app.input.set_text("/é");
    app.suggest();
    let labels: Vec<&str> = app.menu().iter().map(|r| r.label.as_str()).collect();
    assert!(labels.contains(&"émoji"), "{labels:?}");
    assert!(labels.contains(&"/déploy"), "{labels:?}");
}

#[test]
fn retry_clamps_non_finite_and_huge_wait_s_without_panicking() {
    let mut r = renderer();
    for wait in [json!(1e308), json!(-5.0), json!(0.0)] {
        r.handle(&event("retry", json!({"reason": "overload", "wait_s": wait})));
        assert!(r.retry_until.is_some());
    }
    let mut data = Map::new();
    data.insert("reason".to_string(), json!("overload"));
    data.insert("wait_s".to_string(), Value::Null);
    r.retry(&data);
    assert!(r.retry_until.is_some());
}

#[test]
fn search_paste_sanitizes_controls_and_resets_search_moving() {
    let mut app = app();
    let now = Instant::now();
    app.log.set_rendered(
        80,
        0,
        vec![Line::raw("first needle"), Line::raw("second needle")],
        Vec::new(),
    );
    app.press(Key::CtrlF, now);
    app.press(Key::Paste("\x1b[31mneedle\x1b[0m\n".to_string()), now);
    assert_eq!(
        app.search_input.as_ref().map(InputArea::text).as_deref(),
        Some("needle ")
    );
    app.press(Key::Enter, now);
    assert!(app.search_moving);
    app.press(Key::Paste("x".to_string()), now);
    assert!(!app.search_moving);
    // Next 'n' edits the search query rather than stepping matches because search_moving was reset.
    app.press(Key::Char('n'), now);
    assert_eq!(
        app.search_input.as_ref().map(InputArea::text).as_deref(),
        Some("needle xn")
    );
}

#[test]
fn multi_paragraph_streaming_reply_caches_earlier_paragraphs_without_prefix_flicker() {
    let mut app = app();
    app.observe(&text_delta("First paragraph\n\n"));
    assert_eq!(app.renderer.entries().len(), 1);
    assert_eq!(app.rendered_ends.len(), 1);
    let first_end = app.rendered_ends[0];

    // While second paragraph streams (pending), it must use continuation prefix (" │  "), not BRANCH (" ├─ ").
    app.observe(&text_delta("Second para"));
    let pending_lines = app.log.lines().join("\n");
    assert!(pending_lines.contains(" ├─ First paragraph"), "{pending_lines:?}");
    assert!(pending_lines.contains(" │  Second para"), "{pending_lines:?}");
    assert!(!pending_lines.contains(" ├─ Second para"), "{pending_lines:?}");

    // When second paragraph completes, first entry remains cached (dirty does not rewind to 0).
    app.ingest(&text_delta("graph\n\n"));
    assert_eq!(app.renderer.entries().len(), 2);
    assert_eq!(app.renderer.dirty, 1);
    app.sync_log();
    assert_eq!(app.rendered_ends[0], first_end);
    assert_eq!(app.rendered_ends.len(), 2);
    let final_lines = app.log.lines().join("\n");
    assert!(final_lines.contains(" ├─ First paragraph"), "{final_lines:?}");
    assert!(final_lines.contains(" │  Second paragraph"), "{final_lines:?}");
}
