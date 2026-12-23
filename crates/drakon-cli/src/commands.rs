//! Authentication, model discovery, connections, sessions, trace and skills subcommands.

use std::collections::BTreeMap;
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::time::Duration;

use drakon_core::auth::Store as CoreAuthStore;
use drakon_core::connected::{
    credentials_problem, http_get_text, keep_listed_windows, refresh_models_cache, save_models_cache,
};
use drakon_core::connections::{self, Mutation};
use drakon_core::modelmetadata;
use drakon_core::prices;
use drakon_core::providers;
use drakon_core::session::{self, ProviderKind};
use drakon_runtime::auth::{self, AuthStore};
use serde_json::{json, Map, Value};

use crate::args::*;
use crate::{connect, keys};

/// `drakon status` / `whoami`: every credential Drakon could use, without showing any of them.
pub fn cmd_status(as_whoami: bool) -> i32 {
    let store = CoreAuthStore::default();
    let acct = store.active();
    let signed_in = acct
        .as_ref()
        .map(|a| {
            a.get("refresh_token").and_then(Value::as_bool).unwrap_or(false)
                || a.get("refresh_token")
                    .and_then(Value::as_str)
                    .map(|s| !s.is_empty())
                    .unwrap_or(false)
        })
        .unwrap_or(false);
    if signed_in {
        let acct = acct.as_ref().expect("signed in");
        println!("Signed in with ChatGPT as {}", keys::account_display(acct));
        if as_whoami {
            return 0;
        }
        let plan = acct.get("plan_usage").and_then(Value::as_bool).unwrap_or(false);
        if plan {
            println!("{}", keys::plan_line());
        } else {
            println!("Plan usage is not enabled for this sign-in; run `drakon login` again and allow it.");
        }
        let expires = acct.get("expires_at").and_then(Value::as_f64).unwrap_or(0.0);
        let left = expires - drakon_core::home::epoch_secs();
        if left > 0.0 {
            println!(
                "Access token: valid for {} min (refreshed automatically)",
                (left / 60.0) as i64
            );
        } else {
            println!("Access token: expired (refreshed automatically)");
        }
    } else {
        println!("Not signed in with ChatGPT (`drakon login`).");
        if as_whoami {
            return 1;
        }
    }
    let saved = store.api_keys();
    let mut names: Vec<String> = keys::key_services()
        .iter()
        .filter_map(|(_, spec)| spec.api_key_env.map(str::to_string))
        .collect();
    names.extend(saved.keys().cloned());
    names.sort();
    names.dedup();
    let mut found = Vec::new();
    for name in names {
        let in_env = std::env::var(&name).map(|v| !v.is_empty()).unwrap_or(false);
        if in_env {
            found.push((name, "environment"));
        } else if saved.contains_key(&name) {
            found.push((name, "saved"));
        }
    }
    for (name, where_) in &found {
        println!("API key {name}: {where_}");
    }
    if found.is_empty() {
        println!("No API keys (`drakon login openai`, `drakon login anthropic`, or the environment).");
    }
    let settings = session::load_settings();
    let provider = settings
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("openai-responses");
    let gateway = if session::gateway().is_some() {
        " (through the gateway in config.json)"
    } else {
        ""
    };
    println!("Provider of new sessions: {provider}{gateway}");
    println!("Credentials: {}", store.path().display());
    if signed_in || !found.is_empty() {
        0
    } else {
        1
    }
}

fn is_chatgpt_oauth_service(service: &str) -> bool {
    matches!(
        service.trim().to_ascii_lowercase().as_str(),
        "" | "chatgpt" | "plan" | "oauth"
    )
}

/// `drakon login`.
pub async fn cmd_login(args: LoginArgs) -> i32 {
    if keys::google_services().iter().any(|(id, _)| *id == args.service) && args.key_env.is_none() {
        return login_google(&args);
    }
    if let Some((label, provider, name)) = keys::key_target(&args.service, args.key_env.as_deref()) {
        return login_key(&args, &label, provider, &name);
    }
    if args.service == connect::CLAUDE {
        return login_claude(args.default).await;
    }
    if !is_chatgpt_oauth_service(&args.service) {
        eprintln!(
            "Unknown service {:?}. Use chatgpt, claude or a supported provider name (or pass --key-env NAME).",
            args.service
        );
        return 2;
    }
    let store = AuthStore::default();
    let hint = keys::remote_sign_in(args.port);
    if let Some(hint) = &hint {
        eprintln!("{hint}");
    }
    let notify = |msg: &str| println!("{msg}");
    let no_open = args.no_browser || hint.is_some();
    let open_noop = |_url: &str| {};
    let open_opt: Option<&dyn Fn(&str)> = if no_open { Some(&open_noop) } else { None };
    let result = auth::login(
        &store,
        args.new_account,
        args.port,
        open_opt,
        &notify,
        keys::LOGIN_TIMEOUT,
    )
    .await;
    let (acct, first) = match result {
        Ok(pair) => pair,
        Err(err) => {
            eprintln!("Sign-in failed: {err}");
            return 1;
        }
    };
    println!(
        "Signed in with ChatGPT as {}.",
        keys::account_display(&Value::Object(acct.clone()))
    );
    let plan = acct
        .get("plan_usage")
        .map(drakon_core::home::Truthy::is_truthy)
        .unwrap_or(false);
    if !plan {
        println!(
            "Plan usage was not granted, so Drakon cannot use your ChatGPT plan with this sign-in. Run \
             `drakon login` again and allow it, or use your own API key (`drakon login openai`)."
        );
        return 1;
    }
    if first {
        println!(
            "\nYou're using your ChatGPT plan\n\
             Drakon's requests count toward your ChatGPT plan usage. You can cap Drakon's weekly share or check \
             your usage at {}\n",
            auth::USAGE_URL
        );
    }
    println!("{}", keys::plan_line());
    let connected = connect::plan_provider().and_then(|id| {
        if args.default {
            activate_connection(&id)?;
        }
        Ok(id)
    });
    // The plan has limits of its own; the first session should know them.
    if let Ok(cwd) = std::env::current_dir() {
        drakon_core::connected::first_lists(&cwd).await;
    }
    say_connected(connected, "drakon login --default");
    0
}

/// Say what new sessions use after a sign-in, and how (`command`) to make it this one.
fn say_connected(connected: Result<String, String>, command: &str) {
    match connected {
        Ok(id)
            if session::load_settings()
                .get("active_connection")
                .and_then(Value::as_str)
                == Some(&id) =>
        {
            println!("New sessions use it; /model in Drakon chooses among its models.");
        }
        Ok(_) => {
            println!("Choose one of its models with /model in Drakon. `{command}` makes it the default.")
        }
        Err(err) => eprintln!("Could not connect it: {err}"),
    }
}

/// `drakon login claude`: use the plan the `claude` program is signed in to. The sign-in itself stays the program's.
async fn login_claude(default: bool) -> i32 {
    let plan = match drakon_core::connected::claude_plan().await {
        Ok(plan) => plan,
        Err(err) => {
            eprintln!("{err}");
            return 1;
        }
    };
    println!("The claude program is signed in: {}.", plan.name);
    println!("Drakon's requests go through it and count toward that plan's limits.");
    let connected = connect::claude_provider().and_then(|id| {
        if default {
            activate_connection(&id)?;
        }
        Ok(id)
    });
    let failed = connected.is_err();
    say_connected(connected, "drakon login claude --default");
    i32::from(failed)
}

/// Use a connection for new sessions.
fn activate_connection(id: &str) -> Result<(), String> {
    let request = Mutation {
        operation: "activate".into(),
        id: Some(id.to_string()),
        ..Default::default()
    };
    connections::mutate(&request).map(|_| ()).map_err(|err| err.message)
}

fn login_google(args: &LoginArgs) -> i32 {
    let Some(spec) = session::service(&args.service) else {
        eprintln!("Unknown service {:?}.", args.service);
        return 1;
    };
    let provider = spec.provider.as_str();
    let problem = auth::google_problem();
    let flags = keys::flag_places(args.region.as_ref(), args.resource.as_ref(), args.project.as_ref());
    let Some(places) = keys::ask_places(&args.service, &flags, spec.label, args.key_env.is_some()) else {
        return 1;
    };
    let extra = match session::service_settings(&args.service, &places, args.deployment.as_deref()) {
        Ok(extra) => extra,
        Err(err) => {
            eprintln!("{err}");
            return 1;
        }
    };
    match keys::set_default_provider(provider, &extra) {
        Ok(dropped) => {
            let project = places.get("project").map(String::as_str).unwrap_or("");
            if dropped.is_empty() {
                println!("New sessions use {} in the project {project}.", spec.label);
            } else {
                println!(
                    "New sessions use {} in the project {project} (removed the previous provider's {} from {}).",
                    spec.label,
                    dropped.join(", "),
                    session::settings_path().display()
                );
            }
        }
        Err(err) => {
            eprintln!("Could not save default provider: {err}");
            return 1;
        }
    }
    if let Some(problem) = problem {
        eprintln!("{problem}");
    }
    0
}

fn login_key(args: &LoginArgs, label: &str, provider: Option<ProviderKind>, name: &str) -> i32 {
    login_key_with_tty(args, label, provider, name, std::io::stdin().is_terminal())
}

pub(crate) fn login_key_with_tty(
    args: &LoginArgs,
    label: &str,
    provider: Option<ProviderKind>,
    name: &str,
    stdin_is_tty: bool,
) -> i32 {
    let preset = session::service(&args.service).cloned();
    let flags = keys::flag_places(args.region.as_ref(), args.resource.as_ref(), args.project.as_ref());
    let Some(places) = keys::ask_places(&args.service, &flags, label, args.key_env.is_some()) else {
        return 1;
    };
    let mut model: Option<String> = None;
    if args.key_env.is_none() && preset.as_ref().map(|s| s.deployment).unwrap_or(false) {
        let offered = preset.as_ref().and_then(|s| s.model).unwrap_or(session::DEFAULT_MODEL);
        let typed = match &args.deployment {
            Some(given) => given.clone(),
            None => {
                if !stdin_is_tty {
                    eprintln!(
                        "{label} requires a deployment name when stdin is not a terminal; pass --model (or --deployment)."
                    );
                    return 2;
                }
                keys::read_line(&format!("{label} deployment name"), offered)
            }
        };
        model = Some(typed.trim().to_string());
    }
    let key = keys::read_secret(&format!("{label} API key (not shown): "));
    if key.is_empty() {
        eprintln!("No key given; nothing was saved.");
        return 1;
    }
    let provider_str = provider.map(|p| p.as_str());
    let said = keys::save_key(
        label,
        provider_str,
        name,
        &key,
        args.default,
        Some(&args.service),
        &places,
        model.as_deref(),
    );
    match said {
        Ok((lines, other_default)) => {
            println!("{}", lines.join("\n"));
            if let Some(kind) = provider {
                let settings = session::service_settings(&args.service, &places, model.as_deref()).unwrap_or_default();
                let mut settings = settings;
                settings.insert("api_key_env".into(), Value::from(name));
                if let Err(err) = connect::key_provider(label, kind, settings) {
                    eprintln!("Could not connect it: {err}");
                }
            }
            if other_default {
                let extra = session::service_settings(&args.service, &places, model.as_deref()).unwrap_or_default();
                let mut flags = format!("--provider {}", provider_str.unwrap_or("openai-responses"));
                if let Some(base) = extra.get("api_base").and_then(Value::as_str) {
                    flags.push_str(&format!(" --api-base {base} --api-key-env {name}"));
                }
                if preset.as_ref().map(|s| s.deployment).unwrap_or(false) {
                    if let Some(m) = extra.get("model").and_then(Value::as_str) {
                        flags.push_str(&format!(" --model {m}"));
                    }
                }
                println!(
                    "Choose one of its models with /model in Drakon, use it once with `drakon {flags}`, or make it the \
                     default: `drakon login {} --default`.",
                    args.service
                );
            }
            0
        }
        Err(err) => {
            eprintln!("{err}");
            1
        }
    }
}

/// `drakon logout`.
pub async fn cmd_logout(args: LogoutArgs) -> i32 {
    if let Some((label, _, name)) = keys::key_target(&args.service, args.key_env.as_deref()) {
        let store = CoreAuthStore::default();
        match store.set_api_key(&name, None) {
            Ok(true) => println!("Removed the saved {label} API key."),
            Ok(false) => println!("No {label} API key is saved."),
            Err(err) => {
                eprintln!("Could not remove key: {err}");
                return 1;
            }
        }
        return 0;
    }
    if args.service == connect::CLAUDE {
        println!(
            "Drakon has no Claude sign-in of its own. `claude auth logout` signs the claude program out; `drakon \
             connections` lists what Drakon uses."
        );
        return 0;
    }
    if !is_chatgpt_oauth_service(&args.service) {
        eprintln!(
            "Unknown service {:?}. Use chatgpt or a supported provider name (or pass --key-env NAME).",
            args.service
        );
        return 2;
    }
    let store = AuthStore::default();
    let has_refresh = store
        .active()
        .and_then(|a| a.get("refresh_token").cloned())
        .map(|v| drakon_core::home::Truthy::is_truthy(&v))
        .unwrap_or(false);
    if !has_refresh {
        println!("Not signed in.");
        return 0;
    }
    match auth::logout(&store).await {
        Ok(true) => println!("Signed out; the refresh token was revoked."),
        Ok(false) => println!(
            "Signed out locally, but revocation could not be confirmed. To be sure, disconnect Drakon in ChatGPT \
             Settings > Security and login > Sign in with ChatGPT."
        ),
        Err(err) => {
            eprintln!("Sign-out failed: {err}");
            return 1;
        }
    }
    0
}

/// Build capabilities entry from a models.dev catalog item (`limit`, `modalities`, `reasoning`).
fn catalog_capabilities(info: &Value) -> Map<String, Value> {
    let limits = info.get("limit").cloned().unwrap_or(Value::Null);
    let modalities = info.get("modalities").cloned().unwrap_or(Value::Null);
    let combined = json!({
        "context_window": limits.get("context").cloned().unwrap_or(Value::Null),
        "max_output_tokens": limits.get("output").cloned().unwrap_or(Value::Null),
        "input_modalities": modalities.get("input").cloned().unwrap_or(Value::Null),
        "reasoning": info.get("reasoning").cloned().unwrap_or(Value::Null),
    });
    modelmetadata::clean(&combined)
}

/// The most frequent value, the smaller one on a tie.
fn most_common(values: impl Iterator<Item = i64>) -> Option<i64> {
    let mut counts: BTreeMap<i64, usize> = BTreeMap::new();
    for value in values {
        *counts.entry(value).or_default() += 1;
    }
    let most = counts.values().max().copied()?;
    counts
        .into_iter()
        .find(|(_, count)| *count == most)
        .map(|(value, _)| value)
}

/// Merge capabilities across hosts: the most common limits, intersection of modalities, all() reasoning.
fn catalog_build(catalog: &Map<String, Value>) -> BTreeMap<String, Map<String, Value>> {
    let mut groups: BTreeMap<String, Vec<Map<String, Value>>> = BTreeMap::new();
    for provider in catalog.values() {
        let Some(models) = provider.get("models").and_then(Value::as_object) else {
            continue;
        };
        for (name, info) in models {
            if name.is_empty() || !info.is_object() {
                continue;
            }
            let entry = catalog_capabilities(info);
            if !entry.is_empty() {
                groups.entry(name.clone()).or_default().push(entry);
            }
        }
    }
    let mut aliases: BTreeMap<String, Vec<Map<String, Value>>> = BTreeMap::new();
    for (name, entries) in &groups {
        let bare = name.rsplit('/').next().unwrap_or(name);
        if !bare.is_empty() && !groups.contains_key(bare) {
            aliases.entry(bare.to_string()).or_default().extend(entries.clone());
        }
    }
    let mut all = groups;
    for (bare, entries) in aliases {
        all.entry(bare).or_default().extend(entries);
    }
    let mut result = BTreeMap::new();
    for (name, entries) in all {
        let mut merged = Map::new();
        for key in modelmetadata::LIMITS {
            let values = entries.iter().filter_map(|e| e.get(key).and_then(Value::as_i64));
            if let Some(limit) = most_common(values) {
                merged.insert(key.to_string(), Value::from(limit));
            }
        }
        let modality_sets: Vec<std::collections::BTreeSet<String>> = entries
            .iter()
            .filter_map(|e| {
                e.get("input_modalities").and_then(Value::as_array).map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect::<std::collections::BTreeSet<_>>()
                })
            })
            .collect();
        if let Some(first) = modality_sets.first() {
            let mut set = first.clone();
            for other in &modality_sets[1..] {
                set.retain(|m| other.contains(m));
            }
            merged.insert(
                "input_modalities".into(),
                Value::Array(set.into_iter().map(Value::from).collect()),
            );
        }
        let reasoning: Vec<bool> = entries
            .iter()
            .filter_map(|e| e.get("reasoning").and_then(Value::as_bool))
            .collect();
        if !reasoning.is_empty() {
            merged.insert("reasoning".into(), Value::Bool(reasoning.iter().all(|b| *b)));
        }
        result.insert(name, modelmetadata::clean(&Value::Object(merged)));
    }
    result
}

/// The address of the catalog, or "" when it is turned off (`model_catalog_url` null or "").
fn catalog_url(settings: &Map<String, Value>) -> String {
    match settings.get("model_catalog_url") {
        Some(Value::String(s)) => s.clone(),
        None => session::DEFAULT_CATALOG_URL.to_string(),
        Some(Value::Null) => String::new(),
        Some(other) => other.to_string(),
    }
}

/// Download prices that are more than a day old, from the providers and the catalog. Runs in the background of a session
/// and calls `arrived` after each download. Development builds do not download anything.
#[cfg(feature = "tui")]
pub async fn refresh_prices(cwd: PathBuf, arrived: impl Fn()) {
    if crate::update::is_checkout_build() {
        return;
    }
    if drakon_core::connected::fetch_listed_prices(&cwd).await {
        arrived();
    }
    let settings = session::load_settings();
    let target = catalog_url(&settings);
    if target.is_empty() || !prices::catalog_due(&settings) {
        return;
    }
    let Ok(text) = http_get_text(&target, &[], Duration::from_secs(60)).await else {
        return;
    };
    let _ = crate::headless::run_blocking(move || prices::save_catalog(&text, &settings)).await;
    arrived();
}

async fn sync_catalog(url: Option<&str>) -> Result<usize, String> {
    let settings = session::load_settings();
    let target = match url {
        Some(u) => u.to_string(),
        None => catalog_url(&settings),
    };
    if target.is_empty() {
        return Ok(0);
    }
    let text = http_get_text(&target, &[], Duration::from_secs(60)).await?;
    prices::save_catalog(&text, &settings)?;
    let raw: Value = serde_json::from_str(&text).map_err(|err| err.to_string())?;
    let Some(obj) = raw.as_object() else {
        return Ok(0);
    };
    let mut updates = catalog_build(obj);
    let efforts = modelmetadata::build_efforts(obj);
    for provider in obj.values() {
        let Some(models) = provider.get("models").and_then(Value::as_object) else {
            continue;
        };
        for (slug, info) in models {
            let Some(info) = info.as_object() else {
                continue;
            };
            let mut entry = Map::new();
            if let Some(name) = info.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                entry.insert("display_name".into(), Value::from(name));
            }
            if !entry.is_empty() {
                let mut keys = vec![slug.as_str()];
                let bare = slug.rsplit('/').next().unwrap_or(slug.as_str());
                if bare != slug.as_str() {
                    keys.push(bare);
                }
                for key in keys {
                    let target = updates.entry(key.to_string()).or_default();
                    for (k, v) in &entry {
                        target.insert(k.clone(), v.clone());
                    }
                }
            }
        }
    }
    if updates.is_empty() {
        return Ok(0);
    }
    let count = updates.len();
    keep_listed_windows(&mut updates);
    save_models_cache(&updates, Some(&efforts))?;
    Ok(count)
}

/// `drakon models`.
pub async fn cmd_models(args: ModelsArgs) -> i32 {
    if args.sync {
        match sync_catalog(args.catalog_url.as_deref()).await {
            Ok(count) if count > 0 => {
                println!(
                    "Synced {count} model entries into {}.",
                    drakon_core::home::drakon_home().join("models.json").display()
                );
            }
            Ok(_) => {
                println!("Catalog sync is disabled (`model_catalog_url` is empty/null) or returned no entries.");
            }
            Err(err) => {
                eprintln!("Could not sync model catalog: {err}");
                return 1;
            }
        }
        return 0;
    }
    let settings = session::load_settings();
    let gw = if args.provider.is_some() {
        None
    } else {
        session::gateway()
    };
    let name = args
        .provider
        .map(|p| p.as_str().to_string())
        .or_else(|| settings.get("provider").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_else(|| ProviderKind::Responses.as_str().to_string());
    let kind = ProviderKind::parse(&name).unwrap_or(ProviderKind::Responses);
    let prov = providers::get(kind);
    let current = settings
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or(ProviderKind::Responses.as_str());
    let mine = current == name;
    let base = (gw
        .as_ref()
        .and_then(|g| g.get("api_base"))
        .and_then(Value::as_str)
        .map(str::to_string))
    .or_else(|| {
        if mine {
            settings.get("api_base").and_then(Value::as_str).map(str::to_string)
        } else {
            None
        }
    })
    .unwrap_or_else(|| prov.api_base.to_string());
    let key_env_cfg = {
        let mut cfg = Map::new();
        cfg.insert("provider".into(), Value::from(name.as_str()));
        cfg.insert("api_base".into(), Value::from(base.as_str()));
        let env_val = gw
            .as_ref()
            .and_then(|g| g.get("api_key_env"))
            .or_else(|| if mine { settings.get("api_key_env") } else { None })
            .cloned()
            .unwrap_or(Value::Null);
        cfg.insert("api_key_env".into(), env_val);
        if let Some(auth_val) =
            gw.as_ref()
                .and_then(|g| g.get("auth"))
                .or_else(|| if mine { settings.get("auth") } else { None })
        {
            cfg.insert("auth".into(), auth_val.clone());
        }
        cfg
    };
    let env = providers::key_env(&key_env_cfg, prov).unwrap_or_default();
    let through_program = kind == ProviderKind::ClaudeAgent;
    if base.is_empty() && !through_program {
        eprintln!("This provider has no address of its own: set \"api_base\" in config.json.");
        return 1;
    }
    let same_default_base = base.trim_end_matches('/') == prov.api_base.trim_end_matches('/');
    let use_plan_oauth = gw.is_none() && same_default_base && connections::plan_signs(&key_env_cfg);
    let result: Result<Vec<(String, String)>, String> = if through_program {
        refresh_models_cache("", "", kind, Duration::ZERO).await
    } else if use_plan_oauth {
        let store = AuthStore::default();
        match store.access_token(false, Duration::from_secs(60)).await {
            Ok(token) => refresh_models_cache(&token, &base, kind, Duration::from_secs(60)).await,
            Err(err) => Err(err.to_string()),
        }
    } else {
        let key = match providers::request_key(if env.is_empty() { None } else { Some(&env) }) {
            Ok(key) => key,
            Err(err) => {
                eprintln!("{err}");
                return 1;
            }
        };
        if key.is_none() && base.trim_end_matches('/') == prov.api_base.trim_end_matches('/') {
            let mut probe = Map::new();
            probe.insert("provider".into(), Value::from(name.as_str()));
            if let Some(problem) = credentials_problem(&probe) {
                eprintln!("{problem}");
            } else {
                eprintln!("Set {env}.");
            }
            return 1;
        }
        let token = key.unwrap_or_default();
        refresh_models_cache(&token, &base, kind, Duration::from_secs(5)).await
    };
    match result {
        Ok(models) => {
            for (slug, display) in models {
                if display == slug || display.is_empty() {
                    println!("{slug}");
                } else {
                    println!("{slug}  ({display})");
                }
            }
            0
        }
        Err(err) => {
            eprintln!("{err}");
            1
        }
    }
}

/// The ID of the connection a command names, or None once it was said that there is none.
fn named_connection(wanted: &str) -> Option<String> {
    connect::connection_id(wanted).map_err(|err| eprintln!("{err}")).ok()
}

/// Ask before connecting over plain HTTP on the local network. Returns whether the user accepted it, false when there is
/// nothing to ask, or None when they declined.
fn accepts_plain_http(config: &Value) -> Option<bool> {
    let base = config.get("api_base").and_then(Value::as_str).unwrap_or("");
    let plain = base.get(..7).is_some_and(|start| start.eq_ignore_ascii_case("http://"));
    if !plain || !connections::private_address(base) || connections::endpoint(&Value::from(base)).is_ok() {
        return Some(false);
    }
    eprintln!(
        "{base} is not encrypted, so others on the same network could read your key and messages. Fine on a network \
         you trust."
    );
    if !std::io::stdin().is_terminal() {
        eprintln!("Nothing was saved: run this in a terminal to accept it, or connect with /login.");
        return None;
    }
    eprint!("Connect anyway? [y/N] ");
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    let _ = std::io::stdin().read_line(&mut line);
    line.trim().eq_ignore_ascii_case("y").then_some(true)
}

/// `drakon connections`.
pub fn cmd_connections(args: ConnectionsArgs) -> i32 {
    match args.action.as_str() {
        "list" => match connections::overview() {
            Ok(overview) => {
                let active = overview.get("active").and_then(Value::as_str).unwrap_or("");
                if let Some(items) = overview.get("items").and_then(Value::as_array) {
                    for item in items {
                        let id = item.get("id").and_then(Value::as_str).unwrap_or("");
                        let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                        let config = item
                            .get("config")
                            .and_then(Value::as_object)
                            .cloned()
                            .unwrap_or_default();
                        let mark = if id == active { "* " } else { "  " };
                        let what = if connect::on_plan(&config) {
                            "your ChatGPT plan".to_string()
                        } else {
                            connections::describe(&config)
                        };
                        println!("{mark}{id}  {name}  {what}");
                    }
                }
                if active.is_empty() {
                    println!("No active connection.");
                }
                0
            }
            Err(err) => {
                eprintln!("{err}");
                1
            }
        },
        "add" => {
            let Some(name) = args.id.clone() else {
                eprintln!("Name the connection: `drakon connections add NAME --provider ...`");
                return 2;
            };
            let config: Value = if let Some(raw) = &args.config {
                match serde_json::from_str::<Value>(raw) {
                    Ok(v) => v,
                    Err(err) => {
                        eprintln!("Invalid --config JSON: {err}");
                        return 2;
                    }
                }
            } else if let Some(described) = (args.provider.is_none() && args.api_base.is_none())
                .then(|| drakon_core::custom::connection(&name, args.model.as_deref()))
                .flatten()
            {
                match described {
                    Ok(mut config) => {
                        if let Some(env) = &args.api_key_env {
                            config.insert("api_key_env".into(), Value::from(env.as_str()));
                        }
                        Value::Object(config)
                    }
                    Err(problem) => {
                        eprintln!("{problem}");
                        return 2;
                    }
                }
            } else {
                let provider = args.provider.map(|p| p.as_str()).unwrap_or("openai-responses");
                let mut cfg = Map::new();
                cfg.insert("provider".into(), Value::from(provider));
                if let Some(base) = &args.api_base {
                    cfg.insert("api_base".into(), Value::from(base.as_str()));
                }
                if let Some(env) = &args.api_key_env {
                    cfg.insert("api_key_env".into(), Value::from(env.as_str()));
                }
                if let Some(model) = &args.model {
                    cfg.insert("model".into(), Value::from(model.as_str()));
                }
                Value::Object(cfg)
            };
            let Some(plain_http) = accepts_plain_http(&config) else {
                return 1;
            };
            let req = Mutation {
                operation: "save".into(),
                id: None,
                name: Some(name),
                config: Some(config),
                key: None,
                remove_key: false,
                default: if args.default { Some(true) } else { None },
                confirm: None,
                models: None,
                model: None,
                plain_http,
            };
            match connections::mutate(&req) {
                Ok(out) => {
                    println!("Saved connection {}.", out.id.unwrap_or_default());
                    0
                }
                Err(err) => {
                    eprintln!("{err}");
                    1
                }
            }
        }
        "remove" | "rm" | "delete" => {
            let Some(id) = args.id.clone() else {
                eprintln!("Give the name or ID of the connection to remove.");
                return 2;
            };
            let Some(id) = named_connection(&id) else { return 1 };
            let req = Mutation {
                operation: "delete".into(),
                id: Some(id.clone()),
                confirm: Some(true),
                ..Default::default()
            };
            match connections::mutate(&req) {
                Ok(_) => {
                    println!("Removed connection {id}.");
                    0
                }
                Err(err) => {
                    eprintln!("{err}");
                    1
                }
            }
        }
        "activate" => {
            let Some(id) = args.id.clone() else {
                eprintln!("Give the name or ID of the connection to activate.");
                return 2;
            };
            let Some(id) = named_connection(&id) else { return 1 };
            match activate_connection(&id) {
                Ok(()) => {
                    println!("New sessions use it. /model switches one that is open.");
                    0
                }
                Err(err) => {
                    eprintln!("{err}");
                    1
                }
            }
        }
        "models" => {
            if let Some(raw) = &args.config {
                let Some(id) = args.id.clone() else {
                    eprintln!(
                        "Give the connection when setting models: `drakon connections models NAME --config '[...]'`"
                    );
                    return 2;
                };
                let Some(id) = named_connection(&id) else { return 1 };
                let parsed: Value = match serde_json::from_str(raw) {
                    Ok(v) => v,
                    Err(err) => {
                        eprintln!("Invalid --config JSON: {err}");
                        return 2;
                    }
                };
                let req = Mutation {
                    operation: "models".into(),
                    id: Some(id),
                    models: Some(parsed),
                    ..Default::default()
                };
                return match connections::mutate(&req) {
                    Ok(_) => {
                        println!("Updated connection models.");
                        0
                    }
                    Err(err) => {
                        eprintln!("{err}");
                        1
                    }
                };
            }
            let wanted_id = match args.id.as_deref() {
                Some(wanted) => {
                    let Some(id) = named_connection(wanted) else {
                        return 1;
                    };
                    Some(id)
                }
                None => None,
            };
            match connections::overview() {
                Ok(overview) => {
                    let items = overview
                        .get("items")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let active = overview.get("active").and_then(Value::as_str).unwrap_or("");
                    let target = if let Some(wanted) = wanted_id.as_deref() {
                        items
                            .iter()
                            .find(|item| item.get("id").and_then(Value::as_str) == Some(wanted))
                    } else if !active.is_empty() {
                        items
                            .iter()
                            .find(|item| item.get("id").and_then(Value::as_str) == Some(active))
                    } else {
                        None
                    };
                    let Some(item) = target else {
                        if let Some(wanted) = args.id.as_deref() {
                            eprintln!("Connection {wanted:?} not found.");
                        } else {
                            eprintln!("No active connection.");
                        }
                        return 1;
                    };
                    let cfg = item
                        .get("config")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    let mut models: Vec<String> = item
                        .get("models")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                                .collect()
                        })
                        .unwrap_or_default();
                    if models.is_empty() {
                        models = connections::saved_models(&cfg).unwrap_or_default();
                    }
                    if let Some(current) = cfg.get("model").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                        if !models.iter().any(|m| m == current) {
                            models.push(current.to_string());
                        }
                    }
                    if models.is_empty() {
                        println!("No saved models for this connection.");
                    } else {
                        for m in models {
                            println!("{m}");
                        }
                    }
                    0
                }
                Err(err) => {
                    eprintln!("{err}");
                    1
                }
            }
        }
        other => {
            eprintln!("Unknown connections action {other:?}; use list, add, remove, activate, models.");
            2
        }
    }
}

/// Format an epoch timestamp in local time as `YYYY-MM-DD HH:MM`.
pub(crate) fn format_local_time(epoch: f64) -> String {
    let secs = if epoch.is_finite() { epoch as i64 } else { 0 };
    chrono::DateTime::from_timestamp(secs, 0)
        .map(|dt| dt.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "1970-01-01 00:00".to_string())
}

/// Resolve a session by ID prefix, printing the Python-parity error messages.
pub fn resolve_session(id: Option<&str>) -> Result<PathBuf, i32> {
    let Some(id) = id.filter(|s| !s.is_empty()) else {
        eprintln!("No session ID given (see `drakon sessions`).");
        return Err(1);
    };
    match session::find(id) {
        Some(d) => Ok(d),
        None => {
            eprintln!("No single session matches {id:?} (see `drakon sessions`).");
            Err(1)
        }
    }
}

/// Delete a session (move to trash) and remove its trace.
pub fn delete_session(dir: &std::path::Path, yes: bool) -> i32 {
    if !yes {
        let title = session::info(dir)
            .get("title")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .unwrap_or("untitled")
            .to_string();
        let name = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if std::io::stdin().is_terminal() {
            eprint!("Delete session {name} ({title})? [y/N] ");
            let _ = std::io::stderr().flush();
        }
        let mut line = String::new();
        let read = std::io::stdin().read_line(&mut line);
        match read {
            Ok(0) | Err(_) => {
                // End of input at the question (or a closed stdin): nothing is deleted, and the person is told why.
                eprintln!("No answer; nothing was deleted (use -y).");
                return 1;
            }
            Ok(_) => {
                if line.trim().to_lowercase() != "y" {
                    return 1;
                }
            }
        }
    }
    let name = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let outcome = (|| -> drakon_core::Result<()> {
        let _lock = session::lock_session(dir)?;
        session::move_to_trash(dir)?;
        let trace = drakon_runtime::calltrace::trace_dir(dir);
        if let Some(parent) = trace.parent() {
            let _ = drakon_core::safepath::remove(parent, &trace);
        }
        Ok(())
    })();
    match outcome {
        Ok(()) => {
            println!("Deleted {name}");
            0
        }
        Err(err) => {
            eprintln!("Could not delete session: {err}");
            1
        }
    }
}

/// `drakon sessions`.
pub fn cmd_sessions(args: SessionsArgs) -> i32 {
    match args.action.as_str() {
        "rm" | "delete" => {
            let dir = match resolve_session(args.id.as_deref()) {
                Ok(d) => d,
                Err(rc) => return rc,
            };
            delete_session(&dir, args.yes)
        }
        "list" => {
            let mut rows = session::all_sessions();
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            if !args.all {
                let cwd_str = cwd.canonicalize().unwrap_or(cwd).to_string_lossy().to_string();
                rows.retain(|r| r.get("cwd").and_then(Value::as_str) == Some(cwd_str.as_str()));
            }
            for r in rows.iter().take(args.limit) {
                let id = r.get("id").and_then(Value::as_str).unwrap_or("");
                let updated = r.get("updated").and_then(Value::as_f64).unwrap_or(0.0);
                let when = format_local_time(updated);
                let meta = r.get("meta").and_then(Value::as_object);
                let calls = meta
                    .and_then(|m| m.get("model_calls"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let input = meta
                    .and_then(|m| m.get("input_tokens"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let title: String = r
                    .get("title")
                    .and_then(Value::as_str)
                    .filter(|t| !t.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| "(untitled)".to_string());
                let title: String = title.chars().take(60).collect();
                let where_ = if args.all {
                    format!("  {}", r.get("cwd").and_then(Value::as_str).unwrap_or(""))
                } else {
                    String::new()
                };
                println!(
                    "{id}  {when}  {calls:>4} calls  {:>6.2}M in  {title}{where_}",
                    input as f64 / 1e6
                );
            }
            if rows.is_empty() {
                if args.all {
                    println!("No sessions yet.");
                } else {
                    println!("No sessions here yet.");
                }
            }
            0
        }
        other => {
            eprintln!("Unknown sessions action {other:?}; use list, rm.");
            2
        }
    }
}

/// `drakon trace`.
pub fn cmd_trace(args: TraceArgs) -> i32 {
    let dir = if let Some(id) = args.id.as_deref().filter(|s| !s.is_empty()) {
        session::find(id)
    } else {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        session::for_cwd(&cwd, false)
            .first()
            .and_then(|r| r.get("path").and_then(Value::as_str).map(PathBuf::from))
    };
    let Some(dir) = dir else {
        if let Some(id) = args.id.as_deref().filter(|s| !s.is_empty()) {
            eprintln!("No single session matches {id:?} (see `drakon sessions --all`).");
        } else {
            eprintln!("No session here yet (pass a session ID).");
        }
        return 1;
    };
    let name = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let trace_dir = drakon_runtime::calltrace::trace_dir(&dir);
    let reader = drakon_runtime::calltrace::Reader::open(&trace_dir);
    if reader.requests.is_empty() {
        eprintln!("{name} has no call trace: sessions record one from this version of Drakon on.");
        return 1;
    }
    if let Some(n) = args.request {
        if !reader.requests.contains_key(&n) {
            let max = reader.requests.keys().next_back().copied().unwrap_or(0);
            eprintln!("No request {n}; this session has 1 to {max}.");
            return 1;
        }
        let body = reader.body(n).unwrap_or(Value::Null);
        let mut text = serde_json::to_string_pretty(&body).unwrap_or_default();
        text.push('\n');
        if let Some(output) = &args.output {
            if let Err(err) = std::fs::write(output, &text) {
                eprintln!("Could not write {output}: {err}");
                return 1;
            }
            let check = if reader.check(n) {
                ""
            } else {
                " (it does NOT match the recorded hash)"
            };
            println!("Request {n} written to {output}{check}");
        } else {
            print!("{text}");
            let _ = std::io::stdout().flush();
        }
        return 0;
    }
    if args.verify {
        let bad: Vec<u64> = reader.requests.keys().copied().filter(|n| !reader.check(*n)).collect();
        let ok = reader.requests.len().saturating_sub(bad.len());
        if bad.is_empty() {
            println!("{ok} of {} requests rebuild exactly as sent", reader.requests.len());
        } else {
            println!(
                "{ok} of {} requests rebuild exactly as sent; these do not: {}",
                reader.requests.len(),
                bad.iter().map(u64::to_string).collect::<Vec<_>>().join(", ")
            );
        }
        return if bad.is_empty() { 0 } else { 1 };
    }
    let mut edits: BTreeMap<i64, Vec<&Map<String, Value>>> = BTreeMap::new();
    for ev in &reader.edits {
        let turn = ev.get("turn").and_then(Value::as_i64).unwrap_or(0);
        edits.entry(turn).or_default().push(ev);
    }
    let size_mb: f64 = std::fs::read_dir(&trace_dir)
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| e.metadata().ok().map(|m| m.len()))
                .sum::<u64>() as f64
                / 1e6
        })
        .unwrap_or(0.0);
    let failed: usize = reader
        .responses
        .values()
        .flat_map(|rs| rs.iter())
        .filter(|x| !x.get("ok").and_then(Value::as_bool).unwrap_or(false))
        .count();
    println!(
        "{name} · {} requests ({failed} failed) · {} context edits · trace {size_mb:.1} MB",
        reader.requests.len(),
        reader.edits.len()
    );
    println!("   #  turn  items   new  outcome");
    for (n, rec) in &reader.requests {
        let turn = rec.get("turn").and_then(Value::as_i64).unwrap_or(0);
        if let Some(list) = edits.remove(&(turn - 1)) {
            for ev in list {
                let removed = ev
                    .get("removed")
                    .and_then(Value::as_array)
                    .map(|a| a.len())
                    .unwrap_or(0);
                let added = ev.get("added").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0);
                let after = ev.get("after").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0);
                let when = ev.get("when").and_then(Value::as_str).unwrap_or("");
                println!(
                    "      edit ({when}): {removed} items removed, {added} written, {after} in the transcript after it"
                );
            }
        }
        let outs = reader.responses.get(n);
        let outcome = match outs.and_then(|v| v.last()) {
            Some(o) => {
                let ok = o.get("ok").and_then(Value::as_bool).unwrap_or(false);
                if ok {
                    let u = o.get("usage").and_then(Value::as_object);
                    let inp = u
                        .and_then(|u| u.get("input_tokens"))
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    let out = u
                        .and_then(|u| u.get("output_tokens"))
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    format!("ok · {} in, {} out", session::thousands(inp), session::thousands(out))
                } else {
                    let status = o
                        .get("status")
                        .or_else(|| o.get("error_type"))
                        .map(|v| match v {
                            Value::String(s) => s.clone(),
                            other => other.to_string(),
                        })
                        .unwrap_or_else(|| "no answer".into());
                    format!("failed: {status}")
                }
            }
            None => "no outcome (cut short)".to_string(),
        };
        let items = rec.get("items").and_then(Value::as_i64).unwrap_or(0);
        let add = rec.get("add").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0);
        println!("{n:>4}  {turn:>4}  {items:>5}  {add:>4}  {outcome}");
    }
    println!("drakon trace ID --request N prints a request exactly as sent; --verify checks them all.");
    0
}

/// `drakon skills`.
pub fn cmd_skills() -> i32 {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let trusted = session::trust(&cwd) == Some(true);
    let found = session::skills(&cwd, trusted);
    for s in &found {
        let desc: String = s.description.chars().take(100).collect();
        println!("{}  {desc}\n    {}", s.name, s.path.display());
    }
    if found.is_empty() {
        println!("No skills. A skill is a directory with a SKILL.md that opens with `name:` and `description:`, in:");
        for d in session::skill_dirs(&cwd, trusted) {
            println!("  {}", d.display());
        }
    }
    if !trusted {
        println!("This folder is not trusted, so its own skills are left out.");
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_host_with_a_cut_down_model_does_not_decide_its_limit() {
        let host = |context: i64| json!({"models": {"lab/m": {"limit": {"context": context, "output": 10}}}});
        let catalog = json!({"a": host(1_000_000), "b": host(1_000_000), "c": host(32_000)});
        let built = catalog_build(catalog.as_object().unwrap());
        assert_eq!(built["lab/m"]["context_window"], json!(1_000_000));
        assert_eq!(
            built["m"]["context_window"],
            json!(1_000_000),
            "also under its bare name"
        );
        assert_eq!(most_common([5, 3].into_iter()), Some(3), "the smaller one on a tie");
        assert_eq!(most_common(std::iter::empty()), None);
    }
}
