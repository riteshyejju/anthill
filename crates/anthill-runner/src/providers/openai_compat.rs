use anthill_core::{AnthillError, Result};
use async_trait::async_trait;
use reqwest::Client;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{CompletionRequest, CompletionResponse, LlmProvider, Role, TokenUsage, ToolCall};

const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";

#[derive(Debug, Clone)]
pub struct OpenAiCompatProvider {
    client: Client,
    api_key: Option<String>,
    base_url: String,
}

impl OpenAiCompatProvider {
    pub fn new(api_key: Option<String>, base_url: Option<String>) -> Result<Self> {
        let base_url = base_url
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_string())
            .trim()
            .trim_end_matches('/')
            .to_string();

        if base_url.is_empty() {
            return Err(AnthillError::Provider("base_url cannot be empty".into()));
        }

        let api_key = api_key.and_then(|k| {
            let trimmed = k.trim().to_string();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        });

        let is_openai_host = reqwest::Url::parse(&base_url)
            .ok()
            .and_then(|url| {
                url.host_str()
                    .map(|host| host.eq_ignore_ascii_case("api.openai.com"))
            })
            .unwrap_or_else(|| base_url.contains("api.openai.com"));

        if is_openai_host && api_key.is_none() {
            return Err(AnthillError::Provider(
                "OPENAI_API_KEY is required when using api.openai.com".into(),
            ));
        }

        Ok(Self {
            client: Client::new(),
            api_key,
            base_url,
        })
    }

    fn build_payload(&self, req: &CompletionRequest) -> Result<Value> {
        let mut messages = Vec::new();

        if let Some(system_prompt) = &req.system_prompt
            && !system_prompt.is_empty()
        {
            messages.push(json!({
                "role": "system",
                "content": system_prompt,
            }));
        }

        for msg in &req.messages {
            match msg.role {
                Role::System => {
                    messages.push(json!({
                        "role": "system",
                        "content": msg.content,
                    }));
                }
                Role::User => {
                    messages.push(json!({
                        "role": "user",
                        "content": msg.content,
                    }));
                }
                Role::Assistant => {
                    if msg.tool_calls.is_empty() {
                        messages.push(json!({
                            "role": "assistant",
                            "content": msg.content,
                        }));
                    } else {
                        let tool_calls: Vec<Value> = msg
                            .tool_calls
                            .iter()
                            .map(|tc| {
                                json!({
                                    "id": tc.id,
                                    "type": "function",
                                    "function": {
                                        "name": tc.name,
                                        "arguments": tc.arguments.to_string(),
                                    },
                                })
                            })
                            .collect();
                        messages.push(json!({
                            "role": "assistant",
                            "content": msg.content,
                            "tool_calls": tool_calls,
                        }));
                    }
                }
                Role::Tool => {
                    let tr = msg.tool_result.as_ref().ok_or_else(|| {
                        AnthillError::Provider("Role::Tool message is missing tool_result".into())
                    })?;
                    messages.push(json!({
                        "role": "tool",
                        "tool_call_id": tr.tool_call_id,
                        "content": tr.content,
                    }));
                }
            }
        }

        let mut body = json!({
            "model": req.model,
            "messages": messages,
        });

        if !req.tools.is_empty() {
            let tools: Vec<Value> = req
                .tools
                .iter()
                .map(|t| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": t.name,
                            "description": t.description,
                            "parameters": t.parameters,
                        },
                    })
                })
                .collect();
            body["tools"] = Value::Array(tools);
        }

        if let Some(max_tokens) = req.max_tokens {
            body["max_tokens"] = json!(max_tokens);
        }
        if let Some(temperature) = req.temperature {
            body["temperature"] = json!(temperature);
        }

        Ok(body)
    }
}

#[derive(Debug, Deserialize)]
struct OpenAiResponse {
    choices: Vec<OpenAiChoice>,
    #[serde(default)]
    usage: Option<OpenAiUsage>,
}

#[derive(Debug, Deserialize)]
struct OpenAiChoice {
    message: OpenAiMessage,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OpenAiMessage {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<OpenAiToolCall>>,
}

#[derive(Debug, Deserialize)]
struct OpenAiToolCall {
    id: String,
    function: OpenAiFunctionCall,
}

#[derive(Debug, Deserialize)]
struct OpenAiFunctionCall {
    name: String,
    arguments: Value,
}

#[derive(Debug, Deserialize)]
struct OpenAiUsage {
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
}

fn parse_tool_arguments(raw: Value) -> Result<Value> {
    match raw {
        Value::String(s) => {
            if s.trim().is_empty() {
                Ok(json!({}))
            } else {
                serde_json::from_str::<Value>(&s).map_err(|e| {
                    AnthillError::Provider(format!("invalid tool call arguments JSON: {e}"))
                })
            }
        }
        Value::Null => Ok(json!({})),
        other => Ok(other),
    }
}

#[async_trait]
impl LlmProvider for OpenAiCompatProvider {
    async fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse> {
        let url = format!("{}/chat/completions", self.base_url);
        let payload = self.build_payload(req)?;

        let mut request = self.client.post(&url).json(&payload);
        if let Some(api_key) = &self.api_key {
            request = request.bearer_auth(api_key);
        }

        let response = request
            .send()
            .await
            .map_err(|e| AnthillError::Provider(format!("openai_compat request failed: {e}")))?;

        let status = response.status();
        let body_text = response.text().await.map_err(|e| {
            AnthillError::Provider(format!("openai_compat failed reading response body: {e}"))
        })?;

        if !status.is_success() {
            return Err(AnthillError::Provider(format!(
                "openai_compat HTTP {status}: {body_text}"
            )));
        }

        let parsed: OpenAiResponse = serde_json::from_str(&body_text).map_err(|e| {
            AnthillError::Provider(format!("openai_compat malformed response JSON: {e}"))
        })?;

        let choice = parsed.choices.into_iter().next().ok_or_else(|| {
            AnthillError::Provider("openai_compat response contained no choices".into())
        })?;

        let mut tool_calls = Vec::new();
        if let Some(raw_calls) = choice.message.tool_calls {
            for tc in raw_calls {
                tool_calls.push(ToolCall {
                    id: tc.id,
                    name: tc.function.name,
                    arguments: parse_tool_arguments(tc.function.arguments)?,
                });
            }
        }

        let usage = parsed
            .usage
            .map(|u| TokenUsage {
                input_tokens: u.prompt_tokens,
                output_tokens: u.completion_tokens,
            })
            .unwrap_or_default();

        Ok(CompletionResponse {
            content: choice.message.content.unwrap_or_default(),
            tool_calls,
            usage,
            stop_reason: choice.finish_reason,
        })
    }

    fn name(&self) -> &'static str {
        "openai_compat"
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

            let header_bytes = &buf[..header_end];
            let header_text = String::from_utf8_lossy(header_bytes).to_string();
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
            let body_slice = &buf[body_start..body_start + content_length];
            let body: Value = serde_json::from_slice(body_slice).unwrap();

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

        (format!("http://{addr}/v1"), handle)
    }

    #[test]
    fn constructor_requires_key_for_default_openai_host() {
        assert!(OpenAiCompatProvider::new(None, None).is_err());
        assert!(OpenAiCompatProvider::new(Some("   ".into()), None).is_err());
        assert!(
            OpenAiCompatProvider::new(None, Some("https://api.openai.com/v1/".into())).is_err()
        );
        assert!(OpenAiCompatProvider::new(None, Some("http://localhost:11434/v1/".into())).is_ok());
        assert!(OpenAiCompatProvider::new(Some("sk-test".into()), None).is_ok());
    }

    #[tokio::test]
    async fn sends_auth_header_and_parses_tool_calls_and_usage() {
        let resp_json = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "Running tool",
                    "tool_calls": [{
                        "id": "call_123",
                        "type": "function",
                        "function": {
                            "name": "read_file",
                            "arguments": "{\"path\":\"Cargo.toml\"}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": {
                "prompt_tokens": 42,
                "completion_tokens": 17
            }
        });
        let (base_url, server) = spawn_mock_server(200, "OK", resp_json).await;

        let provider = OpenAiCompatProvider::new(Some("sk-secret".into()), Some(base_url)).unwrap();
        let req = CompletionRequest {
            model: "gpt-4o".into(),
            system_prompt: Some("You are helpful.".into()),
            messages: vec![ChatMessage::user("Read Cargo.toml")],
            tools: vec![ToolDefinition {
                name: "read_file".into(),
                description: "Read a file".into(),
                parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
            }],
            max_tokens: Some(512),
            temperature: Some(0.2),
        };

        let res = provider.complete(&req).await.unwrap();
        assert_eq!(res.content, "Running tool");
        assert_eq!(res.stop_reason.as_deref(), Some("tool_calls"));
        assert_eq!(
            res.usage,
            TokenUsage {
                input_tokens: 42,
                output_tokens: 17
            }
        );
        assert_eq!(res.tool_calls.len(), 1);
        assert_eq!(res.tool_calls[0].id, "call_123");
        assert_eq!(res.tool_calls[0].name, "read_file");
        assert_eq!(res.tool_calls[0].arguments, json!({"path": "Cargo.toml"}));

        let captured = server.await.unwrap();
        assert_eq!(captured.method, "POST");
        assert_eq!(captured.path, "/v1/chat/completions");
        assert_eq!(
            captured.headers.get("authorization").map(String::as_str),
            Some("Bearer sk-secret")
        );
        assert_eq!(captured.body["model"], "gpt-4o");
        assert_eq!(captured.body["max_tokens"], 512);
        assert_eq!(captured.body["messages"][0]["role"], "system");
        assert_eq!(captured.body["messages"][0]["content"], "You are helpful.");
        assert_eq!(captured.body["messages"][1]["role"], "user");
        assert_eq!(captured.body["tools"][0]["type"], "function");
        assert_eq!(captured.body["tools"][0]["function"]["name"], "read_file");
    }

    #[tokio::test]
    async fn allows_no_api_key_and_roundtrips_tool_results() {
        let resp_json = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "Done"
                },
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 100,
                "completion_tokens": 5
            }
        });
        let (base_url, server) = spawn_mock_server(200, "OK", resp_json).await;

        let provider = OpenAiCompatProvider::new(None, Some(format!("{base_url}/"))).unwrap();
        let req = CompletionRequest {
            model: "qwen2.5".into(),
            system_prompt: None,
            messages: vec![
                ChatMessage::user("Check status"),
                ChatMessage::assistant_tool_calls(
                    "",
                    vec![ToolCall {
                        id: "tc_1".into(),
                        name: "shell".into(),
                        arguments: json!({"cmd": "ls"}),
                    }],
                ),
                ChatMessage::tool_result("tc_1", "shell", "README.md\n", false),
            ],
            tools: vec![],
            max_tokens: None,
            temperature: None,
        };

        let res = provider.complete(&req).await.unwrap();
        assert_eq!(res.content, "Done");
        assert_eq!(res.stop_reason.as_deref(), Some("stop"));
        assert!(res.tool_calls.is_empty());

        let captured = server.await.unwrap();
        assert!(!captured.headers.contains_key("authorization"));
        assert!(captured.body.get("tools").is_none());
        assert_eq!(captured.body["messages"][1]["role"], "assistant");
        assert_eq!(captured.body["messages"][1]["tool_calls"][0]["id"], "tc_1");
        assert_eq!(
            captured.body["messages"][1]["tool_calls"][0]["function"]["name"],
            "shell"
        );
        assert_eq!(
            captured.body["messages"][1]["tool_calls"][0]["function"]["arguments"],
            "{\"cmd\":\"ls\"}"
        );
        assert_eq!(captured.body["messages"][2]["role"], "tool");
        assert_eq!(captured.body["messages"][2]["tool_call_id"], "tc_1");
        assert_eq!(captured.body["messages"][2]["content"], "README.md\n");
    }

    #[tokio::test]
    async fn returns_provider_error_on_http_failure() {
        let err_json = json!({"error": {"message": "unauthorized"}});
        let (base_url, server) = spawn_mock_server(401, "Unauthorized", err_json).await;

        let provider = OpenAiCompatProvider::new(Some("bad-key".into()), Some(base_url)).unwrap();
        let req = CompletionRequest {
            model: "gpt-4o".into(),
            system_prompt: None,
            messages: vec![ChatMessage::user("hi")],
            tools: vec![],
            max_tokens: None,
            temperature: None,
        };

        let err = provider.complete(&req).await.unwrap_err();
        assert!(matches!(err, AnthillError::Provider(_)));
        assert!(err.to_string().contains("401"));
        let _ = server.await.unwrap();
    }
}
