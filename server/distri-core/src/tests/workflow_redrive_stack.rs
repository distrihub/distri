//! Answering a person step re-drives the run in a spawned task. On a multi-thread runtime with
//! the default 2 MiB worker stacks, in a debug build, that task must not overflow (the run's
//! future is boxed; same class as T5730).

use std::sync::Arc;
use std::time::Duration;

use distri_types::configuration::{AgentConfig, WorkflowAgentDefinition};
use distri_types::workflow_ops::{StepOp, StepOpRequest};
use distri_types::{Message, MessageRole, Part, TaskStatus};
use distri_workflow::InMemoryWorkflowStore;
use serde_json::json;

use crate::agent::ExecutorContext;
use crate::tests::helpers::test_store_config;
use crate::{AgentOrchestrator, AgentOrchestratorBuilder};

async fn scenario() {
    let store = Arc::new(InMemoryWorkflowStore::new());
    let orch: Arc<AgentOrchestrator> = Arc::new(
        AgentOrchestratorBuilder::default()
            .with_store_config(test_store_config())
            .with_workflow_store(store.clone())
            .build()
            .await
            .unwrap(),
    );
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
    ctx.user_id = "u-owner".into();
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
    tokio::spawn(async move { Box::pin(o.execute("ask", msg, Arc::new(ctx), None)).await })
        .await
        .expect("the first segment's task did not panic")
        .expect("workflow runs");

    // The answer re-drives the run in a spawned task (the code under test).
    orch.workflow_step_op(
        &task,
        "ok",
        StepOp::Complete,
        StepOpRequest {
            output: Some(json!("yes")),
            ..Default::default()
        },
        "user:u-owner",
    )
    .await
    .unwrap();
    for _ in 0..200 {
        let t = orch
            .stores
            .task_store
            .get_task(&task)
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
