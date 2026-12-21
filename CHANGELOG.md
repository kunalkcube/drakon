# Changelog

All notable changes to Drakon are listed here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

First public release.

### Added

- One `drakon` binary with an interactive terminal UI, a headless mode (`-p`, `--json`), an ACP v1 stdio server
  (`drakon acp`) and an MCP client.
- Native transports for OpenAI Responses (HTTP and WebSocket), OpenAI-compatible Chat Completions (OpenRouter,
  Gemini, DeepSeek, local servers and others) and Anthropic Messages; sign-in with a ChatGPT plan, API keys, or
  Google Cloud for Vertex AI.
- Per-turn undo through a private shadow git repository for each working folder.
- Sessions, settings and credentials kept locally under `$DRAKON_HOME` (default `~/.drakon`).
- Prebuilt binaries for Linux (x86_64, aarch64) and macOS (x86_64, arm64) on GitHub Releases.
- `install.sh`, a one-line installer that picks the release for your platform and checks its SHA-256 before
  installing.
- Windows support through WSL2. There is no native Windows build.

### Changed

- The minimum supported Rust version is 1.89. The dependency tree already required it; 1.82 was stated
  before but could not build.

[Unreleased]: https://github.com/kunalkcube/drakon/commits/main
