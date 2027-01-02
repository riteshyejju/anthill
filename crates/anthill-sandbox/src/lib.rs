pub mod docker;
pub mod git;
pub mod proxy;
pub mod worktree;

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use anthill_core::{AnthillError, NetworkMode, Result, SandboxKind};
use async_trait::async_trait;

pub use docker::DockerSandbox;
pub use proxy::{AllowlistProxy, RunningProxy, is_host_allowed};
pub use worktree::WorktreeSandbox;

/// Mount point for a chamber's Git worktree inside a Docker container.
pub const CONTAINER_WORKSPACE_DIR: &str = "/workspace";

/// Mount point for the run's `trail.jsonl` directory inside a Docker container.
pub const CONTAINER_TRAIL_DIR: &str = "/run/anthill";

/// Default container memory cap (2 GiB).
pub const DEFAULT_MEMORY_BYTES: i64 = 2 * 1024 * 1024 * 1024;

/// Default container CPU quota (2 vCPUs).
pub const DEFAULT_NANO_CPUS: i64 = 2_000_000_000;

/// Default container PID limit.
pub const DEFAULT_PIDS_LIMIT: i64 = 256;

/// Default command execution timeout (300 seconds).
pub const DEFAULT_EXEC_TIMEOUT: Duration = Duration::from_secs(300);

/// Configuration required to prepare an isolated chamber sandbox.
#[derive(Debug, Clone)]
pub struct SandboxSpec {
    pub run_id: String,
    pub chamber: String,
    pub repo_root: PathBuf,
    pub base_ref: String,
    pub trail_dir: PathBuf,
    pub read_only: bool,
    pub network: NetworkMode,
    pub network_allowlist: Vec<String>,
    pub docker_image: Option<String>,
    pub memory_bytes: Option<i64>,
    pub nano_cpus: Option<i64>,
    pub pids_limit: Option<i64>,
    pub keep_branch: bool,
    pub env: BTreeMap<String, String>,
}

/// Live handle referencing a prepared chamber sandbox.
#[derive(Debug, Clone)]
pub struct SandboxHandle {
    pub kind: SandboxKind,
    pub run_id: String,
    pub chamber: String,
    pub branch: String,
    pub repo_root: PathBuf,
    pub worktree_path: PathBuf,
    pub trail_dir: PathBuf,
    pub read_only: bool,
    pub keep_branch: bool,
    pub env: BTreeMap<String, String>,
    pub container_id: Option<String>,
    pub network_name: Option<String>,
    pub proxy_addr: Option<String>,
}

/// Command request executed inside a prepared sandbox.
#[derive(Debug, Clone)]
pub struct ExecRequest {
    pub cmd: Vec<String>,
    pub workdir: Option<PathBuf>,
    pub env: BTreeMap<String, String>,
    pub timeout: Duration,
}

impl ExecRequest {
    /// Construct a shell command request (`sh -c <script>`) with the default timeout.
    pub fn shell(script: impl Into<String>) -> Self {
        Self {
            cmd: vec!["sh".into(), "-c".into(), script.into()],
            workdir: None,
            env: BTreeMap::new(),
            timeout: DEFAULT_EXEC_TIMEOUT,
        }
    }
}

/// Captured result of running a command inside a sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecOutput {
    pub exit_code: i64,
    pub stdout: String,
    pub stderr: String,
}

impl ExecOutput {
    /// Returns `true` when the command exited with status `0`.
    pub fn success(&self) -> bool {
        self.exit_code == 0
    }
}

/// Pluggable execution boundary for an isolated chamber.
#[async_trait]
pub trait Sandbox: Send + Sync {
    /// Provision the chamber's isolated workspace (and container, if applicable).
    async fn prepare(&self, spec: &SandboxSpec) -> Result<SandboxHandle>;

    /// Execute a command inside the prepared chamber.
    async fn exec(&self, handle: &SandboxHandle, req: ExecRequest) -> Result<ExecOutput>;

    /// Return a unified diff of tracked and untracked changes made in the chamber.
    async fn diff(&self, handle: &SandboxHandle) -> Result<String>;

    /// Stop and clean up the chamber's resources.
    async fn teardown(&self, handle: &SandboxHandle) -> Result<()>;
}

/// Validate that an optional relative working directory cannot escape the sandbox root.
pub(crate) fn validate_relative_workdir(workdir: Option<&Path>) -> Result<Option<PathBuf>> {
    let Some(rel) = workdir else {
        return Ok(None);
    };

    if rel.is_absolute() {
        return Err(AnthillError::Sandbox(format!(
            "workdir must be relative, got absolute path: {}",
            rel.display()
        )));
    }

    for component in rel.components() {
        if matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        ) {
            return Err(AnthillError::Sandbox(format!(
                "workdir must not traverse outside sandbox root: {}",
                rel.display()
            )));
        }
    }

    Ok(Some(rel.to_path_buf()))
}
