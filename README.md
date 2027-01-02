# anthill

[![CI](https://github.com/riteshyejju/anthill/actions/workflows/ci.yml/badge.svg)](https://github.com/riteshyejju/anthill/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-1.89%2B-orange.svg)](https://www.rust-lang.org/)

> **A sandboxed multi-agent swarm harness in Rust.**
> The **queen** coordinates isolated **chambers** over an append-only **`trail.jsonl`** message broker.

`anthill` is an open-source, zero-daemon harness for running fleets of coding agents in parallel sandboxes:

- **Queen (Coordinator):** Decomposes goals into a task DAG, assigns tasks to chambers, routes handoffs, monitors heartbeats, and runs the merge/verification gate.
- **Chambers (Sandboxed Workers):** Each task runs inside an isolated chamber behind a pluggable `Sandbox` trait — **Git worktrees** for fast local iteration, or **Docker containers** (`bollard`) with internal-only networking and domain-allowlist egress filtering.
- **Trail (`trail.jsonl`):** Every message, task assignment, handoff, lease, and heartbeat is appended to a single human-inspectable NDJSON file (`trail.jsonl`) with OS file locking, lock-free byte-offset readers, torn-line safety, atomic per-agent cursors, and a built-in stdio MCP server (`anthill trail mcp`). No Postgres, no Redis, no background broker daemon.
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
    subgraph C2["Chamber: builder (Codex / Docker + AllowlistProxy)"]
        R2["NativeRunner / CliRunner"]
    end
    subgraph C3["Chamber: critic (Gemini / Worktree)"]
        R3["NativeRunner / CliRunner"]
    end

    Trail <-->|"Native API or stdio MCP"| R1
    Trail <-->|"Native API or stdio MCP"| R2
    Trail <-->|"Native API or stdio MCP"| R3
```

See [docs/architecture.md](docs/architecture.md) for full details on `trail.jsonl` concurrency invariants, `Sandbox` isolation guarantees, `AllowlistProxy`, and `anthill-runner`.

## Status

- [x] **Phase 1 — Foundation & `trail.jsonl` Broker** (`anthill-core`, `anthill-trail`, `anthill-cli`)
  - Colony configuration schema (`anthill.toml`)
  - Append-only `trail.jsonl` broker with advisory file locking, monotonic `seq`, torn-line protection, atomic cursors, and integrity verification
  - CLI commands: `anthill init`, `anthill trail post`, `anthill trail read`, `anthill trail tail`, `anthill trail verify`
- [x] **Phase 2 — Pluggable Sandboxes & OSS Governance** (`anthill-sandbox`)
  - Async `Sandbox` trait with `WorktreeSandbox` and `DockerSandbox` (`bollard`)
  - Hardened container defaults (`cap_drop=ALL`, `no-new-privileges:true`, host worktree `uid:gid`, resource caps)
  - CLI command: `anthill sandbox exec`
  - `CONTRIBUTING.md`, `CODE_OF_CONDUCT.md`, `SECURITY.md`, PR/issue templates, architecture docs, and GitHub Actions CI
- [x] **Phase 3 — Pluggable Runners, MCP Bridge & Allowlist Egress Proxy** (`anthill-runner`)
  - `anthill trail mcp` stdio JSON-RPC 2.0 MCP server (`trail_post`, `trail_read`, `task_handoff`, `file_lease`)
  - `NativeRunner` with `LlmProvider` adapters for OpenAI-compatible (OpenAI, OpenRouter, Ollama), Anthropic, and Gemini APIs + sandbox/trail tools
  - `CliRunner` adapters for `claude`, `codex`, and `gemini` wired to `anthill trail mcp`
  - `AllowlistProxy` HTTP + HTTPS `CONNECT` domain/wildcard filter over internal Docker bridge networks
  - CLI command: `anthill chamber run`
- [ ] **Phase 4:** `anthill-queen` coordinator, DAG scheduler, handoffs, heartbeats, and merge gate
- [ ] **Phase 5:** `anthill watch` TUI (`ratatui`), deterministic replay, chamber base image, and release binaries

## Quickstart

```bash
cargo build --release

# Initialize anthill.toml and a local trail.jsonl run directory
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

# Run a single task in a configured chamber from anthill.toml (native LLM or external CLI)
ANTHROPIC_API_KEY=... cargo run -p anthill-cli -- chamber run \
  --chamber scout \
  --show-diff \
  "Summarize the crate layout and hand off implementation notes to builder."

# Serve trail.jsonl tools over stdio MCP (for Claude Code, Codex, Gemini CLI, etc.)
cargo run -p anthill-cli -- trail mcp --actor chamber:builder

# Run a command inside a hardened Docker chamber with domain-allowlisted egress
cargo run -p anthill-cli -- sandbox exec \
  --kind docker \
  --image alpine:3.21 \
  --network allowlist \
  --allow-host api.openai.com \
  --show-diff \
  -- sh -c 'echo "hello from docker" > docker.txt && env | grep -i proxy'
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

- [Architecture Guide](docs/architecture.md) — colony design, `trail.jsonl` invariants, sandbox isolation, and runners
- [Contributing Guide](CONTRIBUTING.md) — local setup, vocabulary, branch/commit/PR naming conventions, and required checks
- [Code of Conduct](CODE_OF_CONDUCT.md) — community standards (Contributor Covenant v2.1)
- [Security Policy](SECURITY.md) — private vulnerability reporting and sandbox threat model
- [License](LICENSE) — MIT

## License

MIT
