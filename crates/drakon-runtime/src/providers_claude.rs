//! Claude on the person's own Claude plan, through the `claude` program they installed and signed in.
//!
//! The program runs as it is published, as a child process that speaks the Agent SDK's protocol: a JSON object a
//! line. It owns the sign-in and sends the requests; Drakon never reads, keeps or asks for its credentials. Its own
//! tools, settings and saved sessions are off. The one tool it knows is Drakon's, whose calls it hands back here.
//!
//! The transcript is the Messages API's, as [`Anthropic`]'s. One process answers call after call for as long as the
//! transcript only grows: it holds a tool call open until the next request brings the result. When anything it was
//! sent has changed (the model edited its transcript, another model was chosen) a new process starts with the
//! transcript as its history. Thinking is bound to the exact requests it came from, so it stays behind then.

use crate::imagefiles::ImageHost;
use crate::leash::{self, Leash};
use crate::providers::*;
use crate::providers_anthropic::{emit_anthropic_live_event, sendable, MessageStream};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

/// How the person signs in; Drakon only ever names it.
pub const LOGIN: &str = "claude auth login";
/// Seconds the program gets to start and say who is signed in.
const START_TIMEOUT: Duration = Duration::from_secs(60);
/// The name the tool's server has inside the program.
const SERVER: &str = "drakon";
/// A tool result longer than the program's own limit would be put in a file of its own; Drakon has cut it already.
const RESULT_CHARS: u64 = 500_000;
/// The longest text passed as an environment variable (Linux allows 128 KiB for one).
const ENV_TEXT: usize = 100_000;
/// Seconds it gets to ask the service about the plan.
const USAGE_TIMEOUT: Duration = Duration::from_secs(20);

/// The `claude` program: on PATH, or where its installers put it, which a program started from the desktop (with the
/// short PATH of a graphical session) would not find by PATH alone.
pub fn find_program() -> Option<PathBuf> {
    let runs = |path: &PathBuf| -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            path.metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        }
        #[cfg(not(unix))]
        {
            path.is_file()
        }
    };
    let on_path = std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).collect::<Vec<_>>())
        .unwrap_or_default();
    let home = dirs::home_dir();
    let usual = [".local/bin", ".claude/local"]
        .iter()
        .filter_map(|dir| home.as_ref().map(|home| home.join(dir)))
        .chain(["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from));
    on_path
        .into_iter()
        .filter(|dir| dir.is_absolute())
        .chain(usual)
        .map(|dir| dir.join(if cfg!(windows) { "claude.exe" } else { "claude" }))
        .find(runs)
}

/// What to tell a person whose computer does not have the program.
pub fn missing() -> String {
    format!(
        "The claude program was not found. Install Claude Code (https://code.claude.com/docs/en/setup), then run `{LOGIN}`."
    )
}

/// What the signed-in plan offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// The plan's name, such as "Claude Pro".
    pub name: String,
    pub models: Vec<PlanModel>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanModel {
    pub id: String,
    pub name: String,
    pub efforts: Vec<String>,
}

/// Why the plan cannot be used.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PlanError {
    #[error("{}", missing())]
    Missing,
    #[error("{0}")]
    SignedOut(String),
    #[error("{0}")]
    Failed(String),
}

impl From<Stop> for PlanError {
    fn from(stop: Stop) -> Self {
        match stop {
            Stop::Gone(why) => Self::Failed(why),
            Stop::Failed(ProviderError::Status(http)) => Self::SignedOut(crate::agent::error_detail(&http.body)),
            Stop::Failed(err) => Self::Failed(err.to_string()),
        }
    }
}

/// A program that is signed in to a plan, only to be asked about it; the plan's name; and what it said of itself.
async fn ask_plan(program: Option<&Path>) -> Result<(Live, String, Value), PlanError> {
    let program = match program {
        Some(program) => program.to_path_buf(),
        None => find_program().ok_or(PlanError::Missing)?,
    };
    let mut command = base_command(&program, &std::env::temp_dir());
    let mut live = Live::spawn(&mut command, Vec::new())?;
    let info = live.handshake(None).await?;
    let name = signed_in(&info).map_err(Stop::Failed)?;
    Ok((live, name, info))
}

/// The plan's name and how much of its limits is used, as the program reports it (`rate_limits`). No model is called.
pub async fn usage(program: Option<&Path>) -> Result<(String, Value), PlanError> {
    let (mut live, name, _) = ask_plan(program).await?;
    // Without what it would work out from its own sessions on this computer, which takes long and is not the plan's.
    let asked = json!({"subtype": "get_usage", "skip_behaviors": true});
    let answer = live.request("usage", asked, USAGE_TIMEOUT, None).await?;
    match answer.get("rate_limits") {
        Some(limits @ Value::Object(_)) => Ok((name, limits.clone())),
        _ => Err(PlanError::Failed(
            "the claude program has no limits for this account".into(),
        )),
    }
}

/// Ask the program who is signed in and which models the plan has. No model is called, so it costs nothing.
pub async fn plan(program: Option<&Path>) -> Result<Plan, PlanError> {
    let (_live, name, info) = ask_plan(program).await?;
    let mut models: Vec<PlanModel> = Vec::new();
    for model in info.get("models").and_then(Value::as_array).into_iter().flatten() {
        let said = |key: &str| model.get(key).and_then(Value::as_str).unwrap_or("");
        let value = said("value");
        let id = Some(said("resolvedModel")).filter(|id| !id.is_empty()).unwrap_or(value);
        let name = said("displayName");
        if id.is_empty() {
            continue;
        }
        let found = PlanModel {
            id: id.to_string(),
            name: name.to_string(),
            efforts: model
                .get("supportedEffortLevels")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|level| level.as_str().map(str::to_string))
                .collect(),
        };
        // "default" stands for one of the others, and is listed first.
        match models.iter_mut().find(|m| m.id == id) {
            Some(known) => *known = found,
            None => models.push(found),
        }
    }
    Ok(Plan { name, models })
}

/// The plan the program is signed in to. Another way to pay (an API key, a cloud) is refused: the person chose the
/// plan, and would be billed elsewhere without knowing.
fn signed_in(info: &Value) -> Result<String, ProviderError> {
    let account = info.get("account").cloned().unwrap_or(Value::Null);
    let said = |key: &str| account.get(key).and_then(Value::as_str).unwrap_or("");
    let plan = said("subscriptionType");
    if said("apiProvider") == "firstParty" && !plan.is_empty() && said("apiKeySource").is_empty() {
        return Ok(plan.to_string());
    }
    let why = if said("apiKeySource").is_empty() && said("apiProvider") == "firstParty" {
        format!("The claude program is not signed in to a Claude plan. Run `{LOGIN}`.")
    } else {
        format!("The claude program uses an API key or a cloud account, not a Claude plan. Run `{LOGIN}`.")
    };
    Err(api_error(401, "authentication_error", &why))
}

fn api_error(status: u16, code: &str, message: &str) -> ProviderError {
    let body = json!({"error": {"type": code, "message": message}});
    HTTPStatusError::new(status, json_text(&body), None).into()
}

/// Whether a variable would move the program to another account, address or way of working than the person's own
/// sign-in. Where its settings live (`CLAUDE_CONFIG_DIR`) is part of the sign-in and stays.
fn redirects(name: &str) -> bool {
    name.starts_with("ANTHROPIC_")
        || name.starts_with("CLAUDE_CODE_")
        || name.starts_with("CLAUDE_AGENT_")
        || name == "CLAUDECODE"
}

/// The program with everything of its own switched off, for a process that talks to Drakon only.
fn base_command(program: &Path, workdir: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .args(["-p", "--input-format", "stream-json", "--output-format", "stream-json"])
        .args(["--verbose", "--include-partial-messages"])
        .args(["--tools", "", "--setting-sources", "", "--strict-mcp-config"])
        .arg("--no-session-persistence")
        .current_dir(workdir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (name, _) in std::env::vars_os() {
        if name.to_str().is_some_and(redirects) {
            command.env_remove(name);
        }
    }
    command
        .env("CLAUDE_AGENT_SDK_CLIENT_APP", format!("drakon/{}", crate::VERSION))
        // The tool keeps the name it has in the transcript.
        .env("CLAUDE_AGENT_SDK_MCP_NO_PREFIX", "1")
        // It has one tool; there is nothing to search for, and no placeholder to show the model beside it.
        .env("ENABLE_TOOL_SEARCH", "false")
        // A command may run for hours; Drakon times it.
        .env("CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT", "0")
        .env("CLAUDE_CODE_MCP_AUTO_BACKGROUND_MS", "0")
        .env("MAX_MCP_OUTPUT_TOKENS", RESULT_CHARS.to_string())
        // Shortening the conversation is Drakon's to do: it has the transcript.
        .env("DISABLE_COMPACT", "1")
        .env("DISABLE_AUTOUPDATER", "1");
    #[cfg(unix)]
    command.process_group(0);
    command
}

/// Why a process gave no reply.
enum Stop {
    /// It ended, or went on without what it was told; a new one can take over.
    Gone(String),
    Failed(ProviderError),
}

impl From<ProviderError> for Stop {
    fn from(err: ProviderError) -> Self {
        Self::Failed(err)
    }
}

impl From<Stop> for ProviderError {
    fn from(stop: Stop) -> Self {
        match stop {
            Stop::Gone(why) => Self::Other(why),
            Stop::Failed(err) => err,
        }
    }
}

/// A tool call the program waits on.
struct Waiting {
    request: Value,
    rpc: Value,
    call: String,
}

/// A running program and what it knows.
struct Live {
    child: Child,
    input: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
    /// The end of what it wrote to standard error.
    said: Arc<Mutex<String>>,
    _leash: Leash,
    /// The prompt and history it reads when it starts.
    files: Option<tempfile::TempDir>,
    tools: Vec<Value>,
    /// The settings it was started with, and each message it has seen.
    settings: u64,
    known: Vec<u64>,
    /// The calls of its last reply, in order.
    open: Vec<String>,
    waiting: Vec<Waiting>,
    answers: BTreeMap<String, Value>,
    /// It still has to say that its last turn is over.
    ending: bool,
}

impl Drop for Live {
    fn drop(&mut self) {
        // None once it was waited for: the number may be another process's by then.
        if let Some(pid) = self.child.id() {
            crate::agent::kill_group(pid);
        }
    }
}

/// What a request adds to what a running process knows.
#[derive(Debug, PartialEq)]
struct Next {
    /// The result of each open call.
    answers: BTreeMap<String, Value>,
    /// What the person said.
    prompt: Vec<Value>,
}

impl Live {
    fn spawn(command: &mut Command, tools: Vec<Value>) -> Result<Self, Stop> {
        let mut child = command.spawn().map_err(|err| {
            Stop::Failed(ProviderError::Other(if err.kind() == std::io::ErrorKind::NotFound {
                missing()
            } else {
                format!("the claude program could not be started: {err}")
            }))
        })?;
        let leash = leash::hold(child.id().unwrap_or_default());
        let input = child.stdin.take().expect("piped");
        let lines = BufReader::new(child.stdout.take().expect("piped")).lines();
        let said = Arc::new(Mutex::new(String::new()));
        let mut errors = BufReader::new(child.stderr.take().expect("piped")).lines();
        let tail = said.clone();
        tokio::spawn(async move {
            while let Ok(Some(line)) = errors.next_line().await {
                if !line.trim().is_empty() {
                    *tail.lock().unwrap_or_else(|e| e.into_inner()) = line.trim().chars().take(500).collect();
                }
            }
        });
        Ok(Self {
            child,
            input,
            lines,
            said,
            _leash: leash,
            files: None,
            tools,
            settings: 0,
            known: Vec::new(),
            open: Vec::new(),
            waiting: Vec::new(),
            answers: BTreeMap::new(),
            ending: false,
        })
    }

    fn gone(&self) -> Stop {
        let said = self.said.lock().unwrap_or_else(|e| e.into_inner()).clone();
        Stop::Gone(if said.is_empty() {
            "the claude program ended without a reply".into()
        } else {
            format!("the claude program ended without a reply: {said}")
        })
    }

    async fn write(&mut self, message: &Value) -> Result<(), Stop> {
        let mut line = json_text(message);
        line.push('\n');
        let sent = async {
            self.input.write_all(line.as_bytes()).await?;
            self.input.flush().await
        };
        match sent.await {
            Ok(()) => Ok(()),
            Err(_) => Err(self.gone()),
        }
    }

    /// The next thing it says.
    async fn next(&mut self, wait: Duration, cancel: Option<&CancelSignal>) -> Result<Value, Stop> {
        loop {
            let cancelled = async {
                match cancel {
                    Some(cancel) => cancel.cancelled().await,
                    None => std::future::pending().await,
                }
            };
            let line = tokio::select! {
                biased;
                _ = cancelled => return Err(ProviderError::Cancelled.into()),
                line = tokio::time::timeout(wait, self.lines.next_line()) => line,
            };
            match line {
                Err(_) => {
                    let silent = format!("the claude program said nothing for {:.0}s", wait.as_secs_f64());
                    return Err(ProviderError::Stalled(StreamStalled(silent)).into());
                }
                Ok(Ok(Some(line))) => {
                    if let Ok(message @ Value::Object(_)) = serde_json::from_str(&line) {
                        return Ok(message);
                    }
                }
                Ok(_) => {
                    // What it said about it may arrive a moment later.
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    return Err(self.gone());
                }
            }
        }
    }

    /// Begin the protocol; the reply says who is signed in.
    async fn handshake(&mut self, cancel: Option<&CancelSignal>) -> Result<Value, Stop> {
        let hello = json!({"subtype": "initialize", "hooks": null});
        self.request("start", hello, START_TIMEOUT, cancel).await
    }

    /// Ask the program itself for something, and wait for the answer.
    async fn request(
        &mut self,
        id: &str,
        request: Value,
        wait: Duration,
        cancel: Option<&CancelSignal>,
    ) -> Result<Value, Stop> {
        self.write(&json!({"type": "control_request", "request_id": id, "request": request}))
            .await?;
        loop {
            let message = self.next(wait, cancel).await?;
            match kind_of(&message) {
                "control_request" => self.control(&message).await?,
                "control_response" => {
                    let reply = message.get("response").cloned().unwrap_or(Value::Null);
                    if reply.get("request_id").and_then(Value::as_str) != Some(id) {
                        continue;
                    }
                    if let Some(err) = reply.get("error").and_then(Value::as_str) {
                        return Err(ProviderError::Other(format!("the claude program refused: {err}")).into());
                    }
                    return Ok(reply.get("response").cloned().unwrap_or(Value::Null));
                }
                _ => {}
            }
        }
    }

    /// Answer a request of the program's: it asks for the tool and calls it as it would any MCP server's.
    async fn control(&mut self, message: &Value) -> Result<(), Stop> {
        let request = message.get("request_id").cloned().unwrap_or(Value::Null);
        let rpc = message.pointer("/request/message").cloned().unwrap_or(Value::Null);
        if message.pointer("/request/subtype").and_then(Value::as_str) != Some("mcp_message") {
            let refusal = json!({"subtype": "error", "request_id": request, "error": "not supported by this client"});
            return self
                .write(&json!({"type": "control_response", "response": refusal}))
                .await;
        }
        let id = rpc.get("id").cloned().unwrap_or(Value::Null);
        let result = match rpc.get("method").and_then(Value::as_str).unwrap_or("") {
            "initialize" => json!({
                "protocolVersion": rpc.pointer("/params/protocolVersion"),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": SERVER, "version": crate::VERSION},
            }),
            "tools/list" => json!({"tools": self.tools}),
            "tools/call" => {
                let call = rpc
                    .pointer("/params/_meta/claudecode~1toolUseId")
                    .and_then(Value::as_str);
                let waiting = Waiting {
                    request,
                    rpc: id,
                    call: call.unwrap_or_default().to_string(),
                };
                return match self.answers.remove(&waiting.call) {
                    Some(answer) => self.answer(&waiting, answer).await,
                    None => {
                        self.waiting.push(waiting);
                        Ok(())
                    }
                };
            }
            _ => json!({}),
        };
        let waiting = Waiting {
            request,
            rpc: if id.is_null() { json!(0) } else { id },
            call: String::new(),
        };
        self.answer(&waiting, result).await
    }

    async fn answer(&mut self, to: &Waiting, result: Value) -> Result<(), Stop> {
        let rpc = json!({"jsonrpc": "2.0", "id": to.rpc, "result": result});
        self.write(&json!({"type": "control_response", "response": {
            "subtype": "success", "request_id": to.request, "response": {"mcp_response": rpc}}}))
            .await
    }

    async fn say(&mut self, content: &[Value]) -> Result<(), Stop> {
        // As the person wrote it: a message starting with "/" or naming a file with "@" is not a command to it.
        self.write(&json!({"type": "user", "message": {"role": "user", "content": content},
                           "parent_tool_use_id": null, "client_composed": true}))
            .await
    }

    /// Hand over what the request adds. A message goes first: the program puts one that is there when a call returns
    /// into the same turn.
    async fn go_on(&mut self, next: Next) -> Result<(), Stop> {
        if !next.prompt.is_empty() {
            self.say(&next.prompt).await?;
        }
        self.answers = next.answers;
        for waiting in std::mem::take(&mut self.waiting) {
            match self.answers.remove(&waiting.call) {
                Some(answer) => self.answer(&waiting, answer).await?,
                None => {
                    return Err(Stop::Gone(
                        "the claude program made a call that is not in its reply".into(),
                    ))
                }
            }
        }
        Ok(())
    }

    /// Read one reply, showing it as it comes.
    async fn reply(&mut self, agent: &mut dyn AgentHost) -> Result<Value, Stop> {
        let cancel = agent.cancel_signal();
        let wait = Duration::from_secs_f64(stall_timeout(agent.cfg()));
        let mut stream = MessageStream::default();
        let mut kinds = BTreeMap::new();
        let mut started = false;
        loop {
            let message = match self.next(wait, cancel.as_ref()).await {
                // Part of the reply was shown: the call is retried as any cut connection is.
                Err(Stop::Gone(why)) if started => {
                    return Err(ProviderError::Interrupted(StreamInterrupted(why)).into());
                }
                other => other?,
            };
            match kind_of(&message) {
                "control_request" => self.control(&message).await?,
                "stream_event" if message.get("parent_tool_use_id").is_none_or(Value::is_null) => {
                    let event = message.get("event").unwrap_or(&Value::Null);
                    let kind = kind_of(event);
                    if kind == "message_start" {
                        if !self.answers.is_empty() {
                            return Err(Stop::Gone("the claude program went on without a call's result".into()));
                        }
                        self.files = None;
                        self.ending = false;
                        started = true;
                        stream = MessageStream::default();
                        kinds.clear();
                    }
                    stream.push(kind, event);
                    emit_anthropic_live_event(agent, kind, event, &mut kinds);
                    if kind == "message_stop" {
                        return Ok(stream.finish()?);
                    }
                }
                "system" if message.get("subtype").and_then(Value::as_str) == Some("api_retry") => {
                    agent.notice(&retry_notice(&message));
                }
                "result" if std::mem::take(&mut self.ending) => {}
                "result" => return Err(failure(&message)),
                _ => {}
            }
        }
    }

    /// What `rows`, the messages after those it knows, ask of it; None when it cannot be told that way.
    fn next_of(&self, rows: &[Value]) -> Option<Next> {
        let mut answers: BTreeMap<String, Value> = BTreeMap::new();
        let mut notes: Vec<Value> = Vec::new();
        let mut prompt: Vec<Value> = Vec::new();
        for row in rows {
            if row.get("role").and_then(Value::as_str) != Some("user") {
                return None;
            }
            let blocks = blocks_of(row);
            // Drakon's own notes are not the person's words, and must not reach the model as such.
            let note = blocks
                .iter()
                .any(|b| text_block(b).is_some_and(|t| t.starts_with("[harness]")));
            for block in blocks {
                if kind_of(&block) == "tool_result" {
                    let id = block.get("tool_use_id").and_then(Value::as_str)?;
                    let mut content = Vec::new();
                    for part in blocks_of(&block) {
                        content.push(mcp_block(&part)?);
                    }
                    let failed = block.get("is_error").is_some_and(truthy);
                    answers.insert(id.to_string(), json!({"content": content, "isError": failed}));
                } else if note && !self.open.is_empty() {
                    notes.push(mcp_block(&block)?);
                } else {
                    prompt.push(block);
                }
            }
        }
        let open: BTreeSet<&String> = self.open.iter().collect();
        if answers.keys().collect::<BTreeSet<_>>() != open || (open.is_empty() && prompt.is_empty()) {
            return None;
        }
        if let Some(last) = self.open.last().and_then(|id| answers.get_mut(id)) {
            last["content"].as_array_mut()?.extend(notes);
        }
        Some(Next { answers, prompt })
    }

    fn knows(&self, settings: u64, hashes: &[u64]) -> bool {
        self.settings == settings && hashes.len() > self.known.len() && hashes.starts_with(&self.known)
    }
}

fn kind_of(value: &Value) -> &str {
    value.get("type").and_then(Value::as_str).unwrap_or("")
}

/// The blocks of a message or a tool result, whose content may be plain text.
fn blocks_of(value: &Value) -> Vec<Value> {
    match value.get("content") {
        Some(Value::String(text)) if !text.is_empty() => vec![json!({"type": "text", "text": text})],
        Some(Value::Array(blocks)) => blocks.clone(),
        _ => Vec::new(),
    }
}

fn text_block(block: &Value) -> Option<&str> {
    (kind_of(block) == "text").then(|| block.get("text").and_then(Value::as_str))?
}

/// A text or image block in the shape of an MCP tool result; None for one that has none (an image by address).
fn mcp_block(block: &Value) -> Option<Value> {
    if let Some(text) = text_block(block) {
        return Some(json!({"type": "text", "text": text}));
    }
    let source = block.get("source").filter(|_| kind_of(block) == "image")?;
    (kind_of(source) == "base64")
        .then(|| json!({"type": "image", "data": source.get("data"), "mimeType": source.get("media_type")}))
}

fn hash(value: &Value) -> u64 {
    let mut hasher = DefaultHasher::new();
    json_text(value).hash(&mut hasher);
    hasher.finish()
}

fn retry_notice(message: &Value) -> String {
    let number = |key: &str| message.get(key).and_then(Value::as_u64).unwrap_or(0);
    let why = match message.get("error").and_then(Value::as_str).unwrap_or("") {
        "rate_limit" => "is limiting requests",
        "overloaded" => "is overloaded",
        _ => "did not answer",
    };
    format!(
        "Claude {why}; trying again in {}s ({} of {})",
        number("retry_delay_ms").div_ceil(1000),
        number("attempt"),
        number("max_retries")
    )
}

/// The error a turn ended with, as the API's own would arrive. The program has already retried what can be retried.
fn failure(result: &Value) -> Stop {
    let text = result
        .get("result")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .map(str::to_string)
        .or_else(|| {
            let errors = result.get("errors")?.as_array()?;
            Some(errors.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("; "))
        })
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| "the claude program ended its turn without a reply".into());
    if !result.get("is_error").is_some_and(truthy) {
        return Stop::Gone(text);
    }
    let status = result
        .get("api_error_status")
        .and_then(Value::as_u64)
        .and_then(|status| u16::try_from(status).ok());
    Stop::Failed(match status {
        Some(401) => api_error(401, "authentication_error", &text),
        // Not worth another round: either the plan's limit is reached or the program gave up on it.
        Some(429) => api_error(429, "usage_limit_reached", &text),
        Some(404) => api_error(404, "model_not_found", &text),
        Some(status @ 400..=499) => api_error(status, "invalid_request_error", &text),
        Some(status) => api_error(status, "api_error", &text),
        None if result.get("terminal_reason").and_then(Value::as_str) == Some("api_error") => {
            // No answer at all: the network's fault, which Drakon waits out when it is told so.
            let lost = ProviderError::Network(text.clone());
            if crate::agent::connection_failure(&lost) {
                lost
            } else {
                ProviderError::Network(format!("connection closed: {text}"))
            }
        }
        None => ProviderError::Other(text),
    })
}

/// Why the API would refuse these messages. The program would quietly repair them instead, and what the model reads
/// would no longer be the transcript.
fn refused(messages: &[Value]) -> Option<String> {
    let ids = |rows: &[Value], kind: &str, key: &str| -> Vec<String> {
        rows.iter()
            .flat_map(blocks_of)
            .filter(|b| kind_of(b) == kind)
            .map(|b| b.get(key).and_then(Value::as_str).unwrap_or_default().to_string())
            .collect()
    };
    let assistant = |m: &Value| m.get("role").and_then(Value::as_str) == Some("assistant");
    if messages.last().is_none_or(assistant) {
        return Some("messages: the conversation must end with a user message".into());
    }
    let mut calls: Vec<String> = Vec::new();
    let mut at = 0;
    while at < messages.len() {
        let run = messages[at..].iter().take_while(|m| !assistant(m)).count();
        let results = ids(&messages[at..at + run], "tool_result", "tool_use_id");
        if let Some(id) = calls.iter().find(|id| !results.contains(id)) {
            return Some(format!(
                "messages.{at}: `tool_use` ids were found without `tool_result` blocks immediately after: {id}"
            ));
        }
        if let Some(id) = results.iter().find(|id| !calls.contains(id)) {
            return Some(format!(
                "messages.{at}: unexpected `tool_use_id` found in `tool_result` blocks: {id}"
            ));
        }
        at += run;
        let run = messages[at..].iter().take_while(|m| assistant(m)).count();
        calls = ids(&messages[at..at + run], "tool_use", "id");
        at += run;
    }
    None
}

/// How a new process takes up a transcript.
#[derive(Debug, PartialEq)]
struct Opening {
    history: Vec<Value>,
    /// The message to send, when the transcript ends with one.
    prompt: Vec<Value>,
    /// The transcript ends with tool results: the program goes on from them by itself, given these words.
    resume: Option<String>,
}

fn opening(messages: &[Value]) -> Opening {
    let tail = messages
        .iter()
        .rposition(|m| m.get("role").and_then(Value::as_str) == Some("assistant"))
        .map_or(0, |at| at + 1);
    let mut history: Vec<Value> = messages[..tail].to_vec();
    let (mut blocks, others): (Vec<Value>, Vec<Value>) = messages[tail..]
        .iter()
        .flat_map(blocks_of)
        .partition(|b| kind_of(b) == "tool_result");
    if blocks.is_empty() {
        return Opening {
            history,
            prompt: others,
            resume: None,
        };
    }
    blocks.extend(others);
    let fits = |text: &&str| text.len() <= ENV_TEXT && !text.trim().is_empty() && !text.contains('\0');
    let resume = blocks.last().and_then(text_block).filter(fits).map(str::to_string);
    if resume.is_some() {
        blocks.pop();
    }
    history.push(json!({"role": "user", "content": blocks}));
    Opening {
        history,
        prompt: Vec::new(),
        resume: Some(resume.unwrap_or_default()),
    }
}

/// Messages as the lines of a session file of the program's.
fn session_lines(history: &[Value], model: &str, workdir: &Path) -> String {
    let session = uuid::Uuid::new_v4().to_string();
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let mut parent = Value::Null;
    let mut out = String::new();
    for message in history {
        let assistant = message.get("role").and_then(Value::as_str) == Some("assistant");
        let content = blocks_of(message);
        let called = content.iter().any(|b| kind_of(b) == "tool_use");
        let message = if assistant {
            json!({"id": format!("msg_{}", uuid::Uuid::new_v4().simple()), "type": "message", "role": "assistant",
                   "model": model, "content": content, "stop_sequence": null,
                   "stop_reason": if called { "tool_use" } else { "end_turn" },
                   "usage": {"input_tokens": 0, "output_tokens": 0}})
        } else {
            json!({"role": "user", "content": content})
        };
        let id = uuid::Uuid::new_v4().to_string();
        out.push_str(&json_text(&json!({
            "parentUuid": parent, "isSidechain": false, "type": if assistant { "assistant" } else { "user" },
            "message": message, "uuid": id, "timestamp": now, "sessionId": session, "cwd": workdir,
        })));
        out.push('\n');
        parent = json!(id);
    }
    out
}

/// Claude on the person's plan.
#[derive(Default)]
pub struct ClaudeAgent {
    /// The shape of the transcript and of a reply are the Messages API's.
    api: Anthropic,
    /// The program to run; None finds it.
    pub program: Option<PathBuf>,
    live: Mutex<Option<Live>>,
}

/// A request, ready for either kind of process.
struct Ask {
    wire: Map<String, Value>,
    messages: Vec<Value>,
    hashes: Vec<u64>,
    settings: u64,
    workdir: PathBuf,
    home: PathBuf,
    summaries: bool,
    /// How often the program may retry a request.
    retries: Option<i64>,
}

impl ClaudeAgent {
    fn slot(&self) -> std::sync::MutexGuard<'_, Option<Live>> {
        self.live.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The transcript as the program gets it: what the Messages API would, with every note as user text.
    fn ask(&self, agent: &dyn AgentHost) -> Ask {
        let mut wire = self.api.params(agent);
        let mut messages = match wire.remove("messages") {
            Some(Value::Array(messages)) => messages,
            _ => Vec::new(),
        };
        for message in &mut messages {
            if message.get("role").and_then(Value::as_str) == Some("system") {
                message["role"] = json!("user");
            }
        }
        let workdir = ImageHost::workdir(agent);
        let summaries = agent.cfg().get("reasoning_summary").is_some_and(truthy);
        wire.remove("cache_control"); // The program places its own.
        let settings = hash(&json!([&wire, &workdir, summaries]));
        wire.insert("messages".into(), Value::Array(messages.clone()));
        Ask {
            hashes: messages.iter().map(hash).collect(),
            wire,
            messages,
            settings,
            workdir,
            home: ImageHost::home(agent).to_path_buf(),
            summaries,
            retries: agent.cfg().get("request_max_retries").and_then(Value::as_i64),
        }
    }

    /// Start a process that has the whole transcript.
    async fn open(&self, ask: &Ask, cancel: Option<&CancelSignal>) -> Result<Live, Stop> {
        let program = self
            .program
            .clone()
            .or_else(find_program)
            .ok_or_else(|| Stop::Failed(ProviderError::Other(missing())))?;
        let mut messages = ask.messages.clone();
        self.api.strip_reasoning(&mut messages);
        let opening = opening(&sendable(&messages));
        let said = |key: &str| ask.wire.get(key).and_then(Value::as_str).unwrap_or("").to_string();
        let model = said("model");
        let mut command = base_command(&program, &ask.workdir);
        command.arg(format!("--model={model}"));
        if let Some(effort) = effort(&ask.wire) {
            command.arg(format!("--effort={effort}"));
        }
        if ask.summaries {
            command.arg("--thinking-display=summarized");
        }
        if let Some(retries) = ask.retries {
            command.env("CLAUDE_CODE_MAX_RETRIES", retries.clamp(0, 100).to_string());
        }
        if let Some(most) = ask.wire.get("max_tokens").and_then(Value::as_i64) {
            command.env("CLAUDE_CODE_MAX_OUTPUT_TOKENS", most.to_string());
        }
        let tools: Vec<Value> = ask
            .wire
            .get("tools")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|t| {
                json!({"name": t.get("name"), "description": t.get("description"),
                       "inputSchema": t.get("input_schema"),
                       "_meta": {"anthropic/maxResultSizeChars": RESULT_CHARS}})
            })
            .collect();
        if !tools.is_empty() {
            let allowed: Vec<String> = tools
                .iter()
                .filter_map(|t| Some(format!("mcp__{SERVER}__{}", t.get("name")?.as_str()?)))
                .collect();
            let server = json!({"mcpServers": {SERVER: {"type": "sdk", "name": SERVER}}});
            command.arg("--mcp-config").arg(json_text(&server));
            command.arg(format!("--allowedTools={}", allowed.join(",")));
        }
        // Private to the person, and gone as soon as the program has read them.
        let (home, prompt) = (ask.home.clone(), said("system"));
        let history = session_lines(&opening.history, &model, &ask.workdir);
        let resumed = !history.is_empty();
        let written = tokio::task::spawn_blocking(move || -> std::io::Result<tempfile::TempDir> {
            let files = tempfile::Builder::new().prefix(".claude-").tempdir_in(home)?;
            std::fs::write(files.path().join("prompt.md"), prompt)?;
            if !history.is_empty() {
                std::fs::write(files.path().join("history.jsonl"), history)?;
            }
            Ok(files)
        });
        let unwritten =
            |err: &dyn std::fmt::Display| ProviderError::Other(format!("the request was not written: {err}"));
        let files = written
            .await
            .map_err(|err| unwritten(&err))?
            .map_err(|err| unwritten(&err))?;
        command.arg("--system-prompt-file").arg(files.path().join("prompt.md"));
        if resumed {
            command.arg("--resume").arg(files.path().join("history.jsonl"));
        }
        if let Some(words) = &opening.resume {
            command.env("CLAUDE_CODE_RESUME_INTERRUPTED_TURN", "1");
            if !words.is_empty() {
                command.env("CLAUDE_CODE_RESUME_PROMPT", words);
            }
        }
        let mut live = Live::spawn(&mut command, tools)?;
        live.files = Some(files);
        live.settings = ask.settings;
        signed_in(&live.handshake(cancel).await?)?;
        if opening.resume.is_none() {
            live.say(&opening.prompt).await?;
        }
        Ok(live)
    }

    async fn call(&self, agent: &mut dyn AgentHost, ask: &Ask) -> Result<Value, ProviderError> {
        let mut running = self.slot().take().filter(|live| live.knows(ask.settings, &ask.hashes));
        let next = running
            .as_ref()
            .and_then(|live| live.next_of(&ask.messages[live.known.len()..]));
        if let (Some(mut live), Some(next)) = (running.take(), next) {
            let reply = match live.go_on(next).await {
                Ok(()) => live.reply(agent).await,
                Err(stop) => Err(stop),
            };
            match reply {
                Ok(message) => return Ok(self.keep(live, ask, message)),
                Err(Stop::Gone(_)) => {} // A new one has all it needs in the transcript.
                Err(Stop::Failed(err)) => return Err(err),
            }
        }
        let cancel = agent.cancel_signal();
        let mut live = self.open(ask, cancel.as_ref()).await?;
        let message = live.reply(agent).await?;
        Ok(self.keep(live, ask, message))
    }

    /// Keep the process for the next request when it will wait for one, and return the reply.
    fn keep(&self, mut live: Live, ask: &Ask, message: Value) -> Value {
        let (items, calls, _) = self.api.digest(&message, true);
        // After any other end it would go on by itself: to finish a cut answer, or to try another model.
        let waits = matches!(
            message.get("stop_reason").and_then(Value::as_str),
            Some("tool_use" | "end_turn" | "stop_sequence")
        );
        // It answers a call it cannot read by itself.
        let readable = !blocks_of(&message).iter().any(|b| b.get("_raw_input").is_some());
        if waits && readable {
            live.known = ask.hashes.clone();
            live.known.extend(sendable(&items).iter().map(hash));
            live.open = calls.into_iter().filter_map(|call| call.call_id).collect();
            live.ending = live.open.is_empty();
            *self.slot() = Some(live);
        }
        message
    }
}

/// The effort to ask for. Thinking cannot be turned off here, so "none" is the least there is.
fn effort(wire: &Map<String, Value>) -> Option<String> {
    if wire.get("thinking").is_some_and(|t| kind_of(t) == "disabled") {
        return Some("low".into());
    }
    let effort = wire.get("output_config")?.get("effort")?.as_str()?;
    matches!(effort, "low" | "medium" | "high" | "xhigh" | "max").then(|| effort.to_string())
}

impl Provider for ClaudeAgent {
    fn name(&self) -> &'static str {
        CLAUDE_AGENT
    }

    fn api_base(&self) -> &str {
        ""
    }

    fn api_key_env(&self) -> &str {
        ""
    }

    fn image_part(&self) -> &'static str {
        self.api.image_part()
    }

    fn user(&self, parts: Vec<Value>) -> Value {
        self.api.user(parts)
    }

    fn note(&self, text: &str) -> Value {
        self.api.note(text)
    }

    fn add_note(&self, agent: &mut dyn AgentHost, text: &str) {
        // The program takes no system message from outside.
        agent.push_note_item(self.note(text));
    }

    fn tool_result(&self, call_id: Option<&str>, output: &str) -> Value {
        self.api.tool_result(call_id, output)
    }

    fn digest(&self, response: &Value, keep_reasoning: bool) -> Digest {
        self.api.digest(response, keep_reasoning)
    }

    fn open_calls(&self, items: &[Value]) -> Vec<String> {
        self.api.open_calls(items)
    }

    fn pair_calls(&self, items: &mut Vec<Value>, text: &str) -> usize {
        self.api.pair_calls(items, text)
    }

    fn strip_images(&self, items: &mut Vec<Value>) -> usize {
        self.api.strip_images(items)
    }

    fn strip_reasoning(&self, items: &mut Vec<Value>) -> usize {
        self.api.strip_reasoning(items)
    }

    fn send<'a>(
        &'a self,
        agent: &'a mut dyn AgentHost,
        _token: Option<&str>,
        _kind: &str,
    ) -> PinFuture<'a, Result<Value, ProviderError>> {
        let ask = self.ask(agent);
        if let Some(problem) = refused(&ask.messages) {
            return Box::pin(async move { Err(api_error(400, "invalid_request_error", &problem)) });
        }
        agent.sending(&ask.wire, "messages", None);
        Box::pin(async move {
            let message = self.call(agent, &ask).await?;
            Ok(Anthropic::normalized(&message))
        })
    }
}

#[cfg(test)]
#[path = "providers_claude/tests.rs"]
mod tests;
