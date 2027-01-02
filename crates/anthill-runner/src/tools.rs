use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use anthill_core::{MessageKind, NewMessage};
use anthill_sandbox::{DEFAULT_EXEC_TIMEOUT, ExecRequest, Sandbox, SandboxHandle};
use anthill_trail::TrailStore;
use serde_json::{Value, json};

use crate::{ToolCall, ToolDefinition, ToolResult};

/// Maximum byte length of `shell_exec` output returned to the model (32 KiB).
const MAX_SHELL_OUTPUT_BYTES: usize = 32 * 1024;

/// Outcome of executing a single built-in tool call inside a chamber.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolExecution {
    pub result: ToolResult,
    pub handoff_target: Option<String>,
}

/// Return the tool catalog available to [`crate::NativeRunner`] for a chamber.
pub fn builtin_tool_definitions(read_only: bool) -> Vec<ToolDefinition> {
    let mut defs = vec![
        ToolDefinition {
            name: "read_file".into(),
            description: "Read the contents of a file inside the chamber workspace.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Relative path within the workspace to read."
                    }
                },
                "required": ["path"],
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "list_files".into(),
            description: "List directory entries inside the chamber workspace.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Optional relative directory path (defaults to '.')."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "search_files".into(),
            description: "Recursively search workspace files with grep.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "pattern": {
                        "type": "string",
                        "description": "Search pattern passed to grep."
                    },
                    "path": {
                        "type": "string",
                        "description": "Optional relative path to search (defaults to '.')."
                    }
                },
                "required": ["pattern"],
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "trail_read".into(),
            description:
                "Read new messages from trail.jsonl starting from this actor's saved cursor.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional maximum number of messages to return."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "trail_post".into(),
            description: "Append a typed message from this chamber to trail.jsonl.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "to": {
                        "type": "string",
                        "description": "Recipient actor (e.g. 'queen' or 'chamber:critic')."
                    },
                    "kind": {
                        "type": "string",
                        "description": "MessageKind string (e.g. 'agent.question', 'task.progress')."
                    },
                    "payload": {
                        "type": "object",
                        "description": "Optional JSON object payload."
                    }
                },
                "required": ["to", "kind"],
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "task_handoff".into(),
            description: "Hand off the task to another chamber or the queen via trail.jsonl."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "to_chamber": {
                        "type": "string",
                        "description": "Target chamber name (normalized to 'chamber:<name>') or 'queen'."
                    },
                    "summary": {
                        "type": "string",
                        "description": "Summary of work done and context for the next actor."
                    }
                },
                "required": ["to_chamber", "summary"],
                "additionalProperties": false
            }),
        },
    ];

    if !read_only {
        defs.push(ToolDefinition {
            name: "write_file".into(),
            description: "Create or overwrite a file inside the chamber workspace.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Relative file path within the workspace to write."
                    },
                    "content": {
                        "type": "string",
                        "description": "Complete content to write to the file."
                    }
                },
                "required": ["path", "content"],
                "additionalProperties": false
            }),
        });
        defs.push(ToolDefinition {
            name: "shell_exec".into(),
            description: "Execute a shell command inside the isolated chamber sandbox.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "Shell command executed via `sh -c`."
                    },
                    "workdir": {
                        "type": "string",
                        "description": "Optional relative working directory within the workspace."
                    },
                    "timeout_secs": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional command timeout in seconds."
                    }
                },
                "required": ["command"],
                "additionalProperties": false
            }),
        });
    }

    defs
}

/// Execute a built-in tool call inside the chamber sandbox and trail store.
pub async fn execute_tool_call(
    call: &ToolCall,
    actor: &str,
    task_id: &str,
    read_only: bool,
    sandbox: &dyn Sandbox,
    handle: &SandboxHandle,
    trail: &TrailStore,
) -> ToolExecution {
    let effective_read_only = read_only || handle.read_only;

    if effective_read_only && matches!(call.name.as_str(), "write_file" | "shell_exec") {
        return tool_err(
            call,
            format!("tool '{}' is disabled in read-only mode", call.name),
        );
    }

    match call.name.as_str() {
        "read_file" => exec_read_file(call, sandbox, handle).await,
        "list_files" => exec_list_files(call, sandbox, handle).await,
        "search_files" => exec_search_files(call, sandbox, handle).await,
        "trail_read" => exec_trail_read(call, actor, trail),
        "trail_post" => exec_trail_post(call, actor, task_id, trail),
        "task_handoff" => exec_task_handoff(call, actor, task_id, trail),
        "write_file" => exec_write_file(call, handle),
        "shell_exec" => exec_shell_exec(call, sandbox, handle).await,
        other => tool_err(call, format!("unknown tool: {other}")),
    }
}

async fn exec_read_file(
    call: &ToolCall,
    sandbox: &dyn Sandbox,
    handle: &SandboxHandle,
) -> ToolExecution {
    let rel = match required_str(&call.arguments, "path").and_then(validate_normal_relative_path) {
        Ok(p) => p,
        Err(msg) => return tool_err(call, msg),
    };

    let req = ExecRequest {
        cmd: vec![
            "cat".into(),
            "--".into(),
            rel.to_string_lossy().into_owned(),
        ],
        workdir: None,
        env: BTreeMap::new(),
        timeout: DEFAULT_EXEC_TIMEOUT,
    };

    match sandbox.exec(handle, req).await {
        Ok(out) if out.success() => tool_ok(call, out.stdout, None),
        Ok(out) => tool_err(
            call,
            format!("cat failed (exit {}): {}", out.exit_code, out.stderr.trim()),
        ),
        Err(err) => tool_err(call, err.to_string()),
    }
}

async fn exec_list_files(
    call: &ToolCall,
    sandbox: &dyn Sandbox,
    handle: &SandboxHandle,
) -> ToolExecution {
    let rel = match optional_str(&call.arguments, "path") {
        Ok(Some(raw)) => match validate_relative_search_path(raw) {
            Ok(p) => p,
            Err(msg) => return tool_err(call, msg),
        },
        Ok(None) => PathBuf::from("."),
        Err(msg) => return tool_err(call, msg),
    };

    let req = ExecRequest {
        cmd: vec![
            "ls".into(),
            "-la".into(),
            "--".into(),
            rel.to_string_lossy().into_owned(),
        ],
        workdir: None,
        env: BTreeMap::new(),
        timeout: DEFAULT_EXEC_TIMEOUT,
    };

    match sandbox.exec(handle, req).await {
        Ok(out) if out.success() => tool_ok(call, out.stdout, None),
        Ok(out) => tool_err(
            call,
            format!("ls failed (exit {}): {}", out.exit_code, out.stderr.trim()),
        ),
        Err(err) => tool_err(call, err.to_string()),
    }
}

async fn exec_search_files(
    call: &ToolCall,
    sandbox: &dyn Sandbox,
    handle: &SandboxHandle,
) -> ToolExecution {
    let pattern = match required_str(&call.arguments, "pattern") {
        Ok(p) if !p.is_empty() => p.to_string(),
        Ok(_) => return tool_err(call, "argument 'pattern' cannot be empty".into()),
        Err(msg) => return tool_err(call, msg),
    };

    let rel = match optional_str(&call.arguments, "path") {
        Ok(Some(raw)) => match validate_relative_search_path(raw) {
            Ok(p) => p,
            Err(msg) => return tool_err(call, msg),
        },
        Ok(None) => PathBuf::from("."),
        Err(msg) => return tool_err(call, msg),
    };

    let req = ExecRequest {
        cmd: vec![
            "grep".into(),
            "-rn".into(),
            "--".into(),
            pattern,
            rel.to_string_lossy().into_owned(),
        ],
        workdir: None,
        env: BTreeMap::new(),
        timeout: DEFAULT_EXEC_TIMEOUT,
    };

    match sandbox.exec(handle, req).await {
        Ok(out) if out.exit_code == 0 => tool_ok(call, out.stdout, None),
        Ok(out) if out.exit_code == 1 => tool_ok(call, "No matches found".into(), None),
        Ok(out) => tool_err(
            call,
            format!(
                "grep failed (exit {}): {}",
                out.exit_code,
                out.stderr.trim()
            ),
        ),
        Err(err) => tool_err(call, err.to_string()),
    }
}

fn exec_trail_read(call: &ToolCall, actor: &str, trail: &TrailStore) -> ToolExecution {
    let limit = match optional_positive_usize(&call.arguments, "limit") {
        Ok(l) => l,
        Err(msg) => return tool_err(call, msg),
    };

    let cursor = match trail.load_cursor(actor) {
        Ok(c) => c,
        Err(err) => return tool_err(call, format!("failed to load cursor: {err}")),
    };

    let (messages, next_cursor) = match trail.read_since(cursor, limit) {
        Ok(res) => res,
        Err(err) => return tool_err(call, format!("failed to read trail: {err}")),
    };

    if let Err(err) = trail.save_cursor(actor, next_cursor) {
        return tool_err(call, format!("failed to save cursor: {err}"));
    }

    match serde_json::to_string(&messages) {
        Ok(json_str) => tool_ok(call, json_str, None),
        Err(err) => tool_err(call, format!("failed to serialize messages: {err}")),
    }
}

fn exec_trail_post(
    call: &ToolCall,
    actor: &str,
    task_id: &str,
    trail: &TrailStore,
) -> ToolExecution {
    let to = match required_str(&call.arguments, "to") {
        Ok(s) if !s.trim().is_empty() => s.trim().to_string(),
        Ok(_) => return tool_err(call, "argument 'to' cannot be empty".into()),
        Err(msg) => return tool_err(call, msg),
    };

    let kind_str = match required_str(&call.arguments, "kind") {
        Ok(s) => s,
        Err(msg) => return tool_err(call, msg),
    };

    let kind: MessageKind = match kind_str.parse() {
        Ok(k) => k,
        Err(err) => return tool_err(call, err.to_string()),
    };

    let payload = match call.arguments.get("payload") {
        None | Some(Value::Null) => json!({}),
        Some(obj @ Value::Object(_)) => obj.clone(),
        Some(_) => return tool_err(call, "argument 'payload' must be a JSON object".into()),
    };

    match trail.append(NewMessage {
        from: actor.to_string(),
        to,
        task_id: Some(task_id.to_string()),
        reply_to: None,
        kind,
        payload,
    }) {
        Ok(msg) => match serde_json::to_string(&msg) {
            Ok(json_str) => tool_ok(call, json_str, None),
            Err(err) => tool_err(call, format!("failed to serialize message: {err}")),
        },
        Err(err) => tool_err(call, format!("failed to append trail message: {err}")),
    }
}

fn exec_task_handoff(
    call: &ToolCall,
    actor: &str,
    task_id: &str,
    trail: &TrailStore,
) -> ToolExecution {
    let raw_target = match required_str(&call.arguments, "to_chamber") {
        Ok(s) => s,
        Err(msg) => return tool_err(call, msg),
    };
    let target = match normalize_handoff_target(raw_target) {
        Ok(t) => t,
        Err(msg) => return tool_err(call, msg),
    };

    let summary = match required_str(&call.arguments, "summary") {
        Ok(s) if !s.trim().is_empty() => s.to_string(),
        Ok(_) => return tool_err(call, "argument 'summary' cannot be empty".into()),
        Err(msg) => return tool_err(call, msg),
    };

    match trail.append(NewMessage {
        from: actor.to_string(),
        to: target.clone(),
        task_id: Some(task_id.to_string()),
        reply_to: None,
        kind: MessageKind::TaskHandoff,
        payload: json!({
            "to_chamber": target,
            "summary": summary,
        }),
    }) {
        Ok(msg) => match serde_json::to_string(&msg) {
            Ok(json_str) => tool_ok(call, json_str, Some(target)),
            Err(err) => tool_err(call, format!("failed to serialize handoff message: {err}")),
        },
        Err(err) => tool_err(call, format!("failed to append handoff message: {err}")),
    }
}

fn exec_write_file(call: &ToolCall, handle: &SandboxHandle) -> ToolExecution {
    let rel = match required_str(&call.arguments, "path").and_then(validate_normal_relative_path) {
        Ok(p) => p,
        Err(msg) => return tool_err(call, msg),
    };

    let content = match required_str(&call.arguments, "content") {
        Ok(c) => c,
        Err(msg) => return tool_err(call, msg),
    };

    if let Err(msg) = check_no_symlinks_under_root(&handle.worktree_path, &rel) {
        return tool_err(call, msg);
    }

    let target = handle.worktree_path.join(&rel);
    if let Some(parent) = target.parent()
        && let Err(err) = fs::create_dir_all(parent)
    {
        return tool_err(call, format!("failed to create parent directories: {err}"));
    }

    // Defense-in-depth: confirm resolved parent remains inside canonical worktree root.
    if let (Ok(canon_root), Some(parent)) =
        (fs::canonicalize(&handle.worktree_path), target.parent())
        && let Ok(canon_parent) = fs::canonicalize(parent)
        && !canon_parent.starts_with(&canon_root)
    {
        return tool_err(
            call,
            format!(
                "refusing to write outside sandbox worktree: {}",
                rel.display()
            ),
        );
    }

    if let Err(err) = fs::write(&target, content.as_bytes()) {
        return tool_err(call, format!("failed to write '{}': {err}", rel.display()));
    }

    tool_ok(
        call,
        format!("wrote {} bytes to {}", content.len(), rel.display()),
        None,
    )
}

async fn exec_shell_exec(
    call: &ToolCall,
    sandbox: &dyn Sandbox,
    handle: &SandboxHandle,
) -> ToolExecution {
    let command = match required_str(&call.arguments, "command") {
        Ok(c) if !c.trim().is_empty() => c.to_string(),
        Ok(_) => return tool_err(call, "argument 'command' cannot be empty".into()),
        Err(msg) => return tool_err(call, msg),
    };

    let workdir = match optional_str(&call.arguments, "workdir") {
        Ok(Some(raw)) => match validate_relative_search_path(raw) {
            Ok(p) => Some(p),
            Err(msg) => return tool_err(call, msg),
        },
        Ok(None) => None,
        Err(msg) => return tool_err(call, msg),
    };

    let timeout_secs = match optional_positive_usize(&call.arguments, "timeout_secs") {
        Ok(Some(s)) => Duration::from_secs(s as u64),
        Ok(None) => DEFAULT_EXEC_TIMEOUT,
        Err(msg) => return tool_err(call, msg),
    };

    let mut req = ExecRequest::shell(command);
    req.workdir = workdir;
    req.timeout = timeout_secs;

    match sandbox.exec(handle, req).await {
        Ok(out) => {
            let formatted = format!(
                "exit_code: {}\nstdout:\n{}\nstderr:\n{}",
                out.exit_code, out.stdout, out.stderr
            );
            let capped = truncate_utf8_bytes(&formatted, MAX_SHELL_OUTPUT_BYTES);
            tool_ok(call, capped, None)
        }
        Err(err) => tool_err(call, err.to_string()),
    }
}

fn tool_ok(call: &ToolCall, content: String, handoff_target: Option<String>) -> ToolExecution {
    ToolExecution {
        result: ToolResult {
            tool_call_id: call.id.clone(),
            name: call.name.clone(),
            content,
            is_error: false,
        },
        handoff_target,
    }
}

fn tool_err(call: &ToolCall, message: String) -> ToolExecution {
    ToolExecution {
        result: ToolResult {
            tool_call_id: call.id.clone(),
            name: call.name.clone(),
            content: message,
            is_error: true,
        },
        handoff_target: None,
    }
}

fn required_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    match args.get(key) {
        Some(Value::String(s)) => Ok(s.as_str()),
        Some(_) => Err(format!("argument '{key}' must be a string")),
        None => Err(format!("missing required argument '{key}'")),
    }
}

fn optional_str<'a>(args: &'a Value, key: &str) -> Result<Option<&'a str>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(format!("argument '{key}' must be a string")),
    }
}

fn optional_positive_usize(args: &Value, key: &str) -> Result<Option<usize>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => {
            let Some(val) = n.as_u64() else {
                return Err(format!("argument '{key}' must be a positive integer"));
            };
            if val == 0 {
                return Err(format!("argument '{key}' must be at least 1"));
            }
            usize::try_from(val)
                .map(Some)
                .map_err(|_| format!("argument '{key}' is out of range"))
        }
        Some(_) => Err(format!("argument '{key}' must be a positive integer")),
    }
}

/// Validate a relative file path containing only [`Component::Normal`] segments.
fn validate_normal_relative_path(raw: &str) -> Result<PathBuf, String> {
    if raw.trim().is_empty() {
        return Err("path cannot be empty".into());
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        return Err(format!("path must be relative, got: {raw}"));
    }
    let mut count = 0usize;
    for comp in path.components() {
        match comp {
            Component::Normal(_) => count += 1,
            _ => {
                return Err(format!(
                    "path must contain only normal relative segments (no '.', '..', or root): {raw}"
                ));
            }
        }
    }
    if count == 0 {
        return Err(format!("path must contain at least one segment: {raw}"));
    }
    Ok(path.to_path_buf())
}

/// Validate a relative path for directory listing, search, or workdir (allows `.` and normal segments).
fn validate_relative_search_path(raw: &str) -> Result<PathBuf, String> {
    if raw.trim().is_empty() {
        return Err("path cannot be empty".into());
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        return Err(format!("path must be relative, got: {raw}"));
    }
    let mut count = 0usize;
    for comp in path.components() {
        match comp {
            Component::Normal(_) | Component::CurDir => count += 1,
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "path must not traverse outside sandbox root: {raw}"
                ));
            }
        }
    }
    if count == 0 {
        return Err(format!("path must not be empty: {raw}"));
    }
    Ok(path.to_path_buf())
}

fn check_no_symlinks_under_root(root: &Path, rel: &Path) -> Result<(), String> {
    let comps: Vec<_> = rel.components().collect();
    let mut cur = root.to_path_buf();
    for (idx, comp) in comps.iter().enumerate() {
        cur.push(comp);
        let is_last = idx + 1 == comps.len();
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(format!(
                        "refusing to traverse or overwrite symlink inside workspace: {}",
                        cur.display()
                    ));
                }
                if !is_last && !meta.is_dir() {
                    return Err(format!(
                        "ancestor path is not a directory: {}",
                        cur.display()
                    ));
                }
                if is_last && meta.is_dir() {
                    return Err(format!("target path is a directory: {}", cur.display()));
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => break,
            Err(err) => {
                return Err(format!("failed to inspect path '{}': {err}", cur.display()));
            }
        }
    }
    Ok(())
}

fn normalize_handoff_target(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("argument 'to_chamber' cannot be empty".into());
    }
    if trimmed == "queen" {
        return Ok("queen".into());
    }
    if let Some(rest) = trimmed.strip_prefix("chamber:") {
        if rest.trim().is_empty() {
            return Err("chamber name in 'to_chamber' cannot be empty".into());
        }
        return Ok(format!("chamber:{}", rest.trim()));
    }
    Ok(format!("chamber:{trimmed}"))
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let marker = "\n...[truncated]";
    if max_bytes <= marker.len() {
        let mut end = max_bytes.min(s.len());
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        return s[..end].to_string();
    }
    let budget = max_bytes - marker.len();
    let mut end = budget.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{marker}", &s[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_definitions_respect_read_only() {
        let ro_names: Vec<_> = builtin_tool_definitions(true)
            .into_iter()
            .map(|d| d.name)
            .collect();
        assert_eq!(
            ro_names,
            vec![
                "read_file",
                "list_files",
                "search_files",
                "trail_read",
                "trail_post",
                "task_handoff"
            ]
        );

        let rw_names: Vec<_> = builtin_tool_definitions(false)
            .into_iter()
            .map(|d| d.name)
            .collect();
        assert_eq!(
            rw_names,
            vec![
                "read_file",
                "list_files",
                "search_files",
                "trail_read",
                "trail_post",
                "task_handoff",
                "write_file",
                "shell_exec"
            ]
        );
    }

    #[test]
    fn validates_paths_and_handoff_targets() {
        assert!(validate_normal_relative_path("src/main.rs").is_ok());
        assert!(validate_normal_relative_path("../secret").is_err());
        assert!(validate_normal_relative_path("/etc/passwd").is_err());
        assert!(validate_normal_relative_path(".").is_err());
        assert!(validate_normal_relative_path("").is_err());

        assert!(validate_relative_search_path(".").is_ok());
        assert!(validate_relative_search_path("src").is_ok());
        assert!(validate_relative_search_path("../src").is_err());
        assert!(validate_relative_search_path("/tmp").is_err());

        assert_eq!(normalize_handoff_target("queen").unwrap(), "queen");
        assert_eq!(
            normalize_handoff_target("critic").unwrap(),
            "chamber:critic"
        );
        assert_eq!(
            normalize_handoff_target("chamber:critic").unwrap(),
            "chamber:critic"
        );
        assert!(normalize_handoff_target("   ").is_err());
    }

    #[test]
    fn truncates_on_utf8_char_boundary() {
        // Multi-byte UTF-8 sequence ("🦀" is 4 bytes).
        let text = "🦀".repeat(100);
        let truncated = truncate_utf8_bytes(&text, 64);
        assert!(truncated.len() <= 64);
        assert!(truncated.ends_with("...[truncated]"));
    }
}
