//! Task outputs (A1): what a tool result names in its top-level `outputs` is kept
//! on the task that ran the tool and on each task above it, and a result large
//! enough to be replaced by a preview still gives its outputs.

use std::sync::Arc;

use distri_types::stores::CreateTaskInput;
use distri_types::{Action, AgentEventType, Part, PlanStep, ToolCall, ToolResponse};
use serde_json::{json, Value};

use crate::agent::strategy::execution::{AgentExecutor, ExecutionStrategy};
use crate::agent::ExecutorContext;
use crate::tools::Tool;

use super::helpers::make_test_context;

fn lesson(id: &str) -> Value {
    json!({"kind": "lesson", "id": id, "title": format!("Lesson {id}"), "url": format!("https://example.com/l/{id}")})
}

async fn task(ctx: &ExecutorContext, id: &str, parent: Option<&str>) {
    let mut input = CreateTaskInput::local(&ctx.thread_id).with_id(id);
    if let Some(p) = parent {
        input = input.with_parent(p);
    }
    store(ctx).create_task(input).await.unwrap();
}

fn store(ctx: &ExecutorContext) -> Arc<dyn distri_types::stores::TaskStore> {
    ctx.orchestrator.as_ref().unwrap().stores.task_store.clone()
}

async fn output_ids(ctx: &ExecutorContext, id: &str) -> Vec<String> {
    let t = store(ctx).get_task(id).await.unwrap().expect("task row");
    t.outputs.into_iter().map(|o| o.id).collect()
}

#[tokio::test]
async fn a_sub_agents_outputs_reach_every_task_above_it() {
    let base = make_test_context().await;
    let root = uuid::Uuid::new_v4().to_string();
    let mid = uuid::Uuid::new_v4().to_string();
    let leaf = uuid::Uuid::new_v4().to_string();
    task(&base, &root, None).await;
    task(&base, &mid, Some(&root)).await;
    task(&base, &leaf, Some(&mid)).await;

    let mut ctx = (*base).clone();
    ctx.task_id = leaf.clone();
    ctx.parent_task_id = Some(mid.clone());
    ctx.emit(AgentEventType::ToolResults {
        step_id: "s1".into(),
        parent_message_id: None,
        results: vec![ToolResponse::direct(
            "c1".into(),
            "publish".into(),
            json!({"outputs": [lesson("42")]}),
        )],
    })
    .await;

    for id in [&leaf, &mid, &root] {
        assert_eq!(
            output_ids(&ctx, id).await,
            vec!["42".to_string()],
            "task {id}"
        );
    }
}

/// A tool whose result is far over the preview threshold and names one output.
#[derive(Debug)]
struct BigPublish;

#[async_trait::async_trait]
impl Tool for BigPublish {
    fn get_name(&self) -> String {
        "big_publish".into()
    }
    fn get_parameters(&self) -> Value {
        json!({"type": "object"})
    }
    fn get_description(&self) -> String {
        "publishes, with a long log".into()
    }
    async fn execute(
        &self,
        _tool_call: ToolCall,
        _context: Arc<distri_types::ToolContext>,
    ) -> Result<Vec<Part>, anyhow::Error> {
        let log = "x".repeat(distri_types::tool_result_store::PERSIST_THRESHOLD_BYTES * 2);
        Ok(vec![Part::Data(
            json!({"log": log, "outputs": [lesson("7")]}),
        )])
    }
}

#[tokio::test]
async fn a_large_results_outputs_are_kept() {
    let base = make_test_context().await;
    let id = uuid::Uuid::new_v4().to_string();
    task(&base, &id, None).await;
    let mut ctx = (*base).clone();
    ctx.task_id = id.clone();
    let ctx = Arc::new(ctx);
    ctx.tools
        .write()
        .await
        .push(Arc::new(BigPublish) as Arc<dyn Tool>);
    let store_calls = ctx
        .orchestrator
        .as_ref()
        .unwrap()
        .stores
        .external_tool_calls_store
        .clone();
    let executor = AgentExecutor::new(vec![], None, store_calls);
    let step = PlanStep {
        id: "step-1".into(),
        thought: None,
        action: Action::ToolCalls {
            tool_calls: vec![ToolCall {
                tool_call_id: "call-1".into(),
                tool_name: "big_publish".into(),
                input: json!({}),
            }],
        },
    };
    executor.execute_step(&step, ctx.clone()).await.unwrap();

    assert_eq!(output_ids(&ctx, &id).await, vec!["7".to_string()]);
}
