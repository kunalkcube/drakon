//! Removing and writing what Drakon manages, and only that: a path is taken apart from a trusted root one name at a
//! time, and no symbolic link (or Windows reparse point) on the way is followed.

use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};

/// The flag that makes opening a link fail instead of following it. Its value differs between architectures (Linux on ARM is
/// not Linux on x86-64), so it comes from the system's headers.
#[cfg(unix)]
pub(crate) const O_NOFOLLOW: i32 = nix::libc::O_NOFOLLOW;

/// The path is not, without following links, a real entry under its root, or the filesystem refused the operation.
#[derive(Debug)]
pub enum SafeError {
    OutsideRoot(String),
    Io(io::Error),
}

impl std::fmt::Display for SafeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OutsideRoot(message) => f.write_str(message),
            Self::Io(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for SafeError {}

impl From<io::Error> for SafeError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// A path made absolute and lexically normalised, as Python's `os.path.abspath`: no link is resolved.
fn abspath(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(path),
            Err(_) => path.to_path_buf(),
        }
    };
    let mut out = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(name) => out.push(name),
        }
    }
    out
}

fn is_link(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return true;
        }
    }
    false
}

/// Resolve *root* once and return `(canonical_root, relative_normal_parts)`.
fn relative_parts(root: &Path, path: &Path, allow_root: bool) -> Result<(PathBuf, Vec<OsString>), SafeError> {
    let given = abspath(root);
    let target = abspath(path);
    let relative = target
        .strip_prefix(&given)
        .map_err(|_| SafeError::OutsideRoot(format!("{} is outside {}", path.display(), root.display())))?;
    let parts: Vec<OsString> = relative
        .components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name.to_os_string()),
            _ => None,
        })
        .collect();
    // Anything that survives the lexical normalisation as `..` or an empty component is not a plain path.
    if relative
        .components()
        .any(|component| matches!(component, Component::ParentDir | Component::CurDir))
    {
        return Err(SafeError::OutsideRoot(format!(
            "{} is not a plain path under {}",
            path.display(),
            root.display()
        )));
    }
    if parts.is_empty() && !allow_root {
        return Err(SafeError::OutsideRoot(format!("{} is the root itself", path.display())));
    }
    // The root is the person's choice (a folder opened through a link is fine): it is resolved once, and everything
    // below it is checked without following anything.
    let real = match fs::canonicalize(&given) {
        Ok(real) => real,
        Err(_) => {
            return Err(SafeError::OutsideRoot(format!(
                "{} is not a directory",
                given.display()
            )));
        }
    };
    if !real.is_dir() {
        return Err(SafeError::OutsideRoot(format!("{} is not a directory", real.display())));
    }
    Ok((real, parts))
}

#[cfg(unix)]
mod unix_fd {
    use super::*;
    use nix::dir::Dir;
    use nix::errno::Errno;
    use nix::fcntl::{open, openat, AtFlags, OFlag};
    use nix::sys::stat::{fstatat, mkdirat, Mode, SFlag};
    use nix::unistd::{close, unlinkat, UnlinkatFlags};
    use std::ffi::OsStr;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::OsStrExt;

    fn open_root_dir(real: &Path) -> Result<OwnedFd, SafeError> {
        let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
        let fd = open(real, flags, Mode::empty()).map_err(|err| match err {
            Errno::ENOTDIR | Errno::ENOENT => SafeError::OutsideRoot(format!("{} is not a directory", real.display())),
            other => SafeError::Io(io::Error::from(other)),
        })?;
        // SAFETY: `open` returned a valid new file descriptor owned exclusively by us.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    /// Walk from `real` one component at a time via `openat(..., O_NOFOLLOW | O_DIRECTORY | O_CLOEXEC)` up to the
    /// parent of the final component. Returns `Ok(None)` when `create_parents` is false and an intermediate directory
    /// does not exist.
    pub(super) fn traverse_parent(
        root: &Path,
        path: &Path,
        create_parents: bool,
    ) -> Result<Option<(OwnedFd, OsString)>, SafeError> {
        let (real, parts) = relative_parts(root, path, false)?;
        let mut dir_fd = open_root_dir(&real)?;
        let mut current = real;
        let (parents, leaf) = parts.split_at(parts.len() - 1);
        let dir_flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        for part in parents {
            current.push(part);
            if create_parents {
                match mkdirat(
                    Some(dir_fd.as_raw_fd()),
                    part.as_os_str(),
                    Mode::from_bits_truncate(0o777),
                ) {
                    Ok(()) | Err(Errno::EEXIST) => {}
                    Err(err) => return Err(SafeError::Io(io::Error::from(err))),
                }
            }
            match openat(Some(dir_fd.as_raw_fd()), part.as_os_str(), dir_flags, Mode::empty()) {
                Ok(next) => {
                    // SAFETY: `openat` returned a valid new file descriptor owned exclusively by us.
                    dir_fd = unsafe { OwnedFd::from_raw_fd(next) };
                }
                Err(Errno::ENOENT) if !create_parents => return Ok(None),
                Err(Errno::ELOOP | Errno::ENOTDIR) => {
                    return Err(SafeError::OutsideRoot(format!(
                        "{} is a link or not a directory",
                        current.display()
                    )));
                }
                Err(err) => return Err(SafeError::Io(io::Error::from(err))),
            }
        }
        Ok(Some((dir_fd, leaf[0].clone())))
    }

    pub(super) fn remove_at(parent_fd: RawFd, name: &OsStr) -> Result<(), SafeError> {
        let st = match fstatat(Some(parent_fd), name, AtFlags::AT_SYMLINK_NOFOLLOW) {
            Ok(st) => st,
            Err(Errno::ENOENT) => return Ok(()),
            Err(err) => return Err(SafeError::Io(io::Error::from(err))),
        };
        let kind = SFlag::from_bits_truncate(st.st_mode) & SFlag::S_IFMT;
        if kind == SFlag::S_IFDIR {
            let dir_flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
            let child_fd = match openat(Some(parent_fd), name, dir_flags, Mode::empty()) {
                Ok(fd) => fd,
                Err(Errno::ENOENT) => return Ok(()),
                Err(Errno::ELOOP | Errno::ENOTDIR) => {
                    // Raced into a symlink or non-directory; unlink without following.
                    match unlinkat(Some(parent_fd), name, UnlinkatFlags::NoRemoveDir) {
                        Ok(()) | Err(Errno::ENOENT) => return Ok(()),
                        Err(err) => return Err(SafeError::Io(io::Error::from(err))),
                    }
                }
                Err(err) => return Err(SafeError::Io(io::Error::from(err))),
            };
            let mut dir = match Dir::from_fd(child_fd) {
                Ok(dir) => dir,
                Err(err) => {
                    let _ = close(child_fd);
                    return Err(SafeError::Io(io::Error::from(err)));
                }
            };
            let entries: Vec<OsString> = dir
                .iter()
                .filter_map(|entry| {
                    let entry = entry.ok()?;
                    let bytes = entry.file_name().to_bytes();
                    if bytes == b"." || bytes == b".." {
                        return None;
                    }
                    Some(OsStr::from_bytes(bytes).to_os_string())
                })
                .collect();
            let raw_dir_fd = dir.as_raw_fd();
            for child in entries {
                remove_at(raw_dir_fd, &child)?;
            }
            drop(dir);
            match unlinkat(Some(parent_fd), name, UnlinkatFlags::RemoveDir) {
                Ok(()) | Err(Errno::ENOENT) => Ok(()),
                Err(err) => Err(SafeError::Io(io::Error::from(err))),
            }
        } else {
            match unlinkat(Some(parent_fd), name, UnlinkatFlags::NoRemoveDir) {
                Ok(()) | Err(Errno::ENOENT) => Ok(()),
                Err(err) => Err(SafeError::Io(io::Error::from(err))),
            }
        }
    }

    pub(super) fn write_bytes(root: &Path, path: &Path, data: &[u8]) -> Result<(), SafeError> {
        let Some((parent_fd, leaf)) = traverse_parent(root, path, true)? else {
            return Err(SafeError::OutsideRoot(format!(
                "{} is outside {}",
                path.display(),
                root.display()
            )));
        };
        match fstatat(
            Some(parent_fd.as_raw_fd()),
            leaf.as_os_str(),
            AtFlags::AT_SYMLINK_NOFOLLOW,
        ) {
            Ok(st) => {
                let kind = SFlag::from_bits_truncate(st.st_mode) & SFlag::S_IFMT;
                if kind != SFlag::S_IFREG {
                    remove_at(parent_fd.as_raw_fd(), &leaf)?;
                }
            }
            Err(Errno::ENOENT) => {}
            Err(err) => return Err(SafeError::Io(io::Error::from(err))),
        }
        let flags = OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_TRUNC | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        let fd = openat(
            Some(parent_fd.as_raw_fd()),
            leaf.as_os_str(),
            flags,
            Mode::from_bits_truncate(0o666),
        )
        .map_err(|err| match err {
            Errno::ELOOP => SafeError::OutsideRoot(format!("{} is a link", path.display())),
            other => SafeError::Io(io::Error::from(other)),
        })?;
        // SAFETY: `openat` returned a valid new file descriptor owned exclusively by us.
        let mut file = unsafe { fs::File::from_raw_fd(fd) };
        file.write_all(data)?;
        Ok(())
    }

    pub(super) fn open_readonly(root: &Path, path: &Path) -> Result<fs::File, SafeError> {
        let Some((parent_fd, leaf)) = traverse_parent(root, path, false)? else {
            return Err(SafeError::Io(io::Error::from(Errno::ENOENT)));
        };
        let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        let fd =
            openat(Some(parent_fd.as_raw_fd()), leaf.as_os_str(), flags, Mode::empty()).map_err(|err| match err {
                Errno::ELOOP => SafeError::OutsideRoot(format!("{} is a link", path.display())),
                other => SafeError::Io(io::Error::from(other)),
            })?;
        // SAFETY: `openat` returned a valid new file descriptor owned exclusively by us.
        Ok(unsafe { fs::File::from_raw_fd(fd) })
    }
}

/// *path* when it lies under *root* through real directories only (neither *root* nor any folder between them is a
/// link). The last name itself may be anything; it is not followed. Fails with `OutsideRoot` otherwise.
pub fn check_within(root: &Path, path: &Path, allow_root: bool) -> Result<PathBuf, SafeError> {
    let (real, parts) = relative_parts(root, path, allow_root)?;
    let mut current = real.clone();
    if !parts.is_empty() {
        for part in &parts[..parts.len() - 1] {
            current.push(part);
            match fs::symlink_metadata(&current) {
                Err(err) if err.kind() == io::ErrorKind::NotFound => break,
                Err(err) => return Err(SafeError::Io(err)),
                Ok(meta) => {
                    if is_link(&meta) || !meta.is_dir() {
                        return Err(SafeError::OutsideRoot(format!(
                            "{} is a link or not a directory",
                            current.display()
                        )));
                    }
                }
            }
        }
    }
    let mut out = real;
    for part in parts {
        out.push(part);
    }
    Ok(out)
}

/// Open an existing regular file under *root* for reading without following symlinks on any component.
pub(crate) fn open_readonly_within(root: &Path, path: &Path) -> Result<fs::File, SafeError> {
    #[cfg(unix)]
    {
        unix_fd::open_readonly(root, path)
    }
    #[cfg(not(unix))]
    {
        let resolved = check_within(root, path, false)?;
        let meta = fs::symlink_metadata(&resolved)?;
        if is_link(&meta) {
            return Err(SafeError::OutsideRoot(format!("{} is a link", resolved.display())));
        }
        Ok(fs::File::open(&resolved)?)
    }
}

/// Create the missing folders above *path*, below *root*, refusing any link on the way.
pub fn make_parents(root: &Path, path: &Path) -> Result<(), SafeError> {
    #[cfg(unix)]
    {
        unix_fd::traverse_parent(root, path, true)?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let (real, parts) = relative_parts(root, path, false)?;
        let mut current = real;
        if parts.len() <= 1 {
            return Ok(());
        }
        for part in &parts[..parts.len() - 1] {
            current.push(part);
            match fs::create_dir(&current) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                    let meta = fs::symlink_metadata(&current)?;
                    if is_link(&meta) || !meta.is_dir() {
                        return Err(SafeError::OutsideRoot(format!(
                            "{} is a link or not a directory",
                            current.display()
                        )));
                    }
                }
                Err(err) => return Err(SafeError::Io(err)),
            }
        }
        Ok(())
    }
}

/// Write *path* under *root* as a new regular file: a link in its place is replaced, not written through.
pub fn write_bytes(root: &Path, path: &Path, data: &[u8]) -> Result<(), SafeError> {
    #[cfg(unix)]
    {
        unix_fd::write_bytes(root, path, data)
    }
    #[cfg(not(unix))]
    {
        make_parents(root, path)?;
        let path = check_within(root, path, false)?;
        match fs::symlink_metadata(&path) {
            Ok(meta) => {
                if is_link(&meta) || !meta.is_file() {
                    remove(root, &path)?;
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(SafeError::Io(err)),
        }
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)?;
        file.write_all(data)?;
        Ok(())
    }
}

/// Remove *path* (a file, a link, or a whole directory tree) when `check_within(root, path)` allows it. A link is
/// removed itself, never what it points to; inside a tree nothing is followed.
pub fn remove(root: &Path, path: &Path) -> Result<(), SafeError> {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let Some((parent_fd, leaf)) = unix_fd::traverse_parent(root, path, false)? else {
            return Ok(());
        };
        unix_fd::remove_at(parent_fd.as_raw_fd(), &leaf)
    }
    #[cfg(not(unix))]
    {
        let path = check_within(root, path, false)?;
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(SafeError::Io(err)),
        };
        if meta.is_dir() && !is_link(&meta) {
            fs::remove_dir_all(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_path_refuses_the_root_and_paths_outside_it() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(root.join("real")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("keep.txt"), "keep").unwrap();
        assert!(matches!(remove(&root, &root), Err(SafeError::OutsideRoot(_))));
        assert!(matches!(remove(&root, &outside), Err(SafeError::OutsideRoot(_))));
        assert!(matches!(
            remove(&root, &root.join("..").join("outside")),
            Err(SafeError::OutsideRoot(_))
        ));
        // The root itself is allowed when asked for.
        assert!(check_within(&root, &root, true).is_ok());
        assert!(check_within(&root, &root, false).is_err());
        // A missing root is refused.
        assert!(matches!(
            check_within(&tmp.path().join("missing"), &tmp.path().join("missing/x"), false),
            Err(SafeError::OutsideRoot(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn safe_path_remove_never_follows_a_link() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(root.join("real")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("keep.txt"), "keep").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("real").join("inner")).unwrap();

        assert!(matches!(
            remove(&root, &root.join("link").join("keep.txt")),
            Err(SafeError::OutsideRoot(_))
        ));
        assert!(matches!(remove(&root, &root), Err(SafeError::OutsideRoot(_))));
        assert!(matches!(remove(&root, &outside), Err(SafeError::OutsideRoot(_))));

        // A tree holding a link to outside is removed without following the link.
        remove(&root, &root.join("real")).unwrap();
        assert!(!root.join("real").exists());
        // The link itself is removed, not what it points to.
        remove(&root, &root.join("link")).unwrap();
        assert!(!root.join("link").exists());
        assert_eq!(fs::read_to_string(outside.join("keep.txt")).unwrap(), "keep");
    }

    #[cfg(unix)]
    #[test]
    fn write_bytes_replaces_a_link_in_place_never_through_it() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let outside = tmp.path().join("outside.txt");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(&outside, "outside\n").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("f.txt")).unwrap();
        write_bytes(&root, &root.join("f.txt"), b"restored\n").unwrap();
        assert_eq!(fs::read_to_string(&outside).unwrap(), "outside\n");
        assert!(!root.join("f.txt").is_symlink());
        assert_eq!(fs::read(root.join("f.txt")).unwrap(), b"restored\n");
        // A linked parent folder is refused, and the file outside survives.
        std::os::unix::fs::symlink(tmp.path(), root.join("sub").join("link")).unwrap();
        let outside_nested = tmp.path().join("nested.txt");
        assert!(matches!(
            write_bytes(&root, &root.join("sub").join("link").join("nested.txt"), b"x"),
            Err(SafeError::OutsideRoot(_))
        ));
        assert!(!outside_nested.exists());
        // A link in the place of a file to be created is replaced too, and the target survives.
        std::os::unix::fs::symlink(&outside, root.join("newlink.txt")).unwrap();
        write_bytes(&root, &root.join("newlink.txt"), b"fresh\n").unwrap();
        assert_eq!(fs::read_to_string(&outside).unwrap(), "outside\n");
        assert_eq!(fs::read(root.join("newlink.txt")).unwrap(), b"fresh\n");
        // Replacing an existing directory in place with a file works via FD traversal.
        fs::create_dir_all(root.join("dir_target/nested")).unwrap();
        fs::write(root.join("dir_target/nested/f.txt"), "old").unwrap();
        write_bytes(&root, &root.join("dir_target"), b"now a file").unwrap();
        assert_eq!(fs::read(root.join("dir_target")).unwrap(), b"now a file");
    }

    #[cfg(unix)]
    #[test]
    fn open_readonly_within_refuses_symlinks_and_escapes() {
        use std::io::Read;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let outside = tmp.path().join("secret.txt");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(&outside, "secret").unwrap();
        fs::write(root.join("sub/ok.txt"), "ok").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("sub/link.txt")).unwrap();
        let mut buf = String::new();
        open_readonly_within(&root, &root.join("sub/ok.txt"))
            .unwrap()
            .read_to_string(&mut buf)
            .unwrap();
        assert_eq!(buf, "ok");
        assert!(matches!(
            open_readonly_within(&root, &root.join("sub/link.txt")),
            Err(SafeError::OutsideRoot(_))
        ));
        assert!(matches!(
            open_readonly_within(&root, &outside),
            Err(SafeError::OutsideRoot(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn make_parents_creates_real_folders_and_refuses_a_link() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        assert!(matches!(
            make_parents(&root, &root.join("link").join("deep").join("f.txt")),
            Err(SafeError::OutsideRoot(_))
        ));
        assert!(!outside.join("deep").exists());
        make_parents(&root, &root.join("a").join("b").join("f.txt")).unwrap();
        assert!(root.join("a").join("b").is_dir());
        // An existing regular file in the way is not a directory.
        fs::write(root.join("file"), "x").unwrap();
        assert!(matches!(
            make_parents(&root, &root.join("file").join("f.txt")),
            Err(SafeError::OutsideRoot(_))
        ));
    }
}
