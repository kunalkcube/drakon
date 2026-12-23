//! Connections: what a config means, which service it is, and the operations against a real settings file.

use super::*;
use crate::home::with_home_override;
use crate::session::DEFAULT_MODEL;
use serde_json::json;

fn config(value: Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

fn home() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

#[test]
fn identity_names_the_service_a_config_reaches() {
    let own = config(json!({"provider": "openai-responses"}));
    assert_eq!(
        identity(&own),
        json!([
            "openai-responses",
            "https://api.openai.com/v1",
            "OPENAI_API_KEY",
            "auto",
            null
        ])
    );
    // An address of another service makes "auto" mean "api key".
    let gateway = config(json!({"provider": "openai-responses", "api_base": "http://127.0.0.1:4000/v1/"}));
    assert_eq!(
        identity(&gateway)[1],
        "http://127.0.0.1:4000/v1",
        "trailing slash dropped"
    );
    assert_eq!(identity(&gateway)[3], "api_key");
    // Two configs of the same service have one identity, whatever model they name.
    let mut other = gateway.clone();
    other.insert("model".into(), Value::from("something-else"));
    assert_eq!(identity(&gateway), identity(&other));
}

#[test]
fn labels_name_the_preset_or_the_connection() {
    assert_eq!(
        label(&config(json!({"gateway": {"api_base": "http://x/v1"}}))),
        "Gateway"
    );
    let openrouter = config(
        json!({"provider": "openai-chat", "api_base": "https://openrouter.ai/api/v1",
                                   "api_key_env": "OPENROUTER_API_KEY"}),
    );
    assert_eq!(label(&openrouter), "OpenRouter");
    let own = config(json!({"provider": "openai-responses"}));
    assert_eq!(label(&own), "OpenAI");
    assert_eq!(
        label(&config(
            json!({"provider": "openai-chat", "api_base": "http://localhost:1234/v1"})
        )),
        "Current connection"
    );
}

#[test]
fn materializing_adds_the_active_connection_once() {
    let settings = config(json!({"provider": "openai-responses", "model": "gpt-6.1-sol"}));
    let data = materialize(&settings).unwrap();
    assert_eq!(data["active_connection"], "current");
    assert_eq!(data["connections"]["current"]["name"], "OpenAI");
    assert_eq!(data["connections"]["current"]["config"]["model"], "gpt-6.1-sol");
    // Again: the same profile, no second one.
    let again = materialize(&data).unwrap();
    assert_eq!(again["connections"].as_object().unwrap().len(), 1);
    // A "current" already taken gets a random id.
    let mut taken = settings.clone();
    taken.insert("connections".into(), json!({"current": {"name": "x", "config": {}}}));
    let data = materialize(&taken).unwrap();
    let active = data["active_connection"].as_str().unwrap();
    assert_ne!(active, "current");
    assert_eq!(active.len(), 12);
    // Malformed profiles are refused.
    let mut broken = settings.clone();
    broken.insert("connections".into(), json!({"c1": {"name": 1, "config": {}}}));
    assert_eq!(
        materialize(&broken).unwrap_err().message,
        "Each saved connection needs an ID, a name and a configuration object."
    );
    // More than 100 is refused.
    let many: Map<String, Value> = (0..101)
        .map(|i| (format!("c{i}"), json!({"name": "x", "config": {}})))
        .collect();
    let mut over = settings.clone();
    over.insert("connections".into(), Value::Object(many));
    assert_eq!(materialize(&over).unwrap_err().message, "Invalid connection profiles.");
}

#[test]
fn activating_moves_a_profile_into_the_flat_settings() {
    let settings = config(json!({"provider": "openai-responses", "model": "gpt-6.1-sol"}));
    let mut data = materialize(&settings).unwrap();
    data["connections"]["other"] = json!({"name": "Other", "config": {"provider": "anthropic",
                                                                      "model": "claude-opus-5-5"}});
    activate(&mut data, "other").unwrap();
    assert_eq!(data["active_connection"], "other");
    assert_eq!(data["provider"], "anthropic");
    assert_eq!(data["model"], "claude-opus-5-5");
    // The outgoing profile kept its settings.
    assert_eq!(data["connections"]["current"]["config"]["model"], "gpt-6.1-sol");
    let err = activate(&mut data, "nope").unwrap_err();
    assert_eq!(err.message, "Connection not found.");
}

#[test]
fn switching_provider_keeps_the_previous_connection() {
    let settings = config(
        json!({"provider": "openai-responses", "model": "gpt-6.1-sol", "api_base": "https://api.openai.com/v1"}),
    );
    let extra = config(json!({"model": "claude-opus-5-5"}));
    let (data, dropped) = switch_provider(&settings, "anthropic", &extra).unwrap();
    let active = data["active_connection"].as_str().unwrap();
    assert_eq!(data["connections"][active]["config"]["provider"], "anthropic");
    assert_eq!(data["connections"][active]["config"]["model"], "claude-opus-5-5");
    assert!(
        data["connections"].as_object().unwrap().len() >= 2,
        "the old one is kept"
    );
    // The old address does not follow the new provider.
    assert!(dropped.contains(&"api_base".to_string()));
    // Switching to a config that already exists activates that profile instead of adding one.
    let (again, _) = switch_provider(&data, "anthropic", &extra).unwrap();
    assert_eq!(again["active_connection"], data["active_connection"]);
    assert_eq!(
        again["connections"].as_object().unwrap().len(),
        data["connections"].as_object().unwrap().len()
    );
}

#[test]
fn credential_says_where_a_key_comes_from() {
    let dir = home();
    with_home_override(dir.path(), || {
        let none = credential(&config(json!({"provider": "openai-chat", "auth": "none"})));
        assert_eq!(none["source"], "none");
        assert_eq!(none["ready"], true);
        let missing = credential(&config(json!({"provider": "anthropic"})));
        assert_eq!(missing["source"], "");
        assert_eq!(missing["variable"], "ANTHROPIC_API_KEY");
        assert_eq!(missing["ready"], false);
        {
            let mut guard = crate::test_env::EnvGuard::new();
            guard.set("DRAKON_TEST_KEY_FOR_CREDENTIAL", "sk");
            let env = credential(&config(
                json!({"provider": "openai-chat", "api_base": "http://localhost:1/v1",
                                                "api_key_env": "DRAKON_TEST_KEY_FOR_CREDENTIAL"}),
            ));
            assert_eq!(env["source"], "environment");
            assert_eq!(env["ready"], true);
        }
        // A gateway's key variable is the gateway's.
        let gateway = credential(&config(
            json!({"gateway": {"api_base": "http://x/v1", "api_key_env": "GW_KEY"}}),
        ));
        assert_eq!(gateway["variable"], "GW_KEY");
        // The sign-in, when auth.json has one.
        std::fs::write(
            dir.path().join("auth.json"),
            json!({"active": "s", "accounts": {"s": {"refresh_token": "r", "plan_usage": true}}}).to_string(),
        )
        .unwrap();
        let signed = credential(&config(json!({"provider": "openai-responses"})));
        assert_eq!(signed["source"], "sign-in");
        // A gateway never gets the plan sign-in.
        assert!(!plan_signs(&config(
            json!({"provider": "openai-responses", "api_base": "http://x/v1"})
        )));
        assert!(plan_signs(&config(json!({"provider": "openai-responses"}))));
        assert!(plan_signs(&config(
            json!({"provider": "openai-responses", "auth": "chatgpt"})
        )));
        assert!(!plan_signs(&config(
            json!({"provider": "anthropic", "auth": "chatgpt"})
        )));
    });
}

#[test]
fn whitespace_only_api_keys_are_not_reported_ready() {
    let dir = home();
    with_home_override(dir.path(), || {
        let mut guard = crate::test_env::EnvGuard::new();
        guard.set("DRAKON_TEST_WS_KEY", "   \t\n ");
        let cfg = config(json!({
            "provider": "openai-chat",
            "api_base": "https://api.example.com/v1",
            "api_key_env": "DRAKON_TEST_WS_KEY"
        }));
        let info = credential(&cfg);
        assert_eq!(info["ready"], false);
        assert_eq!(info["source"], "");
        assert_eq!(info["saved"], false);

        guard.remove("DRAKON_TEST_WS_KEY");
        std::fs::write(
            dir.path().join("auth.json"),
            json!({"api_keys": {"DRAKON_TEST_WS_KEY": "   "}}).to_string(),
        )
        .unwrap();
        let saved_info = credential(&cfg);
        assert_eq!(saved_info["ready"], false);
        assert_eq!(saved_info["source"], "");
        assert_eq!(saved_info["saved"], false);
    });
}

#[test]
fn a_connection_is_validated_before_it_is_saved() {
    let good = config(json!({"provider": "openai-chat", "api_base": "https://api.example.com/v1/", "model": "m"}));
    let cleaned = validate(&Value::Object(good)).unwrap();
    assert_eq!(
        cleaned["api_base"], "https://api.example.com/v1",
        "trailing slash dropped"
    );
    assert_eq!(cleaned["provider"], "openai-chat");
    // Nulls are dropped, the provider defaults.
    let cleaned = validate(&json!({"model": "m", "api_base": null})).unwrap();
    assert_eq!(cleaned["provider"], "openai-responses");
    assert!(!cleaned.contains_key("api_base"));
    let cases = [
        (json!("not an object"), "Unknown connection setting."),
        (json!({"surprise": 1}), "Unknown connection setting."),
        (
            json!({"api_base": "http://remote.example.com/v1"}),
            "Invalid endpoint URL.",
        ),
        (
            json!({"api_base": "https://user:pw@example.com/v1"}),
            "Invalid endpoint URL.",
        ),
        (
            json!({"api_base": "https://x.example.com/v1/{region}"}),
            "Fill in the region, resource or project in the service's address.",
        ),
        (
            json!({"api_base": "https://{resource}.openai.azure.com/openai/v1"}),
            "Fill in the region, resource or project in the service's address.",
        ),
        (
            json!({"provider": "anthropic", "auth": "none"}),
            "Anthropic Messages currently requires an API key; use an API-key connection.",
        ),
        (
            json!({"provider": "openai-responses", "auth": "google"}),
            "The Google Cloud sign-in is for Vertex AI's Chat Completions or Claude.",
        ),
        (
            json!({"provider": "openai-responses", "auth": "chatgpt", "api_base": "https://x.example.com/v1"}),
            "ChatGPT sign-in requires the official OpenAI Responses endpoint.",
        ),
        (
            json!({"provider": "claude-agent", "auth": "api_key"}),
            "A Claude plan is signed in to with `claude auth login`; it takes no other sign-in.",
        ),
        (
            json!({"provider": "claude-agent", "auth": "none", "api_base": "https://x.example.com/v1"}),
            "A Claude plan is reached through the claude program; it takes no address, key or extra request fields.",
        ),
        (json!({"unknown-advanced": "x"}), "Unknown connection setting."),
        (json!({"context_window": 0}), "Invalid context_window token limit."),
    ];
    for (value, expected) in cases {
        assert_eq!(validate(&value).unwrap_err().message, expected, "{value}");
    }
    // A too-large config.
    let big: Map<String, Value> = [("request_extra".to_string(), json!({"x": "y".repeat(100_001)}))]
        .into_iter()
        .collect();
    assert_eq!(
        validate(&Value::Object(big)).unwrap_err().message,
        "Connection is too large."
    );
    // Vertex Claude needs the project/location address.
    let vertex = json!({"provider": "anthropic", "auth": "google", "api_base": "https://aiplatform.googleapis.com/v1"});
    assert!(validate(&vertex)
        .unwrap_err()
        .message
        .starts_with("Claude on Vertex AI is reached at"));
    let vertex_ok = json!({"provider": "anthropic", "auth": "google",
                           "api_base": "https://aiplatform.googleapis.com/v1/projects/p/locations/global"});
    assert!(validate(&vertex_ok).is_ok());
}

#[test]
fn google_auth_requires_https_googleapis_and_rejects_plain_http() {
    let dir = home();
    with_home_override(dir.path(), || {
        // Valid Vertex AI endpoints for both Chat and Anthropic succeed.
        assert!(validate(&json!({
            "provider": "openai-chat",
            "auth": "google",
            "api_base": "https://aiplatform.googleapis.com/v1/projects/p/locations/global/endpoints/openapi"
        }))
        .is_ok());
        assert!(validate(&json!({
            "provider": "openai-chat",
            "auth": "google",
            "api_base": "https://googleapis.com/v1"
        }))
        .is_ok());
        assert!(validate(&json!({
            "provider": "anthropic",
            "auth": "google",
            "api_base": "https://us-central1-aiplatform.googleapis.com/v1/projects/p/locations/us-central1"
        }))
        .is_ok());

        // Non-googleapis hosts, lookalike suffixes, loopback HTTP, and missing api_base are rejected.
        for bad in [
            json!({"provider": "openai-chat", "auth": "google"}),
            json!({"provider": "openai-chat", "auth": "google", "api_base": "https://attacker.example.com/v1"}),
            json!({"provider": "openai-chat", "auth": "google", "api_base": "https://evilgoogleapis.com/v1"}),
            json!({"provider": "openai-chat", "auth": "google", "api_base": "https://googleapis.com.evil.com/v1"}),
            json!({"provider": "openai-chat", "auth": "google", "api_base": "http://127.0.0.1:8080/v1"}),
            json!({"provider": "openai-chat", "auth": "google", "api_base": "http://aiplatform.googleapis.com/v1"}),
            json!({"provider": "anthropic", "auth": "google",
                   "api_base": "https://attacker.example.com/v1/projects/p/locations/global"}),
            json!({"provider": "anthropic", "auth": "google",
                   "api_base": "http://127.0.0.1:8080/v1/projects/p/locations/global"}),
            json!({"provider": "anthropic", "auth": "google",
                   "api_base": "https://googleapis.com.attacker.com/v1/projects/p/locations/global"}),
        ] {
            assert!(validate(&bad).is_err(), "expected rejection for {bad}");
        }

        // plain_http is always rejected for auth == "google" (both private HTTP and HTTPS).
        for cfg in [
            json!({"provider": "openai-chat", "auth": "google", "api_base": "http://192.168.1.20:8080/v1"}),
            json!({"provider": "anthropic", "auth": "google",
                   "api_base": "http://192.168.1.20:8080/v1/projects/p/locations/global"}),
            json!({"provider": "openai-chat", "auth": "google",
                   "api_base": "https://aiplatform.googleapis.com/v1/projects/p/locations/global/endpoints/openapi"}),
        ] {
            let err = mutate(&Mutation {
                operation: "save".into(),
                name: Some("Vertex".into()),
                config: Some(cfg.clone()),
                plain_http: true,
                ..Default::default()
            })
            .unwrap_err();
            assert!(
                err.message.contains("googleapis.com") || err.message.contains("Invalid endpoint"),
                "unexpected error for {cfg}: {err}"
            );
        }
    });
}

#[test]
fn advanced_settings_are_checked() {
    assert!(validate_advanced(&config(json!({"compaction": {"enabled": true}}))).is_ok());
    assert!(validate_advanced(&config(json!({"gateway": {"api_base": "http://127.0.0.1:4000/v1"}}))).is_ok());
    assert!(
        validate_advanced(&config(json!({"gateway": {"api_base": "http://127.0.0.1:4000/v1",
                                                          "api_key_env": "not a name"}})))
        .is_err()
    );
    assert!(
        validate_advanced(&config(json!({"gateway": {"api_base": "http://127.0.0.1:4000/v1",
                                                          "surprise": 1}})))
        .is_err()
    );
    assert!(validate_advanced(&config(json!({"bash_timeout_s": 0}))).is_err());
    assert!(validate_advanced(&config(json!({"bash_timeout_s": 30}))).is_ok());
    assert!(validate_advanced(&config(json!({"request_max_retries": 101}))).is_err());
    assert!(validate_advanced(&config(json!({"stream_idle_timeout_ms": 1}))).is_ok());
    assert!(validate_advanced(&config(json!({"unbounded_connection_retries": "yes"}))).is_err());
    assert!(validate_advanced(&config(json!({"service_tier": "with space"}))).is_err());
    assert!(validate_advanced(&config(json!({"service_tier": "flex"}))).is_ok());
    assert!(validate_advanced(&config(json!({"provider": "nope"}))).is_err());
    assert!(validate_advanced(&config(json!({"auth": "magic"}))).is_err());
    assert!(
        validate_advanced(&config(json!({"request_extra": null}))).is_ok(),
        "null is skipped"
    );
    // Model options recurse into the same checks.
    assert!(validate_advanced(&config(json!({"model_options": {"m": {"context_window": 10}}}))).is_ok());
    assert!(validate_advanced(&config(json!({"model_options": {"m": {"nope": 10}}}))).is_err());
}

#[test]
fn the_compaction_setting_is_checked() {
    assert!(validate_compaction(None).is_ok());
    assert!(validate_compaction(Some(&Value::Null)).is_ok());
    assert_eq!(
        validate_compaction(Some(&json!("x"))).unwrap_err(),
        "compaction must be a JSON object"
    );
    assert_eq!(
        validate_compaction(Some(&json!({"surprise": 1}))).unwrap_err(),
        "unknown compaction setting"
    );
    assert_eq!(
        validate_compaction(Some(&json!({"threshold_tokens": 0}))).unwrap_err(),
        "compaction.threshold_tokens must be a positive safe integer"
    );
    assert_eq!(
        validate_compaction(Some(&json!({"reserve_tokens": -1}))).unwrap_err(),
        "compaction.reserve_tokens must be a non-negative safe integer"
    );
    assert_eq!(
        validate_compaction(Some(&json!({"model_overrides": {"no-slash": {}}}))).unwrap_err(),
        "compaction.model_overrides uses provider/model keys and object values"
    );
    assert_eq!(
        validate_compaction(Some(&json!({"model_overrides": {"p/m": {"enabled": true}}}))).unwrap_err(),
        "model compaction overrides only accept token budgets"
    );
    assert!(
        validate_compaction(Some(&json!({"enabled": false, "threshold_tokens": null,
                                             "model_overrides": {"p/m": {"reserve_tokens": 5}}})))
        .is_ok()
    );
}

#[test]
fn a_connection_s_model_list_is_cleaned() {
    let clean = clean_models(&json!(["a", " a ", "", "b", "a"])).unwrap();
    assert_eq!(clean, vec!["a", "b"]);
    assert_eq!(
        clean_models(&json!("a")).unwrap_err().message,
        "models is a list of model IDs."
    );
    assert_eq!(
        clean_models(&json!([1])).unwrap_err().message,
        "models is a list of model IDs."
    );
    assert_eq!(
        clean_models(&json!(["a".repeat(1001)])).unwrap_err().message,
        "Each model ID is 1-1000 characters (got 1001)."
    );
    assert_eq!(
        clean_models(&json!(["a\nb"])).unwrap_err().message,
        "Each model ID must be a single line without control characters."
    );
    let many: Vec<String> = (0..1001).map(|i| format!("m{i}")).collect();
    assert_eq!(
        clean_models(&json!(many)).unwrap_err().message,
        "models is a list of up to 1000 model IDs (got 1001)."
    );
    let long: Vec<String> = (0..300).map(|i| format!("{i}-{}", "x".repeat(400))).collect();
    assert!(clean_models(&json!(long))
        .unwrap_err()
        .message
        .starts_with("models is a list whose JSON is up to"));
    assert_eq!(clean_models(&json!([])).unwrap(), Vec::<String>::new());
}

#[test]
fn saved_models_only_apply_to_the_same_service() {
    let dir = home();
    with_home_override(dir.path(), || {
        let settings = json!({
            "active_connection": "c1",
            "connections": {"c1": {"name": "x", "config": {"provider": "openai-chat", "api_base": "https://a.example.com/v1"},
                                    "models": ["m1", "m2"]}}
        });
        crate::home::atomic_write_json(&crate::session::settings_path(), &settings).unwrap();
        let same =
            config(json!({"connection_id": "c1", "provider": "openai-chat", "api_base": "https://a.example.com/v1"}));
        assert_eq!(saved_models(&same), Some(vec!["m1".to_string(), "m2".to_string()]));
        // An edited endpoint: discovery again.
        let edited =
            config(json!({"connection_id": "c1", "provider": "openai-chat", "api_base": "https://b.example.com/v1"}));
        assert_eq!(saved_models(&edited), None);
        // A gateway that changed.
        let mut with_gateway = same.clone();
        with_gateway.insert("gateway".into(), json!({"api_base": "http://x/v1"}));
        assert_eq!(saved_models(&with_gateway), None);
        // No connection at all.
        assert_eq!(saved_models(&config(json!({}))), None);
    });
}

#[test]
fn a_mutation_saves_activates_and_deletes_connections() {
    let dir = home();
    with_home_override(dir.path(), || {
        crate::home::atomic_write_json(
            &crate::session::settings_path(),
            &json!({"provider": "openai-responses"}),
        )
        .unwrap();
        // Save a connection, made the default.
        let outcome = mutate(&Mutation {
            operation: "save".into(),
            name: Some("My service".into()),
            config: Some(json!({"provider": "openai-chat", "api_base": "https://api.example.com/v1", "model": "m"})),
            default: Some(true),
            ..Default::default()
        })
        .unwrap();
        assert!(outcome.ok);
        assert!(outcome.check_required, "a new service needs its credential checked");
        let saved = crate::session::read_settings().unwrap();
        let id = saved["active_connection"].as_str().unwrap().to_string();
        assert_eq!(
            saved["provider"], "openai-chat",
            "the active connection is in the flat settings"
        );
        // A custom connection gets its own key variable, named after its id.
        assert_eq!(
            saved["api_key_env"],
            format!("DRAKON_CONNECTION_{}_API_KEY", id.to_uppercase())
        );
        // A second connection, not active.
        let second = mutate(&Mutation {
            operation: "save".into(),
            name: Some("Second".into()),
            config: Some(json!({"provider": "anthropic", "model": "claude-opus-5-5"})),
            ..Default::default()
        })
        .unwrap()
        .id
        .unwrap();
        // Activate it with a model pick.
        mutate(&Mutation {
            operation: "activate".into(),
            id: Some(second.clone()),
            model: Some(json!("claude-opus-5")),
            ..Default::default()
        })
        .unwrap();
        let active = crate::session::read_settings().unwrap();
        assert_eq!(active["active_connection"], second);
        assert_eq!(active["model"], "claude-opus-5");
        // Its model list is saved and then removed when empty.
        mutate(&Mutation {
            operation: "models".into(),
            id: Some(second.clone()),
            models: Some(json!(["a", "b"])),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            crate::session::read_settings().unwrap()["connections"][&second]["models"],
            json!(["a", "b"])
        );
        mutate(&Mutation {
            operation: "models".into(),
            id: Some(second.clone()),
            models: Some(json!([])),
            ..Default::default()
        })
        .unwrap();
        assert!(crate::session::read_settings().unwrap()["connections"][&second]
            .get("models")
            .is_none());
        // Deleting the active one is refused; deleting the other one needs a confirmation.
        let err = mutate(&Mutation {
            operation: "delete".into(),
            id: Some(second.clone()),
            confirm: Some(true),
            ..Default::default()
        })
        .unwrap_err();
        assert_eq!(
            err.message,
            "Choose another default connection before deleting this one."
        );
        let err = mutate(&Mutation {
            operation: "delete".into(),
            id: Some(id.clone()),
            ..Default::default()
        })
        .unwrap_err();
        assert_eq!(err.message, "Confirm connection removal.");
        mutate(&Mutation {
            operation: "delete".into(),
            id: Some(id.clone()),
            confirm: Some(true),
            ..Default::default()
        })
        .unwrap();
        assert!(crate::session::read_settings().unwrap()["connections"]
            .get(&id)
            .is_none());
    });
}

#[test]
fn a_mutation_refuses_bad_requests() {
    let dir = home();
    with_home_override(dir.path(), || {
        crate::home::atomic_write_json(&crate::session::settings_path(), &json!({})).unwrap();
        let cases: Vec<(Mutation, &str)> = vec![
            (
                Mutation {
                    operation: "explode".into(),
                    ..Default::default()
                },
                "Unknown connection operation.",
            ),
            (
                Mutation {
                    operation: "save".into(),
                    id: Some("bad id!".into()),
                    ..Default::default()
                },
                "Invalid connection ID.",
            ),
            (
                Mutation {
                    operation: "save".into(),
                    name: Some("  ".into()),
                    config: Some(json!({"provider": "openai-chat", "model": "m"})),
                    ..Default::default()
                },
                "Name the connection (1–80 characters).",
            ),
            // The model list is checked before the connection is: the Python order.
            (
                Mutation {
                    operation: "models".into(),
                    ..Default::default()
                },
                "models is a list of model IDs.",
            ),
            (
                Mutation {
                    operation: "models".into(),
                    models: Some(json!([])),
                    ..Default::default()
                },
                "Choose a connection.",
            ),
            (
                Mutation {
                    operation: "activate".into(),
                    ..Default::default()
                },
                "Choose a connection.",
            ),
            (
                Mutation {
                    operation: "activate".into(),
                    id: Some("missing".into()),
                    ..Default::default()
                },
                "Connection not found.",
            ),
        ];
        for (request, expected) in cases {
            assert_eq!(mutate(&request).unwrap_err().message, expected);
        }
        // Saving the active connection without a model is refused.
        let err = mutate(&Mutation {
            operation: "save".into(),
            id: Some("current".into()),
            name: Some("x".into()),
            config: Some(json!({"provider": "openai-chat"})),
            ..Default::default()
        })
        .unwrap_err();
        assert_eq!(
            err.message,
            "Choose a default model before using this connection for new conversations."
        );
        // A key and its removal together are refused.
        let err = mutate(&Mutation {
            operation: "save".into(),
            name: Some("x".into()),
            config: Some(json!({"provider": "openai-chat", "model": "m"})),
            key: Some("sk".into()),
            remove_key: true,
            ..Default::default()
        })
        .unwrap_err();
        assert_eq!(err.message, "Choose either replacing or removing the key.");
        // 100 saved connections is the cap.
        let mut full = Map::new();
        for i in 0..100 {
            full.insert(
                format!("c{i}"),
                json!({"name": "x", "config": {"provider": "openai-chat", "model": "m"}}),
            );
        }
        let mut data = json!({"active_connection": "c0", "connections": full});
        data["provider"] = json!("openai-chat");
        data["model"] = json!("m");
        crate::home::atomic_write_json(&crate::session::settings_path(), &data).unwrap();
        let err = mutate(&Mutation {
            operation: "save".into(),
            name: Some("one more".into()),
            config: Some(json!({"provider": "openai-chat", "model": "m"})),
            ..Default::default()
        })
        .unwrap_err();
        assert_eq!(err.message, "At most 100 connections may be saved.");
    });
}

#[test]
fn a_saved_key_goes_to_auth_json_under_its_variable() {
    let dir = home();
    with_home_override(dir.path(), || {
        crate::home::atomic_write_json(&crate::session::settings_path(), &json!({})).unwrap();
        mutate(&Mutation {
            operation: "save".into(),
            name: Some("Keyed".into()),
            config: Some(
                json!({"provider": "openai-chat", "api_base": "https://k.example.com/v1", "model": "m",
                                "api_key_env": "KEYED_SERVICE_KEY"}),
            ),
            key: Some("  sk-123  ".into()),
            ..Default::default()
        })
        .unwrap();
        let keys = Store::default().api_keys();
        assert_eq!(
            keys.get("KEYED_SERVICE_KEY").map(String::as_str),
            Some("sk-123"),
            "trimmed"
        );
        // Removing it takes it out again.
        let id = crate::session::read_settings().unwrap()["active_connection"]
            .as_str()
            .unwrap()
            .to_string();
        mutate(&Mutation {
            operation: "save".into(),
            id: Some(id),
            name: Some("Keyed".into()),
            config: Some(
                json!({"provider": "openai-chat", "api_base": "https://k.example.com/v1",
                                               "model": "m", "api_key_env": "KEYED_SERVICE_KEY"}),
            ),
            remove_key: true,
            ..Default::default()
        })
        .unwrap();
        assert!(Store::default().api_keys().is_empty());
    });
}

#[test]
fn the_overview_lists_items_and_presets() {
    let dir = home();
    with_home_override(dir.path(), || {
        crate::home::atomic_write_json(
            &crate::session::settings_path(),
            &json!({"provider": "openai-responses", "model": "gpt-6.1-sol"}),
        )
        .unwrap();
        let page = overview().unwrap();
        assert_eq!(page["active"], "current");
        assert_eq!(page["items"].as_array().unwrap().len(), 1);
        assert_eq!(page["items"][0]["name"], "OpenAI");
        assert_eq!(page["items"][0]["default_model"], DEFAULT_MODEL);
        let presets = page["presets"].as_array().unwrap();
        assert_eq!(presets[0]["id"], "custom");
        assert_eq!(presets[4]["id"], "lmstudio");
        assert_eq!(presets[5]["id"], "openai");
        // The Azure presets are marked as deployments; Vertex carries the sign-in problem.
        let azure = presets.iter().find(|p| p["id"] == "azure").unwrap();
        assert_eq!(azure["deployment"], true);
        let vertex = presets.iter().find(|p| p["id"] == "vertex").unwrap();
        assert!(vertex.get("signin").and_then(Value::as_str).is_some());
        // Materializing for the overview changed nothing on disk.
        assert!(crate::session::read_settings().unwrap().get("connections").is_none());
    });
}

#[test]
fn a_picker_config_is_a_new_session_s_without_the_active_gateway() {
    let dir = home();
    let cwd = tempfile::tempdir().unwrap();
    with_home_override(dir.path(), || {
        crate::home::atomic_write_json(
            &crate::session::settings_path(),
            &json!({
                "active_connection": "c1",
                "gateway": {"api_base": "http://127.0.0.1:4000/v1"},
                "model": "gw-model",
                "connections": {
                    "c1": {"name": "one", "config": {"provider": "openai-responses", "model": "a"}},
                    "c2": {"name": "two", "config": {"provider": "openai-chat", "api_base": "https://x.example.com/v1",
                                                     "model": "b"}}
                }
            }),
        )
        .unwrap();
        let cfg = picker_config(Some("c2"), cwd.path()).unwrap();
        assert_eq!(cfg["provider"], "openai-chat");
        assert_eq!(cfg["api_base"], "https://x.example.com/v1");
        assert_eq!(cfg["model"], "b");
        assert_eq!(cfg["connection_id"], "c2");
        assert_eq!(cfg["gateway"], Value::Null);
        assert_ne!(cfg["model"], "gw-model", "the active connection's model does not leak");
        assert_eq!(cfg["max_turns"], Value::Null, "an interactive session");
        assert_eq!(
            picker_config(Some("nope"), cwd.path()).unwrap_err().message,
            "Connection not found."
        );
        assert_eq!(
            picker_config(None, cwd.path()).unwrap_err().message,
            "Connection not found."
        );
        // A profile without a model runs the provider's default.
        crate::home::atomic_write_json(
            &crate::session::settings_path(),
            &json!({
                "connections": {"c3": {"name": "three", "config": {"provider": "openai-responses"}}}
            }),
        )
        .unwrap();
        let cfg = picker_config(Some("c3"), cwd.path()).unwrap();
        assert_eq!(cfg["model"], DEFAULT_MODEL);
    });
}

#[test]
fn a_config_describes_itself_for_the_terminal() {
    let dir = home();
    with_home_override(dir.path(), || {
        let text = describe(&config(
            json!({"provider": "openai-chat", "api_base": "https://a.example.com/v1",
                                           "api_key_env": "A_KEY"}),
        ));
        assert!(text.contains("https://a.example.com/v1"));
        assert!(text.contains("A_KEY"));
        assert!(describe(&config(json!({"provider": "openai-chat"}))).contains("(no address)"));
        assert_eq!(shown(Some(&Value::Null)), "None");
        assert_eq!(shown(None), "None");
        assert_eq!(shown(Some(&json!(true))), "True");
    });
}

#[test]
fn an_endpoint_that_is_not_one_is_refused_as_python_refuses_it() {
    // The Python's single try block turns every shape error into "Invalid endpoint URL.".
    for bad in [
        json!(""),
        json!("foo"),
        json!("http://remote.example.com/v1"),
        json!("https://user:pw@example.com/v1"),
        json!("ftp://example.com/v1"),
    ] {
        assert_eq!(endpoint(&bad).unwrap_err().message, "Invalid endpoint URL.", "{bad}");
    }
    assert_eq!(endpoint(&json!(5)).unwrap_err().message, "An endpoint must be a URL.");
    // A loopback address may be plain HTTP, and the trailing slash goes.
    assert_eq!(
        endpoint(&json!("http://127.0.0.1:4000/v1/")).unwrap(),
        "http://127.0.0.1:4000/v1"
    );
    assert_eq!(
        endpoint(&json!("https://api.example.com/v1")).unwrap(),
        "https://api.example.com/v1"
    );
}

#[test]
fn a_preset_carries_its_filled_address_and_places() {
    let mut env = crate::test_env::EnvGuard::new();
    env.remove("AWS_REGION");
    env.remove("AWS_DEFAULT_REGION");
    let dir = home();
    with_home_override(dir.path(), || {
        let bedrock = session::service("bedrock").unwrap();
        let preset = service_preset("bedrock", bedrock);
        assert_eq!(
            preset["config"]["api_base"],
            "https://bedrock-runtime.us-east-1.amazonaws.com/anthropic"
        );
        assert_eq!(
            preset["address"],
            "https://bedrock-runtime.{region}.amazonaws.com/anthropic"
        );
        assert_eq!(preset["places"]["region"]["what"], "a region name like us-east-1");
        assert!(preset.get("deployment").is_none());
        // Azure asks for its resource: the config keeps the template, and the preset is a deployment.
        let azure = service_preset("azure", session::service("azure").unwrap());
        assert_eq!(
            azure["config"]["api_base"],
            "https://{resource}.openai.azure.com/openai/v1"
        );
        assert_eq!(azure["deployment"], true);
        // A service without an address has no places.
        let openai = service_preset("openai", session::service("openai").unwrap());
        assert!(openai.get("places").is_none());
        assert_eq!(openai["config"]["auth"], "api_key");
    });
}

#[test]
fn endpoint_allows_ipv6_loopback_http() {
    assert_eq!(
        endpoint(&json!("http://[::1]:8080/v1/")).unwrap(),
        "http://[::1]:8080/v1"
    );
    assert_eq!(
        endpoint(&json!("http://127.0.0.1:8080/v1")).unwrap(),
        "http://127.0.0.1:8080/v1"
    );
    assert_eq!(
        endpoint(&json!("http://LOCALHOST:8080/v1")).unwrap(),
        "http://LOCALHOST:8080/v1"
    );
    assert!(endpoint(&json!("http://[2001:db8::1]:8080/v1")).is_err());
}

#[test]
fn save_sanitizes_env_id_and_skips_api_key_env_for_none_and_chatgpt() {
    let dir = home();
    with_home_override(dir.path(), || {
        // Seed a connection with a hyphenated ID so saving it updates in place and synthesizes api_key_env.
        let mut settings = Map::new();
        settings.insert(
            "connections".into(),
            json!({
                "my-conn": {
                    "name": "My Conn",
                    "config": {"provider": "openai-chat", "api_base": "https://api.example.com/v1"}
                }
            }),
        );
        crate::home::atomic_write_json(&crate::session::settings_path(), &Value::Object(settings)).unwrap();
        let req = Mutation {
            operation: "save".into(),
            id: Some("my-conn".into()),
            name: Some("My Conn".into()),
            config: Some(json!({"provider": "openai-chat", "api_base": "https://api.example.com/v1"})),
            ..Default::default()
        };
        let _out = mutate(&req).unwrap();
        let saved = crate::session::read_settings().unwrap();
        let env_name = saved["connections"]["my-conn"]["config"]["api_key_env"]
            .as_str()
            .unwrap();
        assert_eq!(env_name, "DRAKON_CONNECTION_MY_CONN_API_KEY");
        assert!(is_env_name(env_name));

        // auth = "none" skips synthesizing api_key_env
        let none_req = Mutation {
            operation: "save".into(),
            name: Some("Local".into()),
            config: Some(json!({"provider": "openai-chat", "api_base": "http://127.0.0.1:11434/v1", "auth": "none"})),
            ..Default::default()
        };
        let none_out = mutate(&none_req).unwrap();
        let none_id = none_out.id.unwrap();
        let saved = crate::session::read_settings().unwrap();
        assert!(saved["connections"][&none_id]["config"].get("api_key_env").is_none());

        // auth = "chatgpt" skips synthesizing api_key_env
        let chatgpt_req = Mutation {
            operation: "save".into(),
            name: Some("ChatGPT".into()),
            config: Some(json!({"provider": "openai-responses", "auth": "chatgpt"})),
            ..Default::default()
        };
        let chatgpt_out = mutate(&chatgpt_req).unwrap();
        let chatgpt_id = chatgpt_out.id.unwrap();
        let saved = crate::session::read_settings().unwrap();
        assert!(saved["connections"][&chatgpt_id]["config"].get("api_key_env").is_none());
    });
}

#[test]
fn switch_provider_enforces_100_connection_limit() {
    let mut connections = Map::new();
    for i in 0..100 {
        connections.insert(
            format!("c{i}"),
            json!({"name": format!("C{i}"), "config": {"provider": "openai-chat", "api_base": format!("https://e{i}.example.com/v1")}}),
        );
    }
    let mut settings = Map::new();
    settings.insert("connections".into(), Value::Object(connections));
    settings.insert("active_connection".into(), Value::from("c0"));
    let err = switch_provider(&settings, "anthropic", &Map::new()).unwrap_err();
    assert!(err.message.contains("At most 100"), "unexpected error: {err}");
}

#[test]
fn gateway_allows_null_anthropic_api_base_and_activate_rejects_non_string_model() {
    let dir = home();
    with_home_override(dir.path(), || {
        // Gateway with anthropic_api_base: null validates cleanly
        let gw_cfg = json!({
            "gateway": {
                "api_base": "https://gw.example.com/v1",
                "api_key_env": "GW_KEY",
                "anthropic_api_base": null
            }
        });
        assert!(validate(&gw_cfg).is_ok());

        // Save a connection, then activate with a non-string model
        let saved = mutate(&Mutation {
            operation: "save".into(),
            name: Some("GW".into()),
            config: Some(json!({"provider": "openai-responses", "model": "gpt-5"})),
            ..Default::default()
        })
        .unwrap();
        let cid = saved.id.unwrap();
        let err = mutate(&Mutation {
            operation: "activate".into(),
            id: Some(cid.clone()),
            model: Some(json!(12345)),
            ..Default::default()
        })
        .unwrap_err();
        assert!(err.message.contains("Choose a model"), "unexpected error: {err}");

        // remove_key=true triggers check_required
        let req = Mutation {
            operation: "save".into(),
            id: Some(cid),
            name: Some("GW".into()),
            config: Some(json!({"provider": "openai-responses", "model": "gpt-5"})),
            remove_key: true,
            ..Default::default()
        };
        let out = mutate(&req).unwrap();
        assert!(out.check_required, "remove_key must trigger check_required");
    });
}

#[test]
fn plain_http_needs_a_private_address_and_the_persons_own_yes() {
    let dir = home();
    with_home_override(dir.path(), || {
        let save = |address: &str, plain_http: bool| {
            mutate(&Mutation {
                operation: "save".into(),
                name: Some("Mine".into()),
                config: Some(json!({"provider": "openai-chat", "api_base": address})),
                plain_http,
                ..Default::default()
            })
        };
        assert!(save("http://192.168.1.20:8787/v1", false).is_err());
        save("http://192.168.1.20:8787/v1", true).unwrap();
        for public in ["http://example.com/v1", "http://8.8.8.8/v1", "http://172.32.0.1/v1"] {
            assert!(save(public, true).is_err(), "{public}");
        }
        save("http://localhost:11434/v1", false).unwrap();
        save("https://example.com/v1", false).unwrap();
    });
    for (address, private) in [
        ("http://10.0.0.1", true),
        ("http://nas.local:80", true),
        ("http://nas:8080", true),
        ("http://[fd00::1]/v1", true),
        ("http://example.com", false),
        ("http://[2001:db8::1]", false),
        ("nonsense", false),
    ] {
        assert_eq!(private_address(address), private, "{address}");
    }
}

#[test]
fn disconnecting_hands_over_to_one_that_works_and_takes_the_key_along() {
    let dir = home();
    with_home_override(dir.path(), || {
        let save = |name: &str, env: Value, key: Option<&str>, default: bool| {
            let mut config =
                json!({"provider": "openai-chat", "api_base": "https://api.example.com/v1", "model": name});
            if !env.is_null() {
                config["api_key_env"] = env;
            }
            mutate(&Mutation {
                operation: "save".into(),
                name: Some(name.into()),
                config: Some(config),
                key: key.map(str::to_string),
                default: default.then_some(true),
                ..Default::default()
            })
            .unwrap()
            .id
            .unwrap()
        };
        let first = save("first", json!("DRAKON_TEST_SHARED_KEY"), Some("k1"), true);
        let dead = save("dead", Value::Null, None, false);
        let second = save("second", json!("DRAKON_TEST_SHARED_KEY"), None, false);
        let keys = || Store::default().api_keys();
        assert_eq!(
            disconnect(&first).unwrap(),
            Some(second.clone()),
            "not the one without a key"
        );
        let left = crate::session::read_settings().unwrap();
        assert_eq!(
            (left["model"].as_str(), left["active_connection"].as_str()),
            (Some("second"), Some(second.as_str()))
        );
        assert!(left["connections"].get(&first).is_none());
        assert!(
            keys().contains_key("DRAKON_TEST_SHARED_KEY"),
            "still used by the second"
        );
        assert_eq!(disconnect(&second).unwrap(), None);
        assert!(!keys().contains_key("DRAKON_TEST_SHARED_KEY"));
        let left = crate::session::read_settings().unwrap();
        assert!(
            left.get("api_base").is_none() && left.get("model").is_none(),
            "{left:?}"
        );
        assert_eq!(disconnect(&first).unwrap_err().message, "Connection not found.");
        disconnect(&dead).unwrap();
    });
}

#[test]
fn disconnecting_non_api_key_auth_preserves_saved_openai_api_key() {
    let dir = home();
    with_home_override(dir.path(), || {
        save_api_key("OPENAI_API_KEY", Some("sk-keep-me")).unwrap();
        let chatgpt = mutate(&Mutation {
            operation: "save".into(),
            name: Some("ChatGPT".into()),
            config: Some(json!({"provider": "openai-responses", "auth": "chatgpt"})),
            ..Default::default()
        })
        .unwrap()
        .id
        .unwrap();
        let vertex = mutate(&Mutation {
            operation: "save".into(),
            name: Some("Vertex".into()),
            config: Some(json!({
                "provider": "openai-chat",
                "auth": "google",
                "api_base": "https://aiplatform.googleapis.com/v1/projects/p/locations/global/endpoints/openapi"
            })),
            ..Default::default()
        })
        .unwrap()
        .id
        .unwrap();
        let local = mutate(&Mutation {
            operation: "save".into(),
            name: Some("Local".into()),
            config: Some(json!({
                "provider": "openai-chat",
                "api_base": "http://127.0.0.1:11434/v1",
                "auth": "none"
            })),
            ..Default::default()
        })
        .unwrap()
        .id
        .unwrap();

        disconnect(&chatgpt).unwrap();
        assert_eq!(
            Store::default().api_keys().get("OPENAI_API_KEY").map(String::as_str),
            Some("sk-keep-me"),
            "disconnecting ChatGPT sign-in must not wipe saved OPENAI_API_KEY"
        );
        disconnect(&vertex).unwrap();
        disconnect(&local).unwrap();
        assert_eq!(
            Store::default().api_keys().get("OPENAI_API_KEY").map(String::as_str),
            Some("sk-keep-me"),
            "disconnecting google/none auth profiles must not wipe saved keys"
        );
    });
}
