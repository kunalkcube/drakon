//! Sessions on disk, user settings, and the context the first message carries (environment, AGENTS.md, skills, MCP
//! servers).
//!
//! A session is a runtime directory under `$DRAKON_HOME/sessions/<id>/` with the runtime's usual layout
//! (`prompt.md`, `config.json`, `transcript.json`, `log/`, `.state/`) plus `session.json` (cwd, created, mode).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

pub use crate::home::epoch_secs;
use crate::home::{atomic_write, atomic_write_json, private_dir, private_home, read_json, FileLock, Truthy};
use crate::providers;
use crate::safepath;
use crate::{modelmetadata, CoreError, Result};
pub use drakon_runtime::ProviderKind;

/// The name of the file a session's `created` timestamp is in.
pub const TRASHED_AT: &str = ".trashed-at";
/// The default model of the Responses API provider.
pub const DEFAULT_MODEL: &str = "gpt-6.1-sol";
/// The model each provider runs when the person chose none.
pub fn default_models(kind: ProviderKind) -> Option<&'static str> {
    match kind {
        ProviderKind::Responses => Some(DEFAULT_MODEL),
        ProviderKind::Anthropic => Some("claude-opus-5-5"),
        ProviderKind::ClaudeAgent => Some("claude-opus-5-6"),
        ProviderKind::Chat => None,
    }
}
pub const DEFAULT_CATALOG_URL: &str = "https://models.dev/api.json";
/// Appended to the system prompt in interactive sessions only; headless runs use prompt.md unchanged.
pub const INTERACTIVE_NOTE: &str = "\nThis is an interactive session with a person. A reply without a tool call ends \
your turn and is shown to them; their next message continues the session.\n";
/// Settings that belong to the person, not to one session.
pub const USER_SETTINGS: [&str; 24] = [
    "model",
    "reasoning_effort",
    "api_base",
    "auth",
    "api_key_env",
    "bash_timeout_s",
    "request_extra",
    "shell_environment_policy",
    "retry_budget_s",
    "request_max_retries",
    "stream_max_retries",
    "unbounded_connection_retries",
    "stream_idle_timeout_ms",
    "compaction",
    "progress_updates",
    "next_question",
    "send_reasoning",
    "image_max_bytes",
    "context_window",
    "max_output_tokens",
    "model_options",
    "service_tier",
    "cache_keepalive_s",
    "cache_keepalive_max",
];
pub const RETRY_BUDGET_S: Option<f64> = None;
/// Settings a provider address decides.
pub const PROVIDER_SETTINGS: [&str; 10] = [
    "model",
    "api_base",
    "auth",
    "api_key_env",
    "request_extra",
    "context_window",
    "max_output_tokens",
    "image_max_bytes",
    "model_options",
    "service_tier",
];
/// Setting `instruction_fallbacks`: read when a directory has no AGENTS.md.
pub const INSTRUCTION_FALLBACKS: &[&str] = &["CLAUDE.md"];

/// A built-in service preset for `drakon login <service>`.
#[derive(Debug, Clone)]
pub struct Service {
    pub label: &'static str,
    pub provider: ProviderKind,
    pub api_key_env: Option<&'static str>,
    pub api_base: Option<&'static str>,
    pub model: Option<&'static str>,
    pub region: Option<&'static str>,
    pub deployment: bool,
    pub auth: Option<&'static str>,
}

impl Service {
    const fn new(label: &'static str, provider: ProviderKind) -> Self {
        Self {
            label,
            provider,
            api_key_env: None,
            api_base: None,
            model: None,
            region: None,
            deployment: false,
            auth: None,
        }
    }

    const fn key(mut self, env: &'static str) -> Self {
        self.api_key_env = Some(env);
        self
    }

    const fn base(mut self, base: &'static str) -> Self {
        self.api_base = Some(base);
        self
    }

    const fn model(mut self, model: &'static str) -> Self {
        self.model = Some(model);
        self
    }

    const fn region(mut self, region: &'static str) -> Self {
        self.region = Some(region);
        self
    }

    const fn deployment(mut self) -> Self {
        self.deployment = true;
        self
    }

    const fn auth(mut self, auth: &'static str) -> Self {
        self.auth = Some(auth);
        self
    }
}

/// The built-in service presets, in the Python dict's order.
pub fn services() -> &'static [(&'static str, Service)] {
    use ProviderKind::{Anthropic, Chat, Responses};
    static SERVICES: std::sync::OnceLock<Vec<(&'static str, Service)>> = std::sync::OnceLock::new();
    SERVICES.get_or_init(|| {
        vec![
            ("openai", Service::new("OpenAI", Responses).key("OPENAI_API_KEY")),
            (
                "anthropic",
                Service::new("Anthropic", Anthropic).key("ANTHROPIC_API_KEY"),
            ),
            (
                "openrouter",
                Service::new("OpenRouter", Chat)
                    .key("OPENROUTER_API_KEY")
                    .base("https://openrouter.ai/api/v1")
                    .model("anthropic/claude-opus-5.5"),
            ),
            (
                "aimlapi",
                Service::new("AI/ML API", Chat)
                    .key("AIMLAPI_API_KEY")
                    .base("https://api.aimlapi.com/v1")
                    .model("anthropic/claude-opus-5.5"),
            ),
            (
                "gemini",
                Service::new("Google Gemini", Chat)
                    .key("GEMINI_API_KEY")
                    .base("https://generativelanguage.googleapis.com/v1beta/openai")
                    .model("gemini-4-neon"),
            ),
            (
                "deepseek",
                Service::new("DeepSeek", Chat)
                    .key("DEEPSEEK_API_KEY")
                    .base("https://api.deepseek.com/v1")
                    .model("deepseek-v4-pro"),
            ),
            (
                "kimi",
                Service::new("Moonshot Kimi", Chat)
                    .key("MOONSHOT_API_KEY")
                    .base("https://api.moonshot.ai/v1")
                    .model("kimi-k3.1-pro"),
            ),
            (
                "kimi-cn",
                Service::new("Moonshot Kimi (CN)", Chat)
                    .key("MOONSHOT_API_KEY")
                    .base("https://api.moonshot.cn/v1")
                    .model("kimi-k3.1-pro"),
            ),
            (
                "qwen",
                Service::new("Alibaba Qwen", Chat)
                    .key("DASHSCOPE_API_KEY")
                    .base("https://dashscope-intl.aliyuncs.com/compatible-mode/v1")
                    .model("qwen3.8-max"),
            ),
            (
                "qwen-cn",
                Service::new("Alibaba Qwen (CN)", Chat)
                    .key("DASHSCOPE_API_KEY")
                    .base("https://dashscope.aliyuncs.com/compatible-mode/v1")
                    .model("qwen3.8-max"),
            ),
            (
                "zai",
                Service::new("Z.ai GLM", Chat)
                    .key("ZAI_API_KEY")
                    .base("https://api.z.ai/api/paas/v4")
                    .model("glm-5.3"),
            ),
            (
                "zhipu",
                Service::new("Zhipu GLM (CN)", Chat)
                    .key("ZHIPU_API_KEY")
                    .base("https://open.bigmodel.cn/api/paas/v4")
                    .model("glm-5.3"),
            ),
            (
                "minimax",
                Service::new("MiniMax", Chat)
                    .key("MINIMAX_API_KEY")
                    .base("https://api.minimax.io/v1")
                    .model("MiniMax-M3"),
            ),
            (
                "minimax-cn",
                Service::new("MiniMax (CN)", Chat)
                    .key("MINIMAX_API_KEY")
                    .base("https://api.minimax.cn/v1")
                    .model("MiniMax-M3"),
            ),
            (
                "xai",
                Service::new("xAI", Chat)
                    .key("XAI_API_KEY")
                    .base("https://api.x.ai/v1")
                    .model("grok-4.7"),
            ),
            (
                "groq",
                Service::new("Groq", Chat)
                    .key("GROQ_API_KEY")
                    .base("https://api.groq.com/openai/v1")
                    .model("openai/gpt-oss-120b"),
            ),
            (
                "mistral",
                Service::new("Mistral", Chat)
                    .key("MISTRAL_API_KEY")
                    .base("https://api.mistral.ai/v1")
                    .model("mistral-large-4"),
            ),
            // A Bedrock API key is sent as the Anthropic SDK's key or a bearer token; both routes have no GET /models,
            // and which models an account may call depends on the account and its region, so the model is only a
            // starting point.
            (
                "bedrock",
                Service::new("Amazon Bedrock", Anthropic)
                    .key("AWS_BEARER_TOKEN_BEDROCK")
                    .base("https://bedrock-runtime.{region}.amazonaws.com/anthropic")
                    .region("us-east-1")
                    .model("global.anthropic.claude-opus-5-5"),
            ),
            (
                "bedrock-openai",
                Service::new("Bedrock (OpenAI API)", Chat)
                    .key("AWS_BEARER_TOKEN_BEDROCK")
                    .base("https://bedrock-runtime.{region}.amazonaws.com/openai/v1")
                    .region("us-east-1")
                    .model("openai.gpt-oss-120b-1:0"),
            ),
            // Azure names a model by the deployment the person made of it, so the model is asked for ("deployment")
            // and the preset's is only the name offered first. Each key variable is the one its vendor's SDK reads.
            (
                "azure",
                Service::new("Azure OpenAI", Responses)
                    .key("AZURE_OPENAI_API_KEY")
                    .base("https://{resource}.openai.azure.com/openai/v1")
                    .model(DEFAULT_MODEL)
                    .deployment(),
            ),
            (
                "azure-claude",
                Service::new("Azure Foundry Claude", Anthropic)
                    .key("ANTHROPIC_FOUNDRY_API_KEY")
                    .base("https://{resource}.services.ai.azure.com/anthropic")
                    .model("claude-opus-5-5")
                    .deployment(),
            ),
            // Vertex AI signs requests with the person's Google Cloud sign-in instead of a key (auth "google"), in
            // their project; the global location, which Google recommends for its newest models, so the project is
            // all that is asked.
            (
                "vertex",
                Service::new("Google Vertex AI", Chat)
                    .auth("google")
                    .base("https://aiplatform.googleapis.com/v1/projects/{project}/locations/global/endpoints/openapi")
                    .model("google/gemini-4-neon"),
            ),
            (
                "vertex-claude",
                Service::new("Vertex AI Claude", Anthropic)
                    .auth("google")
                    .base("https://aiplatform.googleapis.com/v1/projects/{project}/locations/global")
                    .model("claude-opus-5-5"),
            ),
        ]
    })
}

/// One built-in service by id.
pub fn service(name: &str) -> Option<&'static Service> {
    services().iter().find(|(id, _)| *id == name).map(|(_, spec)| spec)
}

/// What a preset's address leaves open (`{region}`), filled in at sign-in: the pattern a value must match, so that no
/// value can move the address to another host, and how one is described.
pub fn places() -> &'static [(&'static str, &'static str, &'static str)] {
    &[
        (
            "region",
            r"[a-z]{2}(?:-[a-z]+)+-\d{1,2}",
            "a region name like us-east-1",
        ),
        (
            "resource",
            r"[a-z0-9](?:[a-z0-9-]{0,62}[a-z0-9])?",
            "a resource name like my-resource",
        ),
        (
            "project",
            r"[a-z][a-z0-9-]{4,28}[a-z0-9]",
            "a Google Cloud project ID like my-project",
        ),
    ]
}

/// What `service`'s address leaves open, each with the value offered first: a region or a project from the setting
/// the vendor's own tools read, else the preset's; nothing for a resource, whose name only the person knows.
pub fn service_places(service: &str) -> BTreeMap<String, String> {
    let mut places = BTreeMap::new();
    let Some(spec) = self::service(service) else {
        return places;
    };
    let template = spec.api_base.unwrap_or("");
    for caps in place_token_re().captures_iter(template) {
        let place_name = caps[1].to_string();
        let names: &[&str] = match place_name.as_str() {
            "region" => &["AWS_REGION", "AWS_DEFAULT_REGION"],
            "project" => &["GOOGLE_CLOUD_PROJECT", "CLOUDSDK_CORE_PROJECT", "GCLOUD_PROJECT"],
            _ => &[],
        };
        let full = place_regex(&place_name);
        let mut value = String::new();
        for name in names {
            let raw = std::env::var(name).unwrap_or_default();
            let trimmed = raw.trim();
            if full.is_some_and(|r| r.is_match(trimmed)) {
                value = trimmed.to_string();
                break;
            }
        }
        if value.is_empty() {
            value = match place_name.as_str() {
                "region" => spec.region.unwrap_or("").to_string(),
                _ => String::new(),
            };
        }
        places.insert(place_name, value);
    }
    places
}

/// What `service`'s address is for `places` (each filled in, or the offered value), plus the preset's key variable,
/// model and sign-in. An error names what is wrong with a place.
pub fn service_settings(
    service: &str,
    places: &BTreeMap<String, String>,
    model: Option<&str>,
) -> std::result::Result<Map<String, Value>, String> {
    let mut out = Map::new();
    let Some(spec) = self::service(service) else {
        return Ok(out);
    };
    let Some(template) = spec.api_base else {
        return Ok(out);
    };
    let mut base = template.to_string();
    let offered = service_places(service);
    for (place, default) in &offered {
        let value = places
            .get(place)
            .filter(|v| !v.is_empty())
            .cloned()
            .unwrap_or_else(|| default.clone());
        let value = value.trim().to_string();
        if let Some(problem) = place_problem(place, &value) {
            return Err(problem);
        }
        base = base.replace(&format!("{{{place}}}"), &value);
    }
    out.insert("api_base".into(), Value::from(base));
    if let Some(env) = spec.api_key_env {
        out.insert("api_key_env".into(), Value::from(env));
    }
    if let Some(auth) = spec.auth {
        out.insert("auth".into(), Value::from(auth));
    }
    let model = match model {
        Some(model) if !model.is_empty() => Some(model.to_string()),
        _ => spec.model.map(str::to_string),
    };
    if let Some(model) = model {
        out.insert("model".into(), Value::from(model));
    }
    Ok(out)
}

fn place_token_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"\{(\w+)\}").expect("valid regex"))
}

fn place_regex(name: &str) -> Option<&'static regex::Regex> {
    static PLACE_REGEXES: OnceLock<Vec<(&'static str, regex::Regex)>> = OnceLock::new();
    let table = PLACE_REGEXES.get_or_init(|| {
        places()
            .iter()
            .filter_map(|(id, pattern, _)| regex::Regex::new(&format!("^(?:{pattern})$")).ok().map(|re| (*id, re)))
            .collect()
    });
    table.iter().find(|(id, _)| *id == name).map(|(_, re)| re)
}

/// What is wrong with `value` for an address's `place`, in words for the person; `None` when nothing is.
pub fn place_problem(place: &str, value: &str) -> Option<String> {
    let (_, what) = self::place(place)?;
    if value.is_empty() {
        return Some(format!("Enter {what}."));
    }
    let re = place_regex(place)?;
    if re.is_match(value) {
        None
    } else {
        Some(format!("{} is not {what}.", python_repr(value)))
    }
}

/// Python's `repr` for the simple strings Drakon formats into messages.
pub fn python_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::new();
    out.push(quote);
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// The preset an address belongs to, in whichever region it names; `None` for an address of the person's own.
pub fn service_of(provider: &str, api_base: &str) -> Option<&'static str> {
    static SERVICE_REGEXES: OnceLock<Vec<(&'static str, ProviderKind, regex::Regex)>> = OnceLock::new();
    let compiled = SERVICE_REGEXES.get_or_init(|| {
        services()
            .iter()
            .filter_map(|(name, spec)| {
                let own = spec
                    .api_base
                    .map(str::to_string)
                    .unwrap_or_else(|| providers::get(spec.provider).api_base.to_string());
                let own = own.trim_end_matches('/');
                let mut pattern = regex::escape(own);
                for (place, allowed, _) in places() {
                    pattern = pattern.replace(&regex::escape(&format!("{{{place}}}")), allowed);
                }
                regex::Regex::new(&format!("^(?:{pattern})$"))
                    .ok()
                    .map(|re| (*name, spec.provider, re))
            })
            .collect()
    });
    let base = api_base.trim_end_matches('/');
    compiled
        .iter()
        .find(|(_, kind, re)| kind.as_str() == provider && re.is_match(base))
        .map(|(name, _, _)| *name)
}

/// The pattern and the description of one place, or `None` for an unknown place.
pub fn place(name: &str) -> Option<(&'static str, &'static str)> {
    places()
        .iter()
        .find(|(id, _, _)| *id == name)
        .map(|(_, pattern, what)| (*pattern, *what))
}

/// Context windows reported by `GET /v1/models` on the ChatGPT plan (2026-10-11); the cache in models.json is
/// preferred. Kept as a table so a session without a cached model list still knows its window.
pub fn context_windows() -> &'static [(&'static str, u64)] {
    &[
        ("gpt-6.2-astra", 1_050_000),
        ("gpt-6.2-sol", 1_050_000),
        ("gpt-6.1-terra", 1_050_000),
        ("gpt-6.1-sol", 500_000),
        ("gpt-6-astra", 272_000),
        ("gpt-6-sol", 272_000),
        ("gpt-6-luna", 272_000),
        ("gpt-5.6-sol", 272_000),
        ("gpt-5.6-terra", 272_000),
        ("gpt-5.6-luna", 272_000),
        // Anthropic documented model context windows, 2026-11
        ("claude-fable-5-2", 1_000_000),
        ("claude-fable-5-1", 1_000_000),
        ("claude-fable-5", 1_000_000),
        ("claude-opus-5-6", 1_000_000),
        ("claude-opus-5-5", 1_000_000),
        ("claude-opus-5", 1_000_000),
        ("claude-opus-4-8", 1_000_000),
        ("claude-opus-4-7", 1_000_000),
        ("claude-opus-4-6", 1_000_000),
        ("claude-sonnet-4-6", 1_000_000),
        ("claude-sonnet-5-6", 1_000_000),
        ("claude-sonnet-5-5", 1_000_000),
        ("claude-sonnet-5", 1_000_000),
        ("claude-haiku-5-5", 1_000_000),
        ("claude-haiku-4-5", 200_000),
        ("claude-sonnet-4-5", 200_000),
        ("claude-opus-4-5", 200_000),
        // Mainstream third-party models when GET /models omits a context window.
        ("gemini-4-neon", 1_048_576),
        ("gemini-4-hydrogen", 1_048_576),
        ("gemini-4-carbon", 1_048_576),
        ("gemini-4-argon", 1_048_576),
        ("gemini-3.8-flash", 1_048_576),
        ("gemini-3.1-pro-preview", 1_048_576),
        ("gemini-2.5-pro", 1_048_576),
        ("gemini-2.5-flash", 1_048_576),
        ("deepseek-v4-pro", 1_048_576),
        ("deepseek-v4.1-flash", 1_048_576),
        ("deepseek-v4-flash", 1_048_576),
        ("deepseek-chat", 128_000),
        ("deepseek-reasoner", 128_000),
        ("kimi-k3.1-pro", 1_048_576),
        ("kimi-k3", 1_048_576),
        ("kimi-k2.7-code", 262_144),
        ("kimi-k2.6", 262_144),
        ("qwen4-max", 1_000_000),
        ("qwen3.8-max", 1_000_000),
        ("qwen3.8-flash", 1_000_000),
        ("glm-5.3", 1_048_576),
        ("glm-5.3-flash", 1_048_576),
        ("glm-5", 200_000),
        ("glm-4.7", 200_000),
        ("MiniMax-M3", 1_000_000),
        ("MiniMax-M3.1-Flash", 1_048_576),
        ("minimax-m3", 1_000_000),
        ("minimax-m3.1-flash", 1_048_576),
        ("mistral-large-4", 1_048_576),
        ("mistral-large-4-0", 1_048_576),
        ("devstral-2512", 262_144),
        ("gpt-oss-120b", 131_072),
        ("grok-4.7", 500_000),
        ("grok-4.6", 500_000),
        ("grok-4.5", 500_000),
        ("grok-4", 256_000),
    ]
}

/// The model's own name without a gateway or provider prefix (`gw-gpt-6-astra` -> `gpt-6-astra`).
pub fn base_model(model: &str) -> String {
    let name = model.split('@').next().unwrap_or("");
    let slug = name.rsplit('/').next().unwrap_or(name);
    let slug = slug.split(':').next().unwrap_or(slug);
    let low = slug.to_lowercase();
    for family in [
        "claude-",
        "gemini-",
        "deepseek-",
        "kimi-",
        "qwen",
        "glm-",
        "minimax-",
        "grok-",
    ] {
        if let Some(i) = low.find(family) {
            return low[i..].to_string();
        }
    }
    let mut best: Option<&str> = None;
    for &(key, _) in context_windows() {
        if low.ends_with(&format!("-{key}")) && best.map(|b| key.len() > b.len()).unwrap_or(true) {
            best = Some(key);
        }
    }
    best.map(str::to_string).unwrap_or(slug.to_string())
}

/// `$DRAKON_HOME/sessions`.
pub fn sessions_dir() -> PathBuf {
    crate::home::drakon_home().join("sessions")
}

/// `$DRAKON_HOME/config.json`.
pub fn settings_path() -> PathBuf {
    crate::home::drakon_home().join("config.json")
}

/// `config.json` is there but cannot be used; the message says where and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsError(pub String);

impl std::fmt::Display for SettingsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SettingsError {}

/// Where a JSON parse gave up, as Python's `json` reports it.
fn json_error_place(text: &str, err: &serde_json::Error) -> (usize, usize, String) {
    let line = err.line();
    let column = err.column();
    let message = match err.classify() {
        serde_json::error::Category::Eof => "Expecting value".to_string(),
        _ => {
            // The offending character, when the error points at one.
            let offset = text
                .lines()
                .take(line.saturating_sub(1))
                .map(|l| l.chars().count() + 1)
                .sum::<usize>()
                + column.saturating_sub(1);
            match text.chars().nth(offset) {
                Some(c) => format!("Expecting value: {c:?}"),
                None => "Expecting value".to_string(),
            }
        }
    };
    (line, column, message)
}

/// The person's settings; `{}` when there is no file. A file that is not a JSON object is a `SettingsError`, so that
/// nothing goes on as if the settings were the defaults (and nothing writes over what is in the file).
pub fn read_settings() -> std::result::Result<Map<String, Value>, SettingsError> {
    let path = settings_path();
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(err) => return Err(SettingsError(format!("{path:?} cannot be read ({err})."))),
    };
    let data: Value = serde_json::from_str(&text).map_err(|err| {
        let (line, column, message) = json_error_place(&text, &err);
        SettingsError(format!(
            "{path:?} is not valid JSON (line {line}, column {column}: {message}). Fix it, or move the file away to \
             start from the defaults."
        ))
    })?;
    let Value::Object(data) = data else {
        let kind = match data {
            Value::Array(_) => "list",
            Value::String(_) => "str",
            Value::Number(_) => "int",
            Value::Bool(_) => "bool",
            _ => "NoneType",
        };
        return Err(SettingsError(format!(
            "{path:?} must hold a JSON object ({{...}}), not {kind}. Fix it, or move the file away to start from the \
             defaults."
        )));
    };
    if let Err(err) = crate::connections::validate_compaction(data.get("compaction")) {
        return Err(SettingsError(format!("{path:?}: {err}")));
    }
    Ok(data)
}

/// The settings, or `{}` when the file cannot be used: the command line refuses to start with such a file, so this only
/// happens when it breaks while a session is open.
pub fn load_settings() -> Map<String, Value> {
    read_settings().unwrap_or_default()
}

/// The "gateway" setting: one service that serves GPT through the Responses API and Claude through the Messages API
/// with one key (such as LiteLLM), e.g. `{"api_base": "http://127.0.0.1:4000/v1", "api_key_env": "..."}`. With it,
/// the model's name picks the API, for new sessions and for `/model`.
pub fn gateway() -> Option<Map<String, Value>> {
    let gw = load_settings().get("gateway").cloned()?;
    let obj = gw.as_object()?;
    let base = obj.get("api_base")?;
    if base.is_truthy() {
        Some(obj.clone())
    } else {
        None
    }
}

/// Python truthiness of an optional JSON value (`None` and missing are false).
pub fn truthy(value: Option<&Value>) -> bool {
    crate::home::Truthy::is_truthy(&value)
}

/// Provider settings for `model` through the gateway: Claude models (a name containing "claude-") take the Messages
/// API at the base without `/v1` (the SDK adds it), or at `gw["anthropic_api_base"]`; Gemini models (a name containing
/// "gemini-") Chat Completions at the base, since some gateways serve them only there; the rest the Responses API.
/// `gw["accounts"]` (prefix -> account) goes along: the runtime pins those models to that account.
pub fn gateway_route(model: &str, gw: &Map<String, Value>) -> Map<String, Value> {
    let base = gw
        .get("api_base")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim_end_matches('/')
        .to_string();
    let mut route = Map::new();
    if let Some(env) = gw.get("api_key_env") {
        route.insert("api_key_env".into(), env.clone());
    } else {
        route.insert("api_key_env".into(), Value::Null);
    }
    route.insert("auth".into(), Value::from("api_key"));
    route.insert("accounts".into(), gw.get("accounts").cloned().unwrap_or(Value::Null));
    let mut out = Map::new();
    if model.contains("claude-") {
        out.insert("provider".into(), Value::from(ProviderKind::Anthropic.as_str()));
        out.extend(route);
        let anthropic = gw.get("anthropic_api_base").cloned().filter(|v| v.is_truthy());
        let base = match anthropic {
            Some(v) => v,
            None => Value::from(base.strip_suffix("/v1").unwrap_or(&base).to_string()),
        };
        out.insert("api_base".into(), base);
        return out;
    }
    if model.contains("gemini-") {
        out.insert("provider".into(), Value::from(ProviderKind::Chat.as_str()));
        out.insert("api_base".into(), Value::from(base));
        out.extend(route);
        return out;
    }
    out.insert("provider".into(), Value::from(ProviderKind::Responses.as_str()));
    out.insert("api_base".into(), Value::from(base));
    out.extend(route);
    out
}

/// Serialize `config.json` / `models.json` read-modify-write across concurrent CLI and Web processes.
pub fn settings_lock() -> std::io::Result<FileLock> {
    let home = private_home()?;
    FileLock::exclusive(&home.join("config.lock"))
}

/// `write_settings` through a temporary file, so that an interrupted write leaves the old settings.
pub fn write_settings(data: &Map<String, Value>) -> std::io::Result<()> {
    atomic_write_json(&settings_path(), &Value::Object(data.clone()))
}

/// The settings a provider address decides (a re-export for callers that keep the list by name).
pub fn provider_settings() -> &'static [&'static str] {
    &PROVIDER_SETTINGS
}

/// `Path.expanduser()` for the cases that matter here: `~` and `~/...`.
pub fn expand_user_path(raw: &str) -> PathBuf {
    crate::inputs::expand_user(raw)
}

/// The settings that describe a connection.
pub fn connection_settings() -> &'static [&'static str] {
    &[
        "provider",
        "gateway",
        "reasoning_effort",
        "model",
        "api_base",
        "auth",
        "api_key_env",
        "request_extra",
        "context_window",
        "max_output_tokens",
        "image_max_bytes",
        "model_options",
        "service_tier",
    ]
}

/// Keep the active profile in step with older CLI and Advanced settings writers.
pub fn sync_connection(data: &mut Map<String, Value>) {
    let cid = data
        .get("active_connection")
        .and_then(Value::as_str)
        .filter(|c| !c.is_empty())
        .map(str::to_string);
    let Some(cid) = cid else { return };
    let mut config = Map::new();
    for key in connection_settings() {
        if let Some(value) = data.get(*key) {
            config.insert((*key).to_string(), value.clone());
        }
    }
    let Some(profiles) = data.get_mut("connections").and_then(Value::as_object_mut) else {
        return;
    };
    let Some(profile) = profiles.get_mut(&cid).and_then(Value::as_object_mut) else {
        return;
    };
    profile.insert("config".into(), Value::Object(config));
}

/// Set one key. Fails with a `SettingsError` rather than replace a file it could not read.
pub fn save_setting(key: &str, value: Value) -> std::result::Result<(), SettingsErrorOrIo> {
    let _lock = settings_lock().map_err(SettingsErrorOrIo::Io)?;
    let mut data = read_settings().map_err(SettingsErrorOrIo::Settings)?;
    data.insert(key.to_string(), value);
    sync_connection(&mut data);
    write_settings(&data).map_err(SettingsErrorOrIo::Io)
}

/// A session's own settings write: it changes nothing when the session no longer describes the active connection.
pub fn save_session_setting(
    config: &Map<String, Value>,
    key: &str,
    value: Value,
) -> std::result::Result<(), SettingsErrorOrIo> {
    let _lock = settings_lock().map_err(SettingsErrorOrIo::Io)?;
    let mut data = read_settings().map_err(SettingsErrorOrIo::Settings)?;
    if let Some(active) = data.get("active_connection").filter(|v| v.is_truthy()) {
        if config.get("connection_id") != Some(active) {
            return Ok(());
        }
    }
    let config_gw = config.get("gateway").unwrap_or(&Value::Null);
    let data_gw = data.get("gateway").unwrap_or(&Value::Null);
    if config_gw != data_gw {
        return Ok(());
    }
    if !truthy(config.get("gateway")) && crate::connections::identity(config) != crate::connections::identity(&data) {
        return Ok(());
    }
    data.insert(key.to_string(), value);
    sync_connection(&mut data);
    write_settings(&data).map_err(SettingsErrorOrIo::Io)
}

/// Either a settings file that could not be read, or a filesystem error.
#[derive(Debug)]
pub enum SettingsErrorOrIo {
    Settings(SettingsError),
    Io(std::io::Error),
}

impl std::fmt::Display for SettingsErrorOrIo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Settings(e) => e.fmt(f),
            Self::Io(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for SettingsErrorOrIo {}

impl From<SettingsErrorOrIo> for CoreError {
    fn from(value: SettingsErrorOrIo) -> Self {
        match value {
            SettingsErrorOrIo::Settings(e) => CoreError::Settings(e.0),
            SettingsErrorOrIo::Io(e) => CoreError::Io(e),
        }
    }
}

// ---- sessions ------------------------------------------------------------------------------------------------------ #

/// `time.strftime("%Y%m%d-%H%M%S")` in local time.
fn stamp() -> String {
    chrono::Local::now().format("%Y%m%d-%H%M%S").to_string()
}

/// What `create` records, besides the session id.
#[derive(Debug, Clone)]
pub struct CreateOptions {
    pub interactive: bool,
    pub overrides: Option<Map<String, Value>>,
    pub project: bool,
    pub worktree: Option<WorktreeRef>,
}

impl Default for CreateOptions {
    /// The Python defaults: a headless session in a project folder.
    fn default() -> Self {
        Self {
            interactive: false,
            overrides: None,
            project: true,
            worktree: None,
        }
    }
}

/// The project a worktree belongs to, and the branch it is on.
#[derive(Debug, Clone, Default)]
pub struct WorktreeRef {
    pub project: PathBuf,
    pub branch: String,
    pub base: String,
}

fn prompt_text() -> String {
    drakon_runtime::DEFAULT_PROMPT.to_string()
}

/// Start a session: its directory, prompt, config and info. `cwd` is the folder it works in (`None` for a session
/// outside any project, whose folder is `workspaces/<id>`).
pub fn create(cwd: Option<PathBuf>, options: CreateOptions) -> Result<PathBuf> {
    let CreateOptions {
        interactive,
        overrides,
        mut project,
        worktree,
    } = options;
    let overrides = overrides.unwrap_or_default();
    let sid = format!("{}-{}", stamp(), &uuid::Uuid::new_v4().simple().to_string()[..6]);
    let home = private_home()?;
    let sessions = home.join("sessions");
    private_dir(&sessions)?;
    let dir = sessions.join(&sid);
    private_dir(&dir)?;
    let mut cwd = match cwd {
        Some(cwd) => cwd,
        None => {
            project = false;
            // Outside the session: trashing its conversation must not remove files a branch still works on.
            let path = home.join("workspaces").join(&sid);
            private_dir(&path)?;
            path.canonicalize().unwrap_or(path)
        }
    };
    if let Ok(resolved) = cwd.canonicalize() {
        cwd = resolved;
    }
    let mut prompt = prompt_text();
    if interactive {
        prompt.push_str(INTERACTIVE_NOTE);
    }
    fs::write(dir.join("prompt.md"), prompt)?;
    let mut config = new_config(&cwd, interactive, &overrides)?;
    // Decided once, when the session starts: a folder the person has not said they trust keeps its AGENTS.md and
    // project skills out of the context, wherever the session was started from. A worktree of a project (its own
    // branch and folder) is trusted as the project's main folder is.
    let trusted_in = worktree
        .as_ref()
        .map(|w| w.project.clone())
        .unwrap_or_else(|| cwd.clone());
    if !config.contains_key("project_instructions") {
        let value = if project {
            trust(&trusted_in) == Some(true)
        } else {
            false
        };
        config.insert("project_instructions".into(), Value::from(value));
    }
    if !project {
        config.insert("workdir".into(), Value::from(cwd.to_string_lossy().to_string()));
        config.insert("project_instructions".into(), Value::from(false));
    }
    atomic_write(
        &dir.join("config.json"),
        format!("{}\n", crate::home::json_indent1(&Value::Object(config))).as_bytes(),
    )?;
    let mut info = Map::new();
    info.insert("id".into(), Value::from(sid.clone()));
    info.insert("cwd".into(), Value::from(cwd.to_string_lossy().to_string()));
    info.insert(
        "project".into(),
        if project {
            Value::from(cwd.to_string_lossy().to_string())
        } else {
            Value::Null
        },
    );
    info.insert(
        "created".into(),
        Value::from(chrono::Local::now().format("%Y-%m-%dT%H:%M:%S%z").to_string()),
    );
    info.insert("interactive".into(), Value::from(interactive));
    if project {
        if let Some(worktree) = &worktree {
            info.insert(
                "project".into(),
                Value::from(worktree.project.to_string_lossy().to_string()),
            );
            info.insert(
                "worktree".into(),
                json!({"branch": worktree.branch, "base": worktree.base}),
            );
        }
    }
    atomic_write(
        &dir.join("session.json"),
        format!("{}\n", crate::home::json_indent1(&Value::Object(info))).as_bytes(),
    )?;
    Ok(dir)
}

/// The selected folder, not the working directory; older sessions were always started in a project.
pub fn project_path(info: &Map<String, Value>) -> Option<String> {
    match info.get("project") {
        Some(Value::String(project)) => Some(project.clone()),
        Some(_) => None,
        None => info.get("cwd").and_then(Value::as_str).map(str::to_string),
    }
}

fn modified(path: &Path) -> f64 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// A session's `session.json`, with what its state and transcript say about it: turns, when it was last updated, when
/// the person last asked something, whether they did, and its title.
pub fn info(dir: &Path) -> Map<String, Value> {
    let Some(Value::Object(data)) = read_json(&dir.join("session.json")) else {
        return Map::new();
    };
    info_from(dir, data)
}

fn info_from(dir: &Path, mut data: Map<String, Value>) -> Map<String, Value> {
    let meta_path = dir.join(".state").join("meta.json");
    let meta: Map<String, Value> = match read_json(&meta_path) {
        Some(Value::Object(meta)) => meta,
        _ => Map::new(),
    };
    data.insert("turns".into(), meta.get("turn").cloned().unwrap_or(Value::from(0)));
    data.insert(
        "updated".into(),
        Value::from(if meta.is_empty() {
            modified(&dir.join("session.json"))
        } else {
            modified(&meta_path)
        }),
    );
    // When the person last sent a message: what lists are ordered by, so a session does not move while it works.
    // A malformed messages.json (including a last record without a numeric time) counts as no messages, as in Python's
    // single try block around reading the last record.
    let (asked, has_messages) = match read_json(&dir.join("messages.json")) {
        Some(Value::Array(records)) => match records.last().and_then(|r| r.get("time")) {
            Some(Value::Number(n)) => match n.as_f64().filter(|t| t.is_finite()) {
                Some(t) => (t, true),
                None => (0.0, false),
            },
            Some(Value::String(s)) => match s.trim().parse::<f64>().ok().filter(|t| t.is_finite()) {
                Some(t) => (t, true),
                None => (0.0, false),
            },
            _ => (0.0, false),
        },
        _ => (0.0, false),
    };
    data.insert("asked".into(), Value::from(asked));
    data.insert("has_messages".into(), Value::from(has_messages));
    if asked == 0.0 {
        let updated = data.get("updated").and_then(Value::as_f64).unwrap_or(0.0);
        data.insert("asked".into(), Value::from(updated));
    }
    if !truthy(data.get("title")) {
        data.insert("title".into(), Value::from(first_user_text(dir)));
    }
    data.insert("path".into(), Value::from(dir.to_string_lossy().to_string()));
    data.insert("meta".into(), Value::Object(meta));
    data
}

/// Read `transcript.json` whether wrapped in `{"items": [...]}` or edited as a bare list; only the object items.
pub fn transcript_items(dir: &Path) -> Vec<Map<String, Value>> {
    let Ok(text) = fs::read_to_string(dir.join("transcript.json")) else {
        return Vec::new();
    };
    let Ok(data) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    let items = match data {
        Value::Object(mut obj) => obj.remove("items").unwrap_or(Value::Null),
        other => other,
    };
    match items {
        Value::Array(items) => items.into_iter().filter_map(|i| i.as_object().cloned()).collect(),
        _ => Vec::new(),
    }
}

/// The person's first words in the session, without the context block that precedes them.
pub fn first_user_text(dir: &Path) -> String {
    for item in transcript_items(dir) {
        if item.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let text = match item.get("content") {
            // Chat Completions keeps a message without images as a bare string, the other APIs as a list of parts.
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(parts)) => parts
                .iter()
                .filter_map(|c| c.get("text").and_then(Value::as_str))
                .collect::<String>(),
            _ => String::new(),
        };
        let text = text.rsplit("</context>").next().unwrap_or("").trim().to_string();
        return if text.is_empty() {
            String::new()
        } else {
            clip_title(text.lines().next().unwrap_or(""))
        };
    }
    String::new()
}

/// A first line too long to be a title, ended at a word with an ellipsis: cut mid-word, it reads as a fault.
pub fn clip_title(line: &str) -> String {
    clip_title_at(line, 80)
}

/// `clip_title` with the limit given.
pub fn clip_title_at(line: &str, limit: usize) -> String {
    if limit == 0 {
        return String::new();
    }
    let chars: Vec<char> = line.chars().collect();
    if chars.len() <= limit {
        return line.to_string();
    }
    let mut cut: String = chars[..limit - 1].iter().collect();
    if let Some(space) = cut.rfind(' ') {
        // Text without spaces (Chinese, a path) is cut where it is.
        if cut[..space].chars().count() > limit / 2 {
            cut.truncate(space);
        }
    }
    format!("{}…", cut.trim_end_matches([' ', ',', ';', ':', '-']))
}

/// Every session the person has sent a message in, or that has run a model call; the one they wrote to last first.
pub fn all_sessions() -> Vec<Map<String, Value>> {
    let root = sessions_dir();
    let Ok(entries) = fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut found: Vec<Map<String, Value>> = entries
        .flatten()
        .filter(|e| e.path().is_dir() && e.path().join("session.json").exists())
        .map(|e| info(&e.path()))
        .filter(|s| {
            let has = |key: &str| s.get(key).map(|v| v.is_truthy()).unwrap_or(false);
            has("turns") || has("has_messages")
        })
        .collect();
    found.sort_by(|a, b| {
        let key = |s: &Map<String, Value>| s.get("asked").and_then(Value::as_f64).unwrap_or(0.0);
        key(b).partial_cmp(&key(a)).unwrap_or(std::cmp::Ordering::Equal)
    });
    found
}

/// The one session whose id starts with `prefix`, if exactly one does.
pub fn find(prefix: &str) -> Option<PathBuf> {
    let root = sessions_dir();
    let entries = fs::read_dir(&root).ok()?;
    let matches: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().starts_with(prefix))
                .unwrap_or(false)
        })
        .collect();
    (matches.len() == 1).then(|| matches[0].clone())
}

/// Sessions started in `cwd` (the interactive ones unless `interactive_only` is false), most recently used first.
pub fn for_cwd(cwd: &Path, interactive_only: bool) -> Vec<Map<String, Value>> {
    let root = sessions_dir();
    let Ok(entries) = fs::read_dir(&root) else {
        return Vec::new();
    };
    let wanted = cwd.to_string_lossy();
    let mut found: Vec<Map<String, Value>> = entries
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            if !path.is_dir() {
                return None;
            }
            let Value::Object(raw) = read_json(&path.join("session.json"))? else {
                return None;
            };
            if raw.get("cwd").and_then(Value::as_str) != Some(wanted.as_ref()) {
                return None;
            }
            if interactive_only && !raw.get("interactive").is_truthy() {
                return None;
            }
            let s = info_from(&path, raw);
            let has = |key: &str| s.get(key).is_truthy();
            (has("turns") || has("has_messages")).then_some(s)
        })
        .collect();
    found.sort_by(|a, b| {
        let key = |s: &Map<String, Value>| s.get("asked").and_then(Value::as_f64).unwrap_or(0.0);
        key(b).partial_cmp(&key(a)).unwrap_or(std::cmp::Ordering::Equal)
    });
    found
}

/// What a fork copies from the session it branches from.
#[derive(Debug, Clone, Default)]
pub struct ForkOptions {
    /// The transcript to keep (the source's whole one when `None`).
    pub items: Option<Vec<Value>>,
    /// The message records to keep (the source's when `None`).
    pub messages: Option<Vec<Value>>,
    /// Take back everything from user message number `rewind_users` on, as a rewind does.
    pub rewind_users: Option<i64>,
}

/// A new session in `dir`'s folder holding its conversation: the transcript (or the part of it kept), the journal it
/// is shown from (with a rewind of every message from number `rewind_users` on), the message records, the images and
/// the file snapshots; titled "… (branch)". `dir` is left as it is, and so are the files in the folder: both sessions
/// work on them.
pub fn fork(dir: &Path, options: ForkOptions) -> Result<PathBuf> {
    let ForkOptions {
        items,
        messages,
        rewind_users,
    } = options;
    let source = info(dir);
    let cwd = source
        .get("cwd")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let interactive = source.get("interactive").map(|v| v.is_truthy()).unwrap_or(true);
    let project_dir = project_path(&source);
    let project = project_dir.is_some();
    let worktree = source.get("worktree").and_then(Value::as_object).and_then(|wt| {
        let branch = wt.get("branch").and_then(Value::as_str)?.to_string();
        let base = wt.get("base").and_then(Value::as_str).unwrap_or("").to_string();
        let proj = project_dir.as_deref().map(PathBuf::from).unwrap_or_else(|| cwd.clone());
        Some(WorktreeRef {
            project: proj,
            branch,
            base,
        })
    });
    let new = create(
        Some(cwd.clone()),
        CreateOptions {
            interactive,
            project,
            worktree: worktree.clone(),
            ..Default::default()
        },
    )?;
    if worktree.is_none() {
        if let Some(proj) = project_dir.as_deref() {
            if let Some(Value::Object(mut created_info)) = read_json(&new.join("session.json")) {
                if created_info.get("project").and_then(Value::as_str) != Some(proj)
                    && source.get("project").and_then(Value::as_str) == Some(proj)
                {
                    created_info.insert("project".into(), Value::from(proj));
                    atomic_write(
                        &new.join("session.json"),
                        format!("{}\n", crate::home::json_indent1(&Value::Object(created_info))).as_bytes(),
                    )?;
                }
            }
        }
    }
    for name in ["config.json", "prompt.md", "snapshots.json"] {
        if dir.join(name).exists() {
            fs::copy(dir.join(name), new.join(name))?;
        }
    }
    for name in ["images", crate::attachments::IMAGE_DIRECTORY, "snapshots.git"] {
        if dir.join(name).is_dir() {
            copy_tree(&dir.join(name), &new.join(name))?;
        }
    }
    private_dir(&new.join("log"))?;
    if dir.join("log").join("journal.jsonl").exists() {
        fs::copy(
            dir.join("log").join("journal.jsonl"),
            new.join("log").join("journal.jsonl"),
        )?;
    }
    let meta_path = dir.join(".state").join("meta.json");
    let mut meta: Map<String, Value> = match read_json(&meta_path) {
        Some(Value::Object(m)) => m,
        _ => Map::new(),
    };
    if let Some(users) = rewind_users {
        // What came after, taken back as a rewind takes it back.
        use std::io::Write;
        let mut journal = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(new.join("log").join("journal.jsonl"))?;
        let turn = meta.get("turn").and_then(Value::as_i64).unwrap_or(0);
        let ts = (epoch_secs() * 1000.0).round() / 1000.0;
        // Python's json.dumps spacing, so a reader of the journal (either implementation) reads it the same.
        writeln!(
            journal,
            "{{\"ts\": {}, \"turn\": {turn}, \"kind\": \"rewind\", \"users\": {users}}}",
            serde_json::to_string(&ts).unwrap_or_default()
        )?;
    }
    let messages = match messages {
        Some(messages) => messages,
        None => match read_json(&dir.join("messages.json")) {
            Some(Value::Array(m)) => m,
            _ => Vec::new(),
        },
    };
    atomic_write_json(&new.join("messages.json"), &Value::Array(messages))?;
    private_dir(&new.join(".state"))?;
    // The transcript, as Agent.save_transcript writes it: the items, the hash of the bytes, the last good copy.
    let items = match items {
        Some(items) => items,
        None => transcript_items(dir).into_iter().map(Value::Object).collect(),
    };
    let transcript = json!({"items": items});
    let mut text = crate::home::json_indent1(&transcript);
    text.push('\n');
    atomic_write(&new.join("transcript.json"), text.as_bytes())?;
    let digest = crate::inputs::sha256_hex(text.as_bytes());
    meta.insert("status".into(), Value::from("idle"));
    meta.insert("finish_summary".into(), Value::Null);
    meta.insert("transcript_sha".into(), Value::from(digest));
    atomic_write_json(&new.join(".state").join("meta.json"), &Value::Object(meta))?;
    fs::copy(
        new.join("transcript.json"),
        new.join(".state").join("transcript.last_good.json"),
    )?;
    let title = source
        .get("title")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .unwrap_or("Untitled");
    let title = if title.ends_with("(branch)") {
        title.to_string()
    } else {
        format!("{title} (branch)")
    };
    set_title(&new, &title)?;
    Ok(new)
}

fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    private_dir(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            continue;
        }
        let target = to.join(entry.file_name());
        if ft.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else if ft.is_file() {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

/// Take a session out of every list by moving it to `trash/` under Drakon's home (as the web's delete does): not
/// deleted, so a mistake can be undone by moving it back. Refused while a turn runs in it elsewhere.
pub fn trash(dir: &Path) -> Result<PathBuf> {
    let _lock = lock_session(dir)?;
    move_to_trash(dir)
}

/// Held while a session is idle: its folder may move or be removed until the guard is dropped.
#[derive(Debug)]
pub struct SessionLock {
    file: fs::File,
}

impl Drop for SessionLock {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.file);
    }
}

/// Ensure `dir` is a real, direct child session directory inside `sessions_dir()`, never `sessions_dir()` itself,
/// a path outside it, a nested subdirectory, or a symlink.
fn checked_session_dir(dir: &Path) -> Result<PathBuf> {
    let root = sessions_dir();
    let resolved = safepath::check_within(&root, dir, false).map_err(|err| match err {
        safepath::SafeError::Io(err) => CoreError::Io(err),
        safepath::SafeError::OutsideRoot(message) => CoreError::Other(message),
    })?;
    let canon_root = fs::canonicalize(&root).map_err(CoreError::Io)?;
    if resolved.parent() != Some(canon_root.as_path()) {
        return Err(CoreError::Other(format!(
            "{} is not a session directory under {}",
            dir.display(),
            root.display()
        )));
    }
    let meta = fs::symlink_metadata(&resolved).map_err(CoreError::Io)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(CoreError::Other(format!(
            "{} is a link or not a directory",
            resolved.display()
        )));
    }
    Ok(resolved)
}

/// Keep a session idle until its directory has moved or been removed. A session that never ran has no lock yet;
/// it is created only inside the managed session folder, through real directories and without following a link.
pub fn lock_session(dir: &Path) -> Result<SessionLock> {
    // Its parent is the sessions folder with links resolved: Drakon's home may be reached through one.
    let session_dir = checked_session_dir(dir)?;
    let root = session_dir.parent().unwrap_or(&session_dir);
    let lock = safepath::check_within(root, &session_dir.join(".state").join("session.lock"), false).map_err(
        |err| match err {
            safepath::SafeError::Io(err) => CoreError::Io(err),
            safepath::SafeError::OutsideRoot(message) => CoreError::Other(message),
        },
    )?;
    if let Some(parent) = lock.parent() {
        match fs::create_dir(parent) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(CoreError::Io(err)),
        }
    }
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(safepath::O_NOFOLLOW);
    }
    let file = options.open(&lock).map_err(CoreError::Io)?;
    fs2::FileExt::try_lock_exclusive(&file).map_err(|_| {
        CoreError::Other("the model is working in that session in another Drakon; stop it there first".to_string())
    })?;
    Ok(SessionLock { file })
}

/// Move the session to the trash while its caller already holds `lock_session`.
pub fn move_to_trash(dir: &Path) -> Result<PathBuf> {
    let dir = checked_session_dir(dir)?;
    let name = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let home = private_home()?;
    let mut target = home.join("trash").join(&name);
    if let Some(parent) = target.parent() {
        private_dir(parent)?;
    }
    if crate::home::lexists(&target) {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        target = target.with_file_name(format!("{name}-{stamp}"));
    }
    // Write the timestamp before the session becomes visible to gc.
    let _ = fs::write(dir.join(TRASHED_AT), b"");
    fs::rename(&dir, &target)?;
    Ok(target)
}

/// Whether a session's lock is held by a running turn elsewhere (a shared probe of `folder/.state/session.lock`).
pub fn locked(dir: &Path) -> bool {
    // Probed the way the Python workbench does: a shared lock that does not wait, on an existing file only (probing
    // must not create the lock file or its folder). A missing file means no turn; a held exclusive lock is why the
    // probe fails.
    let path = dir.join(".state").join("session.lock");
    if !path.is_file() {
        return false;
    }
    match FileLock::try_shared(&path) {
        Ok(lock) => {
            drop(lock);
            false
        }
        Err(_) => true,
    }
}

/// Name a session.
pub fn set_title(dir: &Path, title: &str) -> Result<()> {
    let path = dir.join("session.json");
    let Some(Value::Object(mut data)) = read_json(&path) else {
        return Err(CoreError::NotFound(format!("{}", path.display())));
    };
    data.insert("title".into(), Value::from(title));
    atomic_write_json(&path, &Value::Object(data))?;
    Ok(())
}

/// The prompt a small call uses to name a conversation.
pub const TITLE_PROMPT: &str = "You name conversations. Given the start of one, reply with a title for it and nothing \
else: at most six words, in the language the person writes in, without quotes, Markdown or a full stop. Do not call a \
tool.";

/// Whether sessions are named automatically (`session_titles` setting, "auto" unless "off").
pub fn auto_titles() -> bool {
    load_settings().get("session_titles").and_then(Value::as_str) != Some("off")
}

/// The `title`/`标题` label's rest on a line after its colon, matched without pairing lowercased byte offsets
/// with the original text (lowercasing can change a character's UTF-8 length).
fn title_label_rest(line: &str) -> Option<&str> {
    let rest = strip_ascii_prefix_ci(line, "title").or_else(|| line.strip_prefix("标题"))?;
    let rest = rest.trim_start();
    rest.strip_prefix(':')
        .or_else(|| rest.strip_prefix('：'))
        .map(str::trim)
}

fn strip_ascii_prefix_ci<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.as_bytes().get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix.as_bytes())
        .then(|| &text[prefix.len()..])
}

/// A model's reply as a session title: its first non-empty line without Markdown wrapping, a label or a final stop.
pub fn clean_title(reply: &str) -> String {
    let mut line = reply
        .trim()
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .to_string();
    // **Title: "x"**: the wrapping, the label, the wrapping again (which is why it goes twice).
    let wrapping = |c: char| "*_`\"'“”‘’「」『』".contains(c);
    let finish = |text: &str| text.trim_end_matches(['.', '。', '!', '！']).trim().to_string();
    for _ in 0..2 {
        let without_hash = line.trim().trim_start_matches('#').trim().to_string();
        line = without_hash.trim_matches(wrapping).trim().to_string();
        if let Some(after) = title_label_rest(&line).map(finish) {
            line = after;
        }
    }
    let line = finish(&line);
    line.chars().take(80).collect()
}

/// A JSON value as Python prints it in an f-string (`None`, `True`, `1.5`, `x`).
pub fn display_value(value: &Value) -> String {
    match value {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// `1234567` -> `1,234,567`.
pub fn thousands(n: i64) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    if n < 0 {
        format!("-{out}")
    } else {
        out
    }
}

// ---- the first message's context ---------------------------------------------------------------------------------- #

/// The repository root a folder is in, if any (5s at most, nothing from the repository run).
pub fn git_root(cwd: &Path) -> Option<PathBuf> {
    git_root_with_git(cwd, Path::new("git"), Duration::from_secs(5))
}

fn git_root_with_git(cwd: &Path, git: &Path, timeout: Duration) -> Option<PathBuf> {
    let mut command = Command::new(git);
    command
        .args(["-c", "core.fsmonitor=false", "rev-parse", "--show-toplevel"])
        .current_dir(cwd);
    // The repository is untrusted: never let it run a configured command or wait on a credentials prompt.
    crate::process::strip_git_env(&mut command);
    command.env("GIT_TERMINAL_PROMPT", "0");
    let ran = crate::process::run(command, timeout).ok()?;
    let text = ran.out().trim().to_string();
    (ran.success() && !text.is_empty()).then(|| PathBuf::from(text))
}

/// What a trust decision is recorded for: the repository a folder is in, or the folder itself.
pub fn project_key(cwd: &Path) -> String {
    let resolved = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    git_root(&resolved).unwrap_or(resolved).to_string_lossy().into_owned()
}

/// `True` or `False` once the person has said whether they trust this folder (`projects` in config.json), else `None`.
pub fn trust(cwd: &Path) -> Option<bool> {
    let projects = load_settings().get("projects").cloned()?;
    let level = projects.as_object()?.get(&project_key(cwd))?.as_str()?.to_string();
    // A value edited by hand into something else is asked about again, rather than stopping every session.
    match level.as_str() {
        "trusted" => Some(true),
        "untrusted" => Some(false),
        _ => None,
    }
}

/// Record the person's answer for a folder.
pub fn set_trust(cwd: &Path, trusted: bool) -> std::result::Result<(), SettingsErrorOrIo> {
    let _lock = settings_lock().map_err(SettingsErrorOrIo::Io)?;
    let mut data = read_settings().map_err(SettingsErrorOrIo::Settings)?;
    let mut projects = match data.get("projects") {
        Some(Value::Object(p)) => p.clone(),
        _ => Map::new(),
    };
    projects.insert(
        project_key(cwd),
        Value::from(if trusted { "trusted" } else { "untrusted" }),
    );
    data.insert("projects".into(), Value::Object(projects));
    write_settings(&data).map_err(SettingsErrorOrIo::Io)
}

/// AGENTS.md (or a configured fallback such as CLAUDE.md) from the repository root down to cwd, outermost first.
pub fn project_files(cwd: &Path) -> Vec<PathBuf> {
    let canonical = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    let root = git_root(&canonical);
    project_files_with_root(&canonical, root.as_deref())
}

fn project_files_with_root(cwd: &Path, repo_root: Option<&Path>) -> Vec<PathBuf> {
    let cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    let root = repo_root.map(Path::to_path_buf).unwrap_or_else(|| cwd.clone());
    let mut dirs: Vec<PathBuf> = vec![cwd.clone()];
    dirs.extend(
        cwd.ancestors()
            .skip(1)
            .filter(|p| *p == root || p.starts_with(&root))
            .map(Path::to_path_buf),
    );
    let settings = load_settings();
    let fallbacks: Vec<&str> = match settings.get("instruction_fallbacks").and_then(Value::as_array) {
        Some(items) => items.iter().filter_map(Value::as_str).collect(),
        None => INSTRUCTION_FALLBACKS.to_vec(),
    };
    let mut names: Vec<&str> = vec!["AGENTS.md"];
    for name in fallbacks {
        // Plain, visible file names only: no separators, `.`/`..`, hidden names or absolute paths.
        if name.is_empty() || name.contains(['/', '\\']) || name.starts_with('.') || names.contains(&name) {
            continue;
        }
        names.push(name);
    }
    let mut found = Vec::new();
    for d in dirs.iter().rev() {
        for name in &names {
            let path = d.join(name);
            if path.is_file() {
                found.push(path);
                break;
            }
        }
    }
    found
}

/// The environment note: where the commands run, on what, and since when.
pub fn environment(cwd: &Path) -> String {
    let root = git_root(cwd);
    environment_with_root(cwd, root.as_deref())
}

fn environment_with_root(cwd: &Path, repo_root: Option<&Path>) -> String {
    let os_name = if cfg!(target_os = "macos") {
        format!("macOS {}", mac_version().unwrap_or_default())
    } else {
        format!("{} {}", std::env::consts::OS, uname_release())
    };
    let shell = std::env::var("SHELL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "sh".into());
    let shell = Path::new(&shell)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or(shell);
    let mut lines = vec![
        format!("cwd: {}", cwd.display()),
        format!("os: {os_name} ({})", std::env::consts::ARCH),
        format!("shell: {shell} (commands run in bash -lc)"),
        format!("date: {}", chrono::Local::now().format("%Y-%m-%d")),
    ];
    if let Some(root) = repo_root {
        lines.push(format!("git repository: {}", root.display()));
    }
    lines.join("\n")
}

fn mac_version() -> Option<String> {
    let out = Command::new("sw_vers").arg("-productVersion").output().ok()?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn uname_release() -> String {
    let out = Command::new("uname").arg("-r").output();
    match out {
        Ok(out) => String::from_utf8_lossy(&out.stdout).trim().to_string(),
        Err(_) => String::new(),
    }
}

/// The person's own instructions for every session: AGENTS.md in `$DRAKON_HOME`.
pub fn user_file() -> Option<PathBuf> {
    let f = crate::home::drakon_home().join("AGENTS.md");
    f.is_file().then_some(f)
}

/// The `key: value` lines between the two `---` lines that open a SKILL.md; a value may be quoted, or run over
/// indented lines after `>` or `|`. Nothing else of YAML is read: a skill needs its name and description only.
pub fn front_matter(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut lines = text.lines();
    match lines.next() {
        Some(first) if first.trim() == "---" => {}
        _ => return out,
    }
    let mut key: Option<String> = None;
    let mut closed = false;
    for line in lines {
        if line.trim() == "---" {
            closed = true;
            break;
        }
        if let Some(current) = &key {
            if line.starts_with(' ') || line.starts_with('\t') {
                let entry = out.entry(current.clone()).or_default();
                let joined = format!("{} {}", entry.trim(), line.trim());
                *entry = joined.trim().to_string();
                continue;
            }
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.trim().is_empty() || name.trim_start().starts_with('#') {
            continue;
        }
        let key_name = name.trim().to_string();
        let value = value.trim();
        let cleaned = if matches!(value, ">" | "|" | ">-" | "|-") {
            String::new()
        } else {
            value.trim_matches(['"', '\'']).to_string()
        };
        out.insert(key_name.clone(), cleaned);
        key = Some(key_name);
    }
    if closed {
        out
    } else {
        BTreeMap::new()
    }
}

/// Where skills are looked for: the person's own, then (in a folder they trust) the repository's and cwd's. Their own
/// are in `~/.agents/skills`, which other agents read too, and in `~/.drakon/skills`. A Drakon home that is kept
/// somewhere else has nothing beside it.
pub fn skill_dirs(cwd: &Path, project: bool) -> Vec<PathBuf> {
    let repo_root = if project {
        let canonical = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
        git_root(&canonical)
    } else {
        None
    };
    skill_dirs_with_root(cwd, project, repo_root.as_deref())
}

fn skill_dirs_with_root(cwd: &Path, project: bool, repo_root: Option<&Path>) -> Vec<PathBuf> {
    let home = crate::home::drakon_home();
    let mut dirs = Vec::new();
    if home.file_name().is_some_and(|name| name == ".drakon") {
        dirs.push(home.with_file_name(".agents").join("skills"));
    }
    dirs.push(home.join("skills"));
    if project {
        let cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
        let mut bases: Vec<PathBuf> = Vec::new();
        let top = repo_root.map(Path::to_path_buf).unwrap_or_else(|| cwd.clone());
        for base in [top, cwd.clone()] {
            if !bases.contains(&base) {
                bases.push(base);
            }
        }
        for base in bases {
            for own in [".agents", ".drakon"] {
                let dir = base.join(own).join("skills");
                // In the home folder itself they are the person's, named already.
                if !dirs.contains(&dir) {
                    dirs.push(dir);
                }
            }
        }
    }
    dirs
}

/// One skill as the Agent Skills format has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    pub model_invocation: bool,
}

/// Whether a skill may be offered to the model. `disable-model-invocation: true` (or yes) in a SKILL.md's frontmatter
/// keeps it out of the model's context while leaving it available to the person as a slash command.
pub fn model_invocation(value: Option<&str>) -> bool {
    !matches!(value.unwrap_or("").trim().to_lowercase().as_str(), "true" | "yes" | "1")
}

/// Skills as the Agent Skills format has them: a directory with a SKILL.md that opens with a name and a description.
/// One entry per name; a later directory (the project's) replaces an earlier one (the person's).
pub fn skills(cwd: &Path, project: bool) -> Vec<Skill> {
    let repo_root = if project {
        let canonical = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
        git_root(&canonical)
    } else {
        None
    };
    skills_with_root(cwd, project, repo_root.as_deref())
}

pub(crate) fn skills_with_root(cwd: &Path, project: bool, repo_root: Option<&Path>) -> Vec<Skill> {
    let mut found: BTreeMap<String, (Skill, usize)> = BTreeMap::new();
    for (order, root) in skill_dirs_with_root(cwd, project, repo_root).into_iter().enumerate() {
        let Ok(entries) = fs::read_dir(&root) else { continue };
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path().join("SKILL.md"))
            .filter(|p| p.is_file())
            .collect();
        files.sort();
        for f in files {
            let Ok(text) = fs::read_to_string(&f) else { continue };
            let head: String = text.chars().take(8000).collect();
            let meta = front_matter(&head);
            let folder = f
                .parent()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned());
            let name = meta
                .get("name")
                .filter(|n| !n.is_empty())
                .cloned()
                .or(folder)
                .filter(|n| !n.is_empty())
                .unwrap_or_default();
            if name.is_empty() {
                continue;
            }
            let description: String = meta
                .get("description")
                .map(|d| d.split_whitespace().collect::<Vec<_>>().join(" "))
                .unwrap_or_default()
                .chars()
                .take(500)
                .collect();
            let skill = Skill {
                name: name.clone(),
                description,
                path: f.clone(),
                model_invocation: model_invocation(meta.get("disable-model-invocation").map(String::as_str)),
            };
            // A later directory replaces an earlier one of the same name.
            let replace = found.get(&name).map(|(_, seen)| order >= *seen).unwrap_or(true);
            if replace {
                found.insert(name, (skill, order));
            }
        }
    }
    found.into_values().map(|(skill, _)| skill).collect()
}

/// What the first message says about MCP servers: their names, and how bash reaches them.
pub fn mcp_note(names: &[String], command: &str) -> String {
    format!(
        "<mcp_servers>\nMCP servers the person has set up, reached from bash: `{command} tools <server>` lists a \
server's tools, `{command} tools <server> <tool>` shows one with its input schema, and `{command} call <server> \
<tool> '<JSON arguments>'` calls it.\n{}\n</mcp_servers>",
        names.iter().map(|n| format!("- {n}")).collect::<Vec<_>>().join("\n")
    )
}

/// The configured MCP servers: `mcp_servers` in settings that name a command or a URL.
pub fn mcp_servers(settings: &Map<String, Value>) -> BTreeMap<String, Map<String, Value>> {
    let mut out = BTreeMap::new();
    let Some(Value::Object(found)) = settings.get("mcp_servers") else {
        return out;
    };
    for (name, spec) in found {
        let Some(spec) = spec.as_object() else { continue };
        if truthy(spec.get("command")) || truthy(spec.get("url")) {
            out.insert(name.clone(), spec.clone());
        }
    }
    out
}

/// How a command the model runs reaches this Drakon: its binary name on PATH, or this binary quoted.
pub fn own_command() -> String {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("drakon"));
    own_command_in(&exe, std::env::var_os("PATH").as_deref())
}

fn own_command_in(exe: &Path, path_env: Option<&std::ffi::OsStr>) -> String {
    let name = exe
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if !name.is_empty()
        && path_env
            .and_then(|path| {
                std::env::split_paths(path)
                    .map(|dir| dir.join(&name))
                    .find(|candidate| candidate.is_file())
            })
            .is_some_and(|found| found.canonicalize().ok() == exe.canonicalize().ok())
    {
        return shell_quote(&name);
    }
    shell_quote(&exe.to_string_lossy())
}

/// `shlex.quote`.
pub fn shell_quote(text: &str) -> String {
    if !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "@%_-+=:,./".contains(c))
    {
        return text.to_string();
    }
    if text.is_empty() {
        return "''".to_string();
    }
    format!("'{}'", text.replace('\'', r#"'"'"'"#))
}

/// Environment and instructions, sent once at the start of a session as part of the first message: the person's own
/// AGENTS.md, the project's, where the skills are, and which MCP servers there are. `project` is false in a folder
/// the person does not trust, whose AGENTS.md and skills are then left out. Nothing is added for what is not there,
/// so a session without these files starts as it always did.
pub fn context_block(cwd: &Path, max_chars: usize, project: bool, mcp_names: Option<&[String]>) -> String {
    let canonical = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    let repo_root = git_root(&canonical);
    let mut parts: Vec<String> = vec![format!(
        "<environment>\n{}\n</environment>",
        environment_with_root(cwd, repo_root.as_deref())
    )];
    let mut files: Vec<(PathBuf, &str)> = Vec::new();
    if let Some(mine) = user_file() {
        files.push((mine, "user_instructions"));
    }
    if project {
        files.extend(
            project_files_with_root(&canonical, repo_root.as_deref())
                .into_iter()
                .map(|f| (f, "project_instructions")),
        );
    }
    for (f, tag) in files {
        let text = fs::read_to_string(&f).unwrap_or_default();
        let text = if text.chars().count() > max_chars {
            let cut: String = text.chars().take(max_chars).collect();
            format!("{cut}\n…[truncated; full file: {}]", f.display())
        } else {
            text
        };
        parts.push(format!("<{tag} path=\"{}\">\n{}\n</{tag}>", f.display(), text.trim()));
    }
    let listed: Vec<Skill> = skills_with_root(cwd, project, repo_root.as_deref())
        .into_iter()
        .filter(|s| s.model_invocation)
        .collect();
    if !listed.is_empty() {
        let rows = listed
            .iter()
            .map(|s| format!("- {}: {} ({})", s.name, s.description, s.path.display()))
            .collect::<Vec<_>>()
            .join("\n");
        parts.push(format!(
            "<skills>\nInstructions the person keeps for particular kinds of task, one file each. Read a file when \
your task matches its description.\n{rows}\n</skills>"
        ));
    }
    let names: Vec<String> = match mcp_names {
        Some(names) => names.to_vec(),
        None => mcp_servers(&load_settings()).into_keys().collect(),
    };
    if !names.is_empty() {
        parts.push(mcp_note(&names, &format!("{} mcp", own_command())));
    }
    format!("<context>\n{}\n</context>\n\n", parts.join("\n"))
}

/// A duration in whole seconds, as an integer count of seconds.
pub fn secs(duration: Duration) -> u64 {
    duration.as_secs()
}

// ---- config ------------------------------------------------------------------------------------------------------- #

/// The config.json a session started in `cwd` now would get: the settings, the gateway's route, the overrides.
pub fn new_config(cwd: &Path, interactive: bool, overrides: &Map<String, Value>) -> Result<Map<String, Value>> {
    let settings = load_settings();
    let mut gw: Option<Map<String, Value>> = match settings.get("gateway") {
        Some(Value::Object(gw)) if truthy(gw.get("api_base")) => Some(gw.clone()),
        _ => None,
    };
    if truthy(overrides.get("provider")) {
        gw = None;
    }
    let route: Option<Map<String, Value>> = gw.as_ref().map(|gw| {
        let model = overrides
            .get("model")
            .and_then(Value::as_str)
            .or_else(|| settings.get("model").and_then(Value::as_str))
            .unwrap_or(DEFAULT_MODEL)
            .to_string();
        let mut route = Map::new();
        route.insert("model".into(), Value::from(model.clone()));
        route.extend(gateway_route(&model, gw));
        route
    });
    let name = route
        .as_ref()
        .and_then(|r| r.get("provider"))
        .and_then(Value::as_str)
        .or_else(|| overrides.get("provider").and_then(Value::as_str))
        .or_else(|| settings.get("provider").and_then(Value::as_str))
        .unwrap_or(ProviderKind::Responses.as_str())
        .to_string();
    let kind = ProviderKind::parse(&name).unwrap_or(ProviderKind::Responses);
    let prov = providers::get(kind);
    let mut config = Map::new();
    config.insert("provider".into(), Value::from(name.clone()));
    config.insert(
        "model".into(),
        default_models(kind).map(Value::from).unwrap_or(Value::Null),
    );
    config.insert("reasoning_effort".into(), Value::from("low"));
    config.insert("workdir".into(), Value::from(cwd.to_string_lossy().to_string()));
    config.insert("auth".into(), Value::from("auto"));
    config.insert("api_key_env".into(), Value::Null);
    config.insert(
        "retry_budget_s".into(),
        RETRY_BUDGET_S.map(Value::from).unwrap_or(Value::Null),
    );
    if !prov.api_base.is_empty() {
        config.insert("api_base".into(), Value::from(prov.api_base));
    }
    let same = route.is_some()
        || settings
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or(ProviderKind::Responses.as_str())
            == name;
    for (key, value) in &settings {
        if USER_SETTINGS.contains(&key.as_str()) && (same || !PROVIDER_SETTINGS.contains(&key.as_str())) {
            config.insert(key.clone(), value.clone());
        }
    }
    if let Some(route) = route {
        config.extend(route);
    }
    if interactive {
        // No turn cap: the person can interrupt any time.
        config.insert("max_turns".into(), Value::Null);
        config.insert("reasoning_summary".into(), Value::from("auto"));
        // Someone is watching: tell them what is happening unless they said no. Headless runs keep the runtime's off.
        if !config.contains_key("progress_updates") {
            config.insert("progress_updates".into(), Value::from(true));
        }
    }
    config.insert("gateway".into(), gw.clone().map(Value::Object).unwrap_or(Value::Null));
    config.insert(
        "connection_id".into(),
        settings
            .get("active_connection")
            .filter(|v| v.is_truthy())
            .cloned()
            .unwrap_or(Value::from("current")),
    );
    let mut defaults = Map::new();
    for key in [
        "reasoning_effort",
        "context_window",
        "max_output_tokens",
        "image_max_bytes",
        "request_extra",
        "service_tier",
    ] {
        defaults.insert(
            key.into(),
            overrides
                .get(key)
                .or_else(|| config.get(key))
                .cloned()
                .unwrap_or(Value::Null),
        );
    }
    config.insert("model_defaults".into(), Value::Object(defaults));
    let cache = models_cache();
    let empty_models = Map::new();
    let known_models = cache.get("models").and_then(Value::as_object).unwrap_or(&empty_models);
    let model = overrides
        .get("model")
        .and_then(Value::as_str)
        .or_else(|| config.get("model").and_then(Value::as_str))
        .unwrap_or("")
        .to_string();
    for (key, value) in model_changes_with(&config, &model, &cache)? {
        config.insert(key, value);
    }
    for (key, value) in overrides {
        config.insert(key.clone(), value.clone());
    }
    if !config.contains_key("context_window") {
        let window = if truthy(config.get("model")) {
            context_window_with(config.get("model").and_then(Value::as_str).unwrap_or(""), known_models)?
        } else {
            None
        };
        config.insert("context_window".into(), window.map(Value::from).unwrap_or(Value::Null));
    }
    let efforts = model_efforts_with(&config, None, &cache)?;
    let fitted = fit_effort(config.get("reasoning_effort").cloned().unwrap_or(Value::Null), &efforts);
    config.insert("reasoning_effort".into(), fitted);
    // Last, once the address is settled: the provider's own key only goes to the provider's own address.
    let key_env = providers::key_env(&config, prov);
    config.insert("api_key_env".into(), key_env.map(Value::from).unwrap_or(Value::Null));
    Ok(config)
}

/// The models.json cache (`{fetched, models, efforts, ...}`); `{}` when there is none.
pub fn models_cache() -> Map<String, Value> {
    match read_json(&crate::home::drakon_home().join("models.json")) {
        Some(Value::Object(data)) => data,
        _ => Map::new(),
    }
}

/// The reasoning efforts to offer for `model` (default: the config's) at the config's service: those the service
/// publishes, `[]` when it cannot be set, and every level but "none" when nothing is known (a gateway, say).
pub fn model_efforts(config: &Map<String, Value>) -> Result<Vec<String>> {
    model_efforts_for(config, None)
}

/// `model_efforts` for a named model.
pub fn model_efforts_for(config: &Map<String, Value>, model: Option<&str>) -> Result<Vec<String>> {
    let cache = models_cache();
    model_efforts_with(config, model, &cache)
}

fn model_efforts_with(
    config: &Map<String, Value>,
    model: Option<&str>,
    cache: &Map<String, Value>,
) -> Result<Vec<String>> {
    let name = model
        .map(str::to_string)
        .or_else(|| config.get("model").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_default();
    let cached = modelmetadata::clean_efforts(cache.get("efforts").unwrap_or(&Value::Null));
    let api_base = config.get("api_base").and_then(Value::as_str).unwrap_or("");
    let found = modelmetadata::efforts(&[&cached, &modelmetadata::BundledEfforts], api_base, &name);
    Ok(match found {
        Some(levels) => levels,
        None => modelmetadata::DEFAULT_EFFORTS.iter().map(|s| s.to_string()).collect(),
    })
}

/// The offered level nearest to `effort`, a higher one on a tie; thinking is never turned off in its place.
pub fn fit_effort(effort: Value, efforts: &[String]) -> Value {
    let requested = effort.as_str().unwrap_or("").to_string();
    if efforts.is_empty() || efforts.contains(&requested) {
        return effort;
    }
    let at = modelmetadata::LEVELS
        .iter()
        .position(|l| *l == requested)
        .or_else(|| modelmetadata::LEVELS.iter().position(|l| *l == "low"))
        .unwrap_or(0);
    let mut choices: Vec<&String> = efforts.iter().filter(|e| *e != "none").collect();
    if choices.is_empty() {
        choices = efforts.iter().collect();
    }
    let best = choices
        .into_iter()
        .min_by_key(|e| {
            let index = modelmetadata::LEVELS.iter().position(|l| l == *e).unwrap_or(0) as i64;
            ((index - at as i64).abs(), -(index))
        })
        .cloned()
        .unwrap_or_default();
    Value::from(best)
}

/// Only explicitly configured per-model options override connection defaults. An effort the model does not take
/// becomes the nearest one it does.
pub fn model_changes(config: &Map<String, Value>, model: &str) -> Result<Map<String, Value>> {
    let cache = models_cache();
    model_changes_with(config, model, &cache)
}

fn model_changes_with(
    config: &Map<String, Value>,
    model: &str,
    cache: &Map<String, Value>,
) -> Result<Map<String, Value>> {
    let empty = Map::new();
    let known_models = cache.get("models").and_then(Value::as_object).unwrap_or(&empty);
    let options = config
        .get("model_options")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let defaults = config
        .get("model_defaults")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let mut changed = Map::new();
    if options.is_empty() {
        let window = defaults.get("context_window").cloned();
        let value = match window {
            Some(v) if v.is_truthy() => v,
            _ => context_window_with(model, known_models)?
                .map(Value::from)
                .unwrap_or(Value::Null),
        };
        changed.insert("context_window".into(), value);
    } else {
        for key in [
            "context_window",
            "max_output_tokens",
            "image_max_bytes",
            "request_extra",
            "service_tier",
        ] {
            changed.insert(key.into(), defaults.get(key).cloned().unwrap_or(Value::Null));
        }
        changed.insert(
            "reasoning_effort".into(),
            defaults.get("reasoning_effort").cloned().unwrap_or(Value::from("low")),
        );
        let entry = options
            .get(model)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        for (key, value) in entry {
            if !value.is_null() {
                changed.insert(key, value);
            }
        }
        if !truthy(changed.get("context_window")) {
            let window = context_window_with(model, known_models)?
                .map(Value::from)
                .unwrap_or(Value::Null);
            changed.insert("context_window".into(), window);
        }
    }
    let effort = changed
        .get("reasoning_effort")
        .or_else(|| config.get("reasoning_effort"))
        .cloned()
        .unwrap_or(Value::Null);
    let mut merged = config.clone();
    for (key, value) in &changed {
        merged.insert(key.clone(), value.clone());
    }
    let efforts = model_efforts_with(&merged, Some(model), cache)?;
    let fitted = fit_effort(effort, &efforts);
    if fitted != merged.get("reasoning_effort").cloned().unwrap_or(Value::Null) {
        changed.insert("reasoning_effort".into(), fitted);
    }
    Ok(changed)
}

/// The context window of `model`: the cached models.json entry, then the built-in table, then the bundled catalog.
pub fn context_window(model: &str) -> Result<Option<u64>> {
    let cache = models_cache();
    let known = cache
        .get("models")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    context_window_with(model, &known)
}

/// `context_window` against a given models.json `models` map.
pub fn context_window_with(model: &str, known: &Map<String, Value>) -> Result<Option<u64>> {
    let cached = modelmetadata::clean(known.get(model).unwrap_or(&Value::Null));
    if let Some(n) = cached.get("context_window").and_then(Value::as_u64) {
        return Ok(Some(n));
    }
    let bm = base_model(model);
    let table = |key: &str| context_windows().iter().find(|(name, _)| *name == key).map(|(_, n)| *n);
    if let Some(n) = table(model)
        .or_else(|| table(&bm))
        .or_else(|| table(&bm.to_lowercase()))
    {
        return Ok(Some(n));
    }
    for name in [model, bm.as_str()] {
        if let Some(n) = modelmetadata::lookup(name)
            .get("context_window")
            .and_then(Value::as_u64)
        {
            return Ok(Some(n));
        }
    }
    Ok(None)
}

/// A model's public metadata: the bundled catalog's entry, the cached models.json entry on top of it, and the
/// context window.
pub fn model_metadata(model: &str) -> Map<String, Value> {
    let cache = models_cache();
    let known = cache
        .get("models")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    model_metadata_with(model, &known)
}

/// `model_metadata` against a given models.json `models` map.
pub fn model_metadata_with(model: &str, known: &Map<String, Value>) -> Map<String, Value> {
    let mut metadata = modelmetadata::lookup(model);
    let base = modelmetadata::lookup(&base_model(model));
    for (key, value) in base {
        metadata.entry(key).or_insert(value);
    }
    for (key, value) in modelmetadata::clean(known.get(model).unwrap_or(&Value::Null)) {
        metadata.insert(key, value);
    }
    if let Ok(Some(window)) = context_window_with(model, known) {
        metadata.insert("context_window".into(), Value::from(window));
    }
    modelmetadata::clean(&Value::Object(metadata))
}

#[cfg(test)]
mod tests;
