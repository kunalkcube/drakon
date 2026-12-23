//! Drakon domain state: sessions, settings, folder trust, connections,
//! model metadata, shadow-repo snapshots, gitflow, hooks, user commands,
//! attachments, file index/history, journal timeline, stats, and plan limits.

use thiserror::Error;

pub mod attachments;
pub mod auth;
pub mod connected;
pub mod connections;
pub mod custom;
pub mod gitflow;
pub mod home;
pub mod hooks;
pub mod inputs;
pub mod limits;
pub mod modelmetadata;
pub mod prices;
pub mod process;
pub mod providers;
pub mod safepath;
pub mod session;
pub mod snapshots;
pub mod stats;
pub mod timeline;
pub mod usercommands;

/// The catalog that `build.rs` turns into the tables of `modelmetadata`.
#[cfg(test)]
const MODEL_METADATA_JSON: &str = include_str!("../../../assets/model-metadata.json");

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("settings error: {0}")]
    Settings(String),
    #[error("snapshot error: {0}")]
    Snapshot(String),
    #[error("snapshot conflict on {paths:?}")]
    SnapshotConflict { paths: Vec<String> },
    #[error("snapshot timeout: {0}")]
    SnapshotTimeout(String),
    #[error("git error: {0}")]
    Git(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("runtime error: {0}")]
    Runtime(#[from] drakon_runtime::RuntimeError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, CoreError>;

#[cfg(test)]
pub(crate) mod test_env {
    use std::ffi::OsString;
    use std::sync::{Mutex, MutexGuard, OnceLock};

    fn env_mutex() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }

    /// Serializes process-environment mutations across tests and restores prior values on drop.
    pub(crate) struct EnvGuard {
        _lock: MutexGuard<'static, ()>,
        saved: Vec<(String, Option<OsString>)>,
    }

    impl EnvGuard {
        pub(crate) fn new() -> Self {
            Self {
                _lock: env_mutex().lock().unwrap_or_else(|e| e.into_inner()),
                saved: Vec::new(),
            }
        }

        pub(crate) fn set(&mut self, key: &str, value: &str) {
            if !self.saved.iter().any(|(k, _)| k == key) {
                self.saved.push((key.to_string(), std::env::var_os(key)));
            }
            std::env::set_var(key, value);
        }

        pub(crate) fn remove(&mut self, key: &str) {
            if !self.saved.iter().any(|(k, _)| k == key) {
                self.saved.push((key.to_string(), std::env::var_os(key)));
            }
            std::env::remove_var(key);
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (key, prev) in self.saved.iter().rev() {
                match prev {
                    Some(val) => std::env::set_var(key, val),
                    None => std::env::remove_var(key),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_metadata_valid_json() {
        let meta: serde_json::Value = serde_json::from_str(MODEL_METADATA_JSON).unwrap();
        assert!(meta.is_object());
    }
}
