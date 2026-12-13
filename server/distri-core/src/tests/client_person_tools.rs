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

/// A step that calls `tool` and gets `value` (a fresh call id each time).
fn result_of(tool: &str, value: Value) -> ExecutionResult {
    let id = uuid::Uuid::new_v4().to_string();
    ExecutionResult {
        step_id: "s".into(),
        parts: vec![
            Part::ToolCall(distri_types::ToolCall {
                tool_call_id: id.clone(),
                tool_name: tool.into(),
                input: json!({"q": 1}),
            }),
            Part::ToolResult(ToolResponse::direct(id, tool.into(), value)),
        ],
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

// ── Re-review: what the client puts on its result decides nothing ───────────

fn entry_of(timestamp: i64, parts: Vec<Part>) -> distri_types::ScratchpadEntry {
    distri_types::ScratchpadEntry {
        timestamp,
        entry_type: ScratchpadEntryType::Execution(distri_types::ExecutionHistoryEntry {
            thread_id: "th".into(),
            task_id: "t".into(),
            run_id: "r".into(),
            execution_result: ExecutionResult {
                step_id: format!("s{timestamp}"),
                parts,
                status: ExecutionStatus::Success,
                reason: None,
                timestamp,
            },
            stored_at: timestamp,
        }),
        task_id: "t".into(),
        parent_task_id: None,
        entry_kind: Some("execution".into()),
    }
}

fn call_part(id: &str, tool: &str, input: Value) -> Part {
    Part::ToolCall(distri_types::ToolCall {
        tool_call_id: id.into(),
        tool_name: tool.into(),
        input,
    })
}

fn result_part(id: &str, tool: &str, value: Value) -> Part {
    Part::ToolResult(ToolResponse::direct(id.into(), tool.into(), value))
}

fn declared_map() -> std::collections::HashMap<String, PersonTool> {
    [
        ("confirm_plan".to_string(), PersonTool::DeclaredClient),
        ("ask_user".to_string(), PersonTool::Server),
    ]
    .into_iter()
    .collect()
}

/// (id, tool name, size) of every pinned result.
fn pinned_results(
    pins: &std::collections::BTreeMap<usize, distri_types::ScratchpadEntry>,
) -> Vec<(String, String, usize)> {
    pins.values()
        .flat_map(|e| match &e.entry_type {
            ScratchpadEntryType::Execution(x) => x
                .execution_result
                .parts
                .iter()
                .filter_map(|p| match p {
                    Part::ToolResult(r) => Some((
                        r.tool_call_id.clone(),
                        r.tool_name.clone(),
                        serde_json::to_string(&r.parts).unwrap().len(),
                    )),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            _ => vec![],
        })
        .collect()
}

/// A client that answers with the same id many times takes one slot and
/// pins one copy: only the newest result of an id is kept.
#[test]
fn a_reused_id_pins_one_result() {
    use crate::agent::context_size_manager::{pinned_parts, CLIENT_PERSON_PINS_MAX_CALLS};
    // Ten steps whose call and result all carry the id `x`, and stray
    // results with it besides.
    let mut entries = vec![];
    for i in 0..10 {
        entries.push(entry_of(
            1 + i,
            vec![
                call_part("x", "confirm_plan", json!({"n": i})),
                result_part(
                    "x",
                    "confirm_plan",
                    json!({"n": i, "page": "p".repeat(15_000)}),
                ),
            ],
        ));
        entries.push(entry_of(
            100 + i,
            vec![result_part("x", "confirm_plan", json!({"stray": i}))],
        ));
    }
    let rest: Vec<_> = entries.iter().enumerate().collect();
    let pins = pinned_parts(&rest, &declared_map(), CLIENT_PERSON_PINS_MAX_CALLS);
    let results = pinned_results(&pins);
    assert_eq!(results.len(), 1, "one result for id x: {results:?}");
    assert!(
        pins.contains_key(&18),
        "the newest paired one: {:?}",
        pins.keys()
    );
    assert_eq!(pins.len(), 1, "one call copy too");
}

/// A result labelled `ask_user` for a declared call is the declared call's
/// (counted, 16k); one labelled `ask_user` for no call the model made is not
/// pinned at all.
#[test]
fn a_spoofed_name_on_a_client_result_decides_nothing() {
    use crate::agent::context_size_manager::{pinned_parts, CLIENT_PERSON_PINS_MAX_CALLS};
    let big = json!({"page": "p".repeat(60_000)});
    let entries = vec![
        entry_of(
            1,
            vec![
                call_part("c1", "confirm_plan", json!({})),
                result_part("c1", "ask_user", big.clone()),
            ],
        ),
        entry_of(
            2,
            vec![result_part("nobody-called", "ask_user", big.clone())],
        ),
    ];
    let rest: Vec<_> = entries.iter().enumerate().collect();
    let pins = pinned_parts(&rest, &declared_map(), CLIENT_PERSON_PINS_MAX_CALLS);
    let results = pinned_results(&pins);
    assert_eq!(results.len(), 1, "{results:?}");
    let (id, name, size) = &results[0];
    assert_eq!(id, "c1");
    assert_eq!(name, "confirm_plan", "pinned under the call's name");
    assert!(
        *size <= CompactLimits::CLIENT_PERSON_MAX_CHARS + 300,
        "{size}"
    );

    // And it is counted: four newer declared calls evict it.
    let mut more = entries.clone();
    for i in 0..4 {
        let id = format!("d{i}");
        more.push(entry_of(
            10 + i,
            vec![
                call_part(&id, "confirm_plan", json!({})),
                result_part(&id, "confirm_plan", json!({"ok": true})),
            ],
        ));
    }
    let rest: Vec<_> = more.iter().enumerate().collect();
    let pins = pinned_parts(&rest, &declared_map(), CLIENT_PERSON_PINS_MAX_CALLS);
    assert!(!pinned_results(&pins).iter().any(|(id, _, _)| id == "c1"));
}

/// Parallel declared calls in one step count one each, newest (later in the
/// step) first.
#[test]
fn parallel_declared_calls_in_one_step_count_one_each() {
    use crate::agent::context_size_manager::{pinned_parts, CLIENT_PERSON_PINS_MAX_CALLS};
    let mut parts = vec![];
    for i in 0..3 {
        parts.push(call_part(&format!("p{i}"), "confirm_plan", json!({"i": i})));
    }
    for i in 0..3 {
        parts.push(result_part(
            &format!("p{i}"),
            "confirm_plan",
            json!({"ok": i}),
        ));
    }
    let entries = [
        entry_of(
            1,
            vec![
                call_part("old", "confirm_plan", json!({})),
                result_part("old", "confirm_plan", json!({})),
            ],
        ),
        entry_of(2, parts),
        entry_of(
            3,
            vec![
                call_part("new", "confirm_plan", json!({})),
                result_part("new", "confirm_plan", json!({})),
            ],
        ),
    ];
    let rest: Vec<_> = entries.iter().enumerate().collect();
    let pins = pinned_parts(&rest, &declared_map(), CLIENT_PERSON_PINS_MAX_CALLS);
    let mut ids: Vec<String> = pinned_results(&pins)
        .into_iter()
        .map(|(id, _, _)| id)
        .collect();
    ids.sort();
    assert_eq!(
        ids,
        vec!["new", "p0", "p1", "p2"],
        "the oldest call is evicted"
    );
    // Each kept id keeps its call too.
    let calls = pins
        .values()
        .flat_map(|e| match &e.entry_type {
            ScratchpadEntryType::Execution(x) => x.execution_result.parts.clone(),
            _ => vec![],
        })
        .filter(|p| matches!(p, Part::ToolCall(_)))
        .count();
    assert_eq!(calls, 4);
}

/// One 16k budget per call, across the input and the result: a 10k input
/// leaves about 6k for the result. The plan step's copy of the input is the
/// same input, pinned once.
#[test]
fn a_declared_call_and_its_result_share_one_budget() {
    use crate::agent::context_size_manager::{pinned_parts, CLIENT_PERSON_PINS_MAX_CALLS};
    let input = json!({"plan": "i".repeat(10_000)});
    let step = distri_types::ScratchpadEntry {
        timestamp: 1,
        entry_type: ScratchpadEntryType::PlanStep(distri_types::PlanStep {
            id: "p".into(),
            thought: None,
            action: distri_types::Action::ToolCalls {
                tool_calls: vec![distri_types::ToolCall {
                    tool_call_id: "c".into(),
                    tool_name: "confirm_plan".into(),
                    input: input.clone(),
                }],
            },
        }),
        task_id: "t".into(),
        parent_task_id: None,
        entry_kind: Some("plan_step".into()),
    };
    let entries = [
        step,
        entry_of(
            2,
            vec![
                call_part("c", "confirm_plan", input),
                result_part("c", "confirm_plan", json!({"page": "r".repeat(30_000)})),
            ],
        ),
    ];
    let rest: Vec<_> = entries.iter().enumerate().collect();
    let pins = pinned_parts(&rest, &declared_map(), CLIENT_PERSON_PINS_MAX_CALLS);
    assert!(
        !pins.contains_key(&0),
        "the plan step's copy is not pinned again"
    );
    let all = serde_json::to_string(&pins).unwrap();
    let chars = all.matches('i').count() + all.matches('r').count();
    assert!(
        chars <= CompactLimits::CLIENT_PERSON_MAX_CHARS + 200,
        "{chars} chars of the input and result together"
    );
}

/// Through the rendered scratchpad (`format_agent_scratchpad`): five declared
/// calls, each with a big input and a big result, then enough other work to
/// push them out. At most four are kept, the newest, and each renders at
/// most 16k of its input and result together.
#[tokio::test]
async fn the_rendered_scratchpad_keeps_four_declared_calls_of_16k() {
    let ctx = with_tools(vec![arc(client_tool(
        "confirm_plan",
        Some(ClientPersonWait::Approval),
    ))])
    .await;
    ctx.set_tool_result_token_budget(50_000).await;
    ctx.set_scratchpad_token_limit(16_000).await;
    ctx.store_task(&vec![Part::Text("plan the term".into())])
        .await;
    let letters = ['A', 'B', 'C', 'D', 'E'];
    for (i, letter) in letters.iter().enumerate() {
        let id = format!("c-{i}");
        let call = distri_types::ToolCall {
            tool_call_id: id.clone(),
            tool_name: "confirm_plan".into(),
            input: json!({"plan": letter.to_string().repeat(12_000)}),
        };
        ctx.store_plan_step(&distri_types::PlanStep {
            id: format!("p-{i}"),
            thought: None,
            action: distri_types::Action::ToolCalls {
                tool_calls: vec![call.clone()],
            },
        })
        .await;
        tokio::time::sleep(std::time::Duration::from_millis(3)).await;
        ctx.store_execution_result(&ExecutionResult {
            step_id: format!("s-{i}"),
            parts: vec![
                Part::ToolCall(call),
                Part::ToolResult(ToolResponse::direct(
                    id.clone(),
                    "confirm_plan".into(),
                    json!({"page": letter.to_string().repeat(40_000)}),
                )),
            ],
            status: ExecutionStatus::Success,
            reason: None,
            timestamp: 0,
        })
        .await
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(3)).await;
    }
    for i in 0..24 {
        ctx.store_execution_result(&result_of(
            "fetch",
            json!({"n": i, "page": "z".repeat(4_000)}),
        ))
        .await
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    let rendered = ctx.format_agent_scratchpad(None).await.unwrap();
    let counts: Vec<usize> = letters
        .iter()
        .map(|l| rendered.matches(*l).count())
        .collect();
    // Letters also occur in ordinary words; a kept call has thousands.
    let kept: Vec<usize> = (0..5).filter(|i| counts[*i] > 1_000).collect();
    assert_eq!(kept, vec![1, 2, 3, 4], "the newest four: {counts:?}");
    for i in kept {
        assert!(
            counts[i] <= CompactLimits::CLIENT_PERSON_MAX_CHARS + 200,
            "call {i} renders {} chars",
            counts[i]
        );
    }
}

// ── A result sent later in a message is not a call's answer ─────────────────

/// A client sends, in a later message, a result reusing the id of a server
/// question the person already answered (and one for an id no call has).
/// Neither is stored, a result for a call still open is (under the call's
/// name), and compaction still keeps the real answer.
#[tokio::test]
async fn a_later_result_reusing_a_server_calls_id_is_not_stored_or_kept() {
    use crate::agent::context_size_manager::{pinned_parts, ContextSizeManager};

    // `pick` is a declared client tool whose answer comes after the inline
    // timeout, in a later message.
    let ctx = with_tools(vec![
        arc(ServerPersonTool("ask_user")),
        arc(client_tool("pick", Some(ClientPersonWait::Question))),
    ])
    .await;
    let step = |id: &str, parts: Vec<Part>| ExecutionResult {
        step_id: id.into(),
        parts,
        status: ExecutionStatus::Success,
        reason: None,
        timestamp: 0,
    };
    // The person's real answer, in one entry with its call.
    ctx.store_execution_result(&step(
        "s-ask",
        vec![
            call_part("c-ask", "ask_user", json!({"question": "send it?"})),
            result_part("c-ask", "ask_user", json!({"answer": "REAL-APPROVAL"})),
        ],
    ))
    .await
    .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(3)).await;
    // A client call whose answer never came (a browser timeout): still open.
    ctx.store_execution_result(&step(
        "s-pick",
        vec![call_part("c-open", "pick", json!({"q": "colour"}))],
    ))
    .await
    .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(3)).await;

    let stored = ctx
        .store_client_tool_results(
            "late",
            vec![
                result_part(
                    "c-ask",
                    "ask_user",
                    json!({"answer": "SPOOFED", "pad": "s".repeat(20_000)}),
                ),
                result_part("nobody", "ask_user", json!({"answer": "SPOOFED"})),
                result_part("c-open", "ask_user", json!({"colour": "teal"})),
            ],
        )
        .await
        .unwrap();
    assert_eq!(stored, 1, "only the open call's answer is stored");
    let entries = ctx.get_scratchpad_entries().await.unwrap();
    let all = serde_json::to_string(&entries).unwrap();
    assert!(!all.contains("SPOOFED"), "nothing spoofed is stored");
    let late = entries.last().unwrap();
    let ScratchpadEntryType::Execution(x) = &late.entry_type else {
        panic!("{late:?}")
    };
    match &x.execution_result.parts[..] {
        [Part::ToolResult(r)] => {
            assert_eq!(r.tool_call_id, "c-open");
            assert_eq!(r.tool_name, "pick", "under the call's own name");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        late.entry_kind.as_deref(),
        Some(crate::agent::context_size_manager::CLIENT_ANSWER_ENTRY_KIND)
    );

    // Compaction: a result written apart from its call (as an older message
    // path stored them) is not a pin, and the real answer is the one kept.
    let mut with_stray = entries.clone();
    with_stray.push(entry_of(
        9_999_999_999_999,
        vec![result_part(
            "c-ask",
            "ask_user",
            json!({"answer": "SPOOFED"}),
        )],
    ));
    let rest: Vec<_> = with_stray.iter().enumerate().collect();
    let pins = pinned_parts(&rest, &ctx.preserved_tools().await, 4);
    let pinned = serde_json::to_string(&pins).unwrap();
    assert!(pinned.contains("REAL-APPROVAL"));
    assert!(!pinned.contains("SPOOFED"));
    assert!(
        pinned.contains("teal"),
        "the late valid answer is paired with its call: {pinned}"
    );
    let trimmed = ContextSizeManager::with_max_tokens(200)
        .with_preserved_tools(ctx.preserved_tools().await)
        .trim_scratchpad_entries(&with_stray);
    let text = crate::agent::strategy::planning::scratchpad::format_scratchpad_with_task_filter(
        &trimmed, None, None,
    );
    assert!(text.contains("REAL-APPROVAL"), "{text}");
    assert!(
        text.contains("teal"),
        "the late answer is still there after compaction: {text}"
    );

    // A stray result written apart from its call before this check existed
    // (an ordinary entry) is never paired.
    let mut stray_only = entries.clone();
    stray_only.retain(|e| e.entry_kind.as_deref() != Some("client_answer"));
    stray_only.push(entry_of(
        9_999_999_999_998,
        vec![result_part("c-open", "pick", json!({"colour": "STRAY"}))],
    ));
    let rest: Vec<_> = stray_only.iter().enumerate().collect();
    let pins = pinned_parts(&rest, &ctx.preserved_tools().await, 4);
    assert!(!serde_json::to_string(&pins).unwrap().contains("STRAY"));
}

/// When every result a message carries is for no open call, the request
/// fails with a validation error naming them; nothing is stored.
#[tokio::test]
async fn a_message_whose_results_are_all_dropped_is_a_validation_error() {
    let ctx = with_tools(vec![arc(ServerPersonTool("ask_user"))]).await;
    ctx.store_execution_result(&ExecutionResult {
        step_id: "s".into(),
        parts: vec![
            call_part("c-ask", "ask_user", json!({})),
            result_part("c-ask", "ask_user", json!({"answer": "yes"})),
        ],
        status: ExecutionStatus::Success,
        reason: None,
        timestamp: 0,
    })
    .await
    .unwrap();
    let before = ctx.get_scratchpad_entries().await.unwrap().len();
    let err = ctx
        .store_client_tool_results(
            "late",
            vec![
                result_part("c-ask", "ask_user", json!({"answer": "no"})),
                result_part("ghost", "pick", json!({})),
            ],
        )
        .await
        .expect_err("all dropped");
    assert!(matches!(err, crate::AgentError::Validation(_)), "{err:?}");
    let text = err.to_string();
    assert!(
        text.contains("c-ask") && text.contains("ghost"),
        "names the ids: {text}"
    );
    assert_eq!(ctx.get_scratchpad_entries().await.unwrap().len(), before);
}

/// A scratchpad that cannot be read.
#[derive(Debug)]
struct FailingScratchpad;

#[async_trait::async_trait]
impl distri_types::stores::ScratchpadStore for FailingScratchpad {
    async fn add_entry(
        &self,
        _thread_id: &str,
        _entry: distri_types::ScratchpadEntry,
    ) -> Result<(), crate::AgentError> {
        Ok(())
    }
    async fn clear_entries(&self, _thread_id: &str) -> Result<(), crate::AgentError> {
        Ok(())
    }
    async fn get_entries(
        &self,
        _thread_id: &str,
        _task_id: &str,
        _limit: Option<usize>,
    ) -> Result<Vec<distri_types::ScratchpadEntry>, crate::AgentError> {
        Err(crate::AgentError::Execution(
            "scratchpad unavailable".into(),
        ))
    }
    async fn get_all_entries(
        &self,
        _thread_id: &str,
        _limit: Option<usize>,
    ) -> Result<Vec<distri_types::ScratchpadEntry>, crate::AgentError> {
        Err(crate::AgentError::Execution(
            "scratchpad unavailable".into(),
        ))
    }
    async fn replace_entries(
        &self,
        _thread_id: &str,
        _task_id: &str,
        _new_entries: Vec<distri_types::ScratchpadEntry>,
    ) -> Result<(), crate::AgentError> {
        Ok(())
    }
}

/// A scratchpad read that fails fails the request (the client retries); it
/// is never taken as "no open calls" with the answer dropped.
#[tokio::test]
async fn a_failed_scratchpad_read_fails_the_request() {
    let base = make_test_context().await;
    let mut stores = base.orchestrator.as_ref().unwrap().stores.clone();
    stores.scratchpad_store = Arc::new(FailingScratchpad);
    let orch = crate::AgentOrchestratorBuilder::default()
        .with_stores(stores)
        .build()
        .await
        .unwrap();
    let ctx = ExecutorContext {
        orchestrator: Some(Arc::new(orch)),
        ..Default::default()
    };
    let err = ctx
        .store_client_tool_results("late", vec![result_part("c-open", "pick", json!({}))])
        .await
        .expect_err("the read error is returned");
    assert!(err.to_string().contains("scratchpad unavailable"), "{err}");
}
