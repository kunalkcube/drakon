//! Tests for the journal timeline and stored images.

use super::*;
use serde_json::json;

fn session() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("log")).unwrap();
    std::fs::create_dir_all(dir.path().join(".state")).unwrap();
    dir
}

fn write_journal(dir: &Path, entries: &[Value]) {
    let text: String = entries.iter().map(|e| format!("{e}\n")).collect();
    std::fs::write(dir.join("log").join("journal.jsonl"), text).unwrap();
}

#[test]
fn a_tool_call_and_its_result_are_one_entry() {
    let dir = session();
    write_journal(
        dir.path(),
        &[
            json!({"kind": "user", "text": "run it"}),
            json!({"kind": "tool_call", "tool": "bash", "args": "{\"command\": \"ls\"}"}),
            json!({"kind": "tool_result", "tool": "bash", "exit_code": 0}),
            json!({"kind": "assistant", "text": "done"}),
        ],
    );
    let out = timeline(dir.path());
    assert_eq!(out.len(), 3);
    assert_eq!(out[1]["kind"], "bash");
    assert_eq!(out[1]["args"]["command"], "ls");
    assert_eq!(out[1]["result"]["exit_code"], 0);
}

#[test]
fn a_call_without_a_result_is_kept_and_marked() {
    let dir = session();
    write_journal(
        dir.path(),
        &[
            json!({"kind": "tool_call", "tool": "bash", "args": "{\"command\": \"sleep 100\"}"}),
            json!({"kind": "interrupt"}),
        ],
    );
    let out = timeline(dir.path());
    assert_eq!(out[0]["kind"], "bash");
    assert_eq!(out[0]["stopped"], true);
    // At the end of the journal it is still shown, without being marked.
    write_journal(
        dir.path(),
        &[json!({"kind": "tool_call", "tool": "bash", "args": "{}"})],
    );
    let out = timeline(dir.path());
    assert_eq!(out.len(), 1);
    assert!(out[0].get("stopped").is_none());
}

#[test]
fn a_rewind_takes_back_from_the_message_it_went_before() {
    let dir = session();
    write_journal(
        dir.path(),
        &[
            json!({"kind": "user", "text": "one"}),
            json!({"kind": "assistant", "text": "reply one"}),
            json!({"kind": "user", "text": "two"}),
            json!({"kind": "assistant", "text": "reply two"}),
            // Back to before message number 1 (the second message): only "one" and its reply stay.
            json!({"kind": "rewind", "users": 1}),
            json!({"kind": "user", "text": "two again"}),
        ],
    );
    let out = timeline(dir.path());
    let texts: Vec<&str> = out
        .iter()
        .filter_map(|e| e.get("text").and_then(Value::as_str))
        .collect();
    assert_eq!(texts, vec!["one", "reply one", "two again"]);
    assert!(
        out.iter().all(|e| e["kind"] != "rewind"),
        "the rewind itself is not shown"
    );
}

#[test]
fn a_rewind_names_how_many_messages_stay() {
    // More than there are: all of them stay (as the Python does).
    let dir = session();
    write_journal(
        dir.path(),
        &[
            json!({"kind": "user", "text": "one"}),
            json!({"kind": "rewind", "users": 5}),
        ],
    );
    let out = timeline(dir.path());
    assert_eq!(out.len(), 1);
    assert_eq!(out[0]["text"], "one");
    // Zero: everything goes.
    write_journal(
        dir.path(),
        &[
            json!({"kind": "user", "text": "one"}),
            json!({"kind": "rewind", "users": 0}),
        ],
    );
    assert!(timeline(dir.path()).is_empty());
}

#[test]
fn queued_messages_are_not_rewind_targets() {
    let dir = session();
    write_journal(
        dir.path(),
        &[
            json!({"kind": "user", "text": "one"}),
            json!({"kind": "user", "text": "queued", "queued": true}),
            json!({"kind": "rewind", "users": 1}),
        ],
    );
    let out = timeline(dir.path());
    assert_eq!(out.len(), 2, "only the first message counts as a rewind target");
}

#[test]
fn the_context_block_is_taken_off_the_first_message() {
    assert_eq!(user_text("<context>\nenv\n</context>\n\nhello"), "hello");
    assert_eq!(user_text("<context>unterminated"), "");
    assert_eq!(user_text("plain </context> stays"), "plain </context> stays");
    let dir = session();
    write_journal(
        dir.path(),
        &[json!({"kind": "user", "text": "<context>\nx\n</context>\n\nhi there"})],
    );
    assert_eq!(timeline(dir.path())[0]["text"], "hi there");
}

#[test]
fn a_cut_old_tool_call_is_recovered_from_the_transcript() {
    let dir = session();
    let full = json!({"command": "echo \"héllo\""});
    // The journal's old JSON had Python's spacing and escaped non-ASCII: this is that text, cut inside the escape
    // before the quote of "héllo".
    let encoded = python_dumps(&full);
    assert_eq!(encoded, "{\"command\": \"echo \\\"h\u{e9}llo\\\"\"}");
    let cut: String = encoded.chars().take(21).collect();
    assert_eq!(cut, "{\"command\": \"echo \\\"h");
    write_journal(dir.path(), &[json!({"kind": "tool_call", "tool": "bash", "args": cut})]);
    // Not in the transcript: the first string value is read as far as it goes.
    let partial = timeline(dir.path())[0].clone();
    assert_eq!(partial["args"]["_partial"], true);
    assert_eq!(partial["args"]["command"], "echo \"h");
    // With a >3000-char call cut at 3000 chars (as the pre-0.1 journal wrote) and present in transcript.json,
    // it comes back intact.
    let long_full = json!({"command": format!("echo {}", "x".repeat(3200))});
    let long_encoded = python_dumps(&long_full);
    let long_cut: String = long_encoded.chars().take(3000).collect();
    write_journal(
        dir.path(),
        &[json!({"kind": "tool_call", "tool": "bash", "args": long_cut})],
    );
    std::fs::write(
        dir.path().join("transcript.json"),
        json!({"items": [{"role": "assistant", "arguments": long_encoded}]}).to_string(),
    )
    .unwrap();
    let known = timeline(dir.path())[0].clone();
    assert_eq!(known["args"], long_full);
    assert!(known["args"].get("_partial").is_none());
}

#[test]
fn unreadable_args_are_marked_truncated() {
    let dir = session();
    write_journal(
        dir.path(),
        &[json!({"kind": "tool_call", "tool": "bash", "args": "not json at all"})],
    );
    assert_eq!(timeline(dir.path())[0]["args"]["_truncated"], "not json at all");
}

#[test]
fn images_are_stored_in_order_and_found_again() {
    let dir = session();
    let png = b"\x89PNG\r\n\x1a\nrest".to_vec();
    let jpeg = b"\xff\xd8\xffrest".to_vec();
    let a = store_image(dir.path(), &png).unwrap();
    // The next number is one past the highest there, whatever its extension.
    let b = store_image(dir.path(), &jpeg).unwrap();
    assert_eq!(a.file_name().unwrap(), "0001.png");
    assert_eq!(b.file_name().unwrap(), "0002.jpg");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(dir.path().join("images"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(std::fs::metadata(&a).unwrap().permissions().mode() & 0o777, 0o600);
    }
    let found = stored_images(dir.path());
    assert_eq!(found, vec![a.clone(), b.clone()]);
    assert_eq!(std::fs::read(a).unwrap(), png);
    // Nothing stored: nothing found.
    let empty = session();
    assert!(stored_images(empty.path()).is_empty());
}

#[test]
fn notes_are_formatted_as_the_interface_shows_them() {
    let data = json!({"tokens_before": 48200, "tokens_after_est": 9600, "images_before": 1, "images_after": 2})
        .as_object()
        .unwrap()
        .clone();
    assert_eq!(edit_note(&data), "48.2K → ≈9.6K tokens (-80%) · +1 image");
    let items = json!({"before": 10, "after": 3}).as_object().unwrap().clone();
    assert_eq!(edit_note(&items), "10 → 3 items");
    assert_eq!(
        viewed_note(&json!([{"w": 1400, "h": 954}, {"w": 1400, "h": 954}, {"w": 1, "h": 1}, {"w": 2, "h": 2}])),
        "4 images · 1400×954, 1400×954, 1×1, +1"
    );
    assert_eq!(viewed_note(&json!([{"kb": 12}])), "1 image · 12 KB");
    let compacted = json!({"tokens_before": 150000, "estimated_tokens_after": 20000})
        .as_object()
        .unwrap()
        .clone();
    assert_eq!(
        compaction_note(&compacted),
        "Context compacted: 150,000 → ~20,000 tokens; original transcript archived"
    );
    let failed = json!({"error": "boom"}).as_object().unwrap().clone();
    assert_eq!(compaction_note(&failed), "Context compaction skipped: boom");
}

#[test]
fn bash_output_drops_the_command_line() {
    let dir = session();
    let output = dir.path().join("out.txt");
    std::fs::write(&output, "$ ls -la\ntotal 0\n").unwrap();
    let entry = json!({"args": {"command": "ls -la"}, "result": {"output": output.to_string_lossy()}})
        .as_object()
        .unwrap()
        .clone();
    assert_eq!(bash_output(dir.path(), &entry), "total 0\n");
}

#[test]
fn bash_output_refuses_files_outside_session_and_symlinks() {
    let dir = session();
    let outside_dir = tempfile::tempdir().unwrap();
    let secret = outside_dir.path().join("secret.txt");
    std::fs::write(&secret, "top-secret\n").unwrap();
    let entry = json!({"args": {"command": "cat"}, "result": {"output": secret.to_string_lossy()}})
        .as_object()
        .unwrap()
        .clone();
    assert_eq!(bash_output(dir.path(), &entry), "");

    #[cfg(unix)]
    {
        let link = dir.path().join("link.txt");
        std::os::unix::fs::symlink(&secret, &link).unwrap();
        let entry = json!({"args": {"command": "cat"}, "result": {"output": link.to_string_lossy()}})
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(bash_output(dir.path(), &entry), "");
    }
}

#[test]
fn arguments_that_parse_but_are_not_an_object_are_empty() {
    assert!(tool_args("[]", None).is_empty());
    assert!(tool_args("\"text\"", None).is_empty());
    assert_eq!(tool_args("{\"command\": \"ls\"}", None)["command"], "ls");
    assert_eq!(tool_args("", None), Map::new());
}

#[test]
fn truncated_multibyte_arguments_back_off_on_character_boundaries() {
    // A cut inside a multibyte character after a half-written escape must not panic.
    let args = tool_args(r#"{"command": "a\qbé"#, None);
    assert_eq!(args["command"], "a");
    assert_eq!(args["_partial"], true);
    // Valid JSON cut right after a multibyte character keeps the text.
    let args = tool_args(r#"{"command": "café"#, None);
    assert_eq!(args["command"], "café");
    assert_eq!(args["_partial"], true);
    // A trailing multibyte character with a half escape: good prefix is kept.
    let args = tool_args(r#"{"command": "héllo\"#, None);
    assert_eq!(args["command"], "héllo");
    assert_eq!(args["_partial"], true);
}

#[test]
fn timeline_preserves_compaction_fallback_flag() {
    let dir = session();
    write_journal(
        dir.path(),
        &[json!({"kind": "compaction", "tokens_before": 1000, "estimated_tokens_after": 200, "fallback": true})],
    );
    let entries = timeline(dir.path());
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["fallback"], true);
    assert!(compaction_note(&entries[0]).starts_with("Context nearly full, compacted as a fallback"));
}

#[test]
fn bash_output_preserves_first_line_without_dollar_prefix() {
    let dir = session();
    let output = dir.path().join("plain.txt");
    std::fs::write(&output, "first line\nsecond line\n").unwrap();
    let entry = json!({"args": {"command": "echo hi"}, "result": {"output": output.to_string_lossy()}})
        .as_object()
        .unwrap()
        .clone();
    assert_eq!(bash_output(dir.path(), &entry), "first line\nsecond line\n");
}
