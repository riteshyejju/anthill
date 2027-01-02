use std::collections::BTreeMap;
use std::fs;

use anthill_core::{
    AnthillError, Cursor, MessageKind, NewMessage, Result, RunnerKind, SandboxKind,
};
use anthill_sandbox::{
    CONTAINER_TRAIL_DIR, DEFAULT_EXEC_TIMEOUT, ExecRequest, Sandbox, SandboxHandle,
};
use anthill_trail::TrailStore;
use async_trait::async_trait;
use serde_json::{Value, json};

use crate::{AgentRunner, RunTaskOutcome, RunTaskRequest, TokenUsage};

/// Runner adapter that invokes external coding CLIs (`claude`, `codex`, `gemini`)
/// inside a chamber sandbox and wires `anthill trail mcp` for broker access.
#[derive(Debug, Clone)]
pub struct CliRunner {
    kind: RunnerKind,
    binary_override: Option<String>,
    anthill_bin: String,
}

impl CliRunner {
    pub fn new(kind: RunnerKind) -> Result<Self> {
        if kind == RunnerKind::Native {
            return Err(AnthillError::Runner(
                "CliRunner requires a cli:* RunnerKind".into(),
            ));
        }
        Ok(Self {
            kind,
            binary_override: None,
            anthill_bin: "anthill".into(),
        })
    }

    pub fn kind(&self) -> RunnerKind {
        self.kind
    }

    /// Override the CLI executable name or path (useful for custom installs and tests).
    pub fn with_binary(mut self, binary: impl Into<String>) -> Self {
        self.binary_override = Some(binary.into());
        self
    }

    /// Override the `anthill` binary referenced in the generated MCP server config.
    pub fn with_anthill_bin(mut self, bin: impl Into<String>) -> Self {
        self.anthill_bin = bin.into();
        self
    }

    fn executable(&self) -> &str {
        if let Some(bin) = self.binary_override.as_deref() {
            return bin;
        }
        match self.kind {
            RunnerKind::CliClaude => "claude",
            RunnerKind::CliCodex => "codex",
            RunnerKind::CliGemini => "gemini",
            RunnerKind::Native => unreachable!("checked in CliRunner::new"),
        }
    }

    fn runner_label(&self) -> &'static str {
        match self.kind {
            RunnerKind::CliClaude => "cli:claude",
            RunnerKind::CliCodex => "cli:codex",
            RunnerKind::CliGemini => "cli:gemini",
            RunnerKind::Native => unreachable!("checked in CliRunner::new"),
        }
    }

    /// Write an MCP configuration file inside `handle.trail_dir` (never inside the
    /// chamber Git worktree, keeping `sandbox.diff()` clean) and return the path
    /// visible from inside the sandbox.
    fn write_mcp_config(&self, req: &RunTaskRequest, handle: &SandboxHandle) -> Result<String> {
        let safe_actor: String = req
            .actor
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let filename = format!("mcp-{safe_actor}.json");

        let (sandbox_trail_dir, sandbox_mcp_path) = match handle.kind {
            SandboxKind::Docker => (
                CONTAINER_TRAIL_DIR.to_string(),
                format!("{CONTAINER_TRAIL_DIR}/{filename}"),
            ),
            SandboxKind::Worktree => (
                handle.trail_dir.to_string_lossy().into_owned(),
                handle
                    .trail_dir
                    .join(&filename)
                    .to_string_lossy()
                    .into_owned(),
            ),
        };

        let mcp_json = json!({
            "mcpServers": {
                "anthill-trail": {
                    "command": self.anthill_bin,
                    "args": [
                        "trail",
                        "mcp",
                        "--trail",
                        sandbox_trail_dir,
                        "--actor",
                        req.actor,
                    ]
                }
            }
        });

        let host_mcp_path = handle.trail_dir.join(&filename);
        fs::write(&host_mcp_path, serde_json::to_vec_pretty(&mcp_json)?)?;
        Ok(sandbox_mcp_path)
    }

    fn build_command(&self, req: &RunTaskRequest, sandbox_mcp_path: &str) -> Vec<String> {
        let full_prompt = match req.system_prompt.as_deref() {
            Some(sys) if !sys.trim().is_empty() => format!("{}\n\n{}", sys.trim(), req.prompt),
            _ => req.prompt.clone(),
        };
        let bin = self.executable().to_string();

        match self.kind {
            RunnerKind::CliClaude => vec![
                bin,
                "-p".into(),
                full_prompt,
                "--model".into(),
                req.model.clone(),
                "--output-format".into(),
                "json".into(),
                "--mcp-config".into(),
                sandbox_mcp_path.to_string(),
            ],
            RunnerKind::CliCodex => vec![
                bin,
                "exec".into(),
                "--model".into(),
                req.model.clone(),
                "--json".into(),
                full_prompt,
            ],
            RunnerKind::CliGemini => vec![
                bin,
                "-p".into(),
                full_prompt,
                "--model".into(),
                req.model.clone(),
                "--output-format".into(),
                "json".into(),
            ],
            RunnerKind::Native => unreachable!("checked in CliRunner::new"),
        }
    }
}

#[async_trait]
impl AgentRunner for CliRunner {
    async fn run_task(
        &self,
        req: &RunTaskRequest,
        sandbox: &dyn Sandbox,
        handle: &SandboxHandle,
        trail: &TrailStore,
    ) -> Result<RunTaskOutcome> {
        let effective_read_only = req.read_only || handle.read_only;
        let sandbox_mcp_path = self.write_mcp_config(req, handle)?;
        let cmd = self.build_command(req, &sandbox_mcp_path);

        trail.append(NewMessage {
            from: req.actor.clone(),
            to: "queen".into(),
            task_id: Some(req.task_id.clone()),
            reply_to: None,
            kind: MessageKind::TaskClaim,
            payload: json!({
                "runner": self.runner_label(),
                "model": req.model,
                "read_only": effective_read_only,
            }),
        })?;

        // Snapshot current EOF cursor so we can detect any task.handoff emitted by the CLI via MCP.
        let (_, pre_exec_cursor) = trail.read_since(Cursor::default(), None)?;

        let mut env = BTreeMap::new();
        env.insert("ANTHILL_MCP_CONFIG".into(), sandbox_mcp_path);
        env.insert("ANTHILL_TASK_ID".into(), req.task_id.clone());
        env.insert("ANTHILL_ACTOR".into(), req.actor.clone());

        let exec_req = ExecRequest {
            cmd,
            workdir: None,
            env,
            timeout: DEFAULT_EXEC_TIMEOUT,
        };

        let out = match sandbox.exec(handle, exec_req).await {
            Ok(o) => o,
            Err(err) => {
                let _ = trail.append(NewMessage {
                    from: req.actor.clone(),
                    to: "queen".into(),
                    task_id: Some(req.task_id.clone()),
                    reply_to: None,
                    kind: MessageKind::TaskFail,
                    payload: json!({
                        "reason": "exec_error",
                        "error": err.to_string(),
                    }),
                });
                return Err(err);
            }
        };

        if !out.success() {
            trail.append(NewMessage {
                from: req.actor.clone(),
                to: "queen".into(),
                task_id: Some(req.task_id.clone()),
                reply_to: None,
                kind: MessageKind::TaskFail,
                payload: json!({
                    "reason": "cli_exit_nonzero",
                    "exit_code": out.exit_code,
                    "stderr": out.stderr.trim(),
                }),
            })?;
            return Err(AnthillError::Runner(format!(
                "{} exited with code {}: {}",
                self.runner_label(),
                out.exit_code,
                out.stderr.trim()
            )));
        }

        let (final_response, total_usage) = parse_cli_stdout(&out.stdout);

        let (during_exec_msgs, _) = trail.read_since(pre_exec_cursor, None)?;
        let handoff_target = during_exec_msgs
            .into_iter()
            .filter(|m| {
                m.kind == MessageKind::TaskHandoff
                    && m.from == req.actor
                    && m.task_id.as_deref() == Some(req.task_id.as_str())
            })
            .map(|m| m.to)
            .next_back();

        trail.append(NewMessage {
            from: req.actor.clone(),
            to: "queen".into(),
            task_id: Some(req.task_id.clone()),
            reply_to: None,
            kind: MessageKind::TaskComplete,
            payload: json!({
                "runner": self.runner_label(),
                "turns_used": 1,
                "input_tokens": total_usage.input_tokens,
                "output_tokens": total_usage.output_tokens,
                "summary": final_response,
                "handoff_target": handoff_target,
            }),
        })?;

        Ok(RunTaskOutcome {
            final_response,
            turns_used: 1,
            total_usage,
            handoff_target,
        })
    }
}

fn parse_cli_stdout(stdout: &str) -> (String, TokenUsage) {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return (String::new(), TokenUsage::default());
    }

    // 1. Single JSON object output (Claude Code / Gemini CLI --output-format json).
    if let Ok(val) = serde_json::from_str::<Value>(trimmed)
        && let Some(text) = extract_text_from_value(&val)
    {
        let usage = extract_usage_from_value(&val).unwrap_or_default();
        return (text, usage);
    }

    // 2. Newline-delimited JSON event stream (e.g. `codex exec --json`).
    let mut last_text: Option<String> = None;
    let mut usage = TokenUsage::default();
    let mut all_jsonl = true;

    for line in trimmed.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Ok(val) = serde_json::from_str::<Value>(line) {
            if let Some(t) = extract_text_from_value(&val)
                && !t.is_empty()
            {
                last_text = Some(t);
            }
            if let Some(u) = extract_usage_from_value(&val) {
                usage.accumulate(u);
            }
        } else {
            all_jsonl = false;
            break;
        }
    }

    if all_jsonl && let Some(text) = last_text {
        return (text, usage);
    }

    // 3. Plain-text fallback.
    (trimmed.to_string(), TokenUsage::default())
}

fn extract_text_from_value(val: &Value) -> Option<String> {
    for key in ["result", "response", "text", "content", "output"] {
        if let Some(s) = val.get(key).and_then(Value::as_str) {
            return Some(s.to_string());
        }
    }
    if let Some(s) = val
        .get("item")
        .and_then(|item| item.get("text"))
        .and_then(Value::as_str)
    {
        return Some(s.to_string());
    }
    None
}

fn extract_usage_from_value(val: &Value) -> Option<TokenUsage> {
    let u = val.get("usage").unwrap_or(val);
    let input = u
        .get("input_tokens")
        .or_else(|| u.get("prompt_tokens"))
        .and_then(Value::as_u64);
    let output = u
        .get("output_tokens")
        .or_else(|| u.get("completion_tokens"))
        .and_then(Value::as_u64);

    match (input, output) {
        (None, None) => None,
        (i, o) => Some(TokenUsage {
            input_tokens: i.unwrap_or(0),
            output_tokens: o.unwrap_or(0),
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::Command as StdCommand;

    use anthill_core::NetworkMode;
    use anthill_sandbox::{SandboxSpec, WorktreeSandbox};

    use super::*;

    fn init_temp_repo(dir: &Path) {
        let run = |args: &[&str]| {
            let out = StdCommand::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&["init", "-b", "main"]);
        run(&["config", "user.name", "test"]);
        run(&["config", "user.email", "test@example.com"]);
        fs::write(dir.join("README.md"), "hello cli\n").unwrap();
        run(&["add", "README.md"]);
        run(&["commit", "-m", "chore: seed"]);
    }

    fn test_spec(repo: &Path, trail: &Path, chamber: &str) -> SandboxSpec {
        SandboxSpec {
            run_id: "cli-test".into(),
            chamber: chamber.into(),
            repo_root: repo.to_path_buf(),
            base_ref: "HEAD".into(),
            trail_dir: trail.to_path_buf(),
            read_only: false,
            network: NetworkMode::Allowlist,
            network_allowlist: Vec::new(),
            docker_image: None,
            memory_bytes: None,
            nano_cpus: None,
            pids_limit: None,
            keep_branch: false,
            env: BTreeMap::new(),
        }
    }

    #[test]
    fn rejects_native_runner_kind() {
        assert!(CliRunner::new(RunnerKind::Native).is_err());
        assert_eq!(
            CliRunner::new(RunnerKind::CliCodex).unwrap().kind(),
            RunnerKind::CliCodex
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn claude_json_cli_runner_keeps_worktree_clean_of_mcp_config() {
        use std::os::unix::fs::PermissionsExt;

        let repo = tempfile::tempdir().unwrap();
        let trail_dir = tempfile::tempdir().unwrap();
        let bin_dir = tempfile::tempdir().unwrap();
        init_temp_repo(repo.path());

        let fake_claude = bin_dir.path().join("fake-claude.sh");
        fs::write(
            &fake_claude,
            r#"#!/bin/sh
set -eu
test -f "$ANTHILL_MCP_CONFIG"
echo "implemented feature" > feature.txt
printf '{"result":"Done via fake claude","usage":{"input_tokens":120,"output_tokens":45}}\n'
"#,
        )
        .unwrap();
        fs::set_permissions(&fake_claude, fs::Permissions::from_mode(0o755)).unwrap();

        let sandbox = WorktreeSandbox::new();
        let handle = sandbox
            .prepare(&test_spec(repo.path(), trail_dir.path(), "builder"))
            .await
            .unwrap();
        let trail = TrailStore::open_or_init(&handle.trail_dir).unwrap();

        let runner = CliRunner::new(RunnerKind::CliClaude)
            .unwrap()
            .with_binary(fake_claude.to_string_lossy().into_owned());

        let req = RunTaskRequest {
            actor: "chamber:builder".into(),
            task_id: "T-CLI-1".into(),
            prompt: "Add feature.txt".into(),
            system_prompt: Some("Follow repo style.".into()),
            model: "claude-sonnet-4-5".into(),
            max_turns: 10,
            read_only: false,
        };

        let outcome = runner
            .run_task(&req, &sandbox, &handle, &trail)
            .await
            .unwrap();

        assert_eq!(outcome.final_response, "Done via fake claude");
        assert_eq!(outcome.turns_used, 1);
        assert_eq!(
            outcome.total_usage,
            TokenUsage {
                input_tokens: 120,
                output_tokens: 45,
            }
        );

        // Diff contains ONLY feature.txt — no leaked MCP config inside git worktree!
        let diff = sandbox.diff(&handle).await.unwrap();
        assert!(diff.contains("feature.txt"), "diff:\n{diff}");
        assert!(!diff.contains("mcp-"), "diff leaked mcp config:\n{diff}");
        assert!(handle.trail_dir.join("mcp-chamber_builder.json").exists());

        let (msgs, _) = trail.read_since(Cursor::default(), None).unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].kind, MessageKind::TaskClaim);
        assert_eq!(msgs[1].kind, MessageKind::TaskComplete);
        trail.verify().unwrap();

        sandbox.teardown(&handle).await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn codex_jsonl_and_nonzero_exit_handling() {
        use std::os::unix::fs::PermissionsExt;

        let repo = tempfile::tempdir().unwrap();
        let trail_dir = tempfile::tempdir().unwrap();
        let bin_dir = tempfile::tempdir().unwrap();
        init_temp_repo(repo.path());

        let fake_codex = bin_dir.path().join("fake-codex.sh");
        fs::write(
            &fake_codex,
            r#"#!/bin/sh
printf '{"type":"item.completed","item":{"text":"Step 1 done"}}\n'
printf '{"type":"turn.completed","result":"Final codex summary","usage":{"input_tokens":80,"output_tokens":30}}\n'
"#,
        )
        .unwrap();
        fs::set_permissions(&fake_codex, fs::Permissions::from_mode(0o755)).unwrap();

        let failing_gemini = bin_dir.path().join("fail-gemini.sh");
        fs::write(
            &failing_gemini,
            "#!/bin/sh\necho 'quota exceeded' >&2\nexit 2\n",
        )
        .unwrap();
        fs::set_permissions(&failing_gemini, fs::Permissions::from_mode(0o755)).unwrap();

        let sandbox = WorktreeSandbox::new();
        let handle = sandbox
            .prepare(&test_spec(repo.path(), trail_dir.path(), "codexer"))
            .await
            .unwrap();
        let trail = TrailStore::open_or_init(&handle.trail_dir).unwrap();

        let codex_runner = CliRunner::new(RunnerKind::CliCodex)
            .unwrap()
            .with_binary(fake_codex.to_string_lossy().into_owned());
        let outcome = codex_runner
            .run_task(
                &RunTaskRequest {
                    actor: "chamber:codexer".into(),
                    task_id: "T-CLI-2".into(),
                    prompt: "Run codex".into(),
                    system_prompt: None,
                    model: "gpt-5.3-codex".into(),
                    max_turns: 5,
                    read_only: false,
                },
                &sandbox,
                &handle,
                &trail,
            )
            .await
            .unwrap();
        assert_eq!(outcome.final_response, "Final codex summary");
        assert_eq!(outcome.total_usage.total(), 110);

        let fail_runner = CliRunner::new(RunnerKind::CliGemini)
            .unwrap()
            .with_binary(failing_gemini.to_string_lossy().into_owned());
        let err = fail_runner
            .run_task(
                &RunTaskRequest {
                    actor: "chamber:codexer".into(),
                    task_id: "T-CLI-3".into(),
                    prompt: "Fail test".into(),
                    system_prompt: None,
                    model: "gemini-2.5-pro".into(),
                    max_turns: 5,
                    read_only: false,
                },
                &sandbox,
                &handle,
                &trail,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("quota exceeded"), "err: {err}");

        let (msgs, _) = trail.read_since(Cursor::default(), None).unwrap();
        assert_eq!(msgs.last().unwrap().kind, MessageKind::TaskFail);

        sandbox.teardown(&handle).await.unwrap();
    }
}
