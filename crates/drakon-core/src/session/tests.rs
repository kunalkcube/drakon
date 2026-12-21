//! Tests for the settings file, folder trust, the first message's context, sessions on disk and the service presets.

use super::*;
use crate::home::with_home_override;
use serde_json::json;

fn home() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

fn git(cwd: &Path, args: &[&str]) {
    let out = Command::new("git").args(args).current_dir(cwd).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn settings_round_trip_and_a_broken_file_is_an_error() {
    let dir = home();
    with_home_override(dir.path(), || {
        assert_eq!(read_settings().unwrap(), Map::new(), "no file: the defaults");
        let mut data = Map::new();
        data.insert("model".into(), Value::from("gpt-6.1-sol"));
        data.insert("projects".into(), json!({"/x": "trusted"}));
        // Written under the lock, as every writer does.
        {
            let _lock = settings_lock().unwrap();
            write_settings(&data).unwrap();
        }
        assert_eq!(read_settings().unwrap(), data);
        // Invalid JSON names the file, line and column.
        std::fs::write(settings_path(), "{\n \"a\": ,\n}\n").unwrap();
        let err = read_settings().unwrap_err();
        assert!(err.to_string().contains("is not valid JSON (line 2, column"), "{err}");
        assert_eq!(load_settings(), Map::new(), "load_settings falls back to nothing");
        // A JSON value that is not an object is refused too.
        std::fs::write(settings_path(), "[1, 2]").unwrap();
        let err = read_settings().unwrap_err();
        assert!(err.to_string().contains("must hold a JSON object"), "{err}");
        // A bad compaction setting is refused with its reason.
        std::fs::write(settings_path(), json!({"compaction": {"enabled": "yes"}}).to_string()).unwrap();
        assert!(read_settings()
            .unwrap_err()
            .to_string()
            .contains("compaction.enabled must be true or false"));
    });
}

#[test]
fn saving_one_setting_keeps_the_rest_and_syncs_the_connection() {
    let dir = home();
    with_home_override(dir.path(), || {
        let mut data = Map::new();
        data.insert("active_connection".into(), Value::from("c1"));
        data.insert("connections".into(), json!({"c1": {"name": "one", "config": {}}}));
        data.insert("model".into(), Value::from("old"));
        write_settings(&data).unwrap();
        save_setting("model", Value::from("new")).unwrap();
        let read = read_settings().unwrap();
        assert_eq!(read["model"], "new");
        assert_eq!(
            read["connections"]["c1"]["config"]["model"], "new",
            "the active profile follows"
        );
    });
}

#[test]
fn a_session_setting_does_not_overwrite_another_connections_default() {
    let dir = home();
    with_home_override(dir.path(), || {
        let mut data = Map::new();
        data.insert("active_connection".into(), Value::from("c1"));
        data.insert("model".into(), Value::from("old"));
        write_settings(&data).unwrap();
        // The session belongs to a different connection: nothing is written.
        let session = json!({"connection_id": "c2"}).as_object().unwrap().clone();
        save_session_setting(&session, "model", Value::from("from-session")).unwrap();
        assert_eq!(read_settings().unwrap()["model"], "old");
        // Its own connection: written.
        let session = json!({"connection_id": "c1"}).as_object().unwrap().clone();
        save_session_setting(&session, "model", Value::from("from-session")).unwrap();
        assert_eq!(read_settings().unwrap()["model"], "from-session");
    });
}

#[test]
fn a_gateway_routes_a_model_by_its_name() {
    let gw = json!({"api_base": "http://127.0.0.1:4000/v1/", "api_key_env": "LITELLM_KEY",
                    "accounts": {"claude": "work"}})
    .as_object()
    .unwrap()
    .clone();
    let gpt = gateway_route("gpt-6.1-sol", &gw);
    assert_eq!(gpt["provider"], "openai-responses");
    assert_eq!(gpt["api_base"], "http://127.0.0.1:4000/v1");
    assert_eq!(gpt["api_key_env"], "LITELLM_KEY");
    assert_eq!(gpt["auth"], "api_key");
    assert_eq!(gpt["accounts"]["claude"], "work");
    // Claude takes the Messages API, at the base without /v1 (the SDK adds it).
    let claude = gateway_route("claude-opus-5-5", &gw);
    assert_eq!(claude["provider"], "anthropic");
    assert_eq!(claude["api_base"], "http://127.0.0.1:4000");
    // Gemini goes through Chat Completions, at the base.
    let gemini = gateway_route("gemini-4-neon", &gw);
    assert_eq!(gemini["provider"], "openai-chat");
    assert_eq!(gemini["api_base"], "http://127.0.0.1:4000/v1");
    // An explicit anthropic address is used as given.
    let explicit = json!({"api_base": "http://x:1/v1", "anthropic_api_base": "http://x:1/anthropic"})
        .as_object()
        .unwrap()
        .clone();
    assert_eq!(gateway_route("claude-x", &explicit)["api_base"], "http://x:1/anthropic");
    // A gateway without an address is no gateway.
    let dir = home();
    with_home_override(dir.path(), || assert!(gateway().is_none()));
}

#[test]
fn trust_is_recorded_per_repository() {
    let home_dir = home();
    let project = tempfile::tempdir().unwrap();
    git(project.path(), &["init", "-q"]);
    with_home_override(home_dir.path(), || {
        assert_eq!(trust(project.path()), None, "not asked yet");
        set_trust(project.path(), true).unwrap();
        assert_eq!(trust(project.path()), Some(true));
        // A subfolder of the same repository shares the answer.
        std::fs::create_dir_all(project.path().join("sub")).unwrap();
        assert_eq!(trust(&project.path().join("sub")), Some(true));
        set_trust(project.path(), false).unwrap();
        assert_eq!(trust(project.path()), Some(false));
        // A hand-edited value is asked about again.
        let mut data = read_settings().unwrap();
        data["projects"] = json!({ project_key(project.path()): "maybe" });
        write_settings(&data).unwrap();
        assert_eq!(trust(project.path()), None);
    });
}

#[test]
fn the_context_block_carries_the_environment_and_trusted_instructions() {
    let home_dir = home();
    let project = tempfile::tempdir().unwrap();
    git(project.path(), &["init", "-q"]);
    std::fs::write(project.path().join("AGENTS.md"), "# Rules\nBe careful.\n").unwrap();
    std::fs::create_dir_all(project.path().join("src")).unwrap();
    std::fs::write(project.path().join("src").join("CLAUDE.md"), "deeper\n").unwrap();
    std::fs::write(home_dir.path().join("AGENTS.md"), "mine\n").unwrap();
    let skill = project.path().join(".agents").join("skills").join("demo");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: demo\ndescription: does a thing\n---\nbody\n",
    )
    .unwrap();
    let hidden = project.path().join(".agents").join("skills").join("hidden");
    std::fs::create_dir_all(&hidden).unwrap();
    std::fs::write(
        hidden.join("SKILL.md"),
        "---\nname: hidden\ndescription: kept from the model\ndisable-model-invocation: true\n---\nbody\n",
    )
    .unwrap();
    with_home_override(home_dir.path(), || {
        let block = context_block(&project.path().join("src"), 40000, true, Some(&[]));
        assert!(block.starts_with("<context>\n<environment>\n"));
        assert!(block.ends_with("</context>\n\n"));
        assert!(block.contains(&format!("cwd: {}", project.path().join("src").display())));
        assert!(block.contains("(commands run in bash -lc)"));
        // Git names the folder with links resolved (macOS keeps its temporary folder behind one).
        let repository = project.path().canonicalize().unwrap();
        assert!(block.contains(&format!("git repository: {}", repository.display())));
        assert!(block.contains("<user_instructions path="));
        assert!(block.contains("mine"));
        // Outermost first: the root's AGENTS.md before the deeper CLAUDE.md.
        let root_at = block.find("Be careful.").unwrap();
        let deep_at = block.find("deeper").unwrap();
        assert!(root_at < deep_at);
        assert!(block.contains("<skills>"));
        assert!(block.contains("- demo: does a thing ("));
        assert!(!block.contains("hidden"), "disable-model-invocation keeps it out");
        assert!(!block.contains("<mcp_servers>"));
        // Untrusted: no project files, no project skills; the person's own instructions stay.
        let untrusted = context_block(project.path(), 40000, false, Some(&[]));
        assert!(!untrusted.contains("Be careful."));
        assert!(!untrusted.contains("deeper"));
        assert!(untrusted.contains("mine"));
        assert!(!untrusted.contains("<skills>"));
        // MCP servers are named, with the command bash reaches them by.
        let with_mcp = context_block(
            project.path(),
            40000,
            true,
            Some(&["alpha".to_string(), "beta".to_string()]),
        );
        assert!(with_mcp.contains("<mcp_servers>"));
        assert!(with_mcp.contains("- alpha\n- beta"));
        assert!(with_mcp.contains(&format!("`{} mcp tools <server>`", own_command())));
        // A long instruction file is cut, with where to find the rest.
        let long = "x".repeat(60);
        std::fs::write(project.path().join("AGENTS.md"), &long).unwrap();
        let cut = context_block(project.path(), 10, true, Some(&[]));
        assert!(cut.contains("xxxxxxxxxx\n…[truncated; full file: "));
    });
}

#[test]
fn a_session_is_created_with_its_prompt_config_and_info() {
    let home_dir = home();
    let project = tempfile::tempdir().unwrap();
    with_home_override(home_dir.path(), || {
        let dir = create(
            Some(project.path().to_path_buf()),
            CreateOptions {
                interactive: true,
                ..Default::default()
            },
        )
        .unwrap();
        let prompt = std::fs::read_to_string(dir.join("prompt.md")).unwrap();
        assert!(prompt.ends_with(INTERACTIVE_NOTE));
        assert!(prompt.contains("Tool: bash."), "the runtime's prompt");
        let cfg: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("config.json")).unwrap()).unwrap();
        assert_eq!(cfg["provider"], "openai-responses");
        assert_eq!(cfg["model"], DEFAULT_MODEL);
        assert_eq!(cfg["max_turns"], Value::Null, "no turn cap when someone can interrupt");
        assert_eq!(cfg["progress_updates"], true);
        assert_eq!(cfg["project_instructions"], false, "not trusted");
        assert_eq!(cfg["connection_id"], "current");
        let info: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("session.json")).unwrap()).unwrap();
        assert_eq!(info["interactive"], true);
        assert!(info["id"].as_str().unwrap() == dir.file_name().unwrap().to_string_lossy());
        assert_eq!(
            info["project"],
            project.path().canonicalize().unwrap().to_string_lossy().as_ref()
        );
        // Headless, in a trusted folder: no interactive note, no display note.
        set_trust(project.path(), true).unwrap();
        let headless = create(
            Some(project.path().to_path_buf()),
            CreateOptions {
                interactive: false,
                ..Default::default()
            },
        )
        .unwrap();
        let prompt = std::fs::read_to_string(headless.join("prompt.md")).unwrap();
        assert!(!prompt.contains("Displaying images"));
        assert!(!prompt.ends_with(INTERACTIVE_NOTE));
        let cfg: Value = serde_json::from_str(&std::fs::read_to_string(headless.join("config.json")).unwrap()).unwrap();
        assert_eq!(cfg["project_instructions"], true);
        assert!(cfg.get("max_turns").is_none());
        // A session outside any project gets a folder of its own under workspaces/.
        let outside = create(None, CreateOptions::default()).unwrap();
        let info: Value =
            serde_json::from_str(&std::fs::read_to_string(outside.join("session.json")).unwrap()).unwrap();
        assert_eq!(info["project"], Value::Null);
        let cwd = PathBuf::from(info["cwd"].as_str().unwrap());
        assert!(cwd.starts_with(home_dir.path().canonicalize().unwrap().join("workspaces")));
        assert!(cwd.is_dir());
        let cfg: Value = serde_json::from_str(&std::fs::read_to_string(outside.join("config.json")).unwrap()).unwrap();
        assert_eq!(cfg["project_instructions"], false);
        assert_eq!(cfg["workdir"], cwd.to_string_lossy().to_string());
    });
}

#[test]
fn a_worktree_is_trusted_as_its_project_is() {
    let home_dir = home();
    let project = tempfile::tempdir().unwrap();
    let project_dir = project.path().canonicalize().unwrap();
    let worktree = tempfile::tempdir().unwrap();
    with_home_override(home_dir.path(), || {
        set_trust(&project_dir, true).unwrap();
        let dir = create(
            Some(worktree.path().to_path_buf()),
            CreateOptions {
                interactive: true,
                worktree: Some(WorktreeRef {
                    project: project_dir.clone(),
                    branch: "feature".into(),
                    base: "main".into(),
                }),
                ..Default::default()
            },
        )
        .unwrap();
        let cfg: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("config.json")).unwrap()).unwrap();
        assert_eq!(cfg["project_instructions"], true);
        let info: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("session.json")).unwrap()).unwrap();
        assert_eq!(info["project"], project_dir.to_string_lossy().as_ref());
        assert_eq!(info["worktree"]["branch"], "feature");
        assert_eq!(info["worktree"]["base"], "main");
    });
}

#[test]
fn sessions_are_listed_found_and_filtered() {
    let home_dir = home();
    let project = tempfile::tempdir().unwrap();
    let other_project = tempfile::tempdir().unwrap();
    with_home_override(home_dir.path(), || {
        let a = create(
            Some(project.path().to_path_buf()),
            CreateOptions {
                interactive: true,
                ..Default::default()
            },
        )
        .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let b = create(
            Some(project.path().to_path_buf()),
            CreateOptions {
                interactive: false,
                ..Default::default()
            },
        )
        .unwrap();
        let c = create(
            Some(other_project.path().to_path_buf()),
            CreateOptions {
                interactive: true,
                ..Default::default()
            },
        )
        .unwrap();
        // A session nobody wrote to yet is not listed.
        assert!(all_sessions().is_empty());
        std::fs::write(a.join("messages.json"), json!([{"time": 10.0}]).to_string()).unwrap();
        std::fs::write(b.join("messages.json"), json!([{"time": 20.0}]).to_string()).unwrap();
        std::fs::write(c.join("messages.json"), json!([{"time": 30.0}]).to_string()).unwrap();
        let all = all_sessions();
        assert_eq!(all.len(), 3);
        assert_eq!(
            all[0]["path"],
            c.to_string_lossy().as_ref(),
            "most recently asked first"
        );
        // Only interactive sessions for the folder, unless told otherwise.
        let cwd = project.path().canonicalize().unwrap();
        let interactive = for_cwd(&cwd, true);
        assert_eq!(interactive.len(), 1);
        assert_eq!(interactive[0]["path"], a.to_string_lossy().as_ref());
        assert_eq!(for_cwd(&cwd, false).len(), 2);
        // A prefix finds a session when it is unambiguous.
        let name = a.file_name().unwrap().to_string_lossy().into_owned();
        assert_eq!(find(&name).as_deref(), Some(a.as_path()));
        assert_eq!(find("nope"), None);
        // Both ids share the timestamp prefix, so a short prefix is ambiguous.
        assert_eq!(find(&name[..10]), None);
        assert_eq!(
            find(&b.file_name().unwrap().to_string_lossy()).as_deref(),
            Some(b.as_path())
        );
    });
}

#[test]
fn info_reads_the_state_and_the_first_message() {
    let home_dir = home();
    let project = tempfile::tempdir().unwrap();
    with_home_override(home_dir.path(), || {
        let dir = create(Some(project.path().to_path_buf()), CreateOptions::default()).unwrap();
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        std::fs::write(
            dir.join(".state").join("meta.json"),
            json!({"turn": 3, "input_tokens": 10}).to_string(),
        )
        .unwrap();
        std::fs::write(
            dir.join("transcript.json"),
            json!({"items": [{"role": "user", "content": [{"type": "input_text", "text": "<context>\nx\n</context>\n\nExplain the bug please\nmore"}]}]})
                .to_string(),
        )
        .unwrap();
        std::fs::write(dir.join("messages.json"), json!([{"time": 5.0}]).to_string()).unwrap();
        let read = info(&dir);
        assert_eq!(read["turns"], 3);
        assert_eq!(read["asked"], 5.0);
        assert_eq!(read["has_messages"], true);
        assert_eq!(read["title"], "Explain the bug please");
        assert_eq!(read["meta"]["input_tokens"], 10);
        // A bare list transcript and a string content are read too.
        std::fs::write(
            dir.join("transcript.json"),
            json!([{"role": "user", "content": "a plain string message"}]).to_string(),
        )
        .unwrap();
        assert_eq!(first_user_text(&dir), "a plain string message");
        // Nothing at all: no title.
        let empty = tempfile::tempdir().unwrap();
        assert_eq!(info(empty.path()), Map::new());
        assert_eq!(first_user_text(empty.path()), "");
    });
}

#[test]
fn titles_are_clipped_and_cleaned() {
    assert_eq!(clip_title("short"), "short");
    let long = "a".repeat(100);
    let clipped = clip_title(&long);
    assert_eq!(clipped.chars().count(), 80);
    assert!(clipped.ends_with('…'));
    // Cut at a word when there is one past the halfway mark.
    let words = clip_title_at("one two three four five six seven eight nine ten eleven twelve", 30);
    assert!(words.ends_with("…"));
    assert!(!words.contains("  "));
    // Text without spaces is cut where it is.
    let chinese = clip_title_at(&"中".repeat(100), 10);
    assert_eq!(chinese.chars().count(), 10);
    // The model's reply as a title: wrapping, a label and a final stop come off.
    assert_eq!(clean_title("**Title: \"Fixing the parser\"**"), "Fixing the parser");
    assert_eq!(clean_title("标题：「修复解析器」。"), "修复解析器");
    assert_eq!(
        clean_title("\n\n## Understanding snapshots.\nmore"),
        "Understanding snapshots"
    );
    assert_eq!(clean_title(""), "");
    // Lowercasing can change byte lengths: labels still strip on a character boundary.
    assert_eq!(clean_title("Title: ẞfoo"), "ẞfoo");
    assert_eq!(clean_title("TITLE: ẞfoo."), "ẞfoo");
    assert_eq!(clean_title("Title: İstanbul"), "İstanbul");
    assert_eq!(clean_title("Title: ẞfixing the parser"), "ẞfixing the parser");
    assert_eq!(clean_title("Summary: İstanbul"), "Summary: İstanbul");
}

#[test]
fn a_fresh_home_and_session_directory_are_private() {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let home_dir = root.path().join("fresh-home");
        let project = tempfile::tempdir().unwrap();
        with_home_override(&home_dir, || {
            let session = create(Some(project.path().to_path_buf()), CreateOptions::default()).unwrap();
            for dir in [home_dir.clone(), home_dir.join("sessions"), session.clone()] {
                let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o700, "{}", dir.display());
            }
            // A session outside any project gets a private workspace too.
            let outside = create(None, CreateOptions::default()).unwrap();
            let info = info(&outside);
            let cwd = PathBuf::from(info["cwd"].as_str().unwrap());
            let mode = std::fs::metadata(&cwd).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "{}", cwd.display());
        });
        // An existing wide home is tightened the first time a session is created.
        let wide = root.path().join("wide-home");
        std::fs::create_dir_all(&wide).unwrap();
        std::fs::set_permissions(&wide, std::fs::Permissions::from_mode(0o755)).unwrap();
        with_home_override(&wide, || {
            let session = create(Some(project.path().to_path_buf()), CreateOptions::default()).unwrap();
            assert_eq!(std::fs::metadata(&wide).unwrap().permissions().mode() & 0o777, 0o700);
            assert_eq!(std::fs::metadata(&session).unwrap().permissions().mode() & 0o777, 0o700);
        });
    }
}

#[test]
fn a_fork_copies_the_conversation_and_titles_the_branch() {
    let home_dir = home();
    let project = tempfile::tempdir().unwrap();
    with_home_override(home_dir.path(), || {
        let source = create(Some(project.path().to_path_buf()), CreateOptions::default()).unwrap();
        set_title(&source, "Original").unwrap();
        std::fs::create_dir_all(source.join("log")).unwrap();
        std::fs::write(
            source.join("log").join("journal.jsonl"),
            "{\"kind\": \"user\", \"text\": \"hi\"}\n",
        )
        .unwrap();
        std::fs::create_dir_all(source.join("images")).unwrap();
        std::fs::write(source.join("images").join("0001.png"), b"png").unwrap();
        std::fs::write(source.join("messages.json"), json!([{"time": 1.0}]).to_string()).unwrap();
        std::fs::create_dir_all(source.join(".state")).unwrap();
        std::fs::write(
            source.join(".state").join("meta.json"),
            json!({"turn": 2, "status": "running"}).to_string(),
        )
        .unwrap();
        let branch_dir = fork(
            &source,
            ForkOptions {
                rewind_users: Some(1),
                ..Default::default()
            },
        )
        .unwrap();
        assert_ne!(branch_dir, source);
        let branch_info = info(&branch_dir);
        assert_eq!(branch_info["title"], "Original (branch)");
        assert_eq!(branch_info["cwd"], info(&source)["cwd"]);
        let journal = std::fs::read_to_string(branch_dir.join("log").join("journal.jsonl")).unwrap();
        assert!(journal.contains("\"kind\": \"rewind\""));
        assert!(journal.contains("\"users\": 1"));
        assert!(branch_dir.join("images").join("0001.png").exists());
        // The transcript is written with its hash in the metadata, and a last good copy.
        let transcript: Value =
            serde_json::from_str(&std::fs::read_to_string(branch_dir.join("transcript.json")).unwrap()).unwrap();
        assert!(transcript["items"].is_array());
        let meta: Value =
            serde_json::from_str(&std::fs::read_to_string(branch_dir.join(".state").join("meta.json")).unwrap())
                .unwrap();
        assert_eq!(meta["status"], "idle");
        assert_eq!(meta["finish_summary"], Value::Null);
        assert_eq!(meta["turn"], 2);
        assert!(meta["transcript_sha"].as_str().unwrap().len() == 64);
        assert!(branch_dir.join(".state").join("transcript.last_good.json").exists());
        // The source is untouched.
        assert_eq!(info(&source)["title"], "Original");
        // Forking a titled branch keeps one "(branch)".
        let again = fork(&branch_dir, ForkOptions::default()).unwrap();
        assert_eq!(info(&again)["title"], "Original (branch)");
    });
}

#[test]
fn trashing_moves_a_session_and_refuses_one_in_use() {
    let home_dir = home();
    let project = tempfile::tempdir().unwrap();
    with_home_override(home_dir.path(), || {
        let dir = create(Some(project.path().to_path_buf()), CreateOptions::default()).unwrap();
        let name = dir.file_name().unwrap().to_string_lossy().into_owned();
        // A held session lock refuses the move.
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        let held = crate::home::FileLock::exclusive(&dir.join(".state").join("session.lock")).unwrap();
        let err = trash(&dir).unwrap_err();
        assert!(err.to_string().contains("the model is working in that session"));
        assert!(dir.exists());
        drop(held);
        let moved = trash(&dir).unwrap();
        assert!(!dir.exists());
        assert!(moved.ends_with(&name));
        assert!(moved.starts_with(home_dir.path().join("trash")));
        assert!(
            moved.join(TRASHED_AT).exists(),
            "the timestamp is written before the move"
        );
        // A second session of the same name gets a suffixed folder rather than replacing the first.
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("session.json"), "{}").unwrap();
        let second = trash(&dir).unwrap();
        assert_ne!(second, moved);
        assert!(second.file_name().unwrap().to_string_lossy().starts_with(&name));
        assert!(moved.exists());
    });
}

#[test]
fn lock_session_and_move_to_trash_refuse_root_outside_nested_and_symlink_dirs() {
    let home_dir = home();
    let project = tempfile::tempdir().unwrap();
    with_home_override(home_dir.path(), || {
        let dir = create(Some(project.path().to_path_buf()), CreateOptions::default()).unwrap();
        let root = sessions_dir();
        let nested = dir.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        let outside = project.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();

        for bad in [&root, &outside, &nested] {
            assert!(lock_session(bad).is_err(), "lock_session must refuse {}", bad.display());
            assert!(
                move_to_trash(bad).is_err(),
                "move_to_trash must refuse {}",
                bad.display()
            );
            assert!(trash(bad).is_err(), "trash must refuse {}", bad.display());
        }
        assert!(root.is_dir(), "sessions root must remain untouched");
        assert!(outside.is_dir(), "outside directory must remain untouched");
        assert!(nested.is_dir(), "nested directory must remain untouched");

        #[cfg(unix)]
        {
            let link = root.join("linked-session");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            assert!(
                lock_session(&link).is_err(),
                "lock_session must refuse a symlinked session dir"
            );
            assert!(
                move_to_trash(&link).is_err(),
                "move_to_trash must refuse a symlinked session dir"
            );
            assert!(trash(&link).is_err(), "trash must refuse a symlinked session dir");
            assert!(outside.is_dir());
            assert!(!outside.join(TRASHED_AT).exists());
        }
    });
}

#[cfg(unix)]
#[test]
fn a_session_can_be_locked_and_trashed_when_the_home_is_reached_through_a_link() {
    // A folder above the home is the link, as with a linked user folder; the home itself may not be one.
    let real = tempfile::tempdir().unwrap();
    let links = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(real.path(), links.path().join("user")).unwrap();
    let linked = links.path().join("user").join(".drakon");
    let project = tempfile::tempdir().unwrap();
    with_home_override(&linked, || {
        let dir = create(Some(project.path().to_path_buf()), CreateOptions::default()).unwrap();
        drop(lock_session(&dir).unwrap());
        assert!(trash(&dir).unwrap().is_dir());
        assert!(!dir.exists());
    });
}

#[cfg(unix)]
#[test]
fn locking_a_session_never_follows_a_link() {
    let home_dir = home();
    let project = tempfile::tempdir().unwrap();
    with_home_override(home_dir.path(), || {
        let dir = create(Some(project.path().to_path_buf()), CreateOptions::default()).unwrap();
        // Replace `.state` with a link to a folder outside the sessions root: the lock is refused and the outside
        // folder is untouched.
        let outside = project.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let _ = std::fs::remove_dir_all(dir.join(".state"));
        std::os::unix::fs::symlink(&outside, dir.join(".state")).unwrap();
        let err = match lock_session(&dir) {
            Ok(_) => panic!("a linked state folder must be refused"),
            Err(err) => err,
        };
        assert!(
            err.to_string().contains("link") || err.to_string().contains("directory"),
            "{err}"
        );
        assert!(
            !outside.join("session.lock").exists(),
            "nothing was created through the link"
        );
        // A lock file that is itself a link is not written through either.
        std::fs::remove_file(dir.join(".state")).unwrap();
        std::fs::create_dir(dir.join(".state")).unwrap();
        let missing = outside.join("created-through-the-link");
        std::os::unix::fs::symlink(&missing, dir.join(".state").join("session.lock")).unwrap();
        assert!(lock_session(&dir).is_err(), "a linked lock file must be refused");
        assert!(!missing.exists(), "nothing was created through the link");
        assert!(trash(&dir).is_err() && dir.is_dir(), "the session stays where it is");
    });
}

#[test]
fn the_session_lock_guard_is_exclusive_until_dropped() {
    let home_dir = home();
    let project = tempfile::tempdir().unwrap();
    with_home_override(home_dir.path(), || {
        let dir = create(Some(project.path().to_path_buf()), CreateOptions::default()).unwrap();
        let guard = lock_session(&dir).unwrap();
        // A second holder is refused while the guard is held, and allowed after it is dropped.
        let err = match lock_session(&dir) {
            Ok(_) => panic!("a held lock must refuse a second holder"),
            Err(err) => err,
        };
        assert!(err.to_string().contains("working in that session"), "{err}");
        drop(guard);
        let guard = lock_session(&dir).unwrap();
        drop(guard);
        assert!(!locked(&dir));
    });
}

#[test]
fn a_locked_session_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".state")).unwrap();
    let lock = dir.path().join(".state").join("session.lock");
    assert!(!locked(dir.path()), "no lock file: no turn");
    let held = crate::home::FileLock::exclusive(&lock).unwrap();
    assert!(locked(dir.path()));
    drop(held);
    assert!(!locked(dir.path()));
}

#[test]
fn own_command_returns_binary_name_when_on_path_and_full_path_otherwise() {
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap();
    let name = exe.file_name().unwrap().to_string_lossy().into_owned();
    assert_eq!(own_command_in(&exe, Some(dir.as_os_str())), shell_quote(&name));

    let empty_dir = tempfile::tempdir().unwrap();
    assert_eq!(
        own_command_in(&exe, Some(empty_dir.path().as_os_str())),
        shell_quote(&exe.to_string_lossy())
    );
    assert_eq!(own_command_in(&exe, None), shell_quote(&exe.to_string_lossy()));
}

#[test]
fn service_presets_fill_their_address() {
    let _env = crate::test_env::EnvGuard::new();
    let bedrock = service("bedrock").unwrap();
    assert_eq!(bedrock.provider, ProviderKind::Anthropic);
    assert_eq!(bedrock.region, Some("us-east-1"));
    // A region fills the address; a bad one is refused with a sentence for the person.
    let region = place("region").unwrap();
    assert!(regex::Regex::new(&format!("^(?:{})$", region.0))
        .unwrap()
        .is_match("us-east-1"));
    assert!(!regex::Regex::new(region.0).unwrap().is_match("evil.example.com"));
    assert!(place("nope").is_none());
    // What a preset leaves open, with the first value offered.
    with_home_override(tempfile::tempdir().unwrap().path(), || {
        // The vendor's own setting comes first, when this machine has one.
        let used = std::env::var("AWS_REGION")
            .ok()
            .or_else(|| std::env::var("AWS_DEFAULT_REGION").ok());
        let expected = used
            .map(|v| v.trim().to_string())
            .filter(|v| regex::Regex::new(&format!("^(?:{})$", region.0)).unwrap().is_match(v))
            .unwrap_or_else(|| "us-east-1".to_string());
        let places = service_places("bedrock");
        assert_eq!(places.get("region").map(String::as_str), Some(expected.as_str()));
        let azure = service_places("azure");
        assert_eq!(azure.get("resource").map(String::as_str), Some(""));
    });
}

#[test]
fn context_windows_come_from_the_cache_then_the_table_then_the_catalog() {
    let home_dir = home();
    with_home_override(home_dir.path(), || {
        // The built-in table.
        assert_eq!(context_window("claude-opus-5-5").unwrap(), Some(1_000_000));
        // The base name is tried too (a gateway prefix).
        assert_eq!(context_window("gw-gpt-6.1-sol").unwrap(), Some(500_000));
        // The cached models.json entry wins.
        std::fs::write(
            home_dir.path().join("models.json"),
            json!({"fetched": 1, "models": {"claude-opus-5-5": {"context_window": 12345}}}).to_string(),
        )
        .unwrap();
        assert_eq!(context_window("claude-opus-5-5").unwrap(), Some(12345));
        // Then the bundled catalog.
        let catalog: Value = serde_json::from_str(crate::MODEL_METADATA_JSON).unwrap();
        let name = catalog["models"]
            .as_object()
            .unwrap()
            .keys()
            .find(|k| !context_windows().iter().any(|(known, _)| known == k))
            .cloned()
            .expect("a catalog model the table does not know");
        let bundled = modelmetadata::lookup(&name)
            .get("context_window")
            .and_then(Value::as_u64);
        assert_eq!(context_window(&name).unwrap(), bundled);
        assert_eq!(context_window("no-such-model-xyz").unwrap(), None);
        // The metadata merges all sources.
        let meta = model_metadata("claude-opus-5-5");
        assert_eq!(meta.get("context_window").and_then(Value::as_u64), Some(12345));
    });
}

#[test]
fn efforts_fit_the_nearest_offered_level() {
    assert_eq!(fit_effort(Value::from("high"), &["low".into(), "high".into()]), "high");
    // Nearest wins, a higher one on a tie.
    assert_eq!(
        fit_effort(Value::from("medium"), &["low".into(), "high".into()]),
        "high"
    );
    assert_eq!(
        fit_effort(Value::from("max"), &["low".into(), "medium".into()]),
        "medium"
    );
    // Thinking is never turned off in its place.
    assert_eq!(fit_effort(Value::from("low"), &["none".into(), "high".into()]), "high");
    assert_eq!(fit_effort(Value::from("low"), &["none".into()]), "none");
    // Nothing offered: unchanged.
    assert_eq!(fit_effort(Value::from("low"), &[]), "low");
    assert_eq!(fit_effort(Value::Null, &["low".into()]), "low");
}

#[test]
fn base_names_drop_gateway_prefixes() {
    assert_eq!(base_model("gw-gpt-6-astra"), "gpt-6-astra");
    assert_eq!(base_model("deepseek/deepseek-reasoner"), "deepseek-reasoner");
    assert_eq!(base_model("my-gateway-claude-opus-5-5"), "claude-opus-5-5");
    assert_eq!(base_model("qwen3.8-max@default"), "qwen3.8-max");
    assert_eq!(base_model(""), "");
}

#[test]
fn a_shell_quote_matches_shlex() {
    assert_eq!(shell_quote("simple"), "simple");
    assert_eq!(shell_quote("with space"), "'with space'");
    assert_eq!(shell_quote("it's"), r#"'it'"'"'s'"#);
    assert_eq!(shell_quote(""), "''");
}

#[test]
fn the_settings_the_connection_uses_are_all_named() {
    // The connection's list is the flat settings plus the provider's own.
    let conn: Vec<&str> = connection_settings().to_vec();
    for key in [
        "provider",
        "gateway",
        "reasoning_effort",
        "model",
        "api_base",
        "auth",
        "api_key_env",
    ] {
        assert!(conn.contains(&key), "{key}");
    }
    for key in PROVIDER_SETTINGS {
        assert!(conn.contains(&key), "{key}");
        assert!(
            USER_SETTINGS.contains(&key),
            "a provider setting is a user setting too: {key}"
        );
    }
    assert_eq!(provider_settings(), &PROVIDER_SETTINGS);
    // Python's value formatting, as the exports print it.
    assert_eq!(display_value(&Value::Null), "None");
    assert_eq!(display_value(&Value::Bool(true)), "True");
    assert_eq!(display_value(&json!(1.5)), "1.5");
    assert_eq!(thousands(1234567), "1,234,567");
    assert_eq!(thousands(-42), "-42");
}

#[test]
fn a_trailing_shaped_value_is_not_taken_for_a_region_or_project() {
    // The pattern is matched whole: "us-east-1" is a region, "x us-east-1" is not.
    let mut env = crate::test_env::EnvGuard::new();
    env.remove("AWS_DEFAULT_REGION");
    let dir = home();
    with_home_override(dir.path(), || {
        env.set("AWS_REGION", "prefix-us-east-1-suffix");
        assert_eq!(
            service_places("bedrock").get("region").map(String::as_str),
            Some("us-east-1"),
            "an unusable value falls back to the preset's"
        );
        env.set("AWS_REGION", "eu-west-2");
        assert_eq!(
            service_places("bedrock").get("region").map(String::as_str),
            Some("eu-west-2")
        );
    });
}

#[test]
fn a_place_problem_quotes_the_value_as_python_does() {
    assert_eq!(
        place_problem("region", "").as_deref(),
        Some("Enter a region name like us-east-1.")
    );
    assert_eq!(
        place_problem("region", "evil.com").as_deref(),
        Some("'evil.com' is not a region name like us-east-1.")
    );
    // repr picks the other quote when the value has a single one, and escapes what it must.
    assert_eq!(
        place_problem("region", "it's").as_deref(),
        Some("\"it's\" is not a region name like us-east-1.")
    );
    assert_eq!(
        place_problem("region", "a'b\"c").as_deref(),
        Some("'a\\'b\"c' is not a region name like us-east-1.")
    );
    assert!(place_problem("region", "us-east-1").is_none());
}

#[test]
fn a_last_message_without_a_time_counts_as_no_messages() {
    let dir = home();
    with_home_override(dir.path(), || {
        let s = create(
            Some(tempfile::tempdir().unwrap().path().to_path_buf()),
            CreateOptions::default(),
        )
        .unwrap();
        std::fs::write(
            s.join("messages.json"),
            json!([{"time": 1.0}, {"text": "no time"}]).to_string(),
        )
        .unwrap();
        let read = info(&s);
        assert_eq!(read["has_messages"], false, "the last record has no numeric time");
        assert_eq!(
            read["asked"], read["updated"],
            "nothing asked, so the update time stands in"
        );
        std::fs::write(
            s.join("messages.json"),
            json!([{"time": 1.0}, {"time": "2.5"}]).to_string(),
        )
        .unwrap();
        let read = info(&s);
        assert_eq!(read["has_messages"], true);
        assert_eq!(read["asked"], 2.5);
        // A project field that is not a path is not a project.
        assert_eq!(
            project_path(&json!({"cwd": "/x"}).as_object().unwrap().clone()),
            Some("/x".into())
        );
        assert_eq!(
            project_path(&json!({"project": null, "cwd": "/x"}).as_object().unwrap().clone()),
            None
        );
        assert_eq!(
            project_path(&json!({"project": 3, "cwd": "/x"}).as_object().unwrap().clone()),
            None
        );
    });
}

#[test]
fn probing_a_lock_never_creates_it() {
    let dir = home();
    with_home_override(dir.path(), || {
        let s = create(
            Some(tempfile::tempdir().unwrap().path().to_path_buf()),
            CreateOptions::default(),
        )
        .unwrap();
        assert!(!locked(&s));
        assert!(
            !s.join(".state").join("session.lock").exists(),
            "a probe writes nothing"
        );
        std::fs::create_dir_all(s.join(".state")).unwrap();
        let held = crate::home::FileLock::exclusive(&s.join(".state").join("session.lock")).unwrap();
        assert!(locked(&s));
        drop(held);
        assert!(!locked(&s));
    });
}

#[test]
fn a_title_is_cut_at_a_space_only_past_the_halfway_mark() {
    // The limit counts characters; the space must be past the halfway point of the cut to be used.
    let line = "ab cd 中文字非常长的标题继续写下去";
    let cut = clip_title_at(line, 10);
    assert_eq!(cut.chars().count(), 10);
    assert!(cut.starts_with("ab cd 中文"), "{cut}");
    // A multibyte line is measured in characters, not bytes.
    let chinese = "中".repeat(100);
    assert_eq!(clip_title_at(&chinese, 10).chars().count(), 10);
}

#[test]
fn the_sync_of_a_connection_ignores_an_empty_active_id() {
    let dir = home();
    with_home_override(dir.path(), || {
        let mut data = Map::new();
        data.insert("active_connection".into(), Value::from(""));
        data.insert("connections".into(), json!({"": {"name": "x", "config": {}}}));
        data.insert("model".into(), Value::from("m"));
        sync_connection(&mut data);
        assert_eq!(
            data["connections"][""]["config"],
            json!({}),
            "an empty id is no active connection"
        );
    });
}

#[test]
fn git_root_finds_a_repository_and_gives_up_on_a_slow_git() {
    let repo = tempfile::tempdir().unwrap();
    git(repo.path(), &["init", "-q"]);
    let root = git_root(repo.path()).unwrap();
    assert_eq!(root.canonicalize().unwrap(), repo.path().canonicalize().unwrap());
    assert_eq!(git_root(&tempfile::tempdir().unwrap().path().join("missing")), None);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let fake_git = dir.path().join("slow-git");
        std::fs::write(&fake_git, "#!/bin/sh\nexec sleep 30\n").unwrap();
        std::fs::set_permissions(&fake_git, std::fs::Permissions::from_mode(0o755)).unwrap();
        let started = std::time::Instant::now();
        assert_eq!(
            git_root_with_git(dir.path(), &fake_git, Duration::from_millis(150)),
            None,
            "a slow git must be killed at the deadline"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "git_root waited past its deadline"
        );
    }
}

#[test]
fn model_efforts_for_reads_efforts_from_models_cache() {
    let home_dir = home();
    with_home_override(home_dir.path(), || {
        std::fs::write(
            home_dir.path().join("models.json"),
            json!({
                "fetched": 1,
                "models": {},
                "efforts": {
                    "custom.example.com": {
                        "custom-model-1": "low high"
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let cfg = json!({
            "api_base": "https://custom.example.com/v1",
            "model": "custom-model-1"
        })
        .as_object()
        .unwrap()
        .clone();
        assert_eq!(
            model_efforts_for(&cfg, None).unwrap(),
            vec!["low".to_string(), "high".to_string()]
        );
    });
}

#[test]
fn clip_title_at_zero_and_thousands_i64_min_do_not_panic() {
    assert_eq!(clip_title_at("hello world", 0), "");
    assert_eq!(clip_title_at("", 0), "");
    assert_eq!(clip_title_at("hello", 1), "…");
    assert_eq!(thousands(i64::MIN), "-9,223,372,036,854,775,808");
}

#[test]
fn fork_preserves_worktree_and_project_and_skips_symlinks() {
    let home_dir = home();
    let project = tempfile::tempdir().unwrap();
    let wt_dir = tempfile::tempdir().unwrap();
    with_home_override(home_dir.path(), || {
        let orig = create(
            Some(wt_dir.path().to_path_buf()),
            CreateOptions {
                interactive: true,
                project: true,
                worktree: Some(WorktreeRef {
                    project: project.path().to_path_buf(),
                    branch: "feat/demo".into(),
                    base: "main".into(),
                }),
                ..Default::default()
            },
        )
        .unwrap();
        #[cfg(unix)]
        {
            let images = orig.join("images");
            std::fs::create_dir_all(&images).unwrap();
            std::fs::write(images.join("real.txt"), b"ok").unwrap();
            std::os::unix::fs::symlink(project.path().join("does-not-exist"), images.join("dangling")).unwrap();
        }
        let forked = fork(&orig, ForkOptions::default()).unwrap();
        let forked_info = info(&forked);
        assert_eq!(
            forked_info.get("project").and_then(Value::as_str),
            Some(project.path().to_string_lossy().as_ref())
        );
        assert_eq!(forked_info["worktree"]["branch"], "feat/demo");
        assert_eq!(forked_info["worktree"]["base"], "main");
        #[cfg(unix)]
        {
            assert!(forked.join("images").join("real.txt").is_file());
            assert!(!forked.join("images").join("dangling").exists());
            assert!(forked.join("images").join("dangling").symlink_metadata().is_err());
        }
    });
}

#[test]
fn info_requires_finite_numeric_timestamp_for_has_messages() {
    let home_dir = home();
    let project = tempfile::tempdir().unwrap();
    with_home_override(home_dir.path(), || {
        let s = create(Some(project.path().to_path_buf()), CreateOptions::default()).unwrap();
        for bad in ["not-a-number", "NaN", "inf", "-inf"] {
            std::fs::write(s.join("messages.json"), json!([{"time": bad}]).to_string()).unwrap();
            let read = info(&s);
            assert_eq!(
                read["has_messages"], false,
                "bad timestamp {bad} must not mark has_messages"
            );
        }
    });
}

#[test]
fn front_matter_requires_closing_delimiter() {
    let closed = front_matter("---\nname: demo\ndescription: works\n---\nbody");
    assert_eq!(closed.get("name").map(String::as_str), Some("demo"));
    assert_eq!(closed.get("description").map(String::as_str), Some("works"));

    let unclosed = front_matter("---\nname: demo\ndescription: never closed");
    assert!(unclosed.is_empty(), "unclosed front matter must return empty map");
}

#[test]
fn the_persons_skills_are_found_everywhere_and_the_nearest_of_a_name_wins() {
    let tmp = tempfile::tempdir().unwrap();
    let person = tmp.path().canonicalize().unwrap();
    let project = person.join("work");
    let skill = |root: &Path, name: &str, about: &str| {
        let dir = root.join("skills").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {about}\n---\n"),
        )
        .unwrap();
    };
    skill(&person.join(".agents"), "shared", "everyone's");
    skill(&person.join(".agents"), "mine", "everyone's");
    skill(&person.join(".agents"), "ours", "everyone's");
    skill(&person.join(".drakon"), "mine", "Drakon's");
    skill(&person.join(".drakon"), "ours", "Drakon's");
    skill(&project.join(".agents"), "ours", "the project's");
    let found = |cwd: &Path, trusted: bool| -> Vec<(String, String)> {
        skills(cwd, trusted)
            .into_iter()
            .map(|s| (s.name, s.description))
            .collect()
    };
    let named = |rows: [(&str, &str); 3]| rows.map(|(name, about)| (name.to_string(), about.to_string())).to_vec();
    crate::home::with_home_override(person.join(".drakon"), || {
        let own = named([("mine", "Drakon's"), ("ours", "Drakon's"), ("shared", "everyone's")]);
        assert_eq!(
            found(&project, false),
            own,
            "they are the person's, whatever the folder"
        );
        let here = named([
            ("mine", "Drakon's"),
            ("ours", "the project's"),
            ("shared", "everyone's"),
        ]);
        assert_eq!(found(&project, true), here);
        assert_eq!(found(&person, true), own);
        let dirs = [person.join(".agents/skills"), person.join(".drakon/skills")];
        assert_eq!(skill_dirs(&person, true), dirs, "each folder once");
    });
    crate::home::with_home_override(person.join("elsewhere"), || {
        assert!(found(&project, false).is_empty(), "a home kept apart has only its own");
    });
}

#[test]
fn instruction_fallbacks_setting_turns_claude_md_off() {
    let dir = home();
    with_home_override(dir.path(), || {
        std::fs::write(dir.path().join("CLAUDE.md"), "claude rules").unwrap();
        let names = |cwd: &Path| -> Vec<String> {
            project_files(cwd)
                .iter()
                .map(|f| f.file_name().unwrap().to_string_lossy().into_owned())
                .collect()
        };
        assert_eq!(names(dir.path()), ["CLAUDE.md"]);
        save_setting("instruction_fallbacks", json!([])).unwrap();
        assert!(project_files(dir.path()).is_empty());
        save_setting("instruction_fallbacks", json!(["RULES.md"])).unwrap();
        std::fs::write(dir.path().join("RULES.md"), "r").unwrap();
        assert_eq!(names(dir.path()), ["RULES.md"]);
        std::fs::write(dir.path().join("AGENTS.md"), "a").unwrap();
        assert_eq!(names(dir.path()), ["AGENTS.md"]);
    });
}

#[test]
fn instruction_fallbacks_ignores_paths_hidden_names_and_duplicates() {
    let dir = home();
    with_home_override(dir.path(), || {
        let sub = dir.path().join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(dir.path().join("OUTSIDE.md"), "x").unwrap();
        std::fs::write(sub.join(".hidden.md"), "x").unwrap();
        std::fs::write(sub.join("RULES.md"), "r").unwrap();
        let bad = json!([
            "../OUTSIDE.md",
            "sub/RULES.md",
            dir.path().join("OUTSIDE.md").to_string_lossy(),
            "..",
            ".",
            ".hidden.md",
            "a\\b.md",
            3,
            "",
        ]);
        save_setting("instruction_fallbacks", bad.clone()).unwrap();
        assert!(project_files(&sub).is_empty());
        let mut with_rules = bad.as_array().unwrap().clone();
        with_rules.push(json!("RULES.md"));
        with_rules.push(json!("RULES.md"));
        save_setting("instruction_fallbacks", json!(with_rules)).unwrap();
        let names: Vec<String> = project_files(&sub)
            .iter()
            .map(|f| f.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["RULES.md"]);
    });
}
