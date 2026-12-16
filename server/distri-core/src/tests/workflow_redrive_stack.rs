//! Answering a person step re-drives the run in a spawned task. On a multi-thread runtime with
//! the default 2 MiB worker stacks, in a debug build, that task must not overflow (the run's
//! future is boxed; same class as T5730). The re-drive also runs under the run owner's
//! task-locals, both `distri_types` and `distri_auth` ones: a host's task store (the cloud's
//! tenant store) reads the latter and refuses a call with no user.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use distri_types::stores::TaskStore;
use distri_types::stores::{CreateTaskInput, MessageFilter};
use distri_types::{AgentEvent, Task, TaskMessage};

use distri_types::configuration::{AgentConfig, WorkflowAgentDefinition};
use distri_types::workflow_ops::{StepOp, StepOpRequest};
use distri_types::{Message, MessageRole, Part, TaskStatus};
use distri_workflow::InMemoryWorkflowStore;
use serde_json::json;

use crate::agent::ExecutorContext;
use crate::tests::helpers::test_store_config;
use crate::{AgentOrchestrator, AgentOrchestratorBuilder};

const OWNER: &str = "u-owner";
const WORKSPACE: &str = "6f1c1d1e-0000-4000-8000-000000000001";

/// A task store that, like the cloud's tenant store, needs the `distri_auth` user on every
/// call (else it errors, as the cloud's does), and notes a write to the run's task made by
/// anyone but its owner.
struct TenantLikeTaskStore {
    inner: Arc<dyn TaskStore>,
    problems: Mutex<Vec<String>>,
}

impl TenantLikeTaskStore {
    fn user(&self, op: &str) -> anyhow::Result<String> {
        match distri_auth::context::current_user_id() {
            Some(u) => Ok(u),
            None => {
                self.problems
                    .lock()
                    .unwrap()
                    .push(format!("{op}: no distri_auth user"));
                anyhow::bail!("missing user context for task store")
            }
        }
    }
    fn write(&self, op: &str) -> anyhow::Result<()> {
        let u = self.user(op)?;
        if u != OWNER {
            self.problems
                .lock()
                .unwrap()
                .push(format!("{op}: written as {u}, not the owner"));
        }
        Ok(())
    }
}

#[async_trait]
impl TaskStore for TenantLikeTaskStore {
    async fn create_task(&self, input: CreateTaskInput) -> anyhow::Result<Task> {
        self.write("create_task")?;
        self.inner.create_task(input).await
    }
    async fn get_task(&self, task_id: &str) -> anyhow::Result<Option<Task>> {
        self.user("get_task")?;
        self.inner.get_task(task_id).await
    }
    async fn update_task_status(&self, task_id: &str, status: TaskStatus) -> anyhow::Result<()> {
        self.write("update_task_status")?;
        self.inner.update_task_status(task_id, status).await
    }
    async fn add_event_to_task(&self, task_id: &str, event: AgentEvent) -> anyhow::Result<()> {
        self.write("add_event_to_task")?;
        self.inner.add_event_to_task(task_id, event).await
    }
    async fn add_message_to_task(&self, task_id: &str, message: &Message) -> anyhow::Result<()> {
        self.write("add_message_to_task")?;
        self.inner.add_message_to_task(task_id, message).await
    }
    async fn cancel_task(&self, task_id: &str) -> anyhow::Result<Task> {
        self.write("cancel_task")?;
        self.inner.cancel_task(task_id).await
    }
    async fn cancel_task_cascade(&self, root_task_id: &str) -> anyhow::Result<Vec<Task>> {
        self.write("cancel_task_cascade")?;
        self.inner.cancel_task_cascade(root_task_id).await
    }
    async fn list_descendant_tasks(&self, root_task_id: &str) -> anyhow::Result<Vec<Task>> {
        self.user("list_descendant_tasks")?;
        self.inner.list_descendant_tasks(root_task_id).await
    }
    async fn list_running_tasks(&self, thread_id: Option<&str>) -> anyhow::Result<Vec<Task>> {
        self.user("list_running_tasks")?;
        self.inner.list_running_tasks(thread_id).await
    }
    async fn list_tasks(&self, thread_id: Option<&str>) -> anyhow::Result<Vec<Task>> {
        self.user("list_tasks")?;
        self.inner.list_tasks(thread_id).await
    }
    async fn list_run_tasks(
        &self,
        query: &distri_types::runs::RunListQuery,
    ) -> anyhow::Result<Vec<distri_types::runs::RunTaskRow>> {
        self.user("list_run_tasks")?;
        self.inner.list_run_tasks(query).await
    }
    async fn get_run_tasks(
        &self,
        task_id: &str,
    ) -> anyhow::Result<Vec<distri_types::runs::RunTaskRow>> {
        self.user("get_run_tasks")?;
        self.inner.get_run_tasks(task_id).await
    }
    async fn get_history(
        &self,
        thread_id: &str,
        filter: Option<MessageFilter>,
    ) -> anyhow::Result<Vec<(Task, Vec<TaskMessage>)>> {
        self.user("get_history")?;
        self.inner.get_history(thread_id, filter).await
    }
    async fn update_parent_task(
        &self,
        task_id: &str,
        parent_task_id: Option<&str>,
    ) -> anyhow::Result<()> {
        self.write("update_parent_task")?;
        self.inner.update_parent_task(task_id, parent_task_id).await
    }
}

/// Run `fut` as `user` in the test workspace, with both crates' task-locals (what a host's
/// request middleware sets).
async fn as_user<F: std::future::Future>(user: &str, fut: F) -> F::Output {
    let ws = Some(uuid::Uuid::parse_str(WORKSPACE).unwrap());
    distri_auth::context::with_user_and_workspace(
        user.to_string(),
        ws,
        distri_types::context::with_user_and_workspace(user.to_string(), ws, fut),
    )
    .await
}

async fn scenario() {
    let orch: Arc<AgentOrchestrator> = Arc::new(
        AgentOrchestratorBuilder::default()
            .with_store_config(test_store_config())
            .with_workflow_store(Arc::new(InMemoryWorkflowStore::new()))
            .build()
            .await
            .unwrap(),
    );
    run_answer_and_wait(orch, None).await;
}

/// The same run on a store that needs the `distri_auth` user, answered by another member.
async fn tenant_scenario() {
    let base = AgentOrchestratorBuilder::default()
        .with_store_config(test_store_config())
        .build()
        .await
        .unwrap();
    let tenant = Arc::new(TenantLikeTaskStore {
        inner: base.stores.task_store.clone(),
        problems: Mutex::new(Vec::new()),
    });
    let mut stores = base.stores.clone();
    stores.task_store = tenant.clone();
    let orch: Arc<AgentOrchestrator> = Arc::new(
        AgentOrchestratorBuilder::default()
            .with_stores(stores)
            .with_workflow_store(Arc::new(InMemoryWorkflowStore::new()))
            .build()
            .await
            .unwrap(),
    );
    run_answer_and_wait(orch, Some("u-member")).await;
    let problems = tenant.problems.lock().unwrap().clone();
    assert!(
        problems.is_empty(),
        "task store calls out of scope: {problems:?}"
    );
}

/// Start the person→set_state workflow, answer the person step (as `answerer`, in the test
/// workspace, when given; else with no task-locals), and wait for the run to complete.
async fn run_answer_and_wait(orch: Arc<AgentOrchestrator>, answerer: Option<&str>) {
    let def = WorkflowAgentDefinition {
        name: "ask".into(),
        description: "test".into(),
        version: "0.1.0".into(),
        definition: json!({
            "id": "ask",
            "steps": [
                {"id": "ok", "label": "Ask", "kind": {"type": "person", "ask": "Go?"}},
                {"id": "after", "label": "After", "depends_on": ["ok"],
                 "kind": {"type": "set_state", "values": {"answer": "{steps.ok.answer}"}}}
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

    let mut ctx = ExecutorContext::default();
    ctx.orchestrator = Some(orch.clone());
    ctx.stores = Some(orch.stores.clone());
    ctx.agent_id = "ask".into();
    ctx.user_id = OWNER.into();
    if answerer.is_some() {
        ctx.workspace_id = Some(WORKSPACE.into());
    }
    ctx.task_id = uuid::Uuid::new_v4().to_string();
    ctx.thread_id = uuid::Uuid::new_v4().to_string();
    ctx.run_id = uuid::Uuid::new_v4().to_string();
    let task = ctx.task_id.clone();
    let msg = Message {
        role: MessageRole::User,
        parts: vec![Part::Text("{}".into())],
        ..Default::default()
    };
    // The first segment runs in a spawned task too (as a host's start route does).
    let o = orch.clone();
    tokio::spawn(async move {
        as_user(OWNER, Box::pin(o.execute("ask", msg, Arc::new(ctx), None))).await
    })
    .await
    .expect("the first segment's task did not panic")
    .expect("workflow runs");

    // The answer re-drives the run in a spawned task (the code under test).
    let answer = orch.workflow_step_op(
        &task,
        "ok",
        StepOp::Complete,
        StepOpRequest {
            output: Some(json!("yes")),
            ..Default::default()
        },
        "user:u-owner",
    );
    match answerer {
        Some(u) => as_user(u, answer).await,
        None => answer.await,
    }
    .unwrap();
    // Read as the owner (the store needs a user); the poll is not under test.
    for _ in 0..200 {
        let t = as_user(OWNER, orch.stores.task_store.get_task(&task))
            .await
            .unwrap()
            .unwrap();
        if t.status == TaskStatus::Completed {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the re-driven run never completed");
}

/// Run `scenario` on its own worker of a multi-thread runtime whose workers have `stack` bytes.
fn on_workers_with_stack(stack: usize) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_stack_size(stack)
        .enable_all()
        .build()
        .unwrap();
    // The test body itself runs on a worker too, not on the test thread.
    rt.block_on(async {
        tokio::spawn(scenario())
            .await
            .expect("no worker overflowed")
    });
}

#[test]
fn answering_a_person_step_redrives_on_a_default_2mib_worker() {
    // tokio's default worker stack, debug build under test.
    on_workers_with_stack(2 * 1024 * 1024);
}

/// Headroom: the standalone server's run future is smaller than a cloud host's, so at 2 MiB it
/// fits even unboxed. At 1 MiB the unboxed re-drive overflows (measured: it overflowed at every
/// size from 128 KiB to 1 MiB before the boxing, and passes at 1 MiB after it), so this catches
/// a regression here before a host with deeper frames hits it at 2 MiB.
#[test]
fn answering_a_person_step_redrives_on_a_1mib_worker() {
    on_workers_with_stack(1024 * 1024);
}

/// The cloud bug: the re-drive inherited no `distri_auth` user, so the tenant task store refused
/// `register_task` and the answered run stalled at input_required. On a store that needs that
/// user, an answer by another member continues the run to completion, and every write to the
/// run's task is made as its owner.
#[test]
fn an_answered_person_step_completes_on_a_store_that_needs_the_auth_user() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async { tokio::spawn(tenant_scenario()).await.expect("no panic") });
}
