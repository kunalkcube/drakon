//! Read-only Git repository summary for the TUI footer: current branch and tracked diff line counts, without
//! executing any repository-configured hooks, filters, or diff drivers.

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use crate::process::{self, strip_git_env};

/// What reading a repository never needs, and what its own config could otherwise make a read start: hooks (a
/// status that refreshes the index runs post-index-change), a signature check (log.showSignature runs gpg.program),
/// an external diff. A refresh only reads, so it takes no optional lock and writes no index either.
const READ_ONLY: &[&str] = &[
    "--no-optional-locks",
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "log.showSignature=false",
];

/// Run `git` in `cwd`, cleaned of `GIT_*` variables and never waiting for a terminal prompt, returning stdout on
/// success.
fn run_git(cwd: &Path, args: &[&str], timeout: Duration) -> Option<String> {
    let mut command = Command::new("git");
    command.args(args).current_dir(cwd);
    strip_git_env(&mut command);
    command
        .env("GIT_LITERAL_PATHSPECS", "1")
        .env("GIT_TERMINAL_PROMPT", "0");
    let ran = process::run(command, timeout).ok()?;
    ran.success().then(|| ran.out())
}

/// The content filters Git is configured with here (`filter.<name>.clean/smudge/process`), from any config file.
fn filters(cwd: &Path) -> Vec<String> {
    let mut command = Command::new("git");
    command
        .args(["-c", "core.fsmonitor=false", "-c", "credential.interactive=false"])
        .args(["config", "-z", "--includes", "--get-regexp", r"^filter\."])
        .current_dir(cwd);
    strip_git_env(&mut command);
    let Ok(ran) = process::run(command, Duration::from_secs(5)) else {
        return Vec::new();
    };
    let out = ran.out();
    let mut names: Vec<String> = Vec::new();
    for entry in out.split('\0') {
        let key = entry.split_once('\n').map(|(k, _)| k).unwrap_or(entry);
        if !key.starts_with("filter.") || key.matches('.').count() < 2 {
            continue;
        }
        let Some(last) = key.rfind('.') else { continue };
        let name = &key["filter.".len()..last];
        if !name.is_empty() && !names.iter().any(|n| n == name) {
            names.push(name.to_string());
        }
    }
    names.sort();
    names
}

/// The flags that switch every configured content filter off.
fn no_filters(names: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for name in names {
        for (var, value) in [("clean", ""), ("smudge", ""), ("process", ""), ("required", "false")] {
            out.push("-c".into());
            out.push(format!("filter.{name}.{var}={value}"));
        }
    }
    out
}

/// Read-only `git` invocation that runs no repository-configured hooks, signature verifiers, or content filters.
fn read_git(cwd: &Path, args: &[&str], timeout: Duration, names: Option<&[String]>) -> Option<String> {
    let found;
    let names: &[String] = match names {
        Some(names) => names,
        None => {
            found = filters(cwd);
            &found
        }
    };
    let disabled = no_filters(names);
    let mut all: Vec<&str> = vec!["-c", "core.fsmonitor=false", "-c", "credential.interactive=false"];
    all.extend_from_slice(READ_ONLY);
    all.extend(disabled.iter().map(String::as_str));
    all.extend_from_slice(args);
    run_git(cwd, &all, timeout)
}

/// The tracked changes since HEAD, including the index. No untracked walk or remote lookup.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RepoBrief {
    pub branch: String,
    pub added: u64,
    pub deleted: u64,
}

/// Read the current branch and tracked diff counts for `cwd`, or `None` if `cwd` is not a Git repository.
///
/// Blocking: invokes `git` subprocesses synchronously. Async callers should offload via `spawn_blocking`.
pub fn repo_brief(cwd: &Path) -> Option<RepoBrief> {
    let timeout = Duration::from_secs(2);
    let branch = read_git(cwd, &["branch", "--show-current"], timeout, Some(&[]))?;
    let mut brief = RepoBrief {
        branch: if branch.trim().is_empty() {
            "detached".into()
        } else {
            branch.trim().to_string()
        },
        ..RepoBrief::default()
    };
    let args = [
        "diff",
        "--numstat",
        "-z",
        "--no-ext-diff",
        "--no-textconv",
        "--ignore-submodules=all",
        "--no-renames",
        "HEAD",
        "--",
    ];
    let Some(rows) = read_git(cwd, &args, timeout, None) else {
        return Some(brief);
    };
    for row in rows.split('\0') {
        let mut cols = row.splitn(3, '\t');
        if let (Some(add), Some(del), Some(_)) = (cols.next(), cols.next(), cols.next()) {
            brief.added += add.parse::<u64>().unwrap_or_default();
            brief.deleted += del.parse::<u64>().unwrap_or_default();
        }
    }
    Some(brief)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn git_or_fail(cwd: &Path, args: &[&str]) {
        let out = Command::new("git").args(args).current_dir(cwd).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }

    fn marker_script(path: &Path, marker: &Path) {
        fs::write(path, format!("#!/bin/sh\ntouch '{}'\ncat\n", marker.display())).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    #[cfg(unix)]
    fn hostile(cwd: &Path, tmp: &Path) -> PathBuf {
        let marker = tmp.join("REPOSITORY_PROGRAM_RAN");
        fs::create_dir_all(cwd).unwrap();
        git_or_fail(cwd, &["init", "-q", "-b", "main"]);
        git_or_fail(cwd, &["config", "user.name", "Test"]);
        git_or_fail(cwd, &["config", "user.email", "test@example.invalid"]);
        git_or_fail(cwd, &["config", "commit.gpgsign", "false"]);
        fs::write(cwd.join("a.txt"), "one\n").unwrap();
        git_or_fail(cwd, &["add", "."]);
        git_or_fail(cwd, &["commit", "-q", "-m", "initial"]);
        fs::write(cwd.join(".gitattributes"), "*.txt filter=evil diff=evil\n").unwrap();
        git_or_fail(cwd, &["add", ".gitattributes"]);
        git_or_fail(cwd, &["commit", "-q", "-m", "attributes"]);
        let tool = tmp.join("tool.sh");
        marker_script(&tool, &marker);
        let tool_s = tool.to_string_lossy().into_owned();
        for (key, value) in [
            ("filter.evil.clean", tool_s.clone()),
            ("filter.evil.process", tool_s.clone()),
            ("filter.evil.required", "true".into()),
            ("diff.evil.textconv", tool_s.clone()),
            ("log.showSignature", "true".into()),
            ("gpg.program", tool_s.clone()),
            ("core.fsmonitor", tool_s),
        ] {
            git_or_fail(cwd, &["config", key, &value]);
        }
        let hook = cwd.join(".git/hooks/post-index-change");
        marker_script(&hook, &marker);
        let tree = Command::new("git")
            .args(["rev-parse", "HEAD^{tree}"])
            .current_dir(cwd)
            .output()
            .unwrap();
        let parent = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(cwd)
            .output()
            .unwrap();
        let body = format!(
            "tree {}\nparent {}\nauthor T <t@t> 1700000000 +0000\ncommitter T <t@t> 1700000000 +0000\n\
             gpgsig -----BEGIN PGP SIGNATURE-----\n \n x\n -----END PGP SIGNATURE-----\n\nsigned\n",
            String::from_utf8_lossy(&tree.stdout).trim(),
            String::from_utf8_lossy(&parent.stdout).trim()
        );
        let mut child = Command::new("git")
            .args(["hash-object", "-t", "commit", "-w", "--stdin"])
            .current_dir(cwd)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::Write;
        child.stdin.as_mut().unwrap().write_all(body.as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        let commit = String::from_utf8_lossy(&out.stdout).trim().to_string();
        git_or_fail(cwd, &["update-ref", "refs/heads/main", &commit]);
        fs::write(cwd.join("a.txt"), "two\n").unwrap();
        marker
    }

    #[cfg(unix)]
    #[test]
    fn footer_counts_tracked_changes_without_running_repository_programs() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("repo");
        let marker = hostile(&cwd, tmp.path());
        fs::write(cwd.join("extra"), "ignore this untracked file\n").unwrap();
        let brief = repo_brief(&cwd).unwrap();
        assert_eq!(brief.branch, "main");
        assert_eq!((brief.added, brief.deleted), (1, 1));
        assert!(!marker.exists());
    }

    #[test]
    fn repo_brief_returns_none_outside_a_git_repository() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(repo_brief(tmp.path()), None);
    }
}
