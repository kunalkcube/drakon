//! Command-line argument parsing and implicit first-message extraction.

use clap::{Args, Parser, Subcommand, ValueEnum};

/// Provider kinds accepted by `--provider` and `check`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum ProviderArg {
    #[value(name = "openai-responses")]
    Responses,
    #[value(name = "openai-chat")]
    Chat,
    #[value(name = "anthropic")]
    Anthropic,
    /// Claude on your own plan, through the claude program you installed and signed in.
    #[value(name = "claude-agent")]
    ClaudeAgent,
}

impl ProviderArg {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Responses => "openai-responses",
            Self::Chat => "openai-chat",
            Self::Anthropic => "anthropic",
            Self::ClaudeAgent => "claude-agent",
        }
    }
}

/// Reasoning effort levels accepted by `--effort`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum EffortArg {
    #[value(name = "none")]
    None,
    #[value(name = "low")]
    Low,
    #[value(name = "medium")]
    Medium,
    #[value(name = "high")]
    High,
    #[value(name = "xhigh")]
    Xhigh,
    #[value(name = "max")]
    Max,
}

impl EffortArg {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }
}

/// Top-level `drakon` parser.
#[derive(Debug, Parser)]
#[command(
    name = "drakon",
    version = drakon_runtime::VERSION,
    about = "An agent harness that leaves the decisions to the model, including what stays in its context.",
    disable_help_subcommand = true,
    disable_version_flag = true
)]
pub struct Cli {
    /// Print the version and exit.
    #[arg(short = 'v', long = "version", action = clap::ArgAction::Version)]
    pub version: Option<bool>,

    /// Run TASK without the interactive UI; activity goes to stderr, the final summary to stdout.
    /// `-p -` reads TASK from standard input.
    #[arg(short = 'p', long = "print", alias = "prompt", value_name = "TASK")]
    pub task: Option<String>,

    /// With -p: print one JSON event per line on stdout.
    #[arg(long)]
    pub json: bool,

    /// Continue the most recent session in this directory (with -p: TASK is its next message).
    #[arg(short = 'c', long = "continue")]
    pub cont: bool,

    /// Resume a session by ID (prefix), or pick one from this directory.
    #[arg(short = 'r', long, num_args = 0..=1, default_missing_value = "", value_name = "SESSION")]
    pub resume: Option<String>,

    /// With --resume or -c: go on in a copy of the session, leaving it as it was.
    #[arg(long = "fork", alias = "fork-session")]
    pub fork: bool,

    /// Model for this session.
    #[arg(short = 'm', long = "model")]
    pub session_model: Option<String>,

    /// Reasoning effort for this session (none: thinking off).
    #[arg(short = 'e', long = "effort", value_enum)]
    pub session_effort: Option<EffortArg>,

    /// The model API provider.
    #[arg(long, value_enum)]
    pub provider: Option<ProviderArg>,

    // Help text as an attribute, not a doc comment: rustdoc would want the URL in <>, which --help would then show.
    #[arg(
        long,
        help = "API base URL, e.g. https://openrouter.ai/api/v1 for --provider openai-chat"
    )]
    pub api_base: Option<String>,

    /// Environment variable that holds the API key.
    #[arg(long)]
    pub api_key_env: Option<String>,

    /// Run the session outside any project folder (in `$DRAKON_HOME/workspaces/<id>`).
    #[arg(long = "no-project")]
    pub no_project: bool,

    /// Draw the interactive session on the alternate screen (full screen).
    #[arg(long = "full-screen", conflicts_with = "inline")]
    pub full_screen: bool,

    /// Draw the interactive session inline in the terminal's scrollback.
    #[arg(long = "inline", conflicts_with = "full_screen")]
    pub inline: bool,

    /// Cap the number of turns in one run.
    #[arg(long = "max-turns")]
    pub max_turns: Option<i64>,

    /// Suppress non-essential status output.
    #[arg(short = 'q', long = "quiet")]
    pub quiet: bool,

    #[command(subcommand)]
    pub command: Option<Commands>,

    /// Implicit first message from `drakon "fix the tests"` (set after `first_message`).
    #[arg(skip)]
    pub first: Option<String>,
}

/// All top-level subcommands.
#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Continue with ChatGPT (your ChatGPT plan), or save an API key.
    Login(LoginArgs),
    /// Revoke and remove the ChatGPT sign-in, or remove a saved API key.
    Logout(LogoutArgs),
    /// Show the sign-in and which API keys are there.
    Status,
    /// Print the active signed-in account (alias for status summary).
    Whoami,
    /// List the models you can use, or sync context windows and effort levels.
    Models(ModelsArgs),
    /// Manage named model connections.
    Connections(ConnectionsArgs),
    /// List or delete sessions.
    Sessions(SessionsArgs),
    /// Resume a session by ID.
    Resume(ResumeArgs),
    /// Fork a session into a copy.
    Fork(ForkArgs),
    /// Delete a session (moves it to trash).
    Delete(DeleteArgs),
    /// What each model call of a session was sent and got back.
    Trace(TraceArgs),
    /// List the skills a session here is told about.
    Skills,
    /// MCP servers: list, add, remove; `tools` and `call` reach one from a command.
    Mcp(McpArgs),
    /// ACP v1 agent over stdio for editors and other clients.
    Acp(AcpArgs),
    /// Token use: Drakon, and Codex and Claude Code from their local logs.
    Stats(StatsArgs),
    /// How much of your ChatGPT or Claude plan is used.
    Limits(LimitsArgs),
    /// Offline environment and security self-check (no API calls).
    Doctor,
    /// Reclaim disk space under ~/.drakon (old trash, orphan traces, snapshots).
    Gc(GcArgs),
    /// Live check of a provider or sign-in with a tiny agent run.
    Check(CheckArgs),
    /// Get, set, or show settings in ~/.drakon/config.json.
    Config(ConfigArgs),
    /// Update Drakon to the latest release.
    Update,
}

#[derive(Debug, Args)]
pub struct LoginArgs {
    /// Service name: chatgpt (default), claude (your Claude plan), openai, anthropic, or another supported provider.
    #[arg(default_value = "chatgpt")]
    pub service: String,
    /// Save a key under this variable's name instead.
    #[arg(long = "key-env")]
    pub key_env: Option<String>,
    /// Make this the provider of new sessions.
    #[arg(long = "default")]
    pub default: bool,
    /// Region of a regional service (bedrock).
    #[arg(long)]
    pub region: Option<String>,
    /// Resource name in an Azure service's address.
    #[arg(long)]
    pub resource: Option<String>,
    /// Deployment name an Azure service calls the model by.
    #[arg(long, alias = "model")]
    pub deployment: Option<String>,
    /// Google Cloud project of a Vertex AI service.
    #[arg(long)]
    pub project: Option<String>,
    /// Register another ChatGPT account.
    #[arg(long = "new-account")]
    pub new_account: bool,
    /// Local callback port (default 1455).
    #[arg(long, default_value_t = 1455)]
    pub port: u16,
    /// Print the sign-in link instead of opening a browser.
    #[arg(long = "no-browser")]
    pub no_browser: bool,
}

#[derive(Debug, Args)]
pub struct LogoutArgs {
    /// Service name: chatgpt (default), openai, anthropic, or another supported provider.
    #[arg(default_value = "chatgpt")]
    pub service: String,
    /// Remove the key saved under this variable's name.
    #[arg(long = "key-env")]
    pub key_env: Option<String>,
}

#[derive(Debug, Args)]
pub struct ModelsArgs {
    /// Provider to list models for.
    #[arg(long, value_enum)]
    pub provider: Option<ProviderArg>,
    /// Refresh models.json context windows and effort levels from the model catalog.
    #[arg(long)]
    pub sync: bool,
    /// Override the catalog JSON URL for --sync.
    #[arg(long = "catalog-url")]
    pub catalog_url: Option<String>,
}

#[derive(Debug, Args)]
pub struct ConnectionsArgs {
    /// Action: list (default), add, remove, activate, models.
    #[arg(default_value = "list")]
    pub action: String,
    /// Connection name or ID.
    pub id: Option<String>,
    /// Provider for add.
    #[arg(long, value_enum)]
    pub provider: Option<ProviderArg>,
    /// API base URL for add.
    #[arg(long = "api-base")]
    pub api_base: Option<String>,
    /// API key environment variable for add.
    #[arg(long = "api-key-env")]
    pub api_key_env: Option<String>,
    /// Model for add.
    #[arg(long)]
    pub model: Option<String>,
    /// Mark connection as default.
    #[arg(long)]
    pub default: bool,
    /// JSON config object for add.
    #[arg(long)]
    pub config: Option<String>,
}

#[derive(Debug, Args)]
pub struct SessionsArgs {
    /// Action: list, rm.
    #[arg(default_value = "list")]
    pub action: String,
    /// Session ID (a unique prefix is enough).
    pub id: Option<String>,
    /// List sessions from every directory.
    #[arg(long)]
    pub all: bool,
    /// Maximum rows to show.
    #[arg(long, default_value_t = 30)]
    pub limit: usize,
    /// rm: do not ask.
    #[arg(short = 'y', long = "yes")]
    pub yes: bool,
}

#[derive(Debug, Args)]
pub struct ResumeArgs {
    /// Session ID prefix.
    pub id: String,
    /// Fork into a copy instead of resuming in place.
    #[arg(long = "fork")]
    pub fork: bool,
}

#[derive(Debug, Args)]
pub struct ForkArgs {
    /// Session ID prefix to fork from.
    pub id: String,
}

#[derive(Debug, Args)]
pub struct DeleteArgs {
    /// Session ID prefix to move to trash.
    pub id: String,
    /// Do not ask for confirmation.
    #[arg(short = 'y', long = "yes")]
    pub yes: bool,
}

#[derive(Debug, Args)]
pub struct TraceArgs {
    /// Session ID (a unique prefix; default: the latest session here).
    pub id: Option<String>,
    /// Print request N exactly as it was sent (JSON).
    #[arg(long)]
    pub request: Option<u64>,
    /// Rebuild every request and check it against its hash.
    #[arg(long)]
    pub verify: bool,
    /// --request: write to this file instead of stdout.
    #[arg(short = 'o', long = "output")]
    pub output: Option<String>,
}

#[derive(Debug, Args)]
pub struct McpArgs {
    #[command(subcommand)]
    pub action: Option<McpAction>,
}

#[derive(Debug, Subcommand)]
pub enum McpAction {
    /// The servers in config.json.
    List,
    /// Add a server: `add NAME -- COMMAND [ARGS...]` or `add NAME --url URL`.
    Add(McpAddArgs),
    /// Remove a server.
    Remove { server: String },
    /// Internal persistent stdio daemon.
    #[command(name = "_daemon")]
    Daemon { server: String },
    /// A server's tools; with a tool's name, its description and input schema.
    Tools(McpToolsArgs),
    /// Call a tool: `call NAME TOOL '{"key": "value"}'`.
    Call(McpCallArgs),
}

#[derive(Debug, Args)]
pub struct McpAddArgs {
    pub server: String,
    /// A server reached over HTTP.
    #[arg(long)]
    pub url: Option<String>,
    /// A header for --url (NAME=VALUE).
    #[arg(long = "header")]
    pub header: Vec<String>,
    /// A variable for the server's process (NAME=VALUE).
    #[arg(long = "env")]
    pub env: Vec<String>,
    /// Keep a stdio server running in the background across calls.
    #[arg(long)]
    pub persistent: bool,
    /// After `--`: the command that starts the server.
    #[arg(allow_hyphen_values = true, trailing_var_arg = true)]
    pub argv: Vec<String>,
}

#[derive(Debug, Args)]
pub struct McpToolsArgs {
    pub server: String,
    pub tool: Option<String>,
    /// Every tool with its schema, as JSON.
    #[arg(long)]
    pub json: bool,
    /// Seconds to wait for the server (default 120).
    #[arg(long, default_value_t = 120.0)]
    pub timeout: f64,
}

#[derive(Debug, Args)]
pub struct McpCallArgs {
    pub server: String,
    pub tool: String,
    /// JSON arguments object, or `-` to read from stdin.
    #[arg(default_value = "{}")]
    pub arguments: String,
    /// Seconds to wait for the server (default 120).
    #[arg(long, default_value_t = 120.0)]
    pub timeout: f64,
}

#[derive(Debug, Args)]
pub struct AcpArgs {
    /// Model for new sessions.
    #[arg(long = "model")]
    pub session_model: Option<String>,
    /// Reasoning effort for new sessions.
    #[arg(long = "effort")]
    pub session_effort: Option<String>,
    /// Model API provider for new sessions.
    #[arg(long, value_enum)]
    pub provider: Option<ProviderArg>,
    /// API base URL for new sessions.
    #[arg(long = "api-base")]
    pub api_base: Option<String>,
    /// API key env var for new sessions.
    #[arg(long = "api-key-env")]
    pub api_key_env: Option<String>,
}

#[derive(Debug, Args)]
pub struct StatsArgs {
    /// Period in days (default 7).
    #[arg(long, default_value_t = 7.0)]
    pub days: f64,
    /// One row per tool and model.
    #[arg(long = "by-model")]
    pub by_model: bool,
}

#[derive(Debug, Args)]
pub struct LimitsArgs {
    /// Service to show limits for: chatgpt (default) or claude.
    #[arg(default_value = "chatgpt")]
    pub service: String,
    /// Bypass cached limits.
    #[arg(long)]
    pub fresh: bool,
    /// Print as JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct GcArgs {
    /// Clean trash and outputs older than this many days (default 30).
    #[arg(long, default_value_t = 30.0)]
    pub days: f64,
    /// Show what would be removed without deleting anything.
    #[arg(long = "dry-run")]
    pub dry_run: bool,
}

#[derive(Debug, Args)]
pub struct CheckArgs {
    /// Service preset (e.g. gemini, deepseek).
    pub service: Option<String>,
    /// Provider override.
    #[arg(long, value_enum)]
    pub provider: Option<ProviderArg>,
    /// API base URL override.
    #[arg(long = "api-base")]
    pub api_base: Option<String>,
    /// API key env var override.
    #[arg(long = "api-key-env")]
    pub api_key_env: Option<String>,
    /// Model slug.
    #[arg(long)]
    pub model: Option<String>,
    /// Reasoning effort (default low).
    #[arg(long, default_value = "low")]
    pub effort: String,
}

#[derive(Debug, Args)]
pub struct ConfigArgs {
    /// Action: show, get, set.
    #[arg(default_value = "show")]
    pub action: String,
    /// Setting key (get/set).
    pub key: Option<String>,
    /// Setting value (set): parsed as JSON when valid, otherwise a string.
    pub value: Option<String>,
}

/// Options whose following token is always their value (used by `first_message`).
const VALUE_OPTIONS: &[&str] = &[
    "-p",
    "--print",
    "--prompt",
    "-m",
    "--model",
    "-e",
    "--effort",
    "--provider",
    "--api-base",
    "--api-key-env",
    "--max-turns",
];

/// All subcommand names (used by `first_message`).
pub const COMMANDS: &[&str] = &[
    "login",
    "logout",
    "status",
    "whoami",
    "models",
    "connections",
    "sessions",
    "resume",
    "fork",
    "delete",
    "trace",
    "skills",
    "mcp",
    "acp",
    "stats",
    "limits",
    "doctor",
    "gc",
    "check",
    "config",
    "update",
    "help",
];

/// Extract an implicit first message when the first positional argument is not a known subcommand
/// (e.g. `drakon "fix the tests"`). Returns the argv without that word and the message.
pub fn first_message(argv: Vec<String>) -> (Vec<String>, Option<String>) {
    let mut i = 0;
    while i < argv.len() {
        let arg = &argv[i];
        if arg == "--" {
            return (argv, None);
        }
        if arg.starts_with('-') {
            let takes_value = VALUE_OPTIONS.contains(&arg.as_str());
            i += if takes_value { 2 } else { 1 };
            // --resume's session ID is optional: skip it only when it is there and not another flag
            if (arg == "--resume" || arg == "-r")
                && i < argv.len()
                && !argv[i].starts_with('-')
                && !COMMANDS.contains(&argv[i].as_str())
            {
                i += 1;
            }
            continue;
        }
        if COMMANDS.contains(&arg.as_str()) {
            return (argv, None);
        }
        let mut rest = argv.clone();
        let msg = rest.remove(i);
        return (rest, Some(msg));
    }
    (argv, None)
}

/// Preprocess `mcp add NAME -- COMMAND ARGS...` so arbitrary flags after `--` are preserved verbatim.
/// Returns `(rewritten_argv, trailing_command)` when the pattern matches.
pub fn extract_mcp_add_command(argv: Vec<String>) -> (Vec<String>, Option<Vec<String>>) {
    let Some(cut) = argv.iter().position(|a| a == "--") else {
        return (argv, None);
    };
    if cut == 0 {
        return (argv, None);
    }
    let is_mcp_add = argv[..cut].iter().any(|a| a == "mcp") && argv[..cut].iter().any(|a| a == "add");
    if !is_mcp_add {
        return (argv, None);
    }
    let command = argv[cut + 1..].to_vec();
    (argv[..cut].to_vec(), Some(command))
}

/// Parse the full argv (excluding `argv[0]`) into a [`Cli`].
pub fn parse_cli(raw_args: &[String]) -> Result<Cli, clap::Error> {
    let (argv, mcp_cmd) = extract_mcp_add_command(raw_args.to_vec());
    let (argv, first) = first_message(argv);
    let mut cli = Cli::try_parse_from(std::iter::once("drakon".to_string()).chain(argv))?;
    cli.first = first;
    if let Some(cmd) = mcp_cmd {
        if let Some(Commands::Mcp(McpArgs {
            action: Some(McpAction::Add(add)),
        })) = cli.command.as_mut()
        {
            add.argv = cmd;
        }
    }
    Ok(cli)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn top_level_flags_and_implicit_first_message() {
        let raw = args(&["fix", "the", "tests"]);
        // first_message only extracts the first word; rest stays and Clap would reject extra positionals.
        let (rest, first) = first_message(raw);
        assert_eq!(first.as_deref(), Some("fix"));
        assert_eq!(rest, args(&["the", "tests"]));

        let (rest, first) = first_message(args(&["fix the tests"]));
        assert_eq!(first.as_deref(), Some("fix the tests"));
        assert!(rest.is_empty());

        let (_rest, first) = first_message(args(&["-m", "gpt-6", "do it"]));
        assert_eq!(first.as_deref(), Some("do it"));

        let (_rest, first) = first_message(args(&["--resume", "abc", "-p", "hello"]));
        assert_eq!(first, None);
        // a flag before --resume does not swallow its session ID (`&&` binds tighter than `||` in Python, so it did)
        let (_rest, first) = first_message(args(&["-c", "--resume", "abc", "-p", "hello"]));
        assert_eq!(first, None);
        let (_rest, first) = first_message(args(&["--model", "m", "-r", "abc"]));
        assert_eq!(first, None);
        // `--resume` alone (no value after it) leaves the message after it alone
        let (_rest, first) = first_message(args(&["--resume"]));
        assert_eq!(first, None);
    }

    #[test]
    fn cli_parses_headless_flags_and_subcommands() {
        let cli = parse_cli(&args(&[
            "-p",
            "fix it",
            "--model",
            "gpt-6-astra",
            "--effort",
            "high",
            "--provider",
            "anthropic",
            "--json",
            "--max-turns",
            "5",
            "--no-project",
        ]))
        .unwrap();
        assert_eq!(cli.task.as_deref(), Some("fix it"));
        assert_eq!(cli.session_model.as_deref(), Some("gpt-6-astra"));
        assert_eq!(cli.session_effort, Some(EffortArg::High));
        assert_eq!(cli.provider, Some(ProviderArg::Anthropic));
        assert!(cli.json);
        assert_eq!(cli.max_turns, Some(5));
        assert!(cli.no_project);

        let cli = parse_cli(&args(&["login", "openai", "--key-env", "MY_KEY", "--default"])).unwrap();
        match cli.command {
            Some(Commands::Login(l)) => {
                assert_eq!(l.service, "openai");
                assert_eq!(l.key_env.as_deref(), Some("MY_KEY"));
                assert!(l.default);
            }
            other => panic!("unexpected: {other:?}"),
        }

        let cli = parse_cli(&args(&[
            "mcp",
            "add",
            "files",
            "--persistent",
            "--",
            "npx",
            "-y",
            "srv",
        ]))
        .unwrap();
        match cli.command {
            Some(Commands::Mcp(McpArgs {
                action: Some(McpAction::Add(add)),
            })) => {
                assert_eq!(add.server, "files");
                assert!(add.persistent);
                assert_eq!(add.argv, vec!["npx", "-y", "srv"]);
            }
            other => panic!("unexpected: {other:?}"),
        }

        let cli = parse_cli(&args(&["config", "set", "theme", "dark"])).unwrap();
        match cli.command {
            Some(Commands::Config(c)) => {
                assert_eq!(c.action, "set");
                assert_eq!(c.key.as_deref(), Some("theme"));
                assert_eq!(c.value.as_deref(), Some("dark"));
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn mcp_add_extracts_command_after_double_dash() {
        let raw = args(&["mcp", "add", "files", "--", "npx", "-y", "@mcp/fs", "--flag"]);
        let (before, cmd) = extract_mcp_add_command(raw);
        assert_eq!(before, args(&["mcp", "add", "files"]));
        assert_eq!(cmd.unwrap(), args(&["npx", "-y", "@mcp/fs", "--flag"]));
    }
}
