//! `$DRAKON_HOME` and the small file helpers every store under it shares: a private (0700) home, JSON written
//! through a temporary file, and advisory file locks (the cross-process serialization the Python code gets from
//! `fcntl.flock`).

use std::cell::RefCell;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use fs2::FileExt;
use serde_json::Value;

thread_local! {
    static HOME_OVERRIDE: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

/// Seconds since the Unix epoch.
pub fn epoch_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// The current thread's `HOME_OVERRIDE`, if any (used to propagate test overrides across `spawn_blocking`).
pub(crate) fn home_override() -> Option<PathBuf> {
    HOME_OVERRIDE.with(|o| o.borrow().clone())
}

/// `$DRAKON_HOME`, else `~/.drakon` (the same resolution the runtime uses). A test may point this thread's
/// answer elsewhere with `with_home_override`, without touching the process environment other tests share.
pub fn drakon_home() -> PathBuf {
    HOME_OVERRIDE
        .with(|o| o.borrow().clone())
        .unwrap_or_else(drakon_runtime::drakon_home)
}

/// Run `f` with this thread's Drakon home answering `path` (tests only: nothing else should redirect the home).
pub fn with_home_override<T>(path: impl Into<PathBuf>, f: impl FnOnce() -> T) -> T {
    struct Reset(Option<PathBuf>);
    impl Drop for Reset {
        fn drop(&mut self) {
            let prev = self.0.take();
            HOME_OVERRIDE.with(|o| *o.borrow_mut() = prev);
        }
    }
    let prev = HOME_OVERRIDE.with(|o| o.borrow_mut().replace(path.into()));
    let _reset = Reset(prev);
    f()
}

/// The home directory, created if needed and kept private to its owner (0700) like `~/.ssh`: everything under it is
/// written with the default umask, so the directory itself is what keeps other local accounts out.
pub fn private_home() -> io::Result<PathBuf> {
    let path = drakon_home();
    private_dir(&path)?;
    Ok(path)
}

/// Create `path` (and parents) and tighten a directory an older version left group/world accessible. On Unix the
/// directory is born with mode 0700, closing the window between creating it and restricting it. Symlinks are refused
/// so permissions are never changed on a symlink target.
pub fn private_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        match builder.create(path) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
        let meta = fs::symlink_metadata(path)?;
        if meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} is a symbolic link", path.display()),
            ));
        }
        if !meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} exists and is not a directory", path.display()),
            ));
        }
        if meta.permissions().mode() & 0o077 != 0 {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        }
    }
    #[cfg(not(unix))]
    fs::create_dir_all(path)?;
    Ok(())
}

/// Python's `json.dumps(value, indent=1, ensure_ascii=False)`: one space per nesting level, non-ASCII kept as UTF-8,
/// so the files Drakon writes stay byte-compatible with the Python implementation that may read them.
pub fn json_indent1(value: &Value) -> String {
    let mut out = String::new();
    write_json(&mut out, value, 0);
    out
}

fn write_json(out: &mut String, value: &Value, depth: usize) {
    match value {
        Value::Object(map) if !map.is_empty() => {
            out.push_str("{\n");
            for (i, (key, item)) in map.iter().enumerate() {
                if i > 0 {
                    out.push_str(",\n");
                }
                out.push_str(&" ".repeat(depth + 1));
                out.push_str(&serde_json::to_string(key).unwrap_or_default());
                out.push_str(": ");
                write_json(out, item, depth + 1);
            }
            out.push('\n');
            out.push_str(&" ".repeat(depth));
            out.push('}');
        }
        Value::Array(items) if !items.is_empty() => {
            out.push_str("[\n");
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(",\n");
                }
                out.push_str(&" ".repeat(depth + 1));
                write_json(out, item, depth + 1);
            }
            out.push('\n');
            out.push_str(&" ".repeat(depth));
            out.push(']');
        }
        other => out.push_str(&serde_json::to_string(other).unwrap_or_default()),
    }
}

fn temp_name(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let unique = uuid::Uuid::new_v4().simple().to_string();
    path.with_file_name(format!(".{name}.{}.{}.tmp", std::process::id(), &unique[..12]))
}

/// Write through a temporary file then rename, so that an interrupted write leaves the old contents.
pub fn atomic_write(path: &Path, data: &[u8]) -> io::Result<()> {
    atomic_write_inner(path, data, None)
}

/// Write through a temporary file with owner-only permissions (0600 on Unix), fsync, then rename.
pub(crate) fn atomic_write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    atomic_write_inner(path, data, Some(0o600))
}

fn atomic_write_inner(path: &Path, data: &[u8], unix_mode: Option<u32>) -> io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let (tmp, mut file) = loop {
        let candidate = temp_name(path);
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if let Some(mode) = unix_mode {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(mode);
        }
        match opts.open(&candidate) {
            Ok(file) => break (candidate, file),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    };
    let write_res = (|| -> io::Result<()> {
        #[cfg(unix)]
        if let Some(mode) = unix_mode {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        file.write_all(data)?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    match fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(err) => {
            let _ = fs::remove_file(&tmp);
            Err(err)
        }
    }
}

/// `json_indent1` into a file, atomically, with a trailing newline as Python's writers do.
pub fn atomic_write_json(path: &Path, value: &Value) -> io::Result<()> {
    let mut text = json_indent1(value);
    text.push('\n');
    atomic_write(path, text.as_bytes())
}

/// An advisory lock on an open file, released when dropped. `flock` on Unix, as `fcntl.flock` in the Python code:
/// held by the open file description, so two processes serialize on it while a second open in this process does too.
pub struct FileLock {
    file: File,
}

impl FileLock {
    /// Take an exclusive lock, waiting for whoever holds it.
    pub fn exclusive(path: &Path) -> io::Result<Self> {
        let file = open_lock_file(path)?;
        file.lock_exclusive()?;
        Ok(Self { file })
    }

    /// Take an exclusive lock only if it is free right now (`LOCK_NB`).
    pub fn try_exclusive(path: &Path) -> io::Result<Self> {
        let file = open_lock_file(path)?;
        match file.try_lock_exclusive() {
            Ok(()) => Ok(Self { file }),
            Err(err) => Err(err),
        }
    }

    /// A shared lock, waiting for an exclusive holder to finish.
    pub fn shared(path: &Path) -> io::Result<Self> {
        let file = open_lock_file(path)?;
        fs2::FileExt::lock_shared(&file)?;
        Ok(Self { file })
    }

    /// A shared lock only if it is free right now (a probe that never waits).
    pub fn try_shared(path: &Path) -> io::Result<Self> {
        let file = open_lock_file(path)?;
        fs2::FileExt::try_lock_shared(&file)?;
        Ok(Self { file })
    }

    /// The locked file, for a caller that writes through the same descriptor.
    pub fn file(&self) -> &File {
        &self.file
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.file);
    }
}

fn open_lock_file(path: &Path) -> io::Result<File> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

/// Read a JSON file, `None` when it is missing, unreadable or not valid JSON (the Python `except (OSError, ValueError)`
/// pattern), and `Some` of only what the caller's predicate accepts otherwise.
pub fn read_json(path: &Path) -> Option<Value> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// Python truthiness of a JSON value: `None` and missing are false, as are `false`, `0`, `""`, `[]` and `{}`.
pub trait Truthy {
    fn is_truthy(&self) -> bool;
}

impl Truthy for Value {
    fn is_truthy(&self) -> bool {
        match self {
            Value::Null => false,
            Value::Bool(b) => *b,
            Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(true),
            Value::String(s) => !s.is_empty(),
            Value::Array(a) => !a.is_empty(),
            Value::Object(o) => !o.is_empty(),
        }
    }
}

impl Truthy for Option<&Value> {
    fn is_truthy(&self) -> bool {
        self.map(|v| v.is_truthy()).unwrap_or(false)
    }
}

/// `Path::exists` without following a broken link's target.
pub fn lexists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn indent_one_matches_python_layout() {
        let value = json!({"a": 1, "b": [1, 2], "c": {"d": "é"}, "e": [], "f": {}});
        let text = json_indent1(&value);
        assert_eq!(
            text,
            "{\n \"a\": 1,\n \"b\": [\n  1,\n  2\n ],\n \"c\": {\n  \"d\": \"é\"\n },\n \"e\": [],\n \"f\": {}\n}"
        );
        let back: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(back, value);
    }

    #[test]
    fn atomic_write_replaces_contents() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/config.json");
        atomic_write(&path, b"old").unwrap();
        atomic_write_json(&path, &json!({"k": true})).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\n \"k\": true\n}\n");
        let leftovers: Vec<_> = fs::read_dir(path.parent().unwrap()).unwrap().collect();
        assert_eq!(leftovers.len(), 1, "the temporary file is renamed away");
    }

    #[test]
    fn nested_home_override_restores_prior_value() {
        let outer = tempfile::tempdir().unwrap();
        let inner = tempfile::tempdir().unwrap();
        with_home_override(outer.path(), || {
            assert_eq!(drakon_home(), outer.path());
            with_home_override(inner.path(), || {
                assert_eq!(drakon_home(), inner.path());
            });
            assert_eq!(drakon_home(), outer.path());
        });
    }

    #[test]
    fn locks_serialize_across_opens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.lock");
        let held = FileLock::exclusive(&path).unwrap();
        assert!(FileLock::try_exclusive(&path).is_err());
        drop(held);
        assert!(FileLock::try_exclusive(&path).is_ok());
        let shared = FileLock::shared(&path).unwrap();
        assert!(
            FileLock::try_exclusive(&path).is_err(),
            "a shared lock excludes an exclusive one"
        );
        drop(shared);
    }

    #[cfg(unix)]
    #[test]
    fn private_dir_tightens_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        fs::create_dir_all(&home).unwrap();
        fs::set_permissions(&home, fs::Permissions::from_mode(0o755)).unwrap();
        private_dir(&home).unwrap();
        assert_eq!(fs::metadata(&home).unwrap().permissions().mode() & 0o777, 0o700);
    }

    #[cfg(unix)]
    #[test]
    fn private_dir_rejects_an_existing_regular_file_without_chmodding_it() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("not-a-dir");
        fs::write(&file, b"plain file").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        let err = private_dir(&file).expect_err("a regular file is not a directory");
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
        assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o644);
        assert_eq!(fs::read(&file).unwrap(), b"plain file");
    }

    #[cfg(unix)]
    #[test]
    fn private_dir_rejects_symlink_without_chmodding_target() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        fs::create_dir_all(&target).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
        let link = dir.path().join("link-home");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let err = private_dir(&link).expect_err("symlink must be rejected");
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
        assert_eq!(fs::metadata(&target).unwrap().permissions().mode() & 0o777, 0o755);
    }

    #[cfg(unix)]
    #[test]
    fn private_dir_is_created_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("nested/home");
        private_dir(&home).unwrap();
        for path in [dir.path().join("nested"), home] {
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o700,
                "{}",
                path.display()
            );
        }
    }
}
