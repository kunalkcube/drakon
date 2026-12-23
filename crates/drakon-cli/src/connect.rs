//! Connecting and choosing providers in the terminal; what they are is in `drakon_core::connected`.

// The shell only saves providers; listing and switching are the terminal interface's.
#![cfg_attr(not(feature = "tui"), allow(dead_code))]

use drakon_core::connections;
#[cfg(feature = "tui")]
use drakon_core::providers;
use drakon_core::session::{self, ProviderKind};
use serde_json::{json, Map, Value};

pub use drakon_core::connected::*;

#[cfg(feature = "tui")]
use crate::keys;

#[cfg(feature = "tui")]
pub mod picker {
    //! The model list on screen.

    use std::collections::BTreeMap;

    use drakon_tui::tui::Row;
    use drakon_tui::ui::Picker;

    use super::*;

    /// What is known of a list being asked for.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum Listing {
        Loading,
        Failed(Trouble),
    }

    /// What a row of the list stands for.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum Pick {
        /// A model of a provider (by its ID; None for the one a session was started on without saving it).
        Model(Option<String>, String),
        /// Sign in to this provider again, or give it another key.
        Reconnect(String),
        /// Connect one more.
        Connect,
    }

    const MARK: char = '\u{1f}';

    impl Pick {
        /// As a picker's value: a text no model is called.
        pub fn to_value(&self) -> String {
            match self {
                Self::Model(id, model) => format!("m{MARK}{}{MARK}{model}", id.as_deref().unwrap_or("")),
                Self::Reconnect(id) => format!("r{MARK}{id}"),
                Self::Connect => format!("c{MARK}"),
            }
        }

        /// The value of a row, or None for a name that was typed.
        pub fn from_value(value: &str) -> Option<Self> {
            let (kind, rest) = value.split_once(MARK)?;
            match kind {
                "m" => {
                    let (id, model) = rest.split_once(MARK)?;
                    Some(Self::Model((!id.is_empty()).then(|| id.to_string()), model.to_string()))
                }
                "r" => Some(Self::Reconnect(rest.to_string())),
                _ => Some(Self::Connect),
            }
        }
    }

    /// Every model of every connected provider, in a group each, on the session's own (`cfg`).
    pub fn models(providers: &[Provider], cfg: &Map<String, Value>, listings: &BTreeMap<String, Listing>) -> Picker {
        let using = text(cfg, "model");
        let own = current(providers, cfg);
        let mut rows: Vec<(Row, Option<Pick>)> = Vec::new();
        // One given on the command line; not one that was disconnected since, whose model is no choice any more.
        let id = text(cfg, "connection_id");
        let known = id == "current" || id.is_empty() || providers.iter().any(|p| p.id == id);
        if own.is_none() && known && !using.is_empty() && credentials_problem(cfg).is_none() {
            rows.push((Row::heading("This session", host(cfg)), None));
            rows.push((Row::new(using, "current"), Some(Pick::Model(None, using.to_string()))));
        }
        for p in providers {
            let mine = own.is_some_and(|own| own.id == p.id);
            let state = listings.get(&p.id);
            let status = match (p.problem, state) {
                (Some(problem), _) => problem.to_string(),
                (None, Some(Listing::Loading)) => "loading…".into(),
                // It works; there is just nothing to choose from.
                (None, Some(Listing::Failed(Trouble::Unlisted | Trouble::Empty)) | None) => String::new(),
                (None, Some(Listing::Failed(trouble))) => trouble.to_string(),
            };
            let detail: Vec<&str> = [p.note.as_str(), status.as_str()]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect();
            rows.push((Row::heading(&p.name, detail.join(" · ")), None));
            let refused = matches!(state, Some(Listing::Failed(trouble)) if trouble.wants_credentials());
            if p.problem.is_some() || refused {
                let label = if on_plan(&p.config) {
                    "Sign in again…"
                } else if on_claude_plan(&p.config) {
                    "Check again…"
                } else {
                    "Enter a key…"
                };
                rows.push((Row::new(label, ""), Some(Pick::Reconnect(p.id.clone()))));
            }
            let mut models = p.models.clone();
            if mine && !using.is_empty() && !models.iter().any(|m| m == using) {
                models.insert(0, using.to_string());
            }
            if p.problem.is_some() && !mine {
                continue;
            }
            for model in models {
                let detail = if mine && model == using { "current" } else { "" };
                rows.push((Row::new(&model, detail), Some(Pick::Model(Some(p.id.clone()), model))));
            }
        }
        rows.push((Row::heading("", ""), None));
        rows.push((Row::new("+ Connect another provider…", ""), Some(Pick::Connect)));
        let initial = rows
            .iter()
            .position(|(row, _)| row.detail == "current" && !row.heading)
            .unwrap_or(0);
        let (rows, picks): (Vec<Row>, Vec<Option<Pick>>) = rows.into_iter().unzip();
        Picker::new("Model", rows, "model")
            .values(
                picks
                    .into_iter()
                    .map(|pick| pick.map(|p| p.to_value()).unwrap_or_default())
                    .collect(),
            )
            .initial(initial)
            .subtitle("For this conversation and new ones")
            .typed("Use “{}”", "a name that is not listed")
            .action('r', "refresh")
            .keys("ctrl+r refresh")
    }
}

/// What `drakon login` and `/login` call the person's Claude plan.
pub const CLAUDE: &str = "claude";

/// The saved provider of the person's Claude plan, saved now when there was none.
pub fn claude_provider() -> Result<String, String> {
    if let Some(found) = providers().into_iter().find(|p| on_claude_plan(&p.config)) {
        return Ok(found.id);
    }
    let config = json!({"provider": "claude-agent", "auth": "none"});
    let label = connections::label(config.as_object().expect("an object"));
    let id = save(None, &label, config, None, false)?;
    settle(&id);
    Ok(id)
}

/// The saved provider the ChatGPT sign-in signs, saved now when there was none.
pub fn plan_provider() -> Result<String, String> {
    if let Some(found) = providers().into_iter().find(|p| on_plan(&p.config)) {
        return Ok(found.id);
    }
    let id = save(
        None,
        "ChatGPT",
        json!({"provider": "openai-responses", "auth": "chatgpt"}),
        None,
        false,
    )?;
    settle(&id);
    Ok(id)
}

fn save(id: Option<String>, name: &str, config: Value, key: Option<String>, plain: bool) -> Result<String, String> {
    let request = connections::Mutation {
        operation: "save".into(),
        id,
        name: Some(name.to_string()),
        config: Some(config),
        key,
        plain_http: plain,
        ..Default::default()
    };
    let saved = connections::mutate(&request).map_err(|e| e.message)?;
    Ok(saved.id.unwrap_or_default())
}

/// Make a provider the one new sessions use when the one they would use now cannot be: the first that is connected is.
pub fn settle(id: &str) {
    let all = providers();
    let active = session::load_settings()
        .get("active_connection")
        .and_then(Value::as_str)
        .map(str::to_string);
    if all
        .iter()
        .any(|p| Some(&p.id) == active.as_ref() && p.problem.is_none())
    {
        return;
    }
    let Some(own) = all.iter().find(|p| p.id == id) else {
        return;
    };
    let model = own.models.first().filter(|_| text(&own.config, "model").is_empty());
    let request = connections::Mutation {
        operation: "activate".into(),
        id: Some(id.to_string()),
        model: model.map(|model| Value::from(model.as_str())),
        ..Default::default()
    };
    // One without a model yet becomes it when its model is chosen.
    if connections::mutate(&request).is_ok() && id != "current" && !all.iter().any(|p| p.id == "current") {
        let _ = connections::disconnect("current");
    }
}

/// Connect a service whose key was saved from the command line, so that its models can be chosen.
pub fn key_provider(label: &str, kind: ProviderKind, settings: Map<String, Value>) -> Result<String, String> {
    let mut config = settings;
    config.insert("provider".into(), json!(kind.as_str()));
    config.insert("auth".into(), json!("api_key"));
    // Saved as "auto" or "api_key", it is the same key at the same address, unless the plan signs it instead.
    let place = |config: &Map<String, Value>| {
        connections::identity(config)
            .as_array()
            .map(|parts| parts[..3].to_vec())
    };
    let same = |p: &Provider| !on_plan(&p.config) && place(&p.config) == place(&config);
    if let Some(found) = providers().into_iter().find(same) {
        return Ok(found.id);
    }
    save(None, label, Value::Object(config), None, false)
}

/// The ID of the connection called `wanted`: its ID, or its name when only one has it.
pub fn connection_id(wanted: &str) -> Result<String, String> {
    let state = connections::saved().map_err(|e| e.message)?;
    let items: Vec<(String, String)> = state
        .get("items")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| {
            Some((
                item.get("id")?.as_str()?.to_string(),
                item.get("name")?.as_str()?.to_string(),
            ))
        })
        .collect();
    if items.iter().any(|(id, _)| id == wanted) {
        return Ok(wanted.to_string());
    }
    let mut named = items.iter().filter(|(_, name)| name.eq_ignore_ascii_case(wanted));
    match (named.next(), named.next()) {
        (Some((id, _)), None) => Ok(id.clone()),
        (Some(_), Some(_)) => Err(format!(
            "Several connections are called {wanted:?}; give the ID (`drakon connections`)."
        )),
        _ => Err(format!(
            "No connection is called {wanted:?}; `drakon connections` lists them."
        )),
    }
}

#[cfg(feature = "tui")]
pub mod flow {
    //! Connecting a provider, a question at a time: what it needs, whether it works, and only then saving it.

    use std::collections::{BTreeMap, VecDeque};

    use drakon_tui::tui::{Row, TextModal};
    use drakon_tui::ui::Picker;

    use super::*;

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum Ask {
        Address,
        /// A part of the service's address only the person knows (a region, a project).
        Place(String),
        Deployment,
        Key,
        Name,
        /// The model to use, of a provider that does not list its own.
        Model,
    }

    /// A provider on its way to being connected.
    #[derive(Clone, Debug)]
    pub struct Connecting {
        service: String,
        label: String,
        /// The provider already saved that gets new credentials.
        replaces: Option<Provider>,
        asks: VecDeque<Ask>,
        address: String,
        places: BTreeMap<String, String>,
        deployment: Option<String>,
        key: Option<String>,
        name: String,
        /// Plain HTTP on one's own network was accepted.
        plain: bool,
        problem: String,
        /// Where it was saved.
        id: Option<String>,
    }

    /// What comes next.
    pub enum Next {
        Ask(TextModal),
        /// Tell the person their server's address is not encrypted, and ask whether to go on.
        Warn,
        /// Everything is known: see whether it works.
        Check,
        /// It is saved, under this ID.
        Connected(String),
        /// Use this model of the provider that was saved.
        Use {
            id: String,
            model: String,
        },
    }

    /// A service that can be connected: its ID, its name, and how.
    type Offer = (&'static str, &'static str, &'static str);

    /// What can be connected, in groups under a heading each.
    fn services() -> Vec<(&'static str, Vec<Offer>)> {
        let named = |found: Vec<(&'static str, &'static session::Service)>, how: &'static str| {
            found.into_iter().map(|(id, spec)| (id, spec.label, how)).collect()
        };
        vec![
            (
                "Sign in",
                vec![
                    ("chatgpt", "ChatGPT", "use your plan"),
                    (CLAUDE, "Claude Agent", "use your Claude plan"),
                ],
            ),
            (
                "Your own server",
                vec![
                    ("custom", "Custom server", "any OpenAI-compatible address"),
                    ("ollama", "Ollama", "on this computer"),
                    ("lmstudio", "LM Studio", "on this computer"),
                ],
            ),
            ("API key", named(keys::key_services(), "")),
            ("Google Cloud", named(keys::google_services(), "use your project")),
        ]
    }

    fn connected(service: &str, label: &str, saved: &[Provider]) -> Option<Provider> {
        let is = |p: &&Provider| match service {
            "chatgpt" => on_plan(&p.config),
            CLAUDE => on_claude_plan(&p.config),
            "custom" => false,
            "ollama" | "lmstudio" => text(&p.config, "api_base") == local_address(service),
            _ => !on_plan(&p.config) && connections::label(&p.config) == label,
        };
        saved.iter().find(is).cloned()
    }

    fn local_address(service: &str) -> &'static str {
        if service == "ollama" {
            "http://localhost:11434/v1"
        } else {
            "http://localhost:1234/v1"
        }
    }

    /// The list `/login` opens.
    pub fn offers(subtitle: &str) -> Picker {
        let saved = providers();
        let (mut rows, mut values) = (Vec::new(), Vec::new());
        for (heading, group) in services() {
            rows.push(Row::heading(heading, ""));
            values.push(String::new());
            for (id, label, how) in group {
                let ready = connected(id, label, &saved).is_some_and(|p| p.problem.is_none());
                rows.push(Row::new(label, if ready { "✓ connected" } else { how }));
                values.push(id.to_string());
            }
        }
        Picker::new("Connect a provider", rows, "connect")
            .values(values)
            .subtitle(subtitle)
    }

    /// The service called `name`, by its ID or the name it is shown with.
    pub fn service_named(name: &str) -> Option<&'static str> {
        let name = name.to_lowercase();
        services()
            .into_iter()
            .flat_map(|(_, group)| group)
            .find(|(id, label, _)| *id == name || label.to_lowercase() == name)
            .map(|(id, _, _)| id)
    }

    /// `text` as addresses to try: with a scheme, and with the `/v1` most servers answer under when it names no path.
    fn addresses(text: &str) -> Vec<String> {
        let typed = text.trim().trim_end_matches('/');
        let full = if typed.contains("://") {
            typed.to_string()
        } else if connections::private_address(&format!("http://{typed}")) {
            format!("http://{typed}")
        } else {
            format!("https://{typed}")
        };
        let path = full.split_once("://").map_or("", |(_, rest)| rest).contains('/');
        if path {
            vec![full]
        } else {
            vec![format!("{full}/v1"), full]
        }
    }

    impl Connecting {
        fn new(service: &str, label: &str, asks: Vec<Ask>) -> Self {
            Self {
                service: service.into(),
                label: label.into(),
                replaces: None,
                asks: asks.into(),
                address: String::new(),
                places: BTreeMap::new(),
                deployment: None,
                key: None,
                name: String::new(),
                plain: false,
                problem: String::new(),
                id: None,
            }
        }

        /// Begin with a service of [`offers`]. An error says why it cannot be connected here.
        pub fn to(service: &str) -> Result<Self, String> {
            match service {
                "custom" => {
                    return Ok(Self::new(
                        service,
                        "your server",
                        vec![Ask::Address, Ask::Key, Ask::Name],
                    ))
                }
                "ollama" => return Ok(Self::new(service, "Ollama", vec![])),
                "lmstudio" => return Ok(Self::new(service, "LM Studio", vec![])),
                CLAUDE => return Ok(Self::new(service, "Claude Agent", vec![])),
                _ => {}
            }
            let spec = session::service(service).ok_or_else(|| format!("No service is called {service}."))?;
            if let Some(saved) = connected(service, spec.label, &providers()).filter(|_| spec.auth.is_none()) {
                return Self::again(saved);
            }
            let mut asks: Vec<Ask> = session::service_places(service).into_keys().map(Ask::Place).collect();
            if spec.deployment {
                asks.push(Ask::Deployment);
            }
            // A key that is there already is used; only when it does not work is there something to ask.
            if spec.auth.is_none() && providers::api_key(spec.api_key_env).is_none() {
                asks.push(Ask::Key);
            }
            Ok(Self::new(service, spec.label, asks))
        }

        /// Begin with another key for a provider that is connected.
        pub fn again(provider: Provider) -> Result<Self, String> {
            let env = providers::key_env(&provider.config, providers::of_config(&provider.config)).unwrap_or_default();
            if std::env::var(&env).is_ok_and(|key| !key.is_empty()) {
                return Err(format!(
                    "{} uses the key in ${env} of your environment. Change it there and start Drakon again.",
                    provider.name
                ));
            }
            let mut flow = Self::new("", &provider.name, vec![Ask::Key]);
            flow.plain = true; // its address was accepted when it was saved
            flow.replaces = Some(provider);
            Ok(flow)
        }

        pub fn label(&self) -> &str {
            &self.label
        }

        fn custom(&self) -> bool {
            self.service == "custom"
        }

        fn is_plain_http(address: &str) -> bool {
            address.len() >= 7 && address[..7].eq_ignore_ascii_case("http://")
        }

        /// What to do now.
        pub fn next(&self) -> Next {
            if !self.plain && Self::is_plain_http(&self.address) && !self.on_this_computer() {
                return Next::Warn;
            }
            let Some(ask) = self.asks.front() else {
                return Next::Check;
            };
            let label = &self.label;
            let modal = match ask {
                Ask::Address => TextModal::new("Address of your server")
                    .subtitle("Like 192.168.1.20:8080 or https://models.example.com/v1")
                    .default_value(&self.address),
                Ask::Place(place) => {
                    let what = session::place(place).map_or("", |(_, what)| what);
                    let offered = session::service_places(&self.service).remove(place).unwrap_or_default();
                    TextModal::new(format!("{label}: {place}"))
                        .subtitle(format!("Enter {what}"))
                        .default_value(offered)
                }
                Ask::Deployment => TextModal::new(format!("{label}: deployment"))
                    .subtitle("The name you gave the model when you deployed it")
                    .default_value(session::service(&self.service).and_then(|s| s.model).unwrap_or("")),
                Ask::Key if self.custom() => TextModal::new("API key of your server")
                    .subtitle("Leave it empty if the server needs none")
                    .hidden()
                    .optional(),
                Ask::Key => {
                    let what = if self.replaces.is_some() {
                        "Replaces the key saved now"
                    } else {
                        "Kept on this computer only"
                    };
                    TextModal::new(format!("{label} API key"))
                        .subtitle(format!("Paste it here. {what}."))
                        .hidden()
                }
                Ask::Name => TextModal::new("Name it")
                    .subtitle("What the model list calls this server")
                    .default_value(host(&self.config(&self.address))),
                Ask::Model => TextModal::new(format!("Model of {label}"))
                    .subtitle("It does not say which models it has. Type the name of the one to use"),
            };
            Next::Ask(modal.problem(&self.problem))
        }

        fn on_this_computer(&self) -> bool {
            connections::endpoint(&Value::from(self.address.as_str())).is_ok()
        }

        /// Take the answer to what was asked. A bad one is asked again, saying why.
        pub fn answer(&mut self, text: &str) -> Option<Next> {
            let text = text.trim().to_string();
            self.problem.clear();
            match self.asks.front().cloned()? {
                Ask::Address => {
                    self.address = addresses(&text).pop().unwrap_or_default();
                    self.plain = false;
                    let plain = Self::is_plain_http(&self.address);
                    let valid_url = if plain {
                        let probe = format!("https://{}", &self.address[7..]);
                        connections::endpoint(&Value::from(probe.as_str())).is_ok()
                    } else {
                        self.on_this_computer()
                    };
                    if !valid_url {
                        self.problem = "That is not an address.".into();
                    } else if plain && !connections::private_address(&self.address) {
                        self.problem = "Use https:// for a server on the internet: without it anyone on the way can \
                                        read your key."
                            .into();
                    }
                    if !self.problem.is_empty() {
                        self.address = text;
                        // Asked again rather than warned about.
                        self.plain = true;
                        return Some(self.next());
                    }
                }
                Ask::Place(place) => {
                    if let Some(problem) = session::place_problem(&place, &text) {
                        self.problem = problem;
                        return Some(self.next());
                    }
                    self.places.insert(place, text);
                }
                Ask::Deployment => self.deployment = Some(text),
                Ask::Key => self.key = Some(text).filter(|key| !key.is_empty()),
                Ask::Name => self.name = text.chars().take(80).collect(),
                Ask::Model => {
                    return Some(Next::Use {
                        id: self.id.clone().unwrap_or_default(),
                        model: text,
                    });
                }
            }
            self.asks.pop_front();
            Some(self.next())
        }

        /// The answer to [`Next::Warn`].
        pub fn accept_plain(&mut self, yes: bool) -> Next {
            self.plain = true;
            if !yes {
                self.asks.push_front(Ask::Address);
            }
            self.next()
        }

        pub fn address(&self) -> &str {
            &self.address
        }

        fn config(&self, address: &str) -> Map<String, Value> {
            if let Some(saved) = &self.replaces {
                return saved.config.clone();
            }
            let mut config = Map::new();
            let auth = match self.service.as_str() {
                "custom" => {
                    config.insert("provider".into(), json!("openai-chat"));
                    config.insert("api_base".into(), json!(address));
                    if self.key.is_some() {
                        "api_key"
                    } else {
                        "none"
                    }
                }
                "ollama" | "lmstudio" => {
                    config.insert("provider".into(), json!("openai-chat"));
                    config.insert("api_base".into(), json!(local_address(&self.service)));
                    "none"
                }
                CLAUDE => {
                    config.insert("provider".into(), json!("claude-agent"));
                    "none"
                }
                service => {
                    let kind = session::service(service).map_or(ProviderKind::Chat, |spec| spec.provider);
                    config.insert("provider".into(), json!(kind.as_str()));
                    "api_key"
                }
            };
            // Named outright: left to itself, OpenAI's address is signed by the ChatGPT sign-in when there is one.
            config.insert("auth".into(), json!(auth));
            let deployment = self.deployment.as_deref();
            config.extend(session::service_settings(&self.service, &self.places, deployment).unwrap_or_default());
            if let Some(env) = session::service(&self.service).and_then(|spec| spec.api_key_env) {
                config.insert("api_key_env".into(), json!(env));
            }
            config
        }

        /// Ask the service whether this works: the config that did, and the models it lists.
        pub async fn check(&self) -> Result<(Map<String, Value>, Vec<String>), Trouble> {
            let template = session::service(&self.service)
                .and_then(|spec| spec.api_base)
                .unwrap_or("");
            if template.contains('{') {
                // Clouds whose addresses are the customer's own have no list to ask for.
                return Ok((self.config(""), Vec::new()));
            }
            let tries = if self.custom() {
                addresses(&self.address)
            } else {
                vec![String::new()]
            };
            let mut unlisted = None;
            for address in tries {
                let config = self.config(&address);
                match discover(&config, self.key.as_deref()).await {
                    Ok(models) => return Ok((config, models)),
                    Err(Trouble::Empty) => return Ok((config, Vec::new())),
                    Err(Trouble::Unlisted) => unlisted = unlisted.or(Some(config)),
                    // How some services answer a key they do not know.
                    Err(Trouble::Status(400)) if self.key.is_some() => return Err(Trouble::Refused),
                    Err(trouble) => return Err(trouble),
                }
            }
            unlisted.map(|config| (config, Vec::new())).ok_or(Trouble::Offline)
        }

        /// It did not work: what to ask again, or (None) what to say about it.
        pub fn failed(&mut self, trouble: &Trouble) -> Result<Next, String> {
            if self.service == CLAUDE {
                use drakon_runtime::providers_claude::{missing, LOGIN};
                return Err(match trouble {
                    Trouble::NotInstalled => missing(),
                    Trouble::SignIn => format!(
                        "The claude program is not signed in to a Claude plan. Put a ! in front to run it here: \
                         !{LOGIN}. Then /login again."
                    ),
                    _ => {
                        "The claude program did not answer, so nothing was saved. Run `claude` once to see why.".into()
                    }
                });
            }
            let label = &self.label;
            let cfg = self.config(&self.address);
            let env = providers::key_env(&cfg, providers::of_config(&cfg));
            if trouble == &Trouble::InvalidKey {
                if self.key.take().is_some() {
                    self.problem = "That key has characters no key can have. Paste it again.".into();
                    self.asks.push_front(Ask::Key);
                    return Ok(self.next());
                }
                let name = env.unwrap_or_default();
                return Err(format!(
                    "Invalid API key for {name}; check the value for unexpected characters."
                ));
            }
            let in_env = env.filter(|env| self.key.is_none() && std::env::var(env).is_ok_and(|key| !key.is_empty()));
            if trouble.wants_credentials() {
                if let Some(env) = in_env {
                    return Err(format!(
                        "{label} refused the key in ${env} of your environment. Nothing was changed."
                    ));
                }
                let asked = self.key.take().is_some();
                self.problem = match (asked, self.custom()) {
                    (true, true) => "The server did not accept that key.".into(),
                    (true, false) => format!("{label} did not accept that key."),
                    (false, true) => "The server wants a key.".into(),
                    (false, false) => format!("{label} did not accept the key saved earlier."),
                };
                self.asks.push_front(Ask::Key);
                return Ok(self.next());
            }
            if self.custom() {
                let shown = crate::status::safe_service_address(&self.address);
                self.problem = match trouble {
                    Trouble::Offline => format!("Nothing answers at {shown}."),
                    other => format!("{shown} {other}."),
                };
                self.asks.push_front(Ask::Address);
                return Ok(self.next());
            }
            Err(match (trouble, self.service.as_str()) {
                (Trouble::Offline, "ollama" | "lmstudio") => {
                    format!("{label} is not running on this computer. Start it and try again.")
                }
                (Trouble::Offline, _) => {
                    format!("{label} could not be reached, so nothing was saved. Try again when you are online.")
                }
                (other, _) => format!("{label} {other}, so nothing was saved. Try again later."),
            })
        }

        /// Save the provider `config` describes with what it listed.
        pub fn save(&mut self, config: Map<String, Value>, models: &[String]) -> Result<Next, String> {
            let same = |p: &Provider| {
                let address = |config: &Map<String, Value>| text(config, "api_base").trim_end_matches('/').to_string();
                if self.custom() {
                    address(&p.config) == address(&config) && text(&p.config, "provider") == text(&config, "provider")
                } else {
                    connections::identity(&p.config) == connections::identity(&config)
                }
            };
            let saved = self.replaces.clone().or_else(|| providers().into_iter().find(same));
            let (id, name, config) = match saved {
                // It keeps what was set for it: its name, its model, its limits.
                Some(p) => {
                    let mut kept = p.config;
                    if self.key.is_some() {
                        kept.insert("auth".into(), json!("api_key"));
                    }
                    (Some(p.id), p.name, kept)
                }
                None if self.custom() => (None, self.name.clone(), config),
                None => (None, self.label.clone(), config),
            };
            let chosen = !text(&config, "model").is_empty();
            let id = super::save(id, &name, Value::Object(config), self.key.clone(), self.plain)?;
            if !models.is_empty() {
                remember_models(&id, models)?;
            }
            settle(&id);
            self.label = name;
            self.id = Some(id.clone());
            if models.is_empty() && !chosen {
                self.asks.push_front(Ask::Model);
                return Ok(self.next());
            }
            Ok(Next::Connected(id))
        }
    }
}
