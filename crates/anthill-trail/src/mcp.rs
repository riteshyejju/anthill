use anthill_core::{AnthillError, MessageKind, NewMessage, Result};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};

use crate::TrailStore;

const PROTOCOL_VERSION: &str = "2024-11-05";

/// Stdio JSON-RPC 2.0 Model Context Protocol (MCP) server for `trail.jsonl`.
#[derive(Debug, Clone)]
pub struct TrailMcpServer {
    store: TrailStore,
    actor: String,
}

impl TrailMcpServer {
    pub fn new(store: TrailStore, actor: impl Into<String>) -> Self {
        Self {
            store,
            actor: actor.into(),
        }
    }

    pub fn store(&self) -> &TrailStore {
        &self.store
    }

    pub fn actor(&self) -> &str {
        &self.actor
    }

    pub async fn serve<R, W>(&self, mut reader: R, mut writer: W) -> Result<()>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let mut line = String::new();
        loop {
            line.clear();
            let bytes = reader.read_line(&mut line).await?;
            if bytes == 0 {
                break;
            }
            if line.trim().is_empty() {
                continue;
            }

            let Some(response) = self.handle_line(&line) else {
                continue;
            };

            let mut encoded = serde_json::to_vec(&response)?;
            encoded.push(b'\n');
            writer.write_all(&encoded).await?;
            writer.flush().await?;
        }
        Ok(())
    }

    pub async fn serve_stdio(&self) -> Result<()> {
        let stdin = BufReader::new(tokio::io::stdin());
        let stdout = tokio::io::stdout();
        self.serve(stdin, stdout).await
    }

    fn handle_line(&self, line: &str) -> Option<Value> {
        let value: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => {
                return Some(json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": {
                        "code": -32700,
                        "message": "Parse error"
                    }
                }));
            }
        };

        let Some(obj) = value.as_object() else {
            return Some(json_rpc_error(Value::Null, -32600, "Invalid Request"));
        };

        // Notifications have no "id" field and must not produce a response.
        let id = obj.get("id")?.clone();

        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            return Some(json_rpc_error(id, -32600, "Invalid Request"));
        };
        let params = obj.get("params").cloned().unwrap_or(Value::Null);

        let response = match method {
            "initialize" => json_rpc_result(
                id,
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {
                        "tools": {}
                    },
                    "serverInfo": {
                        "name": "anthill-trail",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }),
            ),
            "ping" => json_rpc_result(id, json!({})),
            "tools/list" => json_rpc_result(id, json!({ "tools": tool_definitions() })),
            "tools/call" => self.handle_tools_call(id, &params),
            _ => json_rpc_error(id, -32601, "Method not found"),
        };

        Some(response)
    }

    fn handle_tools_call(&self, id: Value, params: &Value) -> Value {
        let Some(params_obj) = params.as_object() else {
            return json_rpc_result(id, tool_error("tools/call params must be an object"));
        };

        let Some(name) = params_obj.get("name").and_then(Value::as_str) else {
            return json_rpc_result(id, tool_error("missing or invalid tool 'name'"));
        };

        let args = match params_obj.get("arguments") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(map)) => map.clone(),
            Some(_) => {
                return json_rpc_result(id, tool_error("'arguments' must be a JSON object"));
            }
        };

        match self.call_tool(name, &args) {
            Ok(text) => json_rpc_result(
                id,
                json!({
                    "content": [{ "type": "text", "text": text }],
                    "isError": false
                }),
            ),
            Err(err) => json_rpc_result(id, tool_error(&err.to_string())),
        }
    }

    fn call_tool(&self, name: &str, args: &Map<String, Value>) -> Result<String> {
        match name {
            "trail_post" => self.tool_trail_post(args),
            "trail_read" => self.tool_trail_read(args),
            "task_handoff" => self.tool_task_handoff(args),
            "file_lease" => self.tool_file_lease(args),
            unknown => Err(AnthillError::Mcp(format!("unknown tool: {unknown}"))),
        }
    }

    fn tool_trail_post(&self, args: &Map<String, Value>) -> Result<String> {
        let to = required_non_empty_str(args, "to")?;
        let kind_str = required_non_empty_str(args, "kind")?;
        let kind: MessageKind = kind_str.parse()?;
        let task_id = optional_str(args, "task_id")?;
        let reply_to = optional_str(args, "reply_to")?;
        let payload = optional_object_or_default(args, "payload")?;

        let msg = self.store.append(NewMessage {
            from: self.actor.clone(),
            to,
            task_id,
            reply_to,
            kind,
            payload,
        })?;

        Ok(serde_json::to_string(&msg)?)
    }

    fn tool_trail_read(&self, args: &Map<String, Value>) -> Result<String> {
        let limit = optional_usize(args, "limit")?;
        let advance_cursor = optional_bool(args, "advance_cursor")?.unwrap_or(true);

        let cursor = self.store.load_cursor(&self.actor)?;
        let (messages, next_cursor) = self.store.read_since(cursor, limit)?;
        if advance_cursor {
            self.store.save_cursor(&self.actor, next_cursor)?;
        }

        Ok(serde_json::to_string(&json!({
            "messages": messages,
            "cursor": next_cursor
        }))?)
    }

    fn tool_task_handoff(&self, args: &Map<String, Value>) -> Result<String> {
        let to_chamber = required_non_empty_str(args, "to_chamber")?;
        let task_id = required_non_empty_str(args, "task_id")?;
        let summary = required_non_empty_str(args, "summary")?;
        let branch = optional_str(args, "branch")?;
        let artifacts = optional_string_array(args, "artifacts")?;

        let to = if to_chamber == "queen" || to_chamber.starts_with("chamber:") {
            to_chamber
        } else {
            format!("chamber:{to_chamber}")
        };

        let msg = self.store.append(NewMessage {
            from: self.actor.clone(),
            to,
            task_id: Some(task_id),
            reply_to: None,
            kind: MessageKind::TaskHandoff,
            payload: json!({
                "summary": summary,
                "branch": branch,
                "artifacts": artifacts
            }),
        })?;

        Ok(serde_json::to_string(&msg)?)
    }

    fn tool_file_lease(&self, args: &Map<String, Value>) -> Result<String> {
        let paths = required_string_array(args, "paths")?;
        if paths.is_empty() {
            return Err(AnthillError::Mcp(
                "'paths' must be a non-empty array of strings".into(),
            ));
        }

        let action = required_non_empty_str(args, "action")?;
        if action != "acquire" && action != "release" {
            return Err(AnthillError::Mcp(
                "'action' must be \"acquire\" or \"release\"".into(),
            ));
        }

        let task_id = optional_str(args, "task_id")?;

        let msg = self.store.append(NewMessage {
            from: self.actor.clone(),
            to: "all".to_string(),
            task_id,
            reply_to: None,
            kind: MessageKind::FileLease,
            payload: json!({
                "action": action,
                "paths": paths
            }),
        })?;

        Ok(serde_json::to_string(&msg)?)
    }
}

fn json_rpc_result(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn json_rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    })
}

fn tool_error(message: &str) -> Value {
    json!({
        "content": [{ "type": "text", "text": message }],
        "isError": true
    })
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "trail_post",
            "description": "Append a message to trail.jsonl from the current actor.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "to": {
                        "type": "string",
                        "description": "Recipient actor (e.g. \"queen\", \"chamber:builder\", or \"all\")"
                    },
                    "kind": {
                        "type": "string",
                        "description": "Message kind (e.g. \"task.progress\", \"agent.question\", \"task.complete\")"
                    },
                    "task_id": {
                        "type": "string",
                        "description": "Optional associated task identifier"
                    },
                    "reply_to": {
                        "type": "string",
                        "description": "Optional message id being replied to"
                    },
                    "payload": {
                        "type": "object",
                        "description": "Optional JSON object payload"
                    }
                },
                "required": ["to", "kind"]
            }
        },
        {
            "name": "trail_read",
            "description": "Read new messages from trail.jsonl starting from the actor's saved cursor.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Maximum number of messages to return"
                    },
                    "advance_cursor": {
                        "type": "boolean",
                        "default": true,
                        "description": "Whether to persist the updated cursor after reading"
                    }
                }
            }
        },
        {
            "name": "task_handoff",
            "description": "Hand off a task to another chamber or the queen.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "to_chamber": {
                        "type": "string",
                        "description": "Target chamber name or \"queen\""
                    },
                    "task_id": {
                        "type": "string",
                        "description": "Task identifier being handed off"
                    },
                    "summary": {
                        "type": "string",
                        "description": "Summary of work completed and next steps"
                    },
                    "branch": {
                        "type": "string",
                        "description": "Optional git branch name"
                    },
                    "artifacts": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional list of artifact paths"
                    }
                },
                "required": ["to_chamber", "task_id", "summary"]
            }
        },
        {
            "name": "file_lease",
            "description": "Acquire or release a file lease broadcast to all actors.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "paths": {
                        "type": "array",
                        "items": { "type": "string" },
                        "minItems": 1,
                        "description": "Non-empty list of file paths"
                    },
                    "action": {
                        "type": "string",
                        "enum": ["acquire", "release"],
                        "description": "Lease action: \"acquire\" or \"release\""
                    },
                    "task_id": {
                        "type": "string",
                        "description": "Optional associated task identifier"
                    }
                },
                "required": ["paths", "action"]
            }
        }
    ])
}

fn required_non_empty_str(args: &Map<String, Value>, key: &str) -> Result<String> {
    let val = args
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| AnthillError::Mcp(format!("missing or invalid string '{key}'")))?;
    if val.trim().is_empty() {
        return Err(AnthillError::Mcp(format!("'{key}' must not be empty")));
    }
    Ok(val.to_string())
}

fn optional_str(args: &Map<String, Value>, key: &str) -> Result<Option<String>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(AnthillError::Mcp(format!("'{key}' must be a string"))),
    }
}

fn optional_object_or_default(args: &Map<String, Value>, key: &str) -> Result<Value> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(json!({})),
        Some(obj @ Value::Object(_)) => Ok(obj.clone()),
        Some(_) => Err(AnthillError::Mcp(format!("'{key}' must be a JSON object"))),
    }
}

fn optional_usize(args: &Map<String, Value>, key: &str) -> Result<Option<usize>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => {
            let v = n.as_u64().ok_or_else(|| {
                AnthillError::Mcp(format!("'{key}' must be a non-negative integer"))
            })?;
            let converted = usize::try_from(v).map_err(|_| {
                AnthillError::Mcp(format!("'{key}' exceeds maximum supported size"))
            })?;
            Ok(Some(converted))
        }
        Some(_) => Err(AnthillError::Mcp(format!(
            "'{key}' must be a non-negative integer"
        ))),
    }
}

fn optional_bool(args: &Map<String, Value>, key: &str) -> Result<Option<bool>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(AnthillError::Mcp(format!("'{key}' must be a boolean"))),
    }
}

fn required_string_array(args: &Map<String, Value>, key: &str) -> Result<Vec<String>> {
    let arr = args
        .get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| AnthillError::Mcp(format!("missing or invalid array '{key}'")))?;
    parse_string_array(arr, key)
}

fn optional_string_array(args: &Map<String, Value>, key: &str) -> Result<Vec<String>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(arr)) => parse_string_array(arr, key),
        Some(_) => Err(AnthillError::Mcp(format!(
            "'{key}' must be an array of strings"
        ))),
    }
}

fn parse_string_array(arr: &[Value], key: &str) -> Result<Vec<String>> {
    arr.iter()
        .map(|item| {
            item.as_str()
                .map(str::to_string)
                .ok_or_else(|| AnthillError::Mcp(format!("'{key}' items must be strings")))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use anthill_core::{Cursor, Message};
    use std::io::Cursor as IoCursor;

    async fn run_requests(server: &TrailMcpServer, input: &str) -> Vec<Value> {
        let reader = BufReader::new(IoCursor::new(input.as_bytes().to_vec()));
        let mut output = Vec::new();
        server.serve(reader, &mut output).await.unwrap();
        let text = String::from_utf8(output).unwrap();
        text.lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .collect()
    }

    fn call_tool_req(id: u64, name: &str, arguments: Value) -> String {
        serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {
                "name": name,
                "arguments": arguments
            }
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn initialize_notification_ping_and_tools_list() {
        let dir = tempfile::tempdir().unwrap();
        let store = TrailStore::open_or_init(dir.path()).unwrap();
        let server = TrailMcpServer::new(store, "chamber:builder");

        let input = [
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}).to_string(),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}).to_string(),
            "   \n".to_string(),
            json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}).to_string(),
            json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list"}).to_string(),
        ]
        .join("\n")
            + "\n";

        let responses = run_requests(&server, &input).await;
        assert_eq!(responses.len(), 3);

        assert_eq!(responses[0]["id"], 1);
        assert_eq!(responses[0]["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(
            responses[0]["result"]["serverInfo"]["name"],
            "anthill-trail"
        );
        assert_eq!(
            responses[0]["result"]["serverInfo"]["version"],
            env!("CARGO_PKG_VERSION")
        );
        assert!(responses[0]["result"]["capabilities"]["tools"].is_object());

        assert_eq!(responses[1]["id"], 2);
        assert_eq!(responses[1]["result"], json!({}));

        assert_eq!(responses[2]["id"], 3);
        let tools = responses[2]["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(
            names,
            vec!["trail_post", "trail_read", "task_handoff", "file_lease"]
        );
        for tool in tools {
            assert!(tool["description"].is_string());
            assert!(tool["inputSchema"].is_object());
        }
    }

    #[tokio::test]
    async fn trail_post_and_trail_read_advance_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let store = TrailStore::open_or_init(dir.path()).unwrap();
        let writer_server = TrailMcpServer::new(store.clone(), "queen");
        let reader_server = TrailMcpServer::new(store.clone(), "chamber:builder");

        let post1 = call_tool_req(
            1,
            "trail_post",
            json!({
                "to": "chamber:builder",
                "kind": "task.assign",
                "task_id": "T-001",
                "payload": { "goal": "implement mcp" }
            }),
        );
        let post2 = call_tool_req(
            2,
            "trail_post",
            json!({
                "to": "chamber:builder",
                "kind": "task.progress",
                "task_id": "T-001",
                "reply_to": "msg-0",
                "payload": { "pct": 50 }
            }),
        );
        let post_resp = run_requests(&writer_server, &format!("{post1}\n{post2}\n")).await;
        assert_eq!(post_resp.len(), 2);
        assert_eq!(post_resp[0]["result"]["isError"], false);
        let posted1: Message = serde_json::from_str(
            post_resp[0]["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(posted1.seq, 1);
        assert_eq!(posted1.from, "queen");
        assert_eq!(posted1.to, "chamber:builder");
        assert_eq!(posted1.kind, MessageKind::TaskAssign);

        // First read with limit=1 advances cursor after seq 1.
        let read1 = call_tool_req(10, "trail_read", json!({ "limit": 1 }));
        let resp1 = run_requests(&reader_server, &format!("{read1}\n")).await;
        assert_eq!(resp1[0]["result"]["isError"], false);
        let body1: Value =
            serde_json::from_str(resp1[0]["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(body1["messages"].as_array().unwrap().len(), 1);
        assert_eq!(body1["messages"][0]["seq"], 1);
        let cur1: Cursor = serde_json::from_value(body1["cursor"].clone()).unwrap();
        assert_eq!(cur1.last_seq, 1);
        assert_eq!(store.load_cursor("chamber:builder").unwrap(), cur1);

        // Peek with advance_cursor=false returns seq 2 without moving saved cursor.
        let read_peek = call_tool_req(11, "trail_read", json!({ "advance_cursor": false }));
        let resp_peek = run_requests(&reader_server, &format!("{read_peek}\n")).await;
        let body_peek: Value = serde_json::from_str(
            resp_peek[0]["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body_peek["messages"].as_array().unwrap().len(), 1);
        assert_eq!(body_peek["messages"][0]["seq"], 2);
        assert_eq!(store.load_cursor("chamber:builder").unwrap(), cur1);

        // Second advancing read consumes seq 2 and updates cursor; third read is empty.
        let read2 = call_tool_req(12, "trail_read", json!({}));
        let read3 = call_tool_req(13, "trail_read", json!({}));
        let resp23 = run_requests(&reader_server, &format!("{read2}\n{read3}\n")).await;
        let body2: Value =
            serde_json::from_str(resp23[0]["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(body2["messages"].as_array().unwrap().len(), 1);
        assert_eq!(body2["messages"][0]["seq"], 2);
        let cur2: Cursor = serde_json::from_value(body2["cursor"].clone()).unwrap();
        assert_eq!(cur2.last_seq, 2);
        assert_eq!(store.load_cursor("chamber:builder").unwrap(), cur2);

        let body3: Value =
            serde_json::from_str(resp23[1]["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert!(body3["messages"].as_array().unwrap().is_empty());
        assert_eq!(
            serde_json::from_value::<Cursor>(body3["cursor"].clone()).unwrap(),
            cur2
        );
    }

    #[tokio::test]
    async fn task_handoff_normalizes_target_and_records_payload() {
        let dir = tempfile::tempdir().unwrap();
        let store = TrailStore::open_or_init(dir.path()).unwrap();
        let server = TrailMcpServer::new(store, "chamber:scout");

        let req1 = call_tool_req(
            1,
            "task_handoff",
            json!({
                "to_chamber": "builder",
                "task_id": "T-42",
                "summary": "Recon complete",
                "branch": "feat/mcp",
                "artifacts": ["notes.md", "plan.json"]
            }),
        );
        let req2 = call_tool_req(
            2,
            "task_handoff",
            json!({
                "to_chamber": "queen",
                "task_id": "T-43",
                "summary": "Escalating"
            }),
        );
        let req3 = call_tool_req(
            3,
            "task_handoff",
            json!({
                "to_chamber": "chamber:reviewer",
                "task_id": "T-44",
                "summary": "Ready for review"
            }),
        );

        let responses = run_requests(&server, &format!("{req1}\n{req2}\n{req3}\n")).await;
        assert_eq!(responses.len(), 3);

        let m1: Message = serde_json::from_str(
            responses[0]["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(m1.to, "chamber:builder");
        assert_eq!(m1.kind, MessageKind::TaskHandoff);
        assert_eq!(m1.task_id.as_deref(), Some("T-42"));
        assert_eq!(m1.payload["summary"], "Recon complete");
        assert_eq!(m1.payload["branch"], "feat/mcp");
        assert_eq!(m1.payload["artifacts"], json!(["notes.md", "plan.json"]));

        let m2: Message = serde_json::from_str(
            responses[1]["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(m2.to, "queen");
        assert_eq!(m2.payload["branch"], Value::Null);
        assert_eq!(m2.payload["artifacts"], json!([]));

        let m3: Message = serde_json::from_str(
            responses[2]["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(m3.to, "chamber:reviewer");
    }

    #[tokio::test]
    async fn file_lease_acquires_releases_and_validates() {
        let dir = tempfile::tempdir().unwrap();
        let store = TrailStore::open_or_init(dir.path()).unwrap();
        let server = TrailMcpServer::new(store, "chamber:builder");

        let acquire = call_tool_req(
            1,
            "file_lease",
            json!({
                "paths": ["crates/anthill-trail/src/mcp.rs"],
                "action": "acquire",
                "task_id": "T-09"
            }),
        );
        let release = call_tool_req(
            2,
            "file_lease",
            json!({
                "paths": ["crates/anthill-trail/src/mcp.rs"],
                "action": "release"
            }),
        );
        let bad_action = call_tool_req(
            3,
            "file_lease",
            json!({
                "paths": ["a.rs"],
                "action": "steal"
            }),
        );
        let empty_paths = call_tool_req(
            4,
            "file_lease",
            json!({
                "paths": [],
                "action": "acquire"
            }),
        );

        let responses = run_requests(
            &server,
            &format!("{acquire}\n{release}\n{bad_action}\n{empty_paths}\n"),
        )
        .await;
        assert_eq!(responses.len(), 4);

        let m1: Message = serde_json::from_str(
            responses[0]["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(m1.to, "all");
        assert_eq!(m1.kind, MessageKind::FileLease);
        assert_eq!(m1.task_id.as_deref(), Some("T-09"));
        assert_eq!(m1.payload["action"], "acquire");
        assert_eq!(
            m1.payload["paths"],
            json!(["crates/anthill-trail/src/mcp.rs"])
        );

        let m2: Message = serde_json::from_str(
            responses[1]["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(m2.payload["action"], "release");

        assert_eq!(responses[2]["result"]["isError"], true);
        assert_eq!(responses[3]["result"]["isError"], true);
    }

    #[tokio::test]
    async fn handles_unknown_tool_invalid_kind_unknown_method_and_parse_error() {
        let dir = tempfile::tempdir().unwrap();
        let store = TrailStore::open_or_init(dir.path()).unwrap();
        let server = TrailMcpServer::new(store, "chamber:builder");

        let unknown_tool = call_tool_req(1, "does_not_exist", json!({}));
        let invalid_kind = call_tool_req(
            2,
            "trail_post",
            json!({ "to": "queen", "kind": "not.a.kind" }),
        );
        let unknown_method =
            json!({"jsonrpc": "2.0", "id": 3, "method": "resources/list"}).to_string();
        let bad_json = "{not valid json".to_string();

        let input = format!("{unknown_tool}\n{invalid_kind}\n{unknown_method}\n{bad_json}\n");
        let responses = run_requests(&server, &input).await;
        assert_eq!(responses.len(), 4);

        assert_eq!(responses[0]["id"], 1);
        assert_eq!(responses[0]["result"]["isError"], true);

        assert_eq!(responses[1]["id"], 2);
        assert_eq!(responses[1]["result"]["isError"], true);

        assert_eq!(responses[2]["id"], 3);
        assert_eq!(responses[2]["error"]["code"], -32601);
        assert_eq!(responses[2]["error"]["message"], "Method not found");

        assert_eq!(responses[3]["id"], Value::Null);
        assert_eq!(responses[3]["error"]["code"], -32700);
        assert_eq!(responses[3]["error"]["message"], "Parse error");
    }
}
