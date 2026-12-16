//! A re-driven workflow keeps the workspace's default model.
//!
//! A run parks at a `client_tool` step; the client's result re-drives it in a fresh context.
//! The next step, `agent_run`, runs an agent with no model of its own: it must get the
//! workspace's default model (here from the host's `ModelPolicy`), as the first segment
//! would have, and the run completes. Before, the re-drive's context carried no default model
//! and the step failed with "No model configured".

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use distri_types::configuration::{AgentConfig, WorkflowAgentDefinition};
use distri_types::stores::NewSecret;
use distri_types::{
    Message, MessageRole, ModelSettings, Part, PendingCall, TaskStatus, ToolCall, ToolResponse,
};
use distri_workflow::{InMemoryWorkflowStore, WorkflowStore};
use serde_json::json;

use crate::agent::workflow_ops::pause_task_key;
use crate::agent::{parse_agent_markdown_content, ExecutorContext};
use crate::durable::CompleteToolOutcome;
use crate::llm::{LLMExecutorTrait, LLMResponse, LlmExecutorFactory, StreamResult};
use crate::tests::helpers::test_store_config;
use crate::tools::Tool;
use crate::{AgentError, AgentOrchestrator, AgentOrchestratorBuilder};

/// A workspace id the re-drive can scope to (it parses it as a UUID).
const WS: &str = "6f1c1d1e-0000-4000-8000-0000000000aa";

// ── scripted model ──────────────────────────────────────────────────────────

#[derive(Default)]
struct Script {
    answers: Mutex<VecDeque<String>>,
    /// The model each executor was built for.
    models: Mutex<Vec<String>>,
}

struct Exec(Arc<Script>);
impl std::fmt::Debug for Exec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Exec")
    }
}

#[async_trait::async_trait]
impl LLMExecutorTrait for Exec {
    async fn execute(&self, _messages: &[Message]) -> Result<LLMResponse, AgentError> {
        let text = self
            .0
            .answers
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| "done".into());
        Ok(LLMResponse {
            finish_reason: async_openai::types::chat::FinishReason::ToolCalls,
            tool_calls: vec![ToolCall {
                tool_call_id: format!("call_{}", uuid::Uuid::new_v4().simple()),
                tool_name: "final".into(),
                input: json!({ "input": text }),
            }],
            content: String::new(),
            usage: None,
        })
    }
    async fn execute_stream(
        &self,
        messages: &[Message],
        _context: Arc<ExecutorContext>,
    ) -> Result<StreamResult, AgentError> {
        let r = self.execute(messages).await?;
        Ok(StreamResult {
            finish_reason: r.finish_reason,
            tool_calls: r.tool_calls,
            content: r.content,
        })
    }
}

struct Factory(Arc<Script>);
impl LlmExecutorFactory for Factory {
    fn create(
        &self,
        llm_def: &distri_types::LlmDefinition,
        _tools: &[Arc<dyn Tool>],
        _context: Arc<ExecutorContext>,
    ) -> Option<Box<dyn LLMExecutorTrait>> {
        if let Some(m) = llm_def.model_settings.as_ref() {
            self.0.models.lock().unwrap().push(m.model.clone());
        }
        Some(Box::new(Exec(self.0.clone())))
    }
}

/// The host's per-workspace default model: `gpt-4.1-mini` for [`WS`] only.
struct WorkspaceDefault;

#[async_trait::async_trait]
impl distri_types::ModelPolicy for WorkspaceDefault {
    async fn check_model(&self, _workspace_id: Option<&str>, _model: &str) -> Result<(), String> {
        Ok(())
    }
    async fn default_model(
        &self,
        workspace_id: &str,
        _secret_store: Option<&dyn distri_types::stores::SecretStore>,
    ) -> Option<ModelSettings> {
        (workspace_id == WS).then(|| ModelSettings {
            model: "gpt-4.1-mini".into(),
            inner: Default::default(),
        })
    }
}

// ── harness ─────────────────────────────────────────────────────────────────

struct Harness {
    orch: Arc<AgentOrchestrator>,
    store: Arc<InMemoryWorkflowStore>,
    script: Arc<Script>,
}

async fn harness() -> Harness {
    let store = Arc::new(InMemoryWorkflowStore::new());
    let script = Arc::new(Script::default());
    let orch = Arc::new(
        AgentOrchestratorBuilder::default()
            .with_store_config(test_store_config())
            .with_workflow_store(store.clone())
            .with_llm_executor_factory(Arc::new(Factory(script.clone())))
            .with_model_policy(Arc::new(WorkspaceDefault))
            .build()
            .await
            .unwrap(),
    );
    if let Some(secrets) = &orch.stores.secret_store {
        let _ = secrets
            .create(NewSecret {
                key: "OPENAI_API_KEY".into(),
                value: "test".into(),
            })
            .await;
    }
    Harness {
        orch,
        store,
        script,
    }
}

/// A standard agent with no `[model_settings]`: it runs on the workspace's default.
async fn register_writer(orch: &Arc<AgentOrchestrator>) {
    let md = "---\nname = \"writer\"\ndescription = \"writes the reply\"\nmax_iterations = 4\n\
              tool_format = \"provider\"\n---\nWrite the reply.\n";
    let def = parse_agent_markdown_content(md).await.unwrap();
    assert!(
        def.model_settings.is_none(),
        "the writer has no model of its own"
    );
    orch.stores
        .agent_store
        .register(AgentConfig::StandardAgent(def))
        .await
        .unwrap();
}

async fn register_desk(orch: &Arc<AgentOrchestrator>) {
    let def = WorkflowAgentDefinition {
        name: "desk".into(),
        description: "test".into(),
        version: "0.1.0".into(),
        definition: json!({
            "id": "desk",
            "steps": [
                {"id": "look", "label": "Look up",
                 "kind": {"type": "client_tool", "tool": "lookup_customer",
                          "input": {"email": "{input.email}"}}},
                {"id": "write", "label": "Write", "depends_on": ["look"],
                 "kind": {"type": "agent_run", "agent_id": "writer",
                          "prompt": "Reply to {steps.look.name}"}}
            ]
        }),
        input_schema: None,
        triggers: vec![],
        channels: None,
        connections: vec![],
        tools: None,
        memory: None,
        task: None,
    };
    orch.stores
        .agent_store
        .register(AgentConfig::WorkflowAgent(def))
        .await
        .unwrap();
}

async fn status(orch: &Arc<AgentOrchestrator>, task_id: &str) -> TaskStatus {
    orch.stores
        .task_store
        .get_task(task_id)
        .await
        .unwrap()
        .expect("run task")
        .status
}

/// Wait (up to 10 s) until the run has ended.
async fn wait_ended(orch: &Arc<AgentOrchestrator>, task_id: &str) -> TaskStatus {
    for _ in 0..200 {
        let s = status(orch, task_id).await;
        if matches!(s, TaskStatus::Completed | TaskStatus::Failed) {
            return s;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    status(orch, task_id).await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_re_driven_workflow_keeps_the_workspaces_default_model() {
    let h = harness().await;
    register_writer(&h.orch).await;
    register_desk(&h.orch).await;
    h.script
        .answers
        .lock()
        .unwrap()
        .push_back("Dear Ada".into());

    // The run starts as a triggered run does, with no model in its context, and parks.
    let mut ctx = ExecutorContext::default();
    ctx.orchestrator = Some(h.orch.clone());
    ctx.stores = Some(h.orch.stores.clone());
    ctx.agent_id = "desk".into();
    ctx.workspace_id = Some(WS.into());
    ctx.user_id = "u-owner".into();
    ctx.task_id = uuid::Uuid::new_v4().to_string();
    ctx.thread_id = uuid::Uuid::new_v4().to_string();
    ctx.run_id = uuid::Uuid::new_v4().to_string();
    let task = ctx.task_id.clone();
    let msg = Message {
        role: MessageRole::User,
        parts: vec![Part::Text(json!({"email": "ada@example.com"}).to_string())],
        ..Default::default()
    };
    h.orch
        .execute("desk", msg, Arc::new(ctx), None)
        .await
        .expect("workflow runs");
    let calls: Vec<PendingCall> = h
        .orch
        .workflow_pending_calls
        .list_pending(&pause_task_key(&task))
        .await
        .unwrap();
    assert_eq!(calls.len(), 1, "parked at the client tool: {calls:?}");
    let call = calls.into_iter().next().unwrap();

    // The client's result re-drives the run; the agent step runs on the workspace's default.
    let done = h
        .orch
        .clone()
        .complete_tool_call(
            &call.id,
            ToolResponse::direct(
                call.id.clone(),
                call.tool_name.clone().unwrap_or_default(),
                json!({"name": "Ada"}),
            ),
        )
        .await
        .unwrap();
    assert_eq!(done, CompleteToolOutcome::Completed);
    let ended = wait_ended(&h.orch, &task).await;
    let write = h.store.get_step(&task, "write").await.unwrap();
    assert_eq!(
        ended,
        TaskStatus::Completed,
        "the run completes after the re-drive; the agent step: {write:?}"
    );
    let write = write.expect("the agent step ran");
    assert_eq!(write.status, TaskStatus::Completed, "{write:?}");
    assert_eq!(
        h.script.models.lock().unwrap().as_slice(),
        ["gpt-4.1-mini".to_string()],
        "the writer ran once, on the workspace's default model"
    );
}
