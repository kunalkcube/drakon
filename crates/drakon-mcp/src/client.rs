//! MCP protocol client: initialize handshake, server-initiated request replies,
//! bounded tools/list pagination, and tools/call.

use crate::transport::{HttpTransport, StdioTransport};
use crate::{safe_duration, sanitize_timeout, McpError, Result, ServerSpec, PROTOCOL_VERSION, TIMEOUT_S, VERSION};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

const MAX_TOOL_PAGES: usize = 50;

pub enum Transport {
    Stdio(StdioTransport),
    Http(HttpTransport),
}

impl Transport {
    pub fn alive(&mut self) -> bool {
        match self {
            Self::Stdio(s) => s.alive(),
            Self::Http(_) => true,
        }
    }

    pub(crate) fn broken_flag(&self) -> Option<Arc<AtomicBool>> {
        match self {
            Self::Stdio(s) => Some(s.broken_flag()),
            Self::Http(_) => None,
        }
    }

    pub(crate) fn child_pid(&self) -> Option<u32> {
        match self {
            Self::Stdio(s) => s.child_pid(),
            Self::Http(_) => None,
        }
    }

    pub fn set_timeout(&mut self, timeout_s: f64) {
        let clean = sanitize_timeout(timeout_s, TIMEOUT_S);
        if let Self::Http(h) = self {
            h.timeout_s = clean;
        }
    }

    pub async fn send(&mut self, msg: &Value) -> Result<()> {
        match self {
            Self::Stdio(s) => s.send(msg).await,
            Self::Http(h) => h.send(msg).await,
        }
    }

    pub(crate) async fn send_until(&mut self, msg: &Value, deadline: tokio::time::Instant) -> Result<()> {
        match self {
            Self::Stdio(s) => s.send_until(msg, deadline).await,
            Self::Http(h) => h.send_until(msg, deadline).await,
        }
    }

    pub async fn receive(&mut self, timeout_s: f64) -> Result<Value> {
        let clean = sanitize_timeout(timeout_s, TIMEOUT_S);
        let deadline = tokio::time::Instant::now() + safe_duration(clean, TIMEOUT_S, 0.001);
        self.receive_until(deadline, clean).await
    }

    pub(crate) async fn receive_until(
        &mut self,
        deadline: tokio::time::Instant,
        display_timeout_s: f64,
    ) -> Result<Value> {
        match self {
            Self::Stdio(s) => s.receive_until(deadline, display_timeout_s).await,
            Self::Http(h) => h.receive_until(deadline).await,
        }
    }

    pub(crate) fn finish_request(&mut self) {
        if let Self::Http(h) = self {
            h.finish_request();
        }
    }

    pub async fn close(self) {
        if let Self::Stdio(s) = self {
            s.close().await;
        }
    }
}

/// Active MCP protocol session.
pub struct McpClient {
    pub name: String,
    pub timeout_s: f64,
    next_id: u64,
    transport: Transport,
}

impl McpClient {
    /// Open transport and perform the MCP `initialize` → `notifications/initialized` handshake.
    pub async fn connect(name: &str, spec: &ServerSpec, timeout_s: f64) -> Result<Self> {
        let timeout_s = sanitize_timeout(timeout_s, TIMEOUT_S);
        let transport = if spec.is_http() {
            Transport::Http(HttpTransport::new(spec, timeout_s)?)
        } else {
            Transport::Stdio(StdioTransport::spawn(spec)?)
        };
        let mut client = Self {
            name: name.to_string(),
            timeout_s,
            next_id: 0,
            transport,
        };
        let init_res = client
            .request(
                "initialize",
                Some(json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": {"name": "drakon", "version": VERSION},
                })),
            )
            .await;
        match init_res {
            Ok(hello) => {
                if let Transport::Http(h) = &mut client.transport {
                    let negotiated = hello
                        .get("protocolVersion")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or(PROTOCOL_VERSION);
                    h.version = Some(negotiated.to_string());
                }
                let notif_deadline = tokio::time::Instant::now() + safe_duration(timeout_s, TIMEOUT_S, 0.001);
                if let Err(e) = client
                    .transport
                    .send_until(
                        &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
                        notif_deadline,
                    )
                    .await
                {
                    client.close().await;
                    return Err(e);
                }
                Ok(client)
            }
            Err(e) => {
                client.close().await;
                Err(e)
            }
        }
    }

    pub fn set_timeout(&mut self, timeout_s: f64) {
        let clean = sanitize_timeout(timeout_s, TIMEOUT_S);
        self.timeout_s = clean;
        self.transport.set_timeout(clean);
    }

    pub fn alive(&mut self) -> bool {
        self.transport.alive()
    }

    pub(crate) fn broken_flag(&self) -> Option<Arc<AtomicBool>> {
        self.transport.broken_flag()
    }

    pub(crate) fn child_pid(&self) -> Option<u32> {
        self.transport.child_pid()
    }

    /// Send a JSON-RPC request and wait for its matching response, answering any interleaved
    /// server-initiated requests (`ping` → `{}`, others → `-32601`).
    pub async fn request(&mut self, method: &str, params: Option<Value>) -> Result<Value> {
        self.next_id += 1;
        let wanted = json!(self.next_id);
        let mut req = Map::new();
        req.insert("jsonrpc".into(), json!("2.0"));
        req.insert("id".into(), wanted.clone());
        req.insert("method".into(), json!(method));
        if let Some(p) = params {
            if !p.is_null() {
                req.insert("params".into(), p);
            }
        }

        let display_timeout = sanitize_timeout(self.timeout_s, TIMEOUT_S);
        let deadline = tokio::time::Instant::now() + safe_duration(display_timeout, TIMEOUT_S, 0.001);
        self.transport.send_until(&Value::Object(req), deadline).await?;

        let result = loop {
            let message = match self.transport.receive_until(deadline, display_timeout).await {
                Ok(m) => m,
                Err(e) => break Err(e),
            };
            if let Some(srv_method) = message.get("method").and_then(|m| m.as_str()) {
                if let Some(req_id) = message.get("id") {
                    let reply = if srv_method == "ping" {
                        json!({"jsonrpc": "2.0", "id": req_id, "result": {}})
                    } else {
                        json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "error": {"code": -32601, "message": "not supported by this client"}
                        })
                    };
                    if let Err(e) = self.transport.send_until(&reply, deadline).await {
                        break Err(e);
                    }
                }
                continue;
            }
            if message.get("id") != Some(&wanted) {
                continue;
            }
            if let Some(err) = message.get("error").filter(|v| !v.is_null()) {
                let msg = err
                    .get("message")
                    .and_then(|m| m.as_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| err.to_string());
                break Err(McpError::Protocol(msg));
            }
            let result = message.get("result").cloned().unwrap_or_else(|| json!({}));
            break Ok(if result.is_object() { result } else { json!({}) });
        };

        self.transport.finish_request();
        result
    }

    /// List all tools across up to 50 pages, validating cursor type and uniqueness.
    pub async fn tools(&mut self) -> Result<Vec<Value>> {
        let mut found: Vec<Value> = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen_cursors: HashSet<String> = HashSet::new();

        for _ in 0..MAX_TOOL_PAGES {
            let params = cursor.as_ref().map(|c| json!({"cursor": c}));
            let page = self.request("tools/list", params).await?;
            if let Some(tools) = page.get("tools").and_then(|t| t.as_array()) {
                for t in tools {
                    if t.is_object() && t.get("name").and_then(|n| n.as_str()).is_some_and(|s| !s.is_empty()) {
                        found.push(t.clone());
                    }
                }
            }
            match page.get("nextCursor") {
                None | Some(Value::Null) => return Ok(found),
                Some(Value::String(s)) if s.is_empty() => return Ok(found),
                Some(Value::String(s)) => {
                    if !seen_cursors.insert(s.clone()) {
                        return Err(McpError::Protocol(
                            "the server returned an invalid or repeated tools/list cursor".into(),
                        ));
                    }
                    cursor = Some(s.clone());
                }
                Some(_) => {
                    return Err(McpError::Protocol(
                        "the server returned an invalid or repeated tools/list cursor".into(),
                    ));
                }
            }
        }

        Err(McpError::Protocol(
            "the server's tool list exceeded 50 pages; the list is incomplete".into(),
        ))
    }

    pub async fn call(&mut self, tool: &str, arguments: Map<String, Value>) -> Result<Value> {
        self.request("tools/call", Some(json!({"name": tool, "arguments": arguments})))
            .await
    }

    pub async fn close(self) {
        self.transport.close().await;
    }
}
