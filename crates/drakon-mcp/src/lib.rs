//! Drakon MCP client (`drakon mcp`): stdio, persistent Unix-socket daemon,
//! and Streamable HTTP (`2025-06-18`) transports. Invoked by the model via bash;
//! never injected as model tools.

pub mod client;
pub mod daemon;
pub mod transport;

use base64::Engine as _;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{DirBuilder, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use thiserror::Error;

pub const PROTOCOL_VERSION: &str = "2025-06-18";
pub const TIMEOUT_S: f64 = 120.0;
pub const DAEMON_IDLE_S: f64 = 300.0;
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Upper cap for timeout values converted into [`Duration`] (1 year, safely below `Duration::MAX`).
pub(crate) const MAX_TIMEOUT_S: f64 = 365.0 * 24.0 * 3600.0;

/// Sanitize a floating-point timeout in seconds, falling back to `fallback` if non-finite or
/// non-positive, and clamping to [`MAX_TIMEOUT_S`] so `Duration::from_secs_f64` never panics.
pub(crate) fn sanitize_timeout(secs: f64, fallback: f64) -> f64 {
    let fb = if fallback.is_finite() && fallback > 0.0 {
        fallback.min(MAX_TIMEOUT_S)
    } else {
        TIMEOUT_S
    };
    if secs.is_finite() && secs > 0.0 {
        secs.min(MAX_TIMEOUT_S)
    } else {
        fb
    }
}

/// Safely convert a timeout in seconds into a [`Duration`], rejecting/replacing `NaN`, `±inf`,
/// non-positive, or overflow values and clamping to at least `min`.
pub(crate) fn safe_duration(secs: f64, fallback: f64, min: f64) -> Duration {
    let min_clean = if min.is_finite() && min >= 0.0 {
        min.min(MAX_TIMEOUT_S)
    } else {
        0.001
    };
    let s = sanitize_timeout(secs, fallback).max(min_clean);
    Duration::from_secs_f64(s)
}

#[derive(Debug, Error)]
pub enum McpError {
    #[error("{0}")]
    Protocol(String),
    #[error("{0}")]
    Transport(String),
    #[error("{0}")]
    Config(String),
    #[error("{0}")]
    Timeout(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, McpError>;

pub use client::McpClient;
pub use daemon::{
    bind_private_socket, read_bounded_line, serve_daemon, sock_call, socket_path, BoundedLine, PersistentClient,
};
pub use transport::{HttpTransport, StdioTransport};

/// Configuration spec for a single MCP server under `"mcp_servers"`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ServerSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub persistent: bool,
    /// Internal flag: skip `${ENV}` expansion (e.g. for ACP-provided literal specs).
    #[serde(rename = "_literal", default, skip_serializing_if = "is_false")]
    pub literal: bool,
    /// Internal flag: route calls to an ACP per-session Unix socket broker.
    #[serde(rename = "_acp_socket", default, skip_serializing_if = "Option::is_none")]
    pub acp_socket: Option<String>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

impl ServerSpec {
    pub fn from_value(v: &Value) -> Option<Self> {
        let obj = v.as_object()?;
        let command = obj.get("command").and_then(value_to_nonempty_string);
        let url = obj.get("url").and_then(value_to_nonempty_string);
        let acp_socket = obj.get("_acp_socket").and_then(value_to_nonempty_string);
        if command.is_none() && url.is_none() && acp_socket.is_none() {
            return None;
        }
        let args = obj
            .get("args")
            .and_then(|a| a.as_array())
            .map(|arr| arr.iter().map(json_scalar_to_string).collect())
            .unwrap_or_default();
        let env = obj
            .get("env")
            .and_then(|e| e.as_object())
            .map(|m| m.iter().map(|(k, v)| (k.clone(), json_scalar_to_string(v))).collect())
            .unwrap_or_default();
        let headers = obj
            .get("headers")
            .and_then(|h| h.as_object())
            .map(|m| m.iter().map(|(k, v)| (k.clone(), json_scalar_to_string(v))).collect())
            .unwrap_or_default();
        let cwd = obj.get("cwd").and_then(value_to_nonempty_string);
        let persistent = obj.get("persistent").and_then(|p| p.as_bool()).unwrap_or(false);
        let literal = obj.get("_literal").and_then(|p| p.as_bool()).unwrap_or(false);
        Some(Self {
            command,
            args,
            env,
            cwd,
            url,
            headers,
            persistent,
            literal,
            acp_socket,
        })
    }

    pub fn is_http(&self) -> bool {
        self.url.as_deref().is_some_and(|u| !u.is_empty())
    }
}

fn value_to_nonempty_string(v: &Value) -> Option<String> {
    if v.is_null() {
        return None;
    }
    let s = json_scalar_to_string(v);
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

fn json_scalar_to_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Null => "None".to_string(),
        other => other.to_string(),
    }
}

/// Resolve `$DRAKON_HOME` or `~/.drakon`.
pub fn drakon_home() -> PathBuf {
    if let Ok(val) = std::env::var("DRAKON_HOME") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")).join(".drakon")
}

/// Expand `${NAME}` from the process environment; unset variables expand to empty string.
pub fn expand(value: &str) -> String {
    expand_with(value, |name| std::env::var(name).ok())
}

pub(crate) fn expand_with<F>(value: &str, lookup: F) -> String
where
    F: Fn(&str) -> Option<String>,
{
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}").expect("valid regex"));
    re.replace_all(value, |caps: &regex::Captures<'_>| lookup(&caps[1]).unwrap_or_default())
        .into_owned()
}

/// Extract valid MCP server specs from a Drakon `config.json` settings object.
pub fn servers(settings: &Value) -> BTreeMap<String, ServerSpec> {
    let mut out = BTreeMap::new();
    let Some(found) = settings.get("mcp_servers").and_then(|v| v.as_object()) else {
        return out;
    };
    for (k, v) in found {
        if let Some(spec) = ServerSpec::from_value(v) {
            out.insert(k.clone(), spec);
        }
    }
    out
}

/// Human-readable one-line description of an MCP server spec.
pub fn describe(spec: &ServerSpec) -> String {
    if let Some(url) = &spec.url {
        if !url.is_empty() {
            return url.clone();
        }
    }
    let mut parts = Vec::with_capacity(1 + spec.args.len());
    if let Some(cmd) = &spec.command {
        parts.push(cmd.as_str());
    }
    for arg in &spec.args {
        parts.push(arg.as_str());
    }
    parts.join(" ")
}

/// Atomically create a randomized `0700` directory under the system temp dir so saved binary
/// payloads are never exposed to other local users or vulnerable to predictable-path symlink races.
fn create_private_temp_dir() -> std::io::Result<PathBuf> {
    let base = std::env::temp_dir();
    let mut builder = DirBuilder::new();
    builder.mode(0o700);
    for _ in 0..32 {
        let candidate = base.join(format!("drakon-mcp-{}", random_hex_128()));
        match builder.create(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not create a unique private temporary directory",
    ))
}

fn random_hex_128() -> String {
    let mut buf = [0u8; 16];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        if f.read_exact(&mut buf).is_ok() {
            return hex::encode(buf);
        }
    }
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut hasher = Sha256::new();
    hasher.update(std::process::id().to_le_bytes());
    hasher.update(n.to_le_bytes());
    hasher.update(nanos.to_le_bytes());
    let digest = hasher.finalize();
    hex::encode(&digest[..16])
}

/// Format an MCP `tools/call` result as text, saving binary image/audio payloads to disk
/// with sanitized extensions matching `^[a-z0-9]{1,10}$`.
pub fn result_text(result: &Value, save_dir: Option<&Path>) -> String {
    static SAFE_EXT: OnceLock<Regex> = OnceLock::new();
    let safe_ext = SAFE_EXT.get_or_init(|| Regex::new(r"^[a-z0-9]{1,10}$").expect("valid regex"));

    let mut out: Vec<String> = Vec::new();
    let mut temp_dir_created: Option<PathBuf> = None;

    if let Some(parts) = result.get("content").and_then(|c| c.as_array()) {
        for part in parts {
            let Some(obj) = part.as_object() else {
                continue;
            };
            let kind = obj.get("type").and_then(|k| k.as_str()).unwrap_or("");
            if kind == "text" {
                let text = obj.get("text").map(json_scalar_to_string).unwrap_or_default();
                out.push(text);
            } else if (kind == "image" || kind == "audio")
                && obj.get("data").and_then(|d| d.as_str()).is_some_and(|s| !s.is_empty())
            {
                let mime = obj
                    .get("mimeType")
                    .and_then(|m| m.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("application/octet-stream");
                let subtype = mime.split_once('/').map_or(mime, |(_, s)| s);
                let raw_ext = subtype
                    .split(['+', ';'])
                    .next()
                    .unwrap_or(subtype)
                    .trim()
                    .to_ascii_lowercase();
                let ext = if safe_ext.is_match(&raw_ext) {
                    raw_ext.as_str()
                } else {
                    "bin"
                };

                let folder = if let Some(dir) = save_dir {
                    dir.to_path_buf()
                } else {
                    if temp_dir_created.is_none() {
                        match create_private_temp_dir() {
                            Ok(tmp) => temp_dir_created = Some(tmp),
                            Err(e) => {
                                out.push(format!("[{kind} ({mime}) could not be saved: {e}]"));
                                continue;
                            }
                        }
                    }
                    temp_dir_created.clone().unwrap()
                };
                let path = folder.join(format!("{kind}-{}.{ext}", out.len() + 1));
                let data_b64 = obj.get("data").and_then(|d| d.as_str()).unwrap_or("");
                let cleaned: String = data_b64.chars().filter(|c| !c.is_whitespace()).collect();
                match base64::engine::general_purpose::STANDARD.decode(&cleaned) {
                    Ok(bytes) => {
                        let write_res = OpenOptions::new()
                            .write(true)
                            .create(true)
                            .truncate(true)
                            .mode(0o600)
                            .open(&path)
                            .and_then(|mut f| f.write_all(&bytes));
                        match write_res {
                            Ok(()) => out.push(format!("[{kind} ({mime}) saved to {}]", path.display())),
                            Err(e) => {
                                out.push(format!("[{kind} ({mime}) could not be saved: {e}]"));
                            }
                        }
                    }
                    Err(e) => {
                        out.push(format!("[{kind} ({mime}) could not be saved: {e}]"));
                    }
                }
            } else if kind == "resource" {
                if let Some(res) = obj.get("resource").and_then(|r| r.as_object()) {
                    if let Some(t) = res.get("text").filter(|v| !v.is_null()) {
                        out.push(json_scalar_to_string(t));
                    } else {
                        let uri = res
                            .get("uri")
                            .map(json_scalar_to_string)
                            .unwrap_or_else(|| "None".to_string());
                        out.push(format!("[resource {uri}]"));
                    }
                } else {
                    out.push(serde_json::to_string(part).unwrap_or_default());
                }
            } else if kind == "resource_link" {
                let uri = obj
                    .get("uri")
                    .map(json_scalar_to_string)
                    .unwrap_or_else(|| "None".to_string());
                out.push(format!("[resource {uri}]"));
            } else {
                out.push(python_json(part));
            }
        }
    }

    if out.is_empty() {
        if let Some(sc) = result.get("structuredContent").filter(|v| !v.is_null()) {
            out.push(python_json(sc));
        }
    }

    out.join("\n")
}

/// Python's `json.dumps(value, ensure_ascii=False, indent=1)`: the shape of a value shown to the model, with
/// non-ASCII text kept as it is and a one-space indent.
pub(crate) fn python_json(value: &Value) -> String {
    fn quote(text: &str, out: &mut String) {
        out.push('"');
        for ch in text.chars() {
            match ch {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\u{08}' => out.push_str("\\b"),
                '\u{0c}' => out.push_str("\\f"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
                c => out.push(c),
            }
        }
        out.push('"');
    }
    fn go(value: &Value, level: usize, out: &mut String) {
        let pad = |n: usize, out: &mut String| {
            for _ in 0..n {
                out.push(' ');
            }
        };
        match value {
            Value::Null => out.push_str("null"),
            Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Value::Number(n) => out.push_str(&n.to_string()),
            Value::String(s) => quote(s, out),
            Value::Array(items) => {
                if items.is_empty() {
                    out.push_str("[]");
                    return;
                }
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push('\n');
                    pad(level + 1, out);
                    go(item, level + 1, out);
                }
                out.push('\n');
                pad(level, out);
                out.push(']');
            }
            Value::Object(map) => {
                if map.is_empty() {
                    out.push_str("{}");
                    return;
                }
                out.push('{');
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                for (i, key) in keys.into_iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push('\n');
                    pad(level + 1, out);
                    quote(key, out);
                    out.push_str(": ");
                    go(&map[key], level + 1, out);
                }
                out.push('\n');
                pad(level, out);
                out.push('}');
            }
        }
    }
    let mut out = String::new();
    go(value, 0, &mut out);
    out
}

/// High-level enum wrapping either a direct `McpClient` or a `PersistentClient` (or ACP socket proxy).
pub enum OpenClient {
    Direct(McpClient),
    Persistent(PersistentClient),
    SocketProxy {
        socket: PathBuf,
        name: String,
        timeout: f64,
    },
}

impl OpenClient {
    /// Open an MCP client according to `spec`: ACP socket proxy, persistent Unix-socket daemon,
    /// or direct stdio/HTTP client.
    pub async fn connect(name: &str, spec: &ServerSpec, timeout: f64) -> Result<Self> {
        let timeout = sanitize_timeout(timeout, TIMEOUT_S);
        if let Some(sock) = &spec.acp_socket {
            return Ok(Self::SocketProxy {
                socket: PathBuf::from(sock),
                name: name.to_string(),
                timeout,
            });
        }
        if spec.persistent && !spec.is_http() {
            let mut pc = PersistentClient::new(name, spec.clone(), timeout)?;
            pc.ensure().await?;
            return Ok(Self::Persistent(pc));
        }
        let client = McpClient::connect(name, spec, timeout).await?;
        Ok(Self::Direct(client))
    }

    pub async fn tools(&mut self) -> Result<Vec<Value>> {
        match self {
            Self::Direct(c) => c.tools().await,
            Self::Persistent(p) => p.tools().await,
            Self::SocketProxy { socket, name, timeout } => {
                let req = serde_json::json!({
                    "op": "tools",
                    "server": name,
                    "timeout": timeout,
                });
                let data = sock_call(socket, &req, *timeout).await?;
                Ok(data
                    .get("tools")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default())
            }
        }
    }

    pub async fn call(&mut self, tool: &str, arguments: Map<String, Value>) -> Result<Value> {
        match self {
            Self::Direct(c) => c.call(tool, arguments).await,
            Self::Persistent(p) => p.call(tool, arguments).await,
            Self::SocketProxy { socket, name, timeout } => {
                let req = serde_json::json!({
                    "op": "call",
                    "server": name,
                    "tool": tool,
                    "arguments": arguments,
                    "timeout": timeout,
                });
                let data = sock_call(socket, &req, *timeout).await?;
                Ok(data.get("result").cloned().unwrap_or_else(|| Value::Object(Map::new())))
            }
        }
    }

    pub async fn close(self) {
        if let Self::Direct(c) = self {
            c.close().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn safe_duration_handles_non_finite_and_out_of_range_values() {
        assert_eq!(safe_duration(f64::NAN, 10.0, 0.001), Duration::from_secs(10));
        assert_eq!(safe_duration(f64::INFINITY, 10.0, 0.001), Duration::from_secs(10));
        assert_eq!(safe_duration(f64::NEG_INFINITY, 10.0, 0.001), Duration::from_secs(10));
        assert_eq!(safe_duration(0.0, 10.0, 0.001), Duration::from_secs(10));
        assert_eq!(safe_duration(-5.0, 10.0, 0.001), Duration::from_secs(10));
        assert_eq!(
            safe_duration(f64::MAX, 10.0, 0.001),
            Duration::from_secs_f64(MAX_TIMEOUT_S)
        );
        assert_eq!(safe_duration(0.0001, 10.0, 0.05), Duration::from_secs_f64(0.05));
        assert_eq!(
            safe_duration(f64::NAN, f64::NAN, f64::NAN),
            Duration::from_secs_f64(TIMEOUT_S)
        );
    }

    #[test]
    fn expand_env_vars_and_missing_vars() {
        let out = expand_with("Bearer ${TOKEN}-${MISSING}_${OTHER_1}", |k| match k {
            "TOKEN" => Some("secret123".to_string()),
            "OTHER_1" => Some("ok".to_string()),
            _ => None,
        });
        assert_eq!(out, "Bearer secret123-_ok");
    }

    #[test]
    fn servers_and_describe_filter_invalid() {
        let cfg = json!({
            "mcp_servers": {
                "files": {"command": "npx", "args": ["-y", "srv"], "env": {"K": "${V}"}},
                "docs": {"url": "https://example.com/mcp", "headers": {"Authorization": "Bearer ${T}"}},
                "broken": {"args": ["only-args"]},
                "not_obj": "bad"
            }
        });
        let found = servers(&cfg);
        assert_eq!(found.len(), 2);
        assert_eq!(describe(&found["files"]), "npx -y srv");
        assert_eq!(describe(&found["docs"]), "https://example.com/mcp");
    }

    #[test]
    fn an_error_shows_its_own_words() {
        // The CLI prints "server: {err}", so the message must read like Python's McpError text.
        assert_eq!(
            McpError::Transport("could not start `nope` (x)".into()).to_string(),
            "could not start `nope` (x)"
        );
        assert_eq!(
            McpError::Timeout("no answer from the server in 0.5 seconds".into()).to_string(),
            "no answer from the server in 0.5 seconds"
        );
        assert_eq!(
            McpError::Protocol("the server's answer did not hold the reply that was asked for".into()).to_string(),
            "the server's answer did not hold the reply that was asked for"
        );
        assert_eq!(
            McpError::Config("timeout must be a positive finite number".into()).to_string(),
            "timeout must be a positive finite number"
        );
    }

    #[test]
    fn non_scalar_json_reads_as_python_str() {
        assert_eq!(json_scalar_to_string(&json!(true)), "True");
        assert_eq!(json_scalar_to_string(&json!(false)), "False");
        assert_eq!(json_scalar_to_string(&json!(null)), "None");
        assert_eq!(json_scalar_to_string(&json!(12)), "12");
        assert_eq!(json_scalar_to_string(&json!("12")), "12");
    }

    #[test]
    fn structured_content_matches_python_indent() {
        assert_eq!(
            result_text(&json!({"content": [], "structuredContent": {"n": 1}}), None),
            "{\n \"n\": 1\n}"
        );
        let nested = json!({"a": [1, 2], "b": {"c": "x"}, "e": {}, "f": []});
        assert_eq!(
            result_text(&json!({"structuredContent": nested}), None),
            "{\n \"a\": [\n  1,\n  2\n ],\n \"b\": {\n  \"c\": \"x\"\n },\n \"e\": {},\n \"f\": []\n}"
        );
        assert_eq!(result_text(&json!({"structuredContent": {}}), None), "{}");
    }

    #[test]
    fn result_text_sanitizes_media_extensions_and_formats_resources() {
        let dir = tempfile::tempdir().unwrap();
        let b64 = base64::engine::general_purpose::STANDARD.encode(b"PNGDATA");
        let res = json!({
            "content": [
                {"type": "text", "text": "hello"},
                {"type": "image", "mimeType": "image/png; charset=binary", "data": b64},
                {"type": "image", "mimeType": "image/../../evil", "data": b64},
                {"type": "audio", "mimeType": "audio/svg+xml", "data": b64},
                {"type": "resource", "resource": {"uri": "file:///a", "text": "res-body"}},
                {"type": "resource_link", "uri": "file:///b"}
            ]
        });
        let text = result_text(&res, Some(dir.path()));
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "hello");
        assert!(lines[1].ends_with("image-2.png]"));
        assert!(lines[2].ends_with("image-3.bin]"));
        assert!(lines[3].ends_with("audio-4.svg]"));
        assert_eq!(lines[4], "res-body");
        assert_eq!(lines[5], "[resource file:///b]");
        assert_eq!(std::fs::read(dir.path().join("image-2.png")).unwrap(), b"PNGDATA");
        assert_eq!(std::fs::read(dir.path().join("image-3.bin")).unwrap(), b"PNGDATA");
    }

    #[test]
    fn result_text_creates_private_randomized_temp_dir() {
        let b64 = base64::engine::general_purpose::STANDARD.encode(b"SECRET");
        let res = json!({
            "content": [
                {"type": "image", "mimeType": "image/png", "data": b64}
            ]
        });
        let text = result_text(&res, None);
        let prefix = "[image (image/png) saved to ";
        let saved = text
            .strip_prefix(prefix)
            .and_then(|s| s.strip_suffix(']'))
            .expect("saved path");
        let file_path = Path::new(saved);
        let dir_path = file_path.parent().expect("parent dir");
        let dir_meta = std::fs::symlink_metadata(dir_path).unwrap();
        assert_eq!(dir_meta.permissions().mode() & 0o777, 0o700);
        let file_meta = std::fs::symlink_metadata(file_path).unwrap();
        assert_eq!(file_meta.permissions().mode() & 0o777, 0o600);
        let _ = std::fs::remove_dir_all(dir_path);
    }
}
