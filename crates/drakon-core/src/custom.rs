//! The `providers` setting: custom providers and their models, in the format of <https://models.dev/api.json>, so that an
//! entry can be copied from there.
//!
//! ```json
//! {"my-gateway": {"api": "http://127.0.0.1:4000/v1", "env": ["MY_KEY"], "models": {"some-model": {
//!     "limit": {"context": 1000000, "output": 64000},
//!     "cost": {"input": 0.3, "output": 1.2, "cache_read": 0.007},
//!     "reasoning_options": [{"type": "effort", "values": ["low", "high"]}]}}}}
//! ```
//!
//! An entry applies to every connection with the same `api` address, and takes precedence over model details from other
//! sources. Other fields of the format are allowed and ignored.

use serde_json::{json, Map, Value};
use url::Url;

use crate::modelmetadata::effort_levels;
use crate::session::{self, ProviderKind};

/// A service address in a form that can be compared: host, port and path, without a trailing `/v1`.
pub fn address(api: &str) -> Option<String> {
    let url = Url::parse(api.trim()).ok()?;
    let path = url.path().trim_end_matches('/');
    let path = path.strip_suffix("/v1").unwrap_or(path);
    Some(format!("{}:{}{path}", url.host_str()?, url.port_or_known_default()?))
}

/// The `providers` entry for the provider of a session's config.
fn provider_entry(config: &Map<String, Value>) -> Option<Value> {
    let here = address(config.get("api_base")?.as_str()?)?;
    let settings = session::load_settings();
    let all = settings.get("providers")?.as_object()?;
    all.values()
        .find(|entry| entry["api"].as_str().and_then(address).as_ref() == Some(&here))
        .cloned()
}

/// The `providers` entry for `model` at that provider.
pub fn model_entry(config: &Map<String, Value>, model: &str) -> Option<Value> {
    provider_entry(config)?.get("models")?.get(model).cloned()
}

fn tokens(value: &Value) -> Option<i64> {
    value.as_i64().filter(|n| (1..=100_000_000).contains(n))
}

/// The limits in the entry for `model`, named as in a session's config. None when the provider has no entry, empty when
/// the entry has no limits.
pub fn limits(config: &Map<String, Value>, model: &str) -> Option<Map<String, Value>> {
    let limit = &provider_entry(config)?["models"][model]["limit"];
    let known = [("context_window", "context"), ("max_output_tokens", "output")];
    Some(
        known
            .into_iter()
            .filter_map(|(ours, theirs)| Some((ours.to_string(), json!(tokens(&limit[theirs])?))))
            .collect(),
    )
}

/// The reasoning efforts in the entry for `model`: `Some([])` when they cannot be set, None when it has none.
pub fn efforts(config: &Map<String, Value>, model: &str) -> Option<Vec<String>> {
    let entry = model_entry(config, model)?;
    if entry["reasoning"] == json!(false) {
        return Some(Vec::new());
    }
    let levels = effort_levels(entry.get("reasoning_options")?)?;
    Some(levels.split_whitespace().map(str::to_string).collect())
}

/// The settings for a connection to the provider `name`, using `model` or else its first model.
pub fn connection(name: &str, model: Option<&str>) -> Option<Result<Map<String, Value>, String>> {
    let entry = session::load_settings().get("providers")?.get(name)?.clone();
    // `npm` names the client package, which tells the API. Most services use Chat Completions.
    let kind = match entry["npm"].as_str() {
        None | Some("@ai-sdk/openai-compatible" | "@openrouter/ai-sdk-provider") => ProviderKind::Chat,
        Some("@ai-sdk/openai") => ProviderKind::Responses,
        Some("@ai-sdk/anthropic") => ProviderKind::Anthropic,
        Some(other) => {
            return Some(Err(format!(
                "Drakon does not know the API of {other:?}. Give it with --provider and --api-base."
            )))
        }
    };
    let first = || entry["models"].as_object()?.keys().next().cloned();
    let mut config = Map::from_iter([
        ("provider".to_string(), json!(kind.as_str())),
        ("api_base".to_string(), entry["api"].clone()),
    ]);
    if let Some(env) = entry["env"][0].as_str() {
        config.insert("api_key_env".into(), json!(env));
    }
    if let Some(model) = model.map(str::to_string).or_else(first) {
        config.insert("model".into(), json!(model));
    }
    Some(Ok(config))
}

/// Check a `providers` value. A mistake would otherwise go unnoticed, as Drakon ignores entries it cannot read.
pub fn validate(value: &Value) -> Result<(), String> {
    if value.is_null() {
        return Ok(());
    }
    let all = value
        .as_object()
        .ok_or("providers must be a JSON object: {\"NAME\": {...}}.")?;
    for (name, entry) in all {
        if entry["api"].as_str().and_then(address).is_none() {
            return Err(format!(
                "providers.{name}.api must be the provider's address, such as \"https://host/v1\"."
            ));
        }
        let Some(models) = entry["models"].as_object() else {
            return Err(format!("providers.{name}.models must be an object of model IDs."));
        };
        for (id, model) in models {
            let wrong = |what: &str| Err(format!("providers.{name}.models[{id:?}]{what}"));
            if !model.is_object() {
                return wrong(" must be a JSON object.");
            }
            for key in ["context", "output"] {
                let limit = &model["limit"][key];
                if !limit.is_null() && tokens(limit).is_none() {
                    return wrong(&format!(".limit.{key} must be a whole number of tokens."));
                }
            }
            if model.get("cost").is_some_and(|cost| !crate::prices::is_cost(cost)) {
                return wrong(".cost needs `input` and `output`, in USD per million tokens.");
            }
            if model
                .get("reasoning_options")
                .is_some_and(|o| effort_levels(o).is_none())
            {
                return wrong(".reasoning_options must be a list such as [{\"type\": \"effort\", \"values\": [\"low\", \"high\"]}].");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::home::with_home_override;

    fn at(base: &str, model: &str) -> Map<String, Value> {
        let config = json!({"provider": "openai-chat", "api_base": base, "model": model, "reasoning_effort": "max",
            "model_defaults": {"context_window": 1_048_000, "max_output_tokens": 384_000}});
        config.as_object().unwrap().clone()
    }

    fn described() -> Value {
        json!({"lan": {"id": "lan", "name": "Lan", "npm": "@ai-sdk/openai-compatible", "env": ["LAN_KEY"],
            "api": "http://192.168.1.2:8787/v1", "doc": "https://example.com", "models": {
            "a/one": {"id": "a/one", "name": "One", "limit": {"context": 4_194_304, "output": 64_000},
                "cost": {"input": 0.05, "output": 0.25, "cache_read": 0.005},
                "reasoning_options": [{"type": "effort", "values": ["low", "high"]}]},
            "b/two": {"name": "Two", "reasoning": false, "cost": {"input": 0, "output": 0}}}}})
    }

    #[test]
    fn a_described_model_decides_its_limits_price_and_efforts() {
        let home = tempfile::tempdir().unwrap();
        with_home_override(home.path().to_path_buf(), || {
            session::save_setting("providers", described()).unwrap();
            // The same service, written without the `/v1`.
            for base in ["http://192.168.1.2:8787/v1/", "http://192.168.1.2:8787"] {
                let one = session::model_changes(&at(base, "b/two"), "a/one").unwrap();
                assert_eq!(one["context_window"], json!(4_194_304));
                assert_eq!(one["max_output_tokens"], json!(64_000));
                assert_eq!(one["price"]["cache_read"], json!(0.005));
                assert_eq!(one["reasoning_effort"], json!("high"), "the nearest level it takes");
            }
            // Back to a model without limits of its own: the connection's, not those of the model before.
            let mut session = at("http://192.168.1.2:8787/v1", "a/one");
            session.insert("max_output_tokens".into(), json!(64_000));
            let two = session::model_changes(&session, "b/two").unwrap();
            assert_eq!(two["context_window"], json!(1_048_000));
            assert_eq!(two["max_output_tokens"], json!(384_000));
            assert_eq!(two["price"], Value::Null, "free: there is nothing to show");
            assert_eq!(
                session::model_efforts_for(&session, Some("b/two")).unwrap(),
                Vec::<String>::new()
            );
            // `model_options` still takes precedence.
            session.insert("model_options".into(), json!({"a/one": {"max_output_tokens": 1_000}}));
            let one = session::model_changes(&session, "a/one").unwrap();
            assert_eq!(one["max_output_tokens"], json!(1_000));
            assert_eq!(one["context_window"], json!(4_194_304));
            // Another port is another service.
            let other = session::model_changes(&at("http://192.168.1.2:9999/v1", "x"), "a/one").unwrap();
            assert_eq!(other["price"], Value::Null);
            assert!(!other.contains_key("max_output_tokens"));
        });
    }

    #[test]
    fn a_connection_can_be_made_from_the_description() {
        let home = tempfile::tempdir().unwrap();
        with_home_override(home.path().to_path_buf(), || {
            let mut all = described();
            session::save_setting("providers", all.clone()).unwrap();
            let made = Value::Object(connection("lan", None).unwrap().unwrap());
            assert_eq!(
                made,
                json!({"provider": "openai-chat", "api_base": "http://192.168.1.2:8787/v1", "api_key_env": "LAN_KEY",
                       "model": "a/one"})
            );
            assert!(connection("other", None).is_none());
            all["lan"]["npm"] = json!("@ai-sdk/amazon-bedrock");
            session::save_setting("providers", all).unwrap();
            assert!(connection("lan", None).unwrap().is_err());
        });
    }

    #[test]
    fn a_mistake_in_a_description_is_named() {
        assert_eq!(validate(&described()), Ok(()));
        assert_eq!(validate(&Value::Null), Ok(()));
        let broken = |path: &str, value: Value| {
            let mut all = described();
            *all.pointer_mut(path).unwrap() = value;
            validate(&all).unwrap_err()
        };
        assert!(broken("/lan/api", json!("192.168.1.2")).contains("providers.lan.api"));
        assert!(broken("/lan/models", json!([])).contains("providers.lan.models"));
        let one = "/lan/models/a~1one";
        assert!(broken(&format!("{one}/limit/context"), json!("1M")).contains(".limit.context"));
        assert!(broken(&format!("{one}/cost/input"), json!("0.05")).contains(".cost"));
        assert!(broken(&format!("{one}/reasoning_options"), json!("high")).contains(".reasoning_options"));
        assert!(validate(&json!([])).is_err());
    }
}
