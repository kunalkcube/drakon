## Why

<!-- The problem this solves, in 1–3 sentences. Link the issue if there is one. -->

## What changed

<!-- The smallest useful summary: a call tree, a before/after, or a short list. -->

## How it was tested

<!-- Commands you ran and what they showed. For UI changes, a screenshot or recording. -->

## Checklist

- [ ] `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings` and `cargo test --workspace` pass
- [ ] The headless build still compiles: `cargo test -p drakon-cli --no-default-features`
- [ ] User-visible changes are noted under `Unreleased` in `CHANGELOG.md`
- [ ] No secrets, tokens or private URLs in code, tests, logs or screenshots
