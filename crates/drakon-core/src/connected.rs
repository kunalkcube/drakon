//! The providers Drakon is connected to: the models each offers, and the settings that move a session to one. A
//! provider is a saved connection (`crate::connections`); the person picks models and never has to know. Shared
//! by the terminal interface and ACP.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use drakon_runtime::agent::Agent;
use drakon_runtime::auth::{AuthStore, RefreshError, REFRESH_MARGIN_S};
use drakon_runtime::providers::ReqwestTransport;
use drakon_runtime::providers_claude::{self, Plan, PlanError};
use serde_json::{json, Map, Value};

use crate::auth::{AuthSnapshot, Store};
use crate::connections;
use crate::home::epoch_secs;
use crate::providers;
use crate::session::{self, truthy, ProviderKind};

const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(10);

async fn run_blocking<F, T>(f: F) -> Result<T, String>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let home = crate::home::home_override();
    tokio::task::spawn_blocking(move || match home {
        Some(path) => crate::home::with_home_override(path, f),
        None => f(),
    })
    .await
    .map_err(|err| err.to_string())
}

/// A connected provider, as the model list shows it.
#[derive(Clone, Debug)]
pub struct Provider {
    pub id: String,
    pub name: String,
    /// What it is reached with: "your plan", "API key", or the address of a server of one's own.
    pub note: String,
    pub config: Map<String, Value>,
    /// What it offers, as far as is known here: the list the person pinned, else the last one it answered.
    pub models: Vec<String>,
    /// The person chose this list, so the provider is not asked for another.
    pub pinned: bool,
    /// When the provider last answered (seconds since the epoch).
    pub listed_at: Option<f64>,
    /// Why nothing can be sent to it as it is.
    pub problem: Option<&'static str>,
}

/// Why a provider's models could not be listed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Trouble {
    /// The sign-in is over, or was never there.
    SignIn,
    /// It answered that the key is not good.
    Refused,
    /// Nothing is published where the list would be.
    Unlisted,
    /// It answered with a list of nothing.
    Empty,
    Offline,
    Status(u16),
    /// The selected key is malformed; it was not sent.
    InvalidKey,
    /// The program that has the sign-in is not installed.
    NotInstalled,
}

impl Trouble {
    fn of(error: &str) -> Self {
        match error
            .strip_prefix("HTTP ")
            .and_then(|status| status.parse::<u16>().ok())
        {
            Some(401 | 403) => Self::Refused,
            Some(404 | 405) => Self::Unlisted,
            Some(status) => Self::Status(status),
            None => Self::Offline,
        }
    }

    /// Whether signing in again, or another key, is what it takes.
    pub fn wants_credentials(&self) -> bool {
        matches!(self, Self::SignIn | Self::Refused)
    }
}

impl std::fmt::Display for Trouble {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SignIn => f.write_str("signed out"),
            Self::Refused => f.write_str("the key was refused"),
            Self::Unlisted | Self::Empty => f.write_str("does not list its models"),
            Self::Offline => f.write_str("offline"),
            Self::Status(status) => write!(f, "answered HTTP {status}"),
            Self::InvalidKey => f.write_str("the key has unexpected characters"),
            Self::NotInstalled => f.write_str("not installed"),
        }
    }
}

/// A setting that is a text; "" when it is not there.
pub fn text<'a>(config: &'a Map<String, Value>, key: &str) -> &'a str {
    config.get(key).and_then(Value::as_str).unwrap_or("")
}

/// Whether a config's requests go through the person's `claude` program, on their Claude plan.
pub fn on_claude_plan(config: &Map<String, Value>) -> bool {
    providers::of_config(config).kind == ProviderKind::ClaudeAgent
}

/// The host (and port) of a service's address.
pub fn host(config: &Map<String, Value>) -> String {
    let gateway = config.get("gateway").and_then(Value::as_object);
    let base = gateway.map_or_else(|| text(config, "api_base"), |gw| text(gw, "api_base"));
    let address = base.split_once("://").map_or(base, |(_, rest)| rest);
    let authority = address.split(['/', '?', '#']).next().unwrap_or("");
    authority.rsplit('@').next().unwrap_or("").to_string()
}

/// Whether a config's requests are signed by the ChatGPT sign-in (or would be, were there one).
pub fn on_plan(config: &Map<String, Value>) -> bool {
    let auth = Store::default().snapshot();
    on_plan_with(config, &auth)
}

fn on_plan_with(config: &Map<String, Value>, auth: &AuthSnapshot) -> bool {
    if text(config, "auth") == "chatgpt" || connections::plan_signs_with(config, auth.has_login, &auth.api_keys) {
        return true;
    }
    // Left to itself ("auto") it was the plan's, when the account is still known here and there is no key instead.
    let provider = providers::of_config(config);
    let base = text(config, "api_base");
    matches!(text(config, "auth"), "" | "auto")
        && provider.kind == ProviderKind::Responses
        && !truthy(config.get("gateway"))
        && (base.is_empty() || base.trim_end_matches('/') == provider.api_base)
        && providers::api_key_with(providers::key_env(config, provider).as_deref(), &auth.api_keys).is_none()
        && auth.has_active
}

fn described_with(name: &str, config: &Map<String, Value>, auth: &AuthSnapshot) -> (String, String) {
    let generic = name == "Current connection";
    let plan = on_plan_with(config, auth);
    let (own, note) = if plan {
        ("ChatGPT".to_string(), "your plan".to_string())
    } else if on_claude_plan(config) {
        (connections::label(config), "your plan".into())
    } else if text(config, "auth") == "google" {
        ("Google Cloud".into(), "your project".into())
    } else {
        match connections::label(config).as_str() {
            "Current connection" | "Gateway" => (host(config), host(config)),
            label => (label.to_string(), "API key".into()),
        }
    };
    // "OpenAI" is what a connection was called before it was known to be the plan's.
    let renamed = generic || (name == "OpenAI" && plan);
    let name = if renamed { own } else { name.to_string() };
    let note = if note == name { String::new() } else { note };
    (name, note)
}

fn problem_with(config: &Map<String, Value>, auth: &AuthSnapshot) -> Option<&'static str> {
    credentials_problem_with(config, auth)?;
    if on_claude_plan(config) {
        return Some("not installed");
    }
    let signed = on_plan_with(config, auth) || text(config, "auth") == "google";
    Some(if signed { "signed out" } else { "no API key" })
}

/// The lists providers answered, kept beside what is known of each model.
fn listed_from(cache: &Map<String, Value>, id: &str) -> Option<(f64, Vec<String>)> {
    let entry = cache.get("listed")?.get(id)?;
    let names = entry.get("models")?.as_array()?;
    Some((
        entry.get("at")?.as_f64()?,
        names.iter().filter_map(Value::as_str).map(str::to_string).collect(),
    ))
}

/// Keep the list a provider answered, for the next time it is shown.
pub fn remember_models(id: &str, models: &[String]) -> Result<(), String> {
    remember_listing(id, json!({"at": epoch_secs(), "models": models}))
}

fn remember_listing(id: &str, entry: Value) -> Result<(), String> {
    let _lock = session::settings_lock().map_err(|e| e.to_string())?;
    let mut cache = session::models_cache();
    let all = cache.entry("listed").or_insert_with(|| json!({}));
    if !all.is_object() {
        *all = json!({});
    }
    all[id] = entry;
    let path = crate::home::drakon_home().join("models.json");
    crate::home::atomic_write_json(&path, &Value::Object(cache)).map_err(|e| e.to_string())
}

/// Every connected provider, by name.
pub fn providers() -> Vec<Provider> {
    let Ok(settings) = session::read_settings() else {
        return Vec::new();
    };
    let auth = Store::default().snapshot();
    let Ok(state) = connections::saved_from(&settings, &auth.api_keys, auth.has_login) else {
        return Vec::new();
    };
    let cache = session::models_cache();
    let saved = settings.get("connections").and_then(Value::as_object);
    let mut found: Vec<Provider> = state
        .get("items")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let id = item.get("id")?.as_str()?.to_string();
            let config = item.get("config")?.as_object()?.clone();
            let problem = problem_with(&config, &auth);
            // A first start has settings for a provider it was never connected to, and connecting another saves them.
            let empty = id == "current" && config.keys().all(|key| key == "provider");
            if problem.is_some() && (empty || !saved.is_some_and(|saved| saved.contains_key(&id))) {
                return None;
            }
            let (name, note) = described_with(item.get("name").and_then(Value::as_str).unwrap_or(""), &config, &auth);
            let pinned: Vec<String> = item
                .get("models")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|m| m.as_str().map(str::to_string))
                .collect();
            let is_pinned = !pinned.is_empty();
            let (listed_at, mut models) = match listed_from(&cache, &id) {
                _ if is_pinned => (None, pinned),
                Some((at, models)) => (Some(at), models),
                None => (None, Vec::new()),
            };
            let chosen = text(&config, "model");
            let offered = item.get("default_model").and_then(Value::as_str).unwrap_or("");
            let own = if chosen.is_empty() && models.is_empty() {
                offered
            } else {
                chosen
            };
            if !own.is_empty() && !models.iter().any(|m| m == own) {
                models.insert(0, own.to_string());
            }
            Some(Provider {
                id,
                name,
                note,
                config,
                models,
                pinned: is_pinned,
                listed_at,
                problem,
            })
        })
        .collect();
    found.sort_by_key(|p| p.name.to_lowercase());
    found
}

/// The provider a session's requests go to. None when it was started on one that is not saved (`--api-base`).
pub fn current<'a>(providers: &'a [Provider], cfg: &Map<String, Value>) -> Option<&'a Provider> {
    let same = |p: &&Provider| {
        if truthy(cfg.get("gateway")) {
            // A gateway's route changes with the model; the gateway is the provider.
            return cfg.get("gateway") == p.config.get("gateway");
        }
        !truthy(p.config.get("gateway")) && connections::identity(cfg) == connections::identity(&p.config)
    };
    let id = text(cfg, "connection_id");
    providers
        .iter()
        .find(|p| p.id == id && same(p))
        .or_else(|| providers.iter().find(same))
}

/// The provider a model typed by name belongs to, when it is not the session's own: the only other one that has it.
pub fn provider_of<'a>(providers: &'a [Provider], cfg: &Map<String, Value>, model: &str) -> Option<&'a Provider> {
    let own = current(providers, cfg);
    let has = |p: &Provider| p.models.iter().any(|m| m == model);
    if truthy(cfg.get("gateway")) || own.is_some_and(has) {
        return None;
    }
    let mut others = providers.iter().filter(|p| p.problem.is_none() && has(p));
    let found = others.next()?;
    others.next().is_none().then_some(found)
}

/// Ask the service `cfg` names for its models. `key` is one that is being tried and not saved yet.
pub async fn discover(cfg: &Map<String, Value>, key: Option<&str>) -> Result<Vec<String>, Trouble> {
    let gateway = cfg
        .get("gateway")
        .and_then(Value::as_object)
        .filter(|gw| !text(gw, "api_base").is_empty());
    let provider = providers::of_config(cfg);
    let mut kind = provider.kind;
    if kind == ProviderKind::ClaudeAgent {
        let plan = claude_plan().await.map_err(|err| match err {
            PlanError::Missing => Trouble::NotInstalled,
            PlanError::SignedOut(_) => Trouble::SignIn,
            PlanError::Failed(_) => Trouble::Offline,
        })?;
        return nonempty(plan.models.into_iter().map(|m| m.id).collect());
    }
    if text(cfg, "auth") == "google" {
        return Err(Trouble::Unlisted);
    }
    let (base, env) = match gateway {
        Some(gw) => {
            kind = ProviderKind::Chat;
            (text(gw, "api_base"), Some(text(gw, "api_key_env").to_string()))
        }
        None => {
            let base = text(cfg, "api_base");
            (
                if base.is_empty() { provider.api_base } else { base },
                providers::key_env(cfg, provider),
            )
        }
    };
    let official = base.trim_end_matches('/') == provider.api_base.trim_end_matches('/');
    let token = if let Some(key) = key {
        // Typed just now: told apart here, or a stray line break in it would read as a service that is offline.
        if !providers::well_formed(key) {
            return Err(Trouble::InvalidKey);
        }
        key.to_string()
    } else {
        let use_plan = if gateway.is_none() && official {
            let cfg_clone = cfg.clone();
            run_blocking(move || connections::plan_signs(&cfg_clone))
                .await
                .unwrap_or(false)
        } else {
            false
        };
        if use_plan {
            // The sign-in's token goes to OpenAI's own address and nowhere else.
            match AuthStore::default().access_token(false, Duration::from_secs(30)).await {
                Ok(token) => token,
                Err(RefreshError::Login(_)) => return Err(Trouble::SignIn),
                Err(RefreshError::Temporary(_)) => return Err(Trouble::Offline),
            }
        } else if text(cfg, "auth") == "none" {
            String::new()
        } else {
            let env_owned = env.filter(|e| !e.is_empty());
            run_blocking(move || providers::request_key(env_owned.as_deref()))
                .await
                .map_err(|_| Trouble::Offline)?
                .map_err(|_| Trouble::InvalidKey)?
                .unwrap_or_default()
        }
    };
    if token.is_empty() && official && gateway.is_none() && kind != ProviderKind::Chat {
        return Err(Trouble::SignIn);
    }
    let found = match refresh_models_cache(&token, base, kind, DISCOVERY_TIMEOUT).await {
        Ok(found) => found,
        Err(err) => {
            let trouble = Trouble::of(&err);
            if trouble == Trouble::Refused {
                let cfg_clone = cfg.clone();
                if run_blocking(move || on_plan(&cfg_clone)).await.unwrap_or(false) {
                    return Err(Trouble::SignIn);
                }
            }
            return Err(trouble);
        }
    };
    nonempty(found.into_iter().map(|(slug, _)| slug).collect())
}

/// Who the `claude` program is signed in as and what the plan offers, keeping what it says of each model in
/// models.json.
pub async fn claude_plan() -> Result<Plan, PlanError> {
    let plan = providers_claude::plan(None).await?;
    let mut updates: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    for model in &plan.models {
        let named = Map::from_iter([("display_name".to_string(), json!(model.name))]);
        updates.insert(model.id.clone(), named);
    }
    if !updates.is_empty() {
        // Only names for the list; without them it shows the IDs.
        let _ = run_blocking(move || save_models_cache(&updates, None)).await;
    }
    Ok(plan)
}

fn nonempty(models: Vec<String>) -> Result<Vec<String>, Trouble> {
    if models.is_empty() {
        Err(Trouble::Empty)
    } else {
        Ok(models)
    }
}

/// What a provider decides in a session's config, for `model`: what a new session with it would have.
pub fn session_config(id: &str, cwd: &Path, model: &str) -> Result<Map<String, Value>, String> {
    let mut cfg = connections::picker_config(Some(id), cwd).map_err(|e| e.message)?;
    cfg.insert("model".into(), Value::from(model));
    cfg.entry("reasoning_effort").or_insert_with(|| Value::from("low"));
    if let Some(gateway) = cfg.get("gateway").and_then(Value::as_object).cloned() {
        cfg.extend(session::gateway_route(model, &gateway));
    }
    let defaults: Map<String, Value> = [
        "reasoning_effort",
        "context_window",
        "max_output_tokens",
        "image_max_bytes",
        "request_extra",
        "service_tier",
    ]
    .into_iter()
    .map(|key| (key.to_string(), cfg.get(key).cloned().unwrap_or(Value::Null)))
    .collect();
    cfg.insert("model_defaults".into(), Value::Object(defaults));
    cfg.extend(session::model_changes(&cfg, model).map_err(|e| e.to_string())?);
    cfg.retain(|key, _| provider_keys().any(|k| k == key));
    Ok(cfg)
}

/// The keys of a session's config that belong to its provider: what moving to another one replaces.
pub fn provider_keys() -> impl Iterator<Item = &'static str> {
    session::connection_settings()
        .iter()
        .copied()
        .chain(["connection_id", "model_defaults", "accounts", "price"])
}

/// Move a session to a model of another provider: its settings on disk, then the agent with its conversation. What
/// fails leaves both as they were.
pub fn move_session(agent: &mut Agent, dir: &Path, cwd: &Path, id: &str, model: &str) -> Result<(), String> {
    let next = session_config(id, cwd, model)?;
    let kind = next
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("openai-responses")
        .to_string();
    // What the new provider does not set goes back to the default rather than staying the old one's.
    let defaults = drakon_runtime::agent::default_config();
    let settings: Map<String, Value> = provider_keys()
        .filter(|key| !matches!(*key, "provider" | "model"))
        .map(|key| {
            let value = next
                .get(key)
                .or_else(|| defaults.get(key))
                .cloned()
                .unwrap_or(Value::Null);
            (key.to_string(), value)
        })
        .collect();

    let path = dir.join("config.json");
    let before = std::fs::read(&path).map_err(|err| err.to_string())?;
    let mut saved: Map<String, Value> =
        serde_json::from_slice(&before).map_err(|err| format!("{}: {err}", path.display()))?;
    saved.retain(|key, _| !provider_keys().any(|k| k == key));
    saved.extend(next);
    crate::home::atomic_write_json(&path, &Value::Object(saved)).map_err(|err| err.to_string())?;
    if let Err(err) = agent.switch_api(model, &kind, settings) {
        let _ = crate::home::atomic_write(&path, &before);
        return Err(err.to_string());
    }
    // Who signed the last request says nothing about the next one.
    agent.meta.remove("auth");
    Ok(())
}

/// How long a provider's list is taken as it is.
const FRESH_S: f64 = 600.0;
/// How long a list that was never seen is waited for.
const FIRST_LIST_WAIT: Duration = Duration::from_secs(5);

/// Whether asking a provider for its models would first renew the ChatGPT sign-in.
fn renews(config: &Map<String, Value>, now: f64) -> bool {
    connections::plan_signs(config)
        && Store::default().active().is_some_and(|account| {
            account.get("expires_at").and_then(Value::as_f64).unwrap_or(0.0) - REFRESH_MARGIN_S <= now
        })
}

async fn ask(asked: Vec<Provider>, cwd: &Path) {
    let mut asking = tokio::task::JoinSet::new();
    let cwd = cwd.to_path_buf();
    for p in asked {
        let cwd_for_task = cwd.clone();
        let id_for_cfg = p.id.clone();
        let Ok(Ok(config)) = run_blocking(move || connections::picker_config(Some(&id_for_cfg), &cwd_for_task)).await
        else {
            continue;
        };
        let id = p.id;
        asking.spawn(async move {
            if let Ok(models) = discover(&config, None).await {
                let _ = run_blocking(move || remember_models(&id, &models)).await;
            }
        });
    }
    while asking.join_next().await.is_some() {}
}

/// Ask the providers whose models were never listed, for a front end whose first answer is the one that counts. One
/// that does not answer is not waited for again for a while.
pub async fn first_lists(cwd: &Path) {
    let now = epoch_secs();
    let Ok((asked, needs_renewal)) = run_blocking(move || {
        let cache = session::models_cache();
        let tried = |id: &str| cache.get("listed")?.get(id)?.get("tried")?.as_f64();
        let unknown = |p: &Provider| !p.pinned && p.problem.is_none() && p.listed_at.is_none();
        let again = |p: &Provider| tried(&p.id).is_none_or(|at| now - at >= FRESH_S);
        let asked: Vec<Provider> = providers().into_iter().filter(|p| unknown(p) && again(p)).collect();
        if asked.is_empty() {
            return (Vec::new(), false);
        }
        for p in &asked {
            let _ = remember_listing(&p.id, json!({"tried": now}));
        }
        let needs_renewal = asked.iter().any(|p| renews(&p.config, now));
        (asked, needs_renewal)
    })
    .await
    else {
        return;
    };
    if asked.is_empty() {
        return;
    }
    // Waited for to its end: a sign-in whose renewal is cut off is lost.
    if needs_renewal {
        let _ = AuthStore::default().access_token(false, DISCOVERY_TIMEOUT).await;
    }
    let Ok(asked) = run_blocking(move || {
        asked
            .into_iter()
            .filter(|p| !renews(&p.config, now))
            .collect::<Vec<_>>()
    })
    .await
    else {
        return;
    };
    let _ = tokio::time::timeout(FIRST_LIST_WAIT, ask(asked, cwd)).await;
}

/// Fetch the model lists of all providers whose prices are more than a day old. Like [`refresh_lists`], it never renews
/// the ChatGPT sign-in. Returns whether any list was due.
pub async fn fetch_listed_prices(cwd: &Path) -> bool {
    let now = epoch_secs();
    let Ok(asked) = run_blocking(move || {
        let base = |config: &Map<String, Value>| match config.get("gateway").and_then(Value::as_object) {
            Some(gateway) => text(gateway, "api_base").to_string(),
            None => text(config, "api_base").to_string(),
        };
        let due = |p: &Provider| p.problem.is_none() && crate::prices::list_due(&base(&p.config));
        providers()
            .into_iter()
            .filter(|p| due(p) && !renews(&p.config, now))
            .collect::<Vec<_>>()
    })
    .await
    else {
        return false;
    };
    let any = !asked.is_empty();
    ask(asked, cwd).await;
    any
}

/// Ask the providers whose list is old. It may be cut off at any moment, so it never renews the ChatGPT sign-in: the
/// next turn does.
pub async fn refresh_lists(cwd: &Path) {
    let now = epoch_secs();
    let Ok(asked) = run_blocking(move || {
        let old = |p: &Provider| !p.pinned && p.problem.is_none() && p.listed_at.is_some_and(|at| now - at >= FRESH_S);
        providers()
            .into_iter()
            .filter(|p| old(p) && !renews(&p.config, now))
            .collect::<Vec<_>>()
    })
    .await
    else {
        return;
    };
    ask(asked, cwd).await;
}

/// Why this config has nothing to sign requests with, or `None`.
pub fn credentials_problem(cfg: &Map<String, Value>) -> Option<String> {
    let auth = Store::default().snapshot();
    credentials_problem_with(cfg, &auth)
}

fn credentials_problem_with(cfg: &Map<String, Value>, auth: &AuthSnapshot) -> Option<String> {
    let name = cfg
        .get("provider")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("openai-responses");
    let parsed = ProviderKind::parse(name).unwrap_or(ProviderKind::Responses);
    if parsed == ProviderKind::ClaudeAgent {
        // Whether it is signed in is only known by asking it, which the first request does.
        return providers_claude::find_program()
            .is_none()
            .then(providers_claude::missing);
    }
    let provider = providers::get(parsed);
    let mode = cfg
        .get("auth")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("auto");
    let env = providers::key_env(cfg, provider);
    let env_name = env.clone().unwrap_or_default();
    if mode == "google" {
        return connections::google_problem();
    }
    if mode == "none" || name == "openai-chat" {
        return None;
    }
    let configured = cfg
        .get("api_base")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(provider.api_base);
    if configured.trim_end_matches('/') != provider.api_base.trim_end_matches('/') {
        return None;
    }
    if name == "openai-responses" && matches!(mode, "auto" | "chatgpt") && auth.has_login {
        return None;
    }
    if matches!(mode, "auto" | "api_key")
        && env
            .and_then(|e| providers::api_key_with(Some(&e), &auth.api_keys))
            .is_some()
    {
        return None;
    }
    if name == "anthropic" {
        return Some(format!(
            "No Anthropic API key. Save one with `drakon login anthropic`, or set {env_name}.\n\
             To use a Claude plan instead, run `drakon login claude`."
        ));
    }
    if mode == "chatgpt" {
        return Some("Not signed in with ChatGPT. Run `drakon login`.".into());
    }
    Some(format!(
        "Not signed in. One of these sets Drakon up:\n  \
         drakon login             sign in with ChatGPT (uses your Plus or Pro plan)\n  \
         drakon login openai      save an OpenAI API key (or set {env_name})\n  \
         drakon login anthropic   save an Anthropic API key and use Claude models\n  \
         drakon login claude      use your Claude plan through the claude program"
    ))
}

/// A JSON answer, or `HTTP <status>`.
pub async fn http_get_json(url: &str, headers: &[(&str, &str)], timeout: Duration) -> Result<Value, String> {
    let text = http_get_text(url, headers, timeout).await?;
    serde_json::from_str(&text).map_err(|e| e.to_string())
}

/// The text of a JSON answer, or `HTTP <status>`.
pub async fn http_get_text(url: &str, headers: &[(&str, &str)], timeout: Duration) -> Result<String, String> {
    let mut req = ReqwestTransport::client_for(url)
        .get(url)
        .timeout(timeout)
        .header("Accept", "application/json");
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let resp = req.send().await.map_err(|e| e.to_string())?;
    let status = resp.status();
    let text = resp.text().await.map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(format!("HTTP {}", status.as_u16()));
    }
    Ok(text)
}

/// Marks a models.json entry whose context window came from the provider's own list.
const LISTED: &str = "listed";

/// Drop the context windows of models whose provider has listed its own. A ChatGPT plan, for example, allows less than
/// the catalog says.
pub fn keep_listed_windows(updates: &mut BTreeMap<String, Map<String, Value>>) {
    let cache = session::models_cache();
    for (slug, entry) in updates {
        if cache
            .get("models")
            .is_some_and(|known| known[slug][LISTED] == json!(true))
        {
            entry.remove("context_window");
        }
    }
}

/// Add to what models.json knows of each model.
pub fn save_models_cache(
    updates: &BTreeMap<String, Map<String, Value>>,
    efforts: Option<&BTreeMap<String, BTreeMap<String, String>>>,
) -> Result<(), String> {
    let _lock = session::settings_lock().map_err(|e| e.to_string())?;
    let mut cache = session::models_cache();
    let mut known: Map<String, Value> = cache
        .get("models")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for (slug, entry) in updates {
        let mut merged = known.get(slug).and_then(Value::as_object).cloned().unwrap_or_default();
        for (k, v) in entry {
            merged.insert(k.clone(), v.clone());
        }
        known.insert(slug.clone(), Value::Object(merged));
    }
    let efforts_value = match efforts {
        Some(t) if !t.is_empty() => serde_json::to_value(t).unwrap_or(Value::Null),
        _ => cache.get("efforts").cloned().unwrap_or_else(|| json!({})),
    };
    let now = epoch_secs();
    cache.insert("fetched".into(), json!(now));
    cache.insert("catalog_synced".into(), json!(now));
    cache.insert("models".into(), Value::Object(known));
    cache.insert("efforts".into(), efforts_value);
    let path = crate::home::drakon_home().join("models.json");
    crate::home::atomic_write_json(&path, &Value::Object(cache)).map_err(|e| e.to_string())
}

/// The models a service lists (the ones it means to be chosen), keeping what it says of each in models.json.
pub async fn refresh_models_cache(
    token: &str,
    api_base: &str,
    provider: ProviderKind,
    timeout: Duration,
) -> Result<Vec<(String, String)>, String> {
    if provider == ProviderKind::ClaudeAgent {
        let plan = claude_plan().await.map_err(|err| err.to_string())?;
        return Ok(plan.models.into_iter().map(|m| (m.id, m.name)).collect());
    }
    let mut updates: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    let mut costs: BTreeMap<String, Value> = BTreeMap::new();
    let mut out = Vec::new();
    if provider == ProviderKind::Anthropic {
        let url = format!("{}/v1/models", api_base.trim_end_matches('/'));
        let raw = http_get_json(
            &url,
            &[("x-api-key", token), ("anthropic-version", "2023-06-01")],
            timeout,
        )
        .await?;
        if let Some(data) = raw.get("data").and_then(Value::as_array) {
            for m in data {
                let slug = m.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                if slug.is_empty() {
                    continue;
                }
                let display = m
                    .get("display_name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let mut entry = Map::new();
                if let Some(d) = &display {
                    entry.insert("display_name".into(), Value::from(d.as_str()));
                }
                if let Some(cw) = m.get("max_input_tokens").and_then(Value::as_u64) {
                    entry.insert("context_window".into(), Value::from(cw));
                    entry.insert(LISTED.into(), json!(true));
                }
                updates.insert(slug.clone(), entry);
                out.push((slug.clone(), display.unwrap_or(slug)));
            }
        }
    } else {
        let bearer = format!("Bearer {token}");
        let signed = [("Authorization", bearer.as_str())];
        let raw = http_get_json(
            &format!("{}/models", api_base.trim_end_matches('/')),
            if token.is_empty() { &[] } else { &signed },
            timeout,
        )
        .await?;
        let items: Vec<Value> = raw
            .get("models")
            .and_then(Value::as_array)
            .cloned()
            .or_else(|| {
                raw.get("data").and_then(Value::as_array).map(|rows| {
                    rows.iter()
                        .filter_map(|m| {
                            let id = m.get("id")?.as_str()?;
                            let mut entry = Map::new();
                            entry.insert("id".into(), Value::from(id));
                            if let Some(name) = m.get("name").or_else(|| m.get("display_name")) {
                                entry.insert("display_name".into(), name.clone());
                            }
                            for key in ["context_window", "context_length", "max_model_len", "input_token_limit"] {
                                if let Some(v) = m.get(key).filter(|v| !v.is_null()) {
                                    entry.insert("context_window".into(), v.clone());
                                    break;
                                }
                            }
                            // The catalog's own format (`limit`, `cost`), or OpenRouter's `pricing`.
                            if let Some(v) = m["limit"].get("context").filter(|v| v.is_u64()) {
                                entry.insert("context_window".into(), v.clone());
                            }
                            if let Some(cost) = crate::prices::listed_cost(m) {
                                entry.insert("cost".into(), cost);
                            }
                            Some(Value::Object(entry))
                        })
                        .collect()
                })
            })
            .unwrap_or_default();
        for m in items {
            let slug = m
                .get("slug")
                .or_else(|| m.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if slug.is_empty() {
                continue;
            }
            let display = m
                .get("display_name")
                .or_else(|| m.get("name"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&slug)
                .to_string();
            let mut entry = Map::new();
            if display != slug {
                entry.insert("display_name".into(), Value::from(display.as_str()));
            }
            if let Some(cw) = m.get("context_window").and_then(Value::as_u64) {
                entry.insert("context_window".into(), Value::from(cw));
                entry.insert(LISTED.into(), json!(true));
            }
            updates.insert(slug.clone(), entry);
            if let Some(cost) = m.get("cost") {
                costs.insert(slug.clone(), cost.clone());
            }
            if m.get("visibility").and_then(Value::as_str).unwrap_or("list") == "list" {
                out.push((slug, display));
            }
        }
    }
    if !updates.is_empty() {
        let base = api_base.to_string();
        run_blocking(move || {
            save_models_cache(&updates, None)?;
            crate::prices::save_listed(&base, &costs)
        })
        .await??;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_catalog_does_not_replace_a_window_the_provider_lists() {
        let home = tempfile::tempdir().unwrap();
        crate::home::with_home_override(home.path(), || {
            let models = json!({"on-plan": {"context_window": 272_000, "listed": true},
                                "other": {"context_window": 1}});
            std::fs::write(home.path().join("models.json"), json!({"models": models}).to_string()).unwrap();
            let entry = Map::from_iter([("context_window".to_string(), json!(1_050_000))]);
            let mut updates: BTreeMap<String, Map<String, Value>> = ["on-plan", "other", "new"]
                .into_iter()
                .map(|name| (name.to_string(), entry.clone()))
                .collect();
            keep_listed_windows(&mut updates);
            save_models_cache(&updates, None).unwrap();
            let window = |model: &str| session::context_window(model).unwrap();
            assert_eq!(window("on-plan"), Some(272_000));
            assert_eq!((window("other"), window("new")), (Some(1_050_000), Some(1_050_000)));
        });
    }

    #[test]
    fn a_list_is_not_asked_for_when_that_would_renew_the_sign_in() {
        let home = tempfile::tempdir().unwrap();
        crate::home::with_home_override(home.path(), || {
            let sign_in = |expires_at: f64| {
                let account = json!({"subject": "u", "client_id": "c", "access_token": "a", "refresh_token": "r",
                    "expires_at": expires_at, "plan_usage": true});
                let store = json!({"active": "u", "accounts": {"u": account}});
                std::fs::write(home.path().join("auth.json"), store.to_string()).unwrap();
            };
            let config = |value: Value| value.as_object().unwrap().clone();
            let plan = config(json!({"provider": "openai-responses", "auth": "chatgpt"}));
            let server =
                config(json!({"provider": "openai-chat", "api_base": "http://127.0.0.1:9/v1", "auth": "none"}));
            sign_in(10_000.0);
            assert!(!renews(&plan, 9_000.0));
            assert!(renews(&plan, 9_701.0), "close to its end it is renewed too");
            assert!(renews(&plan, 11_000.0) && !renews(&server, 11_000.0));
        });
    }

    #[test]
    fn discovery_rejects_an_invalid_selected_key_without_sending_it() {
        let mut env = crate::test_env::EnvGuard::new();
        let home = tempfile::tempdir().unwrap();
        let value = format!("{}\ninvalid", "sk-other-made-up");
        env.set("DRAKON_TEST_BAD_DISCOVERY_KEY", &value);
        let cfg = json!({"provider": "openai-chat", "api_base": "http://127.0.0.1:9/v1",
                         "api_key_env": "DRAKON_TEST_BAD_DISCOVERY_KEY"});
        let result = crate::home::with_home_override(home.path(), || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(discover(cfg.as_object().unwrap(), None))
        });
        assert_eq!(result, Err(Trouble::InvalidKey));
    }

    #[test]
    fn discovery_rejects_a_malformed_typed_key_before_connecting() {
        let cfg = json!({"provider": "openai-chat", "api_base": "http://127.0.0.1:9/v1"});
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        for key in ["sk-made-up\nrest", "sk-made-up\u{e9}", "\u{200b}sk-made-up"] {
            assert_eq!(
                rt.block_on(discover(cfg.as_object().unwrap(), Some(key))),
                Err(Trouble::InvalidKey),
                "{key:?}"
            );
        }
        // Nothing listens there: a key that can be sent gets as far as finding that out.
        assert_eq!(
            rt.block_on(discover(cfg.as_object().unwrap(), Some("sk-made-up"))),
            Err(Trouble::Offline)
        );
    }
}
