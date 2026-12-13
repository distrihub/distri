//! Tests for tool result persistence via store_execution_result + format_agent_scratchpad.
//!
//! The old two-level persistence path (parts_to_persist / replace_with_preview /
//! persist_large_parts / load_persisted_result) was removed in Task 2.
//! The PERSIST_THRESHOLD_BYTES constant was raised from 8,000 to 50,000 at the same time.
//!
//! These tests cover:
//! - `store_execution_result` writes a compacted entry to the scratchpad store
//! - `format_agent_scratchpad` returns an Observation containing tool output
//! - Small results and large results are both stored (threshold only affects inline
//!   truncation in `compact_for_history`, not whether the entry is stored)

use std::sync::Arc;

use distri_types::{
    tool_result_store::PERSIST_THRESHOLD_BYTES, ExecutionResult, ExecutionStatus, Part, ToolCall,
    ToolResponse,
};

use crate::agent::ExecutorContext;
use crate::tests::helpers::make_test_context;

fn large_result(step_id: &str) -> ExecutionResult {
    let big_content = "x".repeat(PERSIST_THRESHOLD_BYTES + 1000);
    let tool_call = ToolCall {
        tool_call_id: "tc1".to_string(),
        tool_name: "execute_command".to_string(),
        input: serde_json::json!({"command": "cat big_file.txt"}),
    };
    let tool_response = ToolResponse::direct(
        "tc1".to_string(),
        "execute_command".to_string(),
        serde_json::json!(big_content),
    );
    ExecutionResult {
        step_id: step_id.to_string(),
        timestamp: chrono::Utc::now().timestamp_millis(),
        status: ExecutionStatus::Success,
        reason: None,
        parts: vec![Part::ToolCall(tool_call), Part::ToolResult(tool_response)],
    }
}

fn small_result(step_id: &str) -> ExecutionResult {
    let tool_call = ToolCall {
        tool_call_id: "tc2".to_string(),
        tool_name: "execute_command".to_string(),
        input: serde_json::json!({"command": "echo hi"}),
    };
    let tool_response = ToolResponse::direct(
        "tc2".to_string(),
        "execute_command".to_string(),
        serde_json::json!("hi"),
    );
    ExecutionResult {
        step_id: step_id.to_string(),
        timestamp: chrono::Utc::now().timestamp_millis(),
        status: ExecutionStatus::Success,
        reason: None,
        parts: vec![Part::ToolCall(tool_call), Part::ToolResult(tool_response)],
    }
}

// ── Tests: store_execution_result + format_agent_scratchpad ──────────────────

/// After store_execution_result, the scratchpad contains an Observation section.
#[tokio::test]
async fn scratchpad_contains_observation_after_store() {
    let ctx = make_test_context().await;
    let result = small_result("step-obs1");

    ctx.store_execution_result(&result).await.unwrap();

    let scratchpad = ctx.format_agent_scratchpad(None).await.unwrap();
    assert!(
        scratchpad.contains("Observation:"),
        "scratchpad should contain 'Observation:', got:\n{}",
        scratchpad
    );
    // No legacy persistence markers should appear
    assert!(
        !scratchpad.contains("<persisted-output>"),
        "scratchpad must not contain <persisted-output>"
    );
    assert!(
        !scratchpad.contains("session-store:"),
        "scratchpad must not contain session-store: refs"
    );
}

/// Large results are stored and appear in the scratchpad (possibly truncated by compact_for_history).
#[tokio::test]
async fn large_result_stored_and_appears_in_scratchpad() {
    let ctx = make_test_context().await;
    let result = large_result("step-large1");

    ctx.store_execution_result(&result).await.unwrap();

    let scratchpad = ctx.format_agent_scratchpad(None).await.unwrap();
    assert!(
        scratchpad.contains("Observation:"),
        "scratchpad should contain 'Observation:' even for large results"
    );
    assert!(
        !scratchpad.contains("session-store:"),
        "new code must not embed session-store refs"
    );
}

/// Multiple results accumulate in the scratchpad.
#[tokio::test]
async fn multiple_results_accumulate_in_scratchpad() {
    let ctx = make_test_context().await;

    ctx.store_execution_result(&small_result("step-m1"))
        .await
        .unwrap();
    ctx.store_execution_result(&small_result("step-m2"))
        .await
        .unwrap();

    let scratchpad = ctx.format_agent_scratchpad(None).await.unwrap();
    // Two Observation sections should appear
    let count = scratchpad.matches("Observation:").count();
    assert!(
        count >= 2,
        "expected at least 2 Observation blocks, got {}:\n{}",
        count,
        scratchpad
    );
}

/// PERSIST_THRESHOLD_BYTES is at least 50,000 (Task 2 raised it from 8,000).
#[test]
fn persist_threshold_is_at_least_50k() {
    assert!(
        PERSIST_THRESHOLD_BYTES >= 50_000,
        "PERSIST_THRESHOLD_BYTES should be >= 50_000, got {}",
        PERSIST_THRESHOLD_BYTES
    );
}

// ── T5638 (a): the stored result follows the model's window ──

/// A 4.3k-char course plan is stored whole: the budget is a quarter of the
/// window (5,000 tokens on the 20k fallback), not 4,000 chars. An
/// answer of `ask_user` (a server person tool) is kept past a tiny budget;
/// a result of `approval`, a name with no person tool behind it, is cut.
#[tokio::test]
async fn stored_tool_results_follow_the_window_budget() {
    use crate::agent::context_size_manager::{
        tool_result_token_budget, tool_result_token_budget_for_model,
    };
    use distri_types::{ModelSettings, ScratchpadEntryType};

    // The budget is 25% of the model's window.
    let big = ModelSettings::new("gpt-4.1");
    assert_eq!(
        tool_result_token_budget_for_model(Some(&big)),
        big.effective_context_size() as usize / 4
    );
    assert_eq!(tool_result_token_budget_for_model(None), 5_000);
    assert_eq!(tool_result_token_budget(200_000), 50_000);

    let ctx = make_test_context().await;
    crate::tests::helpers::add_person_tools(&ctx, &["ask_user"]).await;
    assert_eq!(ctx.get_tool_result_token_budget().await, 5_000);
    let plan = serde_json::json!({
        "ok": true,
        "queued_lessons": (0..8).map(|i| serde_json::json!({"id": i, "notes": "n".repeat(500)})).collect::<Vec<_>>()
    });
    assert!(serde_json::to_string(&plan).unwrap().len() > 4_000);
    let store = |name: &str, data: serde_json::Value, ts: i64| ExecutionResult {
        step_id: format!("s{ts}"),
        parts: vec![Part::ToolResult(ToolResponse::direct(
            format!("c{ts}"),
            name.into(),
            data,
        ))],
        status: ExecutionStatus::Success,
        reason: None,
        timestamp: ts,
    };
    ctx.store_execution_result(&store("read_course_plan", plan.clone(), 1))
        .await
        .unwrap();

    ctx.set_tool_result_token_budget(50).await;
    let answer = serde_json::json!({"answer": "a".repeat(5_000)});
    ctx.store_execution_result(&store("ask_user", answer.clone(), 2))
        .await
        .unwrap();
    ctx.store_execution_result(&store("approval", answer.clone(), 3))
        .await
        .unwrap();

    let entries = ctx.get_scratchpad_entries().await.unwrap();
    let data = |name: &str| {
        entries
            .iter()
            .find_map(|e| match &e.entry_type {
                ScratchpadEntryType::Execution(x) => {
                    x.execution_result.parts.iter().find_map(|p| match p {
                        Part::ToolResult(r) if r.tool_name == name => {
                            Some(serde_json::to_value(&r.parts).unwrap())
                        }
                        _ => None,
                    })
                }
                _ => None,
            })
            .expect(name)
    };
    let plan_text = data("read_course_plan").to_string();
    assert!(
        !plan_text.contains("\"truncated\":true"),
        "the plan is whole: {plan_text:.300}"
    );
    assert!(plan_text.contains(&"n".repeat(500)));
    assert!(
        data("ask_user").to_string().contains(&"a".repeat(5_000)),
        "the answer is whole"
    );
    assert!(
        data("approval").to_string().contains("\"truncated\":true"),
        "a reserved name alone is not kept"
    );
}

/// Re-review (b): a client tool named `approval` (even one that claims to
/// wait on a person) is not preserved: its result is cut to the budget like
/// any other, end to end through `store_execution_result`.
#[tokio::test]
async fn a_client_tool_named_approval_is_not_preserved() {
    use distri_types::ScratchpadEntryType;

    let ctx = make_test_context().await;
    ctx.tools
        .write()
        .await
        .push(Arc::new(crate::tests::helpers::ClientToolNamed("approval"))
            as Arc<dyn distri_types::Tool>);
    assert!(ctx.preserved_tool_names().await.is_empty());
    ctx.set_tool_result_token_budget(50).await;

    let answer = serde_json::json!({"approved": true, "note": "a".repeat(5_000)});
    let result = ExecutionResult {
        step_id: "s1".into(),
        parts: vec![Part::ToolResult(ToolResponse::direct(
            "c-approval".into(),
            "approval".into(),
            answer,
        ))],
        status: ExecutionStatus::Success,
        reason: None,
        timestamp: 1,
    };
    ctx.store_execution_result(&result).await.unwrap();

    let entries = ctx.get_scratchpad_entries().await.unwrap();
    let stored = entries
        .iter()
        .find_map(|e| match &e.entry_type {
            ScratchpadEntryType::Execution(x) => {
                Some(serde_json::to_string(&x.execution_result.parts).unwrap())
            }
            _ => None,
        })
        .expect("the result is stored");
    assert!(
        stored.contains("\"truncated\":true"),
        "cut to the budget: {stored:.200}"
    );
    assert!(!stored.contains(&"a".repeat(5_000)));
}
