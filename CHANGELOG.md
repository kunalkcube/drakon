# Changelog

All notable changes to Drakon are listed here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

- Estimated costs in the footer, the turn statistics, `/usage`, `drakon stats` and `drakon -p` (`cost_usd` with
  `--json`). The model sees the cost of the session in its status line. Prices come from your `providers` setting, your
  provider's model list or models.dev. A model without a price shows no cost.
- Custom providers and models: the new setting `providers` describes them in the format of models.dev, with address, key,
  limits, prices and reasoning efforts. `drakon connections add NAME` connects to one.
- `drakon connections add` asks before it uses plain HTTP on your network, as `/login` does, instead of refusing.
- Context windows come from your provider's model list or models.dev instead of a built-in table. `drakon models --sync`
  no longer overwrites the limits your provider lists, such as the lower ones of a ChatGPT plan.
- OpenAI: the system prompt is sent as the first message, so that GPT-6.2 and later read it from the prompt cache instead
  of charging it in full on every call.
- Anthropic API: after the model edits its transcript, the part before the edit is still read from the prompt cache.

## [0.2.0] - 2026-12-23

- Claude models on your own Claude plan: `drakon login claude`, or Claude Agent in `/login`. Requests go through the
  `claude` program you installed and signed in to. Drakon does not see the sign-in, turns off the program's own tools,
  and runs the commands and keeps the transcript itself.
- `/usage` shows the session's calls, tokens, cache and context in full, Drakon's last seven days by model, and how much
  of each connected ChatGPT and Claude plan is used and when its limits reset. `drakon limits claude` prints the latter.

## [0.1.0] - 2026-12-22

First public release.

- One `drakon` binary: an interactive terminal UI, a headless mode (`drakon -p`, with `--json` for scripts), an ACP v1
  server for editors (`drakon acp`) and an MCP client.
- Works with a ChatGPT plan, OpenAI and Anthropic API keys, Google Cloud (Vertex AI), and any OpenAI-compatible service,
  such as OpenRouter, Gemini, DeepSeek or a local server.
- `/undo` and rewind take back the files a turn changed and leave your own edits alone. They use a private Git repository
  for each folder and never touch your project's.
- Sessions, settings and credentials stay in `~/.drakon` (`$DRAKON_HOME`).
- Binaries for Linux and macOS, on x86_64 and arm64. Windows works through WSL2.
- `install.sh` and `drakon update` check a release's SHA-256 before installing it. The terminal UI says when a newer
  release is out; `drakon config set update_check false` turns that off.

[Unreleased]: https://github.com/kunalkcube/drakon/compare/v0.2.0...HEAD
[0.2.0]: https://github.com/kunalkcube/drakon/releases/tag/v0.2.0
[0.1.0]: https://github.com/kunalkcube/drakon/releases/tag/v0.1.0
