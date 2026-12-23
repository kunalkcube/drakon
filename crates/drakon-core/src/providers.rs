//! The provider table Drakon's domain code needs: each API's name, default address and key variable, and how a
//! config's key variable is resolved. The wire protocols themselves live in `drakon-runtime`.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use drakon_runtime::auth::NeedLogin;
use drakon_runtime::ProviderKind;

/// What one provider is, as the domain code sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Provider {
    pub kind: ProviderKind,
    pub api_base: &'static str,
    pub api_key_env: &'static str,
}

const RESPONSES: Provider = Provider {
    kind: ProviderKind::Responses,
    api_base: "https://api.openai.com/v1",
    api_key_env: "OPENAI_API_KEY",
};
const CHAT: Provider = Provider {
    kind: ProviderKind::Chat,
    // No default: set api_base for the service you use.
    api_base: "",
    api_key_env: "OPENAI_API_KEY",
};
const ANTHROPIC: Provider = Provider {
    kind: ProviderKind::Anthropic,
    api_base: "https://api.anthropic.com",
    api_key_env: "ANTHROPIC_API_KEY",
};
const CLAUDE_AGENT: Provider = Provider {
    kind: ProviderKind::ClaudeAgent,
    // The person's claude program has the address and the sign-in.
    api_base: "",
    api_key_env: "",
};

/// Every provider, in the order the Python dict lists them.
pub fn providers() -> [Provider; 4] {
    [RESPONSES, CHAT, ANTHROPIC, CLAUDE_AGENT]
}

/// One provider by name; an unknown name (or none) is the Responses API, as `providers.get`.
pub fn get(kind: ProviderKind) -> Provider {
    match kind {
        ProviderKind::Responses => RESPONSES,
        ProviderKind::Chat => CHAT,
        ProviderKind::Anthropic => ANTHROPIC,
        ProviderKind::ClaudeAgent => CLAUDE_AGENT,
    }
}

/// The provider a config names (`provider`, default Responses).
pub fn of_config(config: &Map<String, Value>) -> Provider {
    let kind = config
        .get("provider")
        .and_then(Value::as_str)
        .and_then(ProviderKind::parse)
        .unwrap_or(ProviderKind::Responses);
    get(kind)
}

/// The variable that holds the API key of a session with this config. One the config names is used as named. The
/// provider's own stands in only at the provider's own address: that key is that service's, and an address set for
/// another service must name the key it is to be sent.
pub fn key_env(config: &Map<String, Value>, provider: Provider) -> Option<String> {
    if let Some(named) = config
        .get("api_key_env")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return Some(named.to_string());
    }
    let own = provider.api_base.trim_end_matches('/');
    let base = config
        .get("api_base")
        .and_then(Value::as_str)
        .unwrap_or(own)
        .trim_end_matches('/');
    if !own.is_empty() && base == own {
        Some(provider.api_key_env.to_string())
    } else {
        None
    }
}

/// The key named `env_name`: from the environment, else the one saved under that name with `drakon login`
/// (auth.json).
pub fn api_key(env_name: Option<&str>) -> Option<String> {
    // A value of nothing but spaces is no key: it must not win over another way to sign in.
    selected_key(env_name).filter(|key| !key.is_empty())
}

/// Same as [`api_key`], using a pre-loaded map of saved API keys to avoid re-reading `auth.json`.
pub(crate) fn api_key_with(env_name: Option<&str>, saved_keys: &BTreeMap<String, String>) -> Option<String> {
    let name = env_name?;
    let value = std::env::var(name)
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| saved_keys.get(name).cloned())?;
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// The trimmed value of a setting that holds something, even if only spaces.
fn selected_key(env_name: Option<&str>) -> Option<String> {
    let name = env_name?;
    let value = std::env::var(name)
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| crate::auth::Store::default().api_keys().get(name).cloned())?;
    Some(value.trim().to_string())
}

/// Whether a key can be sent at all: something, in printable ASCII. An HTTP header takes nothing else.
pub fn well_formed(key: &str) -> bool {
    !key.is_empty() && key.bytes().all(|b| (0x20..=0x7e).contains(&b))
}

/// The key a request is about to send: validate only the selected key, not unrelated settings checked while
/// choosing a sign-in. HTTP header errors can include the entire value, so reject it before handing it to the
/// transport and name only the setting.
pub fn request_key(env_name: Option<&str>) -> Result<Option<String>, NeedLogin> {
    let key = selected_key(env_name);
    if let Some(key) = &key {
        if !well_formed(key) {
            return Err(NeedLogin(format!(
                "Invalid API key for {}; check the value for unexpected characters.",
                env_name.unwrap_or_default()
            )));
        }
    }
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn config(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn table_matches_the_python_providers() {
        assert_eq!(get(ProviderKind::Responses), RESPONSES);
        assert_eq!(get(ProviderKind::Chat).api_base, "");
        assert_eq!(get(ProviderKind::Anthropic).api_base, "https://api.anthropic.com");
        assert_eq!(providers().len(), 4);
        // The claude program has the address and the sign-in: there is neither here to ask for or to send.
        let claude = get(ProviderKind::ClaudeAgent);
        assert_eq!((claude.api_base, claude.api_key_env), ("", ""));
        assert_eq!(key_env(&config(json!({"provider": "claude-agent"})), claude), None);
    }

    #[test]
    fn keys_are_trimmed_and_malformed_selected_keys_are_rejected_by_name() {
        let mut env = crate::test_env::EnvGuard::new();
        let saved = tempfile::tempdir().unwrap();
        let value = "  sk-other  \r\n";
        let mut check = |source: &str| {
            crate::home::with_home_override(saved.path(), || {
                if source == "saved" {
                    env.remove("DRAKON_TEST_OTHER_KEY");
                    crate::auth::Store::default()
                        .set_api_key("DRAKON_TEST_OTHER_KEY", Some(value))
                        .unwrap();
                } else {
                    env.set("DRAKON_TEST_OTHER_KEY", value);
                }
                assert_eq!(api_key(Some("DRAKON_TEST_OTHER_KEY")).as_deref(), Some("sk-other"));
                assert_eq!(
                    request_key(Some("DRAKON_TEST_OTHER_KEY")).unwrap().as_deref(),
                    Some("sk-other")
                );
                env.set("DRAKON_TEST_OTHER_KEY", "sk-other\ninvalid");
                let err = request_key(Some("DRAKON_TEST_OTHER_KEY")).unwrap_err();
                assert!(err.0.contains("DRAKON_TEST_OTHER_KEY"), "{err}");
                assert!(!err.0.contains("sk-other"), "{err}");
                env.set("DRAKON_TEST_OTHER_KEY", "   ");
                assert_eq!(api_key(Some("DRAKON_TEST_OTHER_KEY")), None, "only spaces are no key");
                let err = request_key(Some("DRAKON_TEST_OTHER_KEY")).unwrap_err();
                assert!(err.0.contains("DRAKON_TEST_OTHER_KEY"), "{err}");
                assert_eq!(request_key(None).unwrap(), None);
                assert_eq!(request_key(Some("DRAKON_TEST_UNSET_KEY")).unwrap(), None);
                env.remove("DRAKON_TEST_OTHER_KEY");
            });
        };
        check("saved");
        check("environment");
    }

    #[test]
    fn key_env_only_lends_the_provider_its_own_key() {
        let own = config(json!({"provider": "openai-responses"}));
        assert_eq!(key_env(&own, RESPONSES).as_deref(), Some("OPENAI_API_KEY"));
        // A gateway address must name its key.
        let gateway = config(json!({"provider": "openai-responses", "api_base": "http://127.0.0.1:4000/v1"}));
        assert_eq!(key_env(&gateway, RESPONSES), None);
        let named = config(json!({"api_base": "http://127.0.0.1:4000/v1", "api_key_env": "LITELLM_KEY"}));
        assert_eq!(key_env(&named, RESPONSES).as_deref(), Some("LITELLM_KEY"));
        // A trailing slash is not a different address.
        let slash = config(json!({"api_base": "https://api.anthropic.com/"}));
        assert_eq!(key_env(&slash, ANTHROPIC).as_deref(), Some("ANTHROPIC_API_KEY"));
    }
}
