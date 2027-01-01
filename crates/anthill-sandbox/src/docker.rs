use std::collections::HashMap;
use std::fs;
use std::path::Path;

use anthill_core::{AnthillError, NetworkMode, Result, SandboxKind};
use async_trait::async_trait;
use bollard::Docker;
use bollard::container::LogOutput;
use bollard::exec::{CreateExecOptions, StartExecOptions, StartExecResults};
use bollard::models::{ContainerCreateBody, HostConfig};
use bollard::query_parameters::{
    CreateContainerOptionsBuilder, CreateImageOptionsBuilder, InspectImageOptions,
    RemoveContainerOptionsBuilder, StartContainerOptions, StopContainerOptionsBuilder,
};
use futures_util::{StreamExt, TryStreamExt};

use crate::{
    CONTAINER_TRAIL_DIR, CONTAINER_WORKSPACE_DIR, DEFAULT_MEMORY_BYTES, DEFAULT_NANO_CPUS,
    DEFAULT_PIDS_LIMIT, ExecOutput, ExecRequest, Sandbox, SandboxHandle, SandboxSpec, git,
};

/// Container-isolated chamber sandbox backed by Docker via `bollard`.
///
/// Host Git metadata (`.git`) is intentionally never mounted into the container;
/// diffs are collected from the host worktree via [`git::diff_worktree`].
#[derive(Clone)]
pub struct DockerSandbox {
    client: Docker,
}

impl DockerSandbox {
    /// Connect to the local Docker daemon using default socket/pipe settings.
    pub fn connect_defaults() -> Result<Self> {
        let client = Docker::connect_with_local_defaults()
            .map_err(|e| AnthillError::Sandbox(format!("failed to connect to Docker: {e}")))?;
        Ok(Self { client })
    }

    /// Construct a `DockerSandbox` from an already configured `bollard::Docker` client.
    pub fn from_client(client: Docker) -> Self {
        Self { client }
    }

    async fn ensure_image(&self, image: &str) -> Result<()> {
        if self
            .client
            .inspect_image(image, None::<InspectImageOptions>)
            .await
            .is_ok()
        {
            return Ok(());
        }

        let options = CreateImageOptionsBuilder::default()
            .from_image(image)
            .build();
        self.client
            .create_image(Some(options), None, None)
            .try_collect::<Vec<_>>()
            .await
            .map_err(|e| {
                AnthillError::Sandbox(format!("failed to pull Docker image '{image}': {e}"))
            })?;
        Ok(())
    }

    async fn cleanup_container_best_effort(&self, container_id: &str) {
        let stop_opts = StopContainerOptionsBuilder::default().t(5).build();
        let _ = self
            .client
            .stop_container(container_id, Some(stop_opts))
            .await;

        let rm_opts = RemoveContainerOptionsBuilder::default()
            .force(true)
            .v(true)
            .build();
        let _ = self
            .client
            .remove_container(container_id, Some(rm_opts))
            .await;
    }
}

/// Build the hardened Docker container configuration for a chamber sandbox.
///
/// Extracted as a pure helper so security defaults can be unit-tested without a daemon.
pub fn build_container_config(
    spec: &SandboxSpec,
    worktree_path: &Path,
    trail_dir: &Path,
) -> Result<ContainerCreateBody> {
    let image = spec
        .docker_image
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            AnthillError::Sandbox("docker_image is required for DockerSandbox".into())
        })?;

    let ws_mode = if spec.read_only { "ro" } else { "rw" };
    let binds = vec![
        format!(
            "{}:{CONTAINER_WORKSPACE_DIR}:{ws_mode}",
            worktree_path.display()
        ),
        format!("{}:{CONTAINER_TRAIL_DIR}:rw", trail_dir.display()),
    ];

    // Fail closed for Allowlist until the Phase 3 egress proxy sidecar lands.
    let network_mode = match spec.network {
        NetworkMode::Open => "bridge",
        NetworkMode::None | NetworkMode::Allowlist => "none",
    };

    let mut env = vec![
        "HOME=/tmp".to_string(),
        format!("ANTHILL_WORKSPACE={CONTAINER_WORKSPACE_DIR}"),
        format!("ANTHILL_TRAIL_DIR={CONTAINER_TRAIL_DIR}"),
        format!("ANTHILL_CHAMBER={}", spec.chamber),
        format!("ANTHILL_RUN_ID={}", spec.run_id),
    ];
    if spec.read_only {
        env.push("ANTHILL_READ_ONLY=1".to_string());
    }
    for (k, v) in &spec.env {
        env.push(format!("{k}={v}"));
    }

    let mut labels = HashMap::new();
    labels.insert("anthill.managed".to_string(), "true".to_string());
    labels.insert("anthill.run_id".to_string(), spec.run_id.clone());
    labels.insert("anthill.chamber".to_string(), spec.chamber.clone());

    let user = host_worktree_user(worktree_path);

    let host_config = HostConfig {
        binds: Some(binds),
        cap_drop: Some(vec!["ALL".to_string()]),
        security_opt: Some(vec!["no-new-privileges:true".to_string()]),
        memory: Some(spec.memory_bytes.unwrap_or(DEFAULT_MEMORY_BYTES)),
        nano_cpus: Some(spec.nano_cpus.unwrap_or(DEFAULT_NANO_CPUS)),
        pids_limit: Some(spec.pids_limit.unwrap_or(DEFAULT_PIDS_LIMIT)),
        network_mode: Some(network_mode.to_string()),
        ..Default::default()
    };

    Ok(ContainerCreateBody {
        image: Some(image.to_string()),
        cmd: Some(vec!["sleep".to_string(), "infinity".to_string()]),
        working_dir: Some(CONTAINER_WORKSPACE_DIR.to_string()),
        user,
        env: Some(env),
        labels: Some(labels),
        host_config: Some(host_config),
        ..Default::default()
    })
}

#[cfg(unix)]
fn host_worktree_user(worktree_path: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::metadata(worktree_path).ok()?;
    Some(format!("{}:{}", meta.uid(), meta.gid()))
}

#[cfg(not(unix))]
fn host_worktree_user(_worktree_path: &Path) -> Option<String> {
    None
}

#[async_trait]
impl Sandbox for DockerSandbox {
    async fn prepare(&self, spec: &SandboxSpec) -> Result<SandboxHandle> {
        let image = spec
            .docker_image
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                AnthillError::Sandbox("docker_image is required for DockerSandbox".into())
            })?
            .to_string();

        fs::create_dir_all(&spec.trail_dir)?;
        let trail_dir = fs::canonicalize(&spec.trail_dir)?;

        let (repo_root, worktree_path, branch) =
            git::create_worktree(&spec.repo_root, &spec.run_id, &spec.chamber, &spec.base_ref)
                .await?;

        let container_name = format!("anthill-{}-{}", spec.run_id, spec.chamber);

        let setup_result: Result<String> = async {
            self.ensure_image(&image).await?;
            let config = build_container_config(spec, &worktree_path, &trail_dir)?;
            let create_opts = CreateContainerOptionsBuilder::default()
                .name(&container_name)
                .build();
            let created = self
                .client
                .create_container(Some(create_opts), config)
                .await
                .map_err(|e| AnthillError::Sandbox(format!("create_container failed: {e}")))?;

            if let Err(e) = self
                .client
                .start_container(&created.id, None::<StartContainerOptions>)
                .await
            {
                self.cleanup_container_best_effort(&created.id).await;
                return Err(AnthillError::Sandbox(format!(
                    "start_container failed: {e}"
                )));
            }
            Ok(created.id)
        }
        .await;

        let container_id = match setup_result {
            Ok(id) => id,
            Err(err) => {
                let _ =
                    git::remove_worktree(&repo_root, &worktree_path, &branch, !spec.keep_branch)
                        .await;
                return Err(err);
            }
        };

        Ok(SandboxHandle {
            kind: SandboxKind::Docker,
            run_id: spec.run_id.clone(),
            chamber: spec.chamber.clone(),
            branch,
            repo_root,
            worktree_path,
            trail_dir,
            read_only: spec.read_only,
            keep_branch: spec.keep_branch,
            env: spec.env.clone(),
            container_id: Some(container_id),
        })
    }

    async fn exec(&self, handle: &SandboxHandle, req: ExecRequest) -> Result<ExecOutput> {
        let container_id = handle
            .container_id
            .as_deref()
            .ok_or_else(|| AnthillError::Sandbox("missing container_id on Docker handle".into()))?;
        if req.cmd.is_empty() {
            return Err(AnthillError::Sandbox("command cannot be empty".into()));
        }

        let working_dir = match crate::validate_relative_workdir(req.workdir.as_deref())? {
            Some(rel) => format!("{CONTAINER_WORKSPACE_DIR}/{}", rel.display()),
            None => CONTAINER_WORKSPACE_DIR.to_string(),
        };

        let env = if req.env.is_empty() {
            None
        } else {
            Some(
                req.env
                    .iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect::<Vec<_>>(),
            )
        };

        let exec_opts = CreateExecOptions::<String> {
            attach_stdout: Some(true),
            attach_stderr: Some(true),
            cmd: Some(req.cmd),
            env,
            working_dir: Some(working_dir),
            ..Default::default()
        };

        let created = self
            .client
            .create_exec(container_id, exec_opts)
            .await
            .map_err(|e| AnthillError::Sandbox(format!("create_exec failed: {e}")))?;

        let started = self
            .client
            .start_exec(&created.id, None::<StartExecOptions>)
            .await
            .map_err(|e| AnthillError::Sandbox(format!("start_exec failed: {e}")))?;

        let (stdout, stderr) = tokio::time::timeout(req.timeout, async {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            if let StartExecResults::Attached { mut output, .. } = started {
                while let Some(chunk) = output.next().await {
                    match chunk
                        .map_err(|e| AnthillError::Sandbox(format!("exec stream error: {e}")))?
                    {
                        LogOutput::StdOut { message } | LogOutput::Console { message } => {
                            stdout.extend_from_slice(&message);
                        }
                        LogOutput::StdErr { message } => {
                            stderr.extend_from_slice(&message);
                        }
                        LogOutput::StdIn { .. } => {}
                    }
                }
            }
            Ok::<_, AnthillError>((stdout, stderr))
        })
        .await
        .map_err(|_| AnthillError::Timeout(req.timeout.as_secs()))??;

        let inspect = self
            .client
            .inspect_exec(&created.id)
            .await
            .map_err(|e| AnthillError::Sandbox(format!("inspect_exec failed: {e}")))?;

        Ok(ExecOutput {
            exit_code: inspect.exit_code.unwrap_or(-1),
            stdout: String::from_utf8_lossy(&stdout).into_owned(),
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
        })
    }

    async fn diff(&self, handle: &SandboxHandle) -> Result<String> {
        git::diff_worktree(&handle.worktree_path).await
    }

    async fn teardown(&self, handle: &SandboxHandle) -> Result<()> {
        if let Some(container_id) = handle.container_id.as_deref() {
            self.cleanup_container_best_effort(container_id).await;
        }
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

    use super::*;
    use crate::git::test_support::init_temp_repo;

    fn docker_spec(network: NetworkMode, read_only: bool) -> SandboxSpec {
        SandboxSpec {
            run_id: "dk-test".into(),
            chamber: "builder".into(),
            repo_root: "/tmp/repo".into(),
            base_ref: "HEAD".into(),
            trail_dir: "/tmp/trail".into(),
            read_only,
            network,
            docker_image: Some("alpine:3.21".into()),
            memory_bytes: None,
            nano_cpus: None,
            pids_limit: None,
            keep_branch: false,
            env: BTreeMap::from([("MODEL".into(), "gpt-5".into())]),
        }
    }

    #[test]
    fn container_config_enforces_hardening_defaults() {
        let wt = tempfile::tempdir().unwrap();
        let trail = tempfile::tempdir().unwrap();

        let cfg = build_container_config(
            &docker_spec(NetworkMode::Allowlist, false),
            wt.path(),
            trail.path(),
        )
        .unwrap();
        let host = cfg.host_config.unwrap();

        assert_eq!(host.cap_drop.unwrap(), vec!["ALL"]);
        assert_eq!(host.security_opt.unwrap(), vec!["no-new-privileges:true"]);
        assert_eq!(host.memory, Some(DEFAULT_MEMORY_BYTES));
        assert_eq!(host.nano_cpus, Some(DEFAULT_NANO_CPUS));
        assert_eq!(host.pids_limit, Some(DEFAULT_PIDS_LIMIT));
        // Allowlist fails closed to "none" until Phase 3 egress proxy lands.
        assert_eq!(host.network_mode.as_deref(), Some("none"));

        let binds = host.binds.unwrap();
        assert_eq!(
            binds,
            vec![
                format!("{}:/workspace:rw", wt.path().display()),
                format!("{}:/run/anthill:rw", trail.path().display()),
            ]
        );

        let env = cfg.env.unwrap();
        assert!(env.contains(&"ANTHILL_WORKSPACE=/workspace".to_string()));
        assert!(env.contains(&"ANTHILL_TRAIL_DIR=/run/anthill".to_string()));
        assert!(env.contains(&"MODEL=gpt-5".to_string()));
        assert!(!env.contains(&"ANTHILL_READ_ONLY=1".to_string()));

        #[cfg(unix)]
        assert!(cfg.user.as_deref().is_some_and(|u| u.contains(':')));
    }

    #[test]
    fn container_config_respects_read_only_and_network_modes() {
        let wt = tempfile::tempdir().unwrap();
        let trail = tempfile::tempdir().unwrap();

        let ro_cfg = build_container_config(
            &docker_spec(NetworkMode::None, true),
            wt.path(),
            trail.path(),
        )
        .unwrap();
        let ro_host = ro_cfg.host_config.unwrap();
        assert_eq!(ro_host.network_mode.as_deref(), Some("none"));
        assert!(ro_host.binds.unwrap()[0].ends_with(":/workspace:ro"));
        assert!(
            ro_cfg
                .env
                .unwrap()
                .contains(&"ANTHILL_READ_ONLY=1".to_string())
        );

        let open_cfg = build_container_config(
            &docker_spec(NetworkMode::Open, false),
            wt.path(),
            trail.path(),
        )
        .unwrap();
        assert_eq!(
            open_cfg.host_config.unwrap().network_mode.as_deref(),
            Some("bridge")
        );
    }

    #[test]
    fn container_config_requires_image() {
        let mut spec = docker_spec(NetworkMode::None, false);
        spec.docker_image = None;
        let err = build_container_config(&spec, Path::new("/tmp/wt"), Path::new("/tmp/trail"))
            .unwrap_err();
        assert!(err.to_string().contains("docker_image"));
    }

    #[tokio::test]
    #[ignore = "requires docker daemon and alpine:3.21 image"]
    async fn live_docker_sandbox_lifecycle() {
        let repo = tempfile::tempdir().unwrap();
        let trail = tempfile::tempdir().unwrap();
        init_temp_repo(repo.path());
        fs::write(trail.path().join("trail.jsonl"), "{\"seq\":1}\n").unwrap();

        let spec = SandboxSpec {
            run_id: "live-docker-test".into(),
            chamber: "builder".into(),
            repo_root: repo.path().to_path_buf(),
            base_ref: "HEAD".into(),
            trail_dir: trail.path().to_path_buf(),
            read_only: false,
            network: NetworkMode::None,
            docker_image: Some("alpine:3.21".into()),
            memory_bytes: None,
            nano_cpus: None,
            pids_limit: None,
            keep_branch: false,
            env: BTreeMap::new(),
        };

        let sandbox = DockerSandbox::connect_defaults().unwrap();
        let handle = sandbox.prepare(&spec).await.unwrap();

        let out = sandbox
            .exec(
                &handle,
                ExecRequest::shell(
                    "echo inside-docker > docker_file.txt && cat /run/anthill/trail.jsonl",
                ),
            )
            .await
            .unwrap();
        assert!(out.success(), "stderr: {}", out.stderr);
        assert!(out.stdout.contains("{\"seq\":1}"));

        let diff = sandbox.diff(&handle).await.unwrap();
        assert!(diff.contains("docker_file.txt"), "diff:\n{diff}");
        assert!(diff.contains("inside-docker"), "diff:\n{diff}");

        sandbox.teardown(&handle).await.unwrap();
        assert!(!handle.worktree_path.exists());
    }
}
