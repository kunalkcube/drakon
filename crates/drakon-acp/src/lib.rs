//! Drakon ACP v1 stdio JSON-RPC server and per-session isolated MCP broker.

pub mod acp;
pub mod acp_mcp;

use thiserror::Error;

pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum AcpError {
    #[error("mcp error: {0}")]
    Mcp(#[from] drakon_mcp::McpError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, AcpError>;

/// Run the ACP v1 stdio JSON-RPC server (`drakon acp`).
pub async fn run_acp() -> Result<i32> {
    acp::run_acp_with_overrides(None).await
}

/// Run the ACP v1 stdio JSON-RPC server with CLI overrides (model, effort, provider,
/// api_base, api_key_env) applied to every session created via `session/new`.
pub async fn run_acp_with_overrides(overrides: serde_json::Map<String, serde_json::Value>) -> Result<i32> {
    acp::run_acp_with_overrides(Some(overrides)).await
}

/// Run the hidden per-session isolated ACP MCP broker (`drakon __acp_mcp__ <socket> <spec>`).
pub async fn run_acp_mcp_broker(args: &[String]) -> Result<i32> {
    acp_mcp::run_broker_cli(args).await
}
