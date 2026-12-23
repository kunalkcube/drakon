//! Shared status/footer formatting for sessions (`status_text`, `context_share`).

use drakon_runtime::agent::Agent;
use serde_json::{Map, Value};

/// `512`, `12.1K`, `3.4M` — matching Python `kfmt`.
pub fn kfmt(n: f64) -> String {
    if n >= 1e6 {
        format!("{:.1}M", n / 1e6)
    } else if n >= 1e3 {
        format!("{:.1}K", n / 1e3)
    } else {
        format!("{}", n as i64)
    }
}

fn meta_i64(meta: &Map<String, Value>, key: &str) -> i64 {
    meta.get(key)
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_f64().map(|f| f as i64))
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        })
        .unwrap_or(0)
}

fn meta_f64(meta: &Map<String, Value>, key: &str) -> f64 {
    meta.get(key)
        .and_then(|v| v.as_f64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
        .unwrap_or(0.0)
}

/// The one-line status printed at the end of a headless run.
pub fn status_text_of(cfg: &Map<String, Value>, meta: &Map<String, Value>) -> String {
    let input = meta_i64(meta, "input_tokens");
    let cached_tokens = meta_i64(meta, "cached_tokens");
    let cached = if input > 0 {
        format!(" ({:.0}% cached)", 100.0 * cached_tokens as f64 / input as f64)
    } else {
        String::new()
    };
    let used_raw = meta_i64(meta, "last_context_tokens");
    let used = match cfg.get("context_window").and_then(Value::as_u64) {
        Some(window) if window > 0 => format!(
            "{}/{} ({:.0}%)",
            kfmt(used_raw as f64),
            kfmt(window as f64),
            100.0 * used_raw as f64 / window as f64
        ),
        _ => kfmt(used_raw as f64),
    };
    format!(
        "{} · {} · context {} · session in {}{} out {}",
        cfg.get("model").and_then(Value::as_str).unwrap_or(""),
        cfg.get("reasoning_effort").and_then(Value::as_str).unwrap_or(""),
        used,
        kfmt(input as f64),
        cached,
        kfmt(meta_i64(meta, "output_tokens") as f64),
    )
}

/// The one-line status printed at the end of a headless run.
pub fn status_text(agent: &Agent) -> String {
    status_text_of(&agent.cfg, &agent.meta)
}

/// The share of the context window the last request used (0..1), or None before the first one.
#[cfg_attr(not(feature = "tui"), allow(dead_code))]
pub fn context_share(cfg: &Map<String, Value>, meta: &Map<String, Value>) -> Option<f64> {
    let window = meta_f64(cfg, "context_window");
    let used = meta_f64(meta, "last_context_tokens");
    (window > 0.0 && used > 0.0).then(|| (used / window).min(1.0))
}

/// The model and effort, as the footer shows them.
#[cfg(feature = "tui")]
pub fn footer_model(cfg: &Map<String, Value>) -> String {
    ["model", "reasoning_effort"]
        .into_iter()
        .filter_map(|key| cfg.get(key)?.as_str())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
}

#[cfg(feature = "tui")]
pub fn account_text(cfg: &Map<String, Value>, meta: &Map<String, Value>) -> String {
    use drakon_runtime::ProviderKind;
    let provider = drakon_core::providers::of_config(cfg);
    let env = cfg.get("api_key_env").and_then(Value::as_str).unwrap_or("");
    let base = cfg.get("api_base").and_then(Value::as_str).unwrap_or("");
    let via = if !base.is_empty()
        && !provider.api_base.is_empty()
        && base.trim_end_matches('/') != provider.api_base.trim_end_matches('/')
    {
        let clean = base.split(['?', '#']).next().unwrap_or("");
        clean
            .split_once("://")
            .map(|(_, address)| address)
            .unwrap_or(clean)
            .split('/')
            .next()
            .map(|authority| authority.rsplit('@').next().unwrap_or(""))
            .filter(|host| !host.is_empty())
            .map_or_else(String::new, |host| format!(" via {host}"))
    } else {
        String::new()
    };
    let key = if !env.is_empty() && std::env::var(env).is_ok_and(|value| !value.trim().is_empty()) {
        format!("{env} in the environment")
    } else if !env.is_empty() && drakon_core::providers::api_key(Some(env)).is_some() {
        format!("{env} saved")
    } else {
        String::new()
    };
    let auth = meta.get("auth").and_then(Value::as_str).unwrap_or("");
    let plan = auth == "chatgpt" || (auth.is_empty() && drakon_core::connections::plan_signs(cfg));
    let unnamed = if !via.is_empty() && env.is_empty() {
        format!("no API key{via}: --api-key-env names one")
    } else {
        String::new()
    };
    match provider.kind {
        ProviderKind::Chat => format!(
            "{} · {}",
            if base.is_empty() {
                "set api_base".into()
            } else {
                safe_service_address(base)
            },
            if key.is_empty() { "no API key" } else { &key },
        ),
        ProviderKind::ClaudeAgent => drakon_core::connections::describe(cfg),
        ProviderKind::Anthropic if !key.is_empty() => format!("Anthropic API{via} · {key}"),
        ProviderKind::Anthropic if !unnamed.is_empty() => format!("Anthropic API · {unnamed}"),
        ProviderKind::Anthropic => "Anthropic API · no key: drakon login anthropic".into(),
        _ if plan => format!("Using ChatGPT plan · Manage usage: {}", drakon_runtime::auth::USAGE_URL),
        _ if !key.is_empty() => format!("Using {key}{via}"),
        _ if auth == "api_key" => format!("Using an API key{via}"),
        _ if !unnamed.is_empty() => format!("N{}", &unnamed[1..]),
        _ => "Not signed in: /login, or set OPENAI_API_KEY".into(),
    }
}

/// Show the configured service without userinfo, query parameters or fragments.
pub fn safe_service_address(base: &str) -> String {
    let clean = base.split(['?', '#']).next().unwrap_or("");
    let (scheme, address) = clean.split_once("://").unwrap_or(("", clean));
    let (authority, path) = address.split_once('/').unwrap_or((address, ""));
    let host = authority.rsplit('@').next().unwrap_or("");
    let scheme = if scheme.is_empty() {
        String::new()
    } else {
        format!("{scheme}://")
    };
    let path = if path.is_empty() {
        String::new()
    } else {
        format!("/{path}")
    };
    format!("{scheme}{host}{path}")
}

#[cfg(feature = "tui")]
pub fn interactive_rows(
    cfg: &Map<String, Value>,
    meta: &Map<String, Value>,
    cwd: &std::path::Path,
    session_dir: &std::path::Path,
) -> Vec<(String, String, &'static str)> {
    use drakon_core::session::thousands;
    let provider = cfg
        .get("provider")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("openai-responses");
    let model = footer_model(cfg);
    let account = account_text(cfg, meta);
    let credentials = credential_names(cfg, account.starts_with("Using ChatGPT plan"));
    let used = meta_i64(meta, "last_context_tokens");
    let window = meta_i64(cfg, "context_window");
    let mut context = format!("{} tokens", thousands(used));
    if window > 0 {
        context.push_str(&format!(
            " of {} ({:.0}%)",
            thousands(window),
            100.0 * used as f64 / window as f64
        ));
    }
    let input = meta_i64(meta, "input_tokens");
    let output = meta_i64(meta, "output_tokens");
    let mut tokens = format!("in {}", thousands(input));
    if input > 0 {
        tokens.push_str(&format!(
            " ({:.0}% cached)",
            100.0 * meta_i64(meta, "cached_tokens") as f64 / input as f64
        ));
    }
    tokens.push_str(&format!(" · out {}", thousands(output)));
    let settings = Value::Object(drakon_core::session::load_settings());
    let servers = drakon_mcp::servers(&settings).len();
    let skills = drakon_core::session::skills(cwd, cfg.get("project_instructions") != Some(&Value::Bool(false))).len();
    let calls = format!(
        "model calls {} · tool calls {} · context edits {}",
        meta_i64(meta, "model_calls"),
        meta_i64(meta, "tool_calls"),
        meta_i64(meta, "transcript_edits"),
    );
    let extras = format!(
        "{servers} MCP server{} (/mcp) · {skills} skill{} (/skills)",
        if servers == 1 { "" } else { "s" },
        if skills == 1 { "" } else { "s" },
    );
    [
        ("Model", format!("{model} · {provider}"), ""),
        ("Account", account, ""),
        (
            "Credentials",
            if credentials.is_empty() {
                "none: /login".into()
            } else {
                credentials.join(" · ")
            },
            if credentials.is_empty() { "warn" } else { "" },
        ),
        ("Context", context, ""),
        ("This session", calls, ""),
        ("Tokens", tokens, ""),
        ("Extras", extras, ""),
        ("Session", drakon_tui::composer::short_path(session_dir), ""),
    ]
    .into_iter()
    .map(|(label, value, role)| (label.to_string(), value, role))
    .collect()
}

#[cfg(feature = "tui")]
fn credential_names(cfg: &Map<String, Value>, plan: bool) -> Vec<String> {
    let store = drakon_core::auth::Store::new(drakon_core::home::drakon_home());
    let mut found = Vec::new();
    if drakon_core::connected::on_claude_plan(cfg) {
        found.push("the claude program's sign-in (in use)".to_string());
    }
    if let Some(account) = store.active().filter(|a| {
        a.get("refresh_token")
            .and_then(Value::as_str)
            .is_some_and(|token| !token.is_empty())
    }) {
        let identity = account
            .get("email")
            .or_else(|| account.get("subject"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let usage = if account.get("plan_usage").and_then(Value::as_bool).unwrap_or(false) {
            ""
        } else {
            ", plan usage not enabled"
        };
        let active = if plan { " (in use)" } else { "" };
        found.push(format!("ChatGPT sign-in ({identity}{usage}){active}"));
    }
    let saved = store.api_keys();
    let active = cfg.get("api_key_env").and_then(Value::as_str);
    let names: std::collections::BTreeSet<_> = crate::keys::key_services()
        .iter()
        .filter_map(|(_, service)| service.api_key_env)
        .chain(saved.keys().map(String::as_str))
        .collect();
    for name in names {
        let source = if std::env::var(name).is_ok_and(|value| !value.trim().is_empty()) {
            "in the environment"
        } else if saved.contains_key(name) {
            "saved"
        } else {
            continue;
        };
        let used = if !plan && active == Some(name) { " (in use)" } else { "" };
        found.push(format!("{name} {source}{used}"));
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn kfmt_matches_python() {
        assert_eq!(kfmt(512.0), "512");
        assert_eq!(kfmt(12_100.0), "12.1K");
        assert_eq!(kfmt(3_400_000.0), "3.4M");
    }

    #[test]
    fn status_text_formats_context_and_usage() {
        let dir = std::env::temp_dir().join(format!(
            "drakon-status-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut agent = Agent::new(&dir).unwrap();
        agent.cfg.insert("model".into(), json!("gpt-6-astra"));
        agent.cfg.insert("reasoning_effort".into(), json!("high"));
        agent.cfg.insert("context_window".into(), json!(200_000));
        agent.meta.insert("input_tokens".into(), json!(1000));
        agent.meta.insert("cached_tokens".into(), json!(500));
        agent.meta.insert("output_tokens".into(), json!(25));
        agent.meta.insert("last_context_tokens".into(), json!(50_000));
        // A cost saved by an older version is no longer shown.
        agent.meta.insert("cost_usd".into(), json!(0.25));
        let text = status_text(&agent);
        assert!(text.contains("gpt-6-astra · high"));
        assert!(text.contains("context 50.0K/200.0K (25%)"));
        assert!(text.contains("session in 1.0K (50% cached) out 25"));
        assert!(!text.contains('$'), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
