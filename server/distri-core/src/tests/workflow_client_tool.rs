//! A workflow's `client_tool` step (T6372, design N1/N2):
//!
//! - it parks the run with a `client_tool` pending call (`request: {tool, input, waits_on_person,
//!   background, audience, notify_at}`) and a 72 h deadline by default;
//! - a client's result completes the step and the run continues (first writer wins);
//! - the audience defaults to `members` for a webhook start and `owner` for a person's start;
//! - at the deadline `then` passes the call on (`{to}`), fails the run, or skips with a value;
//! - the host's check (`CallAccess`) is asked before a claim, an answer or a completion, and a
//!   refusal reads as an unknown call.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::Utc;
use distri_types::configuration::{AgentConfig, WorkflowAgentDefinition};
use distri_types::workflow_ops::{StepOp, StepOpError, StepOpRequest};
use distri_types::{
    AudienceEntry, CallAccess, CallAction, ClientClaimOutcome, Message, MessageRole, Part,
    PendingCall, PendingCallKind, PendingStatus, TaskStatus, ToolResponse,
};
use distri_workflow::{InMemoryWorkflowStore, PauseReason, WorkflowStore};
use serde_json::json;

use crate::agent::workflow_ops::pause_task_key;
use crate::agent::ExecutorContext;
use crate::durable::{AnswerError, CompleteToolError, CompleteToolOutcome, PendingAnswer};
use crate::tests::helpers::test_store_config;
use crate::{AgentOrchestrator, AgentOrchestratorBuilder};

const WS: &str = "ws-wf-client-tool";

/// A check that records what it was asked and answers `allow`.
struct RecordingAccess {
    allow: bool,
    asked: Mutex<Vec<(String, CallAction)>>,
}

#[async_trait::async_trait]
impl CallAccess for RecordingAccess {
    async fn may_act(&self, call: &PendingCall, action: CallAction) -> bool {
        self.asked.lock().unwrap().push((call.id.clone(), action));
        self.allow
    }
}

struct Harness {
    orch: Arc<AgentOrchestrator>,
    store: Arc<InMemoryWorkflowStore>,
    access: Arc<RecordingAccess>,
}

async fn harness_with(allow: bool) -> Harness {
    let store = Arc::new(InMemoryWorkflowStore::new());
    let access = Arc::new(RecordingAccess {
        allow,
        asked: Mutex::new(vec![]),
    });
    let orch = Arc::new(
        AgentOrchestratorBuilder::default()
            .with_store_config(test_store_config())
            .with_workflow_store(store.clone())
            .with_call_access(access.clone())
            .build()
            .await
            .unwrap(),
    );
    Harness {
        orch,
        store,
        access,
    }
}

async fn harness() -> Harness {
    harness_with(true).await
}

async fn register(orch: &Arc<AgentOrchestrator>, name: &str, definition: serde_json::Value) {
    let def = WorkflowAgentDefinition {
        name: name.to_string(),
        description: "test".into(),
        version: "0.1.0".into(),
        definition,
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

/// A run a person starts: the host sets no `trigger_kind`.
async fn run(orch: &Arc<AgentOrchestrator>, name: &str, input: serde_json::Value) -> String {
    run_with(orch, name, input, None).await
}

/// A run the host's webhook dispatcher starts (`trigger_kind = "webhook"`).
async fn run_hooked(orch: &Arc<AgentOrchestrator>, name: &str, input: serde_json::Value) -> String {
    run_with(orch, name, input, Some("webhook")).await
}

async fn run_with(
    orch: &Arc<AgentOrchestrator>,
    name: &str,
    input: serde_json::Value,
    trigger_kind: Option<&str>,
) -> String {
    let mut ctx = ExecutorContext::default();
    ctx.trigger_kind = trigger_kind.map(str::to_string);
    ctx.orchestrator = Some(orch.clone());
    ctx.stores = Some(orch.stores.clone());
    ctx.agent_id = name.to_string();
    ctx.workspace_id = Some(WS.into());
    ctx.user_id = "u-owner".into();
    ctx.task_id = uuid::Uuid::new_v4().to_string();
    ctx.thread_id = uuid::Uuid::new_v4().to_string();
    ctx.run_id = uuid::Uuid::new_v4().to_string();
    let task_id = ctx.task_id.clone();
    let msg = Message {
        role: MessageRole::User,
        parts: vec![Part::Text(input.to_string())],
        ..Default::default()
    };
    orch.execute(name, msg, Arc::new(ctx), None)
        .await
        .expect("workflow runs");
    task_id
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

async fn wait_for(orch: &Arc<AgentOrchestrator>, task_id: &str, want: TaskStatus) {
    for _ in 0..200 {
        if status(orch, task_id).await == want {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!(
        "run {task_id} never reached {want:?}; it is {:?}",
        status(orch, task_id).await
    );
}

/// The run's one open pause call.
async fn open_call(h: &Harness, task: &str) -> PendingCall {
    let calls = h
        .orch
        .workflow_pending_calls
        .list_pending(&pause_task_key(task))
        .await
        .unwrap();
    assert_eq!(calls.len(), 1, "one open call: {calls:?}");
    calls.into_iter().next().unwrap()
}

/// `look` asks the client to look the customer up; `after` keeps what it found.
fn desk(look: serde_json::Value) -> serde_json::Value {
    let mut kind = json!({"type": "client_tool", "tool": "lookup_customer",
                          "input": {"email": "{input.email}"}});
    if let (Some(k), Some(extra)) = (kind.as_object_mut(), look.as_object()) {
        for (key, v) in extra {
            k.insert(key.clone(), v.clone());
        }
    }
    json!({
        "id": "desk",
        "steps": [
            {"id": "look", "label": "Look up", "kind": kind},
            {"id": "after", "label": "After", "depends_on": ["look"],
             "kind": {"type": "set_state", "values": {"customer": "{steps.look.name}"}}}
        ]
    })
}

fn webhook_input(email: &str) -> serde_json::Value {
    json!({"_trigger": {"kind": "webhook", "detail": "tickets"}, "email": email})
}

fn result(call: &PendingCall, value: serde_json::Value) -> ToolResponse {
    ToolResponse::direct(
        call.id.clone(),
        call.tool_name.clone().unwrap_or_default(),
        value,
    )
}

// ── parks ───────────────────────────────────────────────────────────────────

#[tokio::test]
async fn client_tool_step_parks_with_a_client_tool_call() {
    let h = harness().await;
    register(&h.orch, "desk", desk(json!({"to": ["group:support"]}))).await;
    let before = Utc::now();
    let task = run_hooked(&h.orch, "desk", webhook_input("ada@example.com")).await;

    assert_eq!(status(&h.orch, &task).await, TaskStatus::InputRequired);
    let pause = h
        .store
        .get_run(&task)
        .await
        .unwrap()
        .unwrap()
        .paused
        .unwrap();
    assert_eq!(pause.step_id, "look");
    assert_eq!(pause.reason, PauseReason::ClientTool);

    let call = open_call(&h, &task).await;
    assert_eq!(call.id, pause.pending_call_id);
    assert_eq!(call.kind, PendingCallKind::ClientTool);
    assert_eq!(call.tool_name.as_deref(), Some("lookup_customer"));
    assert_eq!(call.workflow_run_task_id(), Some(task.as_str()));
    assert_eq!(call.request["tool"], "lookup_customer");
    assert_eq!(call.request["input"], json!({"email": "ada@example.com"}));
    assert_eq!(call.request["background"], true);
    assert!(call.request["waits_on_person"].is_null());
    assert_eq!(
        call.audience(),
        vec![AudienceEntry::Group("support".into())]
    );
    assert!(call.escalation().is_none());

    // Told after 5 minutes; expires after 72 hours (no step or run deadline).
    let notify = call.notify_at().expect("notify_at");
    assert!(notify >= before + chrono::Duration::seconds(299));
    assert!(notify <= Utc::now() + chrono::Duration::seconds(301));
    let deadline = call.deadline_at().expect("a deadline");
    assert!(deadline >= before + chrono::Duration::hours(72) - chrono::Duration::seconds(1));
    assert!(deadline <= Utc::now() + chrono::Duration::hours(72) + chrono::Duration::seconds(1));
    // Nothing after the waiting step ran.
    assert!(h.store.get_step(&task, "after").await.unwrap().is_none());
}

#[tokio::test]
async fn the_step_or_the_run_sets_the_deadline() {
    let h = harness().await;
    register(&h.orch, "step", desk(json!({"deadline_secs": 600}))).await;
    let mut def = desk(json!({}));
    def["pause_deadline"] = json!({"after_secs": 3600, "then": "fail"});
    register(&h.orch, "run", def).await;

    let now = Utc::now();
    let t1 = run_hooked(&h.orch, "step", webhook_input("a@x")).await;
    let d1 = open_call(&h, &t1).await.deadline_at().unwrap();
    assert!((d1 - now).num_seconds() >= 599 && (d1 - now).num_seconds() <= 610);
    let t2 = run_hooked(&h.orch, "run", webhook_input("a@x")).await;
    let d2 = open_call(&h, &t2).await.deadline_at().unwrap();
    assert!((d2 - now).num_seconds() >= 3599 && (d2 - now).num_seconds() <= 3610);
}

// ── resumes ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn the_clients_result_completes_the_step_and_the_run_continues() {
    let h = harness().await;
    register(&h.orch, "desk", desk(json!({}))).await;
    let task = run_hooked(&h.orch, "desk", webhook_input("ada@example.com")).await;
    let call = open_call(&h, &task).await;

    let done = h
        .orch
        .clone()
        .complete_tool_call(&call.id, result(&call, json!({"name": "Ada"})))
        .await
        .unwrap();
    assert_eq!(done, CompleteToolOutcome::Completed);
    wait_for(&h.orch, &task, TaskStatus::Completed).await;

    let look = h.store.get_step(&task, "look").await.unwrap().unwrap();
    assert_eq!(look.status, TaskStatus::Completed);
    assert_eq!(look.result, Some(json!({"name": "Ada"})));
    let after = h.store.get_step(&task, "after").await.unwrap().unwrap();
    assert_eq!(after.status, TaskStatus::Completed);
    let closed = h
        .orch
        .workflow_pending_calls
        .get(&call.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(closed.status, PendingStatus::Completed);
    assert!(h
        .access
        .asked
        .lock()
        .unwrap()
        .contains(&(call.id.clone(), CallAction::Complete)));

    // The same result again is a duplicate; a different one is refused.
    let again = h
        .orch
        .clone()
        .complete_tool_call(&call.id, result(&call, json!({"name": "Ada"})))
        .await
        .unwrap();
    assert_eq!(again, CompleteToolOutcome::Duplicate);
    let other = h
        .orch
        .clone()
        .complete_tool_call(&call.id, result(&call, json!({"name": "Bob"})))
        .await;
    assert!(
        matches!(other, Err(CompleteToolError::Conflict(_))),
        "{other:?}"
    );
}

#[tokio::test]
async fn a_client_claims_the_call_before_running_it() {
    let h = harness().await;
    register(&h.orch, "desk", desk(json!({}))).await;
    let task = run_hooked(&h.orch, "desk", webhook_input("a@x")).await;
    let call = open_call(&h, &task).await;

    let first = h
        .orch
        .claim_pending_call(&call.id, "tab-1", Duration::from_secs(120))
        .await
        .unwrap();
    assert!(
        matches!(first, ClientClaimOutcome::Claimed { .. }),
        "{first:?}"
    );
    let second = h
        .orch
        .claim_pending_call(&call.id, "tab-2", Duration::from_secs(120))
        .await
        .unwrap();
    assert!(
        matches!(second, ClientClaimOutcome::Held { .. }),
        "{second:?}"
    );
}

#[tokio::test]
async fn a_tool_that_waits_on_a_person_is_answered_like_a_question() {
    let h = harness().await;
    register(
        &h.orch,
        "desk",
        desk(json!({"tool": "ask_agent", "waits_on_person": "question",
                    "input": {"question": "Refund {input.email}?"}})),
    )
    .await;
    let task = run_hooked(&h.orch, "desk", webhook_input("a@x")).await;
    let call = open_call(&h, &task).await;
    assert_eq!(call.request["waits_on_person"], "question");

    let done = h
        .orch
        .clone()
        .answer_pending_call(
            &call.id,
            &PendingAnswer {
                text: Some("yes, refund".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(done, CompleteToolOutcome::Completed);
    wait_for(&h.orch, &task, TaskStatus::Completed).await;
    let look = h.store.get_step(&task, "look").await.unwrap().unwrap();
    assert_eq!(look.result, Some(json!({"text": "yes, refund"})));
}

#[tokio::test]
async fn a_lookup_is_not_answered_as_a_question() {
    let h = harness().await;
    register(&h.orch, "desk", desk(json!({}))).await;
    let task = run_hooked(&h.orch, "desk", webhook_input("a@x")).await;
    let call = open_call(&h, &task).await;
    let r = h
        .orch
        .clone()
        .answer_pending_call(
            &call.id,
            &PendingAnswer {
                text: Some("hi".into()),
                ..Default::default()
            },
        )
        .await;
    assert!(matches!(r, Err(AnswerError::NotAQuestion(..))), "{r:?}");
}

// ── who may answer ─────────────────────────────────────────────────────────

#[tokio::test]
async fn the_default_audience_follows_how_the_run_started() {
    let h = harness().await;
    register(&h.orch, "desk", desk(json!({}))).await;
    let hooked = run_hooked(&h.orch, "desk", webhook_input("a@x")).await;
    assert_eq!(
        open_call(&h, &hooked).await.audience(),
        vec![AudienceEntry::Members]
    );
    let scheduled = run_with(
        &h.orch,
        "desk",
        json!({"_trigger": {"kind": "schedule"}, "email": "a@x"}),
        Some("schedule"),
    )
    .await;
    assert_eq!(
        open_call(&h, &scheduled).await.audience(),
        vec![AudienceEntry::Members]
    );
    let by_hand = run(&h.orch, "desk", json!({"email": "a@x"})).await;
    assert_eq!(
        open_call(&h, &by_hand).await.audience(),
        vec![AudienceEntry::Owner]
    );
}

#[tokio::test]
async fn person_steps_carry_their_audience() {
    let h = harness().await;
    let def = |to: serde_json::Value| {
        let mut kind = json!({"type": "person", "ask": "Refund {input.email}?"});
        if !to.is_null() {
            kind["to"] = to;
        }
        json!({"id": "p", "steps": [{"id": "ask", "label": "Ask", "kind": kind}]})
    };
    register(&h.orch, "old", def(json!("user:u-7"))).await;
    register(&h.orch, "list", def(json!(["group:billing", "role:admin"]))).await;
    register(&h.orch, "none", def(serde_json::Value::Null)).await;

    let t = run_hooked(&h.orch, "old", webhook_input("a@x")).await;
    let c = open_call(&h, &t).await;
    assert_eq!(c.kind, PendingCallKind::WorkflowStep);
    assert_eq!(c.audience(), vec![AudienceEntry::User("u-7".into())]);
    assert!(c.notify_at().is_some());
    let pause = h.store.get_run(&t).await.unwrap().unwrap().paused.unwrap();
    assert_eq!(pause.ask.as_ref().unwrap()["to"], "user:u-7");
    assert!(matches!(
        pause.attached,
        Some(distri_types::workflow_ops::AttachTarget::User { ref user }) if user == "u-7"
    ));

    let t = run_hooked(&h.orch, "list", webhook_input("a@x")).await;
    assert_eq!(
        open_call(&h, &t).await.audience(),
        vec![
            AudienceEntry::Group("billing".into()),
            AudienceEntry::Role("admin".into())
        ]
    );
    let t = run_hooked(&h.orch, "none", webhook_input("a@x")).await;
    assert_eq!(
        open_call(&h, &t).await.audience(),
        vec![AudienceEntry::Members]
    );
    let t = run(&h.orch, "none", json!({"email": "a@x"})).await;
    assert_eq!(
        open_call(&h, &t).await.audience(),
        vec![AudienceEntry::Owner]
    );
}

#[tokio::test]
async fn a_caller_the_host_refuses_sees_no_call() {
    let h = harness_with(false).await;
    register(&h.orch, "desk", desk(json!({}))).await;
    let task = run_hooked(&h.orch, "desk", webhook_input("a@x")).await;
    let call = open_call(&h, &task).await;

    let r = h
        .orch
        .clone()
        .complete_tool_call(&call.id, result(&call, json!({"name": "Eve"})))
        .await;
    assert!(matches!(r, Err(CompleteToolError::NotFound(_))), "{r:?}");
    let r = h
        .orch
        .claim_pending_call(&call.id, "tab", Duration::from_secs(120))
        .await
        .unwrap();
    assert_eq!(r, ClientClaimOutcome::NotFound);
    let r = h
        .orch
        .workflow_step_op(
            &task,
            "look",
            StepOp::Complete,
            StepOpRequest {
                output: Some(json!({"name": "Eve"})),
                ..Default::default()
            },
            "user:eve",
        )
        .await;
    assert!(matches!(r, Err(StepOpError::RunNotFound)), "{r:?}");

    // Nothing moved.
    assert_eq!(status(&h.orch, &task).await, TaskStatus::InputRequired);
    assert_eq!(open_call(&h, &task).await.id, call.id);
    let asked: Vec<CallAction> = h.access.asked.lock().unwrap().iter().map(|a| a.1).collect();
    assert!(asked.contains(&CallAction::Complete));
    assert!(asked.contains(&CallAction::Claim));
    assert!(asked.contains(&CallAction::Answer));
}

#[tokio::test]
async fn a_person_steps_answer_asks_the_host() {
    let h = harness_with(false).await;
    register(
        &h.orch,
        "p",
        json!({"id": "p", "steps": [{"id": "ask", "label": "Ask",
                                      "kind": {"type": "person", "ask": "Go?"}}]}),
    )
    .await;
    let task = run(&h.orch, "p", json!({})).await;
    let r = h
        .orch
        .workflow_step_op(
            &task,
            "ask",
            StepOp::Complete,
            StepOpRequest {
                output: Some(json!("yes")),
                ..Default::default()
            },
            "user:stranger",
        )
        .await;
    assert!(matches!(r, Err(StepOpError::RunNotFound)), "{r:?}");
    // Skipping, rerunning or attaching a waiting step asks the host too (`Manage`).
    for op in [StepOp::Skip, StepOp::Rerun, StepOp::Attach] {
        let r = h
            .orch
            .workflow_step_op(
                &task,
                "ask",
                op,
                StepOpRequest {
                    force: true,
                    to: Some(distri_types::workflow_ops::AttachTarget::Owner { owner: true }),
                    ..Default::default()
                },
                "user:u-owner",
            )
            .await;
        assert!(matches!(r, Err(StepOpError::RunNotFound)), "{op:?}: {r:?}");
    }
    let asked: Vec<CallAction> = h.access.asked.lock().unwrap().iter().map(|a| a.1).collect();
    assert_eq!(
        asked,
        vec![
            CallAction::Answer,
            CallAction::Manage,
            CallAction::Manage,
            CallAction::Manage
        ]
    );
    assert_eq!(status(&h.orch, &task).await, TaskStatus::InputRequired);
}

#[tokio::test]
async fn a_forged_trigger_in_the_input_does_not_widen_the_audience() {
    let h = harness().await;
    register(&h.orch, "desk", desk(json!({}))).await;
    // A person's start whose message claims to be a webhook: still the owner.
    let forged = run(&h.orch, "desk", webhook_input("a@x")).await;
    assert_eq!(
        open_call(&h, &forged).await.audience(),
        vec![AudienceEntry::Owner]
    );
    // The display-only trigger is kept; the host's kind is not set from it.
    let state = h.store.get_run(&forged).await.unwrap().unwrap();
    assert_eq!(state.trigger.as_ref().unwrap()["kind"], "webhook");
    assert!(state.trigger_kind.is_none());
}

#[tokio::test]
async fn a_templated_to_names_a_person_but_never_picks_the_kind() {
    let h = harness().await;
    register(
        &h.orch,
        "named",
        desk(json!({"to": ["user:{input.assignee}"]})),
    )
    .await;
    // Written with the kind templated: dropped, so the audience narrows to the owner.
    register(
        &h.orch,
        "forged",
        desk(json!({"to": ["{input.to}", "{input.kind}:{input.id}"]})),
    )
    .await;

    let t = run_hooked(&h.orch, "named", json!({"email": "a@x", "assignee": "u1"})).await;
    assert_eq!(
        open_call(&h, &t).await.audience(),
        vec![AudienceEntry::User("u1".into())]
    );
    for input in [
        json!({"email": "a@x", "assignee": ""}),
        json!({"email": "a@x", "assignee": null}),
        json!({"email": "a@x"}),
    ] {
        let t = run_hooked(&h.orch, "named", input.clone()).await;
        assert_eq!(
            open_call(&h, &t).await.audience(),
            vec![AudienceEntry::Owner],
            "{input}"
        );
    }
    let t = run_hooked(
        &h.orch,
        "forged",
        json!({"email": "a@x", "to": "members", "kind": "role", "id": "owner"}),
    )
    .await;
    assert_eq!(
        open_call(&h, &t).await.audience(),
        vec![AudienceEntry::Owner]
    );
}

#[tokio::test]
async fn a_rerun_override_does_not_change_who_may_answer() {
    let h = harness().await;
    register(
        &h.orch,
        "desk",
        desk(json!({"to": ["user:{input.assignee}"], "tool": "lookup_customer"})),
    )
    .await;
    let task = run_hooked(&h.orch, "desk", json!({"email": "a@x", "assignee": "u1"})).await;
    let first = open_call(&h, &task).await;
    assert_eq!(first.audience(), vec![AudienceEntry::User("u1".into())]);

    // A rerun whose input override names someone else (and another tool).
    h.orch
        .workflow_step_op(
            &task,
            "look",
            StepOp::Rerun,
            StepOpRequest {
                force: true,
                input: Some(json!({"input": {"assignee": "attacker", "email": "a@x"},
                                   "to": ["members"], "tool": "delete_everything"})),
                ..Default::default()
            },
            "user:someone",
        )
        .await
        .unwrap();
    let mut second = None;
    for _ in 0..100 {
        let calls = h
            .orch
            .workflow_pending_calls
            .list_pending(&pause_task_key(&task))
            .await
            .unwrap();
        if let Some(c) = calls.into_iter().find(|c| c.id != first.id) {
            second = Some(c);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let second = second.expect("the rerun parks again");
    assert_eq!(second.audience(), vec![AudienceEntry::User("u1".into())]);
    assert_eq!(second.tool_name.as_deref(), Some("lookup_customer"));
    assert_eq!(second.request["tool"], "lookup_customer");
    assert!(h
        .access
        .asked
        .lock()
        .unwrap()
        .contains(&(first.id.clone(), CallAction::Manage)));
}

#[tokio::test]
async fn a_step_op_answer_to_a_person_tool_takes_the_approvals_shape() {
    let h = harness().await;
    register(
        &h.orch,
        "desk",
        desk(json!({"tool": "approve_refund", "waits_on_person": "approval"})),
    )
    .await;
    let task = run_hooked(&h.orch, "desk", webhook_input("a@x")).await;
    let op = |output: serde_json::Value| StepOpRequest {
        output: Some(output),
        ..Default::default()
    };
    let r = h
        .orch
        .workflow_step_op(
            &task,
            "look",
            StepOp::Complete,
            op(json!("maybe")),
            "user:u1",
        )
        .await;
    assert!(matches!(r, Err(StepOpError::Invalid(_))), "{r:?}");
    let r = h
        .orch
        .workflow_step_op(
            &task,
            "look",
            StepOp::Complete,
            op(json!({"choice": "x"})),
            "user:u1",
        )
        .await;
    assert!(matches!(r, Err(StepOpError::Invalid(_))), "{r:?}");
    h.orch
        .workflow_step_op(&task, "look", StepOp::Complete, op(json!("yes")), "user:u1")
        .await
        .unwrap();
    wait_for(&h.orch, &task, TaskStatus::Completed).await;
    let look = h.store.get_step(&task, "look").await.unwrap().unwrap();
    // As `/answer` reads it: a yes is an approval (the words are kept).
    assert_eq!(look.result.unwrap()["approved"], true);
}

#[tokio::test]
async fn a_person_tool_completed_by_complete_tool_is_checked_as_an_answer() {
    let h = harness().await;
    register(
        &h.orch,
        "desk",
        desk(json!({"tool": "approve_refund", "waits_on_person": "approval"})),
    )
    .await;
    let task = run_hooked(&h.orch, "desk", webhook_input("a@x")).await;
    let call = open_call(&h, &task).await;
    let done = h
        .orch
        .clone()
        .complete_tool_call(&call.id, result(&call, json!({"approved": true})))
        .await
        .unwrap();
    assert_eq!(done, CompleteToolOutcome::Completed);
    let asked: Vec<CallAction> = h
        .access
        .asked
        .lock()
        .unwrap()
        .iter()
        .filter(|a| a.0 == call.id)
        .map(|a| a.1)
        .collect();
    assert!(asked.contains(&CallAction::Answer), "{asked:?}");
    assert!(!asked.contains(&CallAction::Complete), "{asked:?}");
    wait_for(&h.orch, &task, TaskStatus::Completed).await;
    let look = h.store.get_step(&task, "look").await.unwrap().unwrap();
    assert_eq!(look.result, Some(json!({"approved": true})));
}

// ── deadlines ───────────────────────────────────────────────────────────────

#[tokio::test]
async fn then_to_passes_the_call_on_once_then_the_run_fails() {
    let h = harness().await;
    register(
        &h.orch,
        "desk",
        desk(json!({"to": ["group:support"], "deadline_secs": 60,
                    "then": {"to": ["role:admin"]}})),
    )
    .await;
    let task = run_hooked(&h.orch, "desk", webhook_input("a@x")).await;
    let first = open_call(&h, &task).await;

    assert_eq!(h.orch.tick_workflow_pauses(Utc::now()).await, 0);
    let later = Utc::now() + chrono::Duration::seconds(120);
    assert_eq!(h.orch.tick_workflow_pauses(later).await, 1);

    // Still waiting, on a new call for the new audience.
    assert_eq!(status(&h.orch, &task).await, TaskStatus::InputRequired);
    let second = open_call(&h, &task).await;
    assert_ne!(second.id, first.id);
    assert_eq!(second.kind, PendingCallKind::ClientTool);
    assert_eq!(second.audience(), vec![AudienceEntry::Role("admin".into())]);
    assert_eq!(second.request["input"], first.request["input"]);
    let esc = second.escalation().expect("escalation");
    assert_eq!(esc.from, vec![AudienceEntry::Group("support".into())]);
    assert_eq!(esc.to, vec![AudienceEntry::Role("admin".into())]);
    assert_eq!(esc.previous_call_id, first.id);
    assert!(second.notify_at().unwrap() <= Utc::now());
    let pause = h
        .store
        .get_run(&task)
        .await
        .unwrap()
        .unwrap()
        .paused
        .unwrap();
    assert_eq!(pause.pending_call_id, second.id);
    let span = second.deadline_at().unwrap() - second.created_at;
    assert!((span.num_seconds() - 60).abs() <= 1);

    // The old call is closed: a late result is refused.
    let late = h
        .orch
        .clone()
        .complete_tool_call(&first.id, result(&first, json!({"name": "late"})))
        .await;
    assert!(
        matches!(late, Err(CompleteToolError::Expired(_))),
        "{late:?}"
    );

    // The second deadline is not passed on again: the run fails.
    let much_later = Utc::now() + chrono::Duration::seconds(600);
    assert_eq!(h.orch.tick_workflow_pauses(much_later).await, 1);
    wait_for(&h.orch, &task, TaskStatus::Failed).await;
}

#[tokio::test]
async fn then_to_audience_can_be_answered_after_passing_on() {
    let h = harness().await;
    register(
        &h.orch,
        "desk",
        desk(json!({"deadline_secs": 60, "then": {"to": "owner"}})),
    )
    .await;
    let task = run_hooked(&h.orch, "desk", webhook_input("a@x")).await;
    let later = Utc::now() + chrono::Duration::seconds(120);
    h.orch.tick_workflow_pauses(later).await;
    let second = open_call(&h, &task).await;
    let done = h
        .orch
        .clone()
        .complete_tool_call(&second.id, result(&second, json!({"name": "Ada"})))
        .await
        .unwrap();
    assert_eq!(done, CompleteToolOutcome::Completed);
    wait_for(&h.orch, &task, TaskStatus::Completed).await;
}

#[tokio::test]
async fn then_fail_fails_the_run() {
    let h = harness().await;
    register(
        &h.orch,
        "desk",
        desk(json!({"deadline_secs": 60, "then": "fail"})),
    )
    .await;
    let task = run_hooked(&h.orch, "desk", webhook_input("a@x")).await;
    let later = Utc::now() + chrono::Duration::seconds(120);
    assert_eq!(h.orch.tick_workflow_pauses(later).await, 1);
    wait_for(&h.orch, &task, TaskStatus::Failed).await;
}

#[tokio::test]
async fn then_skip_with_a_value_is_the_steps_output() {
    let h = harness().await;
    register(
        &h.orch,
        "desk",
        desk(json!({"deadline_secs": 60, "then": {"skip": {"name": "unknown"}}})),
    )
    .await;
    let task = run_hooked(&h.orch, "desk", webhook_input("a@x")).await;
    let later = Utc::now() + chrono::Duration::seconds(120);
    assert_eq!(h.orch.tick_workflow_pauses(later).await, 1);
    wait_for(&h.orch, &task, TaskStatus::Completed).await;
    let look = h.store.get_step(&task, "look").await.unwrap().unwrap();
    assert_eq!(look.result, Some(json!({"name": "unknown"})));
    let after = h.store.get_step(&task, "after").await.unwrap().unwrap();
    assert_eq!(after.status, TaskStatus::Completed);
}

#[tokio::test]
async fn a_person_step_then_to_passes_the_question_on() {
    let h = harness().await;
    register(
        &h.orch,
        "p",
        json!({"id": "p", "steps": [{"id": "ask", "label": "Ask",
              "kind": {"type": "person", "ask": "Go?", "to": "group:a", "deadline_secs": 60,
                       "then": {"to": ["user:boss"]}}}]}),
    )
    .await;
    let task = run(&h.orch, "p", json!({})).await;
    let first = open_call(&h, &task).await;
    let later = Utc::now() + chrono::Duration::seconds(120);
    assert_eq!(h.orch.tick_workflow_pauses(later).await, 1);
    let second = open_call(&h, &task).await;
    assert_ne!(second.id, first.id);
    assert_eq!(second.kind, PendingCallKind::WorkflowStep);
    assert_eq!(second.audience(), vec![AudienceEntry::User("boss".into())]);
    let pause = h
        .store
        .get_run(&task)
        .await
        .unwrap()
        .unwrap()
        .paused
        .unwrap();
    assert_eq!(pause.ask.as_ref().unwrap()["to"], "user:boss");
    assert!(matches!(
        pause.attached,
        Some(distri_types::workflow_ops::AttachTarget::User { ref user }) if user == "boss"
    ));
    // The new audience answers it.
    h.orch
        .workflow_step_op(
            &task,
            "ask",
            StepOp::Complete,
            StepOpRequest {
                output: Some(json!("yes")),
                ..Default::default()
            },
            "user:boss",
        )
        .await
        .unwrap();
    wait_for(&h.orch, &task, TaskStatus::Completed).await;
}

#[test]
fn deadline_outcomes() {
    use crate::agent::workflow_ops::{deadline_outcome, DeadlineOutcome};
    use distri_types::{AudienceSpec, DeadlineThen};
    use distri_workflow::PauseDeadlineAction;
    let ctx = json!({"input": {"lead": "u9"}});
    let pass = DeadlineThen::PassOn(AudienceSpec(vec!["user:{input.lead}".into()]));
    assert_eq!(
        deadline_outcome(Some(&pass), None, false, &ctx),
        DeadlineOutcome::PassOn(vec![AudienceEntry::User("u9".into())])
    );
    assert_eq!(
        deadline_outcome(Some(&pass), None, true, &ctx),
        DeadlineOutcome::Fail
    );
    // `then.to` that names no one narrows to the owner, never to everyone.
    let nobody = DeadlineThen::PassOn(AudienceSpec(vec!["user:{input.missing}".into()]));
    assert_eq!(
        deadline_outcome(Some(&nobody), None, false, &ctx),
        DeadlineOutcome::PassOn(vec![AudienceEntry::Owner])
    );
    assert_eq!(
        deadline_outcome(Some(&DeadlineThen::Skip(json!(1))), None, false, &ctx),
        DeadlineOutcome::Skip(Some(json!(1)))
    );
    assert_eq!(
        deadline_outcome(None, Some(PauseDeadlineAction::Skip), false, &ctx),
        DeadlineOutcome::Skip(None)
    );
    assert_eq!(
        deadline_outcome(None, None, false, &ctx),
        DeadlineOutcome::Fail
    );
}

// ── stores that fail ─────────────────────────────────────────────────────────

/// A workflow store whose `set_paused(Some(_))` fails once `fail_pause` is set (a pass-on
/// cannot be recorded); clearing a pause still works.
struct PauseFailingStore {
    inner: Arc<InMemoryWorkflowStore>,
    fail_pause: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl WorkflowStore for PauseFailingStore {
    async fn create_run(
        &self,
        state: distri_workflow::WorkflowExecutionState,
    ) -> anyhow::Result<()> {
        self.inner.create_run(state).await
    }
    async fn get_run(
        &self,
        run_task_id: &str,
    ) -> anyhow::Result<Option<distri_workflow::WorkflowExecutionState>> {
        self.inner.get_run(run_task_id).await
    }
    async fn update_context(
        &self,
        run_task_id: &str,
        context: serde_json::Value,
    ) -> anyhow::Result<()> {
        self.inner.update_context(run_task_id, context).await
    }
    async fn delete_run(&self, run_task_id: &str) -> anyhow::Result<()> {
        self.inner.delete_run(run_task_id).await
    }
    async fn upsert_step(
        &self,
        run_task_id: &str,
        step: distri_workflow::WorkflowStepState,
    ) -> anyhow::Result<()> {
        self.inner.upsert_step(run_task_id, step).await
    }
    async fn get_step(
        &self,
        run_task_id: &str,
        step_id: &str,
    ) -> anyhow::Result<Option<distri_workflow::WorkflowStepState>> {
        self.inner.get_step(run_task_id, step_id).await
    }
    async fn list_steps(
        &self,
        run_task_id: &str,
    ) -> anyhow::Result<Vec<distri_workflow::WorkflowStepState>> {
        self.inner.list_steps(run_task_id).await
    }
    async fn set_paused(
        &self,
        run_task_id: &str,
        paused: Option<distri_workflow::PauseInfo>,
    ) -> anyhow::Result<()> {
        if paused.is_some() && self.fail_pause.load(std::sync::atomic::Ordering::SeqCst) {
            anyhow::bail!("store down");
        }
        self.inner.set_paused(run_task_id, paused).await
    }
    async fn set_pause_requested(&self, run_task_id: &str, requested: bool) -> anyhow::Result<()> {
        self.inner.set_pause_requested(run_task_id, requested).await
    }
    async fn set_run_status(&self, run_task_id: &str, status: &TaskStatus) -> anyhow::Result<()> {
        self.inner.set_run_status(run_task_id, status).await
    }
}

#[tokio::test]
async fn a_pass_on_that_cannot_be_recorded_cancels_the_call_and_fails_the_run() {
    let inner = Arc::new(InMemoryWorkflowStore::new());
    let store = Arc::new(PauseFailingStore {
        inner: inner.clone(),
        fail_pause: std::sync::atomic::AtomicBool::new(false),
    });
    let orch = Arc::new(
        AgentOrchestratorBuilder::default()
            .with_store_config(test_store_config())
            .with_workflow_store(store.clone())
            .build()
            .await
            .unwrap(),
    );
    register(
        &orch,
        "desk",
        desk(json!({"deadline_secs": 60, "then": {"to": ["role:admin"]}})),
    )
    .await;
    let task = run_hooked(&orch, "desk", webhook_input("a@x")).await;
    let first = orch
        .workflow_pending_calls
        .list_pending(&pause_task_key(&task))
        .await
        .unwrap()
        .remove(0);

    store
        .fail_pause
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let later = Utc::now() + chrono::Duration::seconds(120);
    assert_eq!(orch.tick_workflow_pauses(later).await, 1);
    wait_for(&orch, &task, TaskStatus::Failed).await;

    // Nothing is left open: the pass-on's call was canceled, the first one expired.
    let calls = orch
        .workflow_pending_calls
        .list_for_task(&pause_task_key(&task))
        .await
        .unwrap();
    assert!(calls.iter().all(|c| c.status.is_closed()), "{calls:?}");
    let passed_on: Vec<_> = calls.iter().filter(|c| c.id != first.id).collect();
    assert_eq!(passed_on.len(), 1, "{calls:?}");
    assert_eq!(passed_on[0].status, PendingStatus::Canceled);
    let look = inner.get_step(&task, "look").await.unwrap().unwrap();
    assert_eq!(look.status, TaskStatus::Failed);
}

/// A pending-call store that loses the calls named in `hidden` (`get` answers none).
struct HidingCalls {
    inner: Arc<dyn distri_types::PendingCallStore>,
    hidden: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl distri_types::PendingCallStore for HidingCalls {
    async fn create(&self, call: distri_types::NewPendingCall) -> anyhow::Result<()> {
        self.inner.create(call).await
    }
    async fn complete(
        &self,
        id: &str,
        result: distri_types::CallResult,
        by: &str,
    ) -> anyhow::Result<distri_types::CompleteOutcome> {
        self.inner.complete(id, result, by).await
    }
    async fn close(
        &self,
        id: &str,
        status: PendingStatus,
        result: distri_types::CallResult,
    ) -> anyhow::Result<distri_types::CompleteOutcome> {
        self.inner.close(id, status, result).await
    }
    async fn get(&self, id: &str) -> anyhow::Result<Option<PendingCall>> {
        if self.hidden.lock().unwrap().iter().any(|h| h == id) {
            return Ok(None);
        }
        self.inner.get(id).await
    }
    async fn list_pending(&self, task_id: &str) -> anyhow::Result<Vec<PendingCall>> {
        self.inner.list_pending(task_id).await
    }
    async fn list_for_task(&self, task_id: &str) -> anyhow::Result<Vec<PendingCall>> {
        self.inner.list_for_task(task_id).await
    }
    async fn list_pending_for_thread(&self, thread_id: &str) -> anyhow::Result<Vec<PendingCall>> {
        self.inner.list_pending_for_thread(thread_id).await
    }
    async fn list_pending_in_tree(
        &self,
        root_task_id: &str,
        workspace_id: Option<&str>,
        max_depth: u32,
    ) -> anyhow::Result<Vec<PendingCall>> {
        self.inner
            .list_pending_in_tree(root_task_id, workspace_id, max_depth)
            .await
    }
    async fn list_sub_agent_calls_to_reconcile(
        &self,
        limit: usize,
    ) -> anyhow::Result<Vec<PendingCall>> {
        self.inner.list_sub_agent_calls_to_reconcile(limit).await
    }
    async fn expire_due(&self, now: chrono::DateTime<Utc>) -> anyhow::Result<Vec<PendingCall>> {
        self.inner.expire_due(now).await
    }
    async fn cancel_for_task(&self, task_id: &str) -> anyhow::Result<usize> {
        self.inner.cancel_for_task(task_id).await
    }
    async fn claim_client(
        &self,
        id: &str,
        instance: &str,
        lease: Duration,
    ) -> anyhow::Result<ClientClaimOutcome> {
        self.inner.claim_client(id, instance, lease).await
    }
}

#[tokio::test]
async fn a_waiting_step_whose_call_is_missing_refuses_every_op() {
    let store = Arc::new(InMemoryWorkflowStore::new());
    let calls = Arc::new(HidingCalls {
        inner: distri_stores::DurableStores::in_memory().pending_calls,
        hidden: Mutex::new(vec![]),
    });
    let access = Arc::new(RecordingAccess {
        allow: true,
        asked: Mutex::new(vec![]),
    });
    let orch = Arc::new(
        AgentOrchestratorBuilder::default()
            .with_store_config(test_store_config())
            .with_workflow_store(store.clone())
            .with_workflow_pending_calls(calls.clone())
            .with_call_access(access.clone())
            .build()
            .await
            .unwrap(),
    );
    register(
        &orch,
        "p",
        json!({"id": "p", "steps": [{"id": "ask", "label": "Ask",
                                      "kind": {"type": "person", "ask": "Go?"}}]}),
    )
    .await;
    let task = run(&orch, "p", json!({})).await;
    let pause = store.get_run(&task).await.unwrap().unwrap().paused.unwrap();
    calls
        .hidden
        .lock()
        .unwrap()
        .push(pause.pending_call_id.clone());

    for op in [StepOp::Complete, StepOp::Skip, StepOp::Rerun] {
        let r = orch
            .workflow_step_op(
                &task,
                "ask",
                op,
                StepOpRequest {
                    output: Some(json!("yes")),
                    force: true,
                    ..Default::default()
                },
                "user:u-owner",
            )
            .await;
        assert!(matches!(r, Err(StepOpError::RunNotFound)), "{op:?}: {r:?}");
    }
    // Refused without asking the host (there was nothing to ask about), and nothing moved.
    assert!(access.asked.lock().unwrap().is_empty());
    assert_eq!(status(&orch, &task).await, TaskStatus::InputRequired);
}

// ── a person answers, whether or not durable runs are on ────────────────────

/// A host whose current caller is not a person (a run's token, an execute-only key), and
/// which otherwise lets everyone act.
struct KeyCaller;

#[async_trait::async_trait]
impl CallAccess for KeyCaller {
    async fn may_act(&self, _call: &PendingCall, _action: CallAction) -> bool {
        true
    }
    async fn caller_is_person(&self) -> bool {
        false
    }
}

/// With durable runs off (no `ResumeHook`), the host's person check still holds on every
/// way a person-waiting call is answered: complete-tool, `/answer` (and A2A), and a step's
/// `complete` op, for a client tool that waits on a person and for a person step.
#[tokio::test]
async fn a_key_cannot_answer_for_a_person_with_durable_runs_off() {
    let store = Arc::new(InMemoryWorkflowStore::new());
    let orch = Arc::new(
        AgentOrchestratorBuilder::default()
            .with_store_config(test_store_config())
            .with_workflow_store(store.clone())
            .with_call_access(Arc::new(KeyCaller))
            .build()
            .await
            .unwrap(),
    );
    assert!(orch.durable.is_none(), "durable runs are off");
    let h = Harness {
        orch: orch.clone(),
        store,
        access: Arc::new(RecordingAccess {
            allow: true,
            asked: Mutex::new(vec![]),
        }),
    };
    register(
        &orch,
        "desk",
        desk(json!({"tool": "approve_refund", "waits_on_person": "approval"})),
    )
    .await;
    let task = run_hooked(&orch, "desk", webhook_input("a@x")).await;
    let call = open_call(&h, &task).await;

    let r = orch
        .clone()
        .complete_tool_call(&call.id, result(&call, json!({"approved": true})))
        .await;
    assert!(matches!(r, Err(CompleteToolError::NotAPerson(_))), "{r:?}");
    let r = orch
        .clone()
        .answer_pending_call(
            &call.id,
            &PendingAnswer {
                text: Some("yes".into()),
                ..Default::default()
            },
        )
        .await;
    assert!(
        matches!(
            r,
            Err(AnswerError::Complete(CompleteToolError::NotAPerson(_)))
        ),
        "{r:?}"
    );
    let op = StepOpRequest {
        output: Some(json!("yes")),
        ..Default::default()
    };
    let r = orch
        .workflow_step_op(&task, "look", StepOp::Complete, op.clone(), "user:u1")
        .await;
    assert!(matches!(r, Err(StepOpError::NotAPerson)), "{r:?}");
    assert_eq!(status(&orch, &task).await, TaskStatus::InputRequired);

    register(
        &orch,
        "ask",
        json!({"id": "ask", "steps": [
            {"id": "ok", "label": "Ask", "kind": {"type": "person", "ask": "Go?"}}]}),
    )
    .await;
    let asked = run_hooked(&orch, "ask", webhook_input("a@x")).await;
    let r = orch
        .workflow_step_op(&asked, "ok", StepOp::Complete, op, "user:u1")
        .await;
    assert!(matches!(r, Err(StepOpError::NotAPerson)), "{r:?}");
    assert_eq!(status(&orch, &asked).await, TaskStatus::InputRequired);
}
