//! T5638: the engine's repeated-call guard, through `AgentExecutor`.
//!
//! The same tool with the same arguments: the 1st and 2nd calls run, the 3rd
//! is refused with an error result, the 4th ends the run as failed. A call
//! with other arguments resets the count; a tool that waits on a person is
//! never refused.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use distri_types::{Action, ExecutionStatus, Part, PlanStep, ToolCall};
use serde_json::{json, Value};

use crate::agent::strategy::execution::{AgentExecutor, ExecutionStrategy};
use crate::agent::tool_repeat_guard::{repeated_call_error, REPEATED_TOOL_CALL_REASON};
use crate::agent::ExecutorContext;
use crate::tools::Tool;

use super::helpers::make_test_context;

/// A tool that counts its runs and answers with its arguments.
#[derive(Debug)]
struct Counting {
    name: &'static str,
    waits_on_person: bool,
    runs: AtomicUsize,
}

#[async_trait::async_trait]
impl Tool for Counting {
    fn get_name(&self) -> String {
        self.name.to_string()
    }
    fn get_parameters(&self) -> Value {
        json!({"type": "object"})
    }
    fn get_description(&self) -> String {
        "counts its runs".into()
    }
    fn waits_on_person(&self) -> Option<distri_types::PendingCallKind> {
        self.waits_on_person
            .then_some(distri_types::PendingCallKind::Approval)
    }
    async fn execute(
        &self,
        tool_call: ToolCall,
        _context: Arc<distri_types::ToolContext>,
    ) -> Result<Vec<Part>, anyhow::Error> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        Ok(vec![Part::Data(
            json!({"plan": "week 3", "args": tool_call.input}),
        )])
    }
}

async fn setup(tools: Vec<Arc<Counting>>) -> (Arc<ExecutorContext>, AgentExecutor) {
    let ctx = make_test_context().await;
    {
        let mut guard = ctx.tools.write().await;
        for t in tools {
            guard.push(t as Arc<dyn Tool>);
        }
    }
    let store = ctx
        .orchestrator
        .as_ref()
        .unwrap()
        .stores
        .external_tool_calls_store
        .clone();
    (ctx, AgentExecutor::new(vec![], None, store))
}

fn counting(name: &'static str, waits_on_person: bool) -> Arc<Counting> {
    Arc::new(Counting {
        name,
        waits_on_person,
        runs: AtomicUsize::new(0),
    })
}

/// One step that calls `tool` with `args`.
async fn step(
    executor: &AgentExecutor,
    ctx: &Arc<ExecutorContext>,
    n: usize,
    tool: &str,
    args: Value,
) -> Result<distri_types::ExecutionResult, crate::AgentError> {
    let step = PlanStep {
        id: format!("step-{n}"),
        thought: None,
        action: Action::ToolCalls {
            tool_calls: vec![ToolCall {
                tool_call_id: format!("call-{n}"),
                tool_name: tool.to_string(),
                input: args,
            }],
        },
    };
    executor.execute_step(&step, ctx.clone()).await
}

fn result_text(result: &distri_types::ExecutionResult) -> String {
    result
        .parts
        .iter()
        .filter_map(|p| match p {
            Part::ToolResult(r) => Some(serde_json::to_string(&r.parts).unwrap()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn third_identical_call_gets_the_error_and_fourth_fails_the_run() {
    let tool = counting("read_course_plan", false);
    let (ctx, executor) = setup(vec![tool.clone()]).await;
    let args = json!({"course": "math-7", "week": 3});

    for n in 1..=2 {
        let r = step(&executor, &ctx, n, "read_course_plan", args.clone())
            .await
            .unwrap();
        assert_eq!(r.status, ExecutionStatus::Success);
        assert!(result_text(&r).contains("week 3"), "call {n} ran");
    }
    assert_eq!(tool.runs.load(Ordering::SeqCst), 2);

    let third = step(&executor, &ctx, 3, "read_course_plan", args.clone())
        .await
        .unwrap();
    assert!(
        result_text(&third).contains(&repeated_call_error("read_course_plan")),
        "the 3rd result is the error: {}",
        result_text(&third)
    );
    assert_eq!(
        tool.runs.load(Ordering::SeqCst),
        2,
        "the 3rd call did not run"
    );

    let fourth = step(&executor, &ctx, 4, "read_course_plan", args).await;
    let err = fourth.expect_err("the 4th identical call ends the run");
    assert!(
        err.to_string().contains(REPEATED_TOOL_CALL_REASON),
        "reason: {err}"
    );
    assert_eq!(tool.runs.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_different_argument_resets_the_count() {
    let tool = counting("read_course_plan", false);
    let (ctx, executor) = setup(vec![tool.clone()]).await;
    let a = json!({"week": 3});
    step(&executor, &ctx, 1, "read_course_plan", a.clone())
        .await
        .unwrap();
    step(&executor, &ctx, 2, "read_course_plan", a.clone())
        .await
        .unwrap();
    step(&executor, &ctx, 3, "read_course_plan", json!({"week": 4}))
        .await
        .unwrap();
    for n in 4..=5 {
        let r = step(&executor, &ctx, n, "read_course_plan", a.clone())
            .await
            .unwrap();
        assert!(
            !result_text(&r).contains("You already called"),
            "call {n} after the reset runs"
        );
    }
    assert_eq!(tool.runs.load(Ordering::SeqCst), 5);
}

#[tokio::test]
async fn approval_and_waits_on_person_tools_are_exempt() {
    let approval = counting("approval", false);
    let custom = counting("sign_off", true);
    let (ctx, executor) = setup(vec![approval.clone(), custom.clone()]).await;
    let args = json!({"question": "send the letter?"});
    let mut n = 0;
    for tool in ["approval", "sign_off"] {
        for _ in 0..5 {
            n += 1;
            let r = step(&executor, &ctx, n, tool, args.clone()).await.unwrap();
            assert!(
                !result_text(&r).contains("You already called"),
                "{tool} call {n} is never refused"
            );
        }
    }
    assert_eq!(approval.runs.load(Ordering::SeqCst), 5);
    assert_eq!(custom.runs.load(Ordering::SeqCst), 5);
}
