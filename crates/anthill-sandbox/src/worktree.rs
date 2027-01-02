use std::env;
use std::fs;

use anthill_core::{AnthillError, Result, SandboxKind};
use async_trait::async_trait;
use tokio::process::Command;

use crate::{ExecOutput, ExecRequest, Sandbox, SandboxHandle, SandboxSpec, git};

/// Baseline host environment variables preserved inside `WorktreeSandbox`.
const SAFE_HOST_ENV_VARS: &[&str] = &["PATH", "HOME", "USER", "LANG", "TERM", "TMPDIR"];

/// Lightweight local sandbox backed by an isolated Git worktree.
///
/// Intended for trusted local development and fast tests. It does not provide
/// kernel-level containment against untrusted code; use `DockerSandbox` for that.
#[derive(Debug, Default, Clone, Copy)]
pub struct WorktreeSandbox;

impl WorktreeSandbox {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Sandbox for WorktreeSandbox {
    async fn prepare(&self, spec: &SandboxSpec) -> Result<SandboxHandle> {
        fs::create_dir_all(&spec.trail_dir)?;
        let trail_dir = fs::canonicalize(&spec.trail_dir)?;
        let (repo_root, worktree_path, branch) =
            git::create_worktree(&spec.repo_root, &spec.run_id, &spec.chamber, &spec.base_ref)
                .await?;

        Ok(SandboxHandle {
            kind: SandboxKind::Worktree,
            run_id: spec.run_id.clone(),
            chamber: spec.chamber.clone(),
            branch,
            repo_root,
            worktree_path,
            trail_dir,
            read_only: spec.read_only,
            keep_branch: spec.keep_branch,
            env: spec.env.clone(),
            container_id: None,
            network_name: None,
            proxy_addr: None,
        })
    }

    async fn exec(&self, handle: &SandboxHandle, req: ExecRequest) -> Result<ExecOutput> {
        if req.cmd.is_empty() {
            return Err(AnthillError::Sandbox("command cannot be empty".into()));
        }

        let cwd = match crate::validate_relative_workdir(req.workdir.as_deref())? {
            Some(rel) => handle.worktree_path.join(rel),
            None => handle.worktree_path.clone(),
        };

        let mut command = Command::new(&req.cmd[0]);
        command
            .args(&req.cmd[1..])
            .current_dir(&cwd)
            .env_clear()
            .kill_on_drop(true);

        for key in SAFE_HOST_ENV_VARS {
            if let Ok(val) = env::var(key) {
                command.env(key, val);
            }
        }

        command
            .env("ANTHILL_WORKSPACE", &handle.worktree_path)
            .env("ANTHILL_TRAIL_DIR", &handle.trail_dir)
            .env("ANTHILL_CHAMBER", &handle.chamber)
            .env("ANTHILL_RUN_ID", &handle.run_id);

        if handle.read_only {
            command.env("ANTHILL_READ_ONLY", "1");
        }

        command.envs(&handle.env);
        command.envs(&req.env);

        let output = tokio::time::timeout(req.timeout, command.output())
            .await
            .map_err(|_| AnthillError::Timeout(req.timeout.as_secs()))??;

        Ok(ExecOutput {
            exit_code: output.status.code().unwrap_or(-1) as i64,
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    async fn diff(&self, handle: &SandboxHandle) -> Result<String> {
        git::diff_worktree(&handle.worktree_path).await
    }

    async fn teardown(&self, handle: &SandboxHandle) -> Result<()> {
        git::remove_worktree(
            &handle.repo_root,
            &handle.worktree_path,
            &handle.branch,
            !handle.keep_branch,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::time::Duration;

    use anthill_core::NetworkMode;

    use super::*;
    use crate::git::test_support::init_temp_repo;

    fn test_spec(repo: &std::path::Path, trail: &std::path::Path) -> SandboxSpec {
        SandboxSpec {
            run_id: "wt-test".into(),
            chamber: "builder".into(),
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

    #[tokio::test]
    async fn worktree_exec_diff_env_sanitization_and_teardown() {
        let repo = tempfile::tempdir().unwrap();
        let trail = tempfile::tempdir().unwrap();
        init_temp_repo(repo.path());

        let sandbox = WorktreeSandbox::new();
        let handle = sandbox
            .prepare(&test_spec(repo.path(), trail.path()))
            .await
            .unwrap();

        let out = sandbox
            .exec(
                &handle,
                ExecRequest::shell(
                    "echo chamber-ok > note.txt && printf '%s|%s' \"$ANTHILL_TRAIL_DIR\" \"${ANTHILL_SECRET_PROBE:-unset}\"",
                ),
            )
            .await
            .unwrap();
        assert!(out.success(), "stderr: {}", out.stderr);
        let expected_trail = fs::canonicalize(trail.path()).unwrap();
        assert_eq!(out.stdout, format!("{}|unset", expected_trail.display()));

        // Verify an explicit per-request env var is passed while unrelated host env vars are stripped.
        let mut req = ExecRequest::shell("printf '%s' \"$CUSTOM_VAR\"");
        req.env.insert("CUSTOM_VAR".into(), "passed".into());
        let env_out = sandbox.exec(&handle, req).await.unwrap();
        assert_eq!(env_out.stdout, "passed");

        let diff = sandbox.diff(&handle).await.unwrap();
        assert!(diff.contains("note.txt"), "diff:\n{diff}");
        assert!(diff.contains("chamber-ok"), "diff:\n{diff}");

        sandbox.teardown(&handle).await.unwrap();
        assert!(!handle.worktree_path.exists());
    }

    #[tokio::test]
    async fn worktree_rejects_parent_dir_traversal() {
        let repo = tempfile::tempdir().unwrap();
        let trail = tempfile::tempdir().unwrap();
        init_temp_repo(repo.path());

        let sandbox = WorktreeSandbox::new();
        let handle = sandbox
            .prepare(&test_spec(repo.path(), trail.path()))
            .await
            .unwrap();

        let mut req = ExecRequest::shell("pwd");
        req.workdir = Some(PathBuf::from("../outside"));
        let err = sandbox.exec(&handle, req).await.unwrap_err();
        assert!(err.to_string().contains("traverse outside"), "err: {err}");

        let mut abs_req = ExecRequest::shell("pwd");
        abs_req.workdir = Some(PathBuf::from("/tmp"));
        let err = sandbox.exec(&handle, abs_req).await.unwrap_err();
        assert!(err.to_string().contains("relative"), "err: {err}");

        sandbox.teardown(&handle).await.unwrap();
    }

    #[tokio::test]
    async fn worktree_enforces_exec_timeout() {
        let repo = tempfile::tempdir().unwrap();
        let trail = tempfile::tempdir().unwrap();
        init_temp_repo(repo.path());

        let sandbox = WorktreeSandbox::new();
        let handle = sandbox
            .prepare(&test_spec(repo.path(), trail.path()))
            .await
            .unwrap();

        let mut req = ExecRequest::shell("sleep 5");
        req.timeout = Duration::from_millis(200);
        let err = sandbox.exec(&handle, req).await.unwrap_err();
        assert!(matches!(err, AnthillError::Timeout(_)), "err: {err}");

        sandbox.teardown(&handle).await.unwrap();
    }
}
