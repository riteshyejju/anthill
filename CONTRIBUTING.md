# Contributing to anthill

Thank you for contributing to `anthill`! This guide covers local setup, colony naming conventions, branch and commit standards, PR guidelines, and required checks.

## Prerequisites & Local Setup

- **Rust:** `1.89+` (edition `2024`, installed with `rustfmt` and `clippy`)
- **Git:** `2.38+` (for `git worktree` support)
- **Docker Engine** *(optional)*: required only to run live container sandbox integration tests (`--ignored`)

```bash
git clone https://github.com/riteshyejju/anthill.git
cd anthill
cargo test --workspace
```

## Workspace Map

| Crate | Responsibility |
| :--- | :--- |
| `anthill-core` | Domain models, `anthill.toml` config schema, `Message` envelopes, and `AnthillError` |
| `anthill-trail` | Append-only `trail.jsonl` message broker, advisory file locking, atomic cursors, verification, and stdio MCP server |
| `anthill-sandbox` | Pluggable `Sandbox` trait, `WorktreeSandbox`, `DockerSandbox` (`bollard`), and `AllowlistProxy` |
| `anthill-runner` | `AgentRunner` trait, `NativeRunner` (OpenAI-compat, Anthropic, Gemini + sandbox tools), and `CliRunner` (`claude`, `codex`, `gemini`) |
| `anthill-cli` | `anthill` CLI binary (`init`, `trail`, `sandbox`, `chamber`) |
| `anthill-queen` *(planned)* | Coordinator, DAG scheduler, handoff routing, heartbeat watchdog, and merge gate |

## Vocabulary & Naming Conventions

To keep code, docs, and discussions consistent, use the `anthill` colony vocabulary everywhere:

| Term | Meaning | Avoid |
| :--- | :--- | :--- |
| **queen** | Coordinator that decomposes goals, schedules work, routes handoffs, and runs verification gates | "orchestrator", "master" |
| **chamber** | Isolated worker sandbox executing a task with a configured runner and model | "lane", "worker slot" |
| **trail** | Append-only `trail.jsonl` NDJSON message broker file | "bus db", "queue table" |
| **cursor** | Atomic per-actor read offset file (`cursors/<actor>.cur`) | "offset cache" |

### Crate & Rust Code Conventions

- **Crate naming:** `anthill-<subsystem>` (e.g. `anthill-sandbox`, `anthill-runner`).
- **Safety:** Workspace lints set `unsafe_code = "forbid"`. Do not add `unsafe` blocks.
- **Errors:** Use `thiserror` (`AnthillError` / `anthill_core::Result`) in library crates. Use `anyhow` only in `anthill-cli`.
- **Formatting & lints:** Code must pass `cargo fmt --all -- --check` and `cargo clippy --all-targets -- -D warnings`.

## Branch Naming Convention

Create branches from `main` using `<type>/<short-kebab-description>` or `<type>/<issue-id>-<short-kebab-description>`:

- `feat/docker-egress-proxy`
- `feat/42-native-gemini-runner`
- `fix/torn-line-cursor-park`
- `docs/contributing-pr-guidelines`
- `refactor/extract-worktree-diff`
- `test/concurrent-trail-writers`
- `perf/reverse-seq-scan`
- `ci/add-pr-title-check`
- `chore/bump-bollard-deps`

Allowed prefixes: `feat/`, `fix/`, `docs/`, `refactor/`, `test/`, `perf/`, `ci/`, `chore/`.

## Commit Messages & PR Titles (Conventional Commits)

`anthill` follows **Conventional Commits 1.0.0** and **squash-merges** pull requests onto `main`. Your PR title becomes the commit message on `main` and is validated automatically by CI.

### Format

```text
<type>(<scope>): <imperative lowercase summary>
```

- **Scope** is optional.
- **Summary** must be imperative mood, start with a non-space character, stay at most 72 characters after `: `, and have **no trailing period**.
- **Breaking changes:** add `!` before `:` (e.g. `feat(trail)!: change cursor JSON format`) or include a `BREAKING CHANGE:` footer.

### Allowed Types

| Type | When to use |
| :--- | :--- |
| `feat` | New user-facing or library functionality |
| `fix` | Bug fix |
| `docs` | Documentation only (`README.md`, `docs/`, `CONTRIBUTING.md`, doc comments) |
| `refactor` | Code restructuring without behavior change |
| `test` | Adding or updating tests |
| `perf` | Performance improvement |
| `build` | Build system or Cargo dependency changes |
| `ci` | GitHub Actions workflows or CI configuration |
| `chore` | Maintenance tasks that do not fit above |
| `revert` | Reverting a previous commit |

### Allowed Scopes

`core`, `trail`, `sandbox`, `runner`, `queen`, `cli`, `docs`, `ci`, `deps`, `workspace`

### Examples

| Good | Bad | Reason |
| :--- | :--- | :--- |
| `feat(sandbox): add DockerSandbox exec timeout` | `Added docker timeout.` | Not Conventional Commit, past tense, trailing period |
| `fix(trail): park cursor before torn trailing line` | `fix: stuff` | Vague summary |
| `docs(workspace): add PR naming and review guidelines` | `DOCS(readme): Update docs` | Uppercase type, unknown scope |
| `feat(trail)!: switch cursor schema to v2` | `breaking: cursor v2` | Invalid type |

## Pull Request Guidelines

1. **One logical change per PR.** Keep diffs focused and easy to review.
2. **Discuss large changes first.** Open an issue before implementing architectural changes, new crates, or breaking schema updates.
3. **Link issues.** Include `Closes #<number>` (or `Refs #<number>`) in the PR description.
4. **Follow the PR template.** Complete `.github/PULL_REQUEST_TEMPLATE.md` including exact verification commands and output.
5. **Run all required local checks before requesting review:**
   ```bash
   cargo fmt --all -- --check
   cargo clippy --all-targets -- -D warnings
   cargo test --workspace
   ```
6. **Live Docker tests (when touching `anthill-sandbox`):** run `cargo test -p anthill-sandbox -- --ignored --nocapture` if Docker is available, and note the result (or why Docker was unavailable) in the PR description.
7. **Merge strategy:** PRs are **squash-merged** once CI is green and review comments are resolved. Ensure the PR title matches Conventional Commits.

## Reporting Bugs & Security Issues

- Use the GitHub issue forms for [bug reports](https://github.com/riteshyejju/anthill/issues/new?template=bug_report.yml) and [feature requests](https://github.com/riteshyejju/anthill/issues/new?template=feature_request.yml).
- **Do not** open public issues for security vulnerabilities. Follow [SECURITY.md](SECURITY.md) instead.

## Code of Conduct

All contributors are expected to follow our [Code of Conduct](CODE_OF_CONDUCT.md).
