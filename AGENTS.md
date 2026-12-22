# AGENTS.md

Coding-agent guide for Drakon (`README.md` has the product overview).

## Architecture

Single Rust binary (`drakon`): interactive TUI, headless `-p` mode, ACP v1 stdio server (`drakon acp`), and MCP client. State lives under `$DRAKON_HOME` (default `~/.drakon`).

Workspace DAG (one-way; never point an edge upward):
- `drakon-mcp`, `drakon-runtime` — root crates (no internal drakon deps)
- `drakon-core` → `drakon-runtime`
- `drakon-control`, `drakon-tui` → `drakon-core`, `drakon-runtime`
- `drakon-acp` → `drakon-core`, `drakon-runtime`, `drakon-mcp`, `drakon-control`
- `drakon-cli` → workspace crates (`default = ["tui", "acp"]`, feature-gated)

Assets live in `assets/` (`prompt.md`, `sign-in.html`, `model-metadata.json`, `brand/` logos, `screenshot.png` and `benchmark-*.svg` for the README). `landing/` holds everything its page needs, because that folder is published on its own.

## Platforms & Release Surface

- **Platforms**: Linux and macOS natively; Windows through WSL2 only (`nix` and Unix sockets are hard dependencies, so there is no native build). Keep WSL working: `wslpath` translation of pasted Windows image paths (`drakon-core/src/inputs.rs`) and case-insensitive `/mnt/c` folders in snapshots.
- **Install surface**: `install.sh`, the README's Install section and `landing/index.html` all rely on the release archive names in `.github/workflows/release.yml` (`drakon-<target>.tar.gz` plus `SHA256SUMS`) and on the raw-GitHub URL of `install.sh`; change them together. `drakon update` (`drakon-cli/src/update.rs`) runs the `install.sh` it was built with, so every release must stay installable by the scripts of older ones. Test `install.sh` with `dash` against a local release through `DRAKON_DOWNLOAD_BASE`. `landing/` is a static page outside CI; `.github/workflows/pages.yml` puts it on GitHub Pages when it changes on `main`.
- **Sign-in page** (`assets/sign-in.html`): served under the CSP built in `Page::response` (`drakon-runtime/src/auth.rs`): one inline `<script>` allowed by its hash, inline styles, `data:` images, system fonts, nothing fetched. Keep `<h1>{{title}}</h1>` and `history.replaceState` (it clears the one-time code); `tests/auth_flow.rs` checks them.

## Build & Verify

CI (`.github/workflows/ci.yml`) runs all of these; run them before finishing a change:

```bash
cargo fmt --all -- --check
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo test -p drakon-cli --no-default-features
cargo clippy -p drakon-cli --no-default-features --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps
cargo deny check   # licenses and advisories; config in deny.toml
```

Edition 2021, `rust-version = "1.89"` (the MSRV CI checks; raise both together). Note user-visible changes under `Unreleased` in `CHANGELOG.md`. Code behind `tui`/`acp` features must compile with `--no-default-features`. Hidden child entrypoint `__acp_mcp__` is dispatched before Clap parsing in `crates/drakon-cli/src/main.rs`.

## Invariants

- **Home resolution**: Always use `drakon_home()` / `home::drakon_home()` (`$DRAKON_HOME` if non-empty, else `~/.drakon`); tests override it to a tempdir.
- **Atomic JSON & locking**: Write JSON via `drakon_runtime::support` or `drakon_core::home::atomic_write_json` (temp + rename, 1-space indent, UTF-8, trailing newline); guard cross-process writes with advisory `FileLock`.
- **Credentials & URLs**: Store `auth.json` and API keys mode `0600`. Never log, print, or display tokens or unsanitized `api_base` URLs (strip userinfo/query/fragment).
- **Errors**: Use per-crate `thiserror` enums (`RuntimeError`, `CoreError`, `McpError`, `ControlError`, `AcpError`, `TuiError`) — no `anyhow`.
- **Parity & prompt**: Preserve byte-parity in `python_dumps`, `py_str`, `python_repr`, and `json_indent1`. `assets/prompt.md` is byte-exact `drakon_runtime::DEFAULT_PROMPT`; run runtime prompt-shape tests after edits.
- **Security boundaries**:
  - Shadow-git snapshots (`~/.drakon/snapshots/`) never touch project repos.
  - Hooks load only from `$DRAKON_HOME/config.json`, never from repos.
  - Project `AGENTS.md`, skills, and commands require project trust.
  - `drakon-tui` is strictly an observer and never alters model inputs.
  - ACP MCP broker passes secrets via a `0600` temp file consumed and deleted by the broker; `.state/acp-mcp.json` stores only names/sockets and fails closed when historic `acp_mcp_names` exist.
- **Running commands**: A command gets its own process group and is held with `drakon_runtime::leash::hold` while it runs, so it ends when Drakon does, even by `SIGKILL`; do the same at any new place that runs the model's or the person's commands.
- **Async & deps**: Offload blocking disk/git/snapshot/hook/subprocess I/O via `tokio::task::spawn_blocking`. Reuse `[workspace.dependencies]` in root `Cargo.toml`.
