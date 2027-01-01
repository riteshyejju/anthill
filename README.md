# anthill

> **A sandboxed multi-agent swarm harness in Rust.**
> The **queen** coordinates isolated **chambers** over an append-only **`trail.jsonl`** message broker.

`anthill` is an open-source, zero-daemon harness for running fleets of coding agents in parallel sandboxes:

- **Queen (Coordinator):** Decomposes goals into a task DAG, assigns tasks to chambers, routes handoffs, monitors heartbeats, and runs the merge/verification gate.
- **Chambers (Sandboxed Workers):** Each task runs inside an isolated chamber behind a pluggable sandbox interface — **Git worktrees** for fast local iteration, or **Docker containers** for strong isolation.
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

## Status (Phase 1 — Foundation & `trail.jsonl` Broker)

- [x] Cargo workspace (`anthill-core`, `anthill-trail`, `anthill-cli`)
- [x] Colony configuration schema (`anthill.toml`)
- [x] Append-only `trail.jsonl` broker with advisory file locking, monotonic `seq`, torn-line protection, atomic cursor persistence, and integrity verification
- [x] CLI commands: `anthill init`, `anthill trail post`, `anthill trail read`, `anthill trail tail`, `anthill trail verify`
- [ ] Phase 2: Pluggable `Sandbox` trait (`WorktreeSandbox` + `DockerSandbox` via `bollard`)
- [ ] Phase 3: `NativeRunner` (OpenAI-compat, Anthropic, Gemini) + `CliRunner` (`claude`, `codex`, `gemini`) + `anthill trail mcp`
- [ ] Phase 4: `anthill-queen` coordinator, DAG scheduler, handoffs, heartbeats, and merge gate
- [ ] Phase 5: `anthill watch` TUI (`ratatui`), deterministic replay, CI & release binaries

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
```

## Run Directory Layout

```text
.anthill/runs/<run-id>/
├── trail.jsonl       # Append-only NDJSON event log (single source of truth)
├── trail.lock        # Advisory flock file (acquired by writers only)
├── cursors/          # Atomic per-agent read cursors (<actor>.cur)
└── artifacts/        # Large diffs and test logs referenced by path
```

## Contributing

Contributions are welcome! Start by running `cargo test` and `cargo clippy --all-targets`. See the roadmap above for upcoming Phase 2–5 crates (`anthill-sandbox`, `anthill-runner`, `anthill-queen`).

## License

MIT
