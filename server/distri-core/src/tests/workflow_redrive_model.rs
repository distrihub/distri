//! A re-driven workflow keeps the workspace's default model.
//!
//! A run parks at a `client_tool` step; the client's result re-drives it in a fresh context.
//! The next step, `agent_run`, runs an agent with no model of its own: it must get the
//! workspace's default model (here from the host's `ModelPolicy`), as the first segment
//! would have, and the run completes. Before, the re-drive's context carried no default model
//! and the step failed with "No model configured". Also: the re-drive's context itself carries
//! the default (read once for the run, not per step); an agent with its own model keeps it;
//! a run in another workspace never gets this one's default.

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
    /// The model of each model call (not each executor built: a run also builds a summary
    /// executor for compaction, which makes no call).
    models: Mutex<Vec<String>>,
}

/// An executor and the model it was built for, noted when it is called.
struct Exec(Arc<Script>, Option<String>);
impl std::fmt::Debug for Exec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Exec")
    }
}

#[async_trait::async_trait]
impl LLMExecutorTrait for Exec {
    async fn execute(&self, _messages: &[Message]) -> Result<LLMResponse, AgentError> {
        if let Some(m) = &self.1 {
            self.0.models.lock().unwrap().push(m.clone());
        }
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
        let model = llm_def.model_settings.as_ref().map(|m| m.model.clone());
        Some(Box::new(Exec(self.0.clone(), model)))
    }
}

/// The host's per-workspace default model: `gpt-4.1-mini` for [`WS`] only; every workspace it
/// is asked for is noted.
#[derive(Default)]
struct WorkspaceDefault {
    asked: Mutex<Vec<String>>,
}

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
        self.asked.lock().unwrap().push(workspace_id.to_string());
        (workspace_id == WS).then(|| ModelSettings {
            model: "gpt-4.1-mini".into(),
            inner: Default::default(),
        })
    }
}

// ── harness ─────────────────────────────────────────────────────────────────

/// Another workspace: the host keeps no default for it.
const OTHER_WS: &str = "6f1c1d1e-0000-4000-8000-0000000000bb";

struct Harness {
    orch: Arc<AgentOrchestrator>,
    store: Arc<InMemoryWorkflowStore>,
    script: Arc<Script>,
    policy: Arc<WorkspaceDefault>,
}

async fn harness() -> Harness {
    let store = Arc::new(InMemoryWorkflowStore::new());
    let script = Arc::new(Script::default());
    let policy = Arc::new(WorkspaceDefault::default());
    let orch = Arc::new(
        AgentOrchestratorBuilder::default()
            .with_store_config(test_store_config())
            .with_workflow_store(store.clone())
            .with_llm_executor_factory(Arc::new(Factory(script.clone())))
            .with_model_policy(policy.clone())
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
        policy,
    }
}

/// A standard agent `name`; `model`: its own `[model_settings]`, else none (it runs on the
/// workspace's default).
async fn register_agent(orch: &Arc<AgentOrchestrator>, name: &str, model: Option<&str>) {
    let own = model
        .map(|m| format!("[model_settings]\nmodel = \"{m}\"\n"))
        .unwrap_or_default();
    let md = format!(
        "---\nname = \"{name}\"\ndescription = \"writes the reply\"\nmax_iterations = 4\n\
         tool_format = \"provider\"\n{own}---\nWrite the reply.\n"
    );
    let def = parse_agent_markdown_content(&md).await.unwrap();
    assert_eq!(def.model_settings.is_some(), model.is_some());
    orch.stores
        .agent_store
        .register(AgentConfig::StandardAgent(def))
        .await
        .unwrap();
}

/// `desk`: a client tool step, then one `agent_run` step per agent in `agents`, in order.
async fn register_desk(orch: &Arc<AgentOrchestrator>, agents: &[&str]) {
    let mut steps = vec![json!({"id": "look", "label": "Look up",
         "kind": {"type": "client_tool", "tool": "lookup_customer",
                  "input": {"email": "{input.email}"}}})];
    let mut after = "look".to_string();
    for (i, agent) in agents.iter().enumerate() {
        let id = format!("write{i}");
        steps.push(json!({"id": id, "label": "Write", "depends_on": [after],
             "kind": {"type": "agent_run", "agent_id": agent,
                      "prompt": "Reply to {steps.look.name}"}}));
        after = id;
    }
    let def = WorkflowAgentDefinition {
        name: "desk".into(),
        description: "test".into(),
        version: "0.1.0".into(),
        definition: json!({"id": "desk", "steps": steps}),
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

/// Start `desk` in `workspace` as a triggered run does (no model in its context); it parks at
/// the client tool. Returns the run's task id.
async fn start(h: &Harness, workspace: &str) -> String {
    let mut ctx = ExecutorContext::default();
    ctx.orchestrator = Some(h.orch.clone());
    ctx.stores = Some(h.orch.stores.clone());
    ctx.agent_id = "desk".into();
    ctx.workspace_id = Some(workspace.into());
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
    task
}

/// The client's result for the run's one open call: it re-drives the run. Waits for the end.
async fn complete(h: &Harness, task: &str) -> TaskStatus {
    let calls: Vec<PendingCall> = h
        .orch
        .workflow_pending_calls
        .list_pending(&pause_task_key(task))
        .await
        .unwrap();
    assert_eq!(calls.len(), 1, "parked at the client tool: {calls:?}");
    let call = calls.into_iter().next().unwrap();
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
    wait_ended(&h.orch, task).await
}

fn models(h: &Harness) -> Vec<String> {
    h.script.models.lock().unwrap().clone()
}

// ── tests ───────────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn a_re_driven_workflow_keeps_the_workspaces_default_model() {
    let h = harness().await;
    register_agent(&h.orch, "writer", None).await;
    register_desk(&h.orch, &["writer"]).await;
    let task = start(&h, WS).await;
    let ended = complete(&h, &task).await;
    let write = h.store.get_step(&task, "write0").await.unwrap();
    assert_eq!(
        ended,
        TaskStatus::Completed,
        "the run completes after the re-drive; the agent step: {write:?}"
    );
    let write = write.expect("the agent step ran");
    assert_eq!(write.status, TaskStatus::Completed, "{write:?}");
    assert_eq!(
        models(&h),
        ["gpt-4.1-mini".to_string()],
        "the writer ran once, on the workspace's default model"
    );
}

/// The re-drive's own context carries the default (`resume_workflow_run`), not only each agent
/// step's fallback: three model-less agent steps after the pause read the host's default once
/// between them (the fallback alone would read it once per step).
#[tokio::test(flavor = "multi_thread")]
async fn the_re_drive_reads_the_default_once_for_the_whole_run() {
    let h = harness().await;
    register_agent(&h.orch, "writer", None).await;
    register_desk(&h.orch, &["writer", "writer", "writer"]).await;
    let task = start(&h, WS).await;
    let before = h.policy.asked.lock().unwrap().len();
    assert_eq!(complete(&h, &task).await, TaskStatus::Completed);
    let asked = h.policy.asked.lock().unwrap()[before..].to_vec();
    assert_eq!(models(&h), vec!["gpt-4.1-mini".to_string(); 3]);
    assert!(
        asked.len() < 3,
        "the re-drive reads the default for the run, not each step: {asked:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_with_its_own_model_keeps_it_after_a_re_drive() {
    let h = harness().await;
    register_agent(&h.orch, "writer", Some("own-model")).await;
    register_desk(&h.orch, &["writer"]).await;
    let task = start(&h, WS).await;
    assert_eq!(complete(&h, &task).await, TaskStatus::Completed);
    assert_eq!(models(&h), ["own-model".to_string()]);
}

/// The default is the run's own workspace's: a run in another workspace, for which the host
/// keeps none, never gets this one's.
#[tokio::test(flavor = "multi_thread")]
async fn another_workspace_gets_nothing_from_this_ones_default() {
    let h = harness().await;
    register_agent(&h.orch, "writer", None).await;
    register_desk(&h.orch, &["writer"]).await;
    let task = start(&h, OTHER_WS).await;
    let ended = complete(&h, &task).await;
    let asked = h.policy.asked.lock().unwrap().clone();
    assert!(
        asked.iter().any(|w| w == OTHER_WS) && !asked.iter().any(|w| w == WS),
        "only the run's own workspace is asked: {asked:?}"
    );
    assert!(
        !models(&h).iter().any(|m| m == "gpt-4.1-mini"),
        "{ended:?}: {:?}",
        models(&h)
    );
}
