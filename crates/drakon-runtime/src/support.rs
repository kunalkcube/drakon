//! Small shared helpers: hashing, atomic JSON files and private directories.
//!
//! JSON session files are written with a one-space indent, UTF-8 text and a trailing newline, and always through a
//! temporary sibling file and a rename so a reader never sees half a file.

use crate::Result;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn next_tmp_suffix() -> String {
    format!("{}.{}", std::process::id(), TMP_SEQ.fetch_add(1, Ordering::Relaxed))
}

/// Hex sha256 of *bytes*.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// The compact JSON text of *value* used for hashing and content addressing.
///
/// serde_json's map keeps keys sorted, so the same value always serializes to the same text, which is what makes a
/// recorded sha checkable when the value is rebuilt from its parts.
pub fn json_text(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

struct HashWriter(Sha256);

impl Write for HashWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn write_quote<W: Write>(text: &str, ensure_ascii: bool, out: &mut W) -> io::Result<()> {
    out.write_all(b"\"")?;
    let mut chunk_start = 0usize;
    for (idx, ch) in text.char_indices() {
        let escaped = match ch {
            '"' => Some("\\\""),
            '\\' => Some("\\\\"),
            '\u{08}' => Some("\\b"),
            '\u{0c}' => Some("\\f"),
            '\n' => Some("\\n"),
            '\r' => Some("\\r"),
            '\t' => Some("\\t"),
            _ => None,
        };
        if let Some(esc) = escaped {
            if idx > chunk_start {
                out.write_all(&text.as_bytes()[chunk_start..idx])?;
            }
            out.write_all(esc.as_bytes())?;
            chunk_start = idx + ch.len_utf8();
        } else if (ch as u32) < 0x20 {
            if idx > chunk_start {
                out.write_all(&text.as_bytes()[chunk_start..idx])?;
            }
            write!(out, "\\u{:04x}", ch as u32)?;
            chunk_start = idx + ch.len_utf8();
        } else if ensure_ascii && (ch as u32) >= 0x7f {
            if idx > chunk_start {
                out.write_all(&text.as_bytes()[chunk_start..idx])?;
            }
            for unit in ch.encode_utf16(&mut [0u16; 2]).iter() {
                write!(out, "\\u{:04x}", unit)?;
            }
            chunk_start = idx + ch.len_utf8();
        }
    }
    if chunk_start < text.len() {
        out.write_all(&text.as_bytes()[chunk_start..])?;
    }
    out.write_all(b"\"")
}

fn write_number<W: Write>(n: &serde_json::Number, out: &mut W) -> io::Result<()> {
    let text = n.to_string();
    if let Some((mantissa, exp)) = text.split_once('e') {
        let (sign, digits) = match exp.strip_prefix('-') {
            Some(rest) => ("-", rest),
            None => ("+", exp.strip_prefix('+').unwrap_or(exp)),
        };
        out.write_all(mantissa.as_bytes())?;
        out.write_all(b"e")?;
        out.write_all(sign.as_bytes())?;
        if digits.len() < 2 {
            out.write_all(b"0")?;
        }
        out.write_all(digits.as_bytes())
    } else {
        out.write_all(text.as_bytes())
    }
}

/// Write *value* in Python `json.dumps` format to *out*.
///
/// `serde_json::Map` is backed by a `BTreeMap` (without `preserve_order`), so object keys are already iterated in
/// sorted order without extra allocation.
fn write_python_json<W: Write>(value: &Value, ensure_ascii: bool, spaces: bool, out: &mut W) -> io::Result<()> {
    let (item_sep, key_sep) = if spaces {
        (b", ".as_slice(), b": ".as_slice())
    } else {
        (b",".as_slice(), b":".as_slice())
    };
    match value {
        Value::Null => out.write_all(b"null"),
        Value::Bool(b) => out.write_all(if *b { b"true" } else { b"false" }),
        Value::Number(n) => write_number(n, out),
        Value::String(s) => write_quote(s, ensure_ascii, out),
        Value::Array(items) => {
            out.write_all(b"[")?;
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.write_all(item_sep)?;
                }
                write_python_json(item, ensure_ascii, spaces, out)?;
            }
            out.write_all(b"]")
        }
        Value::Object(map) => {
            out.write_all(b"{")?;
            for (i, (key, item)) in map.iter().enumerate() {
                if i > 0 {
                    out.write_all(item_sep)?;
                }
                write_quote(key, ensure_ascii, out)?;
                out.write_all(key_sep)?;
                write_python_json(item, ensure_ascii, spaces, out)?;
            }
            out.write_all(b"}")
        }
    }
}

/// Canonical JSON serialization matching Python's `json.dumps(value, sort_keys=sort_keys, ensure_ascii=ensure_ascii)`
/// with default separators (`(", ", ": ")`) or compact separators (`(",", ":")`).
pub fn python_json(value: &Value, _sort_keys: bool, ensure_ascii: bool, spaces: bool) -> String {
    let mut out = Vec::new();
    let _ = write_python_json(value, ensure_ascii, spaces, &mut out);
    String::from_utf8(out).unwrap_or_default()
}

/// Hex SHA-256 of *value* formatted by [`python_json`], streamed directly into the hasher without allocating a string.
pub fn python_json_sha256(value: &Value, ensure_ascii: bool, spaces: bool) -> String {
    let mut writer = HashWriter(Sha256::new());
    let _ = write_python_json(value, ensure_ascii, spaces, &mut writer);
    hex::encode(writer.0.finalize())
}

/// Hex SHA-256 of a JSON array `&[Value]` formatted by [`python_json`], streamed directly without cloning the slice.
pub fn python_json_slice_sha256(items: &[Value], ensure_ascii: bool, spaces: bool) -> String {
    let item_sep = if spaces { b", ".as_slice() } else { b",".as_slice() };
    let mut writer = HashWriter(Sha256::new());
    let _ = writer.write_all(b"[");
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            let _ = writer.write_all(item_sep);
        }
        let _ = write_python_json(item, ensure_ascii, spaces, &mut writer);
    }
    let _ = writer.write_all(b"]");
    hex::encode(writer.0.finalize())
}

/// The pretty JSON text written to session files: one-space indent, UTF-8, trailing newline.
fn json_file_bytes(value: &impl serde::Serialize) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let formatter = serde_json::ser::PrettyFormatter::with_indent(b" ");
    let mut ser = serde_json::Serializer::with_formatter(&mut out, formatter);
    value.serialize(&mut ser)?;
    out.push(b'\n');
    Ok(out)
}

/// Read and parse a JSON file, or *default* when it is missing or unreadable.
pub fn read_json(path: &Path, default: Value) -> Value {
    match fs::read(path) {
        Ok(raw) => serde_json::from_slice(&raw).unwrap_or(default),
        Err(_) => default,
    }
}

/// Write *raw* bytes to *path* atomically (temporary sibling, fsync, then rename).
pub fn write_atomic(path: &Path, raw: &[u8]) -> io::Result<()> {
    let name = path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default();
    let tmp = path.with_file_name(format!(".{name}.{}.tmp", next_tmp_suffix()));
    let result = (|| -> io::Result<()> {
        let mut file = fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        file.write_all(raw)?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Write *data* to *path* atomically (temporary sibling then rename). Returns the bytes written.
pub fn write_json(path: &Path, data: &impl serde::Serialize) -> io::Result<Vec<u8>> {
    let raw = json_file_bytes(data)?;
    write_atomic(path, &raw)?;
    Ok(raw)
}

/// Create *path* (and parents) as a directory only its owner can enter, tightening an existing wider one.
///
/// Everything under the Drakon home is written with the default umask, so the home itself is what keeps other
/// local accounts out; an older version may have left it wider.
pub fn private_dir(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let meta = fs::symlink_metadata(path)?;
        if !meta.file_type().is_symlink()
            && meta.is_dir()
            && meta.mode() & 0o077 != 0
            && meta.uid() == nix::unistd::getuid().as_raw()
        {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}

/// Write *text* to *path* privately: mode 0600, fsynced, through a temporary file and a rename.
pub fn write_private(path: &Path, text: &str) -> Result<()> {
    let root = path.parent().unwrap_or(Path::new("."));
    private_dir(root)?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = root.join(format!(".{name}.{}.tmp", next_tmp_suffix()));
    let result = (|| -> io::Result<()> {
        {
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&tmp)?;
            file.write_all(text.as_bytes())?;
            file.flush()?;
            file.sync_all()?;
        }
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result?;
    Ok(())
}

/// Seconds since the Unix epoch.
pub fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// `HH:MM:SS` local time, the prefix of every harness log line.
pub fn clock() -> String {
    chrono::Local::now().format("%H:%M:%S").to_string()
}

/// UTC timestamp in the `%Y-%m-%dT%H:%M:%SZ` form the auth records use.
pub fn utc_stamp() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// fnmatch-style matching (`*`, `?`, `[seq]`), case-sensitive.
///
/// Uses an iterative two-pointer algorithm so patterns with many `*` wildcards run in polynomial time.
pub fn fnmatch(pattern: &str, name: &str) -> bool {
    fn match_class(p: &[char], start: usize, ch: char) -> (bool, usize) {
        let mut i = start + 1;
        let mut negate = false;
        if p.get(i) == Some(&'!') || p.get(i) == Some(&'^') {
            negate = true;
            i += 1;
        }
        let mut matched = false;
        let mut first = true;
        while i < p.len() {
            if p[i] == ']' && !first {
                return (matched != negate, i + 1);
            }
            first = false;
            let lo = p[i];
            if i + 2 < p.len() && p[i + 1] == '-' && p[i + 2] != ']' {
                let hi = p[i + 2];
                if lo <= ch && ch <= hi {
                    matched = true;
                }
                i += 3;
            } else {
                if ch == lo {
                    matched = true;
                }
                i += 1;
            }
        }
        // An unclosed set is a literal '['.
        (ch == '[', start + 1)
    }

    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    let mut pi = 0usize;
    let mut ni = 0usize;
    let mut star_p: Option<usize> = None;
    let mut star_n = 0usize;

    while ni < n.len() {
        if pi < p.len() && p[pi] == '*' {
            while pi < p.len() && p[pi] == '*' {
                pi += 1;
            }
            star_p = Some(pi);
            star_n = ni;
        } else if pi < p.len() && p[pi] == '?' {
            pi += 1;
            ni += 1;
        } else if pi < p.len() && p[pi] == '[' {
            let (ok, next_pi) = match_class(&p, pi, n[ni]);
            if ok {
                pi = next_pi;
                ni += 1;
            } else if let Some(sp) = star_p {
                star_n += 1;
                ni = star_n;
                pi = sp;
            } else {
                return false;
            }
        } else if pi < p.len() && p[pi] == n[ni] {
            pi += 1;
            ni += 1;
        } else if let Some(sp) = star_p {
            star_n += 1;
            ni = star_n;
            pi = sp;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Serializes tests that change process-wide environment variables (`DRAKON_HOME`, proxies, `NO_PROXY`,
/// `DRAKON_AUTH_BASE`, `GOOGLE_*`): one lock for the whole crate, since the environment is one for all of them.
#[cfg(test)]
pub static ENV_HOME_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fnmatch_matches_python_semantics() {
        assert!(fnmatch("*KEY*", "OPENAI_API_KEY"));
        assert!(fnmatch("*key*".to_uppercase().as_str(), "MY_KEY"));
        assert!(!fnmatch("*KEY*", "PATH"));
        assert!(fnmatch("A?C", "ABC"));
        assert!(fnmatch("[a-c]x", "bx"));
        assert!(!fnmatch("[!a-c]x", "bx"));
        assert!(fnmatch("[", "["));
        assert!(fnmatch("[]a]", "]"));
        assert!(fnmatch("[]a]", "a"));
        assert!(fnmatch("*", ""));
        assert!(!fnmatch("[a-c]", ""));
        // Backtracking resistance: many wildcards with no match must finish immediately.
        let evil = "*a".repeat(30) + "*b";
        assert!(!fnmatch(&evil, &"a".repeat(60)));
    }

    #[test]
    fn sha_and_json_text_are_stable() {
        assert_eq!(sha256_hex(b"abc").len(), 64);
        let v: Value = serde_json::json!({"b": 1, "a": 2});
        assert_eq!(json_text(&v), r#"{"a":2,"b":1}"#);
        assert!(json_file_bytes(&v).unwrap().ends_with(b"\n"));
    }

    #[test]
    fn python_json_matches_python_json_dumps() {
        let v: Value = serde_json::json!({"b": 1, "a": ["x", true, null]});
        assert_eq!(
            python_json(&v, true, false, true),
            r#"{"a": ["x", true, null], "b": 1}"#
        );
        assert_eq!(python_json(&v, true, false, false), r#"{"a":["x",true,null],"b":1}"#);
        let u: Value = serde_json::json!({"k": "\u{e9}"});
        assert_eq!(python_json(&u, false, false, true), "{\"k\": \"\u{e9}\"}");
        assert_eq!(python_json(&u, false, true, true), r#"{"k": "\u00e9"}"#);
        assert_eq!(python_json(&serde_json::json!("a\nb"), false, false, true), r#""a\nb""#);
        let arr = vec![v.clone(), u.clone()];
        assert_eq!(
            python_json_slice_sha256(&arr, false, true),
            sha256_hex(python_json(&Value::Array(arr), true, false, true).as_bytes())
        );
        assert_eq!(
            python_json_sha256(&v, false, true),
            sha256_hex(python_json(&v, true, false, true).as_bytes())
        );
    }
}
