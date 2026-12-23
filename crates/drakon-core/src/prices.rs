//! Model prices, used to estimate what a session costs.
//!
//! A price comes from the first of these that has one: the user's `providers` setting ([`custom`]), the provider's own
//! model list, <https://models.dev>. The last two are saved in `$DRAKON_HOME/prices.json`. When none has a price, no
//! cost is shown.

use std::collections::{BTreeMap, BTreeSet};
use std::io::BufRead;
use std::path::{Path, PathBuf};

use drakon_runtime::agent::{call_cost, Agent};
use serde::de::{IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::{json, Map, Value};

use crate::custom;
use crate::home::{atomic_write_json, drakon_home, epoch_secs, read_json};
use crate::modelmetadata::{candidates, host_of};
use crate::session::settings_lock;

/// How long saved prices are used before they are downloaded again.
const FRESH_S: f64 = 86_400.0;
/// How long to wait after a catalog download was started, whether or not it worked.
const RETRY_S: f64 = 3_600.0;
/// Services whose prices are always saved. A ChatGPT or Claude plan may have no address in the settings to find them by.
const ALWAYS: [&str; 2] = ["openai", "anthropic"];

/// The part of a catalog service that decides whether its models are read.
#[derive(Deserialize)]
struct ServiceHead {
    #[serde(default)]
    api: Option<String>,
}

#[derive(Deserialize)]
struct Service {
    #[serde(default)]
    models: BTreeMap<String, Model>,
}

/// Deserializes only some services of the catalog, given as catalog name -> name to save it under. Building all of the
/// 7 MB catalog in memory would keep that memory for the rest of the session.
struct ServiceReader(BTreeMap<String, String>);

impl<'de> Visitor<'de> for ServiceReader {
    type Value = Vec<(String, Service)>;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("an object of services")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut found = Vec::new();
        while let Some(name) = map.next_key::<String>()? {
            match self.0.get(&name) {
                Some(kept) => found.push((kept.clone(), map.next_value()?)),
                None => drop(map.next_value::<IgnoredAny>()?),
            }
        }
        Ok(found)
    }
}

/// The `wanted` services of a catalog.
fn read_services(catalog: &str, wanted: &BTreeSet<String>) -> serde_json::Result<Vec<(String, Service)>> {
    let heads: BTreeMap<String, ServiceHead> = serde_json::from_str(catalog)?;
    let names = heads
        .into_iter()
        .map(|(name, head)| (head.api.as_deref().and_then(host_of).unwrap_or(name.clone()), name))
        .filter(|(kept, _)| wanted.contains(kept))
        .map(|(kept, name)| (name, kept))
        .collect();
    serde_json::Deserializer::from_str(catalog).deserialize_map(ServiceReader(names))
}

#[derive(Deserialize)]
struct Model {
    #[serde(default)]
    cost: Value,
    #[serde(default)]
    experimental: Value,
}

/// A catalog entry's price in the form a session's `price` setting has, in USD per million tokens. None when the input
/// or output price is missing, or the model is free. `experimental` lists modes with their own price, such as a
/// priority tier; `when` holds the request fields that select one.
fn parse_price(cost: &Value, experimental: &Value) -> Option<Value> {
    let mut price = parse_rates(cost)?;
    let modes = experimental["modes"]
        .as_object()
        .into_iter()
        .flat_map(|modes| modes.values());
    let modes: Vec<Value> = modes
        .filter_map(|mode| {
            let when = mode["provider"]["body"].as_object().filter(|body| !body.is_empty())?;
            let mut rates = parse_rates(&mode["cost"])?;
            rates.insert("when".into(), json!(when));
            Some(Value::Object(rates))
        })
        .collect();
    if !modes.is_empty() {
        price.insert("modes".into(), Value::Array(modes));
    }
    (price["input"] != json!(0.0) || price["output"] != json!(0.0)).then_some(Value::Object(price))
}

/// The rates of a catalog `cost`. Higher rates for long contexts go in `long`.
fn parse_rates(cost: &Value) -> Option<Map<String, Value>> {
    let rate = |of: &Value, key: &str| of.get(key)?.as_f64().filter(|n| (0.0..100_000.0).contains(n));
    let basic = |of: &Value| -> Option<Map<String, Value>> {
        let (input, output) = (rate(of, "input")?, rate(of, "output")?);
        Some(Map::from_iter([
            ("input".to_string(), json!(input)),
            ("output".to_string(), json!(output)),
            // Without their own rate, cached tokens cost the same as other input.
            ("cache_read".to_string(), json!(rate(of, "cache_read").unwrap_or(input))),
            (
                "cache_write".to_string(),
                json!(rate(of, "cache_write").unwrap_or(input)),
            ),
        ]))
    };
    let mut price = basic(cost)?;
    let long: Vec<Value> = cost
        .get("tiers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|tier| tier["tier"]["type"] == "context")
        .filter_map(|tier| {
            let mut rates = basic(tier)?;
            rates.insert("above".into(), json!(tier["tier"]["size"].as_i64().filter(|n| *n > 0)?));
            Some(Value::Object(rates))
        })
        .collect();
    if !long.is_empty() {
        price.insert("long".into(), Value::Array(long));
    }
    Some(price)
}

/// Format an estimated cost. Smaller amounts get more decimals.
pub fn format_usd(amount: f64) -> String {
    if amount >= 0.0995 {
        format!("≈${amount:.2}")
    } else if amount >= 0.00995 {
        format!("≈${amount:.3}")
    } else if amount >= 0.00005 {
        format!("≈${amount:.4}")
    } else {
        "<$0.0001".into()
    }
}

/// Whether this is a valid catalog `cost`. Zeros are valid: the model is free.
pub fn is_cost(cost: &Value) -> bool {
    let rate = |key: &str| cost.get(key).and_then(Value::as_f64).is_some_and(|n| n >= 0.0);
    rate("input") && rate("output")
}

/// The price in an entry of a provider's model list, as a catalog `cost`. Accepts `cost` itself, or OpenRouter's
/// `pricing` in USD per token.
pub fn listed_cost(model: &Value) -> Option<Value> {
    if let Some(cost) = model.get("cost").filter(|cost| is_cost(cost)) {
        return Some(cost.clone());
    }
    let pricing = model.get("pricing")?;
    let rate = |key: &str| {
        let value = pricing.get(key)?;
        let usd = value.as_f64().or_else(|| value.as_str()?.trim().parse().ok())?;
        // Per million tokens, rounded to remove floating-point noise.
        Some((usd * 1e12).round() / 1e6)
    };
    let mut cost = Map::from_iter([
        ("input".to_string(), json!(rate("prompt")?)),
        ("output".to_string(), json!(rate("completion")?)),
    ]);
    for (ours, theirs) in [("cache_read", "input_cache_read"), ("cache_write", "input_cache_write")] {
        if let Some(rate) = rate(theirs) {
            cost.insert(ours.into(), json!(rate));
        }
    }
    Some(Value::Object(cost))
}

/// Save the prices from the model list of the provider at `base`, replacing its earlier ones.
pub fn save_listed(base: &str, costs: &BTreeMap<String, Value>) -> Result<(), String> {
    let prices: BTreeMap<&String, Value> = costs
        .iter()
        .filter_map(|(m, c)| Some((m, parse_price(c, &Value::Null)?)))
        .collect();
    let Some(address) = custom::address(base) else {
        return Ok(());
    };
    let _lock = settings_lock().map_err(|err| err.to_string())?;
    let mut saved = read_json(&path()).filter(Value::is_object).unwrap_or_else(|| json!({}));
    for (key, value) in [("listed", json!(prices)), ("listed_at", json!(epoch_secs()))] {
        if !saved[key].is_object() {
            saved[key] = json!({});
        }
        saved[key][&address] = value;
    }
    atomic_write_json(&path(), &saved).map_err(|err| err.to_string())
}

/// Whether the model list of the provider at `base` was last saved more than a day ago, or never.
pub fn list_due(base: &str) -> bool {
    let Some(address) = custom::address(base) else {
        return false;
    };
    let at = read_json(&path()).and_then(|saved| saved["listed_at"][&address].as_f64());
    !at.is_some_and(|at| (0.0..FRESH_S).contains(&(epoch_secs() - at)))
}

/// The services that the settings have an address for, by the name their prices are saved under.
fn services_in_use(settings: &Map<String, Value>) -> BTreeSet<String> {
    let address = |of: &Value| of.get("api_base").and_then(Value::as_str).map(str::to_string);
    let mut bases: Vec<String> = settings
        .get("connections")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|all| all.values())
        .filter_map(|connection| address(connection.get("config")?))
        .collect();
    bases.extend(settings.get("api_base").and_then(Value::as_str).map(str::to_string));
    bases.extend(settings.get("gateway").and_then(address));
    let mut names: BTreeSet<String> = ALWAYS.iter().map(|name| name.to_string()).collect();
    for base in bases {
        names.extend(candidates(&base, "").0);
    }
    names
}

fn path() -> PathBuf {
    drakon_home().join("prices.json")
}

/// Whether to download the catalog now. A yes also records the time, so that other sessions do not download it too.
pub fn catalog_due(settings: &Map<String, Value>) -> bool {
    let Ok(_lock) = settings_lock() else {
        return false;
    };
    let mut saved = read_json(&path()).unwrap_or_default();
    let now = epoch_secs();
    let within = |key: &str, limit: f64| (0.0..limit).contains(&(now - saved[key].as_f64().unwrap_or(0.0)));
    let same = saved["wanted"] == json!(services_in_use(settings));
    if (same && within("checked", FRESH_S)) || within("asked", RETRY_S) {
        return false;
    }
    if !saved.is_object() {
        saved = json!({});
    }
    saved["asked"] = json!(now);
    atomic_write_json(&path(), &saved).is_ok()
}

/// Save the catalog's prices for the services in use and return how many models have one. Saved prices stay as they are
/// when the catalog has none for these services.
pub fn save_catalog(catalog: &str, settings: &Map<String, Value>) -> Result<usize, String> {
    let wanted = services_in_use(settings);
    let mut services: BTreeMap<String, BTreeMap<String, Value>> = BTreeMap::new();
    for (name, service) in read_services(catalog, &wanted).map_err(|err| err.to_string())? {
        let prices = services.entry(name).or_default();
        for (model, info) in service.models {
            if let Some(price) = parse_price(&info.cost, &info.experimental) {
                prices.insert(model, price);
            }
        }
    }
    let count = services.values().map(BTreeMap::len).sum();
    if count > 0 {
        let now = epoch_secs();
        let _lock = settings_lock().map_err(|err| err.to_string())?;
        let mut saved = read_json(&path()).filter(Value::is_object).unwrap_or_else(|| json!({}));
        for (key, value) in [
            ("checked", json!(now)),
            ("asked", json!(now)),
            ("wanted", json!(wanted)),
        ] {
            saved[key] = value;
        }
        saved["services"] = json!(services);
        atomic_write_json(&path(), &saved).map_err(|err| err.to_string())?;
    }
    Ok(count)
}

/// The price of `model` for a session with this config, or null. The module docs have the order of the sources.
pub fn price_of(config: &Map<String, Value>, model: &str) -> Value {
    if let Some(entry) = custom::model_entry(config, model).filter(|entry| entry.get("cost").is_some()) {
        return parse_price(&entry["cost"], &entry["experimental"]).unwrap_or(Value::Null);
    }
    let base = match config.get("api_base").and_then(Value::as_str) {
        Some(base) if !base.is_empty() => base,
        _ if config.get("provider").and_then(Value::as_str) == Some("claude-agent") => "https://api.anthropic.com",
        _ => return Value::Null,
    };
    let Some(saved) = read_json(&path()) else {
        return Value::Null;
    };
    if let Some(listed) = custom::address(base).and_then(|at| saved["listed"].get(at)?.get(model).cloned()) {
        return listed;
    }
    let (services, names) = candidates(base, model);
    services
        .iter()
        .flat_map(|service| names.iter().map(move |name| (service, name)))
        .find_map(|(service, name)| saved["services"].get(service)?.get(name).cloned())
        .unwrap_or(Value::Null)
}

/// The cost of a session's model calls, computed from its log at current prices. None when a call has no known price or
/// the log does not contain all `calls`.
pub fn cost_from_log(dir: &Path, config: &Map<String, Value>, calls: i64) -> Option<f64> {
    let log = std::fs::File::open(dir.join("log").join("journal.jsonl")).ok()?;
    let own = config.get("model").and_then(Value::as_str).unwrap_or("");
    // Logs from Drakon 0.2.0 and earlier lack `cache_write_1h_tokens`. On a Claude plan those writes cost more, so such
    // a log cannot be priced.
    let claude_plan = config.get("provider").and_then(Value::as_str) == Some("claude-agent");
    let mut configs: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    let (mut spent, mut seen) = (0.0, 0);
    for line in std::io::BufReader::new(log).lines() {
        let line = line.ok()?;
        if !["\"model_call\"", "\"cache_keepalive\"", "\"api_switch\""]
            .iter()
            .any(|kind| line.contains(kind))
        {
            continue;
        }
        let Ok(call) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        match call["kind"].as_str() {
            Some("model_call") => seen += 1,
            Some("cache_keepalive") => {}
            // The calls before this went to another provider, which may have other prices.
            Some("api_switch") if seen > 0 => return None,
            _ => continue,
        }
        let (written, hour) = (&call["cache_write_tokens"], &call["cache_write_1h_tokens"]);
        if claude_plan && hour.is_null() && written.as_i64().is_some_and(|n| n > 0) {
            return None;
        }
        let details = json!({"cached_tokens": call["cached_tokens"], "cache_write_tokens": written,
                             "cache_write_1h_tokens": hour});
        let usage = json!({"input_tokens": call["input_tokens"], "output_tokens": call["output_tokens"],
                           "input_tokens_details": details});
        let model = call["request_model"].as_str().unwrap_or(own);
        let config = configs.entry(model.to_string()).or_insert_with(|| {
            let mut priced = config.clone();
            priced.insert("price".into(), price_of(config, model));
            priced
        });
        spent += call_cost(config, &usage)?;
    }
    (seen > 0 && seen == calls).then_some(spent)
}

/// Fill in a session's price and cost if they were unknown and are known now. Returns whether anything changed.
///
/// Earlier calls are priced from the log, which can be large. That happens when the price has just become known, or
/// when `opened` says that the session is being opened, and not after every turn.
pub fn update_session(agent: &mut Agent, opened: bool) -> bool {
    let mut arrived = false;
    if !agent.cfg.get("price").is_some_and(Value::is_object) {
        let model = agent.cfg.get("model").and_then(Value::as_str).unwrap_or("");
        let price = price_of(&agent.cfg, model);
        if price.is_null() {
            return false;
        }
        let path = agent.h.join("config.json");
        if let Some(Value::Object(mut config)) = read_json(&path) {
            config.insert("price".into(), price.clone());
            let _ = atomic_write_json(&path, &Value::Object(config));
        }
        agent.cfg.insert("price".into(), price);
        arrived = true;
    }
    let calls = agent.meta.get("model_calls").and_then(Value::as_i64).unwrap_or(0);
    let untold = calls > 0 && agent.meta.get("spent_usd").is_none_or(Value::is_null);
    if !untold || !(arrived || opened) {
        return arrived;
    }
    let spent = cost_from_log(&agent.h, &agent.cfg, calls);
    if let Some(spent) = spent {
        agent.meta.insert("spent_usd".into(), json!(spent));
        let _ = agent.save_meta();
    }
    arrived || spent.is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::home::with_home_override;

    fn catalog() -> String {
        json!({
            "openai": {"models": {
                "gpt-6.2-sol": {"name": "Sol", "cost": {"input": 2, "output": 10, "cache_read": 0.1, "cache_write": 2.5,
                    "tiers": [{"input": 4, "output": 15, "cache_read": 0.2, "tier": {"type": "context", "size": 272000}}]},
                    "experimental": {"modes": {"fast": {"cost": {"input": 4, "output": 20},
                        "provider": {"body": {"service_tier": "priority"}}}, "odd": {"cost": {"input": 9, "output": 9}}}}},
                "free": {"cost": {"input": 0, "output": 0}},
                "unpriced": {"name": "no cost"},
                "odd": {"cost": {"input": "2", "output": -1}}}},
            "anthropic": {"models": {"claude-opus-5-6": {"cost": {"input": 4, "output": 20, "cache_read": 0.2}}}},
            "elsewhere": {"api": "https://models.example/v1", "models": {"m": {"cost": {"input": 1, "output": 2}}}},
        })
        .to_string()
    }

    fn settings(base: &str) -> Map<String, Value> {
        json!({"connections": {"a": {"config": {"api_base": base}}}})
            .as_object()
            .unwrap()
            .clone()
    }

    fn session(base: Value, provider: &str) -> Map<String, Value> {
        Map::from_iter([
            ("api_base".to_string(), base),
            ("provider".to_string(), json!(provider)),
        ])
    }

    #[test]
    fn a_price_is_found_by_service_and_model_and_never_guessed() {
        let home = tempfile::tempdir().unwrap();
        with_home_override(home.path().to_path_buf(), || {
            let openai = session(json!("https://api.openai.com/v1"), "openai-responses");
            assert_eq!(price_of(&openai, "gpt-6.2-sol"), Value::Null, "nothing is saved yet");
            assert_eq!(save_catalog(&catalog(), &settings("http://192.168.1.2/v1")).unwrap(), 2);
            let sol = price_of(&openai, "gpt-6.2-sol");
            assert_eq!(sol["cache_read"], json!(0.1));
            assert_eq!(sol["long"][0]["above"], json!(272000));
            assert_eq!(
                sol["long"][0]["cache_write"],
                json!(4.0),
                "ordinary input without a rate of its own"
            );
            assert_eq!(
                sol["modes"].as_array().unwrap().len(),
                1,
                "only one that a request can ask for"
            );
            assert_eq!(sol["modes"][0]["when"], json!({"service_tier": "priority"}));
            for none in ["free", "unpriced", "odd", "gpt-9"] {
                assert_eq!(price_of(&openai, none), Value::Null, "{none}");
            }
            // The claude program has no address in the config; its models are Anthropic's.
            assert_eq!(
                price_of(&session(Value::Null, "claude-agent"), "claude-opus-5-6")["input"],
                json!(4.0)
            );
            // The same name at an address the catalog does not know may cost anything.
            let own = session(json!("http://192.168.1.2/v1"), "openai-chat");
            assert_eq!(price_of(&own, "gpt-6.2-sol"), Value::Null);
        });
    }

    #[test]
    fn small_amounts_have_more_decimals() {
        for (amount, shown) in [
            (12.345, "≈$12.35"),
            (0.0996, "≈$0.10"),
            (0.0994, "≈$0.099"),
            (0.004, "≈$0.0040"),
            (0.00016, "≈$0.0002"),
            (0.00001, "<$0.0001"),
            (0.0, "<$0.0001"),
        ] {
            assert_eq!(format_usd(amount), shown);
        }
    }

    #[test]
    fn a_provider_prices_its_own_models_in_its_list() {
        let home = tempfile::tempdir().unwrap();
        with_home_override(home.path().to_path_buf(), || {
            let base = "http://192.168.1.2:8787/v1";
            let list = json!([
                {"id": "a", "pricing": {"prompt": "0.000000050000000000000004", "completion": "0.00000025",
                                         "input_cache_read": "0.000000005"}},
                {"id": "b", "cost": {"input": 3, "output": 15}},
                {"id": "varies", "pricing": {"prompt": "-1", "completion": "-1"}},
                {"id": "free", "pricing": {"prompt": "0", "completion": "0"}},
                {"id": "unknown"}]);
            let costs: BTreeMap<String, Value> = list
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|m| Some((m["id"].as_str()?.to_string(), listed_cost(m)?)))
                .collect();
            save_listed(base, &costs).unwrap();
            let here = session(json!(base), "openai-chat");
            let a = price_of(&here, "a");
            assert_eq!(
                (&a["input"], &a["output"], &a["cache_read"]),
                (&json!(0.05), &json!(0.25), &json!(0.005))
            );
            assert_eq!(
                price_of(&here, "b")["cache_read"],
                json!(3.0),
                "ordinary input without a rate of its own"
            );
            for none in ["varies", "free", "unknown"] {
                assert_eq!(price_of(&here, none), Value::Null, "{none}");
            }
            // The daily catalog leaves them alone, and another address does not get them.
            save_catalog(&catalog(), &settings(base)).unwrap();
            assert_eq!(price_of(&here, "a"), a);
            assert_eq!(
                price_of(&session(json!("http://192.168.1.3:8787/v1"), "openai-chat"), "a"),
                Value::Null
            );
        });
    }

    /// A session at `base` with these lines in its log, one for each call.
    fn logged(home: &Path, base: &str, provider: &str, lines: &[Value]) -> (PathBuf, Map<String, Value>) {
        let dir = home.join("sessions").join(provider);
        std::fs::create_dir_all(dir.join("log")).unwrap();
        let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
        std::fs::write(dir.join("log/journal.jsonl"), text).unwrap();
        let mut config = session(json!(base), provider);
        config.insert("model".into(), json!("a"));
        config.insert("price".into(), Value::Null);
        (dir, config)
    }

    #[test]
    fn earlier_calls_are_priced_when_the_price_becomes_known() {
        let home = tempfile::tempdir().unwrap();
        with_home_override(home.path().to_path_buf(), || {
            let base = "http://192.168.1.2:8787/v1";
            let call = |model: &str| {
                json!({"kind": "model_call", "request_model": model, "input_tokens": 1_000_000,
                "cached_tokens": 500_000, "cache_write_tokens": 0, "output_tokens": 100_000})
            };
            let lines = [
                call("a"),
                json!({"kind": "tool_result", "text": "model_call"}),
                call("b"),
            ];
            let (dir, config) = logged(home.path(), base, "openai-chat", &lines);
            let mut agent = Agent::new(&dir).unwrap();
            agent.cfg.extend(config.clone());
            agent.meta.insert("model_calls".into(), json!(2));
            agent.meta.insert("spent_usd".into(), Value::Null);
            assert!(
                list_due(base) && !update_session(&mut agent, true),
                "nothing is known yet"
            );
            let list = |models: &[&str]| -> BTreeMap<String, Value> {
                let cost = json!({"input": 2, "output": 10, "cache_read": 0.2});
                models.iter().map(|m| (m.to_string(), cost.clone())).collect()
            };
            // The price of one of its two models: enough to go on with, not for what was spent.
            save_listed(base, &list(&["a"])).unwrap();
            assert!(!list_due(base) && list_due("http://192.168.1.3/v1"));
            assert_eq!(cost_from_log(&dir, &config, 2), None);
            save_listed(base, &list(&["a", "b"])).unwrap();
            assert!(update_session(&mut agent, false));
            // Twice 500,000 new tokens at $2, 500,000 cached at $0.20 and 100,000 written at $10 per million.
            assert!((agent.meta["spent_usd"].as_f64().unwrap() - 4.2).abs() < 1e-9);
            assert_eq!(agent.cfg["price"]["output"], json!(10.0));
            assert!(!update_session(&mut agent, true), "once");
            // The price was there and only the cost is missing: for a session that is opened.
            agent.meta.insert("spent_usd".into(), Value::Null);
            assert!(!update_session(&mut agent, false) && update_session(&mut agent, true));
            // A log that does not have every call.
            assert_eq!(cost_from_log(&dir, &config, 3), None);
            // Part of it at another provider.
            let moved = [call("a"), json!({"kind": "api_switch"}), call("b")];
            let (dir, config) = logged(home.path(), base, "openai-chat", &moved);
            assert_eq!(cost_from_log(&dir, &config, 2), None);
        });
    }

    #[test]
    fn old_claude_plan_logs_without_the_cache_lifetime_are_not_priced() {
        let home = tempfile::tempdir().unwrap();
        with_home_override(home.path().to_path_buf(), || {
            save_catalog(&catalog(), &settings("http://192.168.1.2/v1")).unwrap();
            let mut call = json!({"kind": "model_call", "request_model": "claude-opus-5-6", "input_tokens": 1_000_000,
                "cached_tokens": 0, "cache_write_tokens": 1_000_000, "output_tokens": 0});
            let (dir, config) = logged(home.path(), "", "claude-agent", &[call.clone()]);
            assert_eq!(cost_from_log(&dir, &config, 1), None);
            call["cache_write_1h_tokens"] = json!(1_000_000);
            let (dir, config) = logged(home.path(), "", "claude-agent", &[call]);
            assert_eq!(cost_from_log(&dir, &config, 1), Some(8.0));
        });
    }

    #[test]
    fn the_catalog_is_asked_once_a_day_and_when_a_service_is_new() {
        let home = tempfile::tempdir().unwrap();
        with_home_override(home.path().to_path_buf(), || {
            let here = settings("http://192.168.1.2/v1");
            assert!(catalog_due(&here));
            assert!(!catalog_due(&here), "it was just asked");
            save_catalog(&catalog(), &here).unwrap();
            let age = |checked: f64, asked: f64| {
                let mut saved = read_json(&path()).unwrap();
                saved["checked"] = json!(epoch_secs() - checked);
                saved["asked"] = json!(epoch_secs() - asked);
                atomic_write_json(&path(), &saved).unwrap();
            };
            age(80_000.0, 80_000.0);
            assert!(!catalog_due(&here), "less than a day old");
            assert!(
                catalog_due(&settings("https://models.example/v1")),
                "a service without prices yet"
            );
            age(90_000.0, 90_000.0);
            assert!(catalog_due(&here));
            assert_eq!(
                read_json(&path()).unwrap()["services"]["openai"]
                    .as_object()
                    .unwrap()
                    .len(),
                1
            );
        });
    }
}
