use anthill_core::{AnthillError, Result};
use async_trait::async_trait;
use reqwest::Client;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{CompletionRequest, CompletionResponse, LlmProvider, Role, TokenUsage, ToolCall};

const DEFAULT_BASE_URL: &str = "https://generativelanguage.googleapis.com";

#[derive(Debug, Clone)]
pub struct GeminiProvider {
    client: Client,
    api_key: String,
    base_url: String,
}

impl GeminiProvider {
    pub fn new(api_key: String, base_url: Option<String>) -> Result<Self> {
        let api_key = api_key.trim().to_string();
        if api_key.is_empty() {
            return Err(AnthillError::Provider(
                "GEMINI_API_KEY / GOOGLE_API_KEY cannot be empty".into(),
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

        let mut contents: Vec<Value> = Vec::new();
        let mut pending_tool_parts: Vec<Value> = Vec::new();

        let flush_tool_parts = |contents: &mut Vec<Value>, pending: &mut Vec<Value>| {
            if !pending.is_empty() {
                let parts = std::mem::take(pending);
                contents.push(json!({
                    "role": "user",
                    "parts": parts,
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
                    pending_tool_parts.push(json!({
                        "functionResponse": {
                            "name": tr.name,
                            "response": {
                                "result": tr.content,
                                "is_error": tr.is_error,
                            },
                        },
                    }));
                }
                Role::User => {
                    flush_tool_parts(&mut contents, &mut pending_tool_parts);
                    contents.push(json!({
                        "role": "user",
                        "parts": [{"text": msg.content}],
                    }));
                }
                Role::Assistant => {
                    flush_tool_parts(&mut contents, &mut pending_tool_parts);
                    let mut parts = Vec::new();
                    if !msg.content.is_empty() {
                        parts.push(json!({"text": msg.content}));
                    }
                    for tc in &msg.tool_calls {
                        parts.push(json!({
                            "functionCall": {
                                "name": tc.name,
                                "args": tc.arguments,
                            },
                        }));
                    }
                    if parts.is_empty() {
                        parts.push(json!({"text": ""}));
                    }
                    contents.push(json!({
                        "role": "model",
                        "parts": parts,
                    }));
                }
            }
        }
        flush_tool_parts(&mut contents, &mut pending_tool_parts);

        let mut body = json!({
            "contents": contents,
        });

        if !system_parts.is_empty() {
            body["systemInstruction"] = json!({
                "parts": [{"text": system_parts.join("\n\n")}],
            });
        }

        if !req.tools.is_empty() {
            let declarations: Vec<Value> = req
                .tools
                .iter()
                .map(|t| {
                    json!({
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.parameters,
                    })
                })
                .collect();
            body["tools"] = json!([{
                "functionDeclarations": declarations,
            }]);
        }

        if req.max_tokens.is_some() || req.temperature.is_some() {
            let mut gen_cfg = serde_json::Map::new();
            if let Some(max_tokens) = req.max_tokens {
                gen_cfg.insert("maxOutputTokens".into(), json!(max_tokens));
            }
            if let Some(temperature) = req.temperature {
                gen_cfg.insert("temperature".into(), json!(temperature));
            }
            body["generationConfig"] = Value::Object(gen_cfg);
        }

        Ok(body)
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiResponse {
    candidates: Vec<GeminiCandidate>,
    #[serde(default)]
    usage_metadata: Option<GeminiUsageMetadata>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiCandidate {
    content: GeminiContent,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GeminiContent {
    parts: Vec<GeminiPart>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiPart {
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    function_call: Option<GeminiFunctionCall>,
}

#[derive(Debug, Deserialize)]
struct GeminiFunctionCall {
    #[serde(default)]
    id: Option<String>,
    name: String,
    #[serde(default)]
    args: Value,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiUsageMetadata {
    #[serde(default)]
    prompt_token_count: u64,
    #[serde(default)]
    candidates_token_count: u64,
}

#[async_trait]
impl LlmProvider for GeminiProvider {
    async fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse> {
        let model = req.model.trim().trim_start_matches("models/");
        if model.is_empty() {
            return Err(AnthillError::Provider("model cannot be empty".into()));
        }

        let url = format!("{}/v1beta/models/{model}:generateContent", self.base_url);
        let payload = self.build_payload(req)?;

        let response = self
            .client
            .post(&url)
            .header("x-goog-api-key", &self.api_key)
            .header("content-type", "application/json")
            .json(&payload)
            .send()
            .await
            .map_err(|e| AnthillError::Provider(format!("gemini request failed: {e}")))?;

        let status = response.status();
        let body_text = response.text().await.map_err(|e| {
            AnthillError::Provider(format!("gemini failed reading response body: {e}"))
        })?;

        if !status.is_success() {
            return Err(AnthillError::Provider(format!(
                "gemini HTTP {status}: {body_text}"
            )));
        }

        let parsed: GeminiResponse = serde_json::from_str(&body_text)
            .map_err(|e| AnthillError::Provider(format!("gemini malformed response JSON: {e}")))?;

        let candidate = parsed.candidates.into_iter().next().ok_or_else(|| {
            AnthillError::Provider("gemini response contained no candidates".into())
        })?;

        let mut content = String::new();
        let mut tool_calls = Vec::new();

        for part in candidate.content.parts {
            if let Some(text) = part.text {
                if !content.is_empty() && !text.is_empty() {
                    content.push('\n');
                }
                content.push_str(&text);
            }
            if let Some(fc) = part.function_call {
                let id = fc
                    .id
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| Uuid::new_v4().to_string());
                let arguments = if fc.args.is_null() {
                    json!({})
                } else {
                    fc.args
                };
                tool_calls.push(ToolCall {
                    id,
                    name: fc.name,
                    arguments,
                });
            }
        }

        let usage = parsed
            .usage_metadata
            .map(|u| TokenUsage {
                input_tokens: u.prompt_token_count,
                output_tokens: u.candidates_token_count,
            })
            .unwrap_or_default();

        Ok(CompletionResponse {
            content,
            tool_calls,
            usage,
            stop_reason: candidate.finish_reason,
        })
    }

    fn name(&self) -> &'static str {
        "gemini"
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
        assert!(GeminiProvider::new("".into(), None).is_err());
        assert!(GeminiProvider::new("   ".into(), None).is_err());
        assert!(GeminiProvider::new("AIza-test".into(), None).is_ok());
    }

    #[tokio::test]
    async fn uses_header_auth_never_url_query_and_parses_function_call() {
        let resp_json = json!({
            "candidates": [{
                "content": {
                    "role": "model",
                    "parts": [
                        {"text": "Checking files."},
                        {"functionCall": {"name": "list_dir", "args": {"path": "crates"}}}
                    ]
                },
                "finishReason": "STOP"
            }],
            "usageMetadata": {
                "promptTokenCount": 88,
                "candidatesTokenCount": 21
            }
        });
        let (base_url, server) = spawn_mock_server(200, "OK", resp_json).await;

        let provider = GeminiProvider::new("AIza-secret".into(), Some(base_url)).unwrap();
        let req = CompletionRequest {
            model: "gemini-2.5-pro".into(),
            system_prompt: Some("Be concise.".into()),
            messages: vec![ChatMessage::user("List crates")],
            tools: vec![ToolDefinition {
                name: "list_dir".into(),
                description: "List directory entries".into(),
                parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
            }],
            max_tokens: Some(2048),
            temperature: Some(0.3),
        };

        let res = provider.complete(&req).await.unwrap();
        assert_eq!(res.content, "Checking files.");
        assert_eq!(res.stop_reason.as_deref(), Some("STOP"));
        assert_eq!(
            res.usage,
            TokenUsage {
                input_tokens: 88,
                output_tokens: 21
            }
        );
        assert_eq!(res.tool_calls.len(), 1);
        assert!(!res.tool_calls[0].id.is_empty());
        assert!(Uuid::parse_str(&res.tool_calls[0].id).is_ok());
        assert_eq!(res.tool_calls[0].name, "list_dir");
        assert_eq!(res.tool_calls[0].arguments, json!({"path": "crates"}));

        let captured = server.await.unwrap();
        assert_eq!(captured.method, "POST");
        assert_eq!(
            captured.path,
            "/v1beta/models/gemini-2.5-pro:generateContent"
        );
        assert!(!captured.path.contains("key="));
        assert!(!captured.path.contains("AIza-secret"));
        assert_eq!(
            captured.headers.get("x-goog-api-key").map(String::as_str),
            Some("AIza-secret")
        );
        assert_eq!(
            captured.body["systemInstruction"]["parts"][0]["text"],
            "Be concise."
        );
        assert_eq!(captured.body["contents"][0]["role"], "user");
        assert_eq!(
            captured.body["tools"][0]["functionDeclarations"][0]["name"],
            "list_dir"
        );
        assert_eq!(captured.body["generationConfig"]["maxOutputTokens"], 2048);
    }

    #[tokio::test]
    async fn coalesces_tool_results_into_single_user_content() {
        let resp_json = json!({
            "candidates": [{
                "content": {
                    "role": "model",
                    "parts": [{"text": "Completed."}]
                },
                "finishReason": "STOP"
            }],
            "usageMetadata": {
                "promptTokenCount": 140,
                "candidatesTokenCount": 9
            }
        });
        let (base_url, server) = spawn_mock_server(200, "OK", resp_json).await;

        let provider = GeminiProvider::new("AIza-secret".into(), Some(base_url)).unwrap();
        let req = CompletionRequest {
            model: "gemini-2.5-flash".into(),
            system_prompt: None,
            messages: vec![
                ChatMessage::user("Run both tools"),
                ChatMessage::assistant_tool_calls(
                    "Running",
                    vec![
                        ToolCall {
                            id: "call_a".into(),
                            name: "tool_a".into(),
                            arguments: json!({"x": 1}),
                        },
                        ToolCall {
                            id: "call_b".into(),
                            name: "tool_b".into(),
                            arguments: json!({"y": 2}),
                        },
                    ],
                ),
                ChatMessage::tool_result("call_a", "tool_a", "res_a", false),
                ChatMessage::tool_result("call_b", "tool_b", "err_b", true),
            ],
            tools: vec![],
            max_tokens: None,
            temperature: None,
        };

        let res = provider.complete(&req).await.unwrap();
        assert_eq!(res.content, "Completed.");

        let captured = server.await.unwrap();
        let contents = captured.body["contents"].as_array().unwrap();
        assert_eq!(contents.len(), 3);
        assert_eq!(contents[1]["role"], "model");
        let model_parts = contents[1]["parts"].as_array().unwrap();
        assert_eq!(model_parts.len(), 3);
        assert_eq!(model_parts[0]["text"], "Running");
        assert_eq!(model_parts[1]["functionCall"]["name"], "tool_a");
        assert_eq!(model_parts[2]["functionCall"]["name"], "tool_b");

        assert_eq!(contents[2]["role"], "user");
        let resp_parts = contents[2]["parts"].as_array().unwrap();
        assert_eq!(resp_parts.len(), 2);
        assert_eq!(resp_parts[0]["functionResponse"]["name"], "tool_a");
        assert_eq!(
            resp_parts[0]["functionResponse"]["response"]["result"],
            "res_a"
        );
        assert_eq!(
            resp_parts[0]["functionResponse"]["response"]["is_error"],
            false
        );
        assert_eq!(resp_parts[1]["functionResponse"]["name"], "tool_b");
        assert_eq!(
            resp_parts[1]["functionResponse"]["response"]["result"],
            "err_b"
        );
        assert_eq!(
            resp_parts[1]["functionResponse"]["response"]["is_error"],
            true
        );
    }

    #[tokio::test]
    async fn returns_provider_error_on_http_failure() {
        let err_json = json!({"error": {"code": 403, "message": "forbidden"}});
        let (base_url, server) = spawn_mock_server(403, "Forbidden", err_json).await;

        let provider = GeminiProvider::new("AIza-bad".into(), Some(base_url)).unwrap();
        let req = CompletionRequest {
            model: "gemini-2.5-pro".into(),
            system_prompt: None,
            messages: vec![ChatMessage::user("hi")],
            tools: vec![],
            max_tokens: None,
            temperature: None,
        };

        let err = provider.complete(&req).await.unwrap_err();
        assert!(matches!(err, AnthillError::Provider(_)));
        assert!(err.to_string().contains("403"));
        let _ = server.await.unwrap();
    }
}
