//! Freeze local transcript images once and expand their session-relative references only for requests.
//!
//! A transcript item that points at a local file is read once, checked by its leading bytes and stored under the
//! session as `image-blobs/<sha256>` (an item then says `drakon-image:<digest>`). The bytes are only turned into a
//! `data:` URL when a request is built, and a bad attachment becomes a text block the model can see and work around
//! instead of failing every later turn.

use crate::support::sha256_hex;
use base64::Engine;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static IMAGE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// How a frozen image is referenced from a transcript item.
pub const PREFIX: &str = "drakon-image:";
/// The folder under the Drakon home that holds the frozen images.
pub const DIRECTORY: &str = "image-blobs";
/// Largest image ever accepted, whatever the config says.
pub const MAX_BYTES: u64 = 20_000_000;

/// Identify the format by its signature, not whether the file finished writing.
pub fn image_mime(data: &[u8]) -> &'static str {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        return "image/png";
    }
    if data.starts_with(b"\xff\xd8\xff") {
        return "image/jpeg";
    }
    if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        return "image/gif";
    }
    if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") {
        return "image/webp";
    }
    ""
}

/// One step of the CRC-32 for every byte value: images can be 20 MB and are checked each time they are sent.
const CRC_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut value = i as u32;
        let mut bit = 0;
        while bit < 8 {
            value = if value & 1 != 0 {
                0xedb8_8320 ^ (value >> 1)
            } else {
                value >> 1
            };
            bit += 1;
        }
        table[i] = value;
        i += 1;
    }
    table
};

/// The standard CRC-32 (IEEE 802.3) used by PNG chunk checksums.
fn crc32(data: &[u8]) -> u32 {
    !data.iter().fold(u32::MAX, |crc, &byte| {
        CRC_TABLE[((crc ^ u32::from(byte)) & 0xff) as usize] ^ (crc >> 8)
    })
}

/// Check chunk boundaries and checksums without decompressing untrusted pixel data.
fn complete_png(data: &[u8]) -> bool {
    if data.get(8..16) != Some(b"\x00\x00\x00\x0dIHDR") {
        return false;
    }
    let mut pos = 8usize;
    let mut has_pixels = false;
    while pos + 12 <= data.len() {
        let size = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        let kind = &data[pos + 4..pos + 8];
        let Some(end) = pos.checked_add(8).and_then(|p| p.checked_add(size)) else {
            return false;
        };
        if end + 4 > data.len() {
            return false;
        }
        let stored = u32::from_be_bytes([data[end], data[end + 1], data[end + 2], data[end + 3]]);
        if crc32(&data[pos + 4..end]) != stored {
            return false;
        }
        if kind == b"IDAT" && size > 0 {
            has_pixels = true;
        }
        if kind == b"IEND" {
            return has_pixels && size == 0;
        }
        pos = end + 4;
    }
    false
}

/// Find *needle* in *data* at or after *from*.
fn find_from(data: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if from > data.len() {
        return None;
    }
    data[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|i| i + from)
}

/// A screenshot can have a valid signature while still being written. Check framing, not pixel decoding.
fn looks_complete(data: &[u8]) -> bool {
    match image_mime(data) {
        "image/png" => complete_png(data),
        "image/jpeg" => {
            let Some(scan) = find_from(data, b"\xff\xda", 0) else {
                return false;
            };
            find_from(data, b"\xff\xd9", scan + 8).is_some()
        }
        "image/gif" => {
            let Some(frame) = find_from(data, b",", 13) else {
                return false;
            };
            find_from(data, b"\x00;", frame + 11).is_some()
        }
        "image/webp" => {
            let Some(head) = data.get(4..8) else {
                return false;
            };
            let size = u32::from_le_bytes([head[0], head[1], head[2], head[3]]) as usize;
            let Some(end) = 8usize.checked_add(size) else {
                return false;
            };
            20 < end && end <= data.len() && matches!(data.get(12..16), Some(b"VP8 " | b"VP8L" | b"VP8X"))
        }
        _ => false,
    }
}

/// A reason an image could not be read or frozen, in words for the model.
pub type ImageError = String;

fn read_image(path: &Path, limit: u64, nofollow: bool) -> Result<Vec<u8>, ImageError> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut flags = nix::fcntl::OFlag::O_NONBLOCK.bits();
        if nofollow {
            flags |= nix::fcntl::OFlag::O_NOFOLLOW.bits();
        }
        opts.custom_flags(flags);
    }
    #[cfg(not(unix))]
    let _ = nofollow;
    let file = opts.open(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            return "image does not exist or is not a regular file.".to_string();
        }
        #[cfg(unix)]
        if e.raw_os_error() == Some(nix::errno::Errno::ELOOP as i32) {
            return "image does not exist or is not a regular file.".to_string();
        }
        e.to_string()
    })?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("image does not exist or is not a regular file.".to_string());
    }
    let mut data = Vec::new();
    file.take(limit.saturating_add(1))
        .read_to_end(&mut data)
        .map_err(|e| e.to_string())?;
    if data.len() as u64 > limit {
        return Err("image is too large.".to_string());
    }
    if !looks_complete(&data) {
        return Err("not a supported PNG, JPEG, GIF or WEBP image.".to_string());
    }
    Ok(data)
}

/// Percent-decode a URL path.
fn unquote(text: &str) -> Result<String, ImageError> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(v) = u8::from_str_radix(hex, 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).map_err(|_| "file URL is not valid UTF-8.".to_string())
}

/// `~` and `~/...` expansion against the current user's home.
fn expanduser(raw: &str) -> PathBuf {
    if raw == "~" {
        if let Some(home) = dirs::home_dir() {
            return home;
        }
    } else if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    }
    PathBuf::from(raw)
}

/// An absolute, symlink-resolved path (does not require the final target to exist).
///
/// Resolves component-by-component from the root so symlinks in any existing prefix are always followed before
/// applying `..` components, preventing symlink confinement bypasses via `link/missing/../target`.
pub fn resolve_path(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    let mut resolved = PathBuf::new();
    let mut existing = true;
    for comp in absolute.components() {
        match comp {
            Component::Prefix(prefix) => resolved.push(prefix.as_os_str()),
            Component::RootDir => resolved.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
                if !existing {
                    if let Ok(real) = resolved.canonicalize() {
                        resolved = real;
                        existing = true;
                    }
                }
            }
            Component::Normal(part) => {
                resolved.push(part);
                if existing {
                    match resolved.canonicalize() {
                        Ok(real) => resolved = real,
                        Err(_) => existing = false,
                    }
                }
            }
        }
    }
    resolved
}

/// Whether *root* is a strict parent of *path*.
fn is_parent(root: &Path, path: &Path) -> bool {
    path.ancestors().skip(1).any(|a| a == root)
}

fn temp_dir() -> PathBuf {
    std::env::temp_dir()
}

/// The bytes of a local image reference (a path or `file:` URL), limited to the working, attachment and temporary
/// directories.
pub fn local_data(raw: &str, workdir: &Path, home: Option<&Path>, limit: u64) -> Result<Vec<u8>, ImageError> {
    let mut raw = raw.to_string();
    if raw.get(..5).map(|p| p.eq_ignore_ascii_case("file:")).unwrap_or(false) {
        let rest = &raw[5..];
        let (netloc, path) = if let Some(after) = rest.strip_prefix("//") {
            match after.find('/') {
                Some(i) => (&after[..i], &after[i..]),
                None => (after, ""),
            }
        } else {
            ("", rest)
        };
        if !(netloc.is_empty() || netloc.eq_ignore_ascii_case("localhost")) || !path.starts_with('/') {
            return Err("not a local file URL.".to_string());
        }
        raw = unquote(path)?;
    }
    if raw.contains('\0') {
        return Err("local image path contains a NUL byte.".to_string());
    }
    let path = resolve_path(&workdir.join(expanduser(&raw)));
    let mut roots = vec![
        resolve_path(workdir),
        resolve_path(&temp_dir()),
        resolve_path(Path::new("/tmp")),
    ];
    if let Some(home) = home {
        let images = home.join("images");
        if !images.is_symlink() {
            roots.push(resolve_path(&images));
        }
    }
    if !roots.iter().any(|root| is_parent(root, &path)) {
        return Err("image is outside the working, attachment and temporary directories.".to_string());
    }
    read_image(&path, limit, true)
}

/// Store *data* under the session's image folder and return its `drakon-image:` reference.
pub fn store(home: &Path, data: &[u8]) -> Result<String, ImageError> {
    let folder = home.join(DIRECTORY);
    if let Ok(meta) = std::fs::symlink_metadata(&folder) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err("invalid image storage directory.".to_string());
        }
    }
    std::fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    let meta = std::fs::symlink_metadata(&folder).map_err(|e| e.to_string())?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err("invalid image storage directory.".to_string());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700));
    }
    let digest = sha256_hex(data);
    let target = folder.join(&digest);
    if !target.exists() {
        // Publish a complete snapshot even if a different process opens the conversation during the write.
        let seq = IMAGE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = folder.join(format!(".{digest}.{}.{seq}.tmp", std::process::id()));
        let result = (|| -> std::io::Result<()> {
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut file = opts.open(&tmp)?;
            std::io::Write::write_all(&mut file, data)?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&tmp, &target)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result.map_err(|e| e.to_string())?;
    }
    Ok(format!("{PREFIX}{digest}"))
}

/// The local reference an image block carries, if any.
fn block_url(block: &Map<String, Value>) -> Option<&str> {
    let kind = block.get("type").and_then(Value::as_str);
    match kind {
        Some("image") => {
            if let Some(source) = block.get("source").and_then(Value::as_object) {
                match source.get("type").and_then(Value::as_str) {
                    Some("base64") if truthy(source.get("data")) => return None,
                    Some("url") if truthy(source.get("url")) => return source.get("url").and_then(Value::as_str),
                    _ => {}
                }
            }
            block.get("path").and_then(Value::as_str)
        }
        Some("image_url") | Some("input_image") => {
            let mut raw = block.get("image_url");
            while let Some(Value::Object(obj)) = raw {
                raw = obj.get("url").or_else(|| obj.get("image_url"));
            }
            let text = raw.and_then(|v| v.as_str());
            text.or_else(|| block.get("path").and_then(Value::as_str))
        }
        _ => None,
    }
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Null) | None => false,
        Some(_) => true,
    }
}

/// Where the image host keeps its transcript and paths, for [`capture`] and [`outgoing`].
pub trait ImageHost {
    /// The transcript items.
    fn items(&self) -> &[Value];
    /// The session (Drakon home) directory.
    fn home(&self) -> &Path;
    /// The working directory of bash and the base for relative paths.
    fn workdir(&self) -> PathBuf;
    /// The largest image file accepted from the person's message, when configured.
    fn image_max_bytes(&self) -> Option<i64>;
    /// The provider whose native transcript format the items are in.
    fn provider_name(&self) -> &str;
}

/// Rewrite the image parts of *items* with *convert*, which returns the URL to send (None: leave the block alone) or
/// a reason it could not be used.
pub fn replace<F>(items: &[Value], provider: &str, convert: F) -> Vec<Value>
where
    F: FnMut(&str) -> Result<Option<String>, ImageError>,
{
    replace_changed(items, provider, convert).unwrap_or_else(|| items.to_vec())
}

// Most turns have no new local images. Leave the transcript borrowed unless a block actually changes.
fn replace_changed<F>(items: &[Value], provider: &str, mut convert: F) -> Option<Vec<Value>>
where
    F: FnMut(&str) -> Result<Option<String>, ImageError>,
{
    type Convert<'a> = &'a mut dyn FnMut(&str) -> Result<Option<String>, ImageError>;

    fn changed(items: &[Value], mut rewrite: impl FnMut(&Value) -> Option<Value>) -> Option<Vec<Value>> {
        let mut out = None;
        for (i, item) in items.iter().enumerate() {
            if let Some(new) = rewrite(item) {
                out.get_or_insert_with(|| items.to_vec())[i] = new;
            }
        }
        out
    }

    fn content(obj: &Map<String, Value>, provider: &str, convert: Convert<'_>) -> Option<Value> {
        let blocks = obj.get("content")?.as_array()?;
        let new = changed(blocks, |b| part(b, provider, convert))?;
        let mut out = obj.clone();
        out.insert("content".into(), Value::Array(new));
        Some(Value::Object(out))
    }

    fn part(block: &Value, provider: &str, convert: Convert<'_>) -> Option<Value> {
        let obj = block.as_object()?;
        if obj.get("type").and_then(Value::as_str) == Some("tool_result") {
            return content(obj, provider, convert);
        }
        let url = block_url(obj).filter(|url| !url.is_empty())?;
        let cache: Map<String, Value> = match obj.get("cache_control") {
            Some(v) => Map::from_iter([("cache_control".to_string(), v.clone())]),
            None => Map::new(),
        };
        let value = match convert(url) {
            Err(reason) => {
                let kind = if provider == "openai-responses" {
                    "input_text"
                } else {
                    "text"
                };
                let mut out = Map::new();
                out.insert("type".into(), json!(kind));
                out.insert("text".into(), json!(format!("[harness] image not sent: {reason}")));
                out.extend(cache);
                return Some(Value::Object(out));
            }
            Ok(None) => return None,
            Ok(Some(v)) => v,
        };
        let mut detail = obj.get("detail").cloned();
        if let Some(Value::Object(raw)) = obj.get("image_url") {
            if let Some(d) = raw.get("detail") {
                detail = Some(d.clone());
            }
        }
        let mut options = Map::new();
        if let Some(d) = detail.as_ref().and_then(Value::as_str) {
            if matches!(d, "auto" | "low" | "high") {
                options.insert("detail".into(), json!(d));
            }
        }
        let mut out = Map::new();
        if crate::providers::format_of(provider) == crate::providers::ANTHROPIC {
            out.insert("type".into(), json!("image"));
            let source = if value.starts_with(PREFIX) {
                json!({"type": "url", "url": value})
            } else if let Some(rest) = value.strip_prefix("data:") {
                let (mime, data) = rest.split_once(";base64,").unwrap_or(("", ""));
                json!({"type": "base64", "media_type": mime, "data": data})
            } else {
                json!({"type": "url", "url": value})
            };
            out.insert("source".into(), source);
            out.extend(cache);
        } else if provider == "openai-responses" {
            out.insert("type".into(), json!("input_image"));
            out.insert("image_url".into(), json!(value));
            out.extend(options);
        } else {
            out.insert("type".into(), json!("image_url"));
            let mut inner = Map::new();
            inner.insert("url".into(), json!(value));
            inner.extend(options);
            out.insert("image_url".into(), Value::Object(inner));
            out.extend(cache);
        }
        Some(Value::Object(out))
    }

    // Never interpret a path in free text, an assistant response, or a tool's arguments as an attachment.
    changed(items, |item| {
        let obj = item.as_object()?;
        if obj.get("role").and_then(Value::as_str) != Some("user") {
            return None;
        }
        content(obj, provider, &mut convert)
    })
}

/// Freeze every local image reference in the host's transcript into the session's image folder.
pub fn capture<H: ImageHost + ?Sized>(host: &H) -> Vec<Value> {
    capture_changed(host).unwrap_or_else(|| host.items().to_vec())
}

pub(crate) fn capture_changed<H: ImageHost + ?Sized>(host: &H) -> Option<Vec<Value>> {
    let workdir = host.workdir();
    let home = host.home();
    let cap = host.image_max_bytes();
    let limit = match cap {
        Some(n) if n > 0 => (n as u64).min(MAX_BYTES),
        _ => MAX_BYTES,
    };
    replace_changed(host.items(), host.provider_name(), |url| {
        let scheme = url.split_once(':').map(|(before, _)| before);
        let is_file = url.get(..5).map(|s| s.eq_ignore_ascii_case("file:")).unwrap_or(false);
        if !is_file {
            if let Some(scheme) = scheme {
                let mut chars = scheme.chars();
                let first_ok = chars.next().map(|c| c.is_ascii_alphabetic()).unwrap_or(false);
                let rest_ok = chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'));
                if first_ok && rest_ok {
                    return Ok(None);
                }
            }
        }
        // A local reference (a path or file: URL) is the only one frozen; anything with a URL scheme is sent as it is.
        let data = local_data(url, &workdir, Some(home), limit)?;
        store(home, &data).map(Some)
    })
}

/// Expand `drakon-image:` references into data URLs for a request in *provider*'s format.
pub fn outgoing<H: ImageHost + ?Sized>(host: &H, provider: &str) -> Vec<Value> {
    let home = host.home();
    let mut encoded: BTreeMap<String, String> = BTreeMap::new();
    replace(host.items(), provider, |url| {
        if !url.starts_with(PREFIX) {
            return Ok(None);
        }
        if let Some(done) = encoded.get(url) {
            return Ok(Some(done.clone()));
        }
        let digest = &url[PREFIX.len()..];
        let folder = home.join(DIRECTORY);
        let valid = digest.len() == 64 && digest.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f'));
        if !valid || folder.is_symlink() || folder.join(digest).is_symlink() {
            return Err("invalid image snapshot.".to_string());
        }
        let data = read_image(&folder.join(digest), MAX_BYTES, true)?;
        if sha256_hex(&data) != digest {
            return Err("image snapshot has changed.".to_string());
        }
        let url = format!(
            "data:{};base64,{}",
            image_mime(&data),
            base64::engine::general_purpose::STANDARD.encode(&data)
        );
        encoded.insert(format!("{PREFIX}{digest}"), url.clone());
        Ok(Some(url))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
    fn b64(text: &str) -> Vec<u8> {
        base64::engine::general_purpose::STANDARD.decode(text).unwrap()
    }

    fn full_png() -> Vec<u8> {
        b64("iVBORw0KGgoAAAANSUhEUgAAAAQAAAAECAIAAAAmkwkpAAAAEElEQVR4nGP8z4AATAxEcQAz0QEHOoQ+uAAAAABJRU5ErkJggg==")
    }

    struct Host {
        items: Vec<Value>,
        home: PathBuf,
        workdir: PathBuf,
    }

    impl ImageHost for Host {
        fn items(&self) -> &[Value] {
            &self.items
        }
        fn home(&self) -> &Path {
            &self.home
        }
        fn workdir(&self) -> PathBuf {
            self.workdir.clone()
        }
        fn image_max_bytes(&self) -> Option<i64> {
            None
        }
        fn provider_name(&self) -> &str {
            "openai-responses"
        }
    }

    fn setup() -> (tempfile::TempDir, Host) {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let work = dir.path().join("work");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&work).unwrap();
        fs::write(work.join("shot.png"), full_png()).unwrap();
        fs::write(work.join("fake.png"), b"<html>not an image</html>").unwrap();
        (
            dir,
            Host {
                items: vec![],
                home,
                workdir: work,
            },
        )
    }

    fn image_item(url: &str) -> Value {
        json!({"type": "message", "role": "user",
               "content": [{"type": "input_text", "text": "look"},
                           {"type": "input_image", "image_url": url, "detail": "high"}]})
    }

    fn damaged_images() -> Vec<(&'static str, Vec<u8>)> {
        let full = full_png();
        let mut crc = full.clone();
        let at = crc.len() - 13;
        crc[at] ^= 1;
        let jpeg = b64("/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDAAgGBgcGBQgHBwcJCQgKDBQNDAsLDBkSEw8UHRofHh0aHBwgJC4nICIsIxwcKDcpLDAxNDQ0Hyc5PTgyPC4zNDL/2wBDAQkJCQwLDBgNDRgyIRwhMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjL/wAARCAAEAAQDASIAAhEBAxEB/8QAHwAAAQUBAQEBAQEAAAAAAAAAAAECAwQFBgcICQoL/8QAtRAAAgEDAwIEAwUFBAQAAAF9AQIDAAQRBRIhMUEGE1FhByJxFDKBkaEII0KxwRVS0fAkM2JyggkKFhcYGRolJicoKSo0NTY3ODk6Q0RFRkdISUpTVFVWV1hZWmNkZWZnaGlqc3R1dnd4eXqDhIWGh4iJipKTlJWWl5iZmqKjpKWmp6ipqrKztLW2t7i5usLDxMXGx8jJytLT1NXW19jZ2uHi4+Tl5ufo6erx8vP09fb3+Pn6/8QAHwEAAwEBAQEBAQEBAQAAAAAAAAECAwQFBgcICQoL/8QAtREAAgECBAQDBAcFBAQAAQJ3AAECAxEEBSExBhJBUQdhcRMiMoEIFEKRobHBCSMzUvAVYnLRChYkNOEl8RcYGRomJygpKjU2Nzg5OkNERUZHSElKU1RVVldYWVpjZGVmZ2hpanN0dXZ3eHl6goOEhYaHiImKkpOUlZaXmJmaoqOkpaanqKmqsrO0tba3uLm6wsPExcbHyMnK0tPU1dbX2Nna4uPk5ebn6Onq8vP09fb3+Pn6/9oADAMBAAIRAxEAPwDi6KKK+ZP3E//Z");
        let gif = b64("R0lGODdhBAAEAIEAAP8AAAAAAAAAAAAAACwAAAAABAAEAAAICQABCBxIsCCAgAA7");
        let webp = b64("UklGRjwAAABXRUJQVlA4IDAAAADQAQCdASoEAAQAAUAmJaACdLoB+AADsAD+8ut//NgVzXPv9//S4P0uD9Lg/9KQAAA=");
        vec![
            ("header", full[..8].to_vec()),
            ("png", full[..full.len() - 1].to_vec()),
            ("png-crc", crc),
            ("jpeg", jpeg[..jpeg.len() - 2].to_vec()),
            ("gif", gif[..gif.len() - 1].to_vec()),
            ("webp", webp[..webp.len() - 1].to_vec()),
        ]
    }

    #[test]
    fn crc32_matches_the_published_check_value() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn damaged_local_images_are_rejected_not_frozen() {
        let (dir, mut host) = setup();
        let work = dir.path().join("work");
        fs::write(work.join("good.png"), full_png()).unwrap();
        for (name, damaged) in damaged_images() {
            fs::write(work.join("partial"), &damaged).unwrap();
            host.items = vec![json!({"type": "message", "role": "user", "content": [
                {"type": "input_text", "text": "inspect"},
                {"type": "input_image", "image_url": "partial", "detail": "low"},
                {"type": "input_image", "image_url": "good.png", "detail": "low"}]})];
            let frozen = capture(&host);
            let parts = frozen[0]["content"].as_array().unwrap();
            assert_eq!(parts[1]["type"], "input_text", "{name}");
            assert!(parts[1]["text"].as_str().unwrap().contains("image not sent"), "{name}");
            assert_eq!(parts[2]["type"], "input_image", "{name}");
            assert!(parts[2]["image_url"].as_str().unwrap().starts_with(PREFIX), "{name}");
        }
        let blobs: Vec<Vec<u8>> = fs::read_dir(host.home.join(DIRECTORY))
            .unwrap()
            .map(|e| fs::read(e.unwrap().path()).unwrap())
            .collect();
        assert_eq!(blobs, vec![full_png()]);
    }

    #[test]
    fn an_old_snapshot_of_an_incomplete_png_is_skipped_on_outgoing() {
        let (_dir, mut host) = setup();
        let full = full_png();
        let damaged = &full[..8];
        let digest = sha256_hex(damaged);
        fs::create_dir_all(host.home.join(DIRECTORY)).unwrap();
        fs::write(host.home.join(DIRECTORY).join(&digest), damaged).unwrap();
        host.items = vec![image_item(&format!("{PREFIX}{digest}"))];
        let sent = outgoing(&host, "openai-responses");
        assert_eq!(sent[0]["content"][1]["type"], "input_text");
        assert!(sent[0]["content"][1]["text"]
            .as_str()
            .unwrap()
            .contains("image not sent"));
    }

    #[test]
    fn mime_is_sniffed_not_guessed() {
        assert_eq!(image_mime(PNG), "image/png");
        assert_eq!(image_mime(b"\xff\xd8\xff\xe0"), "image/jpeg");
        assert_eq!(image_mime(b"GIF89a..."), "image/gif");
        assert_eq!(image_mime(b"RIFF1234WEBPxx"), "image/webp");
        assert_eq!(image_mime(b"RIFF1234WAVE"), "");
        assert_eq!(image_mime(b""), "");
    }

    #[test]
    fn text_and_already_frozen_images_need_no_replacement() {
        let (_dir, mut host) = setup();
        host.items = vec![
            json!({"role":"user", "content":[{"type":"input_text", "text":"hello"}]}),
            image_item("https://example.org/image.png"),
            image_item("drakon-image:already-frozen"),
            json!({"role":"assistant", "content":[{"type":"input_image", "path":"missing.png"}]}),
        ];
        assert!(capture_changed(&host).is_none());
        host.items.push(image_item("missing.png"));
        let changed = capture_changed(&host).unwrap();
        assert_eq!(changed[..4], host.items[..4]);
        assert_eq!(changed[4]["content"][0]["type"], "input_text");
    }

    #[test]
    fn capture_freezes_and_outgoing_expands() {
        let (dir, mut host) = setup();
        let path = dir.path().join("work").join("shot.png");
        host.items = vec![image_item(path.to_str().unwrap())];
        let frozen = capture(&host);
        let text = serde_json::to_string(&frozen).unwrap();
        assert!(text.contains("drakon-image:"), "{text}");
        assert!(!text.contains("shot.png"));
        host.items = frozen;
        let sent = outgoing(&host, "openai-responses");
        let url = sent[0]["content"][1]["image_url"].as_str().unwrap();
        assert!(url.starts_with("data:image/png;base64,"));
        assert_eq!(sent[0]["content"][1]["detail"], "high");
        // The same snapshot twice is one stored blob.
        let blobs: Vec<_> = fs::read_dir(host.home.join(DIRECTORY)).unwrap().collect();
        assert_eq!(blobs.len(), 1);
    }

    #[test]
    fn an_image_url_block_with_no_url_sends_nothing() {
        let (dir, mut host) = setup();
        let path = dir.path().join("work").join("shot.png");
        host.items = vec![json!({"type": "message", "role": "user", "content": [
            {"type": "input_image", "image_url": "", "path": "ignored.png"},
            {"type": "input_image", "image_url": path.to_str().unwrap()}]})];
        let frozen = capture(&host);
        assert_eq!(
            frozen[0]["content"][0],
            json!({"type": "input_image", "image_url": "", "path": "ignored.png"})
        );
        assert!(frozen[0]["content"][1]["image_url"]
            .as_str()
            .unwrap()
            .starts_with(PREFIX));
    }

    #[test]
    fn a_url_with_a_scheme_is_sent_as_it_is_not_frozen() {
        let (_dir, mut host) = setup();
        host.items = vec![image_item("https://example.com/shot.png")];
        let frozen = capture(&host);
        assert_eq!(frozen, host.items);
    }

    #[test]
    fn a_bad_file_becomes_a_text_block_not_an_error() {
        let (dir, mut host) = setup();
        host.items = vec![image_item(dir.path().join("work").join("fake.png").to_str().unwrap())];
        let frozen = capture(&host);
        let part = &frozen[0]["content"][1];
        assert_eq!(part["type"], "input_text");
        assert!(part["text"]
            .as_str()
            .unwrap()
            .contains("not a supported PNG, JPEG, GIF or WEBP image."));
    }

    #[test]
    fn outside_paths_are_refused() {
        let (_dir, host) = setup();
        let err = local_data("/etc/hostname", &host.workdir, None, MAX_BYTES).unwrap_err();
        assert!(err.contains("outside the working"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn symlink_with_missing_component_and_dotdot_cannot_escape_workdir() {
        use std::os::unix::fs::symlink;
        let (_dir, host) = setup();
        let escape_root = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
        let secret = escape_root.path().join("secret.png");
        fs::write(&secret, full_png()).unwrap();
        // Symlink inside workdir pointing to the directory outside allowed roots (using a dir outside /tmp if possible,
        // or directly pointing to `/` so `escape/missing/../etc/hostname` resolves to `/etc/hostname`).
        symlink("/", host.workdir.join("escape")).unwrap();
        let resolved = resolve_path(&host.workdir.join("escape/missing/../etc/hostname"));
        // /etc is itself a link on macOS.
        assert_eq!(resolved, fs::canonicalize("/etc").unwrap().join("hostname"));
        let err = local_data("escape/missing/../etc/hostname", &host.workdir, None, MAX_BYTES).unwrap_err();
        assert!(err.contains("outside the working"), "{err}");
        // Also test escaping to an actual valid PNG outside /tmp and workdir via symlink + missing/..
        let rel_secret = secret.strip_prefix("/").unwrap();
        let attempt = format!("escape/missing/../{}", rel_secret.display());
        let err2 = local_data(&attempt, &host.workdir, None, MAX_BYTES).unwrap_err();
        assert!(err2.contains("outside the working"), "{err2}");
    }

    #[cfg(unix)]
    #[test]
    fn fifo_in_workdir_does_not_block_local_data() {
        let (_dir, host) = setup();
        let fifo = host.workdir.join("pipe.png");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();
        let err = local_data("pipe.png", &host.workdir, None, MAX_BYTES).unwrap_err();
        assert!(err.contains("not a regular file"), "{err}");
    }

    #[test]
    fn file_urls_are_local_paths() {
        let (dir, host) = setup();
        let path = dir.path().join("work").join("shot.png");
        let url = format!("file://{}", path.to_str().unwrap());
        assert_eq!(local_data(&url, &host.workdir, None, MAX_BYTES).unwrap(), full_png());
        assert!(local_data("file://example.com/etc/x", &host.workdir, None, MAX_BYTES).is_err());
        assert!(local_data("https://example.com/x.png", &host.workdir, None, MAX_BYTES).is_err());
    }

    #[test]
    fn too_large_and_nul_bytes() {
        let (_dir, host) = setup();
        let err = local_data("shot.png", &host.workdir, None, 4).unwrap_err();
        assert_eq!(err, "image is too large.");
        assert!(local_data("a\0b", &host.workdir, None, MAX_BYTES)
            .unwrap_err()
            .contains("NUL"));
    }

    #[test]
    fn outgoing_rejects_a_tampered_snapshot() {
        let (_dir, mut host) = setup();
        host.items = vec![image_item("x.png")];
        let original = full_png();
        let digest = sha256_hex(&original);
        fs::create_dir_all(host.home.join(DIRECTORY)).unwrap();
        let mut changed = original;
        changed.extend_from_slice(b"CHANGED");
        fs::write(host.home.join(DIRECTORY).join(&digest), changed).unwrap();
        host.items = vec![image_item(&format!("{PREFIX}{digest}"))];
        let sent = outgoing(&host, "openai-responses");
        assert_eq!(sent[0]["content"][1]["type"], "input_text");
        assert!(sent[0]["content"][1]["text"]
            .as_str()
            .unwrap()
            .contains("image snapshot has changed."));
    }

    #[test]
    fn anthropic_images_keep_base64_sources() {
        let (dir, mut host) = setup();
        let path = dir.path().join("work").join("shot.png");
        host.items = vec![image_item(path.to_str().unwrap())];
        host.items = capture(&host);
        let sent = outgoing(&host, "anthropic");
        let source = &sent[0]["content"][1]["source"];
        assert_eq!(source["type"], "base64");
        assert_eq!(source["media_type"], "image/png");
    }

    #[test]
    fn tool_result_contents_are_visited() {
        let (dir, mut host) = setup();
        let path = dir.path().join("work").join("shot.png");
        host.items = vec![
            json!({"type": "function_call_output", "call_id": "c1", "output": "ok"}),
            json!({"type": "message", "role": "user", "content": [
                              {"type": "tool_result", "tool_use_id": "c1", "content": [
                                  {"type": "image", "path": path.to_str().unwrap()}]}]}),
        ];
        let frozen = capture(&host);
        let text = serde_json::to_string(&frozen).unwrap();
        assert!(text.contains("drakon-image:"), "{text}");
        // The first item has no image parts and is untouched.
        assert_eq!(frozen[0], host.items[0]);
    }
}
