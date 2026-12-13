//! T5678: a client tool may declare in its definition that it waits on a
//! person (`"waits_on_person": "approval" | "question"`), e.g. Zippy's
//! `confirm_plan`. A declared client tool is a person tool for compaction:
//! its latest four calls and results are kept (each capped at 16k
//! characters). It is the client's claim, so the repeated-call guard still
//! applies. An undeclared client tool of the same name, and any MCP or
//! integration tool, gets nothing; the first tool of a name decides.

use std::sync::Arc;

use distri_types::{
    ClientPersonWait, CompactLimits, ExecutionResult, ExecutionStatus, ExternalTool, Part,
    ScratchpadEntryType, Tool, ToolResponse,
};
use serde_json::{json, Value};

use crate::agent::context_size_manager::{
    is_person_tool, person_tool, preserved_tool_names, preserved_tools, PersonTool,
};
use crate::agent::tool_repeat_guard::{is_exempt, RepeatVerdict, ToolRepeatGuard};
use crate::agent::ExecutorContext;
use crate::tests::helpers::{make_test_context, PersonTool as ServerPersonTool};

pub fn client_tool(name: &str, waits: Option<ClientPersonWait>) -> ExternalTool {
    serde_json::from_value(json!({
        "name": name,
        "description": "a client tool",
        "parameters": {"type": "object"},
        "waits_on_person": waits,
    }))
    .unwrap()
}

/// An MCP tool that claims the client declaration.
#[derive(Debug)]
struct McpClaiming(&'static str);

#[async_trait::async_trait]
impl Tool for McpClaiming {
    fn get_name(&self) -> String {
        self.0.to_string()
    }
    fn get_parameters(&self) -> Value {
        json!({"type": "object"})
    }
    fn get_description(&self) -> String {
        "an MCP tool".into()
    }
    fn is_mcp(&self) -> bool {
        true
    }
    fn is_external(&self) -> bool {
        true
    }
    fn client_waits_on_person(&self) -> Option<ClientPersonWait> {
        Some(ClientPersonWait::Approval)
    }
    async fn execute(
        &self,
        _call: distri_types::ToolCall,
        _ctx: Arc<distri_types::ToolContext>,
    ) -> Result<Vec<Part>, anyhow::Error> {
        Ok(vec![])
    }
}

fn arc(t: impl Tool + 'static) -> Arc<dyn Tool> {
    Arc::new(t)
}

#[test]
fn a_declared_client_tool_is_a_person_tool_and_an_undeclared_one_is_not() {
    let declared = client_tool("confirm_plan", Some(ClientPersonWait::Approval));
    assert_eq!(person_tool(&declared), Some(PersonTool::DeclaredClient));
    let question = client_tool("pick", Some(ClientPersonWait::Question));
    assert_eq!(person_tool(&question), Some(PersonTool::DeclaredClient));
    let undeclared = client_tool("approval", None);
    assert_eq!(person_tool(&undeclared), None);
    assert!(!is_person_tool(&undeclared));
}

#[test]
fn an_mcp_tool_cannot_claim_it() {
    let mcp = McpClaiming("confirm_plan");
    assert_eq!(person_tool(&mcp), None);
    assert!(!is_exempt(Some(&arc(McpClaiming("confirm_plan")))));
    assert!(preserved_tool_names(&[arc(McpClaiming("confirm_plan"))]).is_empty());
}

#[test]
fn the_first_tool_of_a_name_decides() {
    // A server tool keeps its name over a client's declaration.
    let tools = vec![
        arc(ServerPersonTool("approval")),
        arc(client_tool("approval", Some(ClientPersonWait::Approval))),
    ];
    assert_eq!(
        preserved_tools(&tools).get("approval"),
        Some(&PersonTool::Server)
    );
    // An undeclared client tool first: the later declaration does not count.
    let tools = vec![
        arc(client_tool("confirm_plan", None)),
        arc(client_tool(
            "confirm_plan",
            Some(ClientPersonWait::Approval),
        )),
    ];
    assert!(preserved_tools(&tools).is_empty());
}

/// The declaration is a client's claim: only the server's own person tools
/// are exempt from the repeated-call guard, never a declared client tool.
#[test]
fn only_server_person_tools_are_exempt_from_the_repeat_guard() {
    let declared = arc(client_tool(
        "confirm_plan",
        Some(ClientPersonWait::Approval),
    ));
    let undeclared = arc(client_tool("confirm_plan", None));
    let server = arc(ServerPersonTool("approval"));
    assert!(!is_exempt(Some(&declared)));
    assert!(!is_exempt(Some(&undeclared)));
    assert!(is_exempt(Some(&server)));

    let input = json!({"plan": "week 3"});
    let mut guard = ToolRepeatGuard::default();
    let verdicts: Vec<_> = (0..4)
        .map(|_| guard.observe("confirm_plan", &input, is_exempt(Some(&declared))))
        .collect();
    assert_eq!(
        verdicts,
        vec![
            RepeatVerdict::Run,
            RepeatVerdict::Run,
            RepeatVerdict::Refuse,
            RepeatVerdict::Fail
        ]
    );
}

async fn with_tools(tools: Vec<Arc<dyn Tool>>) -> Arc<ExecutorContext> {
    let ctx = make_test_context().await;
    ctx.tools.write().await.extend(tools);
    ctx
}

fn result_of(tool: &str, value: Value) -> ExecutionResult {
    ExecutionResult {
        step_id: "s".into(),
        parts: vec![Part::ToolResult(ToolResponse::direct(
            "c-1".into(),
            tool.into(),
            value,
        ))],
        status: ExecutionStatus::Success,
        reason: None,
        timestamp: 1,
    }
}

async fn stored_data(ctx: &ExecutorContext) -> Value {
    let entries = ctx.get_scratchpad_entries().await.unwrap();
    entries
        .iter()
        .rev()
        .find_map(|e| match &e.entry_type {
            ScratchpadEntryType::Execution(x) => {
                x.execution_result.parts.iter().find_map(|p| match p {
                    Part::ToolResult(r) => r.parts.iter().find_map(|p| match p {
                        Part::Data(d) => Some(d.clone()),
                        _ => None,
                    }),
                    _ => None,
                })
            }
            _ => None,
        })
        .expect("a stored tool result")
}

/// Stored through the run: a declared client tool's result is capped at 16k
/// characters even when the run's budget is far larger, so a page it returns
/// cannot pin more; its answer is kept whole.
#[tokio::test]
async fn a_declared_client_tool_result_is_capped_at_16k() {
    let ctx = with_tools(vec![arc(client_tool(
        "confirm_plan",
        Some(ClientPersonWait::Approval),
    ))])
    .await;
    // 50k tokens: a quarter of a 200k window (200k chars).
    ctx.set_tool_result_token_budget(50_000).await;
    assert!(ctx.preserved_tool_names().await.contains("confirm_plan"));

    let answer = json!({"approved": true, "plan": "p".repeat(6_000)});
    ctx.store_execution_result(&result_of("confirm_plan", answer.clone()))
        .await
        .unwrap();
    assert_eq!(stored_data(&ctx).await, answer, "the answer is kept whole");

    ctx.store_execution_result(&result_of(
        "confirm_plan",
        json!({"page": "x".repeat(60_000)}),
    ))
    .await
    .unwrap();
    let capped = stored_data(&ctx).await;
    assert_eq!(capped["truncated"], json!(true), "a 60k page is cut");
    assert!(
        capped["preview"].as_str().unwrap().chars().count()
            <= CompactLimits::CLIENT_PERSON_MAX_CHARS + 100
    );

    // The same page from an ordinary tool follows the (larger) budget.
    ctx.store_execution_result(&result_of("fetch", json!({"page": "x".repeat(60_000)})))
        .await
        .unwrap();
    assert!(stored_data(&ctx).await.get("truncated").is_none());
}

/// An undeclared client tool named `approval` is not preserved: its result
/// follows the budget like any tool's, and compaction does not pin it.
#[tokio::test]
async fn an_undeclared_client_tool_named_approval_is_not_preserved() {
    let ctx = with_tools(vec![arc(client_tool("approval", None))]).await;
    ctx.set_tool_result_token_budget(1_000).await;
    assert!(ctx.preserved_tool_names().await.is_empty());
    ctx.store_execution_result(&result_of(
        "approval",
        json!({"approved": true, "note": "n".repeat(10_000)}),
    ))
    .await
    .unwrap();
    let stored = stored_data(&ctx).await;
    assert_eq!(
        stored["truncated"],
        json!(true),
        "cut at the 4k-char budget"
    );
}

/// The declaration survives a durable resume: the stored run inputs keep it,
/// and the resumed segment's tool is still a declared person tool.
#[tokio::test]
async fn the_declaration_survives_a_resume() {
    let orch = make_test_context().await.orchestrator.clone().unwrap();
    let ctx = ExecutorContext {
        dynamic_tools: Some(Arc::new(tokio::sync::RwLock::new(vec![
            arc(client_tool(
                "confirm_plan",
                Some(ClientPersonWait::Approval),
            )),
            arc(client_tool("pick", None)),
        ]))),
        ..Default::default()
    };
    let inputs = crate::durable::run_inputs_from_context(&ctx, None, false).await;
    let by_name = |n: &str| {
        inputs
            .external_tools
            .iter()
            .find(|t| t.name == n)
            .unwrap()
            .waits_on_person
    };
    assert_eq!(by_name("confirm_plan"), Some(ClientPersonWait::Approval));
    assert_eq!(by_name("pick"), None);
    // Stored as JSON and read back.
    let inputs: distri_types::RunInputs =
        serde_json::from_value(serde_json::to_value(&inputs).unwrap()).unwrap();
    let resumed = crate::durable::context_from_inputs(orch, "t-1", &inputs);
    let tools = resumed.dynamic_tools.unwrap().read().await.clone();
    let names = preserved_tool_names(&tools);
    assert!(names.contains("confirm_plan"));
    assert!(!names.contains("pick"));
}

/// A tool sent undeclared on one turn and declared on a later turn of the
/// same task: its old entry was stored under the run's (larger) budget, but
/// compaction pins at most 16k of it.
#[tokio::test]
async fn a_later_declaration_pins_at_most_16k_of_an_old_entry() {
    use crate::agent::context_size_manager::{preserved_part, ContextSizeManager};

    let ctx = with_tools(vec![arc(client_tool("confirm_plan", None))]).await;
    ctx.set_tool_result_token_budget(50_000).await;
    ctx.store_execution_result(&result_of(
        "confirm_plan",
        json!({"page": "x".repeat(120_000)}),
    ))
    .await
    .unwrap();
    assert!(
        stored_data(&ctx).await.get("truncated").is_none(),
        "stored whole while undeclared"
    );

    // A later turn declares it.
    {
        let mut tools = ctx.tools.write().await;
        tools.clear();
        tools.push(arc(client_tool(
            "confirm_plan",
            Some(ClientPersonWait::Approval),
        )));
    }
    let preserved = ctx.preserved_tools().await;
    assert_eq!(
        preserved.get("confirm_plan"),
        Some(&PersonTool::DeclaredClient)
    );
    for i in 0..6 {
        ctx.store_execution_result(&result_of("fetch", json!({"n": i})))
            .await
            .unwrap();
    }
    let entries = ctx.get_scratchpad_entries().await.unwrap();
    let pin_size = |e: &distri_types::ScratchpadEntry| match &e.entry_type {
        ScratchpadEntryType::Execution(x) => x
            .execution_result
            .parts
            .iter()
            .filter_map(|p| match p {
                Part::ToolResult(r) if r.tool_name == "confirm_plan" => {
                    Some(serde_json::to_string(&r.parts).unwrap().len())
                }
                _ => None,
            })
            .sum::<usize>(),
        _ => 0,
    };
    let old = entries.iter().find(|e| pin_size(e) > 0).unwrap();
    assert!(pin_size(old) > 120_000);
    let pinned = preserved_part(old, &preserved).unwrap();
    assert!(pin_size(&pinned) <= CompactLimits::CLIENT_PERSON_MAX_CHARS + 500);

    // Through trimming: a 20k-token scratchpad, too small for the old entry
    // (~30k tokens), keeps only its capped pin (~4k tokens, within the 5k
    // pin budget).
    let trimmed = ContextSizeManager::with_max_tokens(20_000)
        .with_preserved_tools(preserved)
        .trim_scratchpad_entries(&entries);
    let kept: usize = trimmed.iter().map(pin_size).sum();
    assert!(kept > 0, "the declared answer is kept");
    assert!(
        kept <= CompactLimits::CLIENT_PERSON_MAX_CHARS + 500,
        "{kept}"
    );
}
