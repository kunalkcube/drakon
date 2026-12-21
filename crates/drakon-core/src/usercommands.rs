//! Slash commands that are messages: the person's own (a Markdown file each), the skills by name, and two that come
//! with Drakon (/init, /review). Typed as `/name more words`, they send their text to the model, with the words put
//! in at `$ARGUMENTS` (or after it). They decide nothing for the model: they are what the person would type, kept.
//!
//! Where they are looked for, a later one replacing an earlier one of the same name:
//! - `~/.drakon/commands/NAME.md` (the person's own)
//! - `<repository>/.drakon/commands/NAME.md` (the project's, in a folder the person trusts, as its skills)
//!
//! A file may open with `---` lines holding `description: ...`, shown in the `/` menu.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::session::{front_matter, git_root, skills_with_root};

/// The shape a command's name must have.
pub fn name_pattern() -> &'static regex::Regex {
    static NAME: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    NAME.get_or_init(|| regex::Regex::new(r"^[a-z0-9][a-z0-9_-]{0,39}$").unwrap())
}

/// The commands Drakon itself brings: name -> (menu description, the text sent).
pub fn builtin() -> &'static [(&'static str, &'static str, &'static str)] {
    &[
        (
            "init",
            "write an AGENTS.md for this repository",
            "Look through this repository and write an AGENTS.md at its root for coding agents that work here: how \
             to set it up, build, lint and run the tests (the exact commands), how the code is laid out, and the \
             conventions and rules that matter here. Keep it short and specific to this repository. If there is an \
             AGENTS.md already, improve it rather than starting over.\n\n$ARGUMENTS",
        ),
        (
            "review",
            "review the uncommitted changes",
            "Review my uncommitted changes (`git diff` and `git diff --staged`, and new files) as a careful reviewer \
             would: bugs, missed cases, and anything that does not do what it seems to mean, most important first, \
             each with the file and line. Do not change any file.\n\n$ARGUMENTS",
        ),
    ]
}

/// Where command files are looked for: the person's own, then (in a trusted folder) the project's.
pub fn command_dirs(cwd: &Path, project: bool) -> Vec<PathBuf> {
    let root = if project {
        let canonical = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
        git_root(&canonical)
    } else {
        None
    };
    command_dirs_with_root(cwd, project, root.as_deref())
}

fn command_dirs_with_root(cwd: &Path, project: bool, repo_root: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = vec![crate::home::drakon_home().join("commands")];
    if project {
        let cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
        let mut bases: Vec<PathBuf> = Vec::new();
        let top = repo_root.map(Path::to_path_buf).unwrap_or_else(|| cwd.clone());
        for base in [top, cwd] {
            if !bases.contains(&base) {
                bases.push(base);
            }
        }
        for base in bases {
            dirs.push(base.join(".drakon").join("commands"));
        }
    }
    dirs
}

/// One command as the `/` menu lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    pub name: String,
    pub description: String,
    /// "builtin", "file" or "skill".
    pub kind: String,
    pub path: String,
}

/// The first non-empty line of a command file, without a heading marker.
fn first_line(text: &str) -> String {
    for line in without_front_matter(text).lines() {
        if !line.trim().is_empty() {
            return line.trim().trim_start_matches('#').trim().to_string();
        }
    }
    String::new()
}

/// A command file without its `---` front matter.
pub fn without_front_matter(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    if lines.first().map(|l| l.trim() == "---").unwrap_or(false) {
        for (i, line) in lines.iter().enumerate().skip(1) {
            if line.trim() == "---" {
                return lines[i + 1..].join("\n");
            }
        }
    }
    text.to_string()
}

/// Each available command: name (without the /), description, kind ("builtin", "file" or "skill") and, for a file or a
/// skill, its path. Names in `taken` (Drakon's own commands) are left out: those keep their meaning.
pub fn available(cwd: &Path, project: bool, taken: &[String]) -> Vec<Command> {
    let repo_root = if project {
        let canonical = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
        git_root(&canonical)
    } else {
        None
    };
    let mut found: BTreeMap<String, Command> = BTreeMap::new();
    for (name, about, _) in builtin() {
        found.insert(
            (*name).to_string(),
            Command {
                name: (*name).to_string(),
                description: (*about).to_string(),
                kind: "builtin".into(),
                path: String::new(),
            },
        );
    }
    for skill in skills_with_root(cwd, project, repo_root.as_deref()) {
        let name = skill.name.to_lowercase();
        if name_pattern().is_match(&name) {
            let description: String = if skill.description.is_empty() {
                "a skill".to_string()
            } else {
                skill.description.chars().take(200).collect()
            };
            found.insert(
                name.clone(),
                Command {
                    name,
                    description,
                    kind: "skill".into(),
                    path: skill.path.to_string_lossy().into_owned(),
                },
            );
        }
    }
    for root in command_dirs_with_root(cwd, project, repo_root.as_deref()) {
        let Ok(entries) = fs::read_dir(&root) else { continue };
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().map(|e| e == "md").unwrap_or(false))
            .collect();
        files.sort();
        for f in files {
            let name = f
                .file_stem()
                .map(|s| s.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            if !name_pattern().is_match(&name) {
                continue;
            }
            let Ok(text) = fs::read_to_string(&f) else { continue };
            let text: String = text.chars().take(20000).collect();
            let about = front_matter(&text)
                .get("description")
                .cloned()
                .filter(|d| !d.is_empty())
                .unwrap_or_else(|| first_line(&text));
            let description: String = about
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(200)
                .collect();
            found.insert(
                name.clone(),
                Command {
                    name,
                    description,
                    kind: "file".into(),
                    path: f.to_string_lossy().into_owned(),
                },
            );
        }
    }
    let gone: std::collections::BTreeSet<String> =
        taken.iter().map(|t| t.trim_start_matches('/').to_string()).collect();
    found.into_values().filter(|c| !gone.contains(&c.name)).collect()
}

/// The message a `/name words` stands for, or `None` when no such command is here.
pub fn expand(cwd: &Path, text: &str, project: bool, taken: &[String]) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (head, rest) = trimmed.split_once(char::is_whitespace).unwrap_or((trimmed, ""));
    if !head.starts_with('/') {
        return Some(expand_inline(cwd, text, project, taken));
    }
    let name = head[1..].to_lowercase();
    let args = rest.trim();
    let commands = available(cwd, project, taken);
    let command = commands.iter().find(|c| c.name == name)?;
    if command.kind == "skill" {
        return Some(with_skills(args, &inline_names(trimmed), &commands, &name));
    }
    let body = match command.kind.as_str() {
        "builtin" => builtin()
            .iter()
            .find(|(n, _, _)| *n == name)
            .map(|(_, _, body)| (*body).to_string())?,
        _ => fs::read_to_string(&command.path)
            .ok()
            .map(|t| without_front_matter(&t))?,
    };
    let expanded = if body.contains("$ARGUMENTS") {
        body.replace("$ARGUMENTS", args)
    } else if !args.is_empty() {
        format!("{}\n\n{args}", body.trim_end())
    } else {
        body
    };
    Some(expanded.trim().to_string())
}

/// Hide code from both completion and expansion, including unfinished examples while typing.
pub fn prose(text: &str) -> String {
    if !text.contains('`') && !text.contains("~~~") {
        return text.to_string();
    }
    let mut lines: Vec<String> = Vec::new();
    let mut fence = String::new();
    let mut ticks = String::new();
    for line in text.split('\n') {
        if !fence.is_empty() {
            let marker = line.trim();
            let fence_char = fence.chars().next().unwrap_or('`');
            // A fence closes on a run of at least its own length, with nothing else on the line.
            let run = marker.chars().take_while(|c| *c == fence_char).count();
            if run >= fence.chars().count() && marker.chars().all(|c| c == fence_char) {
                fence.clear();
            }
            lines.push(String::new());
            continue;
        }
        let rest = line.trim_start();
        let fence_char = rest.chars().next().filter(|c| *c == '`' || *c == '~');
        if let Some(ch) = fence_char {
            let run: String = rest.chars().take_while(|c| *c == ch).collect();
            if run.chars().count() >= 3 {
                fence = run;
                ticks.clear();
                lines.push(String::new());
                continue;
            }
        }
        // Split on runs of backticks, keeping the runs, as `re.split(r"(`+)", line)` does.
        let mut parts: Vec<String> = Vec::new();
        let mut chunk = String::new();
        let mut chars = line.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '`' {
                let mut run = String::from(c);
                while chars.peek() == Some(&'`') {
                    run.push('`');
                    chars.next();
                }
                parts.push(std::mem::take(&mut chunk));
                parts.push(run);
            } else {
                chunk.push(c);
            }
        }
        parts.push(chunk);
        for (i, part) in parts.iter_mut().enumerate() {
            if i % 2 == 1 {
                if ticks == *part {
                    ticks.clear();
                } else if ticks.is_empty() {
                    ticks = part.clone();
                }
            } else if !ticks.is_empty() {
                part.clear();
            }
        }
        lines.push(parts.concat());
    }
    lines.join("\n")
}

/// Lowercased names of inline `/skill` references in text whose code is already hidden.
fn inline_matches(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut names: Vec<String> = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '/' || (i > 0 && !chars[i - 1].is_whitespace()) {
            i += 1;
            continue;
        }
        let start = i + 1;
        let mut end = start;
        while end < chars.len() && (chars[end].is_ascii_alphanumeric() || chars[end] == '_' || chars[end] == '-') {
            end += 1;
        }
        let len = end - start;
        let first_ok = len >= 1 && chars[start].is_ascii_alphanumeric();
        // Python's `(?![\w/.-])`: no word character, slash, dot or hyphen right after the name.
        let next_ok =
            end >= chars.len() || !(chars[end].is_alphanumeric() || matches!(chars[end], '_' | '/' | '.' | '-'));
        if (1..=40).contains(&len) && first_ok && next_ok {
            let name: String = chars[start..end].iter().map(|c| c.to_ascii_lowercase()).collect();
            if !names.contains(&name) {
                names.push(name);
            }
            i = end;
            continue;
        }
        i += 1;
    }
    names
}

/// Names of inline `/skill` references in `text`, code examples left out.
pub fn inline_names(text: &str) -> Vec<String> {
    inline_matches(&prose(text))
}

/// `inline_names` for text whose code has already been hidden with `prose`.
pub fn inline_names_in(text: &str) -> Vec<String> {
    inline_matches(text)
}

fn with_skills(text: &str, names: &[String], commands: &[Command], leading: &str) -> String {
    let skills: std::collections::HashMap<&str, &str> = commands
        .iter()
        .filter(|c| c.kind == "skill")
        .map(|c| (c.name.as_str(), c.path.as_str()))
        .collect();
    let note = |name: &str| -> Option<String> {
        skills
            .get(name)
            .map(|path| format!("Use the `{name}` skill: read {path} first and follow it."))
    };
    let notes: Vec<String> = names
        .iter()
        .filter(|n| n.as_str() != leading)
        .filter_map(|n| note(n))
        .collect();
    let mut text = text.to_string();
    if !leading.is_empty() {
        if let Some(leading_note) = note(leading) {
            text = format!("{leading_note}\n\n{text}").trim_end().to_string();
        }
    }
    if notes.is_empty() {
        text
    } else {
        format!("{}\n\n{}", text.trim_end(), notes.join("\n"))
    }
}

/// A message with a skill named in the middle: the text stays, with the skill's note added at the end.
pub fn expand_inline(cwd: &Path, text: &str, project: bool, taken: &[String]) -> String {
    let names = if text.contains('/') {
        inline_names(text)
    } else {
        Vec::new()
    };
    if names.is_empty() {
        return text.to_string();
    }
    with_skills(text, &names, &available(cwd, project, taken), "")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn the_builtins_are_always_there() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        crate::home::with_home_override(home.path(), || {
            let names: Vec<String> = available(dir.path(), true, &[]).into_iter().map(|c| c.name).collect();
            assert_eq!(names, vec!["init".to_string(), "review".to_string()]);
            let expanded = expand(dir.path(), "/init please", true, &[]).unwrap();
            assert!(expanded.contains("write an AGENTS.md"));
            assert!(expanded.ends_with("please"), "arguments are appended at $ARGUMENTS");
            // Newline and tab also separate the command name from its arguments.
            let expanded_nl = expand(dir.path(), "/init\nfocus on tests", true, &[]).unwrap();
            assert!(expanded_nl.ends_with("focus on tests"));
            let expanded_tab = expand(dir.path(), "/init\tquick", true, &[]).unwrap();
            assert!(expanded_tab.ends_with("quick"));
            // A name Drakon took is left out.
            let without = available(dir.path(), true, &["init".to_string()]);
            assert_eq!(without.len(), 1);
            assert_eq!(without[0].name, "review");
        });
    }

    #[test]
    fn command_files_are_read_with_their_description() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        crate::home::with_home_override(home.path(), || {
            write(
                &home.path().join("commands").join("mine.md"),
                "---\ndescription: do my thing\n---\nBody $ARGUMENTS\n",
            );
            write(&home.path().join("commands").join("bad name.md"), "ignored\n");
            let found = available(dir.path(), true, &[]);
            let mine = found.iter().find(|c| c.name == "mine").unwrap();
            assert_eq!(mine.description, "do my thing");
            assert_eq!(mine.kind, "file");
            assert!(found.iter().all(|c| c.name != "bad name"));
            assert_eq!(
                expand(dir.path(), "/mine with args", true, &[]).unwrap(),
                "Body with args"
            );
            // Without arguments the placeholder is emptied, not kept.
            assert_eq!(expand(dir.path(), "/mine", true, &[]).unwrap(), "Body");
            assert_eq!(expand(dir.path(), "/nope", true, &[]), None);
            // A message that is no command goes through unchanged, so inline skills can be found in it.
            assert_eq!(
                expand(dir.path(), "plain text", true, &[]).as_deref(),
                Some("plain text")
            );
        });
    }

    #[test]
    fn the_projects_commands_replace_the_persons_of_the_same_name() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        crate::home::with_home_override(home.path(), || {
            let out = std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(dir.path())
                .output()
                .unwrap();
            assert!(out.status.success());
            write(&home.path().join("commands").join("shared.md"), "mine\n");
            write(
                &dir.path().join(".drakon").join("commands").join("shared.md"),
                "theirs\n",
            );
            assert_eq!(expand(dir.path(), "/shared", true, &[]).unwrap(), "theirs");
            // In a folder the person does not trust, the project's commands are not read.
            assert_eq!(expand(dir.path(), "/shared", false, &[]).unwrap(), "mine");
        });
    }

    #[test]
    fn a_skill_is_a_command_too() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        crate::home::with_home_override(home.path(), || {
            let skill = home.path().join("skills").join("helper");
            write(
                &skill.join("SKILL.md"),
                "---\nname: Helper\ndescription: helps\n---\nsteps\n",
            );
            let cmd = available(dir.path(), true, &[])
                .into_iter()
                .find(|c| c.name == "helper")
                .unwrap();
            assert_eq!(cmd.kind, "skill");
            assert_eq!(cmd.description, "helps");
            let expanded = expand(dir.path(), "/helper go", true, &[]).unwrap();
            assert!(expanded.starts_with("Use the `helper` skill: read "));
            assert!(expanded.ends_with("\n\ngo"));
        });
    }

    #[test]
    fn a_skill_named_in_the_middle_of_a_message_is_expanded() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        crate::home::with_home_override(home.path(), || {
            let skill = home.path().join("skills").join("deploy");
            write(
                &skill.join("SKILL.md"),
                "---\nname: deploy\ndescription: ship it\n---\nSteps\n",
            );
            let out = expand(dir.path(), "please /deploy staging", false, &[]).unwrap();
            assert!(out.starts_with("please /deploy staging"), "{out:?}");
            assert!(out.contains("Use the `deploy` skill"), "{out:?}");
            // Paths and neighbours do not count as a skill name.
            for text in [
                "see /nothing and a/deploy and /usr/bin",
                "see /nothing a/deploy",
                "see /nothing /deploy/extra",
                "see /nothing /deploy.sh",
                "see /nothing /deploy-x",
                "x\n```\n/deploy\n```",
            ] {
                let out = expand(dir.path(), text, false, &[]).unwrap();
                assert!(!out.contains("skill"), "{text:?} -> {out:?}");
            }
            // Names may touch non-ASCII text on either side.
            assert_eq!(inline_names("é /deploy ü"), vec!["deploy"]);
            assert_eq!(inline_names("a /deploy /Deploy\n`b` /x-y"), vec!["deploy", "x-y"]);
            assert_eq!(inline_names(&format!("/{}", "a".repeat(41))), Vec::<String>::new());
            assert_eq!(inline_names(&format!("/{}", "a".repeat(40))), vec!["a".repeat(40)]);
        });
    }

    #[test]
    fn skill_combinations_and_code_examples() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        crate::home::with_home_override(home.path(), || {
            for name in ["audit", "deploy"] {
                let skill = home.path().join("skills").join(name);
                write(
                    &skill.join("SKILL.md"),
                    &format!("---\nname: {name}\ndescription: demo\n---\nSteps\n"),
                );
            }
            for text in [
                "/audit then /deploy and /audit",
                "/audit\n/deploy",
                "check /audit\n/deploy",
            ] {
                let out = expand(dir.path(), text, false, &[]).unwrap();
                assert_eq!(out.matches("Use the `audit` skill").count(), 1, "{text:?} -> {out:?}");
                assert_eq!(out.matches("Use the `deploy` skill").count(), 1, "{text:?} -> {out:?}");
            }
            for text in [
                "show `run /deploy now`",
                "``code ` /deploy ` ``",
                "example\n~~~~\n```\n /deploy\n~~~~",
            ] {
                assert_eq!(inline_names(text), Vec::<String>::new(), "{text:?}");
            }
        });
    }

    #[test]
    fn no_command_lookup_for_ordinary_messages() {
        let dir = tempfile::tempdir().unwrap();
        // No home override is needed: with no `/name` in the text the skill folders are never read.
        for text in ["hello", "see /usr/bin", "`run /deploy now`"] {
            assert_eq!(expand_inline(dir.path(), text, false, &[]), text);
        }
    }

    #[test]
    fn front_matter_is_stripped() {
        assert_eq!(without_front_matter("---\na: b\n---\nbody"), "body");
        assert_eq!(without_front_matter("no matter"), "no matter");
        assert_eq!(without_front_matter("---\nunclosed"), "---\nunclosed");
        assert_eq!(first_line("---\ndescription: x\n---\n\n# Heading\nmore"), "Heading");
    }
}
