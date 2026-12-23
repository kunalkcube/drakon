# Contributing to Drakon

Thanks for helping. Bug reports, fixes and focused improvements are all welcome. For a larger change, open an
issue first so we can agree on the shape before you write it.

## Setup

You need Rust 1.89 or newer (`rustup update stable`), plus `git` and `bash`, on Linux, macOS or WSL2. Native
Windows does not build.

```bash
git clone https://github.com/kunalkcube/drakon
cd drakon
cargo build -p drakon-cli
./target/debug/drakon --help
```

Use a throwaway home while developing so your real sessions and credentials stay out of it:

```bash
export DRAKON_HOME="$(mktemp -d)"
```

## Before you open a pull request

CI runs these; run them locally first:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
# The headless-only build must keep compiling:
cargo clippy -p drakon-cli --no-default-features --all-targets --locked -- -D warnings
cargo test -p drakon-cli --no-default-features --locked
```

CI also builds docs with `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`, checks the minimum Rust
version (1.89), and runs [`cargo deny check`](https://github.com/EmbarkStudios/cargo-deny) for licenses and
advisories.

## How the code is organised

[AGENTS.md](AGENTS.md) describes the crate layout, the one-way dependency graph between crates, and the rules
that keep Drakon safe: home-directory resolution, atomic JSON writes, credential handling, error types and the
trust boundaries. Read it before changing anything in `drakon-runtime` or `drakon-core`.

## Pull requests

- Keep each pull request to one change. Refactors and behaviour changes go in separate PRs.
- Add or update a test that fails without your change.
- Note user-visible changes under `Unreleased` in [CHANGELOG.md](CHANGELOG.md).
- Commit messages follow the existing style: `type(scope): summary`, for example
  `fix(runtime): stop retrying invalid_prompt failures`. Types: `feat`, `fix`, `perf`, `refactor`, `docs`,
  `test`, `ci`, `deps`, `chore`.
- Never commit API keys, tokens or captured traces from a real account.

## Releasing (maintainers)

1. Update `version` in the root `Cargo.toml` and run `cargo check` so `Cargo.lock` follows.
2. Refresh the bundled model data from models.dev, with an empty `$DRAKON_HOME` so that nothing of yours gets in:

   ```sh
   home=$(mktemp -d) && DRAKON_HOME=$home cargo run -- models --sync
   jq -S '{efforts, source: "https://models.dev/api.json",
     models: (.models | map_values(del(.display_name)) | with_entries(select(.value != {})))}' \
     "$home/models.json" > assets/model-metadata.json
   ```

3. In `CHANGELOG.md`, move what is under `Unreleased` to a new `## [x.y.z] - date` section, and add its link at the end.
   That section becomes the text of the GitHub release.
4. Merge that to `main`, then tag and push: `git tag v0.2.0 && git push origin v0.2.0`.
5. The release workflow checks the tag against `Cargo.toml`, builds Linux and macOS binaries, and opens a
   draft GitHub Release with checksums. Review the draft and publish it.

## License

By contributing, you agree that your contributions are licensed under the [MIT License](LICENSE).
