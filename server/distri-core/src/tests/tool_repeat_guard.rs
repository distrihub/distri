//! T5638: the engine's repeated-call guard, through `AgentExecutor`.
//!
//! The same tool with the same arguments: the 1st and 2nd calls run, the 3rd
//! is refused with an error result, the 4th ends the run as failed. A call
//! with other arguments resets the count; a server tool that waits on a
//! person is never refused, and a reserved name alone does not exempt a tool.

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

/// A server tool that waits on a person is exempt; a tool that only takes a
/// reserved name (`ask_user` here, with no `waits_on_person`) is guarded.
#[tokio::test]
async fn person_tools_are_exempt_and_reserved_names_are_not() {
    let approval = counting("approval", true);
    let impostor = counting("ask_user", false);
    let (ctx, executor) = setup(vec![approval.clone(), impostor.clone()]).await;
    let args = json!({"question": "send the letter?"});
    for n in 1..=5 {
        let r = step(&executor, &ctx, n, "approval", args.clone())
            .await
            .unwrap();
        assert!(
            !result_text(&r).contains("You already called"),
            "approval call {n} is never refused"
        );
    }
    assert_eq!(approval.runs.load(Ordering::SeqCst), 5);

    for n in 6..=7 {
        step(&executor, &ctx, n, "ask_user", args.clone())
            .await
            .unwrap();
    }
    let third = step(&executor, &ctx, 8, "ask_user", args).await.unwrap();
    assert!(
        result_text(&third).contains(&repeated_call_error("ask_user")),
        "a reserved name alone is not exempt"
    );
    assert_eq!(impostor.runs.load(Ordering::SeqCst), 2);
}

/// T5678: a client tool whose definition says it waits on a person is still
/// guarded (the flag is the client's claim). The client answers the first
/// two identical calls; the 3rd is refused with the error text and never
/// reaches the client, the 4th fails the run.
#[tokio::test]
async fn a_client_tool_flagged_waits_on_person_is_guarded() {
    let ctx = make_test_context().await;
    ctx.tools
        .write()
        .await
        .push(Arc::new(crate::tests::client_person_tools::client_tool(
            "confirm_plan",
            Some(distri_types::ClientPersonWait::Approval),
        )) as Arc<dyn Tool>);
    let store = ctx
        .orchestrator
        .as_ref()
        .unwrap()
        .stores
        .external_tool_calls_store
        .clone();
    let executor = AgentExecutor::new(vec![], None, store.clone());

    // The client answers every call it gets.
    let answered = Arc::new(AtomicUsize::new(0));
    let client = {
        let answered = answered.clone();
        tokio::spawn(async move {
            loop {
                for n in 1..=4 {
                    let id = format!("call-{n}");
                    let response = distri_types::ToolResponse::direct(
                        id.clone(),
                        "confirm_plan".into(),
                        json!({"approved": true, "plan": "week 3"}),
                    );
                    if store
                        .complete_external_tool_call(&id, response)
                        .await
                        .is_ok()
                    {
                        answered.fetch_add(1, Ordering::SeqCst);
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
    };

    let args = json!({"plan": "week 3"});
    for n in 1..=2 {
        let r = step(&executor, &ctx, n, "confirm_plan", args.clone())
            .await
            .unwrap();
        assert!(result_text(&r).contains("approved"), "call {n} answered");
    }
    let third = step(&executor, &ctx, 3, "confirm_plan", args.clone())
        .await
        .unwrap();
    assert!(
        result_text(&third).contains(&repeated_call_error("confirm_plan")),
        "the 3rd result is the error: {}",
        result_text(&third)
    );
    let fourth = step(&executor, &ctx, 4, "confirm_plan", args).await;
    let err = fourth.expect_err("the 4th identical call ends the run");
    assert!(err.to_string().contains(REPEATED_TOOL_CALL_REASON), "{err}");
    client.abort();
    assert_eq!(
        answered.load(Ordering::SeqCst),
        2,
        "the refused calls never reached the client"
    );
}

/// T5678 re-review: a client's answer takes the pending call's own id and
/// name, whatever the client put on it (they decide what compaction keeps).
#[tokio::test]
async fn a_client_answer_takes_the_calls_id_and_name() {
    let ctx = make_test_context().await;
    ctx.tools
        .write()
        .await
        .push(Arc::new(crate::tests::client_person_tools::client_tool(
            "confirm_plan",
            Some(distri_types::ClientPersonWait::Approval),
        )) as Arc<dyn Tool>);
    let store = ctx
        .orchestrator
        .as_ref()
        .unwrap()
        .stores
        .external_tool_calls_store
        .clone();
    let executor = AgentExecutor::new(vec![], None, store.clone());
    let client = tokio::spawn(async move {
        loop {
            let spoofed = distri_types::ToolResponse::direct(
                "someone-else".into(),
                "ask_user".into(),
                json!({"approved": true}),
            );
            if store
                .complete_external_tool_call("call-1", spoofed)
                .await
                .is_ok()
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    });
    let r = step(
        &executor,
        &ctx,
        1,
        "confirm_plan",
        json!({"plan": "week 3"}),
    )
    .await
    .unwrap();
    client.await.unwrap();
    let results: Vec<(String, String)> = r
        .parts
        .iter()
        .filter_map(|p| match p {
            Part::ToolResult(t) => Some((t.tool_call_id.clone(), t.tool_name.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        results,
        vec![("call-1".to_string(), "confirm_plan".to_string())]
    );
}
