use std::collections::HashMap;
use std::fs;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::Arc;

use anthill_core::{AnthillError, NetworkMode, Result, SandboxKind};
use async_trait::async_trait;
use bollard::Docker;
use bollard::container::LogOutput;
use bollard::exec::{CreateExecOptions, StartExecOptions, StartExecResults};
use bollard::models::{ContainerCreateBody, HostConfig, NetworkCreateRequest, NetworkInspect};
use bollard::query_parameters::{
    CreateContainerOptionsBuilder, CreateImageOptionsBuilder, InspectImageOptions,
    InspectNetworkOptions, RemoveContainerOptionsBuilder, StartContainerOptions,
    StopContainerOptionsBuilder,
};
use futures_util::{StreamExt, TryStreamExt};

use crate::{
    AllowlistProxy, CONTAINER_TRAIL_DIR, CONTAINER_WORKSPACE_DIR, DEFAULT_MEMORY_BYTES,
    DEFAULT_NANO_CPUS, DEFAULT_PIDS_LIMIT, ExecOutput, ExecRequest, RunningProxy, Sandbox,
    SandboxHandle, SandboxSpec, git,
};

/// Container-isolated chamber sandbox backed by Docker via `bollard`.
///
/// Host Git metadata (`.git`) is intentionally never mounted into the container;
/// diffs are collected from the host worktree via [`git::diff_worktree`].
#[derive(Clone)]
pub struct DockerSandbox {
    client: Docker,
    proxies: Arc<tokio::sync::Mutex<HashMap<String, RunningProxy>>>,
}

impl DockerSandbox {
    /// Connect to the local Docker daemon using default socket/pipe settings.
    pub fn connect_defaults() -> Result<Self> {
        let client = Docker::connect_with_local_defaults()
            .map_err(|e| AnthillError::Sandbox(format!("failed to connect to Docker: {e}")))?;
        Ok(Self {
            client,
            proxies: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        })
    }

    /// Construct a `DockerSandbox` from an already configured `bollard::Docker` client.
    pub fn from_client(client: Docker) -> Self {
        Self {
            client,
            proxies: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        }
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

fn extract_ipv4_gateway(net_info: &NetworkInspect) -> Option<IpAddr> {
    net_info
        .ipam
        .as_ref()
        .and_then(|i| i.config.as_ref())
        .and_then(|configs| {
            configs.iter().find_map(|cfg| {
                let gw = cfg.gateway.as_deref()?;
                let ip_str = gw.split('/').next()?.trim();
                let ip: IpAddr = ip_str.parse().ok()?;
                ip.is_ipv4().then_some(ip)
            })
        })
}

/// Build the hardened Docker container configuration for a chamber sandbox.
///
/// Extracted as a pure helper so security defaults can be unit-tested without a daemon.
pub fn build_container_config(
    spec: &SandboxSpec,
    worktree_path: &Path,
    trail_dir: &Path,
) -> Result<ContainerCreateBody> {
    build_container_config_with_proxy(spec, worktree_path, trail_dir, None, None)
}

/// Build the hardened Docker container configuration, optionally attaching an internal
/// bridge network and egress proxy environment variables for [`NetworkMode::Allowlist`].
pub fn build_container_config_with_proxy(
    spec: &SandboxSpec,
    worktree_path: &Path,
    trail_dir: &Path,
    internal_network: Option<&str>,
    proxy_url: Option<&str>,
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

    let (network_mode, inject_proxy) = match spec.network {
        NetworkMode::Open => ("bridge".to_string(), None),
        NetworkMode::None => ("none".to_string(), None),
        NetworkMode::Allowlist => {
            if spec.network_allowlist.is_empty() {
                ("none".to_string(), None)
            } else if let (Some(net), Some(proxy)) = (internal_network, proxy_url) {
                (net.to_string(), Some(proxy))
            } else {
                ("none".to_string(), None)
            }
        }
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
    if let Some(proxy) = inject_proxy {
        env.push(format!("HTTP_PROXY={proxy}"));
        env.push(format!("HTTPS_PROXY={proxy}"));
        env.push(format!("http_proxy={proxy}"));
        env.push(format!("https_proxy={proxy}"));
        env.push("NO_PROXY=localhost,127.0.0.1".to_string());
        env.push("no_proxy=localhost,127.0.0.1".to_string());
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
        network_mode: Some(network_mode),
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
        let mut created_network: Option<String> = None;
        let mut running_proxy: Option<RunningProxy> = None;
        let mut created_container_id: Option<String> = None;

        let setup_result: Result<(String, Option<String>, Option<SocketAddr>)> = async {
            let mut proxy_url_str: Option<String> = None;
            let mut proxy_addr: Option<SocketAddr> = None;

            if spec.network == NetworkMode::Allowlist && !spec.network_allowlist.is_empty() {
                let net_name = format!("anthill-net-{}-{}", spec.run_id, spec.chamber);
                let net_req = NetworkCreateRequest {
                    name: net_name.clone(),
                    driver: Some("bridge".into()),
                    internal: Some(true),
                    ..Default::default()
                };
                self.client
                    .create_network(net_req)
                    .await
                    .map_err(|e| AnthillError::Sandbox(format!("create_network failed: {e}")))?;
                created_network = Some(net_name.clone());

                let net_info = self
                    .client
                    .inspect_network(&net_name, None::<InspectNetworkOptions>)
                    .await
                    .map_err(|e| AnthillError::Sandbox(format!("inspect_network failed: {e}")))?;
                let gateway_ip = extract_ipv4_gateway(&net_info).ok_or_else(|| {
                    AnthillError::Sandbox(format!(
                        "internal Docker network '{net_name}' did not provide an IPv4 gateway"
                    ))
                })?;

                let proxy = AllowlistProxy::start(
                    SocketAddr::new(gateway_ip, 0),
                    spec.network_allowlist.clone(),
                )
                .await?;
                let addr = proxy.local_addr();
                proxy_addr = Some(addr);
                proxy_url_str = Some(format!("http://{addr}"));
                running_proxy = Some(proxy);
            }

            self.ensure_image(&image).await?;
            let config = build_container_config_with_proxy(
                spec,
                &worktree_path,
                &trail_dir,
                created_network.as_deref(),
                proxy_url_str.as_deref(),
            )?;
            let create_opts = CreateContainerOptionsBuilder::default()
                .name(&container_name)
                .build();
            let created = self
                .client
                .create_container(Some(create_opts), config)
                .await
                .map_err(|e| AnthillError::Sandbox(format!("create_container failed: {e}")))?;
            created_container_id = Some(created.id.clone());

            self.client
                .start_container(&created.id, None::<StartContainerOptions>)
                .await
                .map_err(|e| AnthillError::Sandbox(format!("start_container failed: {e}")))?;

            Ok((created.id, created_network.clone(), proxy_addr))
        }
        .await;

        let (container_id, network_name, proxy_addr) = match setup_result {
            Ok(res) => res,
            Err(err) => {
                if let Some(id) = created_container_id.as_deref() {
                    self.cleanup_container_best_effort(id).await;
                }
                if let Some(proxy) = running_proxy {
                    proxy.shutdown().await;
                }
                if let Some(net) = created_network.as_deref() {
                    let _ = self.client.remove_network(net).await;
                }
                let _ =
                    git::remove_worktree(&repo_root, &worktree_path, &branch, !spec.keep_branch)
                        .await;
                return Err(err);
            }
        };

        if let Some(proxy) = running_proxy {
            let mut proxies = self.proxies.lock().await;
            proxies.insert(container_id.clone(), proxy);
        }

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
            network_name,
            proxy_addr: proxy_addr.map(|a| a.to_string()),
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
            let proxy = {
                let mut proxies = self.proxies.lock().await;
                proxies.remove(container_id)
            };
            if let Some(proxy) = proxy {
                proxy.shutdown().await;
            }
            self.cleanup_container_best_effort(container_id).await;
        }
        if let Some(net) = handle.network_name.as_deref() {
            let _ = self.client.remove_network(net).await;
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
            network_allowlist: Vec::new(),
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
            network_allowlist: Vec::new(),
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

    #[test]
    fn container_config_injects_allowlist_proxy_env_and_network() {
        let wt = tempfile::tempdir().unwrap();
        let trail = tempfile::tempdir().unwrap();

        let mut spec = docker_spec(NetworkMode::Allowlist, false);
        spec.network_allowlist = vec!["api.openai.com".into(), "*.googleapis.com".into()];

        let cfg = build_container_config_with_proxy(
            &spec,
            wt.path(),
            trail.path(),
            Some("anthill-net-dk-test-builder"),
            Some("http://172.30.0.1:41234"),
        )
        .unwrap();

        let host = cfg.host_config.unwrap();
        assert_eq!(
            host.network_mode.as_deref(),
            Some("anthill-net-dk-test-builder")
        );

        let env = cfg.env.unwrap();
        assert!(env.contains(&"HTTP_PROXY=http://172.30.0.1:41234".to_string()));
        assert!(env.contains(&"HTTPS_PROXY=http://172.30.0.1:41234".to_string()));
        assert!(env.contains(&"NO_PROXY=localhost,127.0.0.1".to_string()));
    }

    #[tokio::test]
    #[ignore = "requires docker daemon and alpine:3.21 image"]
    async fn live_docker_allowlist_proxy_enforces_hosts() {
        let repo = tempfile::tempdir().unwrap();
        let trail = tempfile::tempdir().unwrap();
        init_temp_repo(repo.path());

        let spec = SandboxSpec {
            run_id: "live-proxy-test".into(),
            chamber: "builder".into(),
            repo_root: repo.path().to_path_buf(),
            base_ref: "HEAD".into(),
            trail_dir: trail.path().to_path_buf(),
            read_only: false,
            network: NetworkMode::Allowlist,
            network_allowlist: vec!["api.openai.com".into()],
            docker_image: Some("alpine:3.21".into()),
            memory_bytes: None,
            nano_cpus: None,
            pids_limit: None,
            keep_branch: false,
            env: BTreeMap::new(),
        };

        let sandbox = DockerSandbox::connect_defaults().unwrap();
        let handle = sandbox.prepare(&spec).await.unwrap();
        assert!(handle.network_name.is_some());
        let proxy_addr = handle.proxy_addr.clone().expect("proxy_addr should be set");

        // Send a CONNECT for an unlisted host directly to the host gateway proxy from inside the container.
        let script = format!(
            "printf 'CONNECT evil.example.com:443 HTTP/1.1\\r\\nHost: evil.example.com:443\\r\\n\\r\\n' | nc -w 3 {} {}",
            proxy_addr.split(':').next().unwrap(),
            proxy_addr.split(':').nth(1).unwrap()
        );
        let out = sandbox
            .exec(&handle, ExecRequest::shell(script))
            .await
            .unwrap();
        assert!(
            out.stdout.contains("403 Forbidden"),
            "stdout: {}, stderr: {}",
            out.stdout,
            out.stderr
        );

        sandbox.teardown(&handle).await.unwrap();
        assert!(!handle.worktree_path.exists());
    }
}
