## Summary

<!-- Describe what this PR changes and why. Keep one logical change per PR. -->

Closes #<!-- issue number (or replace with Refs #... / N/A) -->

## Type of Change

- [ ] `feat` — new functionality
- [ ] `fix` — bug fix
- [ ] `docs` — documentation only
- [ ] `refactor` — code restructuring without behavior change
- [ ] `test` — adding or updating tests
- [ ] `ci` / `chore` / `build` / `perf`

## Verification

<!-- Paste the commands you ran and a short summary of their results. -->

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --workspace
```

<!-- If touching anthill-sandbox, include live Docker test status:
cargo test -p anthill-sandbox -- --ignored --nocapture
-->

## Pre-Submit Checklist

- [ ] PR title follows Conventional Commits (`<type>(<scope>): <imperative lowercase summary>`, no trailing period, <= 72 chars after `: `)
- [ ] Branch name follows `<type>/<short-kebab-description>`
- [ ] Uses `anthill` vocabulary (`queen`, `chamber`, `trail`, `cursor`)
- [ ] No `unsafe` code added; library crates use `thiserror` (`anyhow` only in `anthill-cli`)
- [ ] `cargo fmt --all -- --check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test --workspace` pass locally
- [ ] Docs (`README.md`, `docs/`) updated if user-facing behavior or architecture changed
