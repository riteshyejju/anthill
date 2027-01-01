use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use anthill_core::{Cursor, Message, MessageKind, NetworkMode, NewMessage, SandboxKind};
use anthill_sandbox::{DockerSandbox, ExecRequest, Sandbox, SandboxSpec, WorktreeSandbox};
use anthill_trail::TrailStore;
use anyhow::{Context, Result, bail};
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
        /// Network policy for Docker chambers (allowlist fails closed to none in Phase 2).
        #[arg(long, value_enum, default_value_t = CliNetworkMode::Allowlist)]
        network: CliNetworkMode,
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
                    keep_branch,
                    show_diff,
                    timeout_secs,
                    cmd,
                )
                .await
            }
        },
    }
}

fn cmd_init(trail: &PathBuf, force: bool) -> Result<()> {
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
    trail: &PathBuf,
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
    trail: &PathBuf,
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

async fn cmd_tail(trail: &PathBuf, poll_ms: u64, json: bool) -> Result<()> {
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

fn cmd_verify(trail: &PathBuf) -> Result<()> {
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
