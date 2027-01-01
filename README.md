# anthill

[![CI](https://github.com/riteshyejju/anthill/actions/workflows/ci.yml/badge.svg)](https://github.com/riteshyejju/anthill/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-1.89%2B-orange.svg)](https://www.rust-lang.org/)

> **A sandboxed multi-agent swarm harness in Rust.**
> The **queen** coordinates isolated **chambers** over an append-only **`trail.jsonl`** message broker.

`anthill` is an open-source, zero-daemon harness for running fleets of coding agents in parallel sandboxes:

- **Queen (Coordinator):** Decomposes goals into a task DAG, assigns tasks to chambers, routes handoffs, monitors heartbeats, and runs the merge/verification gate.
- **Chambers (Sandboxed Workers):** Each task runs inside an isolated chamber behind a pluggable `Sandbox` trait — **Git worktrees** for fast local iteration, or **Docker containers** (`bollard`) for strong isolation.
- **Trail (`trail.jsonl`):** Every message, task assignment, handoff, lease, and heartbeat is appended to a single human-inspectable NDJSON file (`trail.jsonl`) with OS file locking, lock-free byte-offset readers, torn-line safety, and atomic per-agent cursors. No Postgres, no Redis, no background broker daemon.
- **Pluggable Runners & Models:** Configure each chamber independently with either a **native multi-provider LLM loop** (OpenAI-compatible / OpenAI / OpenRouter / Ollama, Anthropic, Gemini) or an **external coding CLI** (`claude`, `codex`, `gemini`) connected to `trail.jsonl` via stdio MCP.

## Architecture

```mermaid
flowchart TD
    User["User / anthill CLI"] --> Queen["Queen (Coordinator)"]
    Config["anthill.toml"] --> Queen
    Queen <-->|"Locked append / cursor tail"| Trail["trail.jsonl + trail.lock + cursors/"]

    subgraph C1["Chamber: scout (Anthropic / Worktree)"]
        R1["NativeRunner / CliRunner"]
    end
    subgraph C2["Chamber: builder (Codex / Docker)"]
        R2["NativeRunner / CliRunner"]
    end
    subgraph C3["Chamber: critic (Gemini / Worktree)"]
        R3["NativeRunner / CliRunner"]
    end

    Trail <--> R1
    Trail <--> R2
    Trail <--> R3
```

See [docs/architecture.md](docs/architecture.md) for full details on `trail.jsonl` concurrency invariants, `Sandbox` isolation guarantees, and why host `.git` metadata is never mounted inside Docker containers.

## Status

- [x] **Phase 1 — Foundation & `trail.jsonl` Broker** (`anthill-core`, `anthill-trail`, `anthill-cli`)
  - Colony configuration schema (`anthill.toml`)
  - Append-only `trail.jsonl` broker with advisory file locking, monotonic `seq`, torn-line protection, atomic cursors, and integrity verification
  - CLI commands: `anthill init`, `anthill trail post`, `anthill trail read`, `anthill trail tail`, `anthill trail verify`
- [x] **Phase 2 — Pluggable Sandboxes & OSS Governance** (`anthill-sandbox`)
  - Async `Sandbox` trait with `WorktreeSandbox` and `DockerSandbox` (`bollard`)
  - Hardened container defaults (`cap_drop=ALL`, `no-new-privileges:true`, host worktree `uid:gid`, resource caps, fail-closed networking)
  - CLI command: `anthill sandbox exec`
  - `CONTRIBUTING.md`, `CODE_OF_CONDUCT.md`, `SECURITY.md`, PR/issue templates, architecture docs, and GitHub Actions CI
- [ ] **Phase 3:** `NativeRunner` (OpenAI-compat, Anthropic, Gemini) + `CliRunner` (`claude`, `codex`, `gemini`) + `anthill trail mcp` + Docker allowlist egress proxy
- [ ] **Phase 4:** `anthill-queen` coordinator, DAG scheduler, handoffs, heartbeats, and merge gate
- [ ] **Phase 5:** `anthill watch` TUI (`ratatui`), deterministic replay, chamber base image, and release binaries

## Quickstart

```bash
cargo build --release

# Initialize a colony config and local run directory
cargo run -p anthill-cli -- init

# Post a task assignment from the queen to a chamber
cargo run -p anthill-cli -- trail post \
  --from queen \
  --to chamber:builder \
  --kind task.assign \
  --task-id T-001 \
  '{"title":"Add JWT middleware","branch":"anthill/run-1/builder"}'

# Read messages (persisting an atomic cursor for chamber:builder)
cargo run -p anthill-cli -- trail read --cursor-for chamber:builder

# Follow live updates in another terminal
cargo run -p anthill-cli -- trail tail

# Verify JSONL validity and monotonic sequence numbers
cargo run -p anthill-cli -- trail verify

# Run a command inside an isolated Git worktree chamber and inspect its diff
cargo run -p anthill-cli -- sandbox exec \
  --kind worktree \
  --show-diff \
  -- sh -c 'echo "hello from chamber" > note.txt && cat note.txt'

# Run a command inside a hardened Docker chamber (network fails closed unless --network open)
cargo run -p anthill-cli -- sandbox exec \
  --kind docker \
  --image alpine:3.21 \
  --network none \
  --show-diff \
  -- sh -c 'echo "hello from docker" > docker.txt && ls -la /run/anthill'
```

## Run Directory Layout

```text
.anthill/runs/<run-id>/
├── trail.jsonl       # Append-only NDJSON event log (single source of truth)
├── trail.lock        # Advisory flock file (acquired by writers only)
├── cursors/          # Atomic per-agent read cursors (<actor>.cur)
└── artifacts/        # Large diffs and test logs referenced by path
```

## Documentation & Governance

- [Architecture Guide](docs/architecture.md) — colony design, `trail.jsonl` invariants, and sandbox isolation model
- [Contributing Guide](CONTRIBUTING.md) — local setup, vocabulary, branch/commit/PR naming conventions, and required checks
- [Code of Conduct](CODE_OF_CONDUCT.md) — community standards (Contributor Covenant v2.1)
- [Security Policy](SECURITY.md) — private vulnerability reporting and sandbox threat model
- [License](LICENSE) — MIT

## License

MIT
