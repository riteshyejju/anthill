# anthill Architecture

`anthill` is a zero-daemon, sandboxed multi-agent swarm harness written in Rust. A **queen** coordinates isolated **chambers** over an append-only **`trail.jsonl`** message broker.

## Colony Overview

```mermaid
flowchart TD
    User["User / anthill CLI"] --> Queen["Queen (anthill-queen, Phase 4)"]
    Config["anthill.toml"] --> Queen
    Queen <-->|"Locked append / cursor tail"| Trail["trail.jsonl + trail.lock + cursors/ (anthill-trail)"]

    subgraph C1["Chamber: scout"]
        R1["Runner (anthill-runner, Phase 3)"]
        S1["WorktreeSandbox (anthill-sandbox)"]
        R1 <--> S1
    end

    subgraph C2["Chamber: builder"]
        R2["Runner (anthill-runner, Phase 3)"]
        S2["DockerSandbox (anthill-sandbox)"]
        R2 <--> S2
    end

    subgraph C3["Chamber: critic"]
        R3["Runner (anthill-runner, Phase 3)"]
        S3["WorktreeSandbox, read_only (anthill-sandbox)"]
        R3 <--> S3
    end

    Trail <--> R1
    Trail <--> R2
    Trail <--> R3

    S1 --> Git["Host Git Repo & Branches (anthill/<run_id>/<chamber>)"]
    S2 --> Git
    S3 --> Git
```

### Responsibilities

- **`anthill-core`:** Shared domain types (`Message`, `MessageKind`, `NewMessage`, `Cursor`), `anthill.toml` parsing and validation (`AnthillConfig`, `QueenConfig`, `ChamberConfig`, `SandboxKind`, `NetworkMode`, `ProviderKind`, `RunnerKind`), and `AnthillError`.
- **`anthill-trail`:** Single-file append-only NDJSON broker (`trail.jsonl`) with advisory file locking, monotonic sequencing, torn-line protection, atomic cursor persistence, log verification, and newline-delimited JSON-RPC 2.0 stdio MCP server (`TrailMcpServer`).
- **`anthill-sandbox`:** Pluggable async `Sandbox` trait with `WorktreeSandbox`, `DockerSandbox` (`bollard`), and host-gateway `AllowlistProxy`.
- **`anthill-runner`:** Pluggable `AgentRunner` trait with `NativeRunner` (`OpenAiCompatProvider`, `AnthropicProvider`, `GeminiProvider` + sandbox/trail tools) and `CliRunner` (`claude`, `codex`, `gemini`).
- **`anthill-cli`:** Command-line surface (`init`, `trail post|read|tail|verify|mcp`, `sandbox exec`, `chamber run`).

---

## Message Broker (`trail.jsonl`) & MCP Bridge

### Run Directory Layout

```text
.anthill/runs/<run-id>/
├── trail.jsonl       # Append-only NDJSON event log (single source of truth)
├── trail.lock        # Advisory flock file (acquired by writers only)
├── cursors/          # Atomic per-actor read cursors (<actor>.cur)
└── artifacts/        # Large diffs and test logs referenced by path
```

### Wire Format

Each line in `trail.jsonl` is a single UTF-8 JSON object terminated by `\n`:

```json
{"seq":1,"id":"019...","ts":"2027-01-01T22:16:59Z","from":"queen","to":"chamber:builder","task_id":"T-001","kind":"task.assign","payload":{"title":"Implement auth middleware"}}
```

### Concurrency & Crash-Safety Invariants

1. **Serialized writes via `File::lock()`:** Writers acquire an exclusive OS advisory lock on `trail.lock` using Rust stdlib file locking (no `unsafe` code), scan backward from EOF in 4 KiB chunks to obtain the last `seq`, assign `seq + 1`, open `trail.jsonl` with `O_APPEND`, write the complete newline-terminated buffer, and flush before releasing the lock.
2. **Lock-free readers & torn-line safety:** Readers seek directly to `cursor.byte_offset` without taking the write lock. If a writer is interrupted mid-append and the final line lacks a trailing `\n`, `TrailStore::read_since` stops *before* the partial line and returns the prior safe cursor.
3. **Atomic cursor updates:** `TrailStore::save_cursor` writes to a `NamedTempFile` inside `cursors/`, calls `sync_all()`, and atomically persists via `rename(2)`.
4. **Integrity verification:** `TrailStore::verify` parses every line in order, verifies trailing newlines, and enforces strictly monotonic `1..=N` sequence numbers.
5. **Stdio MCP bridge (`anthill trail mcp`):** Exposes `trail_post`, `trail_read`, `task_handoff`, and `file_lease` over stdio JSON-RPC 2.0 (`protocolVersion = "2024-11-05"`) so external CLIs collaborate over `trail.jsonl` without custom IPC.

---

## Sandbox Layer (`anthill-sandbox`)

### `Sandbox` Trait Contract

Every chamber executes inside an implementation of the async `Sandbox` trait:

```rust
#[async_trait]
pub trait Sandbox: Send + Sync {
    async fn prepare(&self, spec: &SandboxSpec) -> Result<SandboxHandle>;
    async fn exec(&self, handle: &SandboxHandle, req: ExecRequest) -> Result<ExecOutput>;
    async fn diff(&self, handle: &SandboxHandle) -> Result<String>;
    async fn teardown(&self, handle: &SandboxHandle) -> Result<()>;
}
```

### `WorktreeSandbox` vs `DockerSandbox`

| Property | `WorktreeSandbox` | `DockerSandbox` |
| :--- | :--- | :--- |
| Isolation unit | Git worktree (`.anthill/worktrees/<run_id>/<chamber>`) | Dedicated container via `bollard` |
| Branch naming | `anthill/<run_id>/<chamber>` | `anthill/<run_id>/<chamber>` |
| Filesystem mounts | Worktree cwd (relative `workdir` only; rejects `..` and absolute paths) | `<worktree>:/workspace:{ro\|rw}` and `<trail_dir>:/run/anthill:rw` |
| Host `.git` metadata | Git worktree pointer (host repo) | **Never mounted** inside the container |
| Privileges | Host user process | `--cap-drop=ALL`, `no-new-privileges:true`, host worktree `uid:gid` (Unix) |
| Resource caps | Command timeout (`kill_on_drop`) | Memory (2 GiB), CPU (2 cores), PIDs (256), exec timeout |
| Network policy | Host network (local dev) | `open` -> `bridge`; `none` or empty allowlist -> `none`; non-empty `allowlist` -> `internal: true` Docker bridge + host-gateway `AllowlistProxy` (`HTTP_PROXY`/`HTTPS_PROXY`) |
| Environment | Cleared to safe baseline + `ANTHILL_*` + explicit env | `HOME=/tmp` + `ANTHILL_*` + explicit env + proxy vars |

### Why Host `.git` Is Never Mounted into Docker

A Git worktree contains a `.git` file pointing back to the host repository's `.git/worktrees/<name>` directory. Mounting the host `.git` directory into an untrusted container would allow a chamber to rewrite host Git hooks, config, refs, or other chambers' branches. Instead:

- The container only sees its isolated worktree at `/workspace` and the run's trail directory at `/run/anthill`.
- `diff()` runs strictly on the **host** using `git diff HEAD` for tracked changes and `git diff --no-index -- /dev/null <file>` for untracked files (without mutating the index).
- If `prepare()` fails after creating the worktree (e.g., image pull or container start failure), `DockerSandbox` rolls back any created proxy, container, internal Docker network, and worktree before returning the error.

---

## Runner Layer (`anthill-runner`)

Every chamber selects either a **native tool-calling LLM loop** or an **external coding CLI** via `AgentRunner`:

- **`NativeRunner`:** Runs on the host (keeping provider API keys out of containers), calls `LlmProvider` (`OpenAiCompatProvider`, `AnthropicProvider`, or `GeminiProvider`), executes sandbox-backed tools (`read_file`, `list_files`, `search_files`, `trail_read`, `trail_post`, `task_handoff`, plus `write_file` and `shell_exec` when `!read_only`), enforces `max_turns`, and logs `task.claim`, `task.progress`, `task.handoff`, and `task.complete` / `task.fail` to `trail.jsonl`.
- **`CliRunner`:** Invokes `claude`, `codex`, or `gemini` in headless JSON/JSONL mode inside the chamber's `Sandbox`, writes an MCP server configuration into `trail_dir` (never dirtying the Git worktree diff), detects any `task.handoff` emitted via MCP, and records full lifecycle events in `trail.jsonl`.

---

## Roadmap

- **Phase 4 (`anthill-queen`):**
  - Task DAG scheduler, chamber pool management, `task.handoff` routing (`scout` -> `builder` -> `critic`), heartbeat watchdog, crash recovery, and merge/verification gate.
- **Phase 5 (Observability & Release):**
  - `anthill watch` live TUI (`ratatui`), deterministic replay from `trail.jsonl`, Docker chamber base image, and release binaries.
