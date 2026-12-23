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
    let cost = match meta.get("spent_usd").and_then(Value::as_f64) {
        Some(spent) => format!(" · {}", drakon_core::prices::format_usd(spent)),
        None => String::new(),
    };
    format!(
        "{} · {} · context {} · session in {}{} out {}{cost}",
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

/// Rows with their text at the same place as in the other parts of `/usage`, which arrive one after another.
#[cfg(feature = "tui")]
pub fn aligned(mut rows: Vec<drakon_core::limits::Row>) -> Vec<drakon_core::limits::Row> {
    if let Some((label, _, _)) = rows.first_mut() {
        *label = format!("{label:<15}");
    }
    rows
}

#[cfg(feature = "tui")]
fn cached_share(cached: i64, input: i64) -> String {
    if input > 0 {
        format!(" ({:.0}%)", 100.0 * cached as f64 / input as f64)
    } else {
        String::new()
    }
}

/// What this session used, for `/usage`.
#[cfg(feature = "tui")]
pub fn usage_rows(cfg: &Map<String, Value>, meta: &Map<String, Value>) -> Vec<drakon_core::limits::Row> {
    use drakon_core::session::thousands;
    let count = |key: &str| meta_i64(meta, key);
    let (input, cached) = (count("input_tokens"), count("cached_tokens"));
    let mut read = format!("{} tokens", thousands(input));
    if cached > 0 {
        read.push_str(&format!(
            " · {} from the cache{}",
            thousands(cached),
            cached_share(cached, input)
        ));
    }
    if count("cache_write_tokens") > 0 {
        read.push_str(&format!(" · {} written to it", thousands(count("cache_write_tokens"))));
    }
    let mut written = format!("{} tokens", thousands(count("output_tokens")));
    if count("reasoning_tokens") > 0 {
        written.push_str(&format!(" · {} of them thinking", thousands(count("reasoning_tokens"))));
    }
    let mut calls = format!(
        "{} to the model · {} to tools",
        thousands(count("model_calls")),
        thousands(count("tool_calls"))
    );
    let waited = meta_f64(meta, "model_latency_s");
    if waited >= 1.0 {
        calls.push_str(&format!(
            " · {} waiting for the model",
            drakon_core::limits::span(waited)
        ));
    }
    let (used, window) = (count("last_context_tokens"), meta_i64(cfg, "context_window"));
    let context = if window > 0 {
        format!(
            "{} of {} tokens ({:.0}%)",
            thousands(used),
            thousands(window),
            100.0 * used as f64 / window as f64
        )
    } else {
        format!("{} tokens", thousands(used))
    };
    let mut rows = vec![
        ("This session", footer_model(cfg)),
        ("  Calls", calls),
        ("  Input", read),
        ("  Output", written),
        ("  Context", context),
    ];
    if let Some(spent) = meta.get("spent_usd").and_then(Value::as_f64) {
        use drakon_core::connected::{on_claude_plan, on_plan};
        let plan = on_claude_plan(cfg) || on_plan(cfg);
        let note = if plan { ", which a plan does not charge" } else { "" };
        rows.push((
            "  Cost",
            format!("{} at list prices{note}", drakon_core::prices::format_usd(spent)),
        ));
    }
    aligned(
        rows.into_iter()
            .map(|(label, text)| (label.to_string(), text, ""))
            .collect(),
    )
}

/// What Drakon's sessions of the last seven days used, by model; nothing when there were none.
///
/// Blocking: reads the sessions' counters.
#[cfg(feature = "tui")]
pub fn recent_rows() -> Vec<drakon_core::limits::Row> {
    const DAYS: f64 = 7.0;
    const MODELS: usize = 5;
    let mut by = std::collections::BTreeMap::new();
    drakon_core::stats::drakon(drakon_core::home::epoch_secs() - DAYS * 86400.0, &mut by);
    let line = |t: &drakon_core::stats::Totals| {
        let (calls, input, cached, output) = (t.calls, t.input, t.cached, t.output);
        let cost = t.cost_text().map(|cost| format!(" · {cost}")).unwrap_or_default();
        format!(
            "{} call{} · in {}{} · out {}{cost}",
            drakon_core::session::thousands(calls),
            if calls == 1 { "" } else { "s" },
            kfmt(input as f64),
            cached_share(cached, input).replace(')', " cached)"),
            kfmt(output as f64)
        )
    };
    let mut models: Vec<_> = by.iter().filter(|(_, t)| t.calls > 0).collect();
    if models.is_empty() {
        return Vec::new();
    }
    models.sort_by_key(|(_, t)| std::cmp::Reverse(t.input + t.output));
    let mut all = drakon_core::stats::Totals::default();
    for (_, t) in &models {
        all.merge(t);
    }
    let total = line(&all);
    let sessions = all.sessions.len();
    let plural = if sessions == 1 { "" } else { "s" };
    let mut rows = vec![(
        "Last 7 days".to_string(),
        format!("{sessions} Drakon session{plural} · {total}"),
        "",
    )];
    for (at, (key, t)) in models.iter().take(MODELS).enumerate() {
        let model = key.split_once('|').map_or(key.as_str(), |(_, model)| model);
        let label = if at == 0 { "  By model" } else { "" };
        let text = format!("{model} · {}", line(t));
        rows.push((label.to_string(), text, ""));
    }
    if models.len() > MODELS {
        rows.push((String::new(), format!("and {} more", models.len() - MODELS), "dim"));
    }
    aligned(rows)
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

    #[cfg(feature = "tui")]
    #[test]
    fn usage_shows_everything_that_is_counted_and_nothing_that_is_not() {
        let cfg = json!({"model": "claude-opus-5-6", "reasoning_effort": "low", "context_window": 1_000_000});
        let meta = json!({"model_calls": 3, "tool_calls": 2, "input_tokens": 8705, "cached_tokens": 5615,
                          "cache_write_tokens": 3080, "output_tokens": 217, "reasoning_tokens": 40,
                          "last_context_tokens": 3084, "model_latency_s": 5.3});
        let text = |meta: &Value| -> Vec<String> {
            let rows = usage_rows(cfg.as_object().unwrap(), meta.as_object().unwrap());
            rows.into_iter()
                .map(|(label, text, _)| format!("{}: {text}", label.trim()))
                .collect()
        };
        assert_eq!(
            text(&meta),
            [
                "This session: claude-opus-5-6 · low",
                "Calls: 3 to the model · 2 to tools · 5s waiting for the model",
                "Input: 8,705 tokens · 5,615 from the cache (65%) · 3,080 written to it",
                "Output: 217 tokens · 40 of them thinking",
                "Context: 3,084 of 1,000,000 tokens (0%)",
            ]
        );
        assert_eq!(text(&json!({}))[2..4], ["Input: 0 tokens", "Output: 0 tokens"]);
        let mut priced = meta.clone();
        priced["spent_usd"] = json!(0.21);
        let cost = |provider: &str| {
            let cfg = json!({"provider": provider, "auth": "api_key", "api_base": "http://127.0.0.1:9/v1"});
            let rows = usage_rows(cfg.as_object().unwrap(), priced.as_object().unwrap());
            rows.last().unwrap().1.clone()
        };
        assert_eq!(cost("openai-chat"), "≈$0.21 at list prices");
        assert_eq!(
            cost("claude-agent"),
            "≈$0.21 at list prices, which a plan does not charge"
        );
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
