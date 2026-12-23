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
drakon login claude                 # your Claude plan, through the `claude` program you installed and signed in to
drakon                              # interactive TUI
drakon -p "Explain this repository" # headless; add --json for one event per line
drakon acp                          # ACP v1 over stdio, for editors
drakon doctor                       # offline environment self-check
```

## What it does

- **One agent loop, native provider transports.** OpenAI Responses,
  OpenAI-compatible Chat Completions (OpenRouter, Gemini, DeepSeek, local servers and others), and
  Anthropic Messages; sign-in with a ChatGPT plan, API keys, or Google Cloud for Vertex AI. A Claude plan works
  through your own `claude` program.
- **A bash-only tool surface.** The model works through the shell, plus MCP servers you
  configure; nothing is injected as a hidden tool.
- **Per-turn undo.** `/diff` shows what a turn changed, and `/undo` or rewind takes it back without touching your own
  edits. It uses a private Git repository for each folder, never your project's.
- **Three front ends over one engine.** Interactive TUI, headless `-p`/`--json`, and ACP for
  editors, all sharing sessions under `~/.drakon`.

Drakon runs the model's commands with your permissions and has no sandbox. Use a container or VM for code
you do not trust.

## Benchmark

Drakon has the same design as [FreeHand](https://github.com/microsoft/FreeHand), so this test compares the two programs
with everything else equal: the same five coding tasks, the same model (GPT-6.3 Astra at high effort), started at the
same moment. Both solved every task in all three rounds.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/benchmark-memory-dark.svg">
    <img src="assets/benchmark-memory-light.svg" alt="Bar chart of peak memory. The whole program: Drakon 15 MB, FreeHand 49 MB. All numbers are in the table below." width="400">
  </picture>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/benchmark-time-dark.svg">
    <img src="assets/benchmark-time-light.svg" alt="Bar chart of the time per task. Drakon and FreeHand are close in all five. All numbers are in the table below." width="400">
  </picture>
</p>

Drakon needs about a third of the memory. The times are close enough to call a tie.

How this design compares with Codex, Claude Code, OpenCode and Pi is measured in the
[FreeHand paper](https://arxiv.org/abs/2612.02442). Those are FreeHand's results, not Drakon's.

<details>
<summary>All numbers, and how they were measured</summary>

| | Drakon | FreeHand 0.1.6 |
|---|---:|---:|
| Runs with full marks | 15 of 15 | 15 of 15 |
| **Peak memory** | | |
| Its own data | **2.4 MB** | 33 MB |
| The whole program | **15 MB** | 49 MB |
| With the commands it ran | **25 MB** | 59 MB |
| **Time** (fastest to slowest) | | |
| Fix bugs in a Python package | 81 s (60 to 366) | 89 s (56 to 256) |
| Add features to a Node.js app | 127 s (110 to 130) | 125 s (122 to 136) |
| Refactor a Python package | 22 s (22 to 23) | 24 s (24 to 26) |
| Find the cause of an outage in logs | 28 s (23 to 34) | 30 s (26 to 35) |
| Build a program from its description | 129 s (128 to 189) | 146 s (129 to 174) |
| **All 15 runs together** | | |
| Tokens read / written | 272K / 41K | 283K / 40K |
| CPU time, with the commands | 25 s | 31 s |

- Measured on 22 December 2026 with Drakon from the main branch, on a laptop (Intel Core i5-12450H, 16 GB, Linux), two
  tasks at a time. Both agents started with empty settings and used a ChatGPT plan.
- Checks the agents could not see gave up to 67 points per round.
- Times and memory are medians. Time includes waiting for the model.
- The connection to the model dropped four times for Drakon and twice for FreeHand. Both tried again, and those runs are
  included; the slowest bug-fixing run of each is one of them.
- "The whole program" is its resident memory, as `ps` shows it, and "its own data" is the private part of that. Both leave
  out the Node.js task, where Drakon's own process was not recorded.

Five tasks and three runs each are a small test. Other tasks and models will differ.

</details>

## Terminal footer and turn statistics

Use `/footer` and `/stats` to pick a display mode, or type the mode directly. Both choices persist in
`$DRAKON_HOME/config.json` and affect only the TUI.

- `/footer detailed` (default) shows the folder, Git branch and tracked changes since HEAD, connection,
  model and effort. The second row shows session input (↑), output (↓), cache reads (R), cache writes
  (W), cache hit rate (CH), cost (`≈$0.21`), and the last context usage and capacity (`CTX 8.2%/1.0M`).
  Git refreshes after tools or file changes, not every text reply; press Ctrl+L after outside edits.
  `/footer compact` is a single row, and `/footer minimal` shows only the model and context percentage. The setting is
  `footer_style`.
- `/stats compact` (default) shows elapsed time, total tokens, speed and cost for each completed turn.
  Press Ctrl+O to expand the receipts and tool output. `/stats detailed` keeps the breakdown open;
  `/stats off` hides receipts without hiding errors. The setting is `turn_stats`.

Live output counts and rates marked `≈` are estimates. Completed turn speed uses reported output tokens
per second of model requests, excluding shell time. TTFT measures the first streamed token when available.

Costs are estimates at list prices, also when you use a plan and pay no such price; your provider's own dashboard says
what you are charged. They are in the footer, the turn statistics, `/usage` and `drakon stats`, and the model sees what
the session has spent so far in its status line. A price comes from your own `providers` setting (below), else from the
provider's model list, else from [models.dev](https://models.dev); a model without one shows no cost. A request that was
cut off is not in it, because its tokens are never reported. Interactive sessions download the prices at most once a
day, and `drakon models --sync` gets those of models.dev at once; `drakon config set model_catalog_url ""` turns the
models.dev download off.

## Custom providers and models

The `providers` setting in `$DRAKON_HOME/config.json` describes a provider and its models in the format of
[models.dev](https://models.dev/api.json), so an entry can be copied from there:

```json
"providers": {
  "my-gateway": {
    "npm": "@ai-sdk/openai-compatible",
    "api": "https://gateway.example/v1",
    "env": ["MY_GATEWAY_KEY"],
    "models": {
      "some-model": {
        "limit": { "context": 1000000, "output": 64000 },
        "cost": { "input": 0.3, "output": 1.2, "cache_read": 0.007 },
        "reasoning_options": [{ "type": "effort", "values": ["low", "medium", "high"] }]
      }
    }
  }
}
```

`drakon connections add my-gateway` then connects to it, with `--model` or the first model described. An entry also
holds for a connection you already have at the same `api` address. Costs are in USD per million tokens. Everything
under a model is optional: what you leave out comes from the connection, the provider's model list or models.dev.
`npm` says which API the service speaks: `@ai-sdk/openai-compatible` (Chat Completions, the default),
`@ai-sdk/openai` (Responses) or `@ai-sdk/anthropic`. Other models.dev fields may be there and are not used.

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
