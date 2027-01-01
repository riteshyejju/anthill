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
- **`anthill-trail`:** Single-file append-only NDJSON broker (`trail.jsonl`) with advisory file locking, monotonic sequencing, torn-line protection, atomic cursor persistence, and log verification.
- **`anthill-sandbox`:** Pluggable async `Sandbox` trait with `WorktreeSandbox` and `DockerSandbox` (`bollard`).
- **`anthill-cli`:** Command-line surface (`init`, `trail post|read|tail|verify`, `sandbox exec`).

---

## Message Broker (`trail.jsonl`)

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
| Network policy | Host network (local dev) | `open` -> `bridge`; `none` & `allowlist` -> `none` (fail-closed until Phase 3 proxy) |
| Environment | Cleared to safe baseline + `ANTHILL_*` + explicit env | `HOME=/tmp` + `ANTHILL_*` + explicit env |

### Why Host `.git` Is Never Mounted into Docker

A Git worktree contains a `.git` file pointing back to the host repository's `.git/worktrees/<name>` directory. Mounting the host `.git` directory into an untrusted container would allow a chamber to rewrite host Git hooks, config, refs, or other chambers' branches. Instead:

- The container only sees its isolated worktree at `/workspace` and the run's trail directory at `/run/anthill`.
- `diff()` runs strictly on the **host** using `git diff HEAD` for tracked changes and `git diff --no-index -- /dev/null <file>` for untracked files (without mutating the index).
- If `prepare()` fails after creating the worktree (e.g., image pull or container start failure), `DockerSandbox` rolls back any created container and removes the worktree before returning the error.

---

## Roadmap

- **Phase 3 (`anthill-runner` + MCP bridge):**
  - `anthill trail mcp` stdio MCP server exposing trail tools to external CLIs.
  - `NativeRunner` with `LlmProvider` trait supporting OpenAI-compatible (OpenAI, OpenRouter, Ollama), Anthropic, and Gemini APIs.
  - `CliRunner` adapters for `claude`, `codex`, and `gemini`.
  - Allowlist egress proxy sidecar for `DockerSandbox` (`NetworkMode::Allowlist`).
- **Phase 4 (`anthill-queen`):**
  - Task DAG scheduler, chamber pool management, `task.handoff` routing (`scout` -> `builder` -> `critic`), heartbeat watchdog, crash recovery, and merge/verification gate.
- **Phase 5 (Observability & Release):**
  - `anthill watch` live TUI (`ratatui`), deterministic replay from `trail.jsonl`, Docker chamber base image, and release binaries.
