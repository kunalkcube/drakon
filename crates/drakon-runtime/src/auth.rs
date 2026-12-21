//! Sign in with ChatGPT: OpenAI's documented self-serve flow for open-source, locally run apps.
//!
//! The first sign-in registers this app with `client_id=dynamic_agent_client`; OpenAI returns an issued client ID
//! bound to the user and workspace, which every later sign-in and refresh uses. The access token is a Bearer token
//! for the normal `api.openai.com/v1/responses` endpoint and draws on the user's ChatGPT plan usage.
//!
//! Credentials live in `$DRAKON_HOME/auth.json` (default `~/.drakon`), written atomically with mode 0600.
//! Tokens are never logged or printed.

use crate::support::{private_dir, utc_stamp, write_private};
use crate::Result;
use base64::Engine;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// A sign-in or refresh problem; temporary unless it is a [`NeedLogin`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthError(pub String);

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AuthError {}

/// No usable credentials: the user has to run `drakon login`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NeedLogin(pub String);

impl std::fmt::Display for NeedLogin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NeedLogin {}

impl From<NeedLogin> for crate::RuntimeError {
    fn from(need: NeedLogin) -> Self {
        crate::RuntimeError::NeedLogin(need.0)
    }
}

impl From<AuthError> for crate::RuntimeError {
    fn from(err: AuthError) -> Self {
        crate::RuntimeError::Other(err.0)
    }
}

/// A refresh failure of either kind, as the `access_token` callers see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefreshError {
    /// Sign in again.
    Login(NeedLogin),
    /// Worth retrying.
    Temporary(AuthError),
}

impl std::fmt::Display for RefreshError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Login(e) => write!(f, "{e}"),
            Self::Temporary(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for RefreshError {}

impl From<RefreshError> for crate::RuntimeError {
    fn from(err: RefreshError) -> Self {
        match err {
            RefreshError::Login(e) => crate::RuntimeError::NeedLogin(e.0),
            RefreshError::Temporary(e) => crate::RuntimeError::Other(e.0),
        }
    }
}

pub const AGENT_NAME: &str = "Drakon";
pub const DYNAMIC_CLIENT_ID: &str = "dynamic_agent_client";
pub const RESOURCE: &str = "https://api.openai.com/v1";
pub const PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";

/// The scopes the authorize URL asks for.
pub fn scope() -> String {
    format!("openid profile email offline_access resource.invoke {PLAN_SCOPE}")
}
pub const CALLBACK_PATH: &str = "/auth/callback";
pub const DEFAULT_PORT: u16 = 1455;
pub const USAGE_URL: &str = "https://chatgpt.com/settings/usage";
/// Refresh this close to expiry so no request starts with a token about to lapse.
pub const REFRESH_MARGIN_S: f64 = 300.0;
/// Refresh errors after which the token set is unusable: clear it and sign in again with the issued client ID.
pub const TERMINAL_REFRESH_ERRORS: &[&str] = &[
    "invalid_grant",
    "invalid_refresh_token",
    "token_expired",
    "refresh_token_expired",
    "refresh_token_invalidated",
    "refresh_token_reused",
];

/// The User-Agent of every request to a model or sign-in service, such as `drakon/1.2.3 (linux; x86_64)`. Gateways show
/// it in their logs, and some refuse a request without one.
pub fn user_agent() -> String {
    let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
    format!("drakon/{} ({os}; {arch})", crate::VERSION)
}

/// Google's own OAuth token endpoint: the only default a service-account file may post to.
const DEFAULT_GOOGLE_TOKEN_ENDPOINT: &str = "https://oauth2.googleapis.com/token";

/// The Google token endpoint, overridable for tests and local gateways (`GOOGLE_TOKEN_ENDPOINT`).
pub fn google_token_endpoint() -> String {
    match std::env::var("GOOGLE_TOKEN_ENDPOINT") {
        Ok(v) if !v.trim().is_empty() => v,
        _ => DEFAULT_GOOGLE_TOKEN_ENDPOINT.to_string(),
    }
}

/// A service-account file's `token_uri` is posted to with the signed assertion: accept only Google's own token
/// endpoint or the explicitly configured override, never an arbitrary host named by the credentials file.
fn pinned_google_token_uri(raw: &str) -> Option<String> {
    let configured = google_token_endpoint();
    let configured = configured.trim();
    let requested = raw.trim();
    if requested.is_empty() {
        return Some(configured.to_string());
    }
    (requested == DEFAULT_GOOGLE_TOKEN_ENDPOINT || requested == configured).then(|| requested.to_string())
}

/// The auth service base URL (`DRAKON_AUTH_BASE`, default `https://auth.openai.com`), without a trailing slash.
pub fn auth_base() -> String {
    let base = std::env::var("DRAKON_AUTH_BASE").unwrap_or_default();
    let base = if base.trim().is_empty() {
        "https://auth.openai.com".to_string()
    } else {
        base
    };
    base.trim_end_matches('/').to_string()
}

/// `$DRAKON_HOME` (default `~/.drakon`), kept private to its owner (0700) like `~/.ssh`.
pub fn home() -> PathBuf {
    crate::drakon_home()
}

fn now_s() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// URL-safe base64 without padding.
pub fn b64url(data: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(data)
}

/// The claims of a JWT's payload, unverified.
pub fn jwt_claims(token: &str) -> std::result::Result<Map<String, Value>, AuthError> {
    let payload = token.split('.').nth(1).unwrap_or("");
    let padded = format!("{payload}{}", "=".repeat((4 - payload.len() % 4) % 4));
    let bytes = base64::engine::general_purpose::URL_SAFE
        .decode(padded)
        .map_err(|e| AuthError(format!("malformed ID token ({e})")))?;
    match serde_json::from_slice(&bytes) {
        Ok(Value::Object(claims)) => Ok(claims),
        Ok(other) => Err(AuthError(format!("malformed ID token ({other})"))),
        Err(e) => Err(AuthError(format!("malformed ID token ({e})"))),
    }
}

/// Random URL-safe text of about *bytes* entropy (Python's `secrets.token_urlsafe`).
pub fn token_urlsafe(bytes: usize) -> String {
    use rand::RngCore;
    let mut buf = vec![0u8; bytes];
    rand::rng().fill_bytes(&mut buf);
    b64url(&buf)
}

/// The `code_challenge` of a PKCE verifier (S256).
pub fn code_challenge(verifier: &str) -> String {
    b64url(sha_digest(verifier.as_bytes()).as_slice())
}

fn sha_digest(data: &[u8]) -> Vec<u8> {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(data);
    hasher.finalize().to_vec()
}

/// The error code inside an OAuth error body, if it has one.
pub fn error_code(body: &str) -> Option<String> {
    let data: Value = serde_json::from_str(body).ok()?;
    let obj = data.as_object()?;
    match obj.get("error") {
        Some(Value::Object(err)) => err
            .get("code")
            .or_else(|| err.get("type"))
            .and_then(Value::as_str)
            .map(str::to_string),
        Some(Value::String(err)) => Some(err.clone()),
        _ => obj.get("code").and_then(Value::as_str).map(str::to_string),
    }
}

/// POST a form-encoded body and parse the JSON answer (empty bodies are `{}`).
pub async fn post_form(url: &str, fields: &[(&str, String)], timeout: Duration) -> Result<Value> {
    let client = crate::providers::ReqwestTransport::client_for(url);
    let resp = client
        .post(url)
        .timeout(timeout)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Accept", "application/json")
        .header("User-Agent", user_agent())
        .form(fields)
        .send()
        .await
        .map_err(|e| crate::RuntimeError::Io(std::io::Error::other(e.to_string())))?;
    let status = resp.status();
    let raw = resp
        .text()
        .await
        .map_err(|e| crate::RuntimeError::Io(std::io::Error::other(e.to_string())))?;
    if !status.is_success() {
        return Err(crate::RuntimeError::Model {
            status: Some(status.as_u16()),
            code: error_code(&raw),
            message: raw,
            retryable: status.as_u16() >= 500 || status.as_u16() == 429,
            retried_s: 0.0,
        });
    }
    if raw.trim().is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    serde_json::from_str(&raw).map_err(crate::RuntimeError::Json)
}

/// GET a JSON document, optionally with a bearer token.
pub async fn get_json(url: &str, token: Option<&str>, timeout: Duration) -> Result<Value> {
    let client = crate::providers::ReqwestTransport::client_for(url);
    let mut req = client
        .get(url)
        .timeout(timeout)
        .header("Accept", "application/json")
        .header("User-Agent", user_agent());
    if let Some(token) = token {
        req = req.header("Authorization", format!("Bearer {token}"));
    }
    let resp = req
        .send()
        .await
        .map_err(|e| crate::RuntimeError::Io(std::io::Error::other(e.to_string())))?;
    let status = resp.status();
    let raw = resp
        .text()
        .await
        .map_err(|e| crate::RuntimeError::Io(std::io::Error::other(e.to_string())))?;
    if !status.is_success() {
        return Err(crate::RuntimeError::Model {
            status: Some(status.as_u16()),
            code: error_code(&raw),
            message: raw,
            retryable: status.as_u16() >= 500 || status.as_u16() == 429,
            retried_s: 0.0,
        });
    }
    serde_json::from_str(&raw).map_err(crate::RuntimeError::Json)
}

/// `auth.json`: `{"active": <subject>, "accounts": {<subject>: record}}`, plus a stable per-install host ID.
#[derive(Debug, Clone)]
pub struct AuthStore {
    /// The Drakon home the files live under.
    pub root: PathBuf,
}

impl Default for AuthStore {
    fn default() -> Self {
        Self::new(None)
    }
}

impl AuthStore {
    /// A store rooted at *root*, or at `$DRAKON_HOME` / `~/.drakon`.
    pub fn new(root: Option<PathBuf>) -> Self {
        Self {
            root: root.unwrap_or_else(home),
        }
    }

    /// `$DRAKON_HOME/auth.json`.
    pub fn path(&self) -> PathBuf {
        self.root.join("auth.json")
    }

    /// The whole file, with `active` and `accounts` present.
    pub fn load(&self) -> Value {
        let mut data = match std::fs::read_to_string(self.path()) {
            Ok(text) => serde_json::from_str::<Value>(&text).unwrap_or(Value::Null),
            Err(_) => Value::Null,
        };
        if !data.is_object() {
            data = Value::Object(Map::new());
        }
        let obj = data.as_object_mut().expect("object");
        obj.entry("active").or_insert(Value::Null);
        obj.entry("accounts").or_insert(Value::Object(Map::new()));
        data
    }

    /// Strict load for read-modify-write paths: only `NotFound` is treated as an empty store;
    /// read or parse errors propagate instead of silently wiping `auth.json`.
    pub fn load_strict(&self) -> Result<Value> {
        let mut data = match std::fs::read_to_string(self.path()) {
            Ok(text) => serde_json::from_str::<Value>(&text).map_err(crate::RuntimeError::Json)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Value::Object(Map::new()),
            Err(e) => return Err(crate::RuntimeError::Io(e)),
        };
        let Some(obj) = data.as_object_mut() else {
            return Err(crate::RuntimeError::Other("auth.json is not a JSON object".into()));
        };
        obj.entry("active").or_insert(Value::Null);
        match obj.get("accounts") {
            None => {
                obj.insert("accounts".into(), Value::Object(Map::new()));
            }
            Some(Value::Object(_)) => {}
            Some(_) => {
                return Err(crate::RuntimeError::Other(
                    "auth.json `accounts` field is not a JSON object".into(),
                ));
            }
        }
        Ok(data)
    }

    /// Write the file privately (0600, one-space indent, trailing newline).
    pub fn save(&self, data: &Value) -> Result<()> {
        let mut text = Vec::new();
        let formatter = serde_json::ser::PrettyFormatter::with_indent(b" ");
        let mut ser = serde_json::Serializer::with_formatter(&mut text, formatter);
        serde::Serialize::serialize(data, &mut ser).map_err(crate::RuntimeError::Json)?;
        let mut text = String::from_utf8_lossy(&text).into_owned();
        text.push('\n');
        write_private(&self.path(), &text)
    }

    /// Opaque, stable, per-install ID (`urn:uuid:` form), created once before the first sign-in.
    pub fn host_id(&self) -> Result<String> {
        let path = self.root.join("host_id");
        if let Ok(value) = std::fs::read_to_string(&path) {
            let value = value.trim();
            if value.starts_with("urn:uuid:") {
                return Ok(value.to_string());
            }
        }
        let value = format!("urn:uuid:{}", uuid::Uuid::new_v4());
        write_private(&path, &format!("{value}\n"))?;
        Ok(value)
    }

    /// The active account record, if any.
    pub fn active(&self) -> Option<Map<String, Value>> {
        let data = self.load();
        let subject = data.get("active")?.as_str()?;
        data.get("accounts")?.get(subject)?.as_object().cloned()
    }

    /// Whether a ChatGPT sign-in with plan usage is saved.
    pub fn has_login(&self) -> bool {
        match self.active() {
            Some(acct) => {
                acct.get("refresh_token").map(truthy).unwrap_or(false)
                    && acct.get("plan_usage").map(truthy).unwrap_or(false)
            }
            None => false,
        }
    }

    /// API keys saved with `drakon login <provider>`, each under the name of the environment variable it stands in
    /// for (`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, ...).
    pub fn api_keys(&self) -> BTreeMap<String, String> {
        let data = self.load();
        match data.get("api_keys") {
            Some(Value::Object(keys)) => keys
                .iter()
                .filter_map(|(k, v)| v.as_str().filter(|s| !s.is_empty()).map(|s| (k.clone(), s.to_string())))
                .collect(),
            _ => BTreeMap::new(),
        }
    }

    /// Save a key under *name*, or remove it with None. Returns whether anything changed.
    pub fn set_api_key(&self, name: &str, value: Option<&str>) -> Result<bool> {
        let _lock = self.lock()?;
        let mut data = self.load_strict()?;
        let mut keys = match data.get("api_keys") {
            Some(Value::Object(keys)) => keys.clone(),
            _ => Map::new(),
        };
        if value.is_none() && !keys.contains_key(name) {
            return Ok(false);
        }
        match value {
            None => {
                keys.remove(name);
            }
            Some(v) => {
                keys.insert(name.to_string(), Value::String(v.to_string()));
            }
        }
        data.as_object_mut()
            .expect("object")
            .insert("api_keys".into(), Value::Object(keys));
        self.save(&data)?;
        Ok(true)
    }

    /// Serialize refreshes across processes: refresh tokens rotate, and a race invalidates one of them.
    pub fn lock(&self) -> Result<FileLock> {
        private_dir(&self.root)?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.root.join("auth.lock"))?;
        file.lock_exclusive()?;
        Ok(FileLock { file })
    }

    /// Per-root async mutex serializing in-process store refreshes and writes without blocking Tokio workers.
    fn async_mutex(&self) -> Arc<tokio::sync::Mutex<()>> {
        static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();
        let key = std::fs::canonicalize(&self.root).unwrap_or_else(|_| self.root.clone());
        let mut map = LOCKS
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.entry(key)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    /// Run a synchronous read-modify-write closure under the cross-process file lock on a blocking thread.
    async fn with_file_lock<T, F>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&AuthStore) -> Result<T> + Send + 'static,
    {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            let _lock = store.lock()?;
            f(&store)
        })
        .await
        .map_err(|e| crate::RuntimeError::Other(format!("auth lock task failed: {e}")))?
    }

    /// A valid access token for the active account, refreshing it when it is near expiry (or when forced).
    pub async fn access_token(
        &self,
        force_refresh: bool,
        timeout: Duration,
    ) -> std::result::Result<String, RefreshError> {
        let need = || RefreshError::Login(NeedLogin("not signed in with ChatGPT; run `drakon login`".into()));
        let store_fast = self.clone();
        let acct = tokio::task::spawn_blocking(move || store_fast.active())
            .await
            .map_err(|e| RefreshError::Temporary(AuthError(e.to_string())))?
            .ok_or_else(need)?;
        let refresh = acct
            .get("refresh_token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        if refresh.is_none() {
            return Err(need());
        }
        let expires = acct.get("expires_at").and_then(Value::as_f64).unwrap_or(0.0);
        if !force_refresh && expires - REFRESH_MARGIN_S > now_s() {
            return Ok(acct
                .get("access_token")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string());
        }
        let seen = acct.get("access_token").and_then(Value::as_str).map(str::to_string);
        let _inproc = self.async_mutex().lock_owned().await;
        // Acquire and hold the cross-process flock across the entire refresh POST so sibling processes
        // cannot race on a rotating refresh token. FileLock wraps an OS file handle (Send) so acquiring it
        // on spawn_blocking avoids blocking Tokio workers while holding the flock across the async POST.
        let store_for_lock = self.clone();
        let _file_lock = tokio::task::spawn_blocking(move || store_for_lock.lock())
            .await
            .map_err(|e| RefreshError::Temporary(AuthError(e.to_string())))?
            .map_err(|e| RefreshError::Temporary(AuthError(e.to_string())))?;
        let store_for_read = self.clone();
        let check = tokio::task::spawn_blocking(move || -> Result<_> {
            let data = store_for_read.load_strict()?;
            let active = data.get("active").and_then(Value::as_str).map(str::to_string);
            let acct = match active
                .as_ref()
                .and_then(|s| data.get("accounts").and_then(|a| a.get(s)))
            {
                Some(Value::Object(acct)) => acct.clone(),
                _ => return Ok(None),
            };
            Ok(Some((active, acct)))
        })
        .await
        .map_err(|e| RefreshError::Temporary(AuthError(e.to_string())))?
        .map_err(|e| RefreshError::Temporary(AuthError(e.to_string())))?;
        let Some((active, acct)) = check else {
            return Err(need());
        };
        let refresh_token = acct.get("refresh_token").and_then(Value::as_str).map(str::to_string);
        let Some(sent_refresh) = refresh_token.filter(|s| !s.is_empty()) else {
            return Err(need());
        };
        let expires = acct.get("expires_at").and_then(Value::as_f64).unwrap_or(0.0);
        let fresh = expires - REFRESH_MARGIN_S > now_s();
        let current = acct.get("access_token").and_then(Value::as_str).map(str::to_string);
        if fresh && (!force_refresh || current != seen) {
            return Ok(current.unwrap_or_default());
        }
        let client_id = acct
            .get("client_id")
            .and_then(Value::as_str)
            .unwrap_or(DYNAMIC_CLIENT_ID)
            .to_string();
        let url = format!("{}/api/accounts/oauth/token", auth_base());
        let fields = [
            ("grant_type", "refresh_token".to_string()),
            ("client_id", client_id),
            ("refresh_token", sent_refresh.clone()),
            ("resource", RESOURCE.to_string()),
        ];
        let token = match post_form(&url, &fields, timeout).await {
            Ok(token) => token,
            Err(crate::RuntimeError::Model { status, code, .. }) => {
                if let Some(code) = code.clone().filter(|c| TERMINAL_REFRESH_ERRORS.contains(&c.as_str())) {
                    let store_for_clear = self.clone();
                    let active_for_clear = active.clone();
                    let sent_for_clear = sent_refresh.clone();
                    let rotated_access = tokio::task::spawn_blocking(move || -> Result<Option<String>> {
                        let mut data = store_for_clear.load_strict()?;
                        let Some(subject) = active_for_clear else {
                            return Ok(None);
                        };
                        let Some(accounts) = data.get_mut("accounts").and_then(Value::as_object_mut) else {
                            return Ok(None);
                        };
                        let Some(Value::Object(acct)) = accounts.get_mut(&subject) else {
                            return Ok(None);
                        };
                        let disk_refresh = acct.get("refresh_token").and_then(Value::as_str);
                        if disk_refresh == Some(sent_for_clear.as_str()) {
                            clear_tokens(acct);
                            store_for_clear.save(&data)?;
                            return Ok(None);
                        }
                        // Disk already rotated to a newer refresh token (e.g. updated by another writer);
                        // preserve it and return its access token instead of wiping.
                        if disk_refresh.is_some_and(|s| !s.is_empty()) {
                            if let Some(access) = acct
                                .get("access_token")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                            {
                                return Ok(Some(access.to_string()));
                            }
                        }
                        Ok(None)
                    })
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .flatten();
                    if let Some(fresh_access) = rotated_access {
                        return Ok(fresh_access);
                    }
                    return Err(RefreshError::Login(NeedLogin(format!(
                        "the ChatGPT sign-in is no longer valid ({code}); run `drakon login`"
                    ))));
                }
                let detail = code.unwrap_or_else(|| "no error code".into());
                return Err(RefreshError::Temporary(AuthError(format!(
                    "token refresh failed (HTTP {}, {detail})",
                    status.unwrap_or(0)
                ))));
            }
            Err(e) => {
                return Err(RefreshError::Temporary(AuthError(format!(
                    "token refresh failed ({})",
                    error_kind(&e)
                ))))
            }
        };
        let mut acct_for_apply = acct;
        apply_token_response(&mut acct_for_apply, &token).map_err(RefreshError::Temporary)?;
        let token_value = acct_for_apply
            .get("access_token")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let store_for_save = self.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            let mut data = store_for_save.load_strict()?;
            if let Some(subject) = active {
                if let Some(accounts) = data.get_mut("accounts").and_then(Value::as_object_mut) {
                    let mut entry = accounts
                        .get(&subject)
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or(acct_for_apply);
                    apply_token_response(&mut entry, &token).map_err(|e| crate::RuntimeError::Other(e.0))?;
                    accounts.insert(subject, Value::Object(entry));
                }
            }
            store_for_save.save(&data)
        })
        .await
        .map_err(|e| RefreshError::Temporary(AuthError(e.to_string())))?
        .map_err(|e| RefreshError::Temporary(AuthError(e.to_string())))?;
        Ok(token_value)
    }
}

/// The short name of an error, the way the Python runtime names a caught exception's class.
fn error_kind(err: &crate::RuntimeError) -> &'static str {
    match err {
        crate::RuntimeError::Io(_) => "URLError",
        crate::RuntimeError::Json(_) => "ValueError",
        crate::RuntimeError::Model { .. } => "HTTPError",
        _ => "TimeoutError",
    }
}

/// An exclusive flock on `auth.lock`, released when dropped.
#[derive(Debug)]
pub struct FileLock {
    file: std::fs::File,
}

impl Drop for FileLock {
    fn drop(&mut self) {
        #[allow(deprecated, clippy::incompatible_msrv)]
        let _ = self.file.unlock();
    }
}

/// Remove the fields that make a token set.
pub fn clear_tokens(acct: &mut Map<String, Value>) {
    for key in ["access_token", "refresh_token", "id_token", "expires_at"] {
        acct.remove(key);
    }
}

/// Replace access token, expiry, scopes and (rotated) refresh token together.
pub fn apply_token_response(acct: &mut Map<String, Value>, token: &Value) -> std::result::Result<(), AuthError> {
    let access_token = token
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AuthError("token response is missing access_token".into()))?;
    let refresh_token = token
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AuthError("token response is missing refresh_token".into()))?;
    let expires_in = token
        .get("expires_in")
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite() && *n > 0.0)
        .ok_or_else(|| AuthError("token response is missing expires_in".into()))?;
    let scopes: Vec<String> = match token.get("scope").and_then(Value::as_str) {
        Some(scope) if scope.split_whitespace().next().is_some() => {
            scope.split_whitespace().map(str::to_string).collect()
        }
        _ => acct
            .get("scopes")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
            .unwrap_or_default(),
    };
    let token_type = token
        .get("token_type")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("Bearer");
    acct.insert("access_token".into(), Value::String(access_token.to_string()));
    acct.insert("refresh_token".into(), Value::String(refresh_token.to_string()));
    acct.insert("token_type".into(), Value::String(token_type.to_string()));
    acct.insert("expires_at".into(), Value::from(now_s() + expires_in));
    acct.insert("scopes".into(), Value::from(scopes.clone()));
    acct.insert("plan_usage".into(), Value::Bool(scopes.iter().any(|s| s == PLAN_SCOPE)));
    acct.insert("saved_at".into(), Value::String(utc_stamp()));
    if let Some(id_token) = token.get("id_token").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        acct.insert("id_token".into(), Value::String(id_token.to_string()));
    }
    Ok(())
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::String(s) => !s.is_empty(),
        Value::Number(n) => n.as_f64() != Some(0.0),
        _ => true,
    }
}

/// Validate the ID token's claims. It comes straight from the token endpoint over TLS, which OpenID Connect Core
/// (3.1.3.7) accepts in place of checking the signature; we have no RS256 verifier either.
pub fn check_id_token(
    id_token: &str,
    client_id: &str,
    nonce: &str,
) -> std::result::Result<Map<String, Value>, AuthError> {
    let claims = jwt_claims(id_token)?;
    if claims.get("iss").and_then(Value::as_str) != Some(auth_base().as_str()) {
        return Err(AuthError("ID token issuer does not match".into()));
    }
    let aud = claims.get("aud").cloned().unwrap_or(Value::Null);
    let audiences: Vec<String> = match aud {
        Value::Array(items) => items.iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
        Value::String(s) => vec![s],
        _ => Vec::new(),
    };
    if !audiences.iter().any(|a| a == client_id) {
        return Err(AuthError(
            "ID token audience does not match the issued client ID".into(),
        ));
    }
    if claims.get("exp").and_then(Value::as_f64).unwrap_or(0.0) < now_s() - 60.0 {
        return Err(AuthError("ID token has expired".into()));
    }
    if claims.get("nonce").and_then(Value::as_str) != Some(nonce) {
        return Err(AuthError("ID token nonce does not match this sign-in".into()));
    }
    if !claims.get("sub").map(truthy).unwrap_or(false) {
        return Err(AuthError("ID token has no subject".into()));
    }
    Ok(claims)
}

/// What the loopback callback received: code, state, error, and the issued client ID.
#[derive(Debug, Default, Clone)]
pub struct CallbackResult {
    pub params: BTreeMap<String, String>,
}

impl CallbackResult {
    pub fn get(&self, key: &str) -> Option<&str> {
        self.params.get(key).map(String::as_str)
    }
}

/// Loopback listener for the browser redirect, started before the browser opens.
pub struct Callback {
    state: String,
    port: u16,
    result: std::sync::Arc<Mutex<CallbackResult>>,
    done: std::sync::Arc<tokio::sync::Notify>,
    ready: std::sync::Arc<std::sync::atomic::AtomicBool>,
    server: tokio::task::JoinHandle<()>,
    shutdown: tokio::sync::oneshot::Sender<()>,
}

impl Callback {
    /// Listen on 127.0.0.1:*port* (or a free port when *port* is taken and is not 0).
    pub async fn start(state: &str, port: u16) -> Result<Self> {
        let listener = match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
            Ok(listener) => listener,
            Err(e) if port != 0 => {
                let _ = e;
                tokio::net::TcpListener::bind(("127.0.0.1", 0))
                    .await
                    .map_err(crate::RuntimeError::Io)?
            }
            Err(e) => return Err(crate::RuntimeError::Io(e)),
        };
        let port = listener.local_addr()?.port();
        let state = state.to_string();
        let expected = state.clone();
        let result = std::sync::Arc::new(Mutex::new(CallbackResult::default()));
        let done = std::sync::Arc::new(tokio::sync::Notify::new());
        let ready = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (shutdown, mut stop) = tokio::sync::oneshot::channel::<()>();
        let (result_task, done_task, ready_task) = (result.clone(), done.clone(), ready.clone());
        let server = tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    _ = &mut stop => return,
                    accepted = listener.accept() => accepted,
                };
                let Ok((mut stream, _)) = accepted else { continue };
                let (expected, result, done, ready) = (
                    expected.clone(),
                    result_task.clone(),
                    done_task.clone(),
                    ready_task.clone(),
                );
                if ready_task.load(std::sync::atomic::Ordering::SeqCst) {
                    continue;
                }
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    if ready.load(std::sync::atomic::Ordering::SeqCst) {
                        return;
                    }
                    const MAX_HEADER_BYTES: usize = 16 * 1024;
                    let mut raw = Vec::new();
                    let mut chunk = [0u8; 2048];
                    let _ = tokio::time::timeout(Duration::from_secs(5), async {
                        while raw.len() < MAX_HEADER_BYTES {
                            let cap = (MAX_HEADER_BYTES - raw.len()).min(chunk.len());
                            match stream.read(&mut chunk[..cap]).await {
                                Ok(0) | Err(_) => break,
                                Ok(n) => {
                                    raw.extend_from_slice(&chunk[..n]);
                                    if raw.windows(4).any(|w| w == b"\r\n\r\n") || raw.windows(2).any(|w| w == b"\n\n")
                                    {
                                        break;
                                    }
                                }
                            }
                        }
                    })
                    .await;
                    if ready.load(std::sync::atomic::Ordering::SeqCst) {
                        return;
                    }
                    let head = String::from_utf8_lossy(&raw).into_owned();
                    let first = head.lines().next().unwrap_or("");
                    let target = first.split_whitespace().nth(1).unwrap_or("/");
                    let (path, query) = target.split_once('?').unwrap_or((target, ""));
                    let mut answer = None;
                    let page = if path != CALLBACK_PATH {
                        Page::NotFound
                    } else {
                        let mut q = parse_query(query);
                        // Validate state before anything else.
                        if q.get("state").map(String::as_str) != Some(expected.as_str()) {
                            Page::OtherSignIn
                        } else {
                            let page = if q.get("error").map(|e| !e.is_empty()).unwrap_or(false) {
                                Page::Declined
                            } else if !q.get("code").map(|c| !c.is_empty()).unwrap_or(false) {
                                q.insert("error".into(), "missing_code".into());
                                Page::Incomplete
                            } else {
                                Page::SignedIn
                            };
                            answer = Some(CallbackResult { params: q });
                            page
                        }
                    };
                    // The page first: a sign-in that failed ends the program, and the browser would be left with none.
                    let _ = tokio::time::timeout(Duration::from_secs(2), async {
                        stream.write_all(page.response().as_bytes()).await?;
                        stream.shutdown().await
                    })
                    .await;
                    if let Some(answer) = answer {
                        let mut guard = result.lock().unwrap_or_else(|e| e.into_inner());
                        if !ready.load(std::sync::atomic::Ordering::SeqCst) {
                            *guard = answer;
                            ready.store(true, std::sync::atomic::Ordering::SeqCst);
                            drop(guard);
                            done.notify_waiters();
                        }
                    }
                });
            }
        });
        Ok(Self {
            state,
            port,
            result,
            done,
            ready,
            server,
            shutdown,
        })
    }

    /// The state this listener validates against.
    pub fn state(&self) -> &str {
        &self.state
    }

    /// The redirect URI registered with the sign-in (`127.0.0.1`, never localhost).
    pub fn redirect_uri(&self) -> String {
        format!("http://127.0.0.1:{}{CALLBACK_PATH}", self.port)
    }

    /// The port actually listened on.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Wait for the browser redirect.
    pub async fn wait(&self, timeout: Duration) -> Result<CallbackResult> {
        let wait = async {
            loop {
                let notified = self.done.notified();
                if self.ready.load(std::sync::atomic::Ordering::SeqCst) {
                    break;
                }
                notified.await;
            }
        };
        match tokio::time::timeout(timeout, wait).await {
            Ok(()) => Ok(self.result.lock().unwrap_or_else(|e| e.into_inner()).clone()),
            Err(_) => Err(crate::RuntimeError::Other(
                "timed out waiting for the browser sign-in".into(),
            )),
        }
    }

    /// Stop listening.
    pub fn close(self) {
        let _ = self.shutdown.send(());
        self.server.abort();
    }
}

/// What the browser shows when a sign-in comes back. Everything on it is Drakon's own: nothing of the request is
/// repeated.
#[derive(Clone, Copy)]
enum Page {
    SignedIn,
    Declined,
    Incomplete,
    OtherSignIn,
    NotFound,
}

const SIGN_IN_PAGE: &str = include_str!("../../../assets/sign-in.html");

impl Page {
    /// The HTTP status, the title and what to do now.
    fn says(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::SignedIn => (
                "200 OK",
                "Signed in with ChatGPT",
                "Go back to Drakon, which is finishing up. You can close this tab.",
            ),
            Self::Declined => (
                "400 Bad Request",
                "ChatGPT was not connected",
                "Nothing was changed. To try again, type <code>/login</code> in Drakon.",
            ),
            Self::Incomplete => (
                "400 Bad Request",
                "The sign-in came back incomplete",
                "ChatGPT sent no code with it. To start again, type <code>/login</code> in Drakon.",
            ),
            Self::OtherSignIn => (
                "400 Bad Request",
                "This link is from another sign-in",
                "It does not match the one Drakon is waiting for. Go back to Drakon and open the link it shows now.",
            ),
            Self::NotFound => (
                "404 Not Found",
                "There is nothing here",
                "This address only takes the answer of a ChatGPT sign-in.",
            ),
        }
    }

    fn response(self) -> String {
        let (status, title, text) = self.says();
        let body = SIGN_IN_PAGE.replace("{{title}}", title).replace("{{text}}", text);
        // Only the page's own script runs, and nothing is fetched: the address holds the sign-in's one-time code.
        let script = body
            .split_once("<script>")
            .and_then(|(_, rest)| rest.split_once("</script>"))
            .map_or("", |(s, _)| s);
        let script = base64::engine::general_purpose::STANDARD.encode(sha_digest(script.as_bytes()));
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\
             Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; script-src 'sha256-{script}'; \
             img-src data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'\r\n\
             Referrer-Policy: no-referrer\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n\
             Connection: close\r\n\r\n{body}",
            body.len()
        )
    }
}

/// Parse an `application/x-www-form-urlencoded` query, first value of each key.
pub fn parse_query(query: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        out.entry(form_decode(k)).or_insert_with(|| form_decode(v));
    }
    out
}

fn form_decode(text: &str) -> String {
    let plus = text.replace('+', " ");
    let bytes = plus.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..(i + 3).min(bytes.len())]).unwrap_or("");
            if let Ok(v) = u8::from_str_radix(hex, 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Percent-encode a query value (Python's `urlencode`).
pub fn urlencode(params: &[(&str, String)]) -> String {
    params
        .iter()
        .map(|(k, v)| format!("{}={}", quote_plus(k), quote_plus(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn quote_plus(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => out.push(b as char),
            b' ' => out.push('+'),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

/// Run the browser sign-in. Returns (account record, first sign-in).
pub async fn login(
    store: &AuthStore,
    new_account: bool,
    port: u16,
    open_browser: Option<&dyn Fn(&str)>,
    notify: &dyn Fn(&str),
    timeout: Duration,
) -> Result<(Map<String, Value>, bool)> {
    let host_id = store.host_id()?;
    let existing = if new_account { None } else { store.active() };
    let reauth = existing
        .as_ref()
        .map(|e| e.get("client_id").map(truthy).unwrap_or(false))
        .unwrap_or(false);
    let client_id = if reauth {
        existing
            .as_ref()
            .and_then(|e| e.get("client_id"))
            .and_then(Value::as_str)
            .unwrap_or(DYNAMIC_CLIENT_ID)
            .to_string()
    } else {
        DYNAMIC_CLIENT_ID.to_string()
    };
    let verifier = token_urlsafe(32);
    let state = token_urlsafe(32);
    let nonce = token_urlsafe(32);
    let cb = Callback::start(&state, port).await?;
    let redirect_uri = cb.redirect_uri();
    let params: Vec<(&str, String)> = {
        let mut params: Vec<(&str, String)> = vec![
            ("client_id", client_id.clone()),
            ("response_type", "code".into()),
            ("redirect_uri", redirect_uri.clone()),
            ("scope", scope()),
            ("resource", RESOURCE.into()),
            ("state", state.clone()),
            ("nonce", nonce.clone()),
            ("code_challenge", code_challenge(&verifier)),
            ("code_challenge_method", "S256".into()),
            ("ext_agent_host_id", host_id.clone()),
        ];
        if reauth {
            if let Some(email) = existing.as_ref().and_then(|e| e.get("email")).and_then(Value::as_str) {
                params.push(("login_hint", email.to_string()));
            }
        } else {
            // First registration only.
            params.push(("agent_name_hint", AGENT_NAME.to_string()));
        }
        params
    };
    let url = format!("{}/api/accounts/authorize?{}", auth_base(), urlencode(&params));
    notify(&format!(
        "Continue with ChatGPT in your browser. If it does not open, visit:\n{url}"
    ));
    match open_browser {
        Some(open) => open(&url),
        None => {
            let open_url = url.clone();
            let _ = tokio::task::spawn_blocking(move || webbrowser_open(&open_url)).await;
        }
    }
    let result = cb.wait(timeout).await;
    cb.close();
    // The redirect URI is the same for the token exchange; keep it before the listener goes away.
    let issued_from_callback = result
        .as_ref()
        .ok()
        .and_then(|r| r.get("client_id"))
        .map(str::to_string);
    let result = match result {
        Ok(r) => r,
        Err(e) => return Err(e),
    };
    if let Some(error) = result.get("error").filter(|e| !e.is_empty()) {
        return Err(crate::RuntimeError::Other(format!(
            "ChatGPT sign-in was not completed ({error})"
        )));
    }
    if reauth {
        if issued_from_callback.as_ref().map(|i| *i != client_id).unwrap_or(false) {
            return Err(crate::RuntimeError::Other(
                "the callback returned a different client ID than this registration; not saved".into(),
            ));
        }
    } else {
        match issued_from_callback.as_deref() {
            Some(issued) if !issued.is_empty() && issued != DYNAMIC_CLIENT_ID => {}
            _ => {
                return Err(crate::RuntimeError::Other(
                    "registration incomplete: the callback did not contain an issued client ID".into(),
                ))
            }
        }
    }
    let issued = if reauth {
        client_id
    } else {
        issued_from_callback.unwrap_or_default()
    };
    let code = result.get("code").unwrap_or_default().to_string();
    let token = match post_form(
        &format!("{}/api/accounts/oauth/token", auth_base()),
        &[
            ("grant_type", "authorization_code".into()),
            ("client_id", issued.clone()),
            ("code", code),
            ("code_verifier", verifier),
            ("redirect_uri", redirect_uri),
            ("resource", RESOURCE.into()),
        ],
        Duration::from_secs(60),
    )
    .await
    {
        Ok(token) => token,
        Err(crate::RuntimeError::Model { status, code, .. }) => {
            return Err(crate::RuntimeError::Other(format!(
                "code exchange failed (HTTP {}, {}); run `drakon login` again",
                status.unwrap_or(0),
                code.unwrap_or_else(|| "no error code".into())
            )))
        }
        Err(e) => return Err(e),
    };
    let id_token = match token.get("id_token").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        Some(t) => t.to_string(),
        None => {
            return Err(crate::RuntimeError::Other(
                "token response did not contain an ID token".into(),
            ))
        }
    };
    let claims = check_id_token(&id_token, &issued, &nonce)?;
    let subject = claims
        .get("sub")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if reauth {
        if let Some(existing_subject) = existing.as_ref().and_then(|e| e.get("subject")).and_then(Value::as_str) {
            if existing_subject != subject {
                return Err(crate::RuntimeError::Other(
                    "signed in as a different account; use `drakon login --new-account` to add it".into(),
                ));
            }
        }
    }
    let _inproc = store.async_mutex().lock_owned().await;
    let email = claims.get("email").cloned().unwrap_or(Value::Null);
    let issuer = claims.get("iss").cloned().unwrap_or(Value::Null);
    store
        .with_file_lock(move |store| {
            let mut data = store.load_strict()?;
            let mut acct = match data
                .get("accounts")
                .and_then(|a| a.get(&subject))
                .and_then(Value::as_object)
            {
                Some(a) => a.clone(),
                None => Map::new(),
            };
            let first = !acct.get("client_id").map(truthy).unwrap_or(false);
            acct.insert("subject".into(), Value::String(subject.clone()));
            acct.insert("email".into(), email);
            acct.insert("issuer".into(), issuer);
            acct.insert("client_id".into(), Value::String(issued));
            acct.insert("ext_agent_host_id".into(), Value::String(host_id));
            apply_token_response(&mut acct, &token)?;
            if let Some(accounts) = data.get_mut("accounts").and_then(Value::as_object_mut) {
                accounts.insert(subject.clone(), Value::Object(acct.clone()));
            }
            if let Some(obj) = data.as_object_mut() {
                obj.insert("active".into(), Value::String(subject));
            }
            store.save(&data)?;
            Ok((acct, first))
        })
        .await
}

/// Escape a URL for Windows `cmd /C start "" <url>` so `&`, `%`, and other shell metacharacters are not interpreted.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn escape_windows_cmd_url(url: &str) -> String {
    let mut out = String::with_capacity(url.len() + 16);
    for ch in url.chars() {
        match ch {
            ' ' => out.push_str("^%20"),
            '"' => out.push_str("^%22"),
            '\r' | '\n' => {}
            '^' | '&' | '|' | '<' | '>' | '(' | ')' | '%' => {
                out.push('^');
                out.push(ch);
            }
            other => out.push(other),
        }
    }
    out
}

/// Open an `http://` or `https://` URL in the person's browser without blocking on the browser process to exit.
pub fn webbrowser_open(url: &str) -> std::io::Result<()> {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to open non-http(s) URL",
        ));
    }
    #[cfg(target_os = "macos")]
    let (cmd, args) = ("open", vec![url.to_string()]);
    #[cfg(target_os = "windows")]
    let (cmd, args) = (
        "cmd",
        vec!["/C".into(), "start".into(), String::new(), escape_windows_cmd_url(url)],
    );
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let (cmd, args) = ("xdg-open", vec![url.to_string()]);
    let _child = std::process::Command::new(cmd)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    Ok(())
}

/// Clear the tokens, then revoke the refresh token: however the second goes, this computer is signed out. Keeps the
/// issued client ID and the host ID.
/// Returns whether revocation was confirmed.
pub async fn logout(store: &AuthStore) -> Result<bool> {
    let data = store.load();
    let active = data.get("active").and_then(Value::as_str).map(str::to_string);
    let Some(active) = active else { return Ok(true) };
    let Some(acct) = data
        .get("accounts")
        .and_then(|a| a.get(&active))
        .and_then(Value::as_object)
        .cloned()
    else {
        return Ok(true);
    };
    let refresh = acct.get("refresh_token").and_then(Value::as_str).map(str::to_string);
    let Some(refresh) = refresh else { return Ok(true) };
    {
        let _inproc = store.async_mutex().lock_owned().await;
        store
            .with_file_lock(move |store| {
                let mut data = store.load_strict()?;
                if let Some(accounts) = data.get_mut("accounts").and_then(Value::as_object_mut) {
                    if let Some(Value::Object(acct)) = accounts.get_mut(&active) {
                        clear_tokens(acct);
                    }
                }
                store.save(&data)
            })
            .await?;
    }
    let mut revoked = false;
    let mut cached_endpoint: Option<String> = None;
    let client = acct
        .get("client_id")
        .and_then(Value::as_str)
        .unwrap_or(DYNAMIC_CLIENT_ID)
        .to_string();
    for attempt in 0..3 {
        if cached_endpoint.is_none() {
            let discovery = get_json(
                &format!("{}/.well-known/openid-configuration", auth_base()),
                None,
                Duration::from_secs(60),
            )
            .await;
            cached_endpoint = discovery
                .ok()
                .and_then(|d| d.get("revocation_endpoint").and_then(Value::as_str).map(str::to_string));
        }
        let Some(endpoint) = cached_endpoint.as_deref() else {
            tokio::time::sleep(Duration::from_secs_f64(1.0 * (attempt + 1) as f64)).await;
            continue;
        };
        match post_form(
            endpoint,
            &[
                ("token", refresh.clone()),
                ("token_type_hint", "refresh_token".into()),
                ("client_id", client.clone()),
            ],
            Duration::from_secs(60),
        )
        .await
        {
            Ok(_) => {
                revoked = true;
                break;
            }
            Err(crate::RuntimeError::Model { status, .. }) => {
                if status.unwrap_or(0) < 500 {
                    break;
                }
            }
            Err(_) => {}
        }
        tokio::time::sleep(Duration::from_secs_f64(1.0 * (attempt + 1) as f64)).await;
    }
    Ok(revoked)
}

/// Models this credential may use, in the server's order. Plan sign-in returns `{"models": [...]}` with slug,
/// display_name and visibility (show only "list"); an API key returns the standard `{"data": [{"id": ...}]}`.
pub async fn list_models(token: &str, api_base: &str, timeout: Duration) -> Result<Vec<(String, String)>> {
    // The variable, not the key: list_models is called with whatever the user typed.
    let base = if api_base.trim().is_empty() { RESOURCE } else { api_base };
    let data = get_json(&format!("{}/models", base.trim_end_matches('/')), Some(token), timeout).await?;
    if let Some(Value::Array(models)) = data.get("models") {
        return Ok(models
            .iter()
            .filter(|m| m.get("visibility").and_then(Value::as_str).unwrap_or("list") == "list")
            .filter_map(|m| {
                let slug = m.get("slug").and_then(Value::as_str)?;
                let name = m.get("display_name").and_then(Value::as_str).unwrap_or(slug);
                Some((slug.to_string(), name.to_string()))
            })
            .collect());
    }
    Ok(data
        .get("data")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|m| {
                    let id = m.get("id").and_then(Value::as_str)?;
                    Some((id.to_string(), id.to_string()))
                })
                .collect()
        })
        .unwrap_or_default())
}

// ---- Google Cloud (Vertex AI) ------------------------------------------------------------------------------------- #

/// What to run to sign in.
pub const GOOGLE_LOGIN: &str = "Not signed in to Google Cloud. Run `gcloud auth application-default login`.";

/// Where Application Default Credentials are kept on this machine, when they are; None on a Google machine that has
/// only its metadata server.
pub fn google_credentials_file() -> Option<PathBuf> {
    if let Ok(named) = std::env::var("GOOGLE_APPLICATION_CREDENTIALS") {
        if !named.is_empty() {
            return Some(PathBuf::from(shellexpand_tilde(&named)));
        }
    }
    let root = if cfg!(target_os = "windows") {
        match std::env::var("APPDATA") {
            Ok(dir) if !dir.is_empty() => PathBuf::from(dir).join("gcloud"),
            _ => dirs::home_dir()?.join("AppData/Roaming").join("gcloud"),
        }
    } else {
        match std::env::var("CLOUDSDK_CONFIG") {
            Ok(dir) if !dir.is_empty() => PathBuf::from(dir),
            _ => dirs::home_dir()?.join(".config/gcloud"),
        }
    };
    let found = root.join("application_default_credentials.json");
    found.is_file().then_some(found)
}

fn shellexpand_tilde(raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest).to_string_lossy().into_owned();
        }
    }
    raw.to_string()
}

/// Why there is no Google sign-in to use, in words for the person; None when there seems to be one. Reads files only:
/// whether the sign-in still works is learned when a token is asked for.
pub fn google_problem() -> Option<String> {
    if let Ok(named) = std::env::var("GOOGLE_APPLICATION_CREDENTIALS") {
        if !named.is_empty() {
            // The named file is what counts; a fallback sign-in elsewhere does not make this name valid.
            return match google_credentials_file() {
                Some(path) if path.is_file() => None,
                _ => Some(format!(
                    "GOOGLE_APPLICATION_CREDENTIALS names {named}, which does not exist."
                )),
            };
        }
    }
    if google_credentials_file().is_some() {
        None
    } else {
        Some(GOOGLE_LOGIN.to_string())
    }
}

/// A Google access token from Application Default Credentials.
///
/// Supports an authorized_user JSON (the `gcloud auth application-default login` file), a service_account JSON
/// (signed JWT exchange), or the GCE metadata server when no credentials file exists. Returns [`NeedLogin`] when
/// there is nothing to use and an [`AuthError`] when Google could not be reached (worth retrying).
fn google_expires_in(token: &Value) -> f64 {
    token
        .get("expires_in")
        .and_then(Value::as_f64)
        .filter(|s| s.is_finite() && *s > 0.0)
        .unwrap_or(3600.0)
}

pub async fn google_token(force_refresh: bool) -> std::result::Result<String, RefreshError> {
    type GoogleTokenCache = HashMap<(Option<PathBuf>, String), (String, f64)>;
    static CACHE: OnceLock<Mutex<GoogleTokenCache>> = OnceLock::new();
    let path = google_credentials_file();
    let endpoint = google_token_endpoint();
    let cache_key = (path.clone(), endpoint.clone());
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if !force_refresh {
        if let Some((token, expires)) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(&cache_key) {
            if *expires - now_s() > 60.0 {
                return Ok(token.clone());
            }
        }
    }
    let result = google_token_uncached(path, endpoint).await;
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    match result {
        Ok((token, expires_in)) => {
            guard.insert(cache_key, (token.clone(), now_s() + expires_in));
            Ok(token)
        }
        Err(err) => {
            guard.remove(&cache_key);
            Err(err)
        }
    }
}

async fn google_token_uncached(
    path: Option<PathBuf>,
    endpoint: String,
) -> std::result::Result<(String, f64), RefreshError> {
    let Some(path) = path else {
        return metadata_token().await;
    };
    let path_for_read = path.clone();
    let raw = tokio::task::spawn_blocking(move || std::fs::read_to_string(&path_for_read))
        .await
        .map_err(|e| RefreshError::Temporary(AuthError(e.to_string())))?
        .map_err(|e| RefreshError::Login(NeedLogin(format!("could not read {path:?}: {e}. {GOOGLE_LOGIN}"))))?;
    let creds: Value = serde_json::from_str(&raw).map_err(|e| {
        RefreshError::Login(NeedLogin(format!(
            "{path:?} is not a valid credentials file ({e}). {GOOGLE_LOGIN}"
        )))
    })?;
    match creds.get("type").and_then(Value::as_str) {
        Some("authorized_user") => {
            let get = |k: &str| creds.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
            let (client_id, secret, refresh) = (get("client_id"), get("client_secret"), get("refresh_token"));
            if client_id.is_empty() || secret.is_empty() || refresh.is_empty() {
                return Err(RefreshError::Login(NeedLogin(GOOGLE_LOGIN.to_string())));
            }
            let resp = post_form(
                &endpoint,
                &[
                    ("grant_type", "refresh_token".into()),
                    ("client_id", client_id),
                    ("client_secret", secret),
                    ("refresh_token", refresh),
                ],
                Duration::from_secs(60),
            )
            .await;
            match resp {
                Ok(token) => {
                    let access = token
                        .get("access_token")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .ok_or_else(|| RefreshError::Temporary(AuthError("Google sent no access token".into())))?;
                    Ok((access, google_expires_in(&token)))
                }
                Err(crate::RuntimeError::Model { status: Some(400), .. }) => Err(RefreshError::Login(NeedLogin(
                    "The Google sign-in could not be refreshed. Run `gcloud auth application-default login`."
                        .to_string(),
                ))),
                Err(e) => Err(RefreshError::Temporary(AuthError(format!(
                    "Google's sign-in service could not be reached: {e}"
                )))),
            }
        }
        Some("service_account") => {
            let get = |k: &str| creds.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
            let (email, key, token_uri) = (get("client_email"), get("private_key"), get("token_uri"));
            let Some(token_uri) = pinned_google_token_uri(&token_uri) else {
                return Err(RefreshError::Login(NeedLogin(format!(
                    "the service account's token_uri {token_uri:?} is not a Google token endpoint. {GOOGLE_LOGIN}"
                ))));
            };
            let uri_for_sign = token_uri.clone();
            let assertion = tokio::task::spawn_blocking(move || {
                crate::auth_jwt::service_account_assertion(
                    &email,
                    &key,
                    &uri_for_sign,
                    "https://www.googleapis.com/auth/cloud-platform",
                )
            })
            .await
            .map_err(|e| RefreshError::Temporary(AuthError(e.to_string())))?
            .map_err(|e| RefreshError::Login(NeedLogin(e.to_string())))?;
            let resp = post_form(
                &token_uri,
                &[
                    ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer".into()),
                    ("assertion", assertion),
                ],
                Duration::from_secs(60),
            )
            .await;
            match resp {
                Ok(token) => {
                    let access = token
                        .get("access_token")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .ok_or_else(|| RefreshError::Temporary(AuthError("Google sent no access token".into())))?;
                    Ok((access, google_expires_in(&token)))
                }
                Err(e) => Err(RefreshError::Temporary(AuthError(format!(
                    "Google's sign-in service could not be reached: {e}"
                )))),
            }
        }
        _ => Err(RefreshError::Login(NeedLogin(GOOGLE_LOGIN.to_string()))),
    }
}

async fn metadata_token() -> std::result::Result<(String, f64), RefreshError> {
    let client = crate::providers::ReqwestTransport::loopback_client();
    let resp = client
        .get("http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/token")
        .timeout(Duration::from_secs(2))
        .header("Metadata-Flavor", "Google")
        .send()
        .await;
    match resp {
        Ok(resp) if resp.status().is_success() => match resp.json::<Value>().await {
            Ok(data) => {
                let access = data
                    .get("access_token")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .ok_or_else(|| RefreshError::Temporary(AuthError("metadata server sent no access token".into())))?;
                Ok((access, google_expires_in(&data)))
            }
            Err(e) => Err(RefreshError::Temporary(AuthError(e.to_string()))),
        },
        _ => Err(RefreshError::Login(NeedLogin(GOOGLE_LOGIN.to_string()))),
    }
}

/// A short, human-readable status of a stored account for `drakon whoami`-style output.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountInfo {
    pub subject: String,
    pub email: Option<String>,
    pub plan_usage: bool,
    pub expires_at: Option<f64>,
}

impl AuthStore {
    /// The active account summarized, without any token.
    pub fn account_info(&self) -> Option<AccountInfo> {
        let acct = self.active()?;
        Some(AccountInfo {
            subject: acct
                .get("subject")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            email: acct.get("email").and_then(Value::as_str).map(str::to_string),
            plan_usage: acct.get("plan_usage").and_then(Value::as_bool).unwrap_or(false),
            expires_at: acct.get("expires_at").and_then(Value::as_f64),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64url_and_pkce() {
        assert_eq!(b64url(b"\xfb\xff"), "-_8");
        // RFC 7636 appendix B.
        assert_eq!(
            code_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn store_round_trip_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let store = AuthStore::new(Some(dir.path().join("home")));
        let mut data = store.load();
        data.as_object_mut()
            .unwrap()
            .insert("active".into(), Value::String("u1".into()));
        data.as_object_mut().unwrap().insert(
            "accounts".into(),
            serde_json::json!({"u1": {"subject": "u1", "refresh_token": "r", "plan_usage": true}}),
        );
        store.save(&data).unwrap();
        let text = std::fs::read_to_string(store.path()).unwrap();
        assert!(text.ends_with("}\n"));
        assert!(store.has_login());
        assert_eq!(store.account_info().unwrap().subject, "u1");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(store.path()).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
            let dir_mode = std::fs::metadata(dir.path().join("home")).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700);
        }
    }

    #[test]
    fn host_id_is_stable_and_urn_shaped() {
        let dir = tempfile::tempdir().unwrap();
        let store = AuthStore::new(Some(dir.path().to_path_buf()));
        let first = store.host_id().unwrap();
        assert!(first.starts_with("urn:uuid:"));
        assert_eq!(first, store.host_id().unwrap());
    }

    #[test]
    fn api_keys_are_saved_by_env_name() {
        let dir = tempfile::tempdir().unwrap();
        let store = AuthStore::new(Some(dir.path().to_path_buf()));
        assert!(!store.set_api_key("OPENAI_API_KEY", None).unwrap());
        assert!(store.set_api_key("OPENAI_API_KEY", Some("sk-1")).unwrap());
        assert_eq!(store.api_keys().get("OPENAI_API_KEY").map(String::as_str), Some("sk-1"));
        assert!(store.set_api_key("OPENAI_API_KEY", None).unwrap());
        assert!(store.api_keys().is_empty());
    }

    #[test]
    fn id_token_claims_are_checked() {
        // The issuer is auth_base(), which another test changes under the crate-wide environment lock.
        let _guard = crate::support::ENV_HOME_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let header = b64url(b"{\"alg\":\"none\"}");
        let claims = serde_json::json!({"iss": auth_base(), "aud": "client-1", "exp": now_s() + 600.0,
                                        "nonce": "n1", "sub": "user-1", "email": "a@b.c"});
        let token = format!(
            "{header}.{}.sig",
            b64url(serde_json::to_string(&claims).unwrap().as_bytes())
        );
        let ok = check_id_token(&token, "client-1", "n1").unwrap();
        assert_eq!(ok["sub"], "user-1");
        assert!(check_id_token(&token, "other", "n1").is_err());
        assert!(check_id_token(&token, "client-1", "n2").is_err());
        assert!(jwt_claims("not-a-jwt").is_err());
    }

    #[test]
    fn query_parsing_takes_first_value() {
        let q = parse_query("code=abc&state=x%20y&state=second&empty=");
        assert_eq!(q.get("code").map(String::as_str), Some("abc"));
        assert_eq!(q.get("state").map(String::as_str), Some("x y"));
        assert_eq!(q.get("empty").map(String::as_str), Some(""));
    }

    #[test]
    fn urlencode_like_python() {
        let text = urlencode(&[
            ("scope", "openid profile".into()),
            ("redirect_uri", "http://127.0.0.1:1/auth/callback".into()),
        ]);
        assert_eq!(
            text,
            "scope=openid+profile&redirect_uri=http%3A%2F%2F127.0.0.1%3A1%2Fauth%2Fcallback"
        );
    }

    #[test]
    fn error_code_reads_oauth_bodies() {
        assert_eq!(
            error_code(r#"{"error": {"code": "invalid_grant"}}"#).as_deref(),
            Some("invalid_grant")
        );
        assert_eq!(
            error_code(r#"{"error": "invalid_client"}"#).as_deref(),
            Some("invalid_client")
        );
        assert_eq!(error_code("not json"), None);
    }

    #[test]
    fn token_response_updates_the_record() {
        let mut acct = Map::new();
        apply_token_response(
            &mut acct,
            &serde_json::json!({"access_token": "a", "refresh_token": "r", "expires_in": 3600,
                                 "scope": format!("openid {PLAN_SCOPE}")}),
        )
        .unwrap();
        assert_eq!(acct["access_token"], "a");
        assert_eq!(acct["token_type"], "Bearer");
        assert_eq!(acct["plan_usage"], true);
        assert!(acct["expires_at"].as_f64().unwrap() > now_s());
        let mut broken = Map::new();
        assert!(apply_token_response(&mut broken, &serde_json::json!({"access_token": "a"})).is_err());
        clear_tokens(&mut acct);
        assert!(!acct.contains_key("access_token"));
        assert!(acct.contains_key("plan_usage"));
    }

    #[test]
    fn terminal_refresh_errors_are_listed() {
        for code in ["invalid_grant", "token_expired"] {
            assert!(TERMINAL_REFRESH_ERRORS.contains(&code));
        }
    }

    #[test]
    fn auth_base_strips_a_trailing_slash() {
        let _guard = crate::support::ENV_HOME_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let before = std::env::var("DRAKON_AUTH_BASE").ok();
        std::env::set_var("DRAKON_AUTH_BASE", "http://127.0.0.1:9/");
        assert_eq!(auth_base(), "http://127.0.0.1:9");
        match before {
            Some(v) => std::env::set_var("DRAKON_AUTH_BASE", v),
            None => std::env::remove_var("DRAKON_AUTH_BASE"),
        }
    }

    #[test]
    fn service_account_token_uri_is_pinned_to_google_or_the_configured_endpoint() {
        let _guard = crate::support::ENV_HOME_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let before = std::env::var("GOOGLE_TOKEN_ENDPOINT").ok();
        std::env::remove_var("GOOGLE_TOKEN_ENDPOINT");
        assert_eq!(
            pinned_google_token_uri("https://oauth2.googleapis.com/token").as_deref(),
            Some("https://oauth2.googleapis.com/token")
        );
        assert_eq!(
            pinned_google_token_uri("").as_deref(),
            Some("https://oauth2.googleapis.com/token")
        );
        assert_eq!(pinned_google_token_uri("https://evil.example/token"), None);
        assert_eq!(pinned_google_token_uri("http://127.0.0.1:9/token"), None);
        std::env::set_var("GOOGLE_TOKEN_ENDPOINT", "http://127.0.0.1:9/token");
        assert_eq!(
            pinned_google_token_uri("http://127.0.0.1:9/token").as_deref(),
            Some("http://127.0.0.1:9/token")
        );
        assert_eq!(pinned_google_token_uri("").as_deref(), Some("http://127.0.0.1:9/token"));
        assert_eq!(
            pinned_google_token_uri("https://oauth2.googleapis.com/token").as_deref(),
            Some("https://oauth2.googleapis.com/token")
        );
        assert_eq!(pinned_google_token_uri("https://evil.example/token"), None);
        match before {
            Some(v) => std::env::set_var("GOOGLE_TOKEN_ENDPOINT", v),
            None => std::env::remove_var("GOOGLE_TOKEN_ENDPOINT"),
        }
    }
}

#[cfg(test)]
mod h8_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn windows_cmd_url_escapes_ampersands_and_metacharacters() {
        let escaped = escape_windows_cmd_url("https://auth.example.com/authorize?a=1&b=2|c^d<e>(f)%20%PATH% \"x\"\r\n");
        assert_eq!(
            escaped,
            "https://auth.example.com/authorize?a=1^&b=2^|c^^d^<e^>^(f^)^%20^%PATH^%^%20^%22x^%22"
        );
    }

    #[test]
    fn webbrowser_open_rejects_non_http_schemes() {
        let err = webbrowser_open("file:///etc/passwd").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        let err = webbrowser_open("javascript:alert(1)").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn apply_token_response_rejects_non_string_and_non_positive_values() {
        let mut acct = Map::new();
        assert!(apply_token_response(
            &mut acct,
            &json!({"access_token": true, "refresh_token": "r", "expires_in": 60})
        )
        .is_err());
        assert!(apply_token_response(
            &mut acct,
            &json!({"access_token": "a", "refresh_token": 123, "expires_in": 60})
        )
        .is_err());
        assert!(apply_token_response(
            &mut acct,
            &json!({"access_token": "a", "refresh_token": "r", "expires_in": -10})
        )
        .is_err());
        assert!(apply_token_response(
            &mut acct,
            &json!({"access_token": "a", "refresh_token": "r", "expires_in": "60"})
        )
        .is_err());
    }

    #[test]
    fn google_expires_in_honors_positive_value_and_defaults_otherwise() {
        assert_eq!(google_expires_in(&json!({"expires_in": 120})), 120.0);
        assert_eq!(google_expires_in(&json!({"expires_in": 0})), 3600.0);
        assert_eq!(google_expires_in(&json!({"expires_in": -5})), 3600.0);
        assert_eq!(google_expires_in(&json!({})), 3600.0);
    }
}
