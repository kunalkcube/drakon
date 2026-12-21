//! Service presets, credential diagnostics, and login/logout helpers shared by `drakon login`,
//! `status`, `models`, and `check`.

use std::collections::BTreeMap;
use std::io::{IsTerminal, Write};
use std::time::Duration;

use drakon_core::connections;
use drakon_core::providers;
use drakon_core::session::{self, ProviderKind, Service};
use serde_json::{json, Map, Value};

/// A key service preset: `(service_id, &Service)`.
pub fn key_services() -> Vec<(&'static str, &'static Service)> {
    session::services()
        .iter()
        .filter(|(_, spec)| spec.api_key_env.is_some() && spec.auth.is_none())
        .map(|(id, spec)| (*id, spec))
        .collect()
}

/// Google sign-in services (Vertex AI).
pub fn google_services() -> Vec<(&'static str, &'static Service)> {
    session::services()
        .iter()
        .filter(|(_, spec)| spec.auth == Some("google"))
        .map(|(id, spec)| (*id, spec))
        .collect()
}

/// What `login`/`logout` act on when it is an API key: `(label, provider or None, variable name)`.
pub fn key_target(service: &str, key_env: Option<&str>) -> Option<(String, Option<ProviderKind>, String)> {
    if let Some(name) = key_env {
        return Some((name.to_string(), None, name.to_string()));
    }
    let (_, spec) = key_services().into_iter().find(|(id, _)| *id == service)?;
    Some((
        spec.label.to_string(),
        Some(spec.provider),
        spec.api_key_env.unwrap_or_default().to_string(),
    ))
}

/// `Using ChatGPT plan · Manage usage: ...`
pub fn plan_line() -> String {
    format!("Using ChatGPT plan · Manage usage: {}", drakon_runtime::auth::USAGE_URL)
}

/// Read a line typed at a terminal, or *offered* when nobody is there to type it.
pub fn read_line(prompt: &str, offered: &str) -> String {
    if !std::io::stdin().is_terminal() {
        return offered.to_string();
    }
    if offered.is_empty() {
        print!("{prompt}: ");
    } else {
        print!("{prompt} [{offered}]: ");
    }
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line).is_err() {
        return offered.to_string();
    }
    let trimmed = line.trim();
    if trimmed.is_empty() {
        offered.to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(unix)]
struct EchoGuard {
    saved: String,
}

#[cfg(unix)]
impl EchoGuard {
    fn disable() -> Option<Self> {
        let saved = std::process::Command::new("stty")
            .arg("-g")
            .stdin(std::process::Stdio::inherit())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty())?;
        let disabled = std::process::Command::new("stty")
            .arg("-echo")
            .stdin(std::process::Stdio::inherit())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .ok()
            .map(|s| s.success())
            .unwrap_or(false);
        if disabled {
            Some(Self { saved })
        } else {
            let _ = std::process::Command::new("stty")
                .arg(&saved)
                .stdin(std::process::Stdio::inherit())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            None
        }
    }
}

#[cfg(unix)]
impl Drop for EchoGuard {
    fn drop(&mut self) {
        let _ = std::process::Command::new("stty")
            .arg(&self.saved)
            .stdin(std::process::Stdio::inherit())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

/// A key typed without echo when stdin is a terminal, or the first line of a pipe.
pub fn read_secret(prompt: &str) -> String {
    let is_tty = std::io::stdin().is_terminal();
    #[cfg(unix)]
    let _guard = if is_tty {
        eprint!("{prompt}");
        let _ = std::io::stderr().flush();
        EchoGuard::disable()
    } else {
        None
    };
    #[cfg(not(unix))]
    if is_tty {
        eprint!("{prompt}");
        let _ = std::io::stderr().flush();
    }
    let mut line = String::new();
    let _ = std::io::stdin().read_line(&mut line);
    if is_tty {
        eprintln!();
    }
    line.trim().to_string()
}

/// Make `name` the provider of new sessions (with optional preset keys like api_base / api_key_env / model).
pub fn set_default_provider(name: &str, extra: &Map<String, Value>) -> Result<Vec<String>, String> {
    let _lock = session::settings_lock().map_err(|e| e.to_string())?;
    let data = session::read_settings().map_err(|e| e.0)?;
    let (updated, dropped) = connections::switch_provider(&data, name, extra).map_err(|e| e.message)?;
    session::write_settings(&updated).map_err(|e| e.to_string())?;
    Ok(dropped)
}

/// The places the service's address leaves open, from flags or typed at a terminal.
pub fn ask_places(
    service: &str,
    flags: &BTreeMap<String, String>,
    label: &str,
    key_env: bool,
) -> Option<BTreeMap<String, String>> {
    let mut places = BTreeMap::new();
    if key_env {
        return Some(places);
    }
    for (place, offered) in session::service_places(service) {
        let raw = flags
            .get(&place)
            .filter(|v| !v.is_empty())
            .cloned()
            .unwrap_or_else(|| read_line(&format!("{label} {place}"), &offered));
        let value = raw.trim().to_string();
        if let Some(problem) = session::place_problem(&place, &value) {
            eprintln!(
                "{problem}{}",
                if value.is_empty() {
                    format!(" Pass --{place}.")
                } else {
                    String::new()
                }
            );
            return None;
        }
        places.insert(place, value);
    }
    Some(places)
}

/// Save an API key under *name* in auth.json and, when it is the only credential or *default* is set,
/// make its provider (and service preset) the one new sessions use.
#[allow(clippy::too_many_arguments)]
pub fn save_key(
    label: &str,
    provider: Option<&str>,
    name: &str,
    key: &str,
    default: bool,
    service: Option<&str>,
    places: &BTreeMap<String, String>,
    model: Option<&str>,
) -> Result<(Vec<String>, bool), String> {
    let store = drakon_core::auth::Store::default();
    let others = store.has_login()
        || crate::connect::providers().iter().any(|p| p.problem.is_none())
        || key_services()
            .iter()
            .any(|(_, spec)| providers::api_key(spec.api_key_env).is_some());
    store.set_api_key(name, Some(key)).map_err(|e| e.to_string())?;
    let mut said = vec![format!(
        "Saved in {} (only your account can read it). It is used when {name} is not set in the environment.",
        store.path().display()
    )];
    let Some(provider) = provider else {
        said.push(format!(
            "Name it in the settings that use it: \"api_key_env\": \"{name}\"."
        ));
        return Ok((said, false));
    };
    let extra = session::service_settings(service.unwrap_or(""), places, model)?;
    let settings = session::load_settings();
    let current = settings
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("openai-responses");
    let same_service = current == provider
        && extra
            .iter()
            .filter(|(k, _)| k.as_str() != "model")
            .all(|(k, v)| settings.get(k) == Some(v));
    if default || (!same_service && !others) {
        // Said outright, or a ChatGPT sign-in would be used in place of the key at OpenAI's own address.
        let mut chosen = extra.clone();
        chosen.entry("auth").or_insert_with(|| json!("api_key"));
        let dropped = set_default_provider(provider, &chosen)?;
        if dropped.is_empty() {
            said.push(format!("New sessions use {label}."));
        } else {
            said.push(format!(
                "New sessions use {label} (removed the previous provider's {} from {}).",
                dropped.join(", "),
                session::settings_path().display()
            ));
        }
        return Ok((said, false));
    }
    Ok((said, !same_service))
}

/// What to do about a remote (SSH/container) sign-in, or `None` here.
pub fn remote_sign_in(port: u16) -> Option<String> {
    let has_env = |name: &str| std::env::var(name).map(|v| !v.is_empty()).unwrap_or(false);
    if has_env("SSH_CONNECTION") || has_env("SSH_TTY") {
        return Some(format!(
            "This is a remote machine: the sign-in ends at 127.0.0.1:{port} here. Forward that port from \
             your own computer first (ssh -L {port}:127.0.0.1:{port} <this host>), then open the link there."
        ));
    }
    if std::path::Path::new("/.dockerenv").exists() || std::path::Path::new("/run/.containerenv").exists() {
        return Some(format!(
            "This is a container: the sign-in ends at 127.0.0.1:{port} inside it, which your browser cannot \
             reach. Sign in on your own machine and copy ~/.drakon/auth.json into the container (mode 0600), or publish the port."
        ));
    }
    None
}

/// Read the active account's email or subject.
pub fn account_display(acct: &Value) -> String {
    acct.get("email")
        .and_then(Value::as_str)
        .filter(|e| !e.is_empty())
        .or_else(|| acct.get("subject").and_then(Value::as_str))
        .unwrap_or("your account")
        .to_string()
}

/// Build a `BTreeMap` from the `--region`/`--resource`/`--project` flags.
pub fn flag_places(
    region: Option<&String>,
    resource: Option<&String>,
    project: Option<&String>,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (k, v) in [("region", region), ("resource", resource), ("project", project)] {
        if let Some(value) = v {
            out.insert(k.to_string(), value.clone());
        }
    }
    out
}

/// Sign-in timeout used by ChatGPT OAuth browser flow.
pub const LOGIN_TIMEOUT: Duration = Duration::from_secs(600);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_and_google_service_tables_cover_python_presets() {
        let keys: Vec<&str> = key_services().into_iter().map(|(id, _)| id).collect();
        assert!(keys.contains(&"openai"));
        assert!(keys.contains(&"anthropic"));
        assert!(keys.contains(&"azure-claude"));
        assert_eq!(keys.len(), 21);
        let google: Vec<&str> = google_services().into_iter().map(|(id, _)| id).collect();
        assert_eq!(google, vec!["vertex", "vertex-claude"]);
    }

    #[test]
    fn credentials_problem_matches_expected_messages() {
        let local = json!({"provider": "openai-responses", "api_base": "http://127.0.0.1:4000/v1"})
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(drakon_core::connected::credentials_problem(&local), None);
        let chat = json!({"provider": "openai-chat"}).as_object().unwrap().clone();
        assert_eq!(drakon_core::connected::credentials_problem(&chat), None);
        let anthropic = json!({"provider": "anthropic"}).as_object().unwrap().clone();
        let msg = drakon_core::connected::credentials_problem(&anthropic).unwrap();
        assert!(msg.contains("drakon login anthropic"));
    }

    #[test]
    fn key_target_resolves_service_and_env_override() {
        let (label, prov, env) = key_target("openai", None).unwrap();
        assert_eq!(label, "OpenAI");
        assert_eq!(prov, Some(ProviderKind::Responses));
        assert_eq!(env, "OPENAI_API_KEY");
        let (label, prov, env) = key_target("openai", Some("CUSTOM_KEY")).unwrap();
        assert_eq!(label, "CUSTOM_KEY");
        assert_eq!(prov, None);
        assert_eq!(env, "CUSTOM_KEY");
    }
}
