use anthill_core::{AnthillError, Result};
use async_trait::async_trait;
use reqwest::Client;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{CompletionRequest, CompletionResponse, LlmProvider, Role, TokenUsage, ToolCall};

const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
const ANTHROPIC_VERSION: &str = "2023-06-01";
const DEFAULT_MAX_TOKENS: u32 = 4096;

#[derive(Debug, Clone)]
pub struct AnthropicProvider {
    client: Client,
    api_key: String,
    base_url: String,
}

impl AnthropicProvider {
    pub fn new(api_key: String, base_url: Option<String>) -> Result<Self> {
        let api_key = api_key.trim().to_string();
        if api_key.is_empty() {
            return Err(AnthillError::Provider(
                "ANTHROPIC_API_KEY cannot be empty".into(),
            ));
        }

        let base_url = base_url
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_string())
            .trim()
            .trim_end_matches('/')
            .to_string();

        if base_url.is_empty() {
            return Err(AnthillError::Provider("base_url cannot be empty".into()));
        }

        Ok(Self {
            client: Client::new(),
            api_key,
            base_url,
        })
    }

    fn build_payload(&self, req: &CompletionRequest) -> Result<Value> {
        let mut system_parts: Vec<&str> = Vec::new();
        if let Some(sys) = &req.system_prompt
            && !sys.trim().is_empty()
        {
            system_parts.push(sys.as_str());
        }
        for msg in &req.messages {
            if msg.role == Role::System && !msg.content.trim().is_empty() {
                system_parts.push(msg.content.as_str());
            }
        }

        let mut messages: Vec<Value> = Vec::new();
        let mut pending_tool_results: Vec<Value> = Vec::new();

        let flush_tool_results = |messages: &mut Vec<Value>, pending: &mut Vec<Value>| {
            if !pending.is_empty() {
                let blocks = std::mem::take(pending);
                messages.push(json!({
                    "role": "user",
                    "content": blocks,
                }));
            }
        };

        for msg in &req.messages {
            match msg.role {
                Role::System => {}
                Role::Tool => {
                    let tr = msg.tool_result.as_ref().ok_or_else(|| {
                        AnthillError::Provider("Role::Tool message is missing tool_result".into())
                    })?;
                    pending_tool_results.push(json!({
                        "type": "tool_result",
                        "tool_use_id": tr.tool_call_id,
                        "content": tr.content,
                        "is_error": tr.is_error,
                    }));
                }
                Role::User => {
                    flush_tool_results(&mut messages, &mut pending_tool_results);
                    messages.push(json!({
                        "role": "user",
                        "content": msg.content,
                    }));
                }
                Role::Assistant => {
                    flush_tool_results(&mut messages, &mut pending_tool_results);
                    let mut blocks = Vec::new();
                    if !msg.content.is_empty() {
                        blocks.push(json!({
                            "type": "text",
                            "text": msg.content,
                        }));
                    }
                    for tc in &msg.tool_calls {
                        blocks.push(json!({
                            "type": "tool_use",
                            "id": tc.id,
                            "name": tc.name,
                            "input": tc.arguments,
                        }));
                    }
                    if blocks.is_empty() {
                        blocks.push(json!({
                            "type": "text",
                            "text": "",
                        }));
                    }
                    messages.push(json!({
                        "role": "assistant",
                        "content": blocks,
                    }));
                }
            }
        }
        flush_tool_results(&mut messages, &mut pending_tool_results);

        let mut body = json!({
            "model": req.model,
            "max_tokens": req.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
            "messages": messages,
        });

        if !system_parts.is_empty() {
            body["system"] = Value::String(system_parts.join("\n\n"));
        }

        if !req.tools.is_empty() {
            let tools: Vec<Value> = req
                .tools
                .iter()
                .map(|t| {
                    json!({
                        "name": t.name,
                        "description": t.description,
                        "input_schema": t.parameters,
                    })
                })
                .collect();
            body["tools"] = Value::Array(tools);
        }

        if let Some(temperature) = req.temperature {
            body["temperature"] = json!(temperature);
        }

        Ok(body)
    }
}

#[derive(Debug, Deserialize)]
struct AnthropicResponse {
    content: Vec<AnthropicContentBlock>,
    #[serde(default)]
    stop_reason: Option<String>,
    #[serde(default)]
    usage: Option<AnthropicUsage>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum AnthropicContentBlock {
    Text {
        text: String,
    },
    ToolUse {
        id: String,
        name: String,
        #[serde(default)]
        input: Value,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
struct AnthropicUsage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
}

#[async_trait]
impl LlmProvider for AnthropicProvider {
    async fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse> {
        let url = format!("{}/v1/messages", self.base_url);
        let payload = self.build_payload(req)?;

        let response = self
            .client
            .post(&url)
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", ANTHROPIC_VERSION)
            .header("content-type", "application/json")
            .json(&payload)
            .send()
            .await
            .map_err(|e| AnthillError::Provider(format!("anthropic request failed: {e}")))?;

        let status = response.status();
        let body_text = response.text().await.map_err(|e| {
            AnthillError::Provider(format!("anthropic failed reading response body: {e}"))
        })?;

        if !status.is_success() {
            return Err(AnthillError::Provider(format!(
                "anthropic HTTP {status}: {body_text}"
            )));
        }

        let parsed: AnthropicResponse = serde_json::from_str(&body_text).map_err(|e| {
            AnthillError::Provider(format!("anthropic malformed response JSON: {e}"))
        })?;

        let mut content = String::new();
        let mut tool_calls = Vec::new();

        for block in parsed.content {
            match block {
                AnthropicContentBlock::Text { text } => {
                    if !content.is_empty() && !text.is_empty() {
                        content.push('\n');
                    }
                    content.push_str(&text);
                }
                AnthropicContentBlock::ToolUse { id, name, input } => {
                    let arguments = if input.is_null() { json!({}) } else { input };
                    tool_calls.push(ToolCall {
                        id,
                        name,
                        arguments,
                    });
                }
                AnthropicContentBlock::Other => {}
            }
        }

        let usage = parsed
            .usage
            .map(|u| TokenUsage {
                input_tokens: u.input_tokens,
                output_tokens: u.output_tokens,
            })
            .unwrap_or_default();

        Ok(CompletionResponse {
            content,
            tool_calls,
            usage,
            stop_reason: parsed.stop_reason,
        })
    }

    fn name(&self) -> &'static str {
        "anthropic"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ChatMessage, ToolDefinition};
    use std::collections::HashMap;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    struct CapturedRequest {
        method: String,
        path: String,
        headers: HashMap<String, String>,
        body: Value,
    }

    async fn spawn_mock_server(
        status: u16,
        reason: &str,
        response_body: Value,
    ) -> (String, tokio::task::JoinHandle<CapturedRequest>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let reason = reason.to_string();
        let body_str = response_body.to_string();

        let handle = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];

            let header_end = loop {
                let n = socket.read(&mut tmp).await.unwrap();
                assert!(n > 0, "unexpected EOF reading request headers");
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos;
                }
            };

            let header_text = String::from_utf8_lossy(&buf[..header_end]).to_string();
            let mut lines = header_text.split("\r\n");
            let request_line = lines.next().unwrap();
            let mut parts = request_line.split_whitespace();
            let method = parts.next().unwrap().to_string();
            let path = parts.next().unwrap().to_string();

            let mut headers = HashMap::new();
            let mut content_length = 0usize;
            for line in lines {
                if let Some((k, v)) = line.split_once(':') {
                    let key = k.trim().to_ascii_lowercase();
                    let val = v.trim().to_string();
                    if key == "content-length" {
                        content_length = val.parse().unwrap_or(0);
                    }
                    headers.insert(key, val);
                }
            }

            let body_start = header_end + 4;
            while buf.len() - body_start < content_length {
                let n = socket.read(&mut tmp).await.unwrap();
                assert!(n > 0, "unexpected EOF reading request body");
                buf.extend_from_slice(&tmp[..n]);
            }
            let body: Value =
                serde_json::from_slice(&buf[body_start..body_start + content_length]).unwrap();

            let http_resp = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body_str.len(),
                body_str
            );
            socket.write_all(http_resp.as_bytes()).await.unwrap();
            socket.shutdown().await.unwrap();

            CapturedRequest {
                method,
                path,
                headers,
                body,
            }
        });

        (format!("http://{addr}"), handle)
    }

    #[test]
    fn constructor_rejects_empty_api_key() {
        assert!(AnthropicProvider::new("".into(), None).is_err());
        assert!(AnthropicProvider::new("   ".into(), None).is_err());
        assert!(AnthropicProvider::new("sk-ant-test".into(), None).is_ok());
    }

    #[tokio::test]
    async fn sends_required_headers_and_parses_tool_use_response() {
        let resp_json = json!({
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "content": [
                {"type": "text", "text": "Let me inspect that."},
                {"type": "tool_use", "id": "toolu_01", "name": "read_file", "input": {"path": "src/lib.rs"}}
            ],
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 120, "output_tokens": 35}
        });
        let (base_url, server) = spawn_mock_server(200, "OK", resp_json).await;

        let provider = AnthropicProvider::new("sk-ant-secret".into(), Some(base_url)).unwrap();
        let req = CompletionRequest {
            model: "claude-sonnet-4-5".into(),
            system_prompt: Some("Primary system.".into()),
            messages: vec![
                ChatMessage::system("Secondary system."),
                ChatMessage::user("Inspect lib.rs"),
            ],
            tools: vec![ToolDefinition {
                name: "read_file".into(),
                description: "Read file contents".into(),
                parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
            }],
            max_tokens: None,
            temperature: Some(0.1),
        };

        let res = provider.complete(&req).await.unwrap();
        assert_eq!(res.content, "Let me inspect that.");
        assert_eq!(res.stop_reason.as_deref(), Some("tool_use"));
        assert_eq!(
            res.usage,
            TokenUsage {
                input_tokens: 120,
                output_tokens: 35
            }
        );
        assert_eq!(res.tool_calls.len(), 1);
        assert_eq!(res.tool_calls[0].id, "toolu_01");
        assert_eq!(res.tool_calls[0].name, "read_file");
        assert_eq!(res.tool_calls[0].arguments, json!({"path": "src/lib.rs"}));

        let captured = server.await.unwrap();
        assert_eq!(captured.method, "POST");
        assert_eq!(captured.path, "/v1/messages");
        assert_eq!(
            captured.headers.get("x-api-key").map(String::as_str),
            Some("sk-ant-secret")
        );
        assert_eq!(
            captured
                .headers
                .get("anthropic-version")
                .map(String::as_str),
            Some("2023-06-01")
        );
        assert_eq!(
            captured.headers.get("content-type").map(String::as_str),
            Some("application/json")
        );
        assert_eq!(captured.body["max_tokens"], 4096);
        assert_eq!(
            captured.body["system"],
            "Primary system.\n\nSecondary system."
        );
        assert_eq!(captured.body["messages"].as_array().unwrap().len(), 1);
        assert_eq!(captured.body["messages"][0]["role"], "user");
        assert_eq!(captured.body["tools"][0]["name"], "read_file");
        assert_eq!(captured.body["tools"][0]["input_schema"]["type"], "object");
    }

    #[tokio::test]
    async fn coalesces_consecutive_tool_results_into_single_user_message() {
        let resp_json = json!({
            "content": [{"type": "text", "text": "All done."}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 200, "output_tokens": 12}
        });
        let (base_url, server) = spawn_mock_server(200, "OK", resp_json).await;

        let provider = AnthropicProvider::new("sk-ant-secret".into(), Some(base_url)).unwrap();
        let req = CompletionRequest {
            model: "claude-sonnet-4-5".into(),
            system_prompt: None,
            messages: vec![
                ChatMessage::user("Run two tools"),
                ChatMessage::assistant_tool_calls(
                    "Running both",
                    vec![
                        ToolCall {
                            id: "toolu_1".into(),
                            name: "t1".into(),
                            arguments: json!({"a": 1}),
                        },
                        ToolCall {
                            id: "toolu_2".into(),
                            name: "t2".into(),
                            arguments: json!({"b": 2}),
                        },
                    ],
                ),
                ChatMessage::tool_result("toolu_1", "t1", "ok1", false),
                ChatMessage::tool_result("toolu_2", "t2", "boom", true),
            ],
            tools: vec![],
            max_tokens: Some(1024),
            temperature: None,
        };

        let res = provider.complete(&req).await.unwrap();
        assert_eq!(res.content, "All done.");
        assert_eq!(res.stop_reason.as_deref(), Some("end_turn"));

        let captured = server.await.unwrap();
        assert_eq!(captured.body["max_tokens"], 1024);
        assert!(captured.body.get("system").is_none());
        let msgs = captured.body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[1]["role"], "assistant");
        assert_eq!(msgs[1]["content"].as_array().unwrap().len(), 3);
        assert_eq!(msgs[1]["content"][0]["type"], "text");
        assert_eq!(msgs[1]["content"][1]["type"], "tool_use");
        assert_eq!(msgs[1]["content"][2]["type"], "tool_use");

        assert_eq!(msgs[2]["role"], "user");
        let tool_blocks = msgs[2]["content"].as_array().unwrap();
        assert_eq!(tool_blocks.len(), 2);
        assert_eq!(tool_blocks[0]["type"], "tool_result");
        assert_eq!(tool_blocks[0]["tool_use_id"], "toolu_1");
        assert_eq!(tool_blocks[0]["content"], "ok1");
        assert_eq!(tool_blocks[0]["is_error"], false);
        assert_eq!(tool_blocks[1]["type"], "tool_result");
        assert_eq!(tool_blocks[1]["tool_use_id"], "toolu_2");
        assert_eq!(tool_blocks[1]["content"], "boom");
        assert_eq!(tool_blocks[1]["is_error"], true);
    }

    #[tokio::test]
    async fn returns_provider_error_on_http_failure() {
        let err_json = json!({"type": "error", "error": {"message": "rate_limit"}});
        let (base_url, server) = spawn_mock_server(429, "Too Many Requests", err_json).await;

        let provider = AnthropicProvider::new("sk-ant-secret".into(), Some(base_url)).unwrap();
        let req = CompletionRequest {
            model: "claude-sonnet-4-5".into(),
            system_prompt: None,
            messages: vec![ChatMessage::user("hi")],
            tools: vec![],
            max_tokens: None,
            temperature: None,
        };

        let err = provider.complete(&req).await.unwrap_err();
        assert!(matches!(err, AnthillError::Provider(_)));
        assert!(err.to_string().contains("429"));
        let _ = server.await.unwrap();
    }
}
