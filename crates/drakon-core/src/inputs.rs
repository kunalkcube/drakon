//! What the person types: `@file` completion, image paths in a message, and the history one file keeps for every
//! folder.

use std::collections::{BTreeSet, BinaryHeap};
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use walkdir::WalkDir;

pub use crate::home::epoch_secs as now;

/// Folders a fallback walk never enters.
pub const SKIP_DIRS: [&str; 12] = [
    ".git",
    "node_modules",
    ".venv",
    "venv",
    "__pycache__",
    ".mypy_cache",
    ".pytest_cache",
    "dist",
    "build",
    ".tox",
    ".next",
    "target",
];
/// The most files an index keeps.
pub const MAX_FILES: usize = 20000;
/// How long a scan is reused.
pub const TTL: Duration = Duration::from_secs(15);

fn generated() -> &'static regex::Regex {
    static GENERATED: OnceLock<regex::Regex> = OnceLock::new();
    GENERATED.get_or_init(|| {
        // Written by tools, never by a person: left out of @ suggestions even where nothing ignores them (no .gitignore).
        regex::Regex::new(
            r"(^|/)(__pycache__|\.pytest_cache|\.mypy_cache|\.ruff_cache|node_modules)/|\.py[co]$|\.DS_Store$",
        )
        .unwrap()
    })
}

fn image_re() -> &'static regex::Regex {
    static IMAGE_RE: OnceLock<regex::Regex> = OnceLock::new();
    // Unquoted, a path runs to the first space a shell would split it at. No-break spaces are not such a space: macOS
    // names screenshots "Screenshot 2026-11-03 at 11.27.37\u{202f}AM.png", and a terminal escapes the plain spaces of
    // a dragged-in file but not that one.
    IMAGE_RE
        .get_or_init(|| {
            regex::RegexBuilder::new(
                r#"'([^']+?\.(?:png|jpe?g|gif|webp))'|"([^"]+?\.(?:png|jpe?g|gif|webp))"|((?:[^\s'"\\]|[\u{a0}\u{202f}]|\\\S)+\.(?:png|jpe?g|gif|webp))(?:\s|$|[,.;:)!?])"#,
            )
            .case_insensitive(true)
            .build()
            .unwrap()
        })
}

/// The SHA-256 of some bytes, as hex.
pub fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

/// The file `raw` names, relative to `cwd` unless absolute; a typed or copied screenshot name with a plain space
/// before AM/PM also finds the file macOS wrote with a narrow no-break space there, and the other way round.
fn macos_ampm_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"( |\u{202f})([AP]M\.\w+)$").unwrap())
}

pub fn existing(raw: &str, cwd: &Path) -> Option<PathBuf> {
    let expanded = expand_user(raw);
    let path = if expanded.is_absolute() {
        expanded
    } else {
        cwd.join(expanded)
    };
    if path.is_file() {
        return Some(path);
    }
    let text = path.to_string_lossy();
    if let Some(caps) = macos_ampm_re().captures(&text) {
        let swapped = if &caps[1] == " " { "\u{202f}" } else { " " };
        let other = PathBuf::from(macos_ampm_re().replace(&text, format!("{swapped}$2")).into_owned());
        if other != path && other.is_file() {
            return Some(other);
        }
    }
    None
}

/// The seconds a path converter may take (the Python's `timeout=2`).
pub const WSLPATH_TIMEOUT: Duration = Duration::from_secs(2);

/// Run a command and wait at most `timeout` for it, draining piped output without deadlocking and killing it on
/// timeout. `None` when it could not start or timed out.
fn run_with_timeout(command: Command, timeout: Duration) -> Option<crate::process::Ran> {
    crate::process::run(command, timeout).ok()
}

/// `Path.expanduser()` for the cases that matter here: `~` and `~/...`.
pub fn expand_user(raw: &str) -> PathBuf {
    if raw == "~" {
        return dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")).join(rest);
    }
    PathBuf::from(raw)
}

/// Whether a path is absolute in the Windows sense (`C:\...`, `\\server\share`).
pub fn windows_absolute(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        return true;
    }
    raw.starts_with(r"\\")
}

/// The image file a raw path names. The literal filename is tried first: backslashes may be part of a POSIX name or a
/// Windows path separator. *shell_escaped* unescapes `\ ` style escapes when that first try failed.
pub fn image_file(raw: &str, cwd: &Path, shell_escaped: bool) -> Option<PathBuf> {
    if let Some(path) = existing(raw, cwd) {
        return Some(path);
    }
    if windows_absolute(raw) {
        // Terminals can paste Windows paths into WSL unchanged; wslpath knows the actual drive and UNC mounts.
        if !cfg!(target_os = "linux") {
            return None;
        }
        let mut cmd = Command::new("wslpath");
        cmd.args(["-a", "-u", raw]);
        let out = run_with_timeout(cmd, WSLPATH_TIMEOUT)?;
        let translated = out.out().trim_end_matches(['\r', '\n']).to_string();
        if out.success() && Path::new(&translated).is_absolute() {
            return existing(&translated, cwd);
        }
        return None;
    }
    if shell_escaped {
        let unescaped = unescape(raw);
        if unescaped != raw {
            return existing(&unescaped, cwd);
        }
    }
    None
}

/// `re.sub(r"\\(.)", r"\1", raw)`: drop one backslash before any character.
pub fn unescape(raw: &str) -> String {
    let mut out = String::new();
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
                continue;
            }
        }
        out.push(c);
    }
    out
}

/// The first `IMAGES_MAX`-style "remaining" attachments of a text: the prepared bytes, so sending never reopens the
/// unoptimized file, and the problems to show the person.
pub fn find_images(
    text: &str,
    cwd: &Path,
    max_bytes: usize,
    remaining: usize,
) -> (Vec<(PathBuf, Vec<u8>)>, Vec<String>) {
    let mut images = Vec::new();
    let mut problems = Vec::new();
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
    for caps in image_re().captures_iter(text) {
        let (raw, shell_escaped) = match (caps.get(1), caps.get(2), caps.get(3)) {
            (Some(m), _, _) => (m.as_str(), false),
            (_, Some(m), _) => (m.as_str(), false),
            (_, _, Some(m)) => (m.as_str(), true),
            _ => continue,
        };
        let Some(path) = image_file(raw, cwd, shell_escaped) else {
            continue;
        };
        if !seen.insert(path.clone()) {
            continue;
        }
        if images.len() >= remaining {
            problems.push(format!(
                "Only {} images can be attached per message.",
                super::attachments::IMAGES_MAX
            ));
            break;
        }
        let prepared = super::attachments::read(&path)
            .map_err(crate::CoreError::Io)
            .and_then(|data| super::attachments::prepare(&data, max_bytes));
        match prepared {
            Ok(data) => images.push((path, data)),
            Err(err) => problems.push(format!("{} was not attached ({err})", path.display())),
        }
    }
    (images, problems)
}

/// The image file that `text` names, when the whole text is one path (a file dragged into the terminal).
pub fn image_path(text: &str, cwd: &Path) -> Option<PathBuf> {
    let mut raw = text.trim().to_string();
    let quoted = raw.chars().count() > 1
        && raw.chars().next() == raw.chars().last()
        && matches!(raw.chars().next(), Some('"') | Some('\''));
    if quoted {
        raw = raw[1..raw.len() - 1].to_string();
    }
    if raw.contains('\n') || !has_image_extension(&raw) {
        return None;
    }
    image_file(&raw, cwd, !quoted)
}

fn has_image_extension(raw: &str) -> bool {
    // `re.search(r"\.(png|jpe?g|gif|webp)$", raw, re.I)`: anchored at the end, so only the last one counts.
    let lower = raw.to_lowercase();
    let last = lower.rsplit_once('.').map(|(_, ext)| ext).unwrap_or("");
    matches!(last, "png" | "jpg" | "jpeg" | "gif" | "webp")
}

/// The project's files for `@` completion: `git ls-files` (tracked and untracked, not ignored) in a repository,
/// otherwise a walk that skips hidden and dependency directories. Refreshed at most every 15 seconds.
#[derive(Debug)]
pub struct FileIndex {
    root: PathBuf,
    files: Vec<String>,
    dirs: Vec<String>,
    loaded: Option<Instant>,
}

impl FileIndex {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            files: Vec::new(),
            dirs: Vec::new(),
            loaded: None,
        }
    }

    fn refresh(&mut self) {
        let stale = self.loaded.map(|t| t.elapsed() > TTL).unwrap_or(true);
        if stale {
            self.files = self.scan();
            self.loaded = Some(Instant::now());
            // The folders the files are in, as "src/" ("look at @src/" is asked as often as about one file).
            let mut dirs: BTreeSet<&str> = BTreeSet::new();
            for f in &self.files {
                for (idx, _) in f.match_indices('/') {
                    dirs.insert(&f[..=idx]);
                }
            }
            self.dirs = dirs.into_iter().map(str::to_string).collect();
        }
    }

    /// The indexed files, scanning again when the last scan is older than the TTL.
    pub fn list(&mut self) -> Vec<String> {
        self.refresh();
        self.files.clone()
    }

    /// The folders the indexed files are in, as `src/`.
    pub fn dirs(&mut self) -> Vec<String> {
        self.refresh();
        self.dirs.clone()
    }

    fn scan(&self) -> Vec<String> {
        let mut command = Command::new("git");
        command
            .args([
                "-c",
                "core.fsmonitor=false",
                "ls-files",
                "-z",
                "-co",
                "--exclude-standard",
            ])
            .current_dir(&self.root);
        crate::process::strip_git_env(&mut command);
        if let Ok(out) = crate::process::run(command, Duration::from_secs(10)) {
            if out.success() {
                let text = String::from_utf8_lossy(&out.stdout);
                // NUL delimiters preserve names that Git otherwise quotes, including tabs, quotes and backslashes.
                return text
                    .split('\0')
                    .filter(|f| !f.is_empty() && !generated().is_match(f))
                    .take(MAX_FILES)
                    .map(str::to_string)
                    .collect();
            }
        }
        let mut found: Vec<String> = Vec::new();
        let walk = WalkDir::new(&self.root).into_iter().filter_entry(|e| {
            if e.depth() == 0 {
                return true;
            }
            if e.file_type().is_dir() {
                let name = e.file_name().to_string_lossy();
                !name.starts_with('.') && !SKIP_DIRS.contains(&name.as_ref())
            } else {
                true
            }
        });
        for entry in walk.flatten() {
            if !entry.file_type().is_file() {
                continue;
            }
            let Ok(rel) = entry.path().strip_prefix(&self.root) else {
                continue;
            };
            let rel = rel.to_string_lossy().replace('\\', "/");
            if generated().is_match(&rel) {
                continue;
            }
            found.push(rel);
            if found.len() >= MAX_FILES {
                break;
            }
        }
        found.truncate(MAX_FILES);
        found
    }

    /// The best completions for `query`, best first: a path that starts with it, then a file name that does, then a
    /// file name that contains it, then a path that does, then the letters in order. Ties go to the shorter path.
    pub fn matches(&mut self, query: &str, limit: usize) -> Vec<String> {
        self.refresh();
        if limit == 0 {
            return Vec::new();
        }
        let q = query.to_lowercase();
        let rank = |path: &str| -> Option<u8> {
            if q.is_empty() {
                return Some(0);
            }
            let lower;
            let p = if path.bytes().any(|b| b.is_ascii_uppercase() || !b.is_ascii()) {
                lower = path.to_lowercase();
                lower.as_str()
            } else {
                path
            };
            let base = p.rsplit('/').next().unwrap_or(p);
            if p.starts_with(&q) {
                return Some(0);
            }
            if base.starts_with(&q) {
                return Some(1);
            }
            if base.contains(&q) {
                return Some(2);
            }
            if p.contains(&q) {
                return Some(3);
            }
            let mut iter = p.chars();
            if q.chars().all(|c| iter.any(|p| p == c)) {
                Some(4)
            } else {
                None
            }
        };
        // The picker needs only the best few names, even when a bare @ matches the entire index.
        let mut best = BinaryHeap::new();
        for path in self.files.iter().chain(&self.dirs) {
            let Some(r) = rank(path.trim_end_matches('/')) else {
                continue;
            };
            let score = (r, path.len(), path);
            if best.len() < limit {
                best.push(score);
            } else if let Some(mut worst) = best.peek_mut() {
                if score < *worst {
                    *worst = score;
                }
            }
        }
        best.into_sorted_vec()
            .into_iter()
            .map(|(_, _, path)| path.clone())
            .collect()
    }
}

/// What was sent, from every folder, in one file (prompt_toolkit's `FileHistory` format, each entry's comment line
/// naming the folder it was sent from): up and Ctrl-R go through this folder's messages first, newest first, then the
/// rest.
#[derive(Debug, Clone)]
pub struct ProjectHistory {
    pub filename: PathBuf,
    pub cwd: String,
}

impl ProjectHistory {
    pub fn new(filename: impl Into<PathBuf>, cwd: &Path) -> Self {
        Self {
            filename: filename.into(),
            cwd: cwd.to_string_lossy().into_owned(),
        }
    }

    /// Every stored message, this folder's first and each group newest first.
    pub fn load_history_strings(&self) -> Vec<String> {
        let mut here: Vec<String> = Vec::new();
        let mut elsewhere: Vec<String> = Vec::new();
        let mut lines: Vec<String> = Vec::new();
        let mut where_ = String::new();
        let mut add = |lines: &mut Vec<String>, where_: &str| {
            if !lines.is_empty() {
                let mut text = lines.concat();
                if text.ends_with('\n') {
                    text.pop(); // the trailing newline of the last "+line"
                }
                if where_ == self.cwd {
                    here.push(text);
                } else {
                    elsewhere.push(text);
                }
            }
        };
        if let Ok(bytes) = fs::read(&self.filename) {
            let text = String::from_utf8_lossy(&bytes);
            for line in text.split_inclusive('\n') {
                if let Some(rest) = line.strip_prefix('+') {
                    lines.push(rest.to_string());
                    continue;
                }
                add(&mut lines, &where_);
                lines = Vec::new();
                if let Some(comment) = line.strip_prefix("# ") {
                    where_ = comment
                        .split_once(" · ")
                        .map(|(_, folder)| folder.trim().to_string())
                        .unwrap_or_default();
                }
            }
            add(&mut lines, &where_);
        }
        here.reverse();
        elsewhere.reverse();
        here.extend(elsewhere);
        here
    }

    /// Append one message to the history file atomically in a single locked write so concurrent sessions never
    /// interleave multi-line entries.
    pub fn store_string(&mut self, text: &str) -> std::io::Result<()> {
        if let Some(parent) = self.filename.parent() {
            fs::create_dir_all(parent)?;
        }
        let lock_path = self.filename.with_extension("lock");
        let _lock = crate::home::FileLock::exclusive(&lock_path)?;
        let mut file = fs::OpenOptions::new().create(true).append(true).open(&self.filename)?;
        let stamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.6f").to_string();
        let mut entry = format!("\n# {stamp} · {}\n", self.cwd);
        for line in text.split('\n') {
            entry.push('+');
            entry.push_str(line);
            entry.push('\n');
        }
        file.write_all(entry.as_bytes())
    }
}

/// The middle of a long text, keeping both ends. Like the runtime's `truncate_middle(text, max, None)` (it is that
/// function), so a command's output reads the same as a tool result's.
pub fn truncate_middle(text: &str, max: usize) -> String {
    drakon_runtime::agent::truncate_middle(text, max, None)
}

/// A path relative to a root, with forward slashes, or the path itself when it is not under it.
pub fn relative(path: &Path, root: &Path) -> String {
    if let Ok(rest) = path.strip_prefix(root) {
        let mut out = PathBuf::new();
        for c in rest.components() {
            if let Component::Normal(part) = c {
                out.push(part);
            }
        }
        if out.as_os_str().is_empty() {
            return ".".to_string();
        }
        return out.to_string_lossy().replace('\\', "/");
    }
    path.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::ImageFormat;
    use std::time::Duration;

    fn git(cwd: &Path, args: &[&str]) {
        let out = Command::new("git").args(args).current_dir(cwd).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        std::fs::create_dir_all(dir.path().join("src/deep")).unwrap();
        std::fs::write(dir.path().join("src/main.py"), "x").unwrap();
        std::fs::write(dir.path().join("src/deep/lib.rs"), "x").unwrap();
        std::fs::write(dir.path().join("README.md"), "x").unwrap();
        std::fs::write(dir.path().join("ignored.log"), "x").unwrap();
        std::fs::write(dir.path().join(".gitignore"), "*.log\n").unwrap();
        dir
    }

    #[test]
    fn file_index_uses_git_and_respects_ignores() {
        let dir = repo();
        let mut index = FileIndex::new(dir.path());
        let files = index.list();
        assert!(files.contains(&"src/main.py".to_string()));
        assert!(!files.contains(&"ignored.log".to_string()));
        assert!(index.dirs().contains(&"src/deep/".to_string()));
        // A prefix of a path ranks first; among those, the shortest path (the folder "src/deep/" comes before
        // the file inside it).
        assert_eq!(index.matches("src/de", 5).first().unwrap(), "src/deep/");
        assert!(index.matches("src/de", 5).contains(&"src/deep/lib.rs".to_string()));
        // A file name that starts with the query ranks after a whole path that does.
        assert_eq!(index.matches("lib", 5).first().unwrap(), "src/deep/lib.rs");
        // The letters in order still match (s, m of "src/main.py").
        assert!(index.matches("smy", 10).iter().any(|p| p == "src/main.py"));
        // An unsatisfiable order matches nothing.
        assert!(index.matches("zzz", 10).is_empty());
        assert!(index.matches("zzzz", 5).is_empty());
    }

    #[test]
    fn file_index_falls_back_to_a_walk_and_skips_generated_folders() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("node_modules/pkg")).unwrap();
        std::fs::create_dir_all(dir.path().join(".hidden")).unwrap();
        std::fs::create_dir_all(dir.path().join("keep")).unwrap();
        std::fs::write(dir.path().join("node_modules/pkg/index.js"), "x").unwrap();
        std::fs::write(dir.path().join(".hidden/secret"), "x").unwrap();
        std::fs::write(dir.path().join("keep/a.pyc"), "x").unwrap();
        std::fs::write(dir.path().join("keep/a.py"), "x").unwrap();
        let mut index = FileIndex::new(dir.path());
        let files = index.list();
        assert_eq!(files, vec!["keep/a.py".to_string()]);
    }

    #[test]
    fn file_index_keeps_the_best_matches_across_files_and_folders() {
        let mut index = FileIndex::new(".");
        index.files = ["a/zzab", "abz", "aba", "b/ab", "x/Æb", "ax/b", "cab/x"]
            .map(String::from)
            .to_vec();
        index.dirs = vec!["ab/".into()];
        index.loaded = Some(Instant::now());
        let expected = ["ab/", "aba", "abz", "b/ab", "a/zzab", "cab/x", "ax/b"];
        for n in 0..=expected.len() + 1 {
            assert_eq!(index.matches("AB", n), &expected[..n.min(expected.len())]);
        }
        assert_eq!(index.matches("æB", 1), ["x/Æb"]);
        assert_eq!(index.matches("", 2), ["ab/", "aba"]);
    }

    #[test]
    fn file_index_ttl_reuses_a_scan() {
        let dir = repo();
        let mut index = FileIndex::new(dir.path());
        index.list();
        std::fs::write(dir.path().join("new.txt"), "x").unwrap();
        assert!(
            !index.list().contains(&"new.txt".to_string()),
            "scanned again only after the TTL"
        );
        index.loaded = Some(Instant::now() - Duration::from_secs(16));
        assert!(index.list().contains(&"new.txt".to_string()));
    }

    #[test]
    fn project_history_puts_this_folder_first() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history");
        let mut old = ProjectHistory::new(&path, Path::new("/elsewhere"));
        old.store_string("old one").unwrap();
        old.store_string("old two").unwrap();
        let mut here = ProjectHistory::new(&path, Path::new("/here"));
        here.store_string("new one").unwrap();
        let loaded = here.load_history_strings();
        assert_eq!(loaded, vec!["new one", "old two", "old one"]);
    }

    #[test]
    fn project_history_concurrent_multiline_writes_do_not_interleave() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history");
        let mut handles = Vec::new();
        for t in 0..4 {
            let p = path.clone();
            handles.push(std::thread::spawn(move || {
                let mut hist = ProjectHistory::new(&p, Path::new("/here"));
                for i in 0..15 {
                    let msg = format!("t{t}-i{i}-line1\nt{t}-i{i}-line2\nt{t}-i{i}-line3");
                    hist.store_string(&msg).unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let hist = ProjectHistory::new(&path, Path::new("/here"));
        let loaded = hist.load_history_strings();
        assert_eq!(loaded.len(), 60);
        for item in &loaded {
            let lines: Vec<&str> = item.split('\n').collect();
            assert_eq!(lines.len(), 3, "corrupted multiline entry: {item:?}");
            let prefix = lines[0].strip_suffix("-line1").unwrap();
            assert_eq!(lines[1], format!("{prefix}-line2"));
            assert_eq!(lines[2], format!("{prefix}-line3"));
        }
    }

    #[test]
    fn image_paths_are_found_in_a_message() {
        let dir = tempfile::tempdir().unwrap();
        let png = dir.path().join("shot.png");
        let mut buf = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image::RgbaImage::new(2, 2))
            .write_to(&mut buf, ImageFormat::Png)
            .unwrap();
        std::fs::write(&png, buf.into_inner()).unwrap();
        assert_eq!(image_path("shot.png", dir.path()), Some(png.clone()));
        assert_eq!(image_path("\"shot.png\"", dir.path()), Some(png.clone()));
        assert_eq!(image_path("not an image", dir.path()), None);
        let (images, problems) = find_images("look at shot.png and nope.png", dir.path(), 4_000_000, 8);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].0, png);
        assert!(problems.is_empty());
        let (none, limited) = find_images("shot.png", dir.path(), 4_000_000, 0);
        assert!(none.is_empty());
        assert_eq!(limited, vec!["Only 8 images can be attached per message.".to_string()]);
    }

    #[test]
    fn truncate_middle_keeps_both_ends() {
        assert_eq!(truncate_middle("abcdef", 10), "abcdef");
        // As the runtime's: head and tail of the limit, with the note between them.
        let cut = truncate_middle("0123456789", 5);
        assert!(cut.starts_with("01") && cut.ends_with("789"));
        assert!(cut.contains("5 chars truncated"));
    }

    #[test]
    fn sha256_matches_known_digest() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn relative_paths_use_forward_slashes() {
        let root = Path::new("/a/b");
        assert_eq!(relative(Path::new("/a/b/c/d.txt"), root), "c/d.txt");
        assert_eq!(relative(Path::new("/a/b"), root), ".");
        assert_eq!(relative(Path::new("/x/y"), root), "/x/y");
    }

    #[test]
    fn an_image_extension_is_only_evidence_at_the_end_of_the_name() {
        assert!(has_image_extension("a.png"));
        assert!(has_image_extension("A.JPEG"));
        assert!(!has_image_extension("a.png.txt"));
        assert!(!has_image_extension("png"));
        // The regex is anchored: a path with the extension in a folder name is not an image.
        assert!(!has_image_extension("shots.png/notes"));
    }

    #[test]
    fn a_long_command_output_is_cut_in_the_middle_as_a_tool_result_is() {
        let cut = truncate_middle("0123456789", 5);
        assert_eq!(cut, "01\n…[5 chars truncated]…\n789");
        assert_eq!(truncate_middle("short", 50), "short");
    }

    #[test]
    fn existing_swaps_macos_screenshot_space_both_directions() {
        let dir = tempfile::tempdir().unwrap();
        let nnbsp_name = "Screenshot 2026-11-03 at 11.27.37\u{202f}AM.png";
        let nnbsp_path = dir.path().join(nnbsp_name);
        std::fs::write(&nnbsp_path, b"png").unwrap();
        // Plain space finds narrow no-break space file
        assert_eq!(
            existing("Screenshot 2026-11-03 at 11.27.37 AM.png", dir.path()),
            Some(nnbsp_path)
        );

        let plain_name = "Screenshot 2026-11-03 at 11.27.37 PM.jpg";
        let plain_path = dir.path().join(plain_name);
        std::fs::write(&plain_path, b"jpg").unwrap();
        // Narrow no-break space finds plain space file
        assert_eq!(
            existing("Screenshot 2026-11-03 at 11.27.37\u{202f}PM.jpg", dir.path()),
            Some(plain_path)
        );
    }

    #[test]
    fn project_history_without_trailing_newline_preserves_last_char() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history");
        // Manually write an entry missing a trailing newline
        std::fs::write(&path, "# 2026-01-01 00:00:00 · /here\n+hello").unwrap();
        let hist = ProjectHistory::new(&path, Path::new("/here"));
        assert_eq!(hist.load_history_strings(), vec!["hello"]);
    }
}
