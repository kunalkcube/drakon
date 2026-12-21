//! Per-turn snapshots of the working directory, for undo.
//!
//! Every folder worked in has one private git repository under `~/.drakon/snapshots/`, shared by all its sessions:
//! its work tree is the folder, and before every turn the current files are committed there; undo compares that
//! checkpoint with the files now and restores what the turn changed. A session only keeps the list of its own
//! checkpoints (`snapshots.json`), so a second session in a folder adds what changed, not another copy of everything.
//! In a git repository the private one borrows the project's object store (`objects/info/alternates`): files the
//! project has committed are already there and are not stored again. Nothing is ever written to the project's own
//! repository, index or branches. Files the project's `.gitignore` excludes are not snapshotted (and so not restored).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::home::{drakon_home, epoch_secs, read_json};
use crate::process::{self, strip_git_env};
use crate::safepath;
use crate::CoreError;

/// How long one git command may take.
pub const TIMEOUT_S: u64 = 30;
/// Left out of snapshots: a file larger than this (data, media, archives: rarely what a turn edits, and copying them
/// into every session cost seconds before the first model call and hundreds of megabytes per session), and what can
/// be made again. A file once left out stays out for the session, so undo never mistakes it for a new file.
pub const MAX_FILE_BYTES: u64 = 1024 * 1024;
pub const ALWAYS_LEFT_OUT: [&str; 9] = [
    "node_modules/",
    ".venv/",
    "venv/",
    "__pycache__/",
    "*.pyc",
    ".mypy_cache/",
    ".pytest_cache/",
    ".ruff_cache/",
    ".tox/",
];
/// The extra entry the Python list has: a macOS folder marker.
pub const ALSO_LEFT_OUT: &str = ".DS_Store";
/// The project's own `.git/config` is read by `rev-parse` here, and `core.fsmonitor` there would run a command it
/// names. `core.quotePath=false` keeps paths as they are: 说明.md, not "\\350…".
pub const GIT: [&str; 5] = ["git", "-c", "core.fsmonitor=false", "-c", "core.quotePath=false"];
const IDENTITY: [&str; 6] = [
    "-c",
    "user.name=drakon",
    "-c",
    "user.email=drakon@localhost",
    "-c",
    "commit.gpgsign=false",
];

/// The error of a snapshot that could not be taken (git said no, or a file could not be read).
#[derive(Debug)]
pub enum SnapshotError {
    /// git failed, with the message it gave.
    Failed(String),
    /// A command ran past the deadline.
    Timeout(String),
    /// Someone changed the same lines a turn changed; nothing was restored.
    Conflict(Vec<String>),
}

impl std::fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failed(m) | Self::Timeout(m) => f.write_str(m),
            Self::Conflict(paths) => {
                let shown: Vec<&str> = paths.iter().take(10).map(String::as_str).collect();
                let more = if paths.len() > 10 {
                    format!(" and {} more", paths.len() - 10)
                } else {
                    String::new()
                };
                write!(
                    f,
                    "{}{more} changed after the agent edited {}, in the same places. Nothing was restored, so those \
                     changes are kept.",
                    shown.join(", "),
                    if paths.len() > 1 { "them" } else { "it" },
                )
            }
        }
    }
}

impl std::error::Error for SnapshotError {}

impl From<SnapshotError> for CoreError {
    fn from(value: SnapshotError) -> Self {
        match value {
            SnapshotError::Conflict(paths) => CoreError::SnapshotConflict { paths },
            SnapshotError::Timeout(m) => CoreError::SnapshotTimeout(m),
            SnapshotError::Failed(m) => CoreError::Snapshot(m),
        }
    }
}

/// Serialize the snapshot repositories' git use across this process's threads (across processes the file lock does).
fn repo_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// The folder's snapshot repository, shared by every session that works in it.
pub fn store_for(workdir: &Path) -> PathBuf {
    let resolved = workdir.canonicalize().unwrap_or_else(|_| workdir.to_path_buf());
    let key = hex::encode(Sha256::digest(resolved.to_string_lossy().as_bytes()))[..16].to_string();
    let name = resolved
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    drakon_home()
        .join("snapshots")
        .join(format!("{}-{key}", if name.is_empty() { "root" } else { &name }))
}

/// Whether names in `folder` ignore case, as on a Windows drive in WSL. An entry with a letter in its name tells
/// (the same file under the name with its case swapped); the folder's own name speaks for its parent, as a fallback.
#[cfg(unix)]
pub fn ignores_case(folder: &Path) -> bool {
    let mut entries: Vec<PathBuf> = fs::read_dir(folder)
        .map(|read| read.flatten().take(200).map(|e| e.path()).collect())
        .unwrap_or_default();
    entries.push(folder.to_path_buf());
    use std::os::unix::fs::MetadataExt;
    for path in entries {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let swapped: String = name
            .chars()
            .map(|c| {
                if c.is_lowercase() {
                    c.to_ascii_uppercase()
                } else {
                    c.to_ascii_lowercase()
                }
            })
            .collect();
        if swapped == name {
            continue;
        }
        let Ok(own) = fs::symlink_metadata(&path) else { continue };
        let other = path.with_file_name(&swapped);
        let Ok(other_meta) = fs::symlink_metadata(&other) else {
            return false;
        };
        return (own.dev(), own.ino()) == (other_meta.dev(), other_meta.ino());
    }
    false
}

#[cfg(not(unix))]
pub fn ignores_case(_folder: &Path) -> bool {
    cfg!(windows)
}

/// One recorded checkpoint.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Entry {
    pub commit: String,
    pub label: String,
    pub time: f64,
    pub owner: String,
    pub end: Option<String>,
    pub end_time: Option<f64>,
}

impl Entry {
    fn from_value(v: &Value) -> Self {
        let text = |key: &str| v.get(key).and_then(Value::as_str).map(str::to_string);
        Self {
            commit: text("commit").unwrap_or_default(),
            label: text("label").unwrap_or_default(),
            time: v.get("time").and_then(Value::as_f64).unwrap_or(0.0),
            owner: text("owner").unwrap_or_default(),
            end: text("end"),
            end_time: v.get("end_time").and_then(Value::as_f64),
        }
    }

    fn to_value(&self) -> Value {
        let mut out = Map::new();
        out.insert("commit".into(), Value::from(self.commit.clone()));
        out.insert("label".into(), Value::from(self.label.clone()));
        out.insert("time".into(), Value::from(self.time));
        out.insert("owner".into(), Value::from(self.owner.clone()));
        if let Some(end) = &self.end {
            out.insert("end".into(), Value::from(end.clone()));
        }
        if let Some(end_time) = self.end_time {
            out.insert("end_time".into(), Value::from(end_time));
        }
        Value::Object(out)
    }
}

/// What a planned restore does to one file.
#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    pub path: String,
    /// "restore" (no one else touched it), "kept" (taken back around someone else's change) or "conflict".
    pub how: String,
    /// The file's version to put back: a (mode, object) in a commit, merged bytes, or None (no file).
    pub result: Version,
    /// The commit the version comes from (for a conflict, the file before the first turn).
    pub source: String,
}

/// A file's version: in a commit, as merged bytes, or absent.
#[derive(Debug, Clone, PartialEq)]
pub enum Version {
    InCommit { mode: String, object: String },
    Bytes(Vec<u8>),
    Absent,
}

impl Version {
    fn from_tree(entry: Option<&(String, String)>) -> Self {
        match entry {
            Some((mode, object)) => Self::InCommit {
                mode: mode.clone(),
                object: object.clone(),
            },
            None => Self::Absent,
        }
    }
}

/// A file's change between a checkpoint and the files now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub status: String,
    pub path: String,
}

/// One file of a diff.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct DiffFile {
    pub path: String,
    pub status: String,
    pub binary: bool,
    pub added: u64,
    pub deleted: u64,
}

/// A checkpoint and the files that changed since it.
#[derive(Debug, Clone, PartialEq)]
pub struct Undo {
    pub entry: Entry,
    pub changes: Vec<Change>,
}

/// A session's snapshots of a folder.
pub struct Snapshots {
    pub git_dir: PathBuf,
    pub index: PathBuf,
    pub workdir: PathBuf,
    /// Why undo is off, when it is.
    pub disabled: Option<String>,
    permanent_disabled: bool,
    consecutive_timeouts: u32,
    /// (commit of the files before, paths) after a forced restore, for `restore_paths`.
    pub overwritten: Option<(String, Vec<String>)>,
    ignore_case: OnceLock<bool>,
}

impl Snapshots {
    /// The snapshots of `workdir` for the session in `session_dir`.
    pub fn new(session_dir: &Path, workdir: &Path) -> Self {
        let own = session_dir.join("snapshots.git");
        // A session from before the shared store keeps its own.
        let git_dir = if own.join("HEAD").exists() {
            own
        } else {
            store_for(workdir)
        };
        let resolved = workdir.canonicalize().unwrap_or_else(|_| workdir.to_path_buf());
        let home = dirs::home_dir().map(|h| h.canonicalize().unwrap_or(h));
        let mut out = Self {
            git_dir,
            index: session_dir.join("snapshots.json"),
            workdir: resolved.clone(),
            disabled: None,
            permanent_disabled: false,
            consecutive_timeouts: 0,
            overwritten: None,
            ignore_case: OnceLock::new(),
        };
        if Some(&resolved) == home.as_ref() || resolved == Path::new("/") {
            out.disabled = Some(format!("undo is off when working directly in {}", workdir.display()));
            out.permanent_disabled = true;
        }
        out
    }

    /// Remove a stale lock left by a git that was killed.
    fn clear_stale_index_lock(&self) {
        let _ = fs::remove_file(self.git_dir.join("index.lock"));
    }

    /// Run `f` inside the repository's lock: the thread lock, then the cross-process file lock (as the terminal and
    /// the browser may work in the same folder at once). The functions taking the lock call the `*_unlocked` ones
    /// inside it, so a lock is never taken twice by one call.
    fn with_lock<T>(
        &self,
        f: impl FnOnce() -> std::result::Result<T, SnapshotError>,
    ) -> std::result::Result<T, SnapshotError> {
        Self::locked(&self.git_dir, f)
    }

    /// `with_lock` on a given repository folder, so a closure may still borrow the `Snapshots` mutably.
    fn locked<T>(
        git_dir: &Path,
        f: impl FnOnce() -> std::result::Result<T, SnapshotError>,
    ) -> std::result::Result<T, SnapshotError> {
        let guard: MutexGuard<()> = repo_lock().lock().unwrap_or_else(|e| e.into_inner());
        crate::home::private_dir(git_dir).map_err(|e| SnapshotError::Failed(e.to_string()))?;
        let lock_path = git_dir.join("drakon.lock");
        let file_lock = crate::home::FileLock::exclusive(&lock_path)
            .map_err(|e| SnapshotError::Failed(format!("could not lock snapshot store: {e}")))?;
        let _ = fs::remove_file(git_dir.join("index.lock"));
        let out = f();
        drop(file_lock);
        drop(guard);
        out
    }

    /// Run git in the snapshot repository, with the work tree the folder and nothing inherited from the shell.
    pub fn git(&self, args: &[&str]) -> std::result::Result<String, SnapshotError> {
        self.git_checked(args, true)
    }

    fn git_checked(&self, args: &[&str], check: bool) -> std::result::Result<String, SnapshotError> {
        let case: Vec<&str> = if self.ignore_case() {
            vec!["-c", "core.ignorecase=true"]
        } else {
            vec![]
        };
        let git_dir = format!("--git-dir={}", self.git_dir.display());
        let work_tree = format!("--work-tree={}", self.workdir.display());
        let mut all: Vec<&str> = GIT.to_vec();
        all.extend(case);
        all.push(&git_dir);
        all.push(&work_tree);
        all.extend(IDENTITY);
        all.extend(args);
        let mut command = Command::new(all[0]);
        command.args(&all[1..]).current_dir(&self.workdir);
        strip_git_env(&mut command);
        match process::run(command, Duration::from_secs(TIMEOUT_S)) {
            Ok(ran) => {
                if check && !ran.success() {
                    let text = if ran.stderr.is_empty() { ran.out() } else { ran.err() };
                    let trimmed = text.trim();
                    let cut: String = trimmed.chars().take(500).collect();
                    return Err(SnapshotError::Failed(cut));
                }
                Ok(ran.out())
            }
            Err(process::RunError::NotFound) => Err(SnapshotError::Failed("git is not installed".into())),
            Err(process::RunError::Timeout(_)) => {
                self.clear_stale_index_lock();
                Err(SnapshotError::Timeout(format!(
                    "snapshot took longer than {TIMEOUT_S}s (too many files?)"
                )))
            }
            Err(process::RunError::Io(e)) => Err(SnapshotError::Failed(e.to_string())),
        }
    }

    fn ignore_case(&self) -> bool {
        *self.ignore_case.get_or_init(|| ignores_case(&self.workdir))
    }

    /// This session's checkpoints.
    pub fn entries(&self) -> Vec<Entry> {
        match read_json(&self.index) {
            Some(Value::Array(items)) => items.iter().map(Entry::from_value).collect(),
            _ => Vec::new(),
        }
    }

    fn save(&self, entries: &[Entry]) -> std::io::Result<()> {
        let value = Value::Array(entries.iter().map(Entry::to_value).collect());
        crate::home::atomic_write_json(&self.index, &value)
    }

    /// Commit the files as they are, returning the commit.
    #[cfg(test)]
    fn commit(&self, message: &str) -> std::result::Result<String, SnapshotError> {
        self.with_lock(|| self.commit_unlocked(message))
    }

    /// `commit`, for a caller already holding the lock.
    fn commit_unlocked(&self, message: &str) -> std::result::Result<String, SnapshotError> {
        {
            if !self.git_dir.join("HEAD").exists() {
                self.git(&["init", "-q"])?;
                fs::create_dir_all(self.git_dir.join("info")).ok();
                let mut exclude = fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(self.git_dir.join("info").join("exclude"))
                    .map_err(|e| SnapshotError::Failed(e.to_string()))?;
                let mut lines: Vec<&str> = ALWAYS_LEFT_OUT.to_vec();
                lines.push(ALSO_LEFT_OUT);
                let _ = writeln!(exclude, "{}", lines.join("\n"));
                let _ = fs::write(self.git_dir.join("workdir"), format!("{}\n", self.workdir.display()));
                self.borrow_objects();
            }
            // A nested repository with no commit yet cannot be a gitlink, and `add -A` fails on it (which turned undo
            // off). It is skipped only until it has a commit, so the restore check still sees it then.
            let unborn: Vec<String> = self
                .leave_out_large()?
                .into_iter()
                .filter(|p| !self.has_commit(p))
                .collect();
            let excludes: Vec<String> = unborn
                .iter()
                .map(|p| format!(":(exclude,literal){}", p.trim_end_matches('/')))
                .collect();
            let mut add: Vec<&str> = vec!["add", "-A", "--", "."];
            add.extend(excludes.iter().map(String::as_str));
            self.git(&add)?;
            self.git(&["commit", "-q", "--allow-empty", "--no-verify", "-m", message])?;
            Ok(self.git(&["rev-parse", "HEAD"])?.trim().to_string())
        }
    }

    /// In a git repository: read the project's objects instead of storing a copy (never written to).
    fn borrow_objects(&self) {
        let mut command = Command::new(GIT[0]);
        command
            .args(&GIT[1..])
            .args(["rev-parse", "--git-common-dir"])
            .current_dir(&self.workdir);
        strip_git_env(&mut command);
        let Ok(ran) = process::run(command, Duration::from_secs(TIMEOUT_S)) else {
            return;
        };
        let common = if ran.success() {
            ran.out().trim().to_string()
        } else {
            String::new()
        };
        if common.is_empty() {
            return;
        }
        let objects = self.workdir.join(&common).join("objects");
        let objects = objects.canonicalize().unwrap_or(objects);
        let own = self.git_dir.join("objects");
        let own = own.canonicalize().unwrap_or(own);
        if objects.is_dir() && objects != own {
            let _ = fs::create_dir_all(self.git_dir.join("objects").join("info"));
            let _ = fs::write(
                self.git_dir.join("objects").join("info").join("alternates"),
                format!("{}\n", objects.display()),
            );
        }
    }

    fn has_commit(&self, path: &str) -> bool {
        let mut command = Command::new(GIT[0]);
        command
            .args(&GIT[1..])
            .args(["rev-parse", "--verify", "-q", "HEAD"])
            .current_dir(self.workdir.join(path));
        strip_git_env(&mut command);
        process::run(command, Duration::from_secs(TIMEOUT_S))
            .map(|r| r.success())
            .unwrap_or(false)
    }

    /// Files not in the snapshots yet that are larger than `MAX_FILE_BYTES`: excluded for good (see above). Returns
    /// the nested git repositories not in the snapshots yet (listed as "name/").
    fn leave_out_large(&self) -> std::result::Result<Vec<String>, SnapshotError> {
        let mut big = Vec::new();
        let mut nested = Vec::new();
        let out = self.git(&["ls-files", "--others", "--exclude-standard", "-z"])?;
        for path in out.split('\0') {
            if path.is_empty() {
                continue;
            }
            if path.ends_with('/') {
                nested.push(path.to_string());
                continue;
            }
            match fs::symlink_metadata(self.workdir.join(path)) {
                Ok(meta) if !meta.file_type().is_symlink() && meta.len() > MAX_FILE_BYTES => {
                    big.push(path.to_string());
                }
                _ => {}
            }
        }
        if !big.is_empty() {
            let mut exclude = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.git_dir.join("info").join("exclude"))
                .map_err(|e| SnapshotError::Failed(e.to_string()))?;
            for path in &big {
                let _ = writeln!(exclude, "/{}", literal(path));
            }
        }
        Ok(nested)
    }

    /// Record the files as they are before a turn. Returns the commit, or `None` when undo is unavailable.
    pub fn checkpoint(&mut self, label: &str) -> Option<String> {
        if self.permanent_disabled {
            return None;
        }
        let cut: String = label.chars().take(200).collect();
        let git_dir = self.git_dir.clone();
        let commit = match Self::locked(&git_dir, || {
            let commit = self.commit_unlocked(&format!("before: {cut}"))?;
            let mut entries = self.entries();
            let owner = self
                .index
                .parent()
                .and_then(Path::file_name)
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            entries.push(Entry {
                commit: commit.clone(),
                label: cut.clone(),
                time: epoch_secs(),
                owner,
                end: None,
                end_time: None,
            });
            self.save(&entries).map_err(|e| SnapshotError::Failed(e.to_string()))?;
            Ok(commit)
        }) {
            Ok(commit) => commit,
            Err(SnapshotError::Timeout(message)) => {
                self.consecutive_timeouts += 1;
                if self.consecutive_timeouts >= 2 {
                    self.permanent_disabled = true;
                    self.disabled = Some(format!("undo is off for this session: {message}"));
                } else {
                    self.disabled = Some(format!("undo is off until the next checkpoint succeeds: {message}"));
                }
                return None;
            }
            Err(err) => {
                self.consecutive_timeouts = 0;
                self.disabled = Some(format!("undo is off until the next checkpoint succeeds: {err}"));
                return None;
            }
        };
        self.consecutive_timeouts = 0;
        self.disabled = None;
        Some(commit)
    }

    /// Record the end of a turn, so undo cannot claim later edits as that turn's work.
    pub fn finish(&self, commit: &str, end: &str) -> std::result::Result<(), SnapshotError> {
        self.with_lock(|| {
            let mut entries = self.entries();
            for entry in &mut entries {
                if entry.commit == commit {
                    entry.end = Some(end.to_string());
                    entry.end_time = Some(epoch_secs());
                }
            }
            self.save(&entries).map_err(|e| SnapshotError::Failed(e.to_string()))?;
            Ok(())
        })
    }

    fn pairs(out: &str) -> Vec<(String, String)> {
        let parts: Vec<&str> = out.split('\0').filter(|p| !p.is_empty()).collect();
        parts
            .chunks_exact(2)
            .map(|pair| (pair[0].to_string(), pair[1].to_string()))
            .collect()
    }

    fn tree(
        &self,
        commit: &str,
        paths: &[String],
    ) -> std::result::Result<BTreeMap<String, (String, String)>, SnapshotError> {
        let wanted: BTreeSet<&String> = paths.iter().collect();
        let mut found = BTreeMap::new();
        for chunk in paths.chunks(200) {
            let mut args: Vec<&str> = vec!["ls-tree", "-r", "-z", "--full-tree", commit, "--"];
            args.extend(chunk.iter().map(String::as_str));
            let out = self.git(&args)?;
            for row in out.split('\0').filter(|r| !r.is_empty()) {
                let (meta, path) = row.split_once('\t').unwrap_or((row, ""));
                if !wanted.contains(&path.to_string()) {
                    continue;
                }
                let mut parts = meta.split(' ');
                let (mode, _, object) = (parts.next().unwrap_or(""), parts.next(), parts.next().unwrap_or(""));
                found.insert(path.to_string(), (mode.to_string(), object.to_string()));
            }
        }
        Ok(found)
    }

    fn blob(&self, object: &str) -> std::result::Result<Vec<u8>, SnapshotError> {
        let git_dir = format!("--git-dir={}", self.git_dir.display());
        let mut command = Command::new(GIT[0]);
        command.args(&GIT[1..]).arg(git_dir).args(["cat-file", "blob", object]);
        strip_git_env(&mut command);
        match process::run(command, Duration::from_secs(TIMEOUT_S)) {
            Ok(ran) if ran.success() => Ok(ran.stdout),
            Ok(ran) => Err(SnapshotError::Failed(
                String::from_utf8_lossy(&ran.stderr).trim().chars().take(500).collect(),
            )),
            Err(err) => Err(SnapshotError::Failed(err.to_string())),
        }
    }

    /// A version's bytes when lines can be merged: not absent, binary, a link or a nested repository.
    fn text(&self, version: &Version) -> std::result::Result<Option<Vec<u8>>, SnapshotError> {
        let data = match version {
            Version::Bytes(bytes) => Some(bytes.clone()),
            Version::InCommit { mode, object } => {
                if mode == "100644" || mode == "100755" {
                    Some(self.blob(object)?)
                } else {
                    None
                }
            }
            Version::Absent => None,
        };
        Ok(data.filter(|d| !d.contains(&0)))
    }

    /// `ours` with the change from `base` to `theirs` applied, or `None` when they overlap.
    fn merge(
        &self,
        ours: &Version,
        base: &Version,
        theirs: &Version,
    ) -> std::result::Result<Option<Vec<u8>>, SnapshotError> {
        let (Some(ours), Some(base), Some(theirs)) = (self.text(ours)?, self.text(base)?, self.text(theirs)?) else {
            return Ok(None);
        };
        let dir = ScratchDir::new().map_err(|e| SnapshotError::Failed(e.to_string()))?;
        self.merge_files(dir.path(), ours, base, theirs)
    }

    /// The `git merge-file` half of `merge`, in a scratch directory.
    fn merge_files(
        &self,
        dir: &Path,
        ours: Vec<u8>,
        base: Vec<u8>,
        theirs: Vec<u8>,
    ) -> std::result::Result<Option<Vec<u8>>, SnapshotError> {
        let names = ["current", "turn-end", "turn-start"];
        let mut paths = Vec::new();
        for (name, data) in names.iter().zip([ours, base, theirs]) {
            let path = dir.join(name);
            fs::write(&path, data).map_err(|e| SnapshotError::Failed(e.to_string()))?;
            paths.push(path.to_string_lossy().into_owned());
        }
        let mut command = Command::new(GIT[0]);
        command.args(&GIT[1..]).arg("merge-file").arg("-p").args(&paths);
        strip_git_env(&mut command);
        match process::run(command, Duration::from_secs(TIMEOUT_S)) {
            Ok(ran) if ran.success() => Ok(Some(ran.stdout)),
            Ok(_) => Ok(None),
            Err(_) => Ok(None),
        }
    }

    /// What going back before `entries` (oldest first) does to each file they changed, as (path, how, result,
    /// source). The turns' own edits are taken back newest first, as `git revert` would, so what changed between and
    /// after them stays. Returns the commit of the files now and the steps, or `None` for older checkpoints without an
    /// end boundary.
    pub fn plan(&self, entries: &[Entry]) -> std::result::Result<Option<(String, Vec<Step>)>, SnapshotError> {
        self.with_lock(|| self.plan_unlocked(entries))
    }

    /// `plan`, for a caller already holding the lock.
    fn plan_unlocked(&self, entries: &[Entry]) -> std::result::Result<Option<(String, Vec<Step>)>, SnapshotError> {
        if entries.is_empty() || !entries.iter().all(|e| e.end.is_some()) {
            return Ok(None);
        }
        let first = &entries[0];
        let last = &entries[entries.len() - 1];
        let commits: BTreeSet<&str> = entries.iter().map(|e| e.commit.as_str()).collect();
        let end_time = |e: &Entry| e.end_time.unwrap_or(f64::INFINITY);
        // Checkpoints can overlap across processes. A whole-folder snapshot cannot establish authorship then.
        if let Some(root) = self
            .index
            .parent()
            .and_then(Path::parent)
            .filter(|p| !p.as_os_str().is_empty())
        {
            if let Ok(paths) = fs::read_dir(root) {
                for entry in paths.flatten() {
                    let index = entry.path().join("snapshots.json");
                    if index == self.index {
                        continue;
                    }
                    let Some(cfg) = read_json(&entry.path().join("config.json")) else {
                        continue;
                    };
                    let other_dir = cfg
                        .get("workdir")
                        .and_then(Value::as_str)
                        .map(|w| PathBuf::from(w).canonicalize().unwrap_or_else(|_| PathBuf::from(w)));
                    if other_dir.as_deref() != Some(self.workdir.as_path()) {
                        continue;
                    }
                    let Some(Value::Array(others)) = read_json(&index) else {
                        continue;
                    };
                    let dir_name = entry.file_name().to_string_lossy().into_owned();
                    for other in others {
                        let other = Entry::from_value(&other);
                        if other.owner != dir_name || commits.contains(other.commit.as_str()) {
                            continue;
                        }
                        if other.time < last.end_time.unwrap_or(f64::INFINITY) && end_time(&other) > first.time {
                            return Err(SnapshotError::Failed(
                                "Another session overlapped this turn in the same folder. Authorship is ambiguous; \
                             review the diff and restore individual changes in Git, or use separate worktrees for \
                             parallel work."
                                    .into(),
                            ));
                        }
                    }
                }
            }
        }
        let now = self.commit_unlocked("before safe restore")?;
        let mut owned: BTreeSet<String> = BTreeSet::new();
        for entry in entries {
            let end = entry.end.clone().unwrap_or_default();
            let diff = self.git(&["diff", "--name-status", "--no-renames", "-z", &entry.commit, &end])?;
            for (_, path) in Self::pairs(&diff) {
                owned.insert(path);
            }
        }
        let owned: Vec<String> = owned.into_iter().collect();
        let mut commits_to_read: BTreeSet<String> = BTreeSet::from([now.clone()]);
        for entry in entries {
            commits_to_read.insert(entry.commit.clone());
            if let Some(end) = &entry.end {
                commits_to_read.insert(end.clone());
            }
        }
        let mut trees: BTreeMap<String, BTreeMap<String, (String, String)>> = BTreeMap::new();
        for commit in commits_to_read {
            trees.insert(commit.clone(), self.tree(&commit, &owned)?);
        }
        let mut out = Vec::new();
        for path in &owned {
            let mut result = Version::from_tree(trees[&now].get(path));
            let mut how = "restore".to_string();
            let mut source = now.clone();
            for entry in entries.iter().rev() {
                let end = entry.end.clone().unwrap_or_default();
                let before = Version::from_tree(trees[&entry.commit].get(path));
                let after = Version::from_tree(trees[&end].get(path));
                if before == after {
                    continue;
                }
                if result == after {
                    result = before;
                    source = entry.commit.clone();
                    continue;
                }
                match self.merge(&result, &after, &before)? {
                    None => {
                        how = "conflict".to_string();
                        source = first.commit.clone();
                        result = Version::from_tree(trees[&source].get(path));
                        break;
                    }
                    Some(merged) => {
                        result = Version::Bytes(merged);
                        how = "kept".to_string();
                    }
                }
            }
            let now_version = Version::from_tree(trees[&now].get(path));
            let unchanged = result == now_version
                || match (&result, self.text(&now_version)?) {
                    (Version::Bytes(bytes), Some(text)) => *bytes == text,
                    _ => false,
                };
            if !unchanged {
                out.push(Step {
                    path: path.clone(),
                    how,
                    result,
                    source,
                });
            }
        }
        Ok(Some((now, out)))
    }

    /// The status a change has: A (the file is there now, and goes), D (it is not, and comes back), M.
    fn status(now: &Version, result: &Version) -> &'static str {
        match (now, result) {
            (Version::Absent, _) => "D",
            (_, Version::Absent) => "A",
            _ => "M",
        }
    }

    /// (status, path) for every file that differs between `commit` and the files now.
    pub fn changes_since(&self, commit: &str) -> std::result::Result<Vec<Change>, SnapshotError> {
        self.with_lock(|| self.changes_since_unlocked(commit))
    }

    fn changes_since_unlocked(&self, commit: &str) -> std::result::Result<Vec<Change>, SnapshotError> {
        let now = self.commit_unlocked("now")?;
        let out = self.git(&["diff", "--name-status", "--no-renames", "-z", commit, &now])?;
        Ok(Self::pairs(&out)
            .into_iter()
            .map(|(status, path)| Change { status, path })
            .collect())
    }

    /// What changed between `commit` and `to` (the files now when `None`): each file with its status and line counts,
    /// and the unified diff (cut at `max_chars`). `path` narrows it to a file or a folder.
    pub fn diff(
        &self,
        commit: &str,
        to: Option<&str>,
        max_chars: usize,
        path: &str,
        paths: Option<&[String]>,
    ) -> std::result::Result<Value, SnapshotError> {
        self.with_lock(|| self.diff_unlocked(commit, to, max_chars, path, paths))
    }

    /// `diff`, for a caller already holding the lock.
    fn diff_unlocked(
        &self,
        commit: &str,
        to: Option<&str>,
        max_chars: usize,
        path: &str,
        paths: Option<&[String]>,
    ) -> std::result::Result<Value, SnapshotError> {
        if path.is_empty() && matches!(paths, Some([])) {
            let to = match to {
                Some(to) => to.to_string(),
                None => self.commit_unlocked("now")?,
            };
            return Ok(json!({"commit": commit, "to": to, "files": [], "patch": "", "cut": false}));
        }
        let spec: Vec<String> = if !path.is_empty() {
            vec!["--".into(), format!(":(literal){path}")]
        } else if let Some(paths) = paths {
            let mut v = vec!["--".to_string()];
            v.extend(paths.iter().map(|p| format!(":(literal){p}")));
            v
        } else {
            vec![]
        };
        {
            let to = match to {
                Some(to) => to.to_string(),
                None => self.commit_unlocked("now")?,
            };
            let mut args: Vec<&str> = vec!["diff", "--name-status", "--no-renames", "-z", commit, &to];
            args.extend(spec.iter().map(String::as_str));
            let status: BTreeMap<String, String> = Self::pairs(&self.git(&args)?)
                .into_iter()
                .map(|(status, path)| (path, status))
                .collect();
            let mut args: Vec<&str> = vec!["diff", "--numstat", "--no-renames", "-z", commit, &to];
            args.extend(spec.iter().map(String::as_str));
            let numstat = self.git(&args)?;
            let mut files = Vec::new();
            for row in numstat.split('\0').filter(|r| !r.is_empty()) {
                let (added, rest) = row.split_once('\t').unwrap_or((row, ""));
                let (deleted, path) = rest.split_once('\t').unwrap_or(("", rest));
                if path.is_empty() {
                    continue;
                }
                files.push(DiffFile {
                    path: path.to_string(),
                    status: status.get(path).cloned().unwrap_or_else(|| "M".into()),
                    binary: added == "-",
                    added: added.parse().unwrap_or(0),
                    deleted: deleted.parse().unwrap_or(0),
                });
            }
            let patch = if max_chars == 0 {
                String::new()
            } else {
                let mut args: Vec<&str> = vec![
                    "diff",
                    "--no-renames",
                    "--no-color",
                    "--no-ext-diff",
                    "--unified=3",
                    commit,
                    &to,
                ];
                args.extend(spec.iter().map(String::as_str));
                self.git(&args)?
            };
            let (patch, cut) = match patch.char_indices().nth(max_chars) {
                Some((idx, _)) => (patch[..idx].to_string(), true),
                None => (patch, false),
            };
            Ok(json!({"commit": commit, "to": to, "files": files, "patch": patch, "cut": cut}))
        }
    }

    /// Take back the last turn's edits and drop its checkpoint. `None` when there is no checkpoint.
    pub fn undo(&mut self, require_end: bool, force: bool) -> std::result::Result<Option<Undo>, SnapshotError> {
        let git_dir = self.git_dir.clone();
        let outcome = Self::locked(&git_dir, || {
            let entries = self.entries();
            let Some(last) = entries.last().cloned() else {
                return Ok(None);
            };
            let planned = self.plan_unlocked(std::slice::from_ref(&last))?;
            if require_end && planned.is_none() {
                return Err(SnapshotError::Failed(
                    "This checkpoint has no recorded turn end. Its authorship cannot be established; inspect the \
                     diff and restore individual files in Git instead."
                        .into(),
                ));
            }
            let changes = match planned {
                None => self.restore_commit(&last.commit, None)?,
                Some((now, steps)) => self.apply(&now, &steps, force)?,
            };
            self.save(&entries[..entries.len() - 1])
                .map_err(|e| SnapshotError::Failed(e.to_string()))?;
            let overwritten = self.overwritten.clone();
            Ok(Some((Undo { entry: last, changes }, overwritten)))
        })?;
        let Some((undo, overwritten)) = outcome else {
            return Ok(None);
        };
        self.overwritten = overwritten;
        Ok(Some(undo))
    }

    /// What rewinding to `commit` would do to each file, without doing it.
    pub fn preview_restore_to(&self, commit: &str) -> std::result::Result<Vec<Value>, SnapshotError> {
        self.with_lock(|| {
            let entries = self.entries();
            let Some(at) = entries.iter().position(|e| e.commit == commit) else {
                return Err(SnapshotError::Failed(format!("Checkpoint {commit} was not found.")));
            };
            let Some((now, steps)) = self.plan_unlocked(&entries[at..])? else {
                return Err(SnapshotError::Failed(
                    "These checkpoints have no recorded turn end. Use Git to restore reviewed files.".into(),
                ));
            };
            let paths: Vec<String> = steps.iter().map(|s| s.path.clone()).collect();
            let current = self.tree(&now, &paths)?;
            let checks: Vec<Change> = steps
                .iter()
                .map(|s| Change {
                    status: Self::status(&Version::from_tree(current.get(&s.path)), &s.result).to_string(),
                    path: s.path.clone(),
                })
                .collect();
            check_restore(&self.workdir, &checks)?;
            let mut stats: BTreeMap<String, Value> = BTreeMap::new();
            let sources: BTreeSet<&String> = steps
                .iter()
                .filter(|s| !matches!(s.result, Version::Bytes(_)))
                .map(|s| &s.source)
                .collect();
            for source in sources {
                let paths: Vec<String> = steps
                    .iter()
                    .filter(|s| &s.source == source && !matches!(s.result, Version::Bytes(_)))
                    .map(|s| s.path.clone())
                    .collect();
                let diff = self.diff_unlocked(&now, Some(source), 0, "", Some(&paths))?;
                if let Some(files) = diff.get("files").and_then(Value::as_array) {
                    for file in files {
                        if let Some(path) = file.get("path").and_then(Value::as_str) {
                            stats.insert(path.to_string(), file.clone());
                        }
                    }
                }
            }
            let mut out = Vec::new();
            for step in &steps {
                let status = Self::status(&Version::from_tree(current.get(&step.path)), &step.result);
                let mut row = json!({"path": step.path, "status": status, "kept": step.how == "kept",
                                    "conflict": step.how == "conflict", "binary": false, "added": 0,
                                    "deleted": 0});
                if let Version::Bytes(new) = &step.result {
                    let old = self
                        .text(&Version::from_tree(current.get(&step.path)))?
                        .unwrap_or_default();
                    let (added, deleted) = line_counts(&old, new);
                    row["added"] = Value::from(added);
                    row["deleted"] = Value::from(deleted);
                } else if let Some(stat) = stats.get(&step.path) {
                    for key in ["binary", "added", "deleted"] {
                        row[key] = stat.get(key).cloned().unwrap_or(Value::Null);
                    }
                }
                out.push(row);
            }
            Ok(out)
        })
    }

    /// Rewind: take back the edits of the turns from `commit` on, which and the later checkpoints are dropped. A
    /// change someone else made to the same lines stops it (a Conflict) unless `force`.
    pub fn restore_to(
        &mut self,
        commit: &str,
        require_end: bool,
        force: bool,
    ) -> std::result::Result<Vec<Change>, SnapshotError> {
        let commit = commit.to_string();
        let git_dir = self.git_dir.clone();
        let (changes, overwritten) = Self::locked(&git_dir, || {
            let entries = self.entries();
            let Some(at) = entries.iter().position(|e| e.commit == commit) else {
                return Err(SnapshotError::Failed(format!("Checkpoint {commit} was not found.")));
            };
            let planned = self.plan_unlocked(&entries[at..])?;
            if require_end && planned.is_none() {
                return Err(SnapshotError::Failed(
                    "These checkpoints have no recorded turn end. Use Git to restore reviewed files.".into(),
                ));
            }
            let changes = match planned {
                None => self.restore_commit(&commit, None)?,
                Some((now, steps)) => self.apply(&now, &steps, force)?,
            };
            self.save(&entries[..at])
                .map_err(|e| SnapshotError::Failed(e.to_string()))?;
            Ok::<_, SnapshotError>((changes, self.overwritten.clone()))
        })?;
        self.overwritten = overwritten;
        Ok(changes)
    }

    fn apply(&mut self, now: &str, steps: &[Step], force: bool) -> std::result::Result<Vec<Change>, SnapshotError> {
        let conflicts: Vec<String> = steps
            .iter()
            .filter(|s| s.how == "conflict")
            .map(|s| s.path.clone())
            .collect();
        if !conflicts.is_empty() && !force {
            return Err(SnapshotError::Conflict(conflicts));
        }
        let paths: Vec<String> = steps.iter().map(|s| s.path.clone()).collect();
        let current = self.tree(now, &paths)?;
        let changes: Vec<Change> = steps
            .iter()
            .map(|s| Change {
                status: Self::status(&Version::from_tree(current.get(&s.path)), &s.result).to_string(),
                path: s.path.clone(),
            })
            .collect();
        check_restore(&self.workdir, &changes)?;
        let mut by_source: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for step in steps {
            match &step.result {
                Version::Absent => self.remove(&step.path)?,
                Version::Bytes(bytes) => {
                    self.clear_dir(&step.path);
                    let target = self.workdir.join(&step.path);
                    safepath::write_bytes(&self.workdir, &target, bytes)
                        .map_err(|e| SnapshotError::Failed(e.to_string()))?;
                }
                Version::InCommit { .. } => {
                    self.clear_dir(&step.path);
                    by_source
                        .entry(step.source.clone())
                        .or_default()
                        .push(step.path.clone());
                }
            }
        }
        for (source, paths) in by_source {
            for chunk in paths.chunks(200) {
                let mut args: Vec<String> = vec!["checkout".into(), source.clone(), "--".into()];
                args.extend(chunk.iter().map(|p| format!(":(literal){p}")));
                let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                self.git(&refs)?;
            }
        }
        // The files as they were, should the person want back what the overwrite replaced.
        self.overwritten = if conflicts.is_empty() {
            None
        } else {
            Some((now.to_string(), conflicts))
        };
        Ok(changes)
    }

    /// Put back only `paths`, of the files that changed since `commit`; the checkpoint stays.
    pub fn restore_paths(&mut self, commit: &str, paths: &[String]) -> std::result::Result<Vec<Change>, SnapshotError> {
        let wanted: BTreeSet<String> = paths.iter().cloned().collect();
        let git_dir = self.git_dir.clone();
        Self::locked(&git_dir, || {
            let changes: Vec<Change> = self
                .changes_since_unlocked(commit)?
                .into_iter()
                .filter(|c| wanted.contains(&c.path))
                .collect();
            self.restore_commit(commit, Some(changes))
        })
    }

    /// Put back every file that changed since `commit`.
    pub fn restore(&mut self, commit: &str) -> std::result::Result<Vec<Change>, SnapshotError> {
        let git_dir = self.git_dir.clone();
        Self::locked(&git_dir, || self.restore_commit(commit, None))
    }

    fn restore_commit(
        &mut self,
        commit: &str,
        changes: Option<Vec<Change>>,
    ) -> std::result::Result<Vec<Change>, SnapshotError> {
        let changes = match changes {
            Some(changes) => changes,
            None => self.changes_since_unlocked(commit)?,
        };
        check_restore(&self.workdir, &changes)?;
        let mut to_checkout = Vec::new();
        for change in &changes {
            if change.status == "A" {
                self.remove(&change.path)?;
            } else {
                self.clear_dir(&change.path);
                to_checkout.push(change.path.clone());
            }
        }
        for chunk in to_checkout.chunks(200) {
            let mut args: Vec<String> = vec!["checkout".into(), commit.to_string(), "--".into()];
            args.extend(chunk.iter().map(|p| format!(":(literal){p}")));
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            self.git(&refs)?;
        }
        Ok(changes)
    }

    fn remove(&self, path: &str) -> std::result::Result<(), SnapshotError> {
        let target = self.workdir.join(path);
        match safepath::remove(&self.workdir, &target) {
            Ok(()) => {}
            Err(safepath::SafeError::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(SnapshotError::Failed(err.to_string())),
        }
        let mut parent = target.parent();
        while let Some(dir) = parent {
            if dir == self.workdir || dir.is_symlink() || !dir.is_dir() {
                break;
            }
            let empty = fs::read_dir(dir).map(|mut d| d.next().is_none()).unwrap_or(false);
            if !empty || fs::remove_dir(dir).is_err() {
                break;
            }
            parent = dir.parent();
        }
        Ok(())
    }

    fn clear_dir(&self, path: &str) {
        let target = self.workdir.join(path);
        if target.is_dir() && !target.is_symlink() {
            let _ = safepath::remove(&self.workdir, &target);
        }
    }
}

/// Gitlinks save commit IDs, not the repositories that a directory replacement would erase.
fn check_restore(workdir: &Path, changes: &[Change]) -> std::result::Result<(), SnapshotError> {
    fn check(workdir: &Path, directory: &Path) -> std::result::Result<(), SnapshotError> {
        if fs::symlink_metadata(directory.join(".git")).is_err() {
            return Ok(());
        }
        let path = directory.strip_prefix(workdir).unwrap_or(directory).to_string_lossy();
        Err(SnapshotError::Failed(format!(
            "Cannot restore files: nested Git repository at {path}. The checkpoint does not contain its files or \
             history. No files were changed; checkpoints were kept. Restore other files individually or use Git for \
             this repository."
        )))
    }
    let mut checked: BTreeSet<PathBuf> = BTreeSet::new();
    for change in changes {
        let target = workdir.join(&change.path);
        // Every path is checked before anything changes: a link on the way would carry the restore out of the
        // working folder, so the whole restore is refused rather than done in part.
        if safepath::check_within(workdir, &target, false).is_err() {
            return Err(SnapshotError::Failed(format!(
                "Cannot restore files: {} is reached through a link or lies outside {}. No files were changed; \
                 checkpoints were kept.",
                change.path,
                workdir.display()
            )));
        }
        for parent in target.ancestors().skip(1) {
            if parent == workdir || checked.contains(parent) {
                break;
            }
            check(workdir, parent)?;
            checked.insert(parent.to_path_buf());
        }
        if target.is_dir() && !target.is_symlink() {
            // Do not follow links: removing a link does not remove the repository it points to.
            for entry in walkdir::WalkDir::new(&target).follow_links(false) {
                let entry = entry.map_err(|e| {
                    SnapshotError::Failed(format!(
                        "Cannot check restore paths: {e}. \
                    No files were changed; checkpoints were kept."
                    ))
                })?;
                if entry.file_type().is_dir() {
                    check(workdir, entry.path())?;
                }
            }
        }
    }
    Ok(())
}

/// Line counts of a text change: added and deleted lines, as difflib's opcodes count them.
pub fn line_counts(old: &[u8], new: &[u8]) -> (u64, u64) {
    let old_all: Vec<&[u8]> = old.split(|b| *b == b'\n').collect();
    let new_all: Vec<&[u8]> = new.split(|b| *b == b'\n').collect();
    // The unchanged head and tail cost nothing to drop, and keep the table below small for an appended edit.
    let mut start = 0usize;
    let min_len = old_all.len().min(new_all.len());
    while start < min_len && old_all[start] == new_all[start] {
        start += 1;
    }
    let mut old_end = old_all.len();
    let mut new_end = new_all.len();
    while old_end > start && new_end > start && old_all[old_end - 1] == new_all[new_end - 1] {
        old_end -= 1;
        new_end -= 1;
    }
    let old_lines = &old_all[start..old_end];
    let new_lines = &new_all[start..new_end];
    if old_lines.len().saturating_mul(new_lines.len()) > 4_000_000 {
        // Too large to align line by line: every line of the shorter side may still be shared, so count the
        // difference of the two sizes as the conservative estimate.
        return (new_lines.len() as u64, old_lines.len() as u64);
    }
    // A longest-common-subsequence count over the lines using two rolling 1D rows (O(min(N, M)) space).
    let (rows, cols) = if old_lines.len() >= new_lines.len() {
        (old_lines, new_lines)
    } else {
        (new_lines, old_lines)
    };
    let mut next = vec![0u32; cols.len() + 1];
    let mut curr = vec![0u32; cols.len() + 1];
    for row in rows.iter().rev() {
        curr[cols.len()] = 0;
        for j in (0..cols.len()).rev() {
            curr[j] = if *row == cols[j] {
                next[j + 1] + 1
            } else {
                next[j].max(curr[j + 1])
            };
        }
        std::mem::swap(&mut curr, &mut next);
    }
    let common = next[0] as u64;
    (
        (new_lines.len() as u64).saturating_sub(common),
        (old_lines.len() as u64).saturating_sub(common),
    )
}

/// An atomically created, owner-only temporary directory removed automatically on drop.
struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new() -> std::io::Result<Self> {
        let base = std::env::temp_dir();
        for _ in 0..32 {
            let path = base.join(format!(
                "drakon-merge-{}-{}",
                std::process::id(),
                uuid::Uuid::new_v4().simple()
            ));
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not create unique scratch directory",
        ))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A path as a gitignore pattern that matches only itself.
pub fn literal(path: &str) -> String {
    let mut out = String::new();
    for ch in path.chars() {
        if "*?[]\\!#".contains(ch) {
            out.push('\\');
        }
        out.push(ch);
    }
    if out.ends_with(' ') {
        out.pop();
        out.push_str("\\ ");
    }
    out
}

#[cfg(test)]
mod tests;
