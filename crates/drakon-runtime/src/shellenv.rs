//! The environment bash commands get (`shell_environment_policy`).
//!
//! Drakon does not sandbox commands, so this is not a security boundary; it keeps API keys and tokens out of
//! commands for people who ask for that, so the model does not see them in a command's output by accident.

use crate::support::fnmatch;
use serde_json::Value;
use std::collections::BTreeMap;

/// The variables that survive `inherit: "core"`.
pub const CORE_ENV: &[&str] = &[
    "HOME",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "LOGNAME",
    "PATH",
    "SHELL",
    "TERM",
    "TMPDIR",
    "USER",
    "TZ",
    "DRAKON_HOME",
    "DRAKON_SESSION",
];

/// Dropped when `ignore_default_excludes` is false.
pub const DEFAULT_ENV_EXCLUDES: &[&str] = &["*KEY*", "*SECRET*", "*TOKEN*"];

/// Subprocess environment filtering according to `shell_environment_policy`.
///
/// Defaults to `inherit: "all"` with the default excludes ignored, so user workflows keep working out of the box;
/// setting `ignore_default_excludes: false` drops variables matching `*KEY*`, `*SECRET*`, `*TOKEN*`
/// (case-insensitively).
pub fn filter_env(env: &BTreeMap<String, String>, policy: Option<&Value>) -> BTreeMap<String, String> {
    let Some(policy) = policy.and_then(|p| p.as_object()) else {
        return env.clone();
    };
    if policy.is_empty() {
        return env.clone();
    }
    let inherit = policy
        .get("inherit")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("all")
        .to_lowercase();
    let mut out: BTreeMap<String, String> = match inherit.as_str() {
        "none" => BTreeMap::new(),
        "core" => env
            .iter()
            .filter(|(k, _)| CORE_ENV.contains(&k.as_str()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        _ => env.clone(),
    };
    let ignore_defaults = policy
        .get("ignore_default_excludes")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let mut excludes: Vec<String> = if ignore_defaults {
        Vec::new()
    } else {
        DEFAULT_ENV_EXCLUDES.iter().map(|s| s.to_string()).collect()
    };
    excludes.extend(string_list(policy.get("exclude")));
    if !excludes.is_empty() {
        let patterns: Vec<String> = excludes.iter().map(|p| p.to_uppercase()).collect();
        out.retain(|k, _| {
            let upper = k.to_uppercase();
            !patterns.iter().any(|p| fnmatch(p, &upper))
        });
    }
    let only: Vec<String> = string_list(policy.get("include_only"))
        .into_iter()
        .map(|p| p.to_uppercase())
        .collect();
    if !only.is_empty() {
        out.retain(|k, _| {
            let upper = k.to_uppercase();
            only.iter().any(|p| fnmatch(p, &upper))
        });
    }
    if let Some(Value::Object(set)) = policy.get("set") {
        for (k, v) in set {
            if !v.is_null() {
                out.insert(k.clone(), scalar_text(v));
            }
        }
    }
    out
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::Array(items)) => items.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect(),
        _ => Vec::new(),
    }
}

/// Format a JSON scalar as an environment value (`True`/`False` for booleans, `None` for null).
fn scalar_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Bool(b) => if *b { "True" } else { "False" }.to_string(),
        Value::Null => "None".to_string(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn no_policy_inherits_everything() {
        let e = env(&[("PATH", "/bin"), ("OPENAI_API_KEY", "sk-1")]);
        assert_eq!(filter_env(&e, None), e);
        assert_eq!(filter_env(&e, Some(&json!({}))), e);
    }

    #[test]
    fn default_excludes_only_when_asked() {
        let e = env(&[
            ("PATH", "/bin"),
            ("OPENAI_API_KEY", "sk-1"),
            ("MY_TOKEN", "t"),
            ("DB_SECRET", "s"),
        ]);
        let kept = filter_env(&e, Some(&json!({"inherit": "all"})));
        assert_eq!(kept.len(), 4);
        let dropped = filter_env(&e, Some(&json!({"ignore_default_excludes": false})));
        assert_eq!(dropped.keys().collect::<Vec<_>>(), vec!["PATH"]);
    }

    #[test]
    fn core_and_none_inheritance() {
        let e = env(&[
            ("PATH", "/bin"),
            ("HOME", "/root"),
            ("OPENAI_API_KEY", "sk-1"),
            ("FOO", "bar"),
        ]);
        let core = filter_env(&e, Some(&json!({"inherit": "core"})));
        assert_eq!(core.keys().collect::<Vec<_>>(), vec!["HOME", "PATH"]);
        let none = filter_env(
            &e,
            Some(&json!({"inherit": "none", "set": {"A": "1", "B": 2, "C": null}})),
        );
        assert_eq!(none.get("A").map(String::as_str), Some("1"));
        assert_eq!(none.get("B").map(String::as_str), Some("2"));
        assert!(!none.contains_key("C"));
        assert_eq!(none.len(), 2);
    }

    #[test]
    fn explicit_exclude_and_include_only() {
        let e = env(&[("PATH", "/bin"), ("AWS_SECRET_ACCESS_KEY", "x"), ("AWS_REGION", "eu")]);
        let out = filter_env(
            &e,
            Some(&json!({"exclude": ["AWS_*"], "include_only": ["AWS_*", "PATH"]})),
        );
        assert_eq!(out.keys().collect::<Vec<_>>(), vec!["PATH"]);
    }

    #[test]
    fn a_boolean_set_value_reads_as_python_prints_it() {
        let e = env(&[("A", "1")]);
        let out = filter_env(&e, Some(&json!({"set": {"FLAG": true, "GONE": null, "N": 3}})));
        assert_eq!(out.get("FLAG").map(String::as_str), Some("True"));
        assert_eq!(out.get("N").map(String::as_str), Some("3"));
        assert!(!out.contains_key("GONE"));
    }

    #[test]
    fn set_applies_after_filters() {
        let e = env(&[("Path", "/bin"), ("OTHER", "x")]);
        let out = filter_env(&e, Some(&json!({"exclude": ["path"], "set": {"Path": "/usr/bin"}})));
        // `set` runs last, so it can put back a name the filters dropped.
        assert_eq!(out.get("Path").map(String::as_str), Some("/usr/bin"));
        // Matching is case-insensitive: the pattern `path` drops `Path`.
        let dropped = filter_env(&e, Some(&json!({"exclude": ["path"]})));
        assert_eq!(dropped.keys().collect::<Vec<_>>(), vec!["OTHER"]);
    }
}
