# Security Policy

## Supported Versions

| Version | Supported |
| :--- | :--- |
| `0.1.x` | Yes |

## Reporting a Vulnerability

**Please do not report security vulnerabilities through public GitHub issues, discussions, or pull requests.**

Report vulnerabilities privately through GitHub Security Advisories:

- Open a private advisory at `https://github.com/riteshyejju/anthill/security/advisories/new`.

Include:

- A clear description of the vulnerability and its impact
- Affected crate(s), commit SHA, or version
- Minimal reproduction steps or proof of concept
- Any suggested mitigation (optional)

Maintainers aim to acknowledge reports within **72 hours** and coordinate remediation before public disclosure.

## Sandbox Threat Model

`anthill` provides two chamber sandbox backends with intentionally different isolation guarantees:

| Backend | Threat Model & Guarantees |
| :--- | :--- |
| **`WorktreeSandbox`** | Lightweight, cooperative isolation for trusted local development and fast tests. Uses isolated Git worktrees, rejects path-traversal `workdir` values, strips ambient host environment variables down to a minimal safe baseline, and enforces execution timeouts. It is **not** a kernel security boundary against untrusted code. |
| **`DockerSandbox`** | Strong isolation boundary for executing untrusted agent code. Runs each chamber in a dedicated container with `--cap-drop=ALL`, `no-new-privileges:true`, non-root `uid:gid` matched to the host worktree (on Unix), explicit memory / CPU / PID caps, and enforced egress policy (`network = "none"` when offline or when `network_allowlist` is empty; internal-only Docker bridge network + host-gateway `AllowlistProxy` HTTP/CONNECT domain filter when `network_allowlist` is configured). |

### Key Security Invariants

1. **No host `.git` mount in containers:** `DockerSandbox` bind-mounts only the chamber's worktree (`/workspace`) and run trail directory (`/run/anthill`). Host `.git` metadata is never exposed inside the container; diffs are collected strictly from the host.
2. **No secrets in `trail.jsonl` or container argv:** Provider credentials must be injected only by environment variable name for the target chamber and must never be logged to `trail.jsonl` or embedded in CLI command arguments.
3. **No `unsafe` Rust:** Workspace lints enforce `unsafe_code = "forbid"` across all crates.
4. **Input validation:** `run_id` and `chamber` names are restricted to ASCII alphanumeric characters, `-`, and `_` to prevent path traversal and malformed Git refs.
