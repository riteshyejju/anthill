use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anthill_core::{
    AnthillConfig, ChamberConfig, Cursor, Message, MessageKind, NetworkMode, NewMessage,
    RunnerKind, SandboxKind,
};
use anthill_runner::{AgentRunner, CliRunner, NativeRunner, RunTaskRequest, build_provider};
use anthill_sandbox::{DockerSandbox, ExecRequest, Sandbox, SandboxSpec, WorktreeSandbox};
use anthill_trail::TrailStore;
use anthill_trail::mcp::TrailMcpServer;
use anyhow::{Context, Result, anyhow, bail};
use clap::{Parser, Subcommand, ValueEnum};
use serde_json::Value;

const DEFAULT_TRAIL_DIR: &str = ".anthill/runs/default";
const DEFAULT_CONFIG_FILE: &str = "anthill.toml";
const EXAMPLE_CONFIG: &str = include_str!("../../../anthill.toml.example");

#[derive(Debug, Parser)]
#[command(
    name = "anthill",
    version,
    about = "A sandboxed multi-agent swarm harness. The queen coordinates isolated chambers over trail.jsonl."
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Initialize anthill.toml and a local trail.jsonl run directory.
    Init {
        /// Run directory for trail.jsonl, cursors/, and artifacts/.
        #[arg(long, default_value = DEFAULT_TRAIL_DIR)]
        trail: PathBuf,
        /// Overwrite an existing anthill.toml.
        #[arg(long)]
        force: bool,
    },
    /// Interact with the append-only trail.jsonl message broker.
    Trail {
        #[command(subcommand)]
        action: TrailCommand,
    },
    /// Run commands inside isolated chamber sandboxes (worktree or Docker).
    Sandbox {
        #[command(subcommand)]
        action: SandboxCommand,
    },
    /// Execute tasks inside configured chambers from anthill.toml.
    Chamber {
        #[command(subcommand)]
        action: ChamberCommand,
    },
}

#[derive(Debug, Subcommand)]
enum TrailCommand {
    /// Append a message to trail.jsonl.
    Post {
        /// Run directory containing trail.jsonl.
        #[arg(long, default_value = DEFAULT_TRAIL_DIR)]
        trail: PathBuf,
        /// Sender actor (e.g. queen, chamber:builder).
        #[arg(long = "from")]
        from: String,
        /// Recipient actor or broadcast target (e.g. chamber:builder, all).
        #[arg(long = "to")]
        to: String,
        /// Event kind (e.g. task.assign, task.handoff, task.complete, agent.question).
        #[arg(long)]
        kind: String,
        /// Optional task identifier.
        #[arg(long)]
        task_id: Option<String>,
        /// Optional parent message ID this message replies to.
        #[arg(long)]
        reply_to: Option<String>,
        /// JSON object payload (or plain text, wrapped as {"text": ...}).
        payload: String,
    },
    /// Read messages from trail.jsonl starting at a byte offset or saved actor cursor.
    Read {
        /// Run directory containing trail.jsonl.
        #[arg(long, default_value = DEFAULT_TRAIL_DIR)]
        trail: PathBuf,
        /// Start reading from this byte offset (overrides --cursor-for).
        #[arg(long)]
        since: Option<u64>,
        /// Load and atomically advance the saved cursor for this actor.
        #[arg(long)]
        cursor_for: Option<String>,
        /// Maximum number of messages to return.
        #[arg(long)]
        limit: Option<usize>,
        /// Emit raw JSONL envelopes instead of compact human-readable lines.
        #[arg(long)]
        json: bool,
    },
    /// Stream new messages appended to trail.jsonl.
    Tail {
        /// Run directory containing trail.jsonl.
        #[arg(long, default_value = DEFAULT_TRAIL_DIR)]
        trail: PathBuf,
        /// Poll interval in milliseconds.
        #[arg(long, default_value_t = 250)]
        poll_ms: u64,
        /// Emit raw JSONL envelopes.
        #[arg(long)]
        json: bool,
    },
    /// Verify JSON validity and strict monotonic sequence numbering in trail.jsonl.
    Verify {
        /// Run directory containing trail.jsonl.
        #[arg(long, default_value = DEFAULT_TRAIL_DIR)]
        trail: PathBuf,
    },
    /// Serve trail.jsonl tools over stdio Model Context Protocol (MCP) JSON-RPC 2.0.
    Mcp {
        /// Run directory containing trail.jsonl.
        #[arg(long, default_value = DEFAULT_TRAIL_DIR)]
        trail: PathBuf,
        /// Actor identity attached to posted messages and cursor state.
        #[arg(long, default_value = "chamber:default")]
        actor: String,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliSandboxKind {
    Worktree,
    Docker,
}

impl From<CliSandboxKind> for SandboxKind {
    fn from(value: CliSandboxKind) -> Self {
        match value {
            CliSandboxKind::Worktree => Self::Worktree,
            CliSandboxKind::Docker => Self::Docker,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliNetworkMode {
    None,
    Allowlist,
    Open,
}

impl From<CliNetworkMode> for NetworkMode {
    fn from(value: CliNetworkMode) -> Self {
        match value {
            CliNetworkMode::None => Self::None,
            CliNetworkMode::Allowlist => Self::Allowlist,
            CliNetworkMode::Open => Self::Open,
        }
    }
}

#[derive(Debug, Subcommand)]
enum SandboxCommand {
    /// Prepare a chamber sandbox, run a command inside it, and tear it down.
    Exec {
        /// Sandbox backend to use.
        #[arg(long, value_enum, default_value_t = CliSandboxKind::Worktree)]
        kind: CliSandboxKind,
        /// Path to the Git repository root.
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// Run directory containing trail.jsonl.
        #[arg(long, default_value = DEFAULT_TRAIL_DIR)]
        trail: PathBuf,
        /// Run identifier used for worktree/branch naming.
        #[arg(long, default_value = "cli")]
        run_id: String,
        /// Chamber name used for worktree/branch naming.
        #[arg(long, default_value = "sandbox")]
        chamber: String,
        /// Base Git ref to branch the chamber worktree from.
        #[arg(long, default_value = "HEAD")]
        base_ref: String,
        /// Docker image (required when --kind docker).
        #[arg(long)]
        image: Option<String>,
        /// Mount the chamber workspace read-only (Docker) and set ANTHILL_READ_ONLY=1.
        #[arg(long)]
        read_only: bool,
        /// Network policy for Docker chambers.
        #[arg(long, value_enum, default_value_t = CliNetworkMode::Allowlist)]
        network: CliNetworkMode,
        /// Hostname or *.domain pattern allowed when --network allowlist is active (repeatable).
        #[arg(long = "allow-host")]
        allow_hosts: Vec<String>,
        /// Preserve the generated chamber branch after teardown.
        #[arg(long)]
        keep_branch: bool,
        /// Print the unified diff of chamber changes before teardown.
        #[arg(long)]
        show_diff: bool,
        /// Command timeout in seconds.
        #[arg(long, default_value_t = 300)]
        timeout_secs: u64,
        /// Command and arguments to run inside the sandbox (after `--`).
        #[arg(required = true, last = true)]
        cmd: Vec<String>,
    },
}

#[derive(Debug, Subcommand)]
enum ChamberCommand {
    /// Run a task in a named chamber configured in anthill.toml.
    Run {
        /// Path to anthill.toml configuration file.
        #[arg(long, default_value = DEFAULT_CONFIG_FILE)]
        config: PathBuf,
        /// Chamber name under [chambers.<name>] in anthill.toml.
        #[arg(long)]
        chamber: String,
        /// Task identifier recorded in trail.jsonl.
        #[arg(long, default_value = "T-001")]
        task_id: String,
        /// Path to the Git repository root.
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// Run directory containing trail.jsonl.
        #[arg(long, default_value = DEFAULT_TRAIL_DIR)]
        trail: PathBuf,
        /// Run identifier used for worktree/branch/container naming.
        #[arg(long, default_value = "cli")]
        run_id: String,
        /// Base Git ref to branch the chamber worktree from.
        #[arg(long, default_value = "HEAD")]
        base_ref: String,
        /// Preserve the generated chamber branch after teardown.
        #[arg(long)]
        keep_branch: bool,
        /// Print the unified diff of chamber changes before teardown.
        #[arg(long)]
        show_diff: bool,
        /// Task prompt handed to the chamber agent.
        prompt: String,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Init { trail, force } => cmd_init(&trail, force),
        Commands::Trail { action } => match action {
            TrailCommand::Post {
                trail,
                from,
                to,
                kind,
                task_id,
                reply_to,
                payload,
            } => cmd_post(&trail, from, to, &kind, task_id, reply_to, &payload),
            TrailCommand::Read {
                trail,
                since,
                cursor_for,
                limit,
                json,
            } => cmd_read(&trail, since, cursor_for.as_deref(), limit, json),
            TrailCommand::Tail {
                trail,
                poll_ms,
                json,
            } => cmd_tail(&trail, poll_ms, json).await,
            TrailCommand::Verify { trail } => cmd_verify(&trail),
            TrailCommand::Mcp { trail, actor } => cmd_mcp(&trail, actor).await,
        },
        Commands::Sandbox { action } => match action {
            SandboxCommand::Exec {
                kind,
                repo,
                trail,
                run_id,
                chamber,
                base_ref,
                image,
                read_only,
                network,
                allow_hosts,
                keep_branch,
                show_diff,
                timeout_secs,
                cmd,
            } => {
                cmd_sandbox_exec(
                    kind.into(),
                    repo,
                    trail,
                    run_id,
                    chamber,
                    base_ref,
                    image,
                    read_only,
                    network.into(),
                    allow_hosts,
                    keep_branch,
                    show_diff,
                    timeout_secs,
                    cmd,
                )
                .await
            }
        },
        Commands::Chamber { action } => match action {
            ChamberCommand::Run {
                config,
                chamber,
                task_id,
                repo,
                trail,
                run_id,
                base_ref,
                keep_branch,
                show_diff,
                prompt,
            } => {
                cmd_chamber_run(
                    &config,
                    &chamber,
                    task_id,
                    repo,
                    trail,
                    run_id,
                    base_ref,
                    keep_branch,
                    show_diff,
                    prompt,
                )
                .await
            }
        },
    }
}

fn cmd_init(trail: &Path, force: bool) -> Result<()> {
    let config_path = PathBuf::from(DEFAULT_CONFIG_FILE);
    if !config_path.exists() || force {
        fs::write(&config_path, EXAMPLE_CONFIG)
            .with_context(|| format!("failed to write {}", config_path.display()))?;
        println!("Created {}", config_path.display());
    } else {
        println!(
            "Kept existing {} (pass --force to overwrite)",
            config_path.display()
        );
    }

    let store = TrailStore::open_or_init(trail)?;
    println!("Initialized trail at {}", store.trail_path().display());
    Ok(())
}

fn cmd_post(
    trail: &Path,
    from: String,
    to: String,
    kind: &str,
    task_id: Option<String>,
    reply_to: Option<String>,
    raw_payload: &str,
) -> Result<()> {
    let kind: MessageKind = kind.parse()?;
    let payload: Value = serde_json::from_str(raw_payload)
        .unwrap_or_else(|_| serde_json::json!({ "text": raw_payload }));

    let store = TrailStore::open_or_init(trail)?;
    let msg = store.append(NewMessage {
        from,
        to,
        task_id,
        reply_to,
        kind,
        payload,
    })?;

    println!("{}", serde_json::to_string(&msg)?);
    Ok(())
}

fn cmd_read(
    trail: &Path,
    since: Option<u64>,
    cursor_for: Option<&str>,
    limit: Option<usize>,
    json: bool,
) -> Result<()> {
    let store = TrailStore::open_or_init(trail)?;
    let start = match (since, cursor_for) {
        (Some(offset), _) => Cursor {
            byte_offset: offset,
            last_seq: 0,
        },
        (None, Some(actor)) => store.load_cursor(actor)?,
        (None, None) => Cursor::default(),
    };

    let (messages, next_cursor) = store.read_since(start, limit)?;
    for msg in &messages {
        print_message(msg, json)?;
    }

    if let Some(actor) = cursor_for {
        store.save_cursor(actor, next_cursor)?;
    }

    Ok(())
}

async fn cmd_tail(trail: &Path, poll_ms: u64, json: bool) -> Result<()> {
    let store = TrailStore::open_or_init(trail)?;
    let mut cursor = Cursor::default();
    let sleep = Duration::from_millis(poll_ms.max(50));

    loop {
        let (messages, next_cursor) = store.read_since(cursor, None)?;
        for msg in &messages {
            print_message(msg, json)?;
        }
        cursor = next_cursor;
        tokio::time::sleep(sleep).await;
    }
}

fn cmd_verify(trail: &Path) -> Result<()> {
    let store = TrailStore::open_or_init(trail)?;
    let report = store.verify()?;
    println!(
        "OK: {} messages, last_seq={}, {} bytes ({})",
        report.message_count,
        report.last_seq,
        report.byte_len,
        store.trail_path().display()
    );
    Ok(())
}

async fn cmd_mcp(trail: &Path, actor: String) -> Result<()> {
    let store = TrailStore::open_or_init(trail)?;
    let server = TrailMcpServer::new(store, actor);
    server.serve_stdio().await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn cmd_sandbox_exec(
    kind: SandboxKind,
    repo_root: PathBuf,
    trail_dir: PathBuf,
    run_id: String,
    chamber: String,
    base_ref: String,
    docker_image: Option<String>,
    read_only: bool,
    network: NetworkMode,
    network_allowlist: Vec<String>,
    keep_branch: bool,
    show_diff: bool,
    timeout_secs: u64,
    cmd: Vec<String>,
) -> Result<()> {
    if kind == SandboxKind::Docker && docker_image.as_deref().is_none_or(|s| s.trim().is_empty()) {
        bail!("--image is required when --kind docker");
    }

    let spec = SandboxSpec {
        run_id,
        chamber,
        repo_root,
        base_ref,
        trail_dir,
        read_only,
        network,
        network_allowlist,
        docker_image,
        memory_bytes: None,
        nano_cpus: None,
        pids_limit: None,
        keep_branch,
        env: BTreeMap::new(),
    };

    let sandbox: Box<dyn Sandbox> = match kind {
        SandboxKind::Worktree => Box::new(WorktreeSandbox::new()),
        SandboxKind::Docker => Box::new(DockerSandbox::connect_defaults()?),
    };

    let handle = sandbox.prepare(&spec).await?;
    let req = ExecRequest {
        cmd,
        workdir: None,
        env: BTreeMap::new(),
        timeout: Duration::from_secs(timeout_secs),
    };

    let exec_result = sandbox.exec(&handle, req).await;
    let diff_result = if show_diff {
        Some(sandbox.diff(&handle).await)
    } else {
        None
    };

    let teardown_result = sandbox.teardown(&handle).await;

    let output = exec_result?;
    if !output.stdout.is_empty() {
        print!("{}", output.stdout);
    }
    if !output.stderr.is_empty() {
        eprint!("{}", output.stderr);
    }

    if let Some(diff_res) = diff_result {
        let diff = diff_res?;
        if !diff.is_empty() {
            println!("{diff}");
        }
    }

    teardown_result?;

    if !output.success() {
        bail!("sandbox command exited with status {}", output.exit_code);
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn cmd_chamber_run(
    config_path: &Path,
    chamber_name: &str,
    task_id: String,
    repo_root: PathBuf,
    trail_dir: PathBuf,
    run_id: String,
    base_ref: String,
    keep_branch: bool,
    show_diff: bool,
    prompt: String,
) -> Result<()> {
    let cfg = AnthillConfig::load(config_path)
        .with_context(|| format!("failed to load {}", config_path.display()))?;
    let chamber_cfg = cfg.chambers.get(chamber_name).ok_or_else(|| {
        anyhow!(
            "chamber '{chamber_name}' not found in {}",
            config_path.display()
        )
    })?;

    let runner: Box<dyn AgentRunner> = build_chamber_runner(chamber_name, chamber_cfg)?;
    let sandbox_env = scoped_cli_runner_env(chamber_cfg.runner);

    let spec = SandboxSpec {
        run_id,
        chamber: chamber_name.to_string(),
        repo_root,
        base_ref,
        trail_dir,
        read_only: chamber_cfg.read_only,
        network: chamber_cfg.network,
        network_allowlist: chamber_cfg.network_allowlist.clone(),
        docker_image: chamber_cfg.docker_image.clone(),
        memory_bytes: None,
        nano_cpus: None,
        pids_limit: None,
        keep_branch,
        env: sandbox_env,
    };

    let sandbox: Box<dyn Sandbox> = match chamber_cfg.sandbox {
        SandboxKind::Worktree => Box::new(WorktreeSandbox::new()),
        SandboxKind::Docker => Box::new(DockerSandbox::connect_defaults()?),
    };

    let handle = sandbox.prepare(&spec).await?;
    let trail = TrailStore::open_or_init(&handle.trail_dir)?;

    let run_req = RunTaskRequest {
        actor: format!("chamber:{chamber_name}"),
        task_id,
        prompt,
        system_prompt: None,
        model: chamber_cfg.model.clone(),
        max_turns: chamber_cfg.max_turns,
        read_only: chamber_cfg.read_only,
    };

    let run_result = runner.run_task(&run_req, &*sandbox, &handle, &trail).await;
    let diff_result = if show_diff {
        Some(sandbox.diff(&handle).await)
    } else {
        None
    };

    let teardown_result = sandbox.teardown(&handle).await;

    let outcome = run_result?;
    println!("{}", outcome.final_response);
    eprintln!(
        "[chamber:{chamber_name}] turns={} input_tokens={} output_tokens={} handoff={}",
        outcome.turns_used,
        outcome.total_usage.input_tokens,
        outcome.total_usage.output_tokens,
        outcome.handoff_target.as_deref().unwrap_or("none")
    );

    if let Some(diff_res) = diff_result {
        let diff = diff_res?;
        if !diff.is_empty() {
            println!("{diff}");
        }
    }

    teardown_result?;
    Ok(())
}

fn build_chamber_runner(name: &str, cfg: &ChamberConfig) -> Result<Box<dyn AgentRunner>> {
    match cfg.runner {
        RunnerKind::Native => {
            let provider_kind = cfg.provider.ok_or_else(|| {
                anyhow!("chambers.{name}.provider is required when runner = \"native\"")
            })?;
            let provider = build_provider(provider_kind, cfg.base_url.as_deref())?;
            Ok(Box::new(NativeRunner::new(Arc::from(provider))))
        }
        cli_kind => Ok(Box::new(CliRunner::new(cli_kind)?)),
    }
}

/// Forward only the provider API key required by an external CLI runner inside the sandbox.
fn scoped_cli_runner_env(runner: RunnerKind) -> BTreeMap<String, String> {
    let keys: &[&str] = match runner {
        RunnerKind::Native => &[],
        RunnerKind::CliClaude => &["ANTHROPIC_API_KEY"],
        RunnerKind::CliCodex => &["OPENAI_API_KEY"],
        RunnerKind::CliGemini => &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
    };

    let mut env_map = BTreeMap::new();
    for key in keys {
        if let Ok(val) = env::var(key)
            && !val.trim().is_empty()
        {
            env_map.insert((*key).to_string(), val);
        }
    }
    env_map
}

fn print_message(msg: &Message, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string(msg)?);
    } else {
        let task = msg
            .task_id
            .as_deref()
            .map(|t| format!(" [{t}]"))
            .unwrap_or_default();
        println!(
            "#{} {} {} -> {}{}: {} {}",
            msg.seq,
            msg.ts.format("%H:%M:%S%.3fZ"),
            msg.from,
            msg.to,
            task,
            msg.kind,
            msg.payload
        );
    }
    Ok(())
}
