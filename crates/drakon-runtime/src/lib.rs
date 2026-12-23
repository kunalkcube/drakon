//! Drakon core agent runtime: agent loop, wire providers, auth, compaction,
//! call trace, image blobs, progress reminders, and shell environment filtering.

pub mod agent;
pub mod auth;
pub mod auth_jwt;
pub mod calltrace;
pub mod compaction;
pub mod imagefiles;
pub mod leash;
pub mod progress;
pub mod providers;
pub mod providers_anthropic;
pub mod providers_chat;
pub mod providers_claude;
pub mod providers_responses;
mod readyshell;
pub mod shellenv;
mod support;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;
use thiserror::Error;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// System prompt shared with the repository's `prompt.md`.
pub const DEFAULT_PROMPT: &str = include_str!("../../../assets/prompt.md");

/// Wire protocol family for a Drakon model provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ProviderKind {
    #[serde(rename = "openai-responses")]
    Responses,
    #[serde(rename = "openai-chat")]
    Chat,
    #[serde(rename = "anthropic")]
    Anthropic,
    /// Claude on the person's own plan, through their `claude` program.
    #[serde(rename = "claude-agent")]
    ClaudeAgent,
}

impl ProviderKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Responses => "openai-responses",
            Self::Chat => "openai-chat",
            Self::Anthropic => "anthropic",
            Self::ClaudeAgent => "claude-agent",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "openai-responses" => Some(Self::Responses),
            "openai-chat" => Some(Self::Chat),
            "anthropic" => Some(Self::Anthropic),
            "claude-agent" => Some(Self::ClaudeAgent),
            _ => None,
        }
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

/// Core error type for the agent runtime.
#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("session is busy in another process")]
    SessionBusy,
    #[error("turn cancelled")]
    Cancelled,
    #[error("authentication required: {0}")]
    NeedLogin(String),
    #[error("model error (status={status:?}, code={code:?}): {message}")]
    Model {
        status: Option<u16>,
        code: Option<String>,
        message: String,
        retryable: bool,
        retried_s: f64,
    },
    #[error("config error: {0}")]
    Config(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, RuntimeError>;

/// Structured observer event emitted by the runtime during a turn.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeEvent {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(flatten)]
    pub data: serde_json::Map<String, Value>,
}

impl RuntimeEvent {
    pub fn new(kind: impl Into<String>, data: serde_json::Map<String, Value>) -> Self {
        Self {
            kind: kind.into(),
            data,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_and_prompt_loaded() {
        assert_eq!(VERSION, env!("CARGO_PKG_VERSION"));
        assert!(!VERSION.is_empty());
        assert!(DEFAULT_PROMPT.contains("Tool: bash."));
        assert!(DEFAULT_PROMPT.contains("{transcript_path}"));
    }
}
