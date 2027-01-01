use std::fs;
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

use anthill_core::{Cursor, Message, MessageKind, NewMessage};
use anthill_trail::TrailStore;
use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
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

fn main() -> Result<()> {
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
            } => cmd_tail(&trail, poll_ms, json),
            TrailCommand::Verify { trail } => cmd_verify(&trail),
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

fn cmd_tail(trail: &PathBuf, poll_ms: u64, json: bool) -> Result<()> {
    let store = TrailStore::open_or_init(trail)?;
    let mut cursor = Cursor::default();
    let sleep = Duration::from_millis(poll_ms.max(50));

    loop {
        let (messages, next_cursor) = store.read_since(cursor, None)?;
        for msg in &messages {
            print_message(msg, json)?;
        }
        cursor = next_cursor;
        thread::sleep(sleep);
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
