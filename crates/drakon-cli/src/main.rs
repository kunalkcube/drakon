//! `drakon` CLI: Clap dispatch, headless `-p`, interactive Ratatui TUI, and hidden child entrypoints.

mod args;
mod commands;
mod connect;
mod headless;
mod keys;
mod ops;
mod status;
#[cfg(test)]
mod tests;
mod tui_bridge;
mod update;

use std::io::IsTerminal;

use args::{Cli, Commands};
use drakon_core::session;

fn exit(code: i32) -> ! {
    std::process::exit(code);
}

#[tokio::main]
async fn main() {
    let raw: Vec<String> = std::env::args().skip(1).collect();

    // Hidden child entrypoint checked before Clap parsing.
    #[cfg(feature = "acp")]
    if raw.first().map(String::as_str) == Some("__acp_mcp__") {
        let code = ops::dispatch_acp_mcp(&raw[1..]).await;
        exit(code);
    }
    #[cfg(not(feature = "acp"))]
    if raw.first().map(String::as_str) == Some("__acp_mcp__") {
        eprintln!("This Drakon binary was built without the `acp` feature.");
        exit(2);
    }

    let cli = match args::parse_cli(&raw) {
        Ok(c) => c,
        Err(err) => {
            let code = err.exit_code();
            let _ = err.print();
            exit(code);
        }
    };

    // Give the first message once: either after -p, or implicitly without -p.
    if cli.first.is_some() && cli.task.is_some() {
        eprintln!(
            "error: give the task once: after -p, or as {:?} without -p",
            cli.first.as_deref().unwrap_or_default()
        );
        exit(2);
    }

    if let Err(err) = session::read_settings() {
        eprintln!("{}", err.0);
        exit(2);
    }

    // A task given on standard input is taken only where the session would otherwise wait for one: `drakon -p -`
    // (read by the print mode itself), or a bare `drakon` whose stdin is piped. A subcommand reads its own stdin
    // (mcp call ... -), and so does a bare `drakon -c` or `--resume`, which is an interactive session.
    let mut cli = cli;
    if cli.command.is_none()
        && cli.task.is_none()
        && cli.first.is_none()
        && !cli.cont
        && cli.resume.is_none()
        && !std::io::stdin().is_terminal()
    {
        let mut buf = String::new();
        if std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf).is_ok() && !buf.trim().is_empty() {
            cli.task = Some(buf);
        }
    }

    let code = dispatch(cli).await;
    exit(code);
}

async fn dispatch(mut cli: Cli) -> i32 {
    if let Some(cmd) = cli.command.take() {
        return match cmd {
            Commands::Login(a) => commands::cmd_login(a).await,
            Commands::Logout(a) => commands::cmd_logout(a).await,
            Commands::Status => commands::cmd_status(false),
            Commands::Whoami => commands::cmd_status(true),
            Commands::Models(a) => commands::cmd_models(a).await,
            Commands::Connections(a) => commands::cmd_connections(a),
            Commands::Sessions(a) => commands::cmd_sessions(a),
            Commands::Resume(a) => {
                let dir = match commands::resolve_session(Some(&a.id)) {
                    Ok(d) => d,
                    Err(rc) => return rc,
                };
                let dir = if a.fork {
                    match session::fork(&dir, session::ForkOptions::default()) {
                        Ok(new_dir) => {
                            println!("Forked {} into {}.", dir.display(), new_dir.display());
                            new_dir
                        }
                        Err(err) => {
                            eprintln!("Could not fork session: {err}");
                            return 1;
                        }
                    }
                } else {
                    dir
                };
                let cwd = std::env::current_dir().unwrap_or_default();
                let mut cli2 = cli;
                cli2.command = None;
                cli2.resume = Some(
                    dir.file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                );
                let overrides = headless::overrides_from_cli(
                    cli2.session_model.as_deref(),
                    cli2.session_effort.map(|e| e.as_str()),
                    cli2.provider.map(|p| p.as_str()),
                    cli2.api_base.as_deref(),
                    cli2.api_key_env.as_deref(),
                    cli2.max_turns,
                );
                if should_run_headless(&cli2, std::io::stdin().is_terminal()) {
                    let task = cli2.task.clone().or(cli2.first.clone()).unwrap_or_default();
                    return headless::run_print(
                        &task,
                        &cwd,
                        overrides,
                        cli2.json,
                        false,
                        cli2.resume.as_deref(),
                        false,
                        cli2.no_project,
                        cli2.quiet,
                    )
                    .await;
                }
                if !std::io::stdin().is_terminal() {
                    eprintln!("The interactive session needs a terminal; use `drakon -p \"<task>\"` for scripts.");
                    return 2;
                }
                tui_bridge::run_interactive(&cwd, &cli2, overrides).await
            }
            Commands::Fork(a) => {
                let dir = match commands::resolve_session(Some(&a.id)) {
                    Ok(d) => d,
                    Err(rc) => return rc,
                };
                match session::fork(&dir, session::ForkOptions::default()) {
                    Ok(new_dir) => {
                        let name = new_dir
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        println!("{name}");
                        0
                    }
                    Err(err) => {
                        eprintln!("Could not fork session: {err}");
                        1
                    }
                }
            }
            Commands::Delete(a) => {
                let dir = match commands::resolve_session(Some(&a.id)) {
                    Ok(d) => d,
                    Err(rc) => return rc,
                };
                commands::delete_session(&dir, a.yes)
            }
            Commands::Trace(a) => commands::cmd_trace(a),
            Commands::Skills => commands::cmd_skills(),
            Commands::Mcp(a) => ops::cmd_mcp(a).await,
            Commands::Acp(mut a) => {
                if a.session_model.is_none() {
                    a.session_model = cli.session_model.clone();
                }
                if a.session_effort.is_none() {
                    a.session_effort = cli.session_effort.map(|e| e.as_str().to_string());
                }
                if a.provider.is_none() {
                    a.provider = cli.provider;
                }
                if a.api_base.is_none() {
                    a.api_base = cli.api_base.clone();
                }
                if a.api_key_env.is_none() {
                    a.api_key_env = cli.api_key_env.clone();
                }
                ops::cmd_acp(a).await
            }
            Commands::Stats(a) => ops::cmd_stats(a),
            Commands::Limits(a) => ops::cmd_limits(a),
            Commands::Doctor => ops::cmd_doctor(),
            Commands::Gc(a) => ops::cmd_gc(a),
            Commands::Check(a) => ops::cmd_check(a).await,
            Commands::Config(a) => ops::cmd_config(a),
            Commands::Update => update::cmd_update().await,
        };
    }

    let cwd = std::env::current_dir().unwrap_or_default();
    let overrides = headless::overrides_from_cli(
        cli.session_model.as_deref(),
        cli.session_effort.map(|e| e.as_str()),
        cli.provider.map(|p| p.as_str()),
        cli.api_base.as_deref(),
        cli.api_key_env.as_deref(),
        cli.max_turns,
    );
    if cli.provider == Some(args::ProviderArg::Chat) && (cli.api_base.is_none() || cli.session_model.is_none()) {
        eprintln!(
            "--provider openai-chat needs --api-base and --model (for example --api-base https://openrouter.ai/api/v1 \
             --model <model id> --api-key-env OPENROUTER_API_KEY)."
        );
        return 2;
    }
    if let Some(effort) = cli.session_effort {
        if !(cli.cont || cli.resume.is_some()) {
            let mut probe_overrides = overrides.clone();
            probe_overrides.remove("reasoning_effort");
            match session::new_config(&cwd, false, &probe_overrides) {
                Ok(probe) => {
                    let offered = session::model_efforts(&probe).unwrap_or_default();
                    if !offered.iter().any(|e| e == effort.as_str()) {
                        let model = probe.get("model").and_then(|v| v.as_str()).unwrap_or("The model");
                        if offered.is_empty() {
                            eprintln!("The reasoning effort of {model} cannot be set.");
                        } else {
                            eprintln!("{model} takes the reasoning effort {}.", offered.join(", "));
                        }
                        return 2;
                    }
                }
                Err(err) => {
                    eprintln!("{err}");
                    return 2;
                }
            }
        }
    }
    if should_run_headless(&cli, std::io::stdin().is_terminal()) {
        let task = cli.task.clone().or(cli.first.clone()).unwrap_or_default();
        return headless::run_print(
            &task,
            &cwd,
            overrides,
            cli.json,
            cli.cont,
            cli.resume.as_deref(),
            cli.fork,
            cli.no_project,
            cli.quiet,
        )
        .await;
    }
    if !std::io::stdin().is_terminal() {
        eprintln!("The interactive session needs a terminal; use `drakon -p \"<task>\"` for scripts.");
        return 2;
    }
    tui_bridge::run_interactive(&cwd, &cli, overrides).await
}

pub(crate) fn should_run_headless(cli: &args::Cli, stdin_is_tty: bool) -> bool {
    cli.task.is_some() || (!stdin_is_tty && cli.first.is_some())
}
