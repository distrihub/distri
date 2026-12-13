//! T5638 (e): a run that stops at `max_iterations` without a final answer is
//! a failed run, not a completed one. Zippy's read loop ended at 20 steps with
//! `run_finished success:true` and the task `completed`, having done nothing.

use std::sync::Arc;

use distri_types::{
    Action, AgentEventType, AgentPlan, CreateThreadRequest, ExecutionResult, ExecutionStatus,
    PlanStep, StandardDefinition, TaskStatus, ToolCall,
};

use crate::agent::agent_loop::AgentLoop;
use crate::agent::memory::DefaultMemoryManager;
use crate::agent::standard::DefaultHooks;
use crate::agent::strategy::execution::ExecutionStrategy;
use crate::agent::strategy::planning::PlanningStrategy;
use crate::agent::ExecutorContext;
use crate::types::Message;
use crate::{AgentError, AgentOrchestratorBuilder};

use super::helpers::test_store_config;

/// Plans one tool step every cycle, and answers only when told to.
#[derive(Debug)]
struct ReadForeverPlanner {
    answer_on_cycle: Option<usize>,
    cycles: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl PlanningStrategy for ReadForeverPlanner {
    async fn plan(
        &self,
        _message: &Message,
        context: Arc<ExecutorContext>,
    ) -> Result<AgentPlan, AgentError> {
        let cycle = self
            .cycles
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        if self.answer_on_cycle == Some(cycle) {
            context
                .set_final_result(Some(serde_json::Value::String("done".into())))
                .await;
        }
        Ok(AgentPlan::new(vec![PlanStep {
            id: format!("read-{cycle}"),
            thought: None,
            action: Action::ToolCalls {
                tool_calls: vec![ToolCall {
                    tool_call_id: format!("c-{cycle}"),
                    tool_name: "read_course_plan".into(),
                    input: serde_json::json!({"cycle": cycle}),
                }],
            },
        }]))
    }
}

/// Every step succeeds and the loop is told to keep going.
#[derive(Debug)]
struct OkExecutor;

#[async_trait::async_trait]
impl ExecutionStrategy for OkExecutor {
    async fn execute_step(
        &self,
        step: &PlanStep,
        _context: Arc<ExecutorContext>,
    ) -> Result<ExecutionResult, AgentError> {
        Ok(ExecutionResult {
            step_id: step.id.clone(),
            parts: vec![distri_types::Part::Text("plan read".into())],
            status: ExecutionStatus::Success,
            reason: None,
            timestamp: chrono::Utc::now().timestamp_millis(),
        })
    }

    async fn execute_step_stream(
        &self,
        step: &PlanStep,
        context: Arc<ExecutorContext>,
    ) -> Result<ExecutionResult, AgentError> {
        self.execute_step(step, context).await
    }

    async fn should_continue(
        &self,
        _plan: &[PlanStep],
        _current_index: usize,
        context: Arc<ExecutorContext>,
    ) -> bool {
        context.get_final_result().await.is_none()
    }
}

async fn context_with_events() -> (
    Arc<ExecutorContext>,
    tokio::sync::mpsc::Receiver<distri_types::AgentEvent>,
) {
    let orchestrator = Arc::new(
        AgentOrchestratorBuilder::default()
            .with_store_config(test_store_config())
            .build()
            .await
            .unwrap(),
    );
    let thread_id = uuid::Uuid::new_v4().to_string();
    let task_id = uuid::Uuid::new_v4().to_string();
    orchestrator
        .stores
        .thread_store
        .create_thread(CreateThreadRequest {
            agent_id: "reader".to_string(),
            title: Some("max iterations".to_string()),
            thread_id: Some(thread_id.clone()),
            attributes: None,
            user_id: None,
            external_id: None,
            channel_id: None,
        })
        .await
        .unwrap();
    orchestrator
        .stores
        .task_store
        .get_or_create_task(&thread_id, &task_id)
        .await
        .unwrap();
    let (tx, rx) = tokio::sync::mpsc::channel(512);
    let mut ctx = ExecutorContext::default();
    ctx.agent_id = "reader".to_string();
    ctx.thread_id = thread_id;
    ctx.task_id = task_id;
    ctx.run_id = uuid::Uuid::new_v4().to_string();
    ctx.orchestrator = Some(orchestrator);
    ctx.event_tx = Some(Arc::new(tx));
    (Arc::new(ctx), rx)
}

fn reader_loop(answer_on_cycle: Option<usize>) -> AgentLoop {
    AgentLoop::new(
        StandardDefinition {
            name: "reader".to_string(),
            max_iterations: Some(3),
            ..Default::default()
        },
        Arc::new(ReadForeverPlanner {
            answer_on_cycle,
            cycles: Default::default(),
        }),
        Arc::new(OkExecutor),
        Arc::new(DefaultMemoryManager::new()),
        Arc::new(DefaultHooks),
    )
}

fn drain(
    rx: &mut tokio::sync::mpsc::Receiver<distri_types::AgentEvent>,
) -> (Option<bool>, Vec<Option<String>>) {
    let mut run_finished = None;
    let mut run_errors = vec![];
    while let Ok(event) = rx.try_recv() {
        match event.event {
            AgentEventType::RunFinished { success, .. } => run_finished = Some(success),
            AgentEventType::RunError { code, .. } => run_errors.push(code),
            _ => {}
        }
    }
    (run_finished, run_errors)
}

#[tokio::test]
async fn max_iterations_without_an_answer_fails_the_task() {
    let (ctx, mut rx) = context_with_events().await;
    let result = reader_loop(None)
        .run(Message::user("add the lessons".into(), None), ctx.clone())
        .await;
    let err = result.expect_err("no answer at max_iterations is a failed run");
    assert!(
        err.to_string().contains("max_iterations (3) reached"),
        "reason: {err}"
    );
    assert_eq!(ctx.get_status().await, Some(TaskStatus::Failed));
    let stored = ctx
        .orchestrator
        .as_ref()
        .unwrap()
        .stores
        .task_store
        .get_task(&ctx.task_id)
        .await
        .unwrap()
        .expect("task row");
    assert_eq!(stored.status, TaskStatus::Failed);
    let (run_finished, run_errors) = drain(&mut rx);
    assert_eq!(run_finished, Some(false), "RunFinished reports failure");
    assert_eq!(run_errors, vec![Some("MAX_ITERATIONS".to_string())]);
}

#[tokio::test]
async fn an_answer_before_max_iterations_still_completes() {
    let (ctx, mut rx) = context_with_events().await;
    let result = reader_loop(Some(2))
        .run(Message::user("add the lessons".into(), None), ctx.clone())
        .await;
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(ctx.get_status().await, Some(TaskStatus::Completed));
    let (run_finished, run_errors) = drain(&mut rx);
    assert_eq!(run_finished, Some(true));
    assert!(run_errors.is_empty(), "{run_errors:?}");
}
