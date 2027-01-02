use std::sync::Arc;

use anthill_core::{AnthillError, MessageKind, NewMessage, Result};
use anthill_sandbox::{Sandbox, SandboxHandle};
use anthill_trail::TrailStore;
use async_trait::async_trait;
use serde_json::json;

use crate::tools::{builtin_tool_definitions, execute_tool_call};
use crate::{
    AgentRunner, ChatMessage, CompletionRequest, LlmProvider, RunTaskOutcome, RunTaskRequest,
    TokenUsage,
};

/// Native tool-calling agent loop backed by an [`LlmProvider`] and sandbox tools.
pub struct NativeRunner {
    provider: Arc<dyn LlmProvider>,
}

impl NativeRunner {
    pub fn new(provider: Arc<dyn LlmProvider>) -> Self {
        Self { provider }
    }

    pub fn provider_name(&self) -> &'static str {
        self.provider.name()
    }
}

#[async_trait]
impl AgentRunner for NativeRunner {
    async fn run_task(
        &self,
        req: &RunTaskRequest,
        sandbox: &dyn Sandbox,
        handle: &SandboxHandle,
        trail: &TrailStore,
    ) -> Result<RunTaskOutcome> {
        if req.max_turns == 0 {
            return Err(AnthillError::Runner("max_turns must be at least 1".into()));
        }

        let effective_read_only = req.read_only || handle.read_only;

        trail.append(NewMessage {
            from: req.actor.clone(),
            to: "queen".into(),
            task_id: Some(req.task_id.clone()),
            reply_to: None,
            kind: MessageKind::TaskClaim,
            payload: json!({
                "runner": "native",
                "provider": self.provider.name(),
                "model": req.model,
                "read_only": effective_read_only,
            }),
        })?;

        let tools = builtin_tool_definitions(effective_read_only);
        let mut messages = vec![ChatMessage::user(req.prompt.clone())];
        let mut total_usage = TokenUsage::default();
        let mut handoff_target: Option<String> = None;

        for turn in 1..=req.max_turns {
            let completion_req = CompletionRequest {
                model: req.model.clone(),
                system_prompt: req.system_prompt.clone(),
                messages: messages.clone(),
                tools: tools.clone(),
                max_tokens: None,
                temperature: None,
            };

            let resp = match self.provider.complete(&completion_req).await {
                Ok(r) => r,
                Err(err) => {
                    let _ = trail.append(NewMessage {
                        from: req.actor.clone(),
                        to: "queen".into(),
                        task_id: Some(req.task_id.clone()),
                        reply_to: None,
                        kind: MessageKind::TaskFail,
                        payload: json!({
                            "reason": "provider_error",
                            "error": err.to_string(),
                            "turn": turn,
                        }),
                    });
                    return Err(err);
                }
            };

            total_usage.accumulate(resp.usage);

            if resp.tool_calls.is_empty() {
                trail.append(NewMessage {
                    from: req.actor.clone(),
                    to: "queen".into(),
                    task_id: Some(req.task_id.clone()),
                    reply_to: None,
                    kind: MessageKind::TaskComplete,
                    payload: json!({
                        "turns_used": turn,
                        "input_tokens": total_usage.input_tokens,
                        "output_tokens": total_usage.output_tokens,
                        "summary": resp.content,
                        "handoff_target": handoff_target,
                    }),
                })?;

                return Ok(RunTaskOutcome {
                    final_response: resp.content,
                    turns_used: turn,
                    total_usage,
                    handoff_target,
                });
            }

            let tool_calls = resp.tool_calls.clone();
            messages.push(ChatMessage::assistant_tool_calls(
                resp.content,
                tool_calls.clone(),
            ));

            let mut executed_tools = Vec::with_capacity(tool_calls.len());
            for call in &tool_calls {
                let exec = execute_tool_call(
                    call,
                    &req.actor,
                    &req.task_id,
                    effective_read_only,
                    sandbox,
                    handle,
                    trail,
                )
                .await;

                if let Some(target) = exec.handoff_target {
                    handoff_target = Some(target);
                }
                executed_tools.push(call.name.clone());
                messages.push(ChatMessage::tool_result(
                    exec.result.tool_call_id,
                    exec.result.name,
                    exec.result.content,
                    exec.result.is_error,
                ));
            }

            trail.append(NewMessage {
                from: req.actor.clone(),
                to: "queen".into(),
                task_id: Some(req.task_id.clone()),
                reply_to: None,
                kind: MessageKind::TaskProgress,
                payload: json!({
                    "turn": turn,
                    "tools": executed_tools,
                }),
            })?;
        }

        trail.append(NewMessage {
            from: req.actor.clone(),
            to: "queen".into(),
            task_id: Some(req.task_id.clone()),
            reply_to: None,
            kind: MessageKind::TaskFail,
            payload: json!({
                "reason": "max_turns_exceeded",
                "max_turns": req.max_turns,
                "input_tokens": total_usage.input_tokens,
                "output_tokens": total_usage.output_tokens,
            }),
        })?;

        Err(AnthillError::Runner(format!(
            "task '{}' exceeded max_turns ({})",
            req.task_id, req.max_turns
        )))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, VecDeque};
    use std::fs;
    use std::path::Path;
    use std::process::Command as StdCommand;
    use std::sync::Mutex;

    use anthill_core::{Cursor, NetworkMode};
    use anthill_sandbox::{SandboxSpec, WorktreeSandbox};

    use super::*;
    use crate::{CompletionResponse, Role, ToolCall};

    struct ScriptedProvider {
        responses: Mutex<VecDeque<Result<CompletionResponse>>>,
        seen_requests: Mutex<Vec<CompletionRequest>>,
    }

    impl ScriptedProvider {
        fn new(responses: Vec<Result<CompletionResponse>>) -> Self {
            Self {
                responses: Mutex::new(VecDeque::from(responses)),
                seen_requests: Mutex::new(Vec::new()),
            }
        }

        fn requests(&self) -> Vec<CompletionRequest> {
            self.seen_requests.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl LlmProvider for ScriptedProvider {
        async fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse> {
            self.seen_requests.lock().unwrap().push(req.clone());
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(AnthillError::Provider("no more scripted responses".into())))
        }

        fn name(&self) -> &'static str {
            "mock-provider"
        }
    }

    fn init_temp_repo(dir: &Path) {
        let run = |args: &[&str]| {
            let out = StdCommand::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&["init", "-b", "main"]);
        run(&["config", "user.name", "test"]);
        run(&["config", "user.email", "test@example.com"]);
        fs::write(dir.join("README.md"), "hello anthill\n").unwrap();
        run(&["add", "README.md"]);
        run(&["commit", "-m", "chore: initial commit"]);
    }

    fn test_spec(repo: &Path, trail: &Path, chamber: &str, read_only: bool) -> SandboxSpec {
        SandboxSpec {
            run_id: "native-test".into(),
            chamber: chamber.into(),
            repo_root: repo.to_path_buf(),
            base_ref: "HEAD".into(),
            trail_dir: trail.to_path_buf(),
            read_only,
            network: NetworkMode::Allowlist,
            network_allowlist: Vec::new(),
            docker_image: None,
            memory_bytes: None,
            nano_cpus: None,
            pids_limit: None,
            keep_branch: false,
            env: BTreeMap::new(),
        }
    }

    #[tokio::test]
    async fn multi_turn_edit_shell_exec_handoff_and_trail_audit() {
        let repo = tempfile::tempdir().unwrap();
        let trail_dir = tempfile::tempdir().unwrap();
        init_temp_repo(repo.path());

        let sandbox = WorktreeSandbox::new();
        let handle = sandbox
            .prepare(&test_spec(repo.path(), trail_dir.path(), "builder", false))
            .await
            .unwrap();
        let trail = TrailStore::open_or_init(&handle.trail_dir).unwrap();

        let provider = Arc::new(ScriptedProvider::new(vec![
            Ok(CompletionResponse {
                content: "Writing greeting file".into(),
                tool_calls: vec![ToolCall {
                    id: "call_1".into(),
                    name: "write_file".into(),
                    arguments: json!({
                        "path": "src/greeting.txt",
                        "content": "hello from native runner\n"
                    }),
                }],
                usage: TokenUsage {
                    input_tokens: 100,
                    output_tokens: 25,
                },
                stop_reason: Some("tool_use".into()),
            }),
            Ok(CompletionResponse {
                content: "Verifying via shell and handing off".into(),
                tool_calls: vec![
                    ToolCall {
                        id: "call_2".into(),
                        name: "shell_exec".into(),
                        arguments: json!({ "command": "cat src/greeting.txt" }),
                    },
                    ToolCall {
                        id: "call_3".into(),
                        name: "read_file".into(),
                        arguments: json!({ "path": "src/greeting.txt" }),
                    },
                    ToolCall {
                        id: "call_4".into(),
                        name: "task_handoff".into(),
                        arguments: json!({
                            "to_chamber": "critic",
                            "summary": "Implemented greeting file and verified output"
                        }),
                    },
                ],
                usage: TokenUsage {
                    input_tokens: 150,
                    output_tokens: 40,
                },
                stop_reason: Some("tool_use".into()),
            }),
            Ok(CompletionResponse {
                content: "Completed greeting task.".into(),
                tool_calls: vec![],
                usage: TokenUsage {
                    input_tokens: 200,
                    output_tokens: 15,
                },
                stop_reason: Some("end_turn".into()),
            }),
        ]));

        let runner = NativeRunner::new(provider.clone());
        assert_eq!(runner.provider_name(), "mock-provider");

        let req = RunTaskRequest {
            actor: "chamber:builder".into(),
            task_id: "T-101".into(),
            prompt: "Create src/greeting.txt and hand off to critic.".into(),
            system_prompt: Some("You are builder.".into()),
            model: "mock-model".into(),
            max_turns: 5,
            read_only: false,
        };

        let outcome = runner
            .run_task(&req, &sandbox, &handle, &trail)
            .await
            .unwrap();

        assert_eq!(outcome.final_response, "Completed greeting task.");
        assert_eq!(outcome.turns_used, 3);
        assert_eq!(
            outcome.total_usage,
            TokenUsage {
                input_tokens: 450,
                output_tokens: 80,
            }
        );
        assert_eq!(outcome.handoff_target.as_deref(), Some("chamber:critic"));

        // Verify shell_exec & read_file saw the written file.
        let reqs = provider.requests();
        assert_eq!(reqs.len(), 3);
        let turn3_msgs = &reqs[2].messages;
        let shell_res = turn3_msgs
            .iter()
            .filter_map(|m| m.tool_result.as_ref())
            .find(|r| r.tool_call_id == "call_2")
            .unwrap();
        assert!(!shell_res.is_error);
        assert!(shell_res.content.contains("exit_code: 0"));
        assert!(shell_res.content.contains("hello from native runner"));

        // Verify git diff in sandbox includes the newly written file.
        let diff = sandbox.diff(&handle).await.unwrap();
        assert!(diff.contains("src/greeting.txt"), "diff:\n{diff}");
        assert!(diff.contains("hello from native runner"), "diff:\n{diff}");

        // Verify trail audit events and log integrity.
        let (msgs, _) = trail.read_since(Cursor::default(), None).unwrap();
        let kinds: Vec<_> = msgs.iter().map(|m| m.kind.clone()).collect();
        assert_eq!(
            kinds,
            vec![
                MessageKind::TaskClaim,
                MessageKind::TaskProgress,
                MessageKind::TaskHandoff,
                MessageKind::TaskProgress,
                MessageKind::TaskComplete,
            ]
        );
        assert_eq!(msgs[2].to, "chamber:critic");
        assert_eq!(msgs[4].payload["handoff_target"], "chamber:critic");
        trail.verify().unwrap();

        sandbox.teardown(&handle).await.unwrap();
    }

    #[tokio::test]
    async fn read_only_enforcement_hides_and_blocks_mutating_tools() {
        let repo = tempfile::tempdir().unwrap();
        let trail_dir = tempfile::tempdir().unwrap();
        init_temp_repo(repo.path());

        let sandbox = WorktreeSandbox::new();
        let handle = sandbox
            .prepare(&test_spec(repo.path(), trail_dir.path(), "scout", true))
            .await
            .unwrap();
        let trail = TrailStore::open_or_init(&handle.trail_dir).unwrap();

        let provider = Arc::new(ScriptedProvider::new(vec![
            Ok(CompletionResponse {
                content: "Attempting mutation anyway".into(),
                tool_calls: vec![
                    ToolCall {
                        id: "bad_write".into(),
                        name: "write_file".into(),
                        arguments: json!({
                            "path": "hacked.txt",
                            "content": "should not exist"
                        }),
                    },
                    ToolCall {
                        id: "bad_shell".into(),
                        name: "shell_exec".into(),
                        arguments: json!({ "command": "touch hacked2.txt" }),
                    },
                    ToolCall {
                        id: "good_read".into(),
                        name: "read_file".into(),
                        arguments: json!({ "path": "README.md" }),
                    },
                ],
                usage: TokenUsage {
                    input_tokens: 50,
                    output_tokens: 20,
                },
                stop_reason: Some("tool_use".into()),
            }),
            Ok(CompletionResponse {
                content: "Read README cleanly.".into(),
                tool_calls: vec![],
                usage: TokenUsage {
                    input_tokens: 60,
                    output_tokens: 10,
                },
                stop_reason: Some("end_turn".into()),
            }),
        ]));

        let runner = NativeRunner::new(provider.clone());
        let req = RunTaskRequest {
            actor: "chamber:scout".into(),
            task_id: "T-RO".into(),
            prompt: "Inspect repo.".into(),
            system_prompt: None,
            model: "mock-model".into(),
            max_turns: 3,
            read_only: true,
        };

        let outcome = runner
            .run_task(&req, &sandbox, &handle, &trail)
            .await
            .unwrap();
        assert_eq!(outcome.final_response, "Read README cleanly.");

        // Mutating tools were not advertised.
        let reqs = provider.requests();
        let advertised: Vec<_> = reqs[0].tools.iter().map(|t| t.name.as_str()).collect();
        assert!(!advertised.contains(&"write_file"));
        assert!(!advertised.contains(&"shell_exec"));

        // Mutating tool calls returned tool errors without modifying worktree.
        let turn2_tool_msgs: Vec<_> = reqs[1]
            .messages
            .iter()
            .filter(|m| m.role == Role::Tool)
            .filter_map(|m| m.tool_result.as_ref())
            .collect();
        assert_eq!(turn2_tool_msgs.len(), 3);
        assert!(turn2_tool_msgs[0].is_error);
        assert!(turn2_tool_msgs[0].content.contains("read-only"));
        assert!(turn2_tool_msgs[1].is_error);
        assert!(turn2_tool_msgs[1].content.contains("read-only"));
        assert!(!turn2_tool_msgs[2].is_error);
        assert!(turn2_tool_msgs[2].content.contains("hello anthill"));

        assert!(!handle.worktree_path.join("hacked.txt").exists());
        assert!(!handle.worktree_path.join("hacked2.txt").exists());
        assert!(sandbox.diff(&handle).await.unwrap().is_empty());

        sandbox.teardown(&handle).await.unwrap();
    }

    #[tokio::test]
    async fn max_turns_exhaustion_records_task_fail() {
        let repo = tempfile::tempdir().unwrap();
        let trail_dir = tempfile::tempdir().unwrap();
        init_temp_repo(repo.path());

        let sandbox = WorktreeSandbox::new();
        let handle = sandbox
            .prepare(&test_spec(repo.path(), trail_dir.path(), "looper", false))
            .await
            .unwrap();
        let trail = TrailStore::open_or_init(&handle.trail_dir).unwrap();

        let endless_call = CompletionResponse {
            content: "Listing files again".into(),
            tool_calls: vec![ToolCall {
                id: "list_1".into(),
                name: "list_files".into(),
                arguments: json!({}),
            }],
            usage: TokenUsage {
                input_tokens: 10,
                output_tokens: 5,
            },
            stop_reason: Some("tool_use".into()),
        };

        let provider = Arc::new(ScriptedProvider::new(vec![
            Ok(endless_call.clone()),
            Ok(endless_call),
        ]));
        let runner = NativeRunner::new(provider);

        let req = RunTaskRequest {
            actor: "chamber:looper".into(),
            task_id: "T-LOOP".into(),
            prompt: "Keep looping.".into(),
            system_prompt: None,
            model: "mock-model".into(),
            max_turns: 2,
            read_only: false,
        };

        let err = runner
            .run_task(&req, &sandbox, &handle, &trail)
            .await
            .unwrap_err();
        assert!(matches!(err, AnthillError::Runner(_)));
        assert!(err.to_string().contains("max_turns"));

        let (msgs, _) = trail.read_since(Cursor::default(), None).unwrap();
        let kinds: Vec<_> = msgs.iter().map(|m| m.kind.clone()).collect();
        assert_eq!(
            kinds,
            vec![
                MessageKind::TaskClaim,
                MessageKind::TaskProgress,
                MessageKind::TaskProgress,
                MessageKind::TaskFail,
            ]
        );
        assert_eq!(msgs[3].payload["reason"], "max_turns_exceeded");
        trail.verify().unwrap();

        sandbox.teardown(&handle).await.unwrap();
    }
}
