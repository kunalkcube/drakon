//! Internal helpers for the controller: image encoding/decoding, value formatting,
//! bash result parsing, reasoning effort labels, and private temporary directories.

use drakon_core::home::Truthy;
use drakon_runtime::imagefiles::image_mime;
use drakon_runtime::providers::b64;
use serde_json::{json, Value};

/// Decode standard or URL-safe base64 (padding optional, whitespace ignored).
pub(crate) fn b64_decode(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut val: u32 = 0;
    let mut bits: u32 = 0;
    for byte in input.bytes() {
        let digit = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            b' ' | b'\n' | b'\r' | b'\t' => continue,
            _ => return None,
        };
        val = (val << 6) | digit as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((val >> bits) as u8);
        }
    }
    Some(out)
}

/// Decode the base64 payload of a `data:...;base64,...` URL.
pub(crate) fn decode_data_url(url: &str) -> Option<Vec<u8>> {
    let (_, payload) = url.split_once("base64,")?;
    b64_decode(payload)
}

/// An `input_image` part for raw image bytes, or `None` when the bytes are not a supported image.
pub(crate) fn image_part(data: &[u8]) -> Option<Value> {
    let mime = image_mime(data);
    if mime.is_empty() {
        return None;
    }
    Some(json!({
        "type": "input_image",
        "image_url": format!("data:{mime};base64,{}", b64(data)),
        "detail": "auto",
    }))
}

/// Truthiness of an optional JSON value.
pub(crate) fn truthy(value: Option<&Value>) -> bool {
    value.map(|v| v.is_truthy()).unwrap_or(false)
}

/// Render a JSON value into display text.
pub(crate) fn py_str(value: &Value) -> String {
    match value {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::String(s) => s.clone(),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(u) = n.as_u64() {
                u.to_string()
            } else if let Some(f) = n.as_f64() {
                if f.fract() == 0.0 && f.is_finite() && f.abs() < 1e16 {
                    format!("{f:.1}")
                } else {
                    format!("{f}")
                }
            } else {
                n.to_string()
            }
        }
        other => other.to_string(),
    }
}

/// Render an optional truthy JSON value as a string, or `""` when absent/falsy.
pub(crate) fn py_str_or_empty(value: Option<&Value>) -> String {
    match value {
        Some(v) if v.is_truthy() => py_str(v),
        _ => String::new(),
    }
}

/// Take at most `limit` Unicode scalar values.
pub(crate) fn take_chars(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_string();
    }
    match text.char_indices().nth(limit) {
        Some((idx, _)) => text[..idx].to_string(),
        None => text.to_string(),
    }
}

/// Split a bash tool result into `(output, succeeded, status)`.
pub(crate) fn bash_parts(result: &str) -> (String, bool, String) {
    // Without a newline the body is empty and the entire text is the status tail,
    // so a bare `[exit 0, 0.1s]` is still parsed as a status line.
    let (mut body, mut tail) = match result.rfind('\n') {
        Some(at) => (&result[..at], &result[at + 1..]),
        None => ("", result),
    };
    if !tail.starts_with('[') {
        body = result;
        tail = "";
    }
    let ok = tail.starts_with("[exit 0");
    let parts: Vec<&str> = if tail.is_empty() {
        vec!["not run"]
    } else {
        tail.trim_matches(['[', ']']).split(", ").collect()
    };
    let slice = if ok { parts.get(1..).unwrap_or(&[]) } else { &parts[..] };
    (body.to_string(), ok, slice.join(" · "))
}

/// A partial assistant transcript item written before a turn was interrupted, in the provider's format.
pub(crate) fn said_item(provider: &str, text: &str) -> Option<Value> {
    match drakon_runtime::providers::format_of(provider) {
        "openai-responses" => Some(json!({
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": text}],
        })),
        "openai-chat" => Some(json!({"role": "assistant", "content": text})),
        "anthropic" => Some(json!({
            "role": "assistant",
            "content": [{"type": "text", "text": text}],
        })),
        _ => None,
    }
}

/// How a reasoning effort level is labeled for a model that offers `offered`.
fn effort_label(effort: &str, offered: &[String]) -> String {
    if effort == "none" {
        return "off".into();
    }
    if offered.len() == 2 && offered[0] == "none" && offered[1] == "high" && effort == "high" {
        return "on".into();
    }
    effort.to_string()
}

/// Format offered reasoning efforts as `"low, medium or high"`.
pub(crate) fn efforts_text(offered: &[String]) -> String {
    let names: Vec<String> = offered.iter().map(|e| effort_label(e, offered)).collect();
    if names.len() == 1 {
        return names[0].clone();
    }
    if names.is_empty() {
        return String::new();
    }
    format!("{} or {}", names[..names.len() - 1].join(", "), names[names.len() - 1])
}

/// RAII temporary directory created with private (`0o700`) permissions and removed on drop.
pub(crate) struct TempDirGuard(std::path::PathBuf);

impl TempDirGuard {
    pub(crate) fn create(prefix: &str) -> std::io::Result<Self> {
        for _ in 0..8 {
            let path = std::env::temp_dir().join(format!(
                "{prefix}-{}-{}",
                std::process::id(),
                uuid::Uuid::new_v4().simple()
            ));
            let mut builder = std::fs::DirBuilder::new();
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
            "could not allocate unique temporary directory",
        ))
    }

    pub(crate) fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(crate) fn create_private_dir(path: &std::path::Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}
