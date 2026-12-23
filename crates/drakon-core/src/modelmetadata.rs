//! Small, offline model capabilities shared by catalog sync and the connection editor: the models a
//! `model-metadata.json` catalog knows about, and the reasoning efforts each service publishes for them.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value};
use url::Url;

/// Per-service map of model name to space-separated reasoning effort levels.
pub type EffortsMap = BTreeMap<String, BTreeMap<String, String>>;

/// Where the levels a service publishes for a model are looked up.
pub trait EffortsTable {
    fn levels(&self, service: &str, model: &str) -> Option<&str>;
}

impl EffortsTable for EffortsMap {
    fn levels(&self, service: &str, model: &str) -> Option<&str> {
        self.get(service)?.get(model).map(String::as_str)
    }
}

/// The capability limits a catalog entry may carry.
pub const LIMITS: [&str; 2] = ["context_window", "max_output_tokens"];
/// Drakon's reasoning effort levels, in order; "none" turns thinking off where a model allows that.
pub const LEVELS: [&str; 6] = ["none", "low", "medium", "high", "xhigh", "max"];
/// What a model without published levels is offered.
pub const DEFAULT_EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
/// A service decides which levels a model takes, so they are kept per service: by the host of its API address, or by
/// the catalog's provider name where the catalog gives no address. Several names may serve one host, tried in order.
pub const HOST_PROVIDERS: [(&str, &str); 13] = [
    ("api.openai.com", "openai"),
    ("chatgpt.com", "openai"),
    ("api.anthropic.com", "anthropic"),
    ("generativelanguage.googleapis.com", "google"),
    ("api.x.ai", "xai"),
    ("api.groq.com", "groq"),
    ("api.mistral.ai", "mistral"),
    ("amazonaws.com", "amazon-bedrock"),
    ("openai.azure.com", "azure"),
    ("services.ai.azure.com", "azure-cognitive-services"),
    ("services.ai.azure.com", "azure"),
    ("aiplatform.googleapis.com", "google-vertex"),
    ("aiplatform.googleapis.com", "google-vertex-anthropic"),
];

/// Only public, well-formed capability fields may reach the connection editor. Returns `{}` for anything that is
/// not an object.
pub fn clean(value: &Value) -> Map<String, Value> {
    let mut result = Map::new();
    let Some(obj) = value.as_object() else {
        return result;
    };
    for key in LIMITS {
        // `type(v) is int`: a JSON integer (either sign), never a float or a string.
        let Some(raw) = obj.get(key) else { continue };
        if let Some(n) = raw.as_i64().filter(|n| (1..=100_000_000).contains(n)) {
            result.insert(key.to_string(), Value::from(n));
        } else if let Some(n) = raw.as_u64().filter(|n| (1..=100_000_000).contains(n)) {
            result.insert(key.to_string(), Value::from(n));
        }
    }
    if let Some(modalities) = obj.get("input_modalities").and_then(Value::as_array) {
        // Every entry a nonempty string (repeats are fine); the set is what is kept, sorted.
        if !modalities.is_empty()
            && modalities
                .iter()
                .all(|m| m.as_str().map(|s| !s.is_empty()).unwrap_or(false))
        {
            let names: BTreeSet<&str> = modalities.iter().filter_map(Value::as_str).collect();
            result.insert(
                "input_modalities".into(),
                Value::Array(names.into_iter().map(Value::from).collect()),
            );
        }
    }
    if let Some(reasoning) = obj.get("reasoning").filter(|v| v.is_boolean()) {
        result.insert("reasoning".into(), reasoning.clone());
    }
    result
}

pub(crate) fn host_of(api: &str) -> Option<String> {
    Url::parse(api).ok().and_then(|u| u.host_str().map(str::to_string))
}

/// `{service: {model: levels}}`, the service being an API host or, without an address, the provider's name; from the
/// catalog's own `models`, keeping only well-formed entries.
pub fn build_efforts(catalog: &Map<String, Value>) -> EffortsMap {
    let mut result: EffortsMap = BTreeMap::new();
    let mut names: Vec<&String> = catalog.keys().collect();
    names.sort();
    for name in names {
        let Some(provider) = catalog.get(name).and_then(Value::as_object) else {
            continue;
        };
        let Some(models) = provider.get("models").and_then(Value::as_object) else {
            continue;
        };
        let host = provider.get("api").and_then(Value::as_str).and_then(host_of);
        let service_name = host.clone().unwrap_or_else(|| name.to_string());
        for (model, info) in models {
            let levels = info
                .as_object()
                .and_then(|o| o.get("reasoning_options"))
                .and_then(effort_levels);
            let Some(levels) = levels else { continue };
            let service = result.entry(service_name.clone()).or_default();
            let levels = match service.get(model) {
                // Two providers on one host: only the levels both accept.
                Some(previous) => previous
                    .split_whitespace()
                    .filter(|l| levels.split_whitespace().any(|x| x == *l))
                    .collect::<Vec<_>>()
                    .join(" "),
                None => levels,
            };
            service.insert(model.clone(), levels);
        }
    }
    result.retain(|_, models| !models.is_empty());
    result
}

/// A model's levels as one string ("low high max"); `""` when its reasoning cannot be set, `None` when unknown.
/// A model that can only turn thinking on or off gets "none high": off, and on at the default level.
pub fn effort_levels(options: &Value) -> Option<String> {
    let options = options.as_array()?;
    if options.is_empty() {
        return Some(String::new());
    }
    let mut levels: BTreeSet<String> = BTreeSet::new();
    let (mut toggle, mut known) = (false, false);
    for option in options {
        let Some(obj) = option.as_object() else { continue };
        match obj.get("type").and_then(Value::as_str) {
            Some("effort") => {
                if let Some(values) = obj.get("values").and_then(Value::as_array) {
                    known = true;
                    for v in values.iter().filter_map(Value::as_str) {
                        if LEVELS.contains(&v) {
                            levels.insert(v.to_string());
                        }
                    }
                }
            }
            Some("toggle") => {
                known = true;
                toggle = true;
            }
            _ => {}
        }
    }
    if !known {
        // A token budget only: Drakon has no setting for it.
        return None;
    }
    if toggle {
        levels.insert("none".into());
        if levels.len() == 1 {
            levels.insert("high".into());
        }
    }
    Some(
        LEVELS
            .iter()
            .filter(|l| levels.contains(**l))
            .cloned()
            .collect::<Vec<_>>()
            .join(" "),
    )
}

/// Keep only well-formed `{service: {model: levels}}` tables (every level known), with normalized whitespace.
pub fn clean_efforts(value: &Value) -> EffortsMap {
    let mut out = BTreeMap::new();
    let Some(obj) = value.as_object() else {
        return out;
    };
    for (service, models) in obj {
        let Some(models) = models.as_object() else { continue };
        let mut kept = BTreeMap::new();
        for (name, levels) in models {
            let Some(levels) = levels.as_str() else { continue };
            // Split on any whitespace, as Python's str.split() does (a double space is not an empty level).
            let parts: Vec<&str> = levels.split_whitespace().collect();
            if parts.iter().all(|l| LEVELS.contains(l)) {
                kept.insert(name.clone(), parts.join(" "));
            }
        }
        out.insert(service.clone(), kept);
    }
    out
}

/// Under which services and names the catalog may know `model` at `api_base`, the most exact first.
pub(crate) fn candidates(api_base: &str, model: &str) -> (Vec<String>, Vec<String>) {
    let host = host_of(api_base).unwrap_or_default().to_lowercase();
    if host.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let mut services: Vec<String> = HOST_PROVIDERS
        .iter()
        .filter(|(suffix, _)| host == *suffix || host.ends_with(&format!(".{suffix}")))
        .map(|(_, name)| name.to_string())
        .collect();
    services.push(host);
    let plain = model.split_once('@').map(|(head, _)| head).unwrap_or(model);
    let bare = plain.rsplit('/').next().unwrap_or(plain);
    // A gateway's words come before the model's own name, so each name is tried whole and then from each "-" on.
    fn suffixes(name: &str) -> Vec<&str> {
        let mut out = vec![name];
        let mut at = name.len();
        while let Some(dash) = name[..at].rfind('-') {
            out.push(&name[dash + 1..]);
            at = dash;
        }
        out
    }
    let mut names: Vec<String> = Vec::new();
    for name in [model, plain, bare] {
        for candidate in suffixes(name) {
            if !names.iter().any(|n| n == candidate) {
                names.push(candidate.to_string());
            }
        }
    }
    let default = format!("{plain}@default");
    if !names.contains(&default) {
        names.push(default);
    }
    (services, names)
}

/// The levels the service at `api_base` publishes for `model`: `Some([])` when they cannot be set, `None` when
/// unknown. *tables* are tried in order (a session's cached efforts first, the bundled ones after).
pub fn efforts(tables: &[&dyn EffortsTable], api_base: &str, model: &str) -> Option<Vec<String>> {
    if model.is_empty() {
        return None;
    }
    let (services, names) = candidates(api_base, model);
    for table in tables {
        for service in &services {
            for name in &names {
                if let Some(levels) = table.levels(service, name) {
                    // "" (or whitespace-only) is a model whose levels cannot be set: an empty list.
                    return Some(levels.split_whitespace().map(str::to_string).collect());
                }
            }
        }
    }
    None
}

/// The bundled catalog as `build.rs` writes it: "key<TAB>value" lines, sorted by key.
static MODELS: &str = include_str!(concat!(env!("OUT_DIR"), "/models.txt"));
static EFFORTS: &str = include_str!(concat!(env!("OUT_DIR"), "/efforts.txt"));

/// The value of `key` in one of the tables above.
fn find<'a>(table: &'a str, key: &str) -> Option<&'a str> {
    let bytes = table.as_bytes();
    let (mut low, mut high) = (0, bytes.len());
    while low < high {
        let middle = (low + high) / 2;
        let start = bytes[low..middle]
            .iter()
            .rposition(|b| *b == b'\n')
            .map_or(low, |at| low + at + 1);
        let end = bytes[middle..high]
            .iter()
            .position(|b| *b == b'\n')
            .map_or(high, |at| middle + at);
        let (name, value) = table[start..end].rsplit_once('\t')?;
        match name.cmp(key) {
            Ordering::Equal => return Some(value),
            Ordering::Less => low = end + 1,
            Ordering::Greater => high = start,
        }
    }
    None
}

/// The bundled catalog's efforts.
pub struct BundledEfforts;

impl EffortsTable for BundledEfforts {
    fn levels(&self, service: &str, model: &str) -> Option<&str> {
        find(EFFORTS, &format!("{service}\t{model}"))
            .filter(|levels| levels.split_whitespace().all(|level| LEVELS.contains(&level)))
    }
}

/// The bundled capabilities of one model (empty when the catalog does not know it). Installing, building and using
/// Drakon must not depend on the catalog service being up, so nothing is fetched here.
pub fn lookup(model: &str) -> Map<String, Value> {
    find(MODELS, model)
        .and_then(|info| serde_json::from_str(info).ok())
        .map(|info| clean(&info))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MODEL_METADATA_JSON;
    use serde_json::json;

    #[test]
    fn clean_keeps_only_public_capabilities() {
        let cleaned = clean(
            &json!({"context_window": 128000, "max_output_tokens": -1, "reasoning": true,
                                    "input_modalities": ["text", "image", "text"], "secret": "x"}),
        );
        assert_eq!(cleaned.get("context_window").unwrap(), &Value::from(128000));
        assert!(cleaned.get("max_output_tokens").is_none());
        assert_eq!(cleaned.get("reasoning").unwrap(), &Value::Bool(true));
        assert_eq!(cleaned.get("input_modalities").unwrap(), &json!(["image", "text"]));
        assert!(cleaned.get("secret").is_none());
        assert!(clean(&json!(["not", "an", "object"])).is_empty());
        // A float limit is not an integer limit, and 0 is rejected.
        assert!(clean(&json!({"context_window": 1.5})).is_empty());
        assert!(clean(&json!({"context_window": 0, "max_output_tokens": 0})).is_empty());
    }

    #[test]
    fn effort_levels_reads_effort_and_toggle_options() {
        assert_eq!(effort_levels(&Value::Null), None);
        assert_eq!(effort_levels(&json!([])), Some(String::new()));
        assert_eq!(
            effort_levels(&json!([{"type": "effort", "values": ["high", "low", "bogus"]}])),
            Some("low high".to_string())
        );
        assert_eq!(
            effort_levels(&json!([{"type": "toggle"}])),
            Some("none high".to_string())
        );
        assert_eq!(
            effort_levels(&json!([{"type": "toggle"}, {"type": "effort", "values": ["medium"]}])),
            Some("none medium".to_string())
        );
        // A token budget only: Drakon has no setting for it.
        assert_eq!(effort_levels(&json!([{"type": "budget_tokens", "max": 8000}])), None);
    }

    #[test]
    fn efforts_are_kept_per_service() {
        let catalog = json!({
            "anthropic": {"api": "https://api.anthropic.com", "models": {
                "claude-opus-5-5": {"reasoning_options": [{"type": "effort", "values": ["low", "high"]}]}}},
            "acme": {"models": {"acme-1": {"reasoning_options": [{"type": "toggle"}]}}},
        });
        let table = build_efforts(catalog.as_object().unwrap());
        assert_eq!(table["api.anthropic.com"]["claude-opus-5-5"], "low high");
        assert_eq!(table["acme"]["acme-1"], "none high");
        let tables: [&dyn EffortsTable; 1] = [&table];
        assert_eq!(
            efforts(&tables, "https://api.anthropic.com", "claude-opus-5-5"),
            Some(vec!["low".into(), "high".into()])
        );
        // A protocol suffix still resolves to the host, and a gateway prefix does not stop the lookup.
        assert_eq!(
            efforts(&tables, "https://api.anthropic.com/v1", "gw-claude-opus-5-5"),
            Some(vec!["low".into(), "high".into()])
        );
        assert_eq!(efforts(&tables, "http://127.0.0.1:4000/v1", "claude-opus-5-5"), None);
        assert_eq!(efforts(&tables, "", "claude-opus-5-5"), None);
    }

    #[test]
    fn every_bundled_entry_is_found_and_nothing_else() {
        let raw: Value = serde_json::from_str(MODEL_METADATA_JSON).unwrap();
        let models = raw["models"].as_object().unwrap();
        assert_eq!(models.len(), MODELS.lines().count());
        for (name, info) in models {
            assert_eq!(lookup(name), clean(info), "{name}");
        }
        for (service, models) in clean_efforts(&raw["efforts"]) {
            for (model, levels) in models {
                let found = BundledEfforts
                    .levels(&service, &model)
                    .map(|l| l.split_whitespace().collect::<Vec<_>>());
                assert_eq!(found, Some(levels.split_whitespace().collect()), "{service} {model}");
            }
        }
        for unknown in [
            "",
            "\t",
            "no-such-model-xyz",
            "~",
            "\u{10ffff}",
            "claude-opus-5-5\t",
            "é",
        ] {
            assert!(lookup(unknown).is_empty(), "{unknown:?}");
            assert_eq!(BundledEfforts.levels("api.anthropic.com", unknown), None, "{unknown:?}");
            assert_eq!(BundledEfforts.levels(unknown, "claude-opus-5-5"), None, "{unknown:?}");
        }
        // The known Claude levels on Anthropic's host.
        let found = efforts(&[&BundledEfforts], "https://api.anthropic.com", "claude-opus-5-5");
        assert!(found.is_some_and(|levels| !levels.is_empty()));
    }

    #[test]
    fn an_empty_level_string_is_no_level_at_all() {
        let table = BTreeMap::from([(
            "api.example.com".to_string(),
            BTreeMap::from([
                ("m".to_string(), String::new()),
                ("spaced".to_string(), " low  \t max ".to_string()),
            ]),
        )]);
        assert_eq!(efforts(&[&table], "https://api.example.com", "m"), Some(Vec::new()));
        assert_eq!(
            efforts(&[&table], "https://api.example.com", "spaced"),
            Some(vec!["low".to_string(), "max".to_string()])
        );
        // Whitespace in a stored table is normalized by clean_efforts.
        assert_eq!(
            clean_efforts(&json!({"h": {"m": "  low  \t max  "}}))["h"]["m"],
            "low max"
        );
    }
}
