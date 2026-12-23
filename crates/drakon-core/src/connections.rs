//! Named, human-managed model connections. Flat settings remain the active connection for CLI compatibility.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::OnceLock;

use serde_json::{json, Map, Value};

pub use drakon_runtime::auth::{google_credentials_file, google_problem};

use crate::auth::Store;
use crate::providers;
use crate::session::{self, display_value, truthy, ProviderKind};
use crate::CoreError;

/// A connection request failed: the message shown to the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionError {
    pub message: String,
}

impl ConnectionError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ConnectionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ConnectionError {}

impl From<ConnectionError> for CoreError {
    fn from(value: ConnectionError) -> Self {
        CoreError::Other(value.message)
    }
}

/// Nothing is done unless `condition` holds.
pub fn require(condition: bool, message: &str) -> Result<(), ConnectionError> {
    if condition {
        Ok(())
    } else {
        Err(ConnectionError::new(message))
    }
}

fn str_of(map: &Map<String, Value>, key: &str) -> Option<String> {
    map.get(key).and_then(Value::as_str).map(str::to_string)
}

fn provider_of(config: &Map<String, Value>) -> ProviderKind {
    config
        .get("provider")
        .and_then(Value::as_str)
        .and_then(ProviderKind::parse)
        .unwrap_or(ProviderKind::Responses)
}

/// The connection settings of a settings object.
pub fn config_of(settings: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for key in session::connection_settings() {
        if let Some(value) = settings.get(*key) {
            out.insert((*key).to_string(), value.clone());
        }
    }
    out
}

/// A connection's identity: provider, address, key variable, sign-in mode and gateway. Two configs with the same
/// identity reach the same service, whatever model they name.
pub fn identity(config: &Map<String, Value>) -> Value {
    let kind = provider_of(config);
    let provider = providers::get(kind);
    let base = config
        .get("api_base")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(provider.api_base)
        .trim_end_matches('/')
        .to_string();
    let mut mode = str_of(config, "auth").unwrap_or_else(|| "auto".into());
    if mode == "auto" && (kind != ProviderKind::Responses || base != provider.api_base.trim_end_matches('/')) {
        mode = "api_key".into();
    }
    json!([
        kind.as_str(),
        base,
        providers::key_env(config, provider).unwrap_or_default(),
        mode,
        config.get("gateway").cloned().unwrap_or(Value::Null),
    ])
}

/// The name shown for a connection: the service preset it matches, "Gateway", or "Current connection".
pub fn label(config: &Map<String, Value>) -> String {
    if truthy(config.get("gateway")) {
        return "Gateway".into();
    }
    if provider_of(config) == ProviderKind::ClaudeAgent {
        return "Claude Agent".into();
    }
    let ident = identity(config);
    let name = ident[0].as_str().unwrap_or("");
    let base = ident[1].as_str().unwrap_or("");
    let env = ident[2].as_str().unwrap_or("");
    if let Some(found) = session::service_of(name, base) {
        if let Some(spec) = session::service(found) {
            let mut preset = Map::new();
            preset.insert("provider".into(), Value::from(spec.provider.as_str()));
            preset.insert("api_base".into(), Value::from(spec.api_base.unwrap_or("")));
            preset.insert(
                "api_key_env".into(),
                spec.api_key_env.map(Value::from).unwrap_or(Value::Null),
            );
            if identity(&preset)[2].as_str().unwrap_or("") == env {
                return spec.label.to_string();
            }
        }
    }
    "Current connection".into()
}

/// Make sure the settings name an active connection, adding one from the flat settings when they do not. Migration
/// happens only on an explicit write; merely opening Settings changes no files.
pub fn materialize(settings: &Map<String, Value>) -> Result<Map<String, Value>, ConnectionError> {
    let mut data = settings.clone();
    if !data.get("connections").map(Value::is_object).unwrap_or(false) {
        data.insert("connections".into(), Value::Object(Map::new()));
    }
    let active = data
        .get("active_connection")
        .and_then(Value::as_str)
        .map(str::to_string);
    let flat = config_of(&data);
    let cid = {
        let profiles = data
            .get_mut("connections")
            .and_then(Value::as_object_mut)
            .expect("made above");
        if profiles.len() > 100 {
            return Err(ConnectionError::new("Invalid connection profiles."));
        }
        let well_formed = profiles.iter().all(|(cid, p)| {
            p.as_object()
                .map(|p| {
                    p.get("name").map(|n| n.is_string()).unwrap_or(false)
                        && p.get("config").map(|c| c.is_object()).unwrap_or(false)
                })
                .unwrap_or(false)
                && !cid.is_empty()
        });
        if !well_formed {
            return Err(ConnectionError::new(
                "Each saved connection needs an ID, a name and a configuration object.",
            ));
        }
        match active {
            Some(cid) if profiles.contains_key(&cid) => cid,
            _ => {
                if profiles.len() >= 100 {
                    return Err(ConnectionError::new(
                        "Choose an active connection in config.json before adding another.",
                    ));
                }
                let cid = if !profiles.contains_key("current") {
                    "current".to_string()
                } else {
                    uuid::Uuid::new_v4().simple().to_string()[..12].to_string()
                };
                let entry = json!({"name": label(&flat), "config": Value::Object(flat)});
                profiles.insert(cid.clone(), entry);
                cid
            }
        }
    };
    data.insert("active_connection".into(), Value::from(cid));
    session::sync_connection(&mut data);
    Ok(data)
}

/// Make `cid` the active connection: its saved config becomes the flat settings.
pub fn activate(data: &mut Map<String, Value>, cid: &str) -> Result<(), ConnectionError> {
    let exists = data
        .get("connections")
        .and_then(Value::as_object)
        .map(|p| p.contains_key(cid))
        .unwrap_or(false);
    require(exists, "Connection not found.")?;
    // Only the outgoing active connection's profile is brought in step with the flat settings; the incoming one
    // already was (materialize), and copying the flat settings over it would drop a model mutate just wrote.
    if data.get("active_connection").and_then(Value::as_str) != Some(cid) {
        session::sync_connection(data);
    }
    for key in session::connection_settings() {
        data.remove(*key);
    }
    let config = data
        .get("connections")
        .and_then(|c| c.get(cid))
        .and_then(|p| p.get("config"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    data.extend(config);
    if !data.contains_key("provider") {
        data.insert("provider".into(), Value::from(ProviderKind::Responses.as_str()));
    }
    data.insert("active_connection".into(), Value::from(cid));
    Ok(())
}

/// Make `name` the provider of new sessions, with optional preset keys like api_base / api_key_env / model. Prior
/// connections are kept as profiles; the active keys removed from the flat settings are returned for the CLI
/// notice.
pub fn switch_provider(
    settings: &Map<String, Value>,
    name: &str,
    extra: &Map<String, Value>,
) -> Result<(Map<String, Value>, Vec<String>), ConnectionError> {
    let mut data = materialize(settings)?;
    let mut config = Map::new();
    config.insert("provider".into(), Value::from(name));
    for (k, v) in extra {
        if !v.is_null() {
            config.insert(k.clone(), v.clone());
        }
    }
    let changed = identity(&config) != identity(&config_of(&data));
    let dropped: Vec<String> = if changed {
        session::provider_settings()
            .iter()
            .filter(|k| data.contains_key(**k) && !extra.contains_key(**k))
            .map(|k| (*k).to_string())
            .collect()
    } else {
        Vec::new()
    };
    let found = data.get("connections").and_then(Value::as_object).and_then(|profiles| {
        profiles
            .iter()
            .find(|(_, p)| {
                p.get("config")
                    .map(|c| identity(c.as_object().unwrap_or(&Map::new())) == identity(&config))
                    .unwrap_or(false)
            })
            .map(|(cid, _)| cid.clone())
    });
    match found {
        Some(cid) => activate(&mut data, &cid)?,
        None => {
            let count = data
                .get("connections")
                .and_then(Value::as_object)
                .map(|p| p.len())
                .unwrap_or(0);
            require(count < 100, "At most 100 connections may be saved.")?;
            let cid = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
            let entry = json!({"name": label(&config), "config": Value::Object(config)});
            data.get_mut("connections")
                .and_then(Value::as_object_mut)
                .expect("materialize made the map")
                .insert(cid.clone(), entry);
            activate(&mut data, &cid)?;
        }
    }
    Ok((data, dropped))
}

/// Where a config's credential comes from, whether one is ready, and the variable's name.
pub fn credential(config: &Map<String, Value>) -> Value {
    let store = Store::default();
    let saved_keys = store.api_keys();
    let has_login = store.has_login();
    credential_with(config, &saved_keys, has_login)
}

pub(crate) fn credential_with(
    config: &Map<String, Value>,
    saved_keys: &BTreeMap<String, String>,
    has_login: bool,
) -> Value {
    let kind = provider_of(config);
    let provider = providers::get(kind);
    let mode = str_of(config, "auth").unwrap_or_else(|| "auto".into());
    if mode == "google" {
        // Vertex AI: the Google Cloud sign-in, never a saved key.
        let ready = google_problem().is_none();
        return json!({"source": if ready { "sign-in" } else { "" }, "variable": "", "ready": ready,
                      "saved": false});
    }
    let env = config
        .get("gateway")
        .and_then(|g| g.get("api_key_env"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| providers::key_env(config, provider))
        .unwrap_or_default();
    let saved_present = saved_keys.get(&env).is_some_and(|v| !v.trim().is_empty());
    let mut source = String::new();
    if mode == "none" {
        source = "none".into();
    } else if plan_signs_with(config, has_login, saved_keys) {
        source = if has_login { "sign-in".into() } else { String::new() };
    } else if std::env::var(&env).is_ok_and(|v| !v.trim().is_empty()) {
        source = "environment".into();
    } else if saved_present {
        source = "saved".into();
    }
    json!({"source": source, "variable": env, "ready": !source.is_empty(),
           "saved": saved_present})
}

/// Whether the ChatGPT sign-in signs this config's calls: only OpenAI's own address, and not when the config names a
/// key of its own. A gateway or local server set as api_base must never be sent the person's ChatGPT token.
pub fn plan_signs(config: &Map<String, Value>) -> bool {
    let store = Store::default();
    plan_signs_with(config, store.has_login(), &store.api_keys())
}

pub(crate) fn plan_signs_with(
    config: &Map<String, Value>,
    has_login: bool,
    saved_keys: &BTreeMap<String, String>,
) -> bool {
    let kind = provider_of(config);
    if kind != ProviderKind::Responses {
        return false;
    }
    let mode = str_of(config, "auth").unwrap_or_else(|| "auto".into());
    if mode != "auto" {
        return mode == "chatgpt";
    }
    let default = providers::get(ProviderKind::Responses);
    let base = config
        .get("api_base")
        .and_then(Value::as_str)
        .unwrap_or(default.api_base)
        .trim_end_matches('/');
    if base != default.api_base.trim_end_matches('/') {
        return false;
    }
    if let Some(env) = config.get("api_key_env").and_then(Value::as_str) {
        if env != default.api_key_env && providers::api_key_with(Some(env), saved_keys).is_some() {
            return false;
        }
    }
    has_login
}

/// A built-in service as the page offers it.
pub fn service_preset(name: &str, spec: &session::Service) -> Value {
    let mut config = Map::new();
    config.insert("provider".into(), Value::from(spec.provider.as_str()));
    if let Some(base) = spec.api_base {
        // The template stays when a place cannot be filled yet (an Azure resource only the person knows).
        config.insert("api_base".into(), Value::from(base));
    }
    if let Some(env) = spec.api_key_env {
        config.insert("api_key_env".into(), Value::from(env));
    }
    if let Some(model) = spec.model {
        config.insert("model".into(), Value::from(model));
    }
    if let Some(auth) = spec.auth {
        config.insert("auth".into(), Value::from(auth));
    } else {
        config.insert("auth".into(), Value::from("api_key"));
    }
    // The preset's address, with what is known filled in; an Azure resource (which only the person knows) leaves the
    // template as it is, and the page asks for it.
    if spec.api_base.is_some() {
        if let Ok(filled) = session::service_settings(name, &BTreeMap::new(), None) {
            for (key, value) in filled {
                config.insert(key, value);
            }
        }
    }
    let mut out = json!({"id": name, "name": spec.label, "config": config});
    if spec.deployment {
        out["deployment"] = Value::Bool(true);
    }
    let places = session::service_places(name);
    if !places.is_empty() {
        let mut shown = Map::new();
        for (place_name, value) in &places {
            let (pattern, what) = session::place(place_name).unwrap_or(("", ""));
            shown.insert(
                place_name.clone(),
                json!({"value": value, "pattern": pattern, "what": what}),
            );
        }
        out["places"] = Value::Object(shown);
        out["address"] = Value::from(spec.api_base.unwrap_or(""));
    }
    if spec.auth == Some("google") {
        out["signin"] = Value::from(google_problem().unwrap_or_default());
    }
    out
}

/// The connection page's whole state: the active connection, the saved ones and the presets offered.
pub fn overview() -> Result<Value, ConnectionError> {
    let mut state = saved()?;
    let mut presets: Vec<Value> = session::services()
        .iter()
        .map(|(name, spec)| service_preset(name, spec))
        .collect();
    let head = vec![
        json!({"id": "custom", "name": "Custom compatible service", "config": {"provider": "openai-chat",
                                                                               "auth": "api_key"}}),
        json!({"id": "chatgpt", "name": "ChatGPT sign-in", "config": {"provider": "openai-responses",
                                                                      "auth": "chatgpt"}}),
        json!({"id": "claude", "name": "Claude Agent", "config": {"provider": "claude-agent", "auth": "none"}}),
        json!({"id": "ollama", "name": "Ollama (local)", "config": {"provider": "openai-chat",
                                                                    "api_base": "http://localhost:11434/v1",
                                                                    "auth": "none"}}),
        json!({"id": "lmstudio", "name": "LM Studio (local)", "config": {"provider": "openai-chat",
                                                                          "api_base": "http://localhost:1234/v1",
                                                                          "auth": "none"}}),
    ];
    let mut combined = head;
    combined.append(&mut presets);
    state["presets"] = Value::Array(combined);
    Ok(state)
}

/// The active connection and the saved ones, without the presets, which take far longer to work out.
pub fn saved() -> Result<Value, ConnectionError> {
    let settings = session::read_settings().map_err(|e| ConnectionError::new(e.0))?;
    let store = Store::default();
    let saved_keys = store.api_keys();
    let has_login = store.has_login();
    saved_from(&settings, &saved_keys, has_login)
}

pub(crate) fn saved_from(
    settings: &Map<String, Value>,
    saved_keys: &BTreeMap<String, String>,
    has_login: bool,
) -> Result<Value, ConnectionError> {
    let data = materialize(settings)?;
    let items: Vec<Value> = data
        .get("connections")
        .and_then(Value::as_object)
        .map(|profiles| {
            profiles
                .iter()
                .map(|(cid, p)| {
                    let config = p.get("config").and_then(Value::as_object).cloned().unwrap_or_default();
                    let kind = provider_of(&config);
                    json!({"id": cid, "name": p.get("name").cloned().unwrap_or(Value::Null),
                           "config": config, "credential": credential_with(&config, saved_keys, has_login),
                           "default_model": session::default_models(kind).map(Value::from).unwrap_or(Value::Null),
                           "models": p.get("models").filter(|m| m.is_array()).cloned().unwrap_or(Value::Null)})
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(json!({"active": data.get("active_connection").cloned().unwrap_or(Value::Null), "items": items}))
}

/// A model service address: http(s), no credentials, query or fragment, and HTTPS unless it is loopback.
pub fn endpoint(value: &Value) -> Result<String, ConnectionError> {
    endpoint_on(value, false)
}

/// Whether an address is on a private network (or this machine), where plain HTTP is at least not read by strangers.
pub fn private_address(address: &str) -> bool {
    let Ok(parsed) = url::Url::parse(address) else {
        return false;
    };
    match parsed.host() {
        Some(url::Host::Domain(name)) => {
            let name = name.to_ascii_lowercase();
            name == "localhost" || name.ends_with(".local") || !name.contains('.')
        }
        Some(url::Host::Ipv4(ip)) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback() || (ip.segments()[0] & 0xfe00) == 0xfc00,
        None => false,
    }
}

/// Whether `address` is an HTTPS endpoint on `googleapis.com` or a subdomain of `googleapis.com`.
fn is_google_endpoint(address: &str) -> bool {
    let Ok(parsed) = url::Url::parse(address) else {
        return false;
    };
    if parsed.scheme() != "https" {
        return false;
    }
    match parsed.host() {
        Some(url::Host::Domain(host)) => {
            let host = host.to_ascii_lowercase();
            host == "googleapis.com" || host.ends_with(".googleapis.com")
        }
        _ => false,
    }
}

/// `endpoint`, also taking plain HTTP to a private address when the person accepted that (`plain_http`).
fn endpoint_on(value: &Value, plain_http: bool) -> Result<String, ConnectionError> {
    let Some(text) = value.as_str() else {
        return Err(ConnectionError::new("An endpoint must be a URL."));
    };
    let parsed = url::Url::parse(text).map_err(|_| ConnectionError::new("Invalid endpoint URL."))?;
    let host = parsed.host_str().unwrap_or("");
    let ok = matches!(parsed.scheme(), "http" | "https")
        && !host.is_empty()
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.query().is_none()
        && parsed.fragment().is_none();
    // The Python's endpoint() raises its "Invalid endpoint URL." for every one of these: its two require() calls
    // raise a ValueError subclass inside the try block, so even the HTTPS sentence comes out as that one message.
    if !ok {
        return Err(ConnectionError::new("Invalid endpoint URL."));
    }
    let is_loopback = match parsed.host() {
        Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(addr)) => addr.is_loopback(),
        Some(url::Host::Ipv6(addr)) => addr.is_loopback(),
        None => false,
    };
    if parsed.scheme() != "https" && !is_loopback && !(plain_http && private_address(text)) {
        return Err(ConnectionError::new("Invalid endpoint URL."));
    }
    Ok(text.trim_end_matches('/').to_string())
}

/// Validate one of the "Advanced" settings a connection may carry.
pub fn validate_advanced(values: &Map<String, Value>) -> Result<(), ConnectionError> {
    for (key, value) in values {
        if value.is_null() {
            continue;
        }
        match key.as_str() {
            "compaction" => validate_compaction(Some(value)).map_err(ConnectionError::new)?,
            "api_base" => {
                endpoint(value)?;
            }
            "gateway" => {
                let Some(gw) = value.as_object() else {
                    return Err(ConnectionError::new(
                        "Gateway uses api_base, api_key_env, accounts and optional anthropic_api_base.",
                    ));
                };
                let allowed = ["api_base", "api_key_env", "accounts", "anthropic_api_base"];
                require(
                    gw.keys().all(|k| allowed.contains(&k.as_str())),
                    "Gateway uses api_base, api_key_env, accounts and optional anthropic_api_base.",
                )?;
                endpoint(gw.get("api_base").unwrap_or(&Value::Null))?;
                if let Some(base) = gw.get("anthropic_api_base").filter(|v| !v.is_null()) {
                    endpoint(base)?;
                }
                let accounts = gw.get("accounts").cloned().unwrap_or_else(|| json!({}));
                let accounts_ok = accounts
                    .as_object()
                    .map(|a| a.len() <= 100 && a.iter().all(|(k, v)| v.is_string() && !k.is_empty()))
                    .unwrap_or(false);
                require(
                    accounts_ok,
                    "Gateway accounts must map model prefixes to account names.",
                )?;
                let key_env = gw.get("api_key_env").cloned().unwrap_or(Value::from("OPENAI_API_KEY"));
                require(
                    key_env.as_str().map(is_env_name).unwrap_or(false),
                    "Choose the environment variable containing the gateway key.",
                )?;
            }
            "provider" => {
                require(
                    value.as_str().and_then(ProviderKind::parse).is_some(),
                    "Unknown provider.",
                )?;
            }
            "auth" => require(
                matches!(value.as_str(), Some("auto" | "chatgpt" | "api_key" | "google" | "none")),
                "Unknown authentication method.",
            )?,
            "api_key_env" => require(
                value.as_str().map(is_env_name).unwrap_or(false),
                "Choose the environment variable containing the API key.",
            )?,
            "service_tier" => {
                let ok = value
                    .as_str()
                    .map(|s| !s.is_empty() && s.chars().count() <= 100 && !s.chars().any(char::is_whitespace))
                    .unwrap_or(false);
                require(
                    ok,
                    "Service tier must be a nonempty name, or null to leave it unspecified.",
                )?;
            }
            "context_window" | "max_output_tokens" => {
                let ok = value.as_i64().map(|n| (1..=100_000_000).contains(&n)).unwrap_or(false);
                require(ok, &format!("Invalid {key} token limit."))?;
            }
            "image_max_bytes" => {
                let ok = value
                    .as_i64()
                    .map(|n| {
                        (crate::attachments::OUTPUT_MIN as i64..=crate::attachments::OUTPUT_MAX as i64).contains(&n)
                    })
                    .unwrap_or(false);
                require(ok, "Invalid image byte limit.")?;
            }
            "model_options" => {
                let ok = value.as_object().map(|o| o.len() <= 200).unwrap_or(false);
                require(ok, "Model options must be an object of model IDs.")?;
                let allowed = [
                    "context_window",
                    "max_output_tokens",
                    "image_max_bytes",
                    "reasoning_effort",
                    "request_extra",
                    "service_tier",
                ];
                for (model, options) in value.as_object().unwrap() {
                    let options_ok = options
                        .as_object()
                        .map(|o| o.keys().all(|k| allowed.contains(&k.as_str())))
                        .unwrap_or(false);
                    require(
                        !model.is_empty() && model.chars().count() <= 1000 && options_ok,
                        "Invalid model options.",
                    )?;
                    validate_advanced(options.as_object().unwrap())?;
                }
            }
            "request_extra" | "shell_environment_policy" => {
                require(value.is_object(), &format!("{key} must be a JSON object."))?;
            }
            "bash_timeout_s" | "retry_budget_s" => {
                let ok = value.as_f64().map(|n| (1.0..=86400.0).contains(&n)).unwrap_or(false);
                require(ok, &format!("{key} must be 1–86400 seconds."))?;
            }
            "request_max_retries" | "stream_max_retries" => {
                let ok = value.as_i64().map(|n| (0..=100).contains(&n)).unwrap_or(false);
                require(ok, &format!("{key} must be 0–100 retries."))?;
            }
            "stream_idle_timeout_ms" => {
                let ok = value.as_i64().map(|n| (1..=86_400_000).contains(&n)).unwrap_or(false);
                require(ok, "stream_idle_timeout_ms must be 1–86400000 milliseconds.")?;
            }
            "unbounded_connection_retries" => {
                require(
                    value.is_boolean(),
                    "unbounded_connection_retries must be true or false.",
                )?;
            }
            _ => {
                let ok = value.as_str().map(|s| s.chars().count() <= 1000).unwrap_or(false);
                require(ok, &format!("Invalid {key}."))?;
            }
        }
    }
    Ok(())
}

fn is_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The compaction setting's shape (`drakon.runtime.compaction.validate`).
pub fn validate_compaction(value: Option<&Value>) -> Result<(), String> {
    let Some(value) = value else { return Ok(()) };
    if value.is_null() {
        return Ok(());
    }
    let Some(obj) = value.as_object() else {
        return Err("compaction must be a JSON object".into());
    };
    let defaults = ["enabled", "threshold_tokens", "reserve_tokens", "keep_recent_tokens"];
    if obj
        .keys()
        .any(|k| !defaults.contains(&k.as_str()) && k != "model_overrides")
    {
        return Err("unknown compaction setting".into());
    }
    if let Some(enabled) = obj.get("enabled") {
        if !enabled.is_boolean() {
            return Err("compaction.enabled must be true or false".into());
        }
    }
    fn budgets(obj: &Map<String, Value>) -> Result<(), String> {
        for key in ["threshold_tokens", "reserve_tokens", "keep_recent_tokens"] {
            let Some(n) = obj.get(key) else { continue };
            if key == "threshold_tokens" && n.is_null() {
                continue;
            }
            let least = if key == "threshold_tokens" { 1 } else { 0 };
            let ok = n
                .as_i64()
                .map(|v| v >= least && (v as f64) <= 9007199254740991.0)
                .unwrap_or(false);
            if !ok {
                let label = if key == "threshold_tokens" {
                    "positive"
                } else {
                    "non-negative"
                };
                return Err(format!("compaction.{key} must be a {label} safe integer"));
            }
        }
        Ok(())
    }
    budgets(obj)?;
    if let Some(overrides) = obj.get("model_overrides") {
        let Some(overrides) = overrides.as_object() else {
            return Err("compaction.model_overrides must be an object".into());
        };
        for (key, entry) in overrides {
            if !key.contains('/') || !entry.is_object() {
                return Err("compaction.model_overrides uses provider/model keys and object values".into());
            }
            let entry = entry.as_object().unwrap();
            if entry
                .keys()
                .any(|k| !["threshold_tokens", "reserve_tokens", "keep_recent_tokens"].contains(&k.as_str()))
            {
                return Err("model compaction overrides only accept token budgets".into());
            }
            budgets(entry)?;
        }
    }
    Ok(())
}

/// A connection config as it is stored: only known settings, no nulls, a provider, and a checked address.
pub fn validate(config: &Value) -> Result<Map<String, Value>, ConnectionError> {
    validate_on(config, false)
}

fn validate_on(config: &Value, plain_http: bool) -> Result<Map<String, Value>, ConnectionError> {
    let Some(obj) = config.as_object() else {
        return Err(ConnectionError::new("Unknown connection setting."));
    };
    require(
        obj.keys().all(|k| session::connection_settings().contains(&k.as_str())),
        "Unknown connection setting.",
    )?;
    let size = serde_json::to_string(config).map(|s| s.chars().count()).unwrap_or(0);
    require(size <= 100_000, "Connection is too large.")?;
    if let Some(base) = obj.get("api_base").and_then(Value::as_str) {
        require(
            !base.contains('{'),
            "Fill in the region, resource or project in the service's address.",
        )?;
    }
    let is_google = obj.get("auth").and_then(Value::as_str) == Some("google");
    let mut advanced = obj.clone();
    if plain_http && !is_google && obj.get("api_base").is_some_and(Value::is_string) {
        // Checked below, where what the person accepted counts.
        advanced.remove("api_base");
    }
    validate_advanced(&advanced)?;
    let mut cleaned: Map<String, Value> = obj
        .iter()
        .filter(|(_, v)| !v.is_null())
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    cleaned
        .entry("provider")
        .or_insert_with(|| Value::from(ProviderKind::Responses.as_str()));
    let kind = provider_of(&cleaned);
    require(
        cleaned.get("auth").and_then(Value::as_str) != Some("none") || kind != ProviderKind::Anthropic,
        "Anthropic Messages currently requires an API key; use an API-key connection.",
    )?;
    if kind == ProviderKind::ClaudeAgent {
        require(
            matches!(
                cleaned.get("auth").and_then(Value::as_str),
                None | Some("auto" | "none")
            ),
            "A Claude plan is signed in to with `claude auth login`; it takes no other sign-in.",
        )?;
        require(
            ["api_base", "api_key_env", "gateway", "request_extra"]
                .iter()
                .all(|key| !truthy(cleaned.get(*key))),
            "A Claude plan is reached through the claude program; it takes no address, key or extra request fields.",
        )?;
    }
    if cleaned.get("auth").and_then(Value::as_str) == Some("google") {
        require(
            matches!(kind, ProviderKind::Chat | ProviderKind::Anthropic) && !truthy(cleaned.get("gateway")),
            "The Google Cloud sign-in is for Vertex AI's Chat Completions or Claude.",
        )?;
        let base = cleaned.get("api_base").and_then(Value::as_str).unwrap_or("");
        require(
            !plain_http && is_google_endpoint(base),
            "Google Cloud sign-in requires an HTTPS googleapis.com endpoint.",
        )?;
        static VERTEX_RE: OnceLock<regex::Regex> = OnceLock::new();
        let vertex = VERTEX_RE
            .get_or_init(|| regex::Regex::new(r"^https://[^/]+/v1/projects/([^/]+)/locations/([^/]+)/?$").unwrap());
        require(
            kind != ProviderKind::Anthropic || vertex.is_match(base),
            "Claude on Vertex AI is reached at https://aiplatform.googleapis.com/v1/projects/<project>/locations/<location>.",
        )?;
    }
    if cleaned.get("auth").and_then(Value::as_str) == Some("chatgpt") {
        let base = cleaned
            .get("api_base")
            .and_then(Value::as_str)
            .unwrap_or("https://api.openai.com/v1")
            .trim_end_matches('/');
        require(
            kind == ProviderKind::Responses && !truthy(cleaned.get("gateway")) && base == "https://api.openai.com/v1",
            "ChatGPT sign-in requires the official OpenAI Responses endpoint.",
        )?;
    }
    if let Some(base) = cleaned.get("api_base").and_then(Value::as_str).map(str::to_string) {
        let checked = endpoint_on(&Value::from(base), plain_http && !is_google)?;
        cleaned.insert("api_base".into(), Value::from(checked));
    }
    Ok(cleaned)
}

/// The model list a connection saves: nonempty IDs without control characters, de-duplicated in order, within the
/// same bounds as the rest of a connection.
pub fn clean_models(models: &Value) -> Result<Vec<String>, ConnectionError> {
    let Some(items) = models.as_array() else {
        return Err(ConnectionError::new("models is a list of model IDs."));
    };
    let mut clean: Vec<String> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for item in items {
        let Some(name) = item.as_str() else {
            return Err(ConnectionError::new("models is a list of model IDs."));
        };
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        require(
            name.chars().count() <= 1000,
            &format!("Each model ID is 1-1000 characters (got {}).", name.chars().count()),
        )?;
        require(
            !name.chars().any(|c| (c as u32) < 32 || c == '\u{7f}'),
            "Each model ID must be a single line without control characters.",
        )?;
        if seen.insert(name) {
            clean.push(name.to_string());
        }
    }
    require(
        clean.len() <= 1000,
        &format!("models is a list of up to 1000 model IDs (got {}).", clean.len()),
    )?;
    let size = serde_json::to_string(&clean).map(|s| s.chars().count()).unwrap_or(0);
    require(
        size <= 100_000,
        &format!("models is a list whose JSON is up to 100000 characters (got {size})."),
    )?;
    Ok(clean)
}

/// The model list saved for the connection a config names, when the profile still describes the same service: an old
/// session whose profile's endpoint was edited keeps discovering, as does a config without a connection or with a
/// gateway that changed.
pub fn saved_models(cfg: &Map<String, Value>) -> Option<Vec<String>> {
    let settings = session::load_settings();
    let profiles = settings.get("connections").and_then(Value::as_object)?;
    let profile = profiles.get(cfg.get("connection_id").and_then(Value::as_str)?)?;
    let models = profile.get("models")?.as_array()?;
    if models.is_empty()
        || !models
            .iter()
            .all(|m| m.as_str().map(|s| !s.is_empty()).unwrap_or(false))
    {
        return None;
    }
    let config = profile.get("config")?.as_object()?;
    if cfg.get("gateway") != config.get("gateway") {
        return None;
    }
    if !truthy(cfg.get("gateway")) && identity(cfg) != identity(config) {
        return None;
    }
    Some(models.iter().filter_map(Value::as_str).map(str::to_string).collect())
}

/// A connection operation: save, activate, delete or models.
#[derive(Debug, Clone, Default)]
pub struct Mutation {
    pub operation: String,
    pub id: Option<String>,
    pub name: Option<String>,
    pub config: Option<Value>,
    pub key: Option<String>,
    pub remove_key: bool,
    pub default: Option<bool>,
    pub confirm: Option<bool>,
    pub models: Option<Value>,
    pub model: Option<Value>,
    /// The person was told that plain HTTP to this private address can be read on their network, and accepted it.
    pub plain_http: bool,
}

/// What a mutation changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MutationOutcome {
    pub id: Option<String>,
    pub ok: bool,
    pub check_required: bool,
}

static ID_PATTERN: OnceLock<regex::Regex> = OnceLock::new();

fn id_pattern() -> &'static regex::Regex {
    ID_PATTERN.get_or_init(|| regex::Regex::new(r"^[A-Za-z0-9_-]{1,80}$").unwrap())
}

/// Save, activate, delete or set a connection's models, writing `config.json` under its lock.
pub fn mutate(request: &Mutation) -> Result<MutationOutcome, ConnectionError> {
    let default = request.default;
    let confirm = request.confirm;
    let remove_key = request.remove_key;
    let operation = if request.operation.is_empty() {
        "save"
    } else {
        request.operation.as_str()
    };
    require(
        matches!(operation, "save" | "activate" | "delete" | "models"),
        "Unknown connection operation.",
    )?;
    let mut cid = request.id.clone();
    require(
        cid.as_deref().map(|c| id_pattern().is_match(c)).unwrap_or(true),
        "Invalid connection ID.",
    )?;
    let mut config = if operation == "save" {
        Some(validate_on(
            request.config.as_ref().unwrap_or(&Value::Null),
            request.plain_http,
        )?)
    } else {
        None
    };
    let name = request.name.clone().unwrap_or_default();
    if operation == "save" {
        require(
            !name.trim().is_empty() && name.trim().chars().count() <= 80,
            "Name the connection (1–80 characters).",
        )?;
        require(
            request
                .key
                .as_deref()
                .map(|k| !k.trim().is_empty() && k.trim().chars().count() <= 20000)
                .unwrap_or(true),
            "Invalid API key.",
        )?;
        require(
            !(request.key.is_some() && remove_key),
            "Choose either replacing or removing the key.",
        )?;
    }
    let models = if operation == "models" {
        Some(clean_models(request.models.as_ref().unwrap_or(&Value::Null))?)
    } else {
        None
    };
    if operation == "models" {
        require(cid.is_some(), "Choose a connection.")?;
    }
    let mut check_required = false;
    let _lock = session::settings_lock().map_err(|e| ConnectionError::new(e.to_string()))?;
    let mut data = materialize(&session::read_settings().map_err(|e| ConnectionError::new(e.0))?)?;
    if let Some(id) = &cid {
        let exists = data
            .get("connections")
            .and_then(Value::as_object)
            .map(|p| p.contains_key(id))
            .unwrap_or(false);
        require(exists, "Connection not found.")?;
    }
    let active = data
        .get("active_connection")
        .and_then(Value::as_str)
        .map(str::to_string);
    match operation {
        "save" => {
            let cfg = config.as_mut().expect("validated");
            if cid.as_deref() == active.as_deref() || default == Some(true) {
                let has_model = truthy(cfg.get("model")) || session::default_models(provider_of(cfg)).is_some();
                require(
                    has_model,
                    "Choose a default model before using this connection for new conversations.",
                )?;
            }
            let count = data
                .get("connections")
                .and_then(Value::as_object)
                .map(|p| p.len())
                .unwrap_or(0);
            require(cid.is_some() || count < 100, "At most 100 connections may be saved.")?;
            let id = cid
                .clone()
                .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string()[..12].to_string());
            // Custom connections get isolated credentials unless the person explicitly shares a variable (and those
            // signed by a sign-in take none).
            let kind = provider_of(cfg);
            let auth_mode = cfg.get("auth").and_then(Value::as_str);
            if !truthy(cfg.get("api_key_env"))
                && !truthy(cfg.get("gateway"))
                && id != "current"
                && !matches!(auth_mode, Some("google" | "none" | "chatgpt"))
            {
                let env_id = id.to_uppercase().replace('-', "_");
                cfg.insert(
                    "api_key_env".into(),
                    Value::from(format!("DRAKON_CONNECTION_{env_id}_API_KEY")),
                );
            }
            let previous = data
                .get("connections")
                .and_then(Value::as_object)
                .and_then(|p| p.get(&id))
                .cloned();
            let previous_config = previous
                .as_ref()
                .and_then(|p| p.get("config"))
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            check_required = previous.is_none()
                || identity(&previous_config) != identity(cfg)
                || request.key.is_some()
                || remove_key;
            if request.key.is_some() || remove_key {
                let env = cfg
                    .get("gateway")
                    .and_then(|g| g.get("api_key_env"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| providers::key_env(cfg, providers::get(kind)));
                let Some(env) = env else {
                    return Err(ConnectionError::new(
                        "Name the environment variable that holds the key for this address.",
                    ));
                };
                save_api_key(&env, request.key.as_deref().map(str::trim))?;
            }
            if cid.as_deref() == active.as_deref() {
                for setting in session::connection_settings() {
                    data.remove(*setting);
                }
                data.extend(cfg.clone());
            }
            let mut profile = Map::new();
            profile.insert("name".into(), Value::from(name.trim()));
            profile.insert("config".into(), Value::Object(cfg.clone()));
            // A rename or model save keeps a saved list; any other hand-edited value is dropped here.
            if let Some(kept) = previous
                .as_ref()
                .and_then(|p| p.get("models"))
                .and_then(Value::as_array)
            {
                if !kept.is_empty() {
                    profile.insert("models".into(), Value::Array(kept.clone()));
                }
            }
            if let Some(profiles) = data.get_mut("connections").and_then(Value::as_object_mut) {
                profiles.insert(id.clone(), Value::Object(profile));
            }
            cid = Some(id);
            if default == Some(true) {
                activate(&mut data, cid.as_deref().unwrap_or_default())?;
            }
        }
        "activate" => {
            let id = cid
                .clone()
                .filter(|c| !c.is_empty())
                .ok_or_else(|| ConnectionError::new("Choose a connection."))?;
            let mut cfg = data
                .get("connections")
                .and_then(|c| c.get(&id))
                .and_then(|p| p.get("config"))
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if let Some(model_val) = request.model.as_ref().filter(|v| !v.is_null()) {
                let Some(model) = model_val.as_str() else {
                    return Err(ConnectionError::new("Choose a model (1–200 characters)."));
                };
                // A pick from the grouped picker for a connection without a default model: only the model is set on
                // the stored profile, never a config snapshot from the client.
                require(
                    !model.trim().is_empty() && model.trim().chars().count() <= 200,
                    "Choose a model (1–200 characters).",
                )?;
                cfg.insert("model".into(), Value::from(model.trim()));
                if let Some(profiles) = data.get_mut("connections").and_then(Value::as_object_mut) {
                    if let Some(profile) = profiles.get_mut(&id).and_then(Value::as_object_mut) {
                        profile.insert("config".into(), Value::Object(cfg.clone()));
                    }
                }
            }
            let kind = provider_of(&cfg);
            require(
                truthy(cfg.get("model")) || session::default_models(kind).is_some(),
                "Choose a default model before using this connection for new conversations.",
            )?;
            activate(&mut data, &id)?;
        }
        "models" => {
            let id = cid.clone().unwrap_or_default();
            let list = models.clone().unwrap_or_default();
            if let Some(profiles) = data.get_mut("connections").and_then(Value::as_object_mut) {
                if let Some(profile) = profiles.get_mut(&id).and_then(Value::as_object_mut) {
                    if list.is_empty() {
                        profile.remove("models");
                    } else {
                        profile.insert(
                            "models".into(),
                            Value::Array(list.into_iter().map(Value::from).collect()),
                        );
                    }
                }
            }
        }
        _ => {
            let id = cid
                .clone()
                .filter(|c| !c.is_empty())
                .ok_or_else(|| ConnectionError::new("Choose another default connection before deleting this one."))?;
            require(
                Some(id.as_str()) != active.as_deref(),
                "Choose another default connection before deleting this one.",
            )?;
            require(confirm == Some(true), "Confirm connection removal.")?;
            if let Some(profiles) = data.get_mut("connections").and_then(Value::as_object_mut) {
                profiles.remove(&id);
            }
        }
    }
    // Removing a connection never removes a shared key or changes existing sessions.
    if session::write_settings(&data).is_err() {
        return Err(ConnectionError::new(
            "Could not save the connection. A submitted credential change may already be saved; check disk \
             permissions and try again.",
        ));
    }
    Ok(MutationOutcome {
        id: cid,
        ok: true,
        check_required,
    })
}

/// Forget a connection, the active one too: another that can be used takes its place, or none does. Its saved key goes
/// with it unless another connection uses the same one. Returns the connection now active.
pub fn disconnect(id: &str) -> Result<Option<String>, ConnectionError> {
    let _lock = session::settings_lock().map_err(|e| ConnectionError::new(e.to_string()))?;
    let mut data = materialize(&session::read_settings().map_err(|e| ConnectionError::new(e.0))?)?;
    let key_of = |profile: &Value| {
        let config = profile.get("config").and_then(Value::as_object)?;
        if matches!(
            config.get("auth").and_then(Value::as_str),
            Some("chatgpt" | "google" | "none")
        ) {
            return None;
        }
        let gateway = config
            .get("gateway")
            .and_then(|g| g.get("api_key_env"))
            .and_then(Value::as_str);
        gateway
            .map(str::to_string)
            .or_else(|| providers::key_env(config, providers::get(provider_of(config))))
    };
    let profiles = data
        .get("connections")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let gone = profiles
        .get(id)
        .ok_or_else(|| ConnectionError::new("Connection not found."))?;
    let mut active = data
        .get("active_connection")
        .and_then(Value::as_str)
        .map(str::to_string);
    if active.as_deref() == Some(id) {
        let store = Store::default();
        let saved_keys = store.api_keys();
        let has_login = store.has_login();
        let usable = |config: &Map<String, Value>| {
            credential_with(config, &saved_keys, has_login)["ready"] == Value::Bool(true)
                && (truthy(config.get("model")) || session::default_models(provider_of(config)).is_some())
        };
        active = profiles
            .iter()
            .filter(|(cid, _)| cid.as_str() != id)
            .find(|(_, p)| p.get("config").and_then(Value::as_object).is_some_and(usable))
            .map(|(cid, _)| cid.clone());
        match &active {
            Some(next) => activate(&mut data, next)?,
            None => {
                for key in session::connection_settings() {
                    data.remove(*key);
                }
                data.remove("active_connection");
            }
        }
    }
    if let Some(saved) = data.get_mut("connections").and_then(Value::as_object_mut) {
        saved.remove(id);
    }
    session::write_settings(&data).map_err(|e| ConnectionError::new(e.to_string()))?;
    if let Some(env) = key_of(gone) {
        let shared = profiles
            .iter()
            .any(|(cid, p)| cid != id && key_of(p).as_deref() == Some(env.as_str()));
        if !shared {
            save_api_key(&env, None)?;
        }
    }
    Ok(active)
}

/// Save a key under an environment variable's name in auth.json (the runtime's private store).
pub fn save_api_key(name: &str, value: Option<&str>) -> Result<(), ConnectionError> {
    Store::default()
        .set_api_key(name, value)
        .map(|_| ())
        .map_err(|e| ConnectionError::new(e.to_string()))
}

/// The config a new session would get were `cid` active: the models route answers what a saved connection's picker
/// shows without activating it. The active connection's gateway and overrides must not leak into it.
pub fn picker_config(cid: Option<&str>, cwd: &Path) -> Result<Map<String, Value>, ConnectionError> {
    let data = materialize(&session::read_settings().map_err(|e| ConnectionError::new(e.0))?)?;
    let Some(cid) = cid else {
        return Err(ConnectionError::new("Connection not found."));
    };
    let Some(profile) = data.get("connections").and_then(|c| c.get(cid)) else {
        return Err(ConnectionError::new("Connection not found."));
    };
    let config = profile
        .get("config")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut overrides = Map::new();
    overrides.insert(
        "provider".into(),
        config
            .get("provider")
            .cloned()
            .unwrap_or_else(|| Value::from(ProviderKind::Responses.as_str())),
    );
    let mut cfg = session::new_config(cwd, true, &overrides).map_err(|e| ConnectionError::new(e.to_string()))?;
    // Do not let the active connection's gateway or model overrides leak into the selected connection.
    for key in session::connection_settings()
        .iter()
        .copied()
        .chain(["accounts", "model_defaults", "connection_id"])
    {
        cfg.remove(key);
    }
    let kind = provider_of(&config);
    let provider = providers::get(kind);
    cfg.insert("provider".into(), Value::from(kind.as_str()));
    cfg.insert("api_base".into(), Value::from(provider.api_base));
    cfg.insert("api_key_env".into(), Value::Null);
    cfg.insert("auth".into(), Value::from("auto"));
    cfg.insert("gateway".into(), Value::Null);
    cfg.extend(config.clone());
    // The provider's own key only at the provider's own address.
    cfg.insert(
        "api_key_env".into(),
        providers::key_env(&cfg, provider)
            .map(Value::from)
            .unwrap_or(Value::Null),
    );
    // A profile without an explicit model runs the provider's default (new_config sets it); current answers it.
    if !cfg.contains_key("model") {
        cfg.insert(
            "model".into(),
            session::default_models(kind).map(Value::from).unwrap_or(Value::Null),
        );
    }
    if let Some(gw) = config.get("gateway").and_then(Value::as_object) {
        let model = config
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or(session::DEFAULT_MODEL);
        for (k, v) in session::gateway_route(model, gw) {
            cfg.insert(k, v);
        }
    }
    cfg.insert("connection_id".into(), Value::from(cid));
    Ok(cfg)
}

/// A `{provider, api_base, api_key_env, ...}` line for the terminal's connection list.
pub fn describe(config: &Map<String, Value>) -> String {
    let kind = provider_of(config);
    if kind == ProviderKind::ClaudeAgent {
        return format!("{} · your Claude plan", label(config));
    }
    let provider = providers::get(kind);
    let base = config
        .get("api_base")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(provider.api_base);
    format!(
        "{} · {} · {}",
        label(config),
        if base.is_empty() { "(no address)" } else { base },
        providers::key_env(config, provider).unwrap_or_else(|| "(no key)".into())
    )
}

/// A settings value as the person would read it (`None`, `True`, numbers, strings).
pub fn shown(value: Option<&Value>) -> String {
    display_value(value.unwrap_or(&Value::Null))
}

#[cfg(test)]
mod tests;
