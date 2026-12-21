//! `auth.json`, shared with the runtime's sign-in store: `{"active": <subject>, "accounts": {<subject>: record}}`
//! plus the API keys saved under the environment variable names they stand in for. Only the read side the domain code
//! needs lives here; signing in belongs to the runtime and the command line.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::home::{atomic_write_private, drakon_home, json_indent1, read_json, Truthy};

/// A single-read snapshot of `auth.json` for batch queries such as `connected::providers`.
pub(crate) struct AuthSnapshot {
    pub api_keys: BTreeMap<String, String>,
    pub has_login: bool,
    pub has_active: bool,
}

/// `auth.json` under a Drakon home.
#[derive(Debug, Clone)]
pub struct Store {
    root: PathBuf,
}

impl Store {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn path(&self) -> PathBuf {
        self.root.join("auth.json")
    }

    /// The file's contents, with `active` and `accounts` defaulted as the runtime does.
    pub fn load(&self) -> Value {
        let mut data = read_json(&self.path()).unwrap_or(Value::Null);
        if !data.is_object() {
            data = Value::Object(Default::default());
        }
        if let Some(obj) = data.as_object_mut() {
            obj.entry("active").or_insert(Value::Null);
            obj.entry("accounts").or_insert(Value::Object(Default::default()));
        }
        data
    }

    /// Load `auth.json` once and extract saved API keys, login readiness, and active-account presence.
    pub(crate) fn snapshot(&self) -> AuthSnapshot {
        let data = self.load();
        let active = data
            .get("active")
            .and_then(Value::as_str)
            .and_then(|name| data.get("accounts")?.get(name));
        let has_active = active.is_some();
        let has_login =
            active.is_some_and(|acct| acct.get("refresh_token").is_truthy() && acct.get("plan_usage").is_truthy());
        let api_keys = data
            .get("api_keys")
            .and_then(Value::as_object)
            .map(|keys| {
                keys.iter()
                    .filter_map(|(k, v)| v.as_str().filter(|s| !s.is_empty()).map(|s| (k.clone(), s.to_string())))
                    .collect()
            })
            .unwrap_or_default();
        AuthSnapshot {
            api_keys,
            has_login,
            has_active,
        }
    }

    /// Read `auth.json` for a write: missing file initializes empty defaults, while I/O or JSON errors propagate so
    /// existing accounts and keys are never wiped by a transient or corrupt read.
    fn load_for_write(&self) -> io::Result<Value> {
        let mut data = match std::fs::read_to_string(self.path()) {
            Ok(text) => {
                let parsed: Value = serde_json::from_str(&text)
                    .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, format!("invalid auth.json: {err}")))?;
                if !parsed.is_object() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "auth.json must contain a JSON object",
                    ));
                }
                parsed
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Value::Object(Default::default()),
            Err(err) => return Err(err),
        };
        if let Some(obj) = data.as_object_mut() {
            obj.entry("active").or_insert(Value::Null);
            obj.entry("accounts").or_insert(Value::Object(Default::default()));
        }
        Ok(data)
    }

    /// The active account's record, if there is one.
    pub fn active(&self) -> Option<Value> {
        let data = self.load();
        let active = data.get("active")?.as_str()?;
        data.get("accounts")?.get(active).cloned()
    }

    /// Whether a ChatGPT plan sign-in is usable: an active account with a refresh token and plan usage.
    pub fn has_login(&self) -> bool {
        match self.active() {
            Some(acct) => {
                let has = |key: &str| acct.get(key).map(|v| v.is_truthy()).unwrap_or(false);
                has("refresh_token") && has("plan_usage")
            }
            None => false,
        }
    }

    /// API keys saved with `drakon login <provider>`, each under the name of the environment variable it stands in
    /// for (OPENAI_API_KEY, ANTHROPIC_API_KEY, ...).
    pub fn api_keys(&self) -> BTreeMap<String, String> {
        let data = self.load();
        let Some(keys) = data.get("api_keys").and_then(Value::as_object) else {
            return BTreeMap::new();
        };
        keys.iter()
            .filter_map(|(k, v)| v.as_str().filter(|s| !s.is_empty()).map(|s| (k.clone(), s.to_string())))
            .collect()
    }

    /// Save a key under an environment variable's name, or remove it with `None`. Written atomically and private to
    /// its owner (0600), under the same lock as the settings. Returns whether anything changed.
    pub fn set_api_key(&self, name: &str, value: Option<&str>) -> io::Result<bool> {
        // Create and tighten the store directory before acquiring the lock so `$DRAKON_HOME` is never created 0755.
        crate::home::private_dir(&self.root)?;
        // Serialized across processes as the runtime serializes its own writes: refresh tokens rotate, and a race
        // invalidates one of them.
        let _lock = crate::home::FileLock::exclusive(&self.root.join("auth.lock"))?;
        let mut data = self.load_for_write()?;
        let mut keys = match data.get("api_keys").cloned() {
            Some(Value::Object(keys)) => keys,
            _ => Default::default(),
        };
        let changed = match value {
            None => keys.remove(name).is_some(),
            Some(text) => keys.insert(name.to_string(), Value::from(text)) != Some(Value::from(text)),
        };
        if !changed {
            return Ok(false);
        }
        data["api_keys"] = Value::Object(keys);
        let text = format!("{}\n", json_indent1(&data));
        atomic_write_private(&self.path(), text.as_bytes())?;
        Ok(true)
    }
}

impl Default for Store {
    fn default() -> Self {
        Self::new(drakon_home())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn api_keys_and_login_are_read_from_auth_json() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        assert!(store.api_keys().is_empty());
        assert!(!store.has_login());
        std::fs::write(
            store.path(),
            serde_json::to_string(&json!({
                "active": "sub-1",
                "accounts": {"sub-1": {"refresh_token": "r", "plan_usage": true}},
                "api_keys": {"OPENAI_API_KEY": "sk-1", "EMPTY": ""}
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(store.has_login());
        let keys = store.api_keys();
        assert_eq!(keys.get("OPENAI_API_KEY").map(String::as_str), Some("sk-1"));
        assert_eq!(keys.len(), 1);
    }

    #[test]
    fn a_key_can_be_saved_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        assert!(store.set_api_key("OPENAI_API_KEY", Some("sk-1")).unwrap());
        assert_eq!(store.api_keys()["OPENAI_API_KEY"], "sk-1");
        assert!(!store.set_api_key("OPENAI_API_KEY", Some("sk-1")).unwrap(), "unchanged");
        assert!(store.set_api_key("OPENAI_API_KEY", None).unwrap());
        assert!(store.api_keys().is_empty());
        assert!(!store.set_api_key("OPENAI_API_KEY", None).unwrap());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(store.path()).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn a_broken_file_reads_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        std::fs::write(store.path(), "{not json").unwrap();
        assert!(store.api_keys().is_empty());
        assert!(!store.has_login());
        assert_eq!(store.active(), None);
    }

    #[test]
    fn corrupt_auth_json_is_preserved_on_set_api_key() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let corrupt = "{not valid json with precious tokens";
        std::fs::write(store.path(), corrupt).unwrap();
        let err = store.set_api_key("OPENAI_API_KEY", Some("sk-new")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(std::fs::read_to_string(store.path()).unwrap(), corrupt);
        // Non-object JSON is also rejected rather than overwritten.
        std::fs::write(store.path(), "[]").unwrap();
        let err = store.set_api_key("OPENAI_API_KEY", Some("sk-new")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(std::fs::read_to_string(store.path()).unwrap(), "[]");
    }

    #[cfg(unix)]
    #[test]
    fn set_api_key_creates_private_root_before_lock() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("fresh-home");
        let store = Store::new(&root);
        store.set_api_key("OPENAI_API_KEY", Some("sk-1")).unwrap();
        let dir_mode = std::fs::metadata(&root).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        let file_mode = std::fs::metadata(store.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600);
    }
}
