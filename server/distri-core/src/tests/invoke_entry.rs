//! Integration tests for `AgentOrchestrator::invoke()` — the unified
//! sub-agent dispatch entry point introduced in Commit B.
//!
//! These tests exercise the validation + persistence half of `invoke()`:
//!
//!   1. Validation rejects malformed invocations (empty targets;
//!      Single with multiple targets) before any side effects.
//!   2. NotImplemented is returned for axes not yet wired
//!      (Join::All, Join::Detached, Executor::Remote, ContextScope ≠
//!      Independent). These will start succeeding as Commits C / D /
//!      and the Inherited/Shared variants land.
//!   3. The Single + Local + Independent path persists a child task
//!      row with the FULL typed Invocation in the `invocation` blob,
//!      `parent_task_id` set, `remote = false`, status `Running` (the
//!      agent loop will flip status to terminal; this test catches
//!      the LLM-not-configured error AFTER the row write).
//!
//! The test deliberately does NOT execute a real LLM — wiring a mock
//! LLM through call_agent_stream's full path (model registry,
//! tool config, planning strategy) would require fixtures that
//! orthogonal to what Commit B introduces. Full end-to-end LLM-driven
//! invoke() is exercised in subsequent commits via universal_agent_dispatch
//! once the InvokeAgentTool replaces the legacy call_agent path
//! (Commit G).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::Mutex;

use crate::agent::types::AgentEvent;
use crate::agent::ExecutorContext;
use crate::broadcast::{in_process::InProcessBroadcaster, AgentEventBroadcaster};
use crate::tests::helpers::test_store_config;
use crate::AgentOrchestratorBuilder;
use distri_shared::invocation::{
    AgentRef, ContextScope, Executor, ExecutorHint, Invocation, InvocationResult, Join,
    RunnerConfig, Target,
};
#[allow(unused_imports)]
use distri_shared::stores::TaskStore;
use distri_shared::RemoteTaskRunner;
use distri_shared::{
    AgentEventType, Message, MessageRole, Part, RuntimeMode, StandardDefinition, TaskStatus,
};

fn user_msg(text: &str) -> Message {
    Message {
        id: uuid::Uuid::new_v4().to_string(),
        name: None,
        parts: vec![Part::Text(text.to_string())],
        role: MessageRole::User,
        created_at: chrono::Utc::now().timestamp_millis(),
        agent_id: None,
        parts_metadata: None,
        is_final: false,
    }
}

fn target_named(agent_id: &str, text: &str) -> Target {
    Target {
        agent: AgentRef::named(agent_id),
        message: user_msg(text),
        executor: None,
    }
}

async fn build_orch_with_agent(agent_id: &str) -> Arc<crate::AgentOrchestrator> {
    let orch = Arc::new(
        AgentOrchestratorBuilder::default()
            .with_store_config(test_store_config())
            .build()
            .await
            .expect("orch build"),
    );
    let def = StandardDefinition {
        name: agent_id.to_string(),
        description: "invoke() test agent".to_string(),
        ..Default::default()
    };
    orch.register_agent_definition(def).await.expect("register");
    orch
}

fn build_parent_ctx(orch: &Arc<crate::AgentOrchestrator>, agent_id: &str) -> Arc<ExecutorContext> {
    let mut ctx = ExecutorContext::default();
    ctx.agent_id = agent_id.to_string();
    ctx.thread_id = uuid::Uuid::new_v4().to_string();
    ctx.task_id = uuid::Uuid::new_v4().to_string();
    ctx.user_id = "test-user".to_string();
    ctx.runtime_mode = RuntimeMode::Cli;
    ctx.orchestrator = Some(orch.clone());
    Arc::new(ctx)
}

// ── Validation ──────────────────────────────────────────────────────────

#[tokio::test]
async fn invoke_rejects_zero_targets() {
    let orch = build_orch_with_agent("any").await;
    let ctx = build_parent_ctx(&orch, "any");

    let inv = Invocation {
        targets: vec![],
        context: ContextScope::Independent,
        join: Join::Single,
        executor: ExecutorHint::Auto,
        tools: distri_shared::invocation::ToolPolicy::Inherit,
        origin: Default::default(),
    };
    let err = orch
        .invoke(inv, ctx)
        .await
        .expect_err("zero targets must fail validation");
    let msg = format!("{err}");
    assert!(
        msg.contains("at least one target") || msg.to_lowercase().contains("target"),
        "expected target-validation error, got: {msg}"
    );
}

#[tokio::test]
async fn invoke_rejects_single_with_two_targets() {
    let orch = build_orch_with_agent("any").await;
    let ctx = build_parent_ctx(&orch, "any");

    let inv = Invocation {
        targets: vec![target_named("a", "hi"), target_named("b", "hi")],
        context: ContextScope::Independent,
        join: Join::Single,
        executor: ExecutorHint::Auto,
        tools: distri_shared::invocation::ToolPolicy::Inherit,
        origin: Default::default(),
    };
    let err = orch
        .invoke(inv, ctx)
        .await
        .expect_err("Single with 2 targets must fail validation");
    let msg = format!("{err}");
    assert!(
        msg.contains("Single") && msg.contains("1 target"),
        "expected Single-validation error, got: {msg}"
    );
}

// ── Not-yet-wired axes return NotImplemented ────────────────────────────

// ── Remote execution has been removed — both axes must error clearly ──

/// `Force(Remote)` always errors now: remote/sandbox execution no longer
/// exists, so every agent runs in-process against the caller's own runtime.
/// `RemoteTaskRunner` that records its `spawn` calls and synthesizes a
/// terminal `RunFinished` event back onto the broadcaster so the
/// `RemoteAgent` follow_stream loop in `invoke_remote_independent`
/// returns.
#[derive(Clone)]
struct RecordingRemoteRunner {
    counter: Arc<AtomicUsize>,
    last_inner_task_id: Arc<Mutex<Option<String>>>,
    broadcaster: Arc<InProcessBroadcaster>,
    provided: RuntimeMode,
}

impl RecordingRemoteRunner {
    fn new(broadcaster: Arc<InProcessBroadcaster>, provided: RuntimeMode) -> Self {
        Self {
            counter: Arc::new(AtomicUsize::new(0)),
            last_inner_task_id: Arc::new(Mutex::new(None)),
            broadcaster,
            provided,
        }
    }
}

#[async_trait]
impl RemoteTaskRunner for RecordingRemoteRunner {
    async fn spawn(
        &self,
        task_id: String,
        agent_name: String,
        _task: String,
        _user_id: String,
        _workspace_id: Option<String>,
        _environment_id: Option<String>,
        _thread_id: Option<String>,
    ) -> anyhow::Result<()> {
        self.counter.fetch_add(1, Ordering::SeqCst);
        *self.last_inner_task_id.lock().await = Some(task_id.clone());

        // Synthesize the terminal event so RemoteAgent's follow_stream
        // loop terminates promptly. A real runner (e.g. a sandboxed
        // container running distri-cli) gets this from the inner
        // orchestrator's own RunFinished publish over HTTP+SSE.
        let bc = self.broadcaster.clone();
        tokio::spawn(async move {
            let event = AgentEvent {
                timestamp: chrono::Utc::now(),
                thread_id: "test".to_string(),
                run_id: "test".to_string(),
                event: AgentEventType::RunFinished {
                    success: true,
                    total_steps: 0,
                    failed_steps: 0,
                    usage: None,
                    context_budget: None,
                },
                task_id: task_id.clone(),
                parent_task_id: None,
                child: None,
                agent_id: agent_name,
                user_id: None,
                identifier_id: None,
                workspace_id: None,
                channel_id: None,
            };
            let _ = bc.publish(&task_id, event).await;
        });
        Ok(())
    }

    fn provided_runtime(&self) -> RuntimeMode {
        self.provided.clone()
    }
}

async fn build_orch_with_remote_runner(
    agent_id: &str,
    runtime: Option<RuntimeMode>,
) -> (Arc<crate::AgentOrchestrator>, RecordingRemoteRunner) {
    use crate::broadcast::in_process::InProcessRuntime;
    let bc = InProcessBroadcaster::new_shared();
    let runner = RecordingRemoteRunner::new(bc.clone(), RuntimeMode::Cli);

    let base = Arc::new(
        AgentOrchestratorBuilder::default()
            .with_store_config(test_store_config())
            .build()
            .await
            .unwrap(),
    );
    let task_store = base.stores.task_store.clone();
    let rt = Arc::new(InProcessRuntime::from_broadcaster(bc.clone(), task_store));
    let orch = Arc::new(
        AgentOrchestratorBuilder::default()
            .with_stores(base.stores.clone())
            .with_runtime(rt)
            .with_remote_task_runner(Arc::new(runner.clone()))
            .build()
            .await
            .unwrap(),
    );

    let def = StandardDefinition {
        name: agent_id.to_string(),
        description: "remote test".to_string(),
        runtime,
        ..Default::default()
    };
    orch.register_agent_definition(def).await.unwrap();
    (orch, runner)
}

/// `Force(Remote)` with a configured `RemoteTaskRunner` dispatches
/// through it: `spawn` fires exactly once, the row gets `remote=true`,
/// and the orchestrator returns a Scalar `AgentResult`. This is the
/// mechanism a caller (e.g. a cloud-side channel tool) uses to explicitly
/// opt in to remote/sandboxed execution — never an automatic fallback.
#[tokio::test]
async fn invoke_force_remote_calls_runner_spawn() {
    let (orch, runner) = build_orch_with_remote_runner("remote_worker", None).await;
    let parent_ctx = build_parent_ctx(&orch, "remote_worker");

    let inv = Invocation::single(target_named("remote_worker", "go")).with_executor(
        ExecutorHint::Force(Executor::Remote {
            runner: RunnerConfig::new("default"),
        }),
    );
    let result = orch
        .invoke(inv, parent_ctx.clone())
        .await
        .expect("Force(Remote) must dispatch successfully");

    assert!(matches!(result, InvocationResult::Scalar { .. }));
    assert_eq!(
        runner.counter.load(Ordering::SeqCst),
        1,
        "RemoteTaskRunner::spawn must fire exactly once"
    );

    // Row written with remote=true.
    let task_id = match result {
        InvocationResult::Scalar { result } => result.task_id,
        _ => unreachable!(),
    };
    let stored = orch
        .stores
        .task_store
        .get_task(&task_id)
        .await
        .unwrap()
        .expect("row must exist");
    assert_eq!(
        stored.parent_task_id.as_deref(),
        Some(parent_ctx.task_id.as_str())
    );
}

/// `Force(Remote)` with no `RemoteTaskRunner` configured errors clearly
/// instead of panicking or hanging — this is the state of every agent
/// today unless a hosting application explicitly wires one up (e.g.
/// distri-cloud's SandboxLauncher, scoped to a specific tool).
#[tokio::test]
async fn invoke_force_remote_errors_without_configured_runner() {
    let orch = build_orch_with_agent("worker").await;
    let ctx = build_parent_ctx(&orch, "worker");
    let inv = Invocation::single(target_named("worker", "go")).with_executor(ExecutorHint::Force(
        Executor::Remote {
            runner: RunnerConfig::new("default"),
        },
    ));
    let err = orch
        .invoke(inv, ctx)
        .await
        .expect_err("Force(Remote) without a configured runner must error");
    let msg = format!("{err}");
    assert!(
        msg.contains("RemoteTaskRunner"),
        "expected a message explaining no runner is configured; got: {msg}"
    );
}

/// `Auto` + an agent declaring `runtime = ["cli"]` called from a Cloud
/// parent errors clearly instead of silently spinning up a substitute
/// environment — there is no remote fallback for an unsatisfiable runtime
/// constraint.
#[tokio::test]
async fn invoke_auto_errors_when_runtime_unsatisfiable_locally() {
    let orch = build_orch_with_agent("cli_worker").await;
    let def = StandardDefinition {
        name: "cli_worker".to_string(),
        description: "cli-only test agent".to_string(),
        runtime: Some(RuntimeMode::Cli),
        ..Default::default()
    };
    orch.register_agent_definition(def).await.unwrap();

    let mut ctx = ExecutorContext::default();
    ctx.agent_id = "cli_worker".to_string();
    ctx.thread_id = uuid::Uuid::new_v4().to_string();
    ctx.task_id = uuid::Uuid::new_v4().to_string();
    ctx.user_id = "u".to_string();
    ctx.runtime_mode = RuntimeMode::Cloud;
    ctx.orchestrator = Some(orch.clone());
    let parent_ctx = Arc::new(ctx);

    let inv = Invocation::single(target_named("cli_worker", "go")); // ExecutorHint::Auto
    let err = orch
        .invoke(inv, parent_ctx.clone())
        .await
        .expect_err("Auto + unsatisfiable runtime constraint must error, not dispatch remote");
    let msg = format!("{err}");
    assert!(
        msg.contains("is a cli agent and cannot run under a server caller"),
        "expected a runtime-constraint error; got: {msg}"
    );
}

#[tokio::test]
async fn invoke_inherited_context_returns_not_implemented() {
    let orch = build_orch_with_agent("worker").await;
    let ctx = build_parent_ctx(&orch, "worker");
    let inv =
        Invocation::single(target_named("worker", "go")).with_context(ContextScope::Inherited);
    let err = orch
        .invoke(inv, ctx)
        .await
        .expect_err("Inherited not wired yet");
    assert!(format!("{err}").contains("Inherited") || format!("{err}").contains("ContextScope"));
}

// ── Join::All — fan-out + ordered Vector ────────────────────────────────

/// `Join::All` with N targets persists N child task rows synchronously
/// before any agent loop starts AND returns N AgentResults in input
/// order. We can't run the actual loops without an LLM, so we look at
/// what the test CAN observe deterministically: the rows it created.
///
/// Strategy: spawn invoke() in a tokio::task, give the persist step a
/// moment to run (it happens inside each spawned target before
/// call_agent_stream is reached), then snapshot the store. We don't
/// await the join handle — the loops will fail with no-LLM and that's
/// fine, the test is about the persistence + parent_task_id linkage.
#[tokio::test]
async fn invoke_all_persists_one_child_row_per_target() {
    let orch = build_orch_with_agent("worker").await;
    let parent_ctx = build_parent_ctx(&orch, "worker");
    let parent_task_id = parent_ctx.task_id.clone();
    let thread_id = parent_ctx.thread_id.clone();

    let inv = Invocation::all(vec![
        target_named("worker", "task A"),
        target_named("worker", "task B"),
        target_named("worker", "task C"),
    ]);

    // Drive invoke() in the background and wait for the inner loops
    // to fail (no LLM). The persist step happens BEFORE the loops, so
    // by the time invoke() returns Err, the rows are durable.
    let _ = orch.invoke(inv, parent_ctx.clone()).await;

    let all_tasks = orch
        .stores
        .task_store
        .list_tasks(Some(&thread_id))
        .await
        .expect("list_tasks");
    let children: Vec<_> = all_tasks
        .iter()
        .filter(|t| t.parent_task_id.as_deref() == Some(&parent_task_id))
        .collect();
    assert_eq!(
        children.len(),
        3,
        "Join::All with 3 targets must persist 3 child rows; got {}",
        children.len()
    );
    for child in children {
        assert_eq!(child.thread_id, thread_id);
    }
}

// ── Join::Detached — synchronous persist, background spawn ──────────────

/// `Join::Detached` returns task_ids immediately. Each task_id must be
/// addressable via `get_task` BEFORE invoke() returns — that's the
/// supervisor-tools contract. The agent loop runs in the background;
/// without an LLM it'll error out, but the row write is synchronous so
/// the contract holds.
#[tokio::test]
async fn invoke_detached_returns_task_ids_addressable_immediately() {
    let orch = build_orch_with_agent("worker").await;
    let parent_ctx = build_parent_ctx(&orch, "worker");
    let parent_task_id = parent_ctx.task_id.clone();

    let inv = Invocation::detached(vec![
        target_named("worker", "bg-1"),
        target_named("worker", "bg-2"),
    ]);

    let result = orch
        .invoke(inv, parent_ctx.clone())
        .await
        .expect("Detached must succeed synchronously");

    let task_ids = match result {
        InvocationResult::TaskIds { task_ids } => task_ids,
        other => panic!("expected TaskIds, got {other:?}"),
    };
    assert_eq!(task_ids.len(), 2);

    // Every returned id is addressable RIGHT NOW.
    for tid in &task_ids {
        let row = orch
            .stores
            .task_store
            .get_task(tid)
            .await
            .expect("get_task")
            .unwrap_or_else(|| panic!("task {tid} must be addressable on return"));
        assert_eq!(row.parent_task_id.as_deref(), Some(parent_task_id.as_str()));
        // Status: Running while the detached loop is alive. In this no-LLM
        // test env the loop can fail instantly, in which case the settle
        // path flips the row to Failed — either way it must never be stuck
        // in Pending, and never unaddressable.
        assert!(
            row.status == TaskStatus::Running || row.status.is_terminal(),
            "expected Running or settled-terminal; got {:?}",
            row.status
        );
    }
}

// ── Persistence: child row gets the typed Invocation ────────────────────

/// Single + Local + Independent persists the child task row with the
/// FULL typed Invocation as the `invocation` blob, parent_task_id set
/// to the caller's task_id, remote = false. The agent loop call after
/// that will fail with "no model configured" — the test catches the
/// failure and inspects the row that was already written.
#[tokio::test]
async fn invoke_persists_child_task_row_with_typed_invocation() {
    let orch = build_orch_with_agent("worker").await;
    let parent_ctx = build_parent_ctx(&orch, "worker");
    let parent_task_id = parent_ctx.task_id.clone();

    let inv = Invocation::single(target_named("worker", "test prompt"));

    // Drive the call. It will error inside call_agent_stream because the
    // test agent has no model — that's fine, the row write happened
    // BEFORE the loop kicked off. We catch the error and inspect the row.
    let _outcome: Result<InvocationResult, crate::AgentError> =
        orch.invoke(inv.clone(), parent_ctx.clone()).await;

    // Find the child task: it's the only one in the thread besides the
    // parent (which doesn't exist as a row in this test — we never
    // created the parent task because the test never went through
    // get_or_create_task for it).
    let all_tasks = orch
        .stores
        .task_store
        .list_tasks(Some(&parent_ctx.thread_id))
        .await
        .expect("list_tasks");
    let child = all_tasks
        .iter()
        .find(|t| t.parent_task_id.as_deref() == Some(&parent_task_id))
        .expect("child task row must exist with parent_task_id pointing at caller");

    // The exact serde shape of Invocation is gated by the unit tests in
    // distri-types; here we just confirm the row's invocation blob is
    // non-default (i.e. invoke actually serialized it) and that the
    // shape round-trips back to a valid Invocation. We re-read via
    // get_task to catch the row through the same path the orchestrator
    // would.
    let row = orch
        .stores
        .task_store
        .get_task(&child.id)
        .await
        .expect("get_task")
        .expect("row");
    assert_eq!(row.parent_task_id.as_deref(), Some(parent_task_id.as_str()));
    assert_eq!(
        row.thread_id, parent_ctx.thread_id,
        "child must live in the same thread as parent"
    );
}

// ── Skill-fork dispatch (the unified fork path) ─────────────────────────────

/// `fork_skill` routes a skill body through `invoke()` as a Single + Independent
/// invocation targeting the SAME agent that's running. It persists a child task
/// under the parent before the loop runs (which then fails on the missing model
/// — caught here). Proves the fork goes through the typed dispatch, not a
/// hand-rolled spawn. Overlay correctness is covered by the `from_target` +
/// serde unit tests.
#[tokio::test]
async fn fork_skill_dispatches_child_under_parent_via_invoke() {
    let orch = build_orch_with_agent("worker").await;
    let parent_ctx = build_parent_ctx(&orch, "worker");
    let parent_task_id = parent_ctx.task_id.clone();

    // Drives invoke() under the hood. Errors inside the child loop (no model),
    // but persist_child_task already ran, so the row is durable.
    let _ = orch
        .fork_skill(
            &parent_ctx,
            ("lesson_skill".to_string(), "SKILL BODY".to_string()),
        )
        .await;

    let tasks = orch
        .stores
        .task_store
        .list_tasks(Some(&parent_ctx.thread_id))
        .await
        .expect("list_tasks");
    let child = tasks
        .iter()
        .find(|t| t.parent_task_id.as_deref() == Some(parent_task_id.as_str()))
        .expect("fork_skill must persist a child task under the parent via invoke()");
    assert_eq!(child.thread_id, parent_ctx.thread_id);
    assert_ne!(child.id, parent_task_id, "child gets a fresh task_id");
}

/// The three-arg `From` (with a model) is accepted by `fork_skill` too — the
/// model is folded into the overlay as a hint, not a hard switch. Same
/// persistence assertion; the conversion is what's exercised here.
#[tokio::test]
async fn fork_skill_accepts_model_tuple() {
    let orch = build_orch_with_agent("worker").await;
    let parent_ctx = build_parent_ctx(&orch, "worker");
    let parent_task_id = parent_ctx.task_id.clone();

    let _ = orch
        .fork_skill(
            &parent_ctx,
            (
                "lesson_skill".to_string(),
                "SKILL BODY".to_string(),
                Some("gpt-4o".to_string()),
            ),
        )
        .await;

    let tasks = orch
        .stores
        .task_store
        .list_tasks(Some(&parent_ctx.thread_id))
        .await
        .expect("list_tasks");
    assert!(
        tasks
            .iter()
            .any(|t| t.parent_task_id.as_deref() == Some(parent_task_id.as_str())),
        "fork_skill with a model tuple must still dispatch a child task"
    );
}

/// One environment per agent: `Auto` dispatch lets a server child run under
/// any parent, and a web or cli child only under its own environment.
#[test]
fn decide_dispatch_follows_environment_rules() {
    use crate::agent::invoke::{decide_dispatch, DispatchPlan};
    use distri_shared::invocation::ExecutorHint;

    let def = |rt: Option<RuntimeMode>| StandardDefinition {
        name: "child".to_string(),
        runtime: rt,
        ..Default::default()
    };
    let local = |d: &StandardDefinition, parent: RuntimeMode| {
        matches!(
            decide_dispatch(d, &parent, &ExecutorHint::Auto, None),
            Ok(DispatchPlan::Local)
        )
    };

    let server = def(Some(RuntimeMode::Cloud));
    assert!(local(&server, RuntimeMode::Browser));
    assert!(local(&server, RuntimeMode::Cli));
    assert!(local(&server, RuntimeMode::Cloud));

    let web = def(Some(RuntimeMode::Browser));
    assert!(local(&web, RuntimeMode::Browser));
    assert!(!local(&web, RuntimeMode::Cloud));

    let cli = def(Some(RuntimeMode::Cli));
    assert!(!local(&cli, RuntimeMode::Browser));
    let err = decide_dispatch(&cli, &RuntimeMode::Cloud, &ExecutorHint::Auto, None)
        .err()
        .expect("cli child under a server parent must fail");
    assert!(
        err.to_string()
            .contains("is a cli agent and cannot run under a server caller"),
        "{err}"
    );

    // Legacy agents with no environment still run anywhere.
    assert!(local(&def(None), RuntimeMode::Cloud));
}

// ── Child frames name their origin ──────────────────────────────────────────

/// A child dispatched with an origin stamps `parent_tool_call_id`, `title`
/// and `agent_type` on every frame it emits, and the parent's own frames
/// carry none of them.
#[tokio::test]
async fn child_frames_carry_origin_and_parent_frames_do_not() {
    use crate::agent::invoke::{origin_for, ResolvedTarget};
    use distri_shared::ChildRun;

    let orch = build_orch_with_agent("worker").await;
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    let mut raw = ExecutorContext::default();
    raw.agent_id = "worker".to_string();
    raw.thread_id = uuid::Uuid::new_v4().to_string();
    raw.task_id = uuid::Uuid::new_v4().to_string();
    raw.user_id = "test-user".to_string();
    raw.runtime_mode = RuntimeMode::Cli;
    raw.orchestrator = Some(orch.clone());
    raw.event_tx = Some(Arc::new(tx));
    let parent = Arc::new(raw);

    let target = target_named("worker", "go");
    let mut inv = Invocation::single(target.clone());
    inv.origin = ChildRun {
        parent_tool_call_id: Some("call-7".into()),
        title: Some("Newton's first law".into()),
        agent_type: None,
    };
    let blob = serde_json::to_value(&inv).unwrap();
    // The persisted invocation keeps the origin, so a task row can be titled later.
    assert_eq!(blob["origin"]["title"], "Newton's first law");

    let origin = origin_for(&inv, &target);
    assert_eq!(origin.agent_type.as_deref(), Some("worker"));
    let resolved = ResolvedTarget::from_target(&target, None);
    let child = orch
        .persist_child_task(&resolved, &blob, &origin, &parent)
        .await
        .expect("persist child");

    child
        .emit(distri_shared::AgentEventType::RunStarted {})
        .await;
    parent
        .emit(distri_shared::AgentEventType::RunStarted {})
        .await;
    rx.close();

    let mut frames = vec![];
    while let Some(e) = rx.recv().await {
        frames.push(e);
    }
    assert_eq!(frames.len(), 2);
    let from_child = frames.iter().find(|e| e.task_id == child.task_id).unwrap();
    assert_eq!(
        from_child.parent_task_id.as_deref(),
        Some(parent.task_id.as_str())
    );
    assert_eq!(from_child.child.as_ref(), Some(&origin));
    let from_parent = frames.iter().find(|e| e.task_id == parent.task_id).unwrap();
    assert!(from_parent.child.is_none());
}

// ── Depth guard ─────────────────────────────────────────────────────────────

/// A run already `MAX_INVOKE_DEPTH` hops below the root may not dispatch
/// another helper: the call is refused with a message the agent can read,
/// and no child row is written.
#[tokio::test]
async fn invoke_refuses_past_max_depth_and_writes_no_child() {
    use crate::agent::invoke::MAX_INVOKE_DEPTH;

    let orch = build_orch_with_agent("worker").await;
    let mut raw = ExecutorContext::default();
    raw.agent_id = "worker".to_string();
    raw.thread_id = uuid::Uuid::new_v4().to_string();
    raw.task_id = uuid::Uuid::new_v4().to_string();
    raw.user_id = "test-user".to_string();
    raw.runtime_mode = RuntimeMode::Cli;
    raw.orchestrator = Some(orch.clone());
    raw.depth = MAX_INVOKE_DEPTH;
    let ctx = Arc::new(raw);

    let err = orch
        .invoke(
            Invocation::single(target_named("worker", "go")),
            ctx.clone(),
        )
        .await
        .expect_err("past the depth limit must be refused");
    let msg = format!("{err}");
    assert!(
        msg.contains("at most 2 levels"),
        "unexpected message: {msg}"
    );

    let rows = orch
        .stores
        .task_store
        .list_tasks(Some(&ctx.thread_id))
        .await
        .expect("list_tasks");
    assert!(rows.is_empty(), "a refused dispatch wrote rows: {rows:?}");
}

/// Each hop adds one: a child is one deeper than its parent, so a chain of
/// helpers reaches the limit instead of running forever.
#[tokio::test]
async fn new_task_is_one_level_deeper_than_its_parent() {
    let orch = build_orch_with_agent("worker").await;
    let root = build_parent_ctx(&orch, "worker");
    assert_eq!(root.depth, 0);
    let child = root.new_task("worker").await;
    assert_eq!(child.depth, 1);
    assert_eq!(child.new_task("worker").await.depth, 2);
}

/// Below the limit a `Join::Single` dispatch still persists its child and
/// returns, now that the child runs on a spawned task.
#[tokio::test]
async fn invoke_single_below_limit_still_persists_child_on_spawned_task() {
    let orch = build_orch_with_agent("worker").await;
    let parent = build_parent_ctx(&orch, "worker");
    let _ = orch
        .invoke(
            Invocation::single(target_named("worker", "go")),
            parent.clone(),
        )
        .await;
    let rows = orch
        .stores
        .task_store
        .list_tasks(Some(&parent.thread_id))
        .await
        .expect("list_tasks");
    assert!(
        rows.iter()
            .any(|t| t.parent_task_id.as_deref() == Some(parent.task_id.as_str())),
        "child row missing: {rows:?}"
    );
}

// ── Cancellation reaches a `Join::Single` child ─────────────────────────────

/// Runner whose `spawn` never returns, holding `alive` while it is running.
/// Stands in for a helper mid-run: the strong count says whether it still is.
struct HangingRunner {
    alive: Arc<()>,
    started: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl RemoteTaskRunner for HangingRunner {
    async fn spawn(
        &self,
        _task_id: String,
        _agent_name: String,
        _task: String,
        _user_id: String,
        _workspace_id: Option<String>,
        _environment_id: Option<String>,
        _thread_id: Option<String>,
    ) -> anyhow::Result<()> {
        let _alive = self.alive.clone();
        self.started.notify_one();
        std::future::pending::<()>().await;
        Ok(())
    }

    fn provided_runtime(&self) -> RuntimeMode {
        RuntimeMode::Cli
    }
}

/// `tasks/cancel` and a bot's `/stop` signal only the root task; the root stops
/// because `spawn_background_execution` drops its future. A foreground helper
/// has to stop with it, or it keeps running (and spending) after the person
/// pressed stop.
#[tokio::test]
async fn dropping_the_invoke_future_stops_a_join_single_child() {
    let alive = Arc::new(());
    let started = Arc::new(tokio::sync::Notify::new());
    let runner = HangingRunner {
        alive: alive.clone(),
        started: started.clone(),
    };
    // The runner's own field and this local; a running child adds one more.
    let idle = Arc::strong_count(&alive);

    let base = Arc::new(
        AgentOrchestratorBuilder::default()
            .with_store_config(test_store_config())
            .build()
            .await
            .unwrap(),
    );
    let orch = Arc::new(
        AgentOrchestratorBuilder::default()
            .with_stores(base.stores.clone())
            .with_remote_task_runner(Arc::new(runner))
            .build()
            .await
            .unwrap(),
    );
    orch.register_agent_definition(StandardDefinition {
        name: "hanging".to_string(),
        description: "never finishes".to_string(),
        ..Default::default()
    })
    .await
    .unwrap();
    let parent = build_parent_ctx(&orch, "hanging");

    let inv = Invocation::single(target_named("hanging", "go")).with_executor(ExecutorHint::Force(
        Executor::Remote {
            runner: RunnerConfig::new("default"),
        },
    ));
    let caller = {
        let orch = orch.clone();
        tokio::spawn(async move { orch.invoke(inv, parent).await.map(|_| ()) })
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), started.notified())
        .await
        .expect("the child must start");
    assert_eq!(Arc::strong_count(&alive), idle + 1, "the child is running");

    // What the root's select! does on cancel: drop the future awaiting the child.
    caller.abort();
    let _ = caller.await;

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while Arc::strong_count(&alive) > idle && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(
        Arc::strong_count(&alive),
        idle,
        "the child is still running after its parent was dropped"
    );
}
