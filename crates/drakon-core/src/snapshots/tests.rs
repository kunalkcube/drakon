//! Tests for the shadow-repository snapshots: real temporary folders, real git repositories and real file locks.

use super::*;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::process::Command;

fn git(cwd: &Path, args: &[&str]) {
    let out = Command::new("git").args(args).current_dir(cwd).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
}

fn project() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "-q", "-b", "main"]);
    git(dir.path(), &["config", "user.name", "Test"]);
    git(dir.path(), &["config", "user.email", "test@example.com"]);
    std::fs::write(dir.path().join("kept.txt"), "one\n").unwrap();
    git(dir.path(), &["add", "-A"]);
    git(dir.path(), &["commit", "-q", "-m", "first"]);
    dir
}

fn session(dir: &Path) -> PathBuf {
    let path = dir.join("sessions").join("20260101-000000-abcdef");
    std::fs::create_dir_all(&path).unwrap();
    path
}

/// A session's snapshots of `workdir`, under `home`.
fn setup(home: &Path, workdir: &Path) -> Snapshots {
    crate::home::with_home_override(home, || Snapshots::new(&session(home), workdir))
}

fn checkpoint_and_finish(shots: &mut Snapshots, label: &str) -> String {
    let commit = shots.checkpoint(label).expect("a checkpoint");
    // The turn's edits happen between the checkpoint and its end.
    let end = shots.commit("end").expect("an end commit");
    let _ = shots.finish(&commit, &end);
    commit
}

#[test]
fn store_is_one_repository_per_folder() {
    let home = tempfile::tempdir().unwrap();
    let workdir = tempfile::tempdir().unwrap();
    crate::home::with_home_override(home.path(), || {
        let a = store_for(workdir.path());
        let b = store_for(workdir.path());
        assert_eq!(a, b);
        assert!(a.starts_with(home.path().join("snapshots")));
        let name = workdir.path().file_name().unwrap().to_string_lossy().into_owned();
        assert!(a
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with(&format!("{name}-")));
        // A different folder is a different store.
        let other = tempfile::tempdir().unwrap();
        assert_ne!(store_for(other.path()), a);
    });
}

#[test]
fn a_checkpoint_records_the_files_and_undo_takes_back_a_turn() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let mut shots = setup(home.path(), work.path());
    std::fs::write(work.path().join("a.txt"), "one\n").unwrap();
    let commit = shots.checkpoint("turn one").unwrap();
    // The turn edits: a file changes, one is added.
    std::fs::write(work.path().join("a.txt"), "two\n").unwrap();
    std::fs::write(work.path().join("b.txt"), "new\n").unwrap();
    // The end boundary is recorded after the edits.
    let end = shots.commit("end").unwrap();
    let _ = shots.finish(&commit, &end);
    let undone = shots.undo(false).unwrap().unwrap();
    assert_eq!(undone.entry.commit, commit);
    assert!(undone.changes.iter().any(|c| c.path == "a.txt"));
    assert_eq!(std::fs::read_to_string(work.path().join("a.txt")).unwrap(), "one\n");
    assert!(!work.path().join("b.txt").exists(), "an added file is removed");
    assert!(shots.entries().is_empty(), "the checkpoint is dropped");
    assert!(shots.undo(false).unwrap().is_none());
}

#[test]
fn a_turn_without_a_recorded_end_is_not_taken_back() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let mut shots = setup(home.path(), work.path());
    std::fs::write(work.path().join("a.txt"), "one\n").unwrap();
    let commit = shots.checkpoint("no end").unwrap();
    std::fs::write(work.path().join("a.txt"), "edited\n").unwrap();
    // Without a recorded end there is no authorship: not even force takes it back.
    assert!(shots.undo(false).is_err());
    assert!(shots.undo(true).is_err());
    assert!(shots.restore_to(&commit, true).is_err());
    assert!(shots.preview_restore_to(&commit).is_err());
    assert_eq!(std::fs::read_to_string(work.path().join("a.txt")).unwrap(), "edited\n");
    assert_eq!(shots.entries().len(), 1, "the checkpoint stays, for /diff");
}

#[test]
fn someone_elses_change_to_the_same_lines_is_a_conflict() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    std::fs::write(work.path().join("f.txt"), "line one\nline two\nline three\n").unwrap();
    let mut shots = setup(home.path(), work.path());
    let commit = checkpoint_and_finish(&mut shots, "turn");
    // The turn changes the middle line...
    std::fs::write(work.path().join("f.txt"), "line one\nTURN changed this\nline three\n").unwrap();
    let end = shots.commit("end").unwrap();
    let _ = shots.finish(&commit, &end);
    // ...and someone else changes the same line after the turn ended.
    std::fs::write(work.path().join("f.txt"), "line one\nPERSON changed this\nline three\n").unwrap();
    let err = shots.undo(false).unwrap_err();
    match err {
        SnapshotError::Conflict(paths) => assert_eq!(paths, vec!["f.txt".to_string()]),
        other => panic!("expected a conflict, got {other}"),
    }
    assert_eq!(
        std::fs::read_to_string(work.path().join("f.txt")).unwrap(),
        "line one\nPERSON changed this\nline three\n",
        "nothing restored"
    );
    // Forced, the turn's edit is taken back and the person's change is overwritten (kept in `overwritten`).
    shots.undo(true).unwrap().unwrap();
    assert!(shots.overwritten.is_some());
    assert_eq!(
        std::fs::read_to_string(work.path().join("f.txt")).unwrap(),
        "line one\nline two\nline three\n"
    );
    let (_, paths) = shots.overwritten.clone().unwrap();
    assert_eq!(paths, vec!["f.txt".to_string()]);
}

#[test]
fn a_change_somewhere_else_is_kept() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    std::fs::write(work.path().join("f.txt"), "a\nb\nc\nd\n").unwrap();
    let mut shots = setup(home.path(), work.path());
    let commit = checkpoint_and_finish(&mut shots, "turn");
    std::fs::write(work.path().join("f.txt"), "a\nB-turned\nc\nd\n").unwrap();
    let end = shots.commit("end").unwrap();
    let _ = shots.finish(&commit, &end);
    std::fs::write(work.path().join("f.txt"), "a\nB-turned\nc\nD-person\n").unwrap();
    let undone = shots.undo(false).unwrap().unwrap();
    assert_eq!(undone.changes.len(), 1);
    let text = std::fs::read_to_string(work.path().join("f.txt")).unwrap();
    assert_eq!(
        text, "a\nb\nc\nD-person\n",
        "the turn's edit is taken back, the person's stays"
    );
}

#[test]
fn preview_shows_what_a_rewind_would_do() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    std::fs::write(work.path().join("f.txt"), "one\ntwo\nthree\n").unwrap();
    let mut shots = setup(home.path(), work.path());
    let commit = checkpoint_and_finish(&mut shots, "turn");
    std::fs::write(work.path().join("f.txt"), "one\nCHANGED\nthree\n").unwrap();
    let end = shots.commit("end").unwrap();
    let _ = shots.finish(&commit, &end);
    let preview = shots.preview_restore_to(&commit).unwrap();
    assert_eq!(preview.len(), 1);
    assert_eq!(preview[0]["path"], "f.txt");
    assert_eq!(preview[0]["status"], "M");
    assert_eq!(preview[0]["kept"], false);
    assert_eq!(preview[0]["conflict"], false);
    assert!(preview[0]["added"].as_u64().unwrap() >= 1);
    // The file did not move.
    assert_eq!(
        std::fs::read_to_string(work.path().join("f.txt")).unwrap(),
        "one\nCHANGED\nthree\n"
    );
}

#[test]
fn restore_to_rewinds_and_drops_later_checkpoints() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let mut shots = setup(home.path(), work.path());
    std::fs::write(work.path().join("f.txt"), "v1\n").unwrap();
    let first = shots.checkpoint("one").unwrap();
    std::fs::write(work.path().join("f.txt"), "v2\n").unwrap();
    let end = shots.commit("end").unwrap();
    let _ = shots.finish(&first, &end);
    // A later checkpoint of another turn, then a change after it: rewinding takes turn one back and nothing
    // after it is touched, since no turn claims it.
    let later = shots.checkpoint("two").unwrap();
    let later_end = shots.commit("end two").unwrap();
    let _ = shots.finish(&later, &later_end);
    let changes = shots.restore_to(&first, false).unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(std::fs::read_to_string(work.path().join("f.txt")).unwrap(), "v1\n");
    assert!(shots.entries().is_empty());
}

#[test]
fn restore_paths_puts_back_only_what_was_named() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    std::fs::write(work.path().join("a.txt"), "a1\n").unwrap();
    std::fs::write(work.path().join("b.txt"), "b1\n").unwrap();
    let mut shots = setup(home.path(), work.path());
    let commit = shots.checkpoint("turn").unwrap();
    std::fs::write(work.path().join("a.txt"), "a2\n").unwrap();
    std::fs::write(work.path().join("b.txt"), "b2\n").unwrap();
    let changes = shots.restore_paths(&commit, &["a.txt".to_string()]).unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(std::fs::read_to_string(work.path().join("a.txt")).unwrap(), "a1\n");
    assert_eq!(std::fs::read_to_string(work.path().join("b.txt")).unwrap(), "b2\n");
    assert_eq!(shots.entries().len(), 1, "the checkpoint stays");
}

#[test]
fn a_project_repository_lends_its_objects_and_is_never_written() {
    let home = tempfile::tempdir().unwrap();
    let project = project();
    let before = std::fs::read_to_string(project.path().join(".git").join("HEAD")).unwrap();
    let mut shots = setup(home.path(), project.path());
    shots.checkpoint("first").unwrap();
    let alternates = shots.git_dir.join("objects").join("info").join("alternates");
    let text = std::fs::read_to_string(&alternates).unwrap();
    assert!(text.trim().ends_with("objects"));
    assert_eq!(
        std::fs::read_to_string(project.path().join(".git").join("HEAD")).unwrap(),
        before
    );
    // The project's index is untouched too: the snapshot commit is in the private repository only.
    let status = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(project.path())
        .output()
        .unwrap();
    assert!(status.stdout.is_empty(), "{}", String::from_utf8_lossy(&status.stdout));
}

#[test]
fn ignored_files_and_large_files_are_left_out() {
    let home = tempfile::tempdir().unwrap();
    let project = project();
    std::fs::write(project.path().join(".gitignore"), "*.log\n").unwrap();
    std::fs::write(project.path().join("debug.log"), "ignored\n").unwrap();
    std::fs::write(
        project.path().join("big.bin"),
        vec![7u8; (MAX_FILE_BYTES + 10) as usize],
    )
    .unwrap();
    std::fs::write(project.path().join("small.txt"), "kept\n").unwrap();
    let mut shots = setup(home.path(), project.path());
    shots.checkpoint("turn").unwrap();
    let tracked = shots.git(&["ls-files"]).unwrap();
    assert!(tracked.contains("kept.txt"));
    assert!(tracked.contains("small.txt"));
    assert!(!tracked.contains("debug.log"));
    assert!(!tracked.contains("big.bin"));
    let exclude = std::fs::read_to_string(shots.git_dir.join("info").join("exclude")).unwrap();
    assert!(exclude.contains("node_modules/"), "the always-left-out list");
    assert!(
        exclude.contains("/big.bin"),
        "a large file stays out for good: {exclude}"
    );
    let workdir = std::fs::read_to_string(shots.git_dir.join("workdir")).unwrap();
    assert_eq!(workdir.trim(), shots.workdir.to_string_lossy());
}

#[test]
fn a_stale_index_lock_is_cleared() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let mut shots = setup(home.path(), work.path());
    shots.checkpoint("first").unwrap();
    // A git killed mid-command leaves its lock behind; the next checkpoint must not stay stuck on it.
    std::fs::write(shots.git_dir.join("index.lock"), "").unwrap();
    std::fs::write(work.path().join("a.txt"), "a\n").unwrap();
    assert!(shots.checkpoint("second").is_some());
    assert!(!shots.git_dir.join("index.lock").exists());
}

#[test]
fn a_file_lock_serializes_two_holders_in_one_process() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let shots = setup(home.path(), work.path());
    std::fs::create_dir_all(&shots.git_dir).unwrap();
    let held = crate::home::FileLock::exclusive(&shots.git_dir.join("drakon.lock")).unwrap();
    let path = shots.git_dir.join("drakon.lock");
    assert!(crate::home::FileLock::try_exclusive(&path).is_err());
    drop(held);
    assert!(crate::home::FileLock::try_exclusive(&path).is_ok());
}

#[test]
fn an_unborn_nested_repository_does_not_break_a_checkpoint() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(work.path().join("nested")).unwrap();
    git(&work.path().join("nested"), &["init", "-q"]);
    std::fs::write(work.path().join("nested").join("x.txt"), "x\n").unwrap();
    std::fs::write(work.path().join("a.txt"), "a\n").unwrap();
    let mut shots = setup(home.path(), work.path());
    assert!(shots.checkpoint("turn").is_some());
}

#[test]
fn restoring_into_a_nested_repository_is_refused() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let sub = work.path().join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(sub.join("x.txt"), "x\n").unwrap();
    let mut shots = setup(home.path(), work.path());
    let commit = shots.checkpoint("turn").unwrap();
    // The folder became a repository of its own: a restore into it would erase files and history the
    // checkpoint does not contain.
    std::fs::remove_file(sub.join("x.txt")).unwrap();
    git(&sub, &["init", "-q"]);
    git(&sub, &["config", "user.name", "Test"]);
    git(&sub, &["config", "user.email", "test@example.com"]);
    std::fs::write(sub.join("kept.txt"), "kept\n").unwrap();
    git(&sub, &["add", "-A"]);
    git(&sub, &["commit", "-q", "-m", "inner"]);
    let err = match shots.restore(&commit) {
        Ok(changes) => panic!("restored {changes:?}"),
        Err(err) => err,
    };
    let message = err.to_string();
    assert!(
        message.contains("Cannot restore files: nested Git repository at sub."),
        "{message}"
    );
    assert!(
        message.contains("No files were changed; checkpoints were kept."),
        "{message}"
    );
    // Nothing was restored, and the checkpoint is still there.
    assert!(sub.join("kept.txt").is_file());
    assert_eq!(shots.entries().len(), 1);
}

#[test]
fn a_checkpoint_in_the_home_folder_is_disabled() {
    let home = tempfile::tempdir().unwrap();
    let shots = crate::home::with_home_override(home.path(), || {
        let home_dir = dirs::home_dir().unwrap();
        Snapshots::new(&session(home.path()), &home_dir)
    });
    assert!(shots.disabled.is_some());
    assert!(shots
        .disabled
        .unwrap()
        .starts_with("undo is off when working directly in"));
}

#[cfg(unix)]
#[test]
fn case_insensitive_folders_are_detected_when_the_filesystem_is() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("Mixed.txt"), "x").unwrap();
    // On an ordinary (case-sensitive) Linux folder the probe says no; on a case-insensitive one it says yes.
    let same_file = std::fs::metadata(dir.path().join("Mixed.txt")).unwrap().ino()
        == std::fs::metadata(dir.path().join("mixed.txt"))
            .map(|m| m.ino())
            .unwrap_or(u64::MAX);
    assert_eq!(ignores_case(dir.path()), same_file);
}

#[test]
fn diff_reports_status_and_counts() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    std::fs::write(work.path().join("a.txt"), "one\ntwo\n").unwrap();
    let mut shots = setup(home.path(), work.path());
    let commit = shots.checkpoint("turn").unwrap();
    std::fs::write(work.path().join("a.txt"), "one\nTWO\nthree\n").unwrap();
    std::fs::write(work.path().join("b.txt"), "b\n").unwrap();
    let out = shots.diff(&commit, None, 400_000, "", None).unwrap();
    let files = out["files"].as_array().unwrap();
    assert_eq!(files.len(), 2);
    let a = files.iter().find(|f| f["path"] == "a.txt").unwrap();
    assert_eq!(a["status"], "M");
    assert_eq!(a["added"], 2);
    assert_eq!(a["deleted"], 1);
    let b = files.iter().find(|f| f["path"] == "b.txt").unwrap();
    assert_eq!(b["status"], "A");
    assert!(out["patch"].as_str().unwrap().contains("+three"));
    assert_eq!(out["cut"], false);
    // Narrowed to one file.
    let one = shots.diff(&commit, None, 400_000, "b.txt", None).unwrap();
    assert_eq!(one["files"].as_array().unwrap().len(), 1);
    // Cut at max_chars.
    let cut = shots.diff(&commit, None, 10, "", None).unwrap();
    assert_eq!(cut["cut"], true);
}

#[test]
fn another_sessions_overlap_stops_a_rewind() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    std::fs::write(work.path().join("f.txt"), "one\n").unwrap();
    // Two sessions in the same folder, the other one's checkpoint inside this turn's window.
    let mut mine = setup(home.path(), work.path());
    let commit = mine.checkpoint("my turn").unwrap();
    let other_dir = home.path().join("sessions").join("20260101-000000-123456");
    std::fs::create_dir_all(&other_dir).unwrap();
    crate::home::atomic_write_json(
        &other_dir.join("config.json"),
        &serde_json::json!({"workdir": work.path()}),
    )
    .unwrap();
    let mut other = crate::home::with_home_override(home.path(), || Snapshots::new(&other_dir, work.path()));
    other.checkpoint("their turn").unwrap();
    std::fs::write(work.path().join("f.txt"), "two\n").unwrap();
    let end = mine.commit("end").unwrap();
    let _ = mine.finish(&commit, &end);
    let err = mine.restore_to(&commit, false).unwrap_err();
    assert!(
        err.to_string().contains("Another session overlapped this turn"),
        "{err}"
    );
}

#[test]
fn literal_escapes_gitignore_metacharacters() {
    assert_eq!(literal("plain.txt"), "plain.txt");
    assert_eq!(literal("a*b?[c]"), r"a\*b\?\[c\]");
    assert_eq!(literal("ends "), "ends\\ ");
    assert_eq!(literal("#hash"), "\\#hash");
}

#[test]
fn line_counts_match_a_simple_change() {
    assert_eq!(line_counts(b"a\nb\nc\n", b"a\nB\nc\n"), (1, 1));
    assert_eq!(line_counts(b"a\n", b"a\nb\n"), (1, 0));
    assert_eq!(line_counts(b"a\nb\n", b"a\n"), (0, 1));
    assert_eq!(line_counts(b"same\n", b"same\n"), (0, 0));
}

#[test]
fn snapshot_entries_round_trip_through_the_index() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let shots = setup(home.path(), work.path());
    let entries = vec![Entry {
        commit: "abc".into(),
        label: "one".into(),
        time: 1.5,
        owner: "s1".into(),
        end: Some("def".into()),
        end_time: Some(2.5),
    }];
    shots.save(&entries).unwrap();
    let back = shots.entries();
    assert_eq!(back[0].commit, "abc");
    assert_eq!(back[0].end.as_deref(), Some("def"));
    assert_eq!(back[0].end_time, Some(2.5));
    // A broken index reads as no entries.
    std::fs::write(&shots.index, "not json").unwrap();
    assert!(shots.entries().is_empty());
}

#[test]
fn restore_to_and_preview_error_when_commit_is_missing() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    std::fs::write(
        work.path().join("a.txt"),
        "one
",
    )
    .unwrap();
    let mut shots = setup(home.path(), work.path());
    let c1 = shots.checkpoint("turn 1").unwrap();
    std::fs::write(
        work.path().join("a.txt"),
        "two
",
    )
    .unwrap();
    let e1 = shots.commit("end").unwrap();
    let _ = shots.finish(&c1, &e1);

    let err = shots.preview_restore_to("deadbeef").unwrap_err();
    assert!(err.to_string().contains("not found"), "unexpected error: {err}");
    let err = shots.restore_to("deadbeef", false).unwrap_err();
    assert!(err.to_string().contains("not found"), "unexpected error: {err}");
}

#[test]
fn diff_with_empty_paths_returns_empty_and_single_path_is_literal() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    std::fs::write(
        work.path().join("a.txt"),
        "one
",
    )
    .unwrap();
    std::fs::write(
        work.path().join("b[1].txt"),
        "before
",
    )
    .unwrap();
    let mut shots = setup(home.path(), work.path());
    let c1 = shots.checkpoint("turn 1").unwrap();
    std::fs::write(
        work.path().join("a.txt"),
        "changed
",
    )
    .unwrap();
    std::fs::write(
        work.path().join("b[1].txt"),
        "after
",
    )
    .unwrap();

    let empty = shots.diff(&c1, None, 1000, "", Some(&[])).unwrap();
    assert_eq!(empty["files"].as_array().unwrap().len(), 0);
    assert_eq!(empty["patch"], "");

    // Single path with glob characters is treated literally
    let literal_diff = shots.diff(&c1, None, 1000, "b[1].txt", None).unwrap();
    let files = literal_diff["files"].as_array().unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0]["path"], "b[1].txt");
}

#[test]
fn scratch_dir_is_private_and_removed_on_drop() {
    let path = {
        let dir = ScratchDir::new().unwrap();
        assert!(dir.path().is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path()).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
        }
        dir.path().to_path_buf()
    };
    assert!(!path.exists(), "ScratchDir must be cleaned up on drop");
}

#[cfg(unix)]
#[test]
fn undo_refuses_when_a_folder_became_a_link_out_of_the_work_tree() {
    let home = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let work = tmp.path().join("work");
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(work.join("sub")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("victim.txt"), "outside data\n").unwrap();
    std::fs::write(work.join("sub").join("victim.txt"), "inside v1\n").unwrap();
    let mut shots = setup(home.path(), &work);
    let commit = shots.checkpoint("turn").unwrap();
    std::fs::write(work.join("sub").join("victim.txt"), "inside v2\n").unwrap();
    std::fs::write(work.join("sub").join("added.txt"), "added by the turn\n").unwrap();
    let end = shots.commit("end").unwrap();
    let _ = shots.finish(&commit, &end);
    // Save only the turn's checkpoint, as the session would.
    let entries: Vec<Entry> = shots.entries().into_iter().filter(|e| e.commit == commit).collect();
    shots.save(&entries).unwrap();
    // The turn's edits are replaced by a linked folder pointing out of the working folder.
    std::fs::write(outside.join("added.txt"), "outside file of the same name\n").unwrap();
    std::fs::rename(work.join("sub").join("victim.txt"), work.join("victim-moved.txt")).unwrap();
    std::fs::remove_file(work.join("sub").join("added.txt")).unwrap();
    std::fs::remove_dir(work.join("sub")).unwrap();
    std::os::unix::fs::symlink(&outside, work.join("sub")).unwrap();
    let err = shots.undo(true).unwrap_err();
    assert!(err.to_string().contains("reached through a link"), "{err}");
    assert_eq!(
        std::fs::read_to_string(outside.join("victim.txt")).unwrap(),
        "outside data\n"
    );
    assert_eq!(
        std::fs::read_to_string(outside.join("added.txt")).unwrap(),
        "outside file of the same name\n"
    );
    assert_eq!(shots.entries(), entries, "nothing was undone, so the checkpoint stays");
}

#[cfg(unix)]
#[test]
fn a_restore_with_a_bad_second_path_changes_nothing() {
    let home = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let work = tmp.path().join("work");
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(work.join("good")).unwrap();
    std::fs::create_dir_all(work.join("bad")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(work.join("good").join("one.txt"), "v1\n").unwrap();
    std::fs::write(work.join("bad").join("two.txt"), "v1\n").unwrap();
    std::fs::write(outside.join("two.txt"), "outside\n").unwrap();
    let mut shots = setup(home.path(), &work);
    let commit = shots.checkpoint("turn").unwrap();
    std::fs::write(work.join("good").join("one.txt"), "v2\n").unwrap();
    std::fs::write(work.join("bad").join("two.txt"), "v2\n").unwrap();
    // The second path now goes through a linked folder out of the work tree.
    std::fs::remove_file(work.join("bad").join("two.txt")).unwrap();
    std::fs::remove_dir(work.join("bad")).unwrap();
    std::os::unix::fs::symlink(&outside, work.join("bad")).unwrap();
    let err = shots.restore(&commit).unwrap_err();
    assert!(err.to_string().contains("reached through a link"), "{err}");
    assert_eq!(
        std::fs::read_to_string(work.join("good").join("one.txt")).unwrap(),
        "v2\n"
    );
    assert_eq!(std::fs::read_to_string(outside.join("two.txt")).unwrap(), "outside\n");
}

#[cfg(unix)]
#[test]
fn a_restore_replaces_a_linked_file_without_touching_its_target() {
    let home = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let work = tmp.path().join("work");
    let outside = tmp.path().join("outside.txt");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(&outside, "outside\n").unwrap();
    std::fs::write(work.join("f.txt"), "v1\n").unwrap();
    let mut shots = setup(home.path(), &work);
    let commit = shots.checkpoint("turn").unwrap();
    std::fs::write(work.join("f.txt"), "v2\n").unwrap();
    std::fs::remove_file(work.join("f.txt")).unwrap();
    std::os::unix::fs::symlink(&outside, work.join("f.txt")).unwrap();
    shots.restore(&commit).unwrap();
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "outside\n");
    assert!(!work.join("f.txt").is_symlink());
    assert_eq!(std::fs::read_to_string(work.join("f.txt")).unwrap(), "v1\n");
}

#[test]
fn undo_and_rewind_still_restore_ordinary_files() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(work.path().join("sub")).unwrap();
    std::fs::write(work.path().join("sub").join("victim.txt"), "inside v1\n").unwrap();
    let mut shots = setup(home.path(), work.path());
    let commit = shots.checkpoint("turn").unwrap();
    std::fs::write(work.path().join("sub").join("victim.txt"), "inside v2\n").unwrap();
    std::fs::write(work.path().join("sub").join("added.txt"), "added\n").unwrap();
    let end = shots.commit("end").unwrap();
    let _ = shots.finish(&commit, &end);
    let last = shots.undo(false).unwrap().unwrap();
    assert_eq!(last.entry.commit, commit);
    assert_eq!(
        std::fs::read_to_string(work.path().join("sub").join("victim.txt")).unwrap(),
        "inside v1\n"
    );
    assert!(!work.path().join("sub").join("added.txt").exists());
}

#[cfg(unix)]
#[test]
fn leave_out_large_does_not_exclude_symlinks_to_large_files() {
    let home = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let big = outside.path().join("big.bin");
    std::fs::write(&big, vec![b'x'; (MAX_FILE_BYTES + 16) as usize]).unwrap();
    std::os::unix::fs::symlink(&big, work.path().join("link-to-big")).unwrap();
    let mut shots = setup(home.path(), work.path());
    let _commit = shots.checkpoint("turn").unwrap();
    let exclude = std::fs::read_to_string(shots.git_dir.join("info").join("exclude")).unwrap_or_default();
    assert!(
        !exclude.contains("link-to-big"),
        "symlink must not be excluded as large file: {exclude:?}"
    );
}

#[test]
fn checkpoint_and_finish_propagate_index_save_failure() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    std::fs::write(work.path().join("a.txt"), "one\n").unwrap();
    let mut shots = setup(home.path(), work.path());
    // Replace snapshots.json with a directory so atomic rename onto it fails.
    std::fs::create_dir_all(&shots.index).unwrap();
    assert!(shots.checkpoint("turn").is_none());
    assert!(shots.disabled.is_some());
    assert!(shots.finish("abc", "def").is_err());
}
