//! Against a stand-in for the `claude` program: a script that speaks the same lines.

use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

fn body(err: &ProviderError) -> &str {
    match err {
        ProviderError::Status(http) => &http.body,
        other => panic!("{other}"),
    }
}

fn says(role: &str, text: &str) -> Value {
    json!({"role": role, "content": [{"type": "text", "text": text}]})
}

fn calls(ids: &[&str]) -> Value {
    let blocks: Vec<Value> = ids
        .iter()
        .map(|id| json!({"type": "tool_use", "id": id, "name": "bash", "input": {"command": "ls"}}))
        .collect();
    json!({"role": "assistant", "content": blocks})
}

fn result(id: &str, text: &str) -> Value {
    json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": id, "content": text}]})
}

#[test]
fn what_would_move_the_program_off_its_own_sign_in_is_not_passed_on() {
    for name in [
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_BASE_URL",
        "ANTHROPIC_AUTH_TOKEN",
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "CLAUDE_AGENT_SDK_VERSION",
        "CLAUDECODE",
    ] {
        assert!(redirects(name), "{name}");
    }
    for name in ["CLAUDE_CONFIG_DIR", "HOME", "PATH", "HTTPS_PROXY"] {
        assert!(!redirects(name), "{name}");
    }
}

#[test]
fn only_a_claude_plan_counts_as_signed_in() {
    let account = |account: Value| signed_in(&json!({"account": account}));
    let plan = json!({"apiProvider": "firstParty", "subscriptionType": "Claude Pro"});
    assert_eq!(account(plan).unwrap(), "Claude Pro");
    for other in [
        json!({"apiProvider": "firstParty", "tokenSource": "none"}),
        json!({"apiProvider": "firstParty", "subscriptionType": "Claude Pro", "apiKeySource": "ANTHROPIC_API_KEY"}),
        json!({"apiProvider": "bedrock", "subscriptionType": "Claude Pro"}),
        json!({}),
    ] {
        let err = account(other.clone()).unwrap_err();
        assert_eq!(err.status(), Some(401), "{other}");
        assert!(body(&err).contains(LOGIN), "{}", body(&err));
    }
}

#[test]
fn a_transcript_the_api_would_refuse_is_refused_here() {
    let whole = [
        says("user", "go"),
        calls(&["a", "b"]),
        result("a", "1"),
        result("b", "2"),
        says("user", "and?"),
    ];
    assert_eq!(refused(&whole), None);
    let unanswered = refused(&[says("user", "go"), calls(&["a", "b"]), result("a", "1")]).unwrap();
    assert!(
        unanswered.contains("`tool_use` ids were found without `tool_result` blocks"),
        "{unanswered}"
    );
    let orphan = refused(&[says("user", "go"), says("assistant", "no"), result("a", "1")]).unwrap();
    assert!(orphan.contains("unexpected `tool_use_id`"), "{orphan}");
    assert!(refused(&[says("user", "go"), says("assistant", "done")]).is_some());
    assert!(refused(&[]).is_some());
}

#[test]
fn a_new_process_gets_the_transcript_and_what_to_answer() {
    let fresh = opening(&[says("user", "context"), says("user", "go")]);
    assert_eq!((fresh.history.len(), fresh.prompt.len(), fresh.resume), (0, 2, None));

    let next = opening(&[says("user", "go"), says("assistant", "done"), says("user", "more")]);
    assert_eq!((next.history.len(), next.prompt.len(), next.resume), (2, 1, None));

    // After a tool call the program goes on by itself; the last note is what it goes on with.
    let mut turn = vec![says("user", "go"), calls(&["a"]), result("a", "1")];
    assert_eq!(opening(&turn).resume.as_deref(), Some(""));
    turn.push(says("user", "[harness] turn 1"));
    let opened = opening(&turn);
    assert_eq!(opened.resume.as_deref(), Some("[harness] turn 1"));
    assert_eq!(opened.history.last().unwrap(), &turn[2]);
    // One too long for the environment stays in the history.
    turn[3] = says("user", &"x".repeat(ENV_TEXT + 1));
    let opened = opening(&turn);
    assert_eq!(opened.resume.as_deref(), Some(""));
    assert_eq!(opened.history.last().unwrap()["content"].as_array().unwrap().len(), 2);
}

#[test]
fn a_history_is_a_chain_of_messages() {
    let lines = session_lines(
        &[says("user", "go"), calls(&["a"]), result("a", "1")],
        "claude-opus-5-6",
        Path::new("/w"),
    );
    let rows: Vec<Value> = lines.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(rows.len(), 3);
    assert!(rows[0]["parentUuid"].is_null());
    assert_eq!(rows[1]["parentUuid"], rows[0]["uuid"]);
    assert_eq!(rows[2]["parentUuid"], rows[1]["uuid"]);
    assert_eq!(rows[1]["message"]["stop_reason"], "tool_use");
    assert_eq!(session_lines(&[], "m", Path::new("/w")), "");
}

#[test]
fn an_error_keeps_its_status_and_a_lost_network_is_told_apart() {
    let failed = |status: Value, text: &str| {
        let result = json!({"is_error": true, "result": text, "api_error_status": status,
                            "terminal_reason": "api_error"});
        ProviderError::from(failure(&result))
    };
    let limit = failed(json!(429), "You've hit your limit");
    assert_eq!(limit.status(), Some(429));
    assert!(body(&limit).contains("usage_limit_reached"));
    assert_eq!(failed(json!(529), "overloaded").status(), Some(529));
    for text in ["API Error: Connection refused", "API Error: Unable to connect to API"] {
        assert!(crate::agent::connection_failure(&failed(Value::Null, text)), "{text}");
    }
}

#[test]
fn an_image_goes_into_a_result_as_mcp_has_it() {
    let source = json!({"type": "base64", "media_type": "image/png", "data": "aGk="});
    assert_eq!(
        mcp_block(&json!({"type": "image", "source": source})).unwrap(),
        json!({"type": "image", "data": "aGk=", "mimeType": "image/png"})
    );
    let by_address = json!({"type": "image", "source": {"type": "url", "url": "https://example.com/a.png"}});
    assert_eq!(mcp_block(&by_address), None);
}

#[test]
fn thinking_that_cannot_be_turned_off_is_kept_low() {
    let wire = |value: Value| value.as_object().unwrap().clone();
    assert_eq!(
        effort(&wire(json!({"thinking": {"type": "disabled"}}))).as_deref(),
        Some("low")
    );
    let asked = |level: &str| effort(&wire(json!({"output_config": {"effort": level}})));
    assert_eq!(asked("xhigh").as_deref(), Some("xhigh"));
    assert_eq!(asked("minimal"), None);
    assert_eq!(effort(&wire(json!({}))), None);
}

/// The stand-in. Told "go" it calls the tool and waits for the result, whatever else it is told meanwhile; told "die"
/// it ends after its answer; told "hang" it never answers; anything else it answers. It keeps what it was started with
/// and told beside itself.
#[cfg(unix)]
const PROGRAM: &str = r#"#!/usr/bin/env bash
d=$(dirname "$0")
{ printf '%s ' "$@"; echo; } >> "$d/started"
printf '%s\n' "${CLAUDE_CODE_RESUME_PROMPT-}" >> "$d/resumed"
n=0
waiting=
event() { printf '{"type":"stream_event","event":%s,"parent_tool_use_id":null}\n' "$1"; }
reply() { # the content block, its delta, why it stopped
  n=$((n+1))
  event '{"type":"message_start","message":{"id":"m","type":"message","role":"assistant","model":"claude","content":[],"usage":{"input_tokens":3,"output_tokens":1}}}'
  event "{\"type\":\"content_block_start\",\"index\":0,\"content_block\":$1}"
  event "{\"type\":\"content_block_delta\",\"index\":0,\"delta\":$2}"
  event '{"type":"content_block_stop","index":0}'
  event "{\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"$3\"},\"usage\":{\"output_tokens\":5}}"
  event '{"type":"message_stop"}'
}
text() {
  reply '{"type":"text","text":""}' "{\"type\":\"text_delta\",\"text\":\"answer $n\"}" end_turn
  echo '{"type":"result","subtype":"success","is_error":false,"result":"answer"}'
}
[ -n "${CLAUDE_CODE_RESUME_INTERRUPTED_TURN-}" ] && goes_on=1
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$d/told"
  case $waiting$line in 1*'"client_composed"'*) continue ;; esac
  case $line in
    *'"initialize"'*)
      echo "{\"type\":\"control_response\",\"response\":{\"subtype\":\"success\",\"request_id\":\"start\",\"response\":{\"account\":$(cat "$d/account"),\"models\":[{\"value\":\"default\",\"resolvedModel\":\"claude-opus-5-6\",\"displayName\":\"Default\"},{\"value\":\"opus\",\"resolvedModel\":\"claude-opus-5-6\",\"displayName\":\"Opus\",\"supportedEffortLevels\":[\"low\",\"max\"]}]}}}"
      [ -n "${goes_on-}" ] && text ;;
    *'"get_usage"'*)
      if [ -e "$d/old" ]; then echo '{"type":"control_response","response":{"subtype":"error","request_id":"usage","error":"unknown request"}}'
      else echo '{"type":"control_response","response":{"subtype":"success","request_id":"usage","response":{"rate_limits":{"five_hour":{"utilization":19}}}}}'; fi ;;
    *'"client_composed"'*'hang'*) ;;
    *'"client_composed"'*'limit'*)
      echo '{"type":"result","is_error":true,"result":"You have hit your limit","api_error_status":429,"terminal_reason":"api_error"}' ;;
    *'"client_composed"'*'go'*)
      reply '{"type":"tool_use","id":"t1","name":"bash","input":{}}' '{"type":"input_json_delta","partial_json":"{\"command\":\"ls\"}"}' tool_use
      echo '{"type":"control_request","request_id":"c1","request":{"subtype":"mcp_message","server_name":"drakon","message":{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"bash","arguments":{"command":"ls"},"_meta":{"claudecode/toolUseId":"t1"}}}}}'
      waiting=1 ;;
    *'"client_composed"'*'die'*) text; exit 0 ;;
    *'"client_composed"'*) text ;;
    *'"mcp_response"'*) waiting=; text ;;
  esac
done
"#;

#[cfg(unix)]
struct Host {
    dir: tempfile::TempDir,
    cfg: Map<String, Value>,
    items: Vec<Value>,
    stop: Option<CancelSignal>,
}

#[cfg(unix)]
impl Host {
    fn new() -> (Self, ClaudeAgent) {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("claude");
        // Another process writes it: a file this one had open for writing may still be open in a child that another
        // test is starting right now, and such a file cannot be run ("text file busy").
        let written = std::process::Command::new("sh")
            .args(["-c", r#"printf %s "$1" > "$0" && chmod 755 "$0""#])
            .args([program.as_os_str(), PROGRAM.as_ref()])
            .status();
        assert!(written.unwrap().success());
        let account = json!({"apiProvider": "firstParty", "subscriptionType": "Claude Pro"});
        std::fs::write(dir.path().join("account"), account.to_string()).unwrap();
        let cfg = json!({"model": "claude-opus-5-6", "reasoning_effort": "low"});
        let host = Self {
            dir,
            cfg: cfg.as_object().unwrap().clone(),
            items: Vec::new(),
            stop: None,
        };
        let provider = ClaudeAgent {
            program: Some(program),
            ..Default::default()
        };
        (host, provider)
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.dir.path().join(name)).unwrap_or_default()
    }

    fn started(&self) -> usize {
        self.read("started").lines().count()
    }

    /// Send the transcript with `rows` added, and add the reply.
    async fn send(&mut self, provider: &ClaudeAgent, rows: Vec<Value>) -> Result<Value, ProviderError> {
        self.items.extend(rows);
        let reply = provider.send(self, None, "").await?;
        self.items.extend(provider.digest(&reply, true).0);
        Ok(reply)
    }
}

#[cfg(unix)]
impl ImageHost for Host {
    fn items(&self) -> &[Value] {
        &self.items
    }
    fn home(&self) -> &Path {
        self.dir.path()
    }
    fn workdir(&self) -> PathBuf {
        self.dir.path().to_path_buf()
    }
    fn image_max_bytes(&self) -> Option<i64> {
        None
    }
    fn provider_name(&self) -> &str {
        CLAUDE_AGENT
    }
}

#[cfg(unix)]
impl AgentHost for Host {
    fn cfg(&self) -> &Map<String, Value> {
        &self.cfg
    }
    fn prompt(&self) -> &str {
        "be brief"
    }
    fn tools(&self) -> Vec<Value> {
        vec![json!({"type": "function", "name": "bash", "description": "run", "parameters": {"type": "object"}})]
    }
    fn session_id(&self) -> String {
        "00000000-0000-4000-8000-000000000000".into()
    }
    fn sending(&self, _body: &Map<String, Value>, _key: &str, _points: Option<&[usize]>) {}
    fn on_stream(&self, _kind: &str, _data: &Value) {}
    fn account(&mut self, _response: &Value) {}
    fn request_ends(&self) -> Vec<usize> {
        Vec::new()
    }
    fn set_request_ends(&mut self, _ends: Vec<usize>) {}
    fn append_to_last_note(&mut self, _text: &str) {}
    fn push_note_item(&mut self, item: Value) {
        self.items.push(item);
    }
    fn is_cancelled(&self) -> bool {
        self.stop.as_ref().is_some_and(CancelSignal::is_cancelled)
    }
    fn cancel_signal(&self) -> Option<CancelSignal> {
        self.stop.clone()
    }
}

#[cfg(unix)]
fn left_behind(dir: &Path) -> usize {
    let entries = std::fs::read_dir(dir).unwrap().flatten();
    entries
        .filter(|e| e.file_name().to_string_lossy().starts_with(".claude-"))
        .count()
}

#[cfg(unix)]
#[tokio::test]
async fn one_process_answers_as_long_as_the_transcript_only_grows() {
    let (mut host, provider) = Host::new();
    let reply = host.send(&provider, vec![says("user", "go")]).await.unwrap();
    assert_eq!(reply["output"][0]["input"], json!({"command": "ls"}));
    assert_eq!(left_behind(host.dir.path()), 0, "the prompt is gone once it was read");

    let note = says("user", "[harness] turn 1");
    host.send(
        &provider,
        vec![result("t1", "file.txt"), note, says("user", "faster please")],
    )
    .await
    .unwrap();
    let told = host.read("told");
    let lines: Vec<&str> = told.lines().collect();
    // What the person said while it worked goes first, so that it is there when the call returns.
    assert!(lines[2].contains("faster please"), "{told}");
    let answer: Value = serde_json::from_str(lines[3]).unwrap();
    let rpc = &answer["response"]["response"]["mcp_response"];
    assert_eq!(rpc["id"], 7);
    assert_eq!(
        rpc["result"]["content"],
        json!([{"type": "text", "text": "file.txt"}, {"type": "text", "text": "[harness] turn 1"}])
    );

    // The end of the last turn is still to be read; it is not the end of this one.
    let reply = host.send(&provider, vec![says("user", "thanks")]).await.unwrap();
    assert!(reply["output"][0]["text"].as_str().unwrap().starts_with("answer"));
    assert_eq!(host.started(), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn an_edited_transcript_starts_a_new_process_with_it() {
    let (mut host, provider) = Host::new();
    host.send(&provider, vec![says("user", "go")]).await.unwrap();
    host.items[0] = says("user", "go, shortened");
    host.send(&provider, vec![result("t1", "ok"), says("user", "[harness] loaded")])
        .await
        .unwrap();
    assert_eq!(host.started(), 2);
    assert!(host.read("started").lines().last().unwrap().contains("--resume"));
    assert_eq!(host.read("resumed").lines().last(), Some("[harness] loaded"));
    assert_eq!(left_behind(host.dir.path()), 0);

    // So does another model.
    host.cfg.insert("model".into(), json!("claude-sonnet-5-6"));
    host.send(&provider, vec![says("user", "on")]).await.unwrap();
    assert_eq!(host.started(), 3);
}

#[cfg(unix)]
#[tokio::test]
async fn a_process_that_ended_is_replaced() {
    let (mut host, provider) = Host::new();
    host.send(&provider, vec![says("user", "die")]).await.unwrap();
    host.send(&provider, vec![says("user", "still there?")]).await.unwrap();
    assert_eq!(host.started(), 2);
}

#[cfg(unix)]
#[tokio::test]
async fn nothing_is_sent_when_it_is_not_signed_in_to_a_plan() {
    let (mut host, provider) = Host::new();
    let account = json!({"apiProvider": "firstParty", "tokenSource": "none"});
    std::fs::write(host.dir.path().join("account"), account.to_string()).unwrap();
    let err = host.send(&provider, vec![says("user", "private")]).await.unwrap_err();
    assert_eq!(err.status(), Some(401));
    assert!(!host.read("told").contains("private"));
    let program = provider.program.as_deref();
    assert!(matches!(plan(program).await, Err(PlanError::SignedOut(_))));
}

#[cfg(unix)]
#[tokio::test]
async fn a_reached_limit_is_reported() {
    let (mut host, provider) = Host::new();
    let err = host.send(&provider, vec![says("user", "limit")]).await.unwrap_err();
    assert_eq!(err.status(), Some(429));
    assert!(body(&err).contains("You have hit your limit"));
}

#[cfg(unix)]
#[tokio::test]
async fn stopping_ends_the_process() {
    let (mut host, provider) = Host::new();
    let stop = CancelSignal::new(Arc::new(AtomicBool::new(false)), Arc::new(tokio::sync::Notify::new()));
    host.stop = Some(stop.clone());
    let told = host.dir.path().join("told");
    tokio::spawn(async move {
        while !std::fs::read_to_string(&told).unwrap_or_default().contains("hang") {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        stop.flag.store(true, Ordering::SeqCst);
        stop.notify.notify_waiters();
    });
    let err = host.send(&provider, vec![says("user", "hang")]).await.unwrap_err();
    assert!(matches!(err, ProviderError::Cancelled), "{err}");
    assert!(provider.slot().is_none());
}

#[cfg(unix)]
#[tokio::test]
async fn the_plan_and_its_models_are_known_without_asking_a_model() {
    let (host, provider) = Host::new();
    let plan = plan(provider.program.as_deref()).await.unwrap();
    assert_eq!(plan.name, "Claude Pro");
    assert_eq!(plan.models.len(), 1, "\"default\" is one of the others: {plan:?}");
    assert_eq!(
        (plan.models[0].id.as_str(), plan.models[0].name.as_str()),
        ("claude-opus-5-6", "Opus")
    );
    assert_eq!(plan.models[0].efforts, ["low", "max"]);
    assert!(!host.read("told").contains("client_composed"));
}

#[cfg(unix)]
#[tokio::test]
async fn what_is_left_of_the_plan_is_read_without_asking_a_model() {
    let (host, provider) = Host::new();
    let (name, limits) = usage(provider.program.as_deref()).await.unwrap();
    assert_eq!(
        (name.as_str(), &limits["five_hour"]["utilization"]),
        ("Claude Pro", &json!(19))
    );
    assert!(!host.read("told").contains("client_composed"));

    // A program from before it could say.
    std::fs::write(host.dir.path().join("old"), "").unwrap();
    let err = usage(provider.program.as_deref()).await.unwrap_err();
    assert!(
        matches!(&err, PlanError::Failed(why) if why.contains("unknown request")),
        "{err}"
    );
}
