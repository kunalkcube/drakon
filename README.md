<p align="center">
  <img src="assets/brand/drakon.svg" alt="Drakon" width="120">
</p>

<h1 align="center">Drakon</h1>

<p align="center">
  <a href="https://github.com/kunalkcube/drakon/actions/workflows/ci.yml"><img src="https://github.com/kunalkcube/drakon/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="MIT license"></a>
  <img src="https://img.shields.io/badge/rust-1.89%2B-orange.svg" alt="Rust 1.89+">
</p>

<p align="center">
  <img src="assets/screenshot.png" alt="Drakon in a terminal: its logo, a short greeting answered by the model, and the next task typed in the message box while the dragon looks over it" width="820">
</p>

A local-first coding agent written in Rust: one `drakon` binary with an interactive terminal UI,
a headless CLI, an ACP stdio server, and an MCP client. No cloud account of its own: you bring a
model connection, and everything else (sessions, settings, credentials) stays on your machine
under `~/.drakon`.

Drakon began as a Rust port of Microsoft's [FreeHand](https://github.com/microsoft/FreeHand) (MIT). It is an
independent project, not affiliated with or endorsed by Microsoft; see [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

## Install

Drakon runs on Linux and macOS (x86_64 and arm64), and on Windows through WSL2. There is no native Windows build.

**Linux and macOS:**

```bash
curl -fsSL https://raw.githubusercontent.com/kunalkcube/drakon/main/install.sh | sh
```

The script downloads the latest release for your platform, checks it against the release's `SHA256SUMS`, and
installs `drakon` to `~/.local/bin`. Set `DRAKON_INSTALL_DIR` to install elsewhere, or `DRAKON_VERSION=v0.1.0` for a
particular release. Linux builds are made against glibc 2.35 (Ubuntu 22.04); on an older system, build from source
as below.

**Windows:** install WSL2 once from PowerShell (`wsl --install`, then restart), open your Linux distribution, and
run the Linux command above inside it. Images pasted or dropped as Windows paths (`C:\...`) are found through
`wslpath`, and per-turn undo works in folders on `/mnt/c`.

**Prebuilt binary by hand.** Download the archive for your platform from the
[latest release](https://github.com/kunalkcube/drakon/releases/latest), check it against `SHA256SUMS`, and put
`drakon` on your `PATH`:

```bash
target=x86_64-unknown-linux-gnu   # or aarch64-unknown-linux-gnu, aarch64-apple-darwin, x86_64-apple-darwin
curl -fsSLO "https://github.com/kunalkcube/drakon/releases/latest/download/drakon-${target}.tar.gz"
curl -fsSLO "https://github.com/kunalkcube/drakon/releases/latest/download/SHA256SUMS"
sha256sum --check --ignore-missing SHA256SUMS   # macOS: shasum -a 256 --check --ignore-missing SHA256SUMS
tar xzf "drakon-${target}.tar.gz"
install drakon-*/drakon ~/.local/bin/
```

**With Cargo** (Rust 1.89 or newer):

```bash
cargo install --locked --git https://github.com/kunalkcube/drakon drakon-cli
```

**From a checkout:**

```bash
cargo build --release -p drakon-cli   # binary at target/release/drakon
```

## Use

```bash
drakon login                        # ChatGPT plan, or `drakon login openai` / `anthropic` for an API key
drakon                              # interactive TUI
drakon -p "Explain this repository" # headless; add --json for one event per line
drakon acp                          # ACP v1 over stdio, for editors
drakon doctor                       # offline environment self-check
```

## What it does

- **One agent loop, native provider transports.** OpenAI Responses,
  OpenAI-compatible Chat Completions (OpenRouter, Gemini, DeepSeek, local servers and others), and
  Anthropic Messages; sign-in with a ChatGPT plan, API keys, or Google Cloud for Vertex AI.
- **A bash-only tool surface.** The model works through the shell, plus MCP servers you
  configure; nothing is injected as a hidden tool.
- **Per-turn undo.** `/diff` shows what a turn changed, and `/undo` or rewind takes it back without touching your own
  edits. It uses a private Git repository for each folder, never your project's.
- **Three front ends over one engine.** Interactive TUI, headless `-p`/`--json`, and ACP for
  editors, all sharing sessions under `~/.drakon`.

Drakon runs the model's commands with your permissions and has no sandbox. Use a container or VM for code
you do not trust.

## Terminal footer and turn statistics

Use `/footer` and `/stats` to pick a display mode, or type the mode directly. Both choices persist in
`$DRAKON_HOME/config.json` and affect only the TUI.

- `/footer detailed` (default) shows the folder, Git branch and tracked changes since HEAD, connection,
  model and effort. The second row shows session input (↑), output (↓), cache reads (R), cache writes
  (W), cache hit rate (CH), and the last context usage and capacity (`CTX 8.2%/1.0M`).
  Git refreshes after tools or file changes, not every text reply; press Ctrl+L after outside edits.
  `/footer compact` is a single row, and `/footer minimal` shows only the model and context percentage. The setting is
  `footer_style`.
- `/stats compact` (default) shows elapsed time, total tokens and speed for each completed turn.
  Press Ctrl+O to expand the receipts and tool output. `/stats detailed` keeps the breakdown open;
  `/stats off` hides receipts without hiding errors. The setting is `turn_stats`.

Live output counts and rates marked `≈` are estimates. Completed turn speed uses reported output tokens
per second of model requests, excluding shell time. TTFT measures the first streamed token when available.

Drakon counts tokens, not money: it keeps no price tables and shows no costs. Your provider's own dashboard is the
place to see what a session cost.

## Updating

`drakon update` installs the latest release over the Drakon you run, with the same checks as the installer: the
download must match the release's `SHA256SUMS`, and the new binary must start before it replaces the old one.

The terminal UI says when a newer release is out. It asks GitHub at most once a day, in the background, and sends only
Drakon's version and platform. `drakon config set update_check false` turns this off. Headless runs and editors never
ask.

## Subcommands

`login`, `logout`, `status`, `whoami`, `models`, `connections`, `sessions`, `resume`, `fork`,
`delete`, `trace`, `skills`, `mcp`, `acp`, `stats`, `limits`, `doctor`, `gc`,
`check`, `config`, `update`. Run `drakon <command> --help` for details.

## Where your data lives

Everything is under `$DRAKON_HOME` (default `~/.drakon`): `config.json`, `auth.json` (0600),
`sessions/<id>/`, snapshots, and traces.
Set `DRAKON_HOME` to use another location.

## Workspace

```
crates/
  drakon-runtime   agent loop, providers, auth, compaction, call trace, images
  drakon-core      sessions, settings, snapshots, gitflow, hooks, models, timeline, stats
  drakon-mcp       MCP client: stdio, persistent daemon, Streamable HTTP
  drakon-control   async session controller used by ACP
  drakon-acp       ACP v1 stdio server + isolated per-session MCP broker
  drakon-tui       Ratatui terminal UI, markdown, composer, usage and context
  drakon-cli       the `drakon` binary
assets/            default system prompt, sign-in page, model metadata and logos
landing/           single-page project website
```

`drakon-cli` enables the `tui` and `acp` features by default; a headless-only binary
can be built with `--no-default-features`.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for setup and the checks CI runs, and [AGENTS.md](AGENTS.md) for the
architecture and the rules to follow when changing things. Changes are listed in [CHANGELOG.md](CHANGELOG.md).

Report security problems privately as described in [SECURITY.md](SECURITY.md).

## License

MIT. See [LICENSE](LICENSE) and [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
