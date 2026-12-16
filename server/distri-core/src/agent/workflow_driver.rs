//! Direct workflow execution loop.
//!
//! Replaces the deleted `distri_workflow::WorkflowRunner` +
//! `StepExecutor` + `EventSink` + `InMemoryStore` indirection. The
//! loop walks an in-memory `WorkflowRun` aggregate, calling
//! `execute_step` per node, emitting `AgentEventType::Step*` through
//! `context.emit`, and persisting per-step state through
//! `WorkflowStore::upsert_step` on every transition.
//!
//! The in-memory `WorkflowRun` is the runtime aggregate (DAG queries
//! like `runnable_steps`, `is_complete`, `is_stuck`); the durable
//! source of truth across processes is the `WorkflowStore` sidecar
//! (one `WorkflowExecutionState` + one row per `WorkflowStepState`).
//!
//! Wait-style steps (`ExternalToolCall`, `WaitForInput`,
//! `WaitForEvent`) park the run: this driver returns
//! `TaskStatus::InputRequired` to the caller, who creates a child
//! `Task` representing the wait and persists the `wait_task_id` on
//! the step's `WorkflowStepState`. Resume happens by re-entering
//! `WorkflowAgent::run_workflow` on the run task — `hydrate_run`
//! rebuilds the aggregate from the store and execution continues
//! from the parked frontier.

use crate::agent::ExecutorContext;
use crate::types::AgentEventType;
use chrono::Utc;
use distri_types::TaskStatus;
use distri_workflow::{
    resolve, ForEachItem, OnFailure, PauseInfo, PauseReason, StepExecution, StepKind, StepMark,
    StepRequirement, StepResult, WorkflowRun, WorkflowStep, WorkflowStepState, WorkflowStore,
};
use std::sync::Arc;

/// Build the per-step context: workflow context + `env` namespace populated
/// from `ExecutorContext.env_vars` (which is where `resolve_declared_connections`
/// writes resolved connection tokens). Lets `api_call` / `tool_call` steps
/// reference `{env.GOOGLE_TOKEN}` etc.
async fn build_step_context(
    step: &WorkflowStep,
    run: &WorkflowRun,
    context: &Arc<ExecutorContext>,
) -> serde_json::Value {
    let override_input = run
        .step_run_by_id(&step.id)
        .and_then(|sr| sr.input_override.clone());
    let mut ctx = step_input_context(step, &run.context, override_input.as_ref());
    add_env(&mut ctx, context).await;
    ctx
}

/// Add the `env` namespace (connection tokens) to a step's context.
async fn add_env(ctx: &mut serde_json::Value, context: &Arc<ExecutorContext>) {
    let env_vars = context.env_vars.read().await;
    if !env_vars.is_empty() {
        if let Some(obj) = ctx.as_object_mut() {
            let env_obj: serde_json::Map<String, serde_json::Value> = env_vars
                .iter()
                .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
                .collect();
            obj.insert("env".to_string(), serde_json::Value::Object(env_obj));
        }
    }
}

/// The run context with a `for_each` item in scope: `{item}` (and its `as` name) and `{index}`.
fn with_item(
    run_context: &serde_json::Value,
    as_name: &str,
    item: &serde_json::Value,
    index: usize,
) -> serde_json::Value {
    let mut ctx = run_context.clone();
    if !ctx.is_object() {
        ctx = serde_json::json!({});
    }
    add_item(&mut ctx, as_name, item, index);
    ctx
}

fn add_item(ctx: &mut serde_json::Value, as_name: &str, item: &serde_json::Value, index: usize) {
    let Some(obj) = ctx.as_object_mut() else {
        return;
    };
    obj.insert("item".into(), item.clone());
    obj.insert("index".into(), serde_json::json!(index));
    if as_name != "item" {
        let locals = obj
            .entry(resolve::LOCALS_KEY)
            .or_insert_with(|| serde_json::json!({}));
        if let Some(l) = locals.as_object_mut() {
            l.insert(as_name.to_string(), item.clone());
        }
    }
}

/// The elements a `for_each` runs over: the expression resolved against the run context (an
/// array, or a JSON string holding one).
pub(crate) fn for_each_items(
    expr: &str,
    run_context: &serde_json::Value,
) -> Result<Vec<serde_json::Value>, String> {
    let v = resolve::resolve_value(&serde_json::Value::String(expr.to_string()), run_context);
    let v = match v {
        serde_json::Value::String(s) => match serde_json::from_str::<serde_json::Value>(&s) {
            Ok(parsed) => parsed,
            Err(_) => {
                return Err(format!(
                    "for_each: `{expr}` did not resolve to a list (got the text {:?})",
                    s.chars().take(80).collect::<String>()
                ))
            }
        },
        other => other,
    };
    match v {
        serde_json::Value::Array(items) => Ok(items),
        serde_json::Value::Null => Err(format!("for_each: `{expr}` is empty (null)")),
        other => Err(format!(
            "for_each: `{expr}` is not a list (it is {})",
            match other {
                serde_json::Value::Object(_) => "an object",
                serde_json::Value::Bool(_) => "a boolean",
                serde_json::Value::Number(_) => "a number",
                _ => "text",
            }
        )),
    }
}

/// The context a step's templates resolve against: its `input` mapping resolved over the run
/// context, or the run context when it has none. A `rerun {input}` override replaces the
/// resolved mapping, or (without a mapping) is shallow-merged over the run context.
pub(crate) fn step_input_context(
    step: &WorkflowStep,
    run_context: &serde_json::Value,
    override_input: Option<&serde_json::Value>,
) -> serde_json::Value {
    match override_input {
        Some(over) if step.input.is_some() => over.clone(),
        Some(over) => {
            let mut ctx = run_context.clone();
            match (ctx.as_object_mut(), over.as_object()) {
                (Some(obj), Some(over_obj)) => {
                    for (k, v) in over_obj {
                        obj.insert(k.clone(), v.clone());
                    }
                    ctx
                }
                _ => over.clone(),
            }
        }
        None => resolve::resolve_step_input(step.input.as_ref(), run_context),
    }
}

/// What a step runs with, kept on its state row for the run page: the step's
/// kind (`type` + fields) with templates resolved the way `execute_step` sees
/// them, plus the resolved `input` mapping when the step declares one.
///
/// Resolved without the `env` namespace: `{env.TOKEN}` stays as written, so
/// connection tokens never reach the workflow store or the API.
pub(crate) fn resolved_step_input_with(
    step: &WorkflowStep,
    run_context: &serde_json::Value,
    override_input: Option<&serde_json::Value>,
) -> serde_json::Value {
    let mut run_ctx = run_context.clone();
    if let Some(obj) = run_ctx.as_object_mut() {
        obj.remove("env");
    }
    let step_ctx = step_input_context(step, &run_ctx, override_input);
    let mut spec = serde_json::to_value(&step.kind)
        .map(|kind| resolve::resolve_value(&kind, &step_ctx))
        .unwrap_or(serde_json::Value::Null);
    if step.input.is_some() {
        match spec.as_object_mut() {
            Some(obj) => {
                obj.insert("input".to_string(), step_ctx);
            }
            None => spec = serde_json::json!({ "input": step_ctx }),
        }
    }
    spec
}

/// Skills the workflow agent natively executes (HTTP, MCP tools,
/// shell, sub-agent dispatch). Used by `unmet_requirements` to mark
/// steps `Failed` if they declare a skill the engine can't satisfy.
fn supports_requirement(req: &StepRequirement) -> bool {
    matches!(
        req.skill.as_str(),
        "native:network" | "native:tool" | "native:shell" | "native:agent"
    )
}

fn unmet_requirements(step: &WorkflowStep) -> Vec<&StepRequirement> {
    step.requires
        .iter()
        .filter(|r| !supports_requirement(r))
        .collect()
}

/// Persist one step's state to the workflow store, read-modify-write
/// so concurrent `merge_step`-style updates don't lose the earlier
/// `started_at` set on `StepStarted`.
async fn upsert_step_state(
    workflow_store: &Option<Arc<dyn WorkflowStore>>,
    run_task_id: &str,
    state: WorkflowStepState,
) {
    if let Some(store) = workflow_store {
        if let Err(e) = store.upsert_step(run_task_id, state).await {
            tracing::warn!(
                error = %e,
                run_task_id = %run_task_id,
                "workflow_store upsert_step failed"
            );
        }
    }
}

/// Emit `AgentEventType::StepStarted` through the executor context's
/// event channel. Workflow event broadcasting goes through the same
/// path agent runs use (broadcaster → A2A SSE → `tasks/resubscribe`).
async fn emit_step_started(context: &Arc<ExecutorContext>, step_id: &str, step_index: usize) {
    context
        .emit(AgentEventType::StepStarted {
            step_id: step_id.to_string(),
            step_index,
        })
        .await;
}

async fn emit_step_completed(
    context: &Arc<ExecutorContext>,
    step_id: &str,
    _step_index: usize,
    _result: Option<serde_json::Value>,
) {
    context
        .emit(AgentEventType::StepCompleted {
            step_id: step_id.to_string(),
            success: true,
            context_budget: None,
            usage: None,
        })
        .await;
}

async fn emit_step_failed(
    context: &Arc<ExecutorContext>,
    step_id: &str,
    _step_index: usize,
    _error: &str,
) {
    context
        .emit(AgentEventType::StepCompleted {
            step_id: step_id.to_string(),
            success: false,
            context_budget: None,
            usage: None,
        })
        .await;
}

/// The row a step's in-memory run state maps to.
pub(crate) fn row_of(run: &WorkflowRun, idx: usize) -> WorkflowStepState {
    let sr = &run.step_runs[idx];
    WorkflowStepState {
        step_id: run.definition.steps[idx].id.clone(),
        status: sr.status.clone(),
        result: sr.result.clone(),
        error: sr.error.clone(),
        started_at: sr.started_at,
        completed_at: sr.completed_at,
        wait_task_id: None,
        input: sr.input.clone(),
        mark: sr.mark,
        attempt: sr.attempt,
        child_task_id: sr.child_task_id.clone(),
        input_override: sr.input_override.clone(),
        released: sr.released,
        items: sr.items.clone(),
        script_calls: sr.script_calls.clone(),
    }
}

/// What `commit_step` asks of the loop.
enum Committed {
    Done,
    /// The step failed under `on_failure: pause`: park the run here with this error.
    Pause(String),
}

/// Bookkeeping after a step result lands: writes the step row
/// (`Failed` / `Completed`) + merges result into shared `context`
/// (`steps.<id>` namespace + `context_updates` shallow-merge).
async fn commit_step(
    run: &mut WorkflowRun,
    workflow_store: &Option<Arc<dyn WorkflowStore>>,
    run_task_id: &str,
    context: &Arc<ExecutorContext>,
    idx: usize,
    result: StepResult,
) -> Committed {
    let step_id = run.definition.steps[idx].id.clone();
    let now = Utc::now();

    if !result.script_calls.is_empty() {
        run.step_runs[idx].script_calls = result.script_calls.clone();
    }

    // `on_failure: pause`: the run parks at this step (when the host can park it); the
    // caller writes the pause.
    if result.status == TaskStatus::Failed
        && run.definition.steps[idx].on_failure == OnFailure::Pause
        && can_pause(context, workflow_store)
    {
        let error = result
            .error
            .clone()
            .unwrap_or_else(|| "step failed".to_string());
        run.step_runs[idx].error = Some(error.clone());
        run.step_runs[idx].result = result.result.clone();
        return Committed::Pause(error);
    }

    // `on_failure: continue`: the failure becomes the step's result (`{ok: false, error}`)
    // and the run carries on, so later steps can branch on `{steps.<id>.ok}`.
    let mut result = result;
    if result.status == TaskStatus::Failed
        && run.definition.steps[idx].on_failure == OnFailure::Continue
    {
        let error = result
            .error
            .clone()
            .unwrap_or_else(|| "step failed".to_string());
        let mut obj = result
            .result
            .clone()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        obj.insert("ok".to_string(), serde_json::Value::Bool(false));
        obj.insert(
            "error".to_string(),
            serde_json::Value::String(error.clone()),
        );
        result = StepResult {
            status: TaskStatus::Completed,
            result: Some(serde_json::Value::Object(obj)),
            error: Some(error),
            context_updates: result.context_updates,
            script_calls: result.script_calls,
        };
    }

    let new_status = if result.status == TaskStatus::Failed {
        TaskStatus::Failed
    } else {
        TaskStatus::Completed
    };
    // A step that finished with `ok: false` in its output shows as `completed_with_error`.
    let item_failed = run.step_runs[idx]
        .items
        .as_ref()
        .is_some_and(|items| items.iter().any(|i| i.status == "failed"));
    let mark = if new_status == TaskStatus::Completed
        && (distri_workflow::output_reports_error(result.result.as_ref()) || item_failed)
    {
        Some(StepMark::CompletedWithError)
    } else {
        None
    };

    {
        let sr = &mut run.step_runs[idx];
        sr.status = new_status.clone();
        sr.result = result.result.clone();
        sr.error = result.error.clone();
        sr.completed_at = Some(now);
        sr.mark = mark;
    }

    // Merge result into `context.steps.<step_id>` so downstream
    // template expressions like `{steps.fetch.body}` resolve.
    if let Some(ctx_obj) = run.context.as_object_mut() {
        let steps = ctx_obj
            .entry("steps")
            .or_insert(serde_json::json!({}))
            .as_object_mut()
            .expect("steps must be an object");
        if let Some(r) = result.result.clone() {
            steps.insert(step_id.clone(), r);
        }
        // Optional shallow-merge of `context_updates` at the root of
        // the workflow context — e.g. `{"last_response": {...}}` from
        // an ApiCall.
        if let Some(updates) = &result.context_updates {
            if let Some(updates_obj) = updates.as_object() {
                for (k, v) in updates_obj {
                    ctx_obj.insert(k.clone(), v.clone());
                }
            }
        }
    }

    upsert_step_state(workflow_store, run_task_id, row_of(run, idx)).await;

    if new_status != TaskStatus::Failed {
        if let StepKind::Condition {
            then, otherwise, ..
        } = &run.definition.steps[idx].kind
        {
            if !then.is_empty() || !otherwise.is_empty() {
                let value = result
                    .result
                    .as_ref()
                    .and_then(|r| r.get("value"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                tracing::debug!(step = %step_id, value, "workflow condition evaluated");
                let losing = if value {
                    otherwise.clone()
                } else {
                    then.clone()
                };
                skip_branch(run, workflow_store, run_task_id, &losing).await;
            }
        }
    }

    if new_status == TaskStatus::Failed {
        emit_step_failed(
            context,
            &step_id,
            idx,
            result.error.as_deref().unwrap_or("Step failed"),
        )
        .await;
    } else {
        emit_step_completed(context, &step_id, idx, result.result).await;
    }
    Committed::Done
}

/// Skip the losing branch of a condition: the listed steps, then every pending step whose
/// dependencies are all skipped branch steps (so `alert → investigate` both skip).
async fn skip_branch(
    run: &mut WorkflowRun,
    workflow_store: &Option<Arc<dyn WorkflowStore>>,
    run_task_id: &str,
    losing: &[String],
) {
    let mut skipped: std::collections::HashSet<String> = losing.iter().cloned().collect();
    loop {
        let mut changed = false;
        for i in 0..run.definition.steps.len() {
            if run.step_runs[i].status != TaskStatus::Pending {
                continue;
            }
            let step = &run.definition.steps[i];
            let listed = skipped.contains(&step.id);
            let orphaned =
                !step.depends_on.is_empty() && step.depends_on.iter().all(|d| skipped.contains(d));
            if listed || orphaned {
                let step_id = step.id.clone();
                skipped.insert(step_id.clone());
                mark_skipped(run, workflow_store, run_task_id, i).await;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
}

async fn mark_skipped(
    run: &mut WorkflowRun,
    workflow_store: &Option<Arc<dyn WorkflowStore>>,
    run_task_id: &str,
    idx: usize,
) {
    let step_id = run.definition.steps[idx].id.clone();
    tracing::debug!(step = %step_id, "workflow step skipped");
    run.step_runs[idx].status = TaskStatus::Canceled;
    run.step_runs[idx].completed_at = Some(Utc::now());
    upsert_step_state(workflow_store, run_task_id, row_of(run, idx)).await;
}

/// Whether this run can park on a pause: it needs a workflow store (the pause is kept there)
/// and an orchestrator (the pending call).
fn can_pause(
    context: &Arc<ExecutorContext>,
    workflow_store: &Option<Arc<dyn WorkflowStore>>,
) -> bool {
    workflow_store.is_some() && context.orchestrator.is_some()
}

/// Park the run at step `idx`: a `workflow_step` pending call (first writer wins), the step
/// `input_required` + `paused`, `paused` on the run, a `workflow_paused` event and the host's
/// hook. Nothing waits in memory: an operation on the step re-drives the run.
async fn park_at(
    run: &mut WorkflowRun,
    context: &Arc<ExecutorContext>,
    workflow_store: &Option<Arc<dyn WorkflowStore>>,
    run_task_id: &str,
    idx: usize,
    reason: PauseReason,
    error: Option<String>,
) -> Result<TaskStatus, String> {
    park_at_with(
        run,
        context,
        workflow_store,
        run_task_id,
        idx,
        reason,
        error,
        ParkExtra::default(),
    )
    .await
}

/// What a waiting step (`person`, `client_tool`) adds to a park.
#[derive(Default)]
struct ParkExtra {
    /// `{text, to, audience, buttons, input_schema}`.
    ask: Option<serde_json::Value>,
    /// Overrides the workflow's `pause_deadline.after_secs`.
    deadline_secs: Option<u64>,
    /// The deadline when neither the step nor the workflow gives one.
    fallback_deadline_secs: Option<u64>,
    attached: Option<distri_types::workflow_ops::AttachTarget>,
    /// The pending call's kind (default `workflow_step`) and tool name.
    kind: Option<distri_types::PendingCallKind>,
    tool_name: Option<String>,
    /// Fields added to the pending call's `request` (`audience`, `tool`, `input`, …).
    request: serde_json::Map<String, serde_json::Value>,
    /// The audience is told after this long (`request.notify_at`).
    notify_after_secs: Option<u64>,
}

/// How the host started the run (`WorkflowExecutionState::trigger_kind`, from the host-only
/// `ExecutorContext::trigger_kind`), for the default audience. Never the input's `_trigger`,
/// which a caller can write.
async fn run_trigger_kind(
    workflow_store: &Option<Arc<dyn WorkflowStore>>,
    run_task_id: &str,
) -> Option<String> {
    let store = workflow_store.as_ref()?;
    store.get_run(run_task_id).await.ok()??.trigger_kind
}

/// The audience of a waiting step: its `to` as the definition wrote it, with only the values
/// after written-out kinds templated, against the run's own context. Never the step's resolved
/// input: a rerun's input override must not change who may answer. No `to`: the default for how
/// the host started the run. Dropped entries are logged; the audience narrows, never widens.
async fn step_audience(
    declared: Option<&distri_types::AudienceSpec>,
    run_context: &serde_json::Value,
    workflow_store: &Option<Arc<dyn WorkflowStore>>,
    run_task_id: &str,
    step_id: &str,
) -> Vec<distri_types::AudienceEntry> {
    // Never the env namespace: an audience is stored on the call and shown to people.
    let mut ctx = run_context.clone();
    if let Some(obj) = ctx.as_object_mut() {
        obj.remove("env");
    }
    // A value whose placeholder is missing, null or empty names no one: the entry is dropped.
    let spec = declared.map(|d| {
        d.render_values(|v| {
            distri_workflow::resolve::resolve_template_strict(v, &ctx).unwrap_or_default()
        })
    });
    let trigger = run_trigger_kind(workflow_store, run_task_id).await;
    let (audience, dropped) =
        distri_types::audience::resolve_audience(spec.as_ref(), trigger.as_deref());
    if !dropped.is_empty() {
        tracing::warn!(
            run_task_id,
            step_id,
            dropped = ?dropped,
            "workflow step audience: entries dropped"
        );
    }
    audience
}

fn secs_after(now: chrono::DateTime<Utc>, secs: u64) -> chrono::DateTime<Utc> {
    now + chrono::Duration::seconds(secs.min(i64::MAX as u64 / 1000) as i64)
}

#[allow(clippy::too_many_arguments)]
async fn park_at_with(
    run: &mut WorkflowRun,
    context: &Arc<ExecutorContext>,
    workflow_store: &Option<Arc<dyn WorkflowStore>>,
    run_task_id: &str,
    idx: usize,
    reason: PauseReason,
    error: Option<String>,
    extra: ParkExtra,
) -> Result<TaskStatus, String> {
    let (Some(store), Some(orch)) = (workflow_store.as_ref(), context.orchestrator.as_ref()) else {
        return Err("this run cannot pause: no workflow store".into());
    };
    let step_id = run.definition.steps[idx].id.clone();
    let now = Utc::now();
    let after_secs = extra
        .deadline_secs
        .or(run.definition.pause_deadline.map(|d| d.after_secs))
        .or(extra.fallback_deadline_secs);
    let deadline = after_secs.map(|s| secs_after(now, s));
    let pending_call_id = uuid::Uuid::new_v4().to_string();
    let attempt = run.step_runs[idx].attempt;
    let mut request = serde_json::json!({
        "step_id": step_id,
        "reason": reason.as_str(),
        "error": error,
        "attempt": attempt,
        "ask": extra.ask,
    });
    if let Some(obj) = request.as_object_mut() {
        obj.extend(extra.request);
        if let Some(n) = extra.notify_after_secs {
            obj.insert("notify_at".into(), serde_json::json!(secs_after(now, n)));
        }
    }
    orch.workflow_pending_calls
        .create(distri_types::NewPendingCall {
            id: pending_call_id.clone(),
            workspace_id: context.workspace_id.clone(),
            task_id: super::workflow_ops::pause_task_key(run_task_id),
            thread_id: context.thread_id.clone(),
            kind: extra
                .kind
                .unwrap_or(distri_types::PendingCallKind::WorkflowStep),
            tool_name: extra.tool_name,
            request,
            deadline,
        })
        .await
        .map_err(|e| format!("workflow pause: pending call: {e}"))?;

    {
        let sr = &mut run.step_runs[idx];
        sr.status = TaskStatus::InputRequired;
        sr.mark = Some(StepMark::Paused);
        if reason == PauseReason::Failed {
            sr.error = error.clone();
            sr.completed_at = Some(now);
        } else {
            sr.input = Some(resolved_step_input_with(
                &run.definition.steps[idx],
                &run.context,
                sr.input_override.as_ref(),
            ));
        }
    }
    run.status = TaskStatus::InputRequired;
    run.current_step = idx;
    upsert_step_state(workflow_store, run_task_id, row_of(run, idx)).await;

    let pause = PauseInfo {
        step_id: step_id.clone(),
        reason,
        error: error.clone(),
        pending_call_id: pending_call_id.clone(),
        at: now,
        deadline,
        attached: extra.attached,
        debug_task_id: None,
        debug_thread_id: None,
        ask: extra.ask,
    };
    // Kept context first (the run resumes from it), then the pause.
    let _ = store
        .update_context(
            run_task_id,
            super::workflow_agent::context_to_keep(&run.context),
        )
        .await;
    store
        .set_paused(run_task_id, Some(pause.clone()))
        .await
        .map_err(|e| format!("workflow pause: {e}"))?;
    if reason == PauseReason::Requested {
        let _ = store.set_pause_requested(run_task_id, false).await;
    }

    context
        .emit(AgentEventType::WorkflowPaused {
            step_id: step_id.clone(),
            reason: reason.as_str().to_string(),
            error: error.clone(),
            pending_call_id,
            deadline,
        })
        .await;
    tracing::info!(
        target: "workflow.pause",
        run_task_id,
        step_id = %step_id,
        reason = reason.as_str(),
        "workflow run paused"
    );
    if let Some(hook) = orch.workflow_run_hook.clone() {
        if let Ok(Some(state)) = store.get_run(run_task_id).await {
            hook.on_paused(&state, &pause).await;
        }
    }
    Ok(TaskStatus::InputRequired)
}

/// Why the run should park before step `idx`, if it should.
fn pause_before(
    run: &WorkflowRun,
    idx: usize,
    breakpoints: &[String],
    pause_requested: bool,
) -> Option<PauseReason> {
    let step = &run.definition.steps[idx];
    let sr = &run.step_runs[idx];
    if pause_requested {
        return Some(PauseReason::Requested);
    }
    if (step.pause_before || breakpoints.iter().any(|b| b == &step.id)) && !sr.released {
        return Some(PauseReason::Breakpoint);
    }
    None
}

/// Mark step `idx` started: `Running`, its resolved input, its attempt (1 on the first run;
/// a rerun already counted), and a child task id for an agent step.
fn start_step(run: &mut WorkflowRun, idx: usize) {
    let step = run.definition.steps[idx].clone();
    let input = resolved_step_input_with(
        &step,
        &run.context,
        run.step_runs[idx].input_override.as_ref(),
    );
    let sr = &mut run.step_runs[idx];
    sr.status = TaskStatus::Running;
    sr.started_at = Some(Utc::now());
    sr.completed_at = None;
    sr.input = Some(input);
    sr.mark = None;
    sr.error = None;
    sr.result = None;
    sr.items = None;
    sr.script_calls = vec![];
    if sr.attempt == 0 {
        sr.attempt = 1;
    }
    if step.for_each.is_none()
        && matches!(step.kind, StepKind::AgentRun { .. } | StepKind::Llm { .. })
    {
        sr.child_task_id = Some(uuid::Uuid::new_v4().to_string());
    }
}

/// Run step `idx` (started): once, or once per item of its `for_each`.
async fn execute_started(
    run: &mut WorkflowRun,
    idx: usize,
    step: &WorkflowStep,
    context: &Arc<ExecutorContext>,
    workflow_store: &Option<Arc<dyn WorkflowStore>>,
    run_task_id: &str,
) -> StepResult {
    if step.for_each.is_some() {
        return run_for_each(run, idx, step, context, workflow_store, run_task_id).await;
    }
    let step_context = build_step_context(step, run, context).await;
    crate::agent::workflow_step_exec::execute_step_as(
        step,
        &step_context,
        context.clone(),
        run.step_runs[idx].child_task_id.clone(),
    )
    .await
    .unwrap_or_else(|e| StepResult::failed(&e))
}

/// An item's result as the step row's `items` keep it: whole when small, else
/// `{truncated: true, bytes, preview}` (the step's output keeps the whole result).
pub(crate) fn capped_item_result(v: &serde_json::Value) -> serde_json::Value {
    let text = v.to_string();
    if text.len() <= distri_workflow::FOR_EACH_ITEM_RESULT_MAX_BYTES {
        return v.clone();
    }
    let mut cut = distri_workflow::FOR_EACH_ITEM_RESULT_MAX_BYTES / 2;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    serde_json::json!({"truncated": true, "bytes": text.len(), "preview": &text[..cut]})
}

fn item_state(index: usize) -> ForEachItem {
    ForEachItem {
        index,
        status: "pending".into(),
        result: None,
        error: None,
        child_task_id: None,
    }
}

/// A `for_each` step: the step's kind once per item, `concurrency` at a time, in order. The
/// result is the array of per-item results. A failing item follows the step's `on_failure`:
/// `continue` keeps `{ok: false, error}` in its slot; `pause` and `fail` stop at it (the step
/// fails with `item <k>: …`, which parks the run under `pause`). The items' progress is kept on
/// the step row.
async fn run_for_each(
    run: &mut WorkflowRun,
    idx: usize,
    step: &WorkflowStep,
    context: &Arc<ExecutorContext>,
    workflow_store: &Option<Arc<dyn WorkflowStore>>,
    run_task_id: &str,
) -> StepResult {
    let Some(fe) = step.for_each.clone() else {
        return StepResult::failed("not a for_each step");
    };
    if let Some(kind) = step.for_each_refused() {
        return StepResult::failed(&format!("for_each is not supported on {kind} steps"));
    }
    let items = match for_each_items(fe.items_expr(), &run.context) {
        Ok(items) => items,
        Err(e) => return StepResult::failed(&e),
    };
    if items.len() > fe.max() {
        return StepResult::failed(&format!(
            "for_each: {} items is more than its max of {}",
            items.len(),
            fe.max()
        ));
    }
    let n = items.len();
    let as_name = fe.as_name().to_string();
    let override_input = run.step_runs[idx].input_override.clone();
    let mut states: Vec<ForEachItem> = (0..n).map(item_state).collect();
    let mut slots = vec![serde_json::Value::Null; n];
    let mut calls = Vec::new();
    run.step_runs[idx].items = Some(states.clone());
    upsert_step_state(workflow_store, run_task_id, row_of(run, idx)).await;

    let needs_child = matches!(step.kind, StepKind::AgentRun { .. } | StepKind::Llm { .. });
    let mut start = 0;
    while start < n {
        let end = (start + fe.concurrency()).min(n);
        let mut contexts = Vec::with_capacity(end - start);
        let mut children = Vec::with_capacity(end - start);
        for k in start..end {
            let item_run_ctx = with_item(&run.context, &as_name, &items[k], k);
            let mut ctx = step_input_context(step, &item_run_ctx, override_input.as_ref());
            // `{item}` and `{index}` resolve in the kind's templates also when the step maps
            // its input.
            add_item(&mut ctx, &as_name, &items[k], k);
            add_env(&mut ctx, context).await;
            contexts.push(ctx);
            let child = needs_child.then(|| uuid::Uuid::new_v4().to_string());
            states[k].status = "running".into();
            states[k].child_task_id = child.clone();
            children.push(child);
        }
        run.step_runs[idx].items = Some(states.clone());
        upsert_step_state(workflow_store, run_task_id, row_of(run, idx)).await;

        let results =
            futures::future::join_all(contexts.iter().zip(children).map(|(ctx, child)| {
                crate::agent::workflow_step_exec::execute_step_as(step, ctx, context.clone(), child)
            }))
            .await;

        let mut stop: Option<(usize, String)> = None;
        for (k, r) in (start..end).zip(results) {
            let r = r.unwrap_or_else(|e| StepResult::failed(&e));
            calls.extend(r.script_calls.iter().cloned());
            if r.status == TaskStatus::Failed {
                let error = r.error.clone().unwrap_or_else(|| "failed".to_string());
                states[k].error = Some(error.clone());
                match step.on_failure {
                    OnFailure::Continue => {
                        let mut obj = r
                            .result
                            .and_then(|v| v.as_object().cloned())
                            .unwrap_or_default();
                        obj.insert("ok".into(), serde_json::Value::Bool(false));
                        obj.insert("error".into(), serde_json::Value::String(error));
                        let slot = serde_json::Value::Object(obj);
                        states[k].status = "failed".into();
                        states[k].result = Some(capped_item_result(&slot));
                        slots[k] = slot;
                    }
                    OnFailure::Pause if can_pause(context, workflow_store) => {
                        states[k].status = "paused".into();
                        stop = stop.or(Some((k, error)));
                    }
                    _ => {
                        states[k].status = "failed".into();
                        stop = stop.or(Some((k, error)));
                    }
                }
            } else {
                let value = r.result.unwrap_or(serde_json::Value::Null);
                states[k].status = "completed".into();
                states[k].result = Some(capped_item_result(&value));
                slots[k] = value;
            }
        }
        run.step_runs[idx].items = Some(states.clone());
        upsert_step_state(workflow_store, run_task_id, row_of(run, idx)).await;
        if let Some((k, error)) = stop {
            let mut failed = StepResult::failed(&format!("item {k}: {error}"));
            failed.script_calls = calls;
            return failed;
        }
        start = end;
    }
    let mut done = StepResult::done(serde_json::Value::Array(slots));
    done.script_calls = calls;
    done
}

/// Park the run at the person step `idx` (started): the question goes to the host's hook.
async fn ask_person(
    run: &mut WorkflowRun,
    context: &Arc<ExecutorContext>,
    workflow_store: &Option<Arc<dyn WorkflowStore>>,
    run_task_id: &str,
    idx: usize,
) -> Result<TaskStatus, String> {
    let step = run.definition.steps[idx].clone();
    let StepKind::Person {
        to,
        deadline_secs,
        notify_after_secs,
        ..
    } = &step.kind
    else {
        return Err("not a person step".into());
    };
    let input = run.step_runs[idx].input.clone().unwrap_or_default();
    let audience = step_audience(
        to.as_ref(),
        &run.context,
        workflow_store,
        run_task_id,
        &step.id,
    )
    .await;
    let attached = super::workflow_ops::attach_target_for(&audience);
    let audience_strings: Vec<String> = audience.iter().map(|a| a.as_string()).collect();
    let ask = serde_json::json!({
        "text": input.get("ask").cloned().unwrap_or_default(),
        "to": audience_strings.join(", "),
        "audience": audience_strings,
        "buttons": input.get("buttons").cloned().unwrap_or(serde_json::json!([])),
        "input_schema": input.get("input_schema").cloned().unwrap_or_default(),
    });
    let mut request = serde_json::Map::new();
    request.insert("audience".into(), serde_json::json!(audience_strings));
    park_at_with(
        run,
        context,
        workflow_store,
        run_task_id,
        idx,
        PauseReason::Person,
        None,
        ParkExtra {
            ask: Some(ask),
            deadline_secs: *deadline_secs,
            attached: Some(attached),
            request,
            notify_after_secs: Some(
                notify_after_secs.unwrap_or(distri_types::audience::DEFAULT_NOTIFY_AFTER_SECS),
            ),
            ..Default::default()
        },
    )
    .await
}

/// Park the run at the client tool step `idx` (started): a `client_tool` pending call with
/// `request: {tool, input, waits_on_person, background: true, audience, notify_at}` that an open
/// client in the audience runs. Its result completes the step.
async fn park_client_tool(
    run: &mut WorkflowRun,
    context: &Arc<ExecutorContext>,
    workflow_store: &Option<Arc<dyn WorkflowStore>>,
    run_task_id: &str,
    idx: usize,
) -> Result<TaskStatus, String> {
    let step = run.definition.steps[idx].clone();
    let StepKind::ClientTool {
        tool,
        to,
        waits_on_person,
        notify_after_secs,
        deadline_secs,
        ..
    } = &step.kind
    else {
        return Err("not a client_tool step".into());
    };
    let resolved = run.step_runs[idx].input.clone().unwrap_or_default();
    // The tool is the definition's (templated against the run), never a rerun override's.
    let tool_name = distri_workflow::resolve::resolve_template(tool, &run.context)
        .trim()
        .to_string();
    let tool_input = resolved
        .get("input")
        .cloned()
        .filter(|v| !v.is_null())
        .unwrap_or_else(|| serde_json::json!({}));
    let audience = step_audience(
        to.as_ref(),
        &run.context,
        workflow_store,
        run_task_id,
        &step.id,
    )
    .await;
    let mut request = serde_json::Map::new();
    request.insert("tool".into(), serde_json::json!(tool_name));
    request.insert("input".into(), tool_input);
    request.insert("waits_on_person".into(), serde_json::json!(waits_on_person));
    request.insert("background".into(), serde_json::json!(true));
    request.insert(
        "audience".into(),
        serde_json::json!(audience.iter().map(|a| a.as_string()).collect::<Vec<_>>()),
    );
    park_at_with(
        run,
        context,
        workflow_store,
        run_task_id,
        idx,
        PauseReason::ClientTool,
        None,
        ParkExtra {
            deadline_secs: *deadline_secs,
            fallback_deadline_secs: Some(
                distri_types::audience::DEFAULT_WORKFLOW_CLIENT_TOOL_DEADLINE_SECS,
            ),
            kind: Some(distri_types::PendingCallKind::ClientTool),
            tool_name: Some(tool_name),
            request,
            notify_after_secs: Some(
                notify_after_secs.unwrap_or(distri_types::audience::DEFAULT_NOTIFY_AFTER_SECS),
            ),
            ..Default::default()
        },
    )
    .await
}

/// Drive a `WorkflowRun` to its next terminal or parked state.
///
/// Returns the new top-level `TaskStatus`:
///   - `Completed` — every step `Completed` or `Canceled`.
///   - `Failed` — at least one step `Failed` AND no further pending
///     step has a clear path forward (or `has_failed()` and we chose
///     to stop the workflow).
///   - `InputRequired` — the run parked: on a wait-style step (the caller
///     persists the `wait_task_id`), or on a pause (`on_failure: pause`, a
///     breakpoint, or a requested pause). An operation re-enters the loop.
///
/// `create_wait_task` is the closure the workflow agent uses to mint
/// a child `Task` with `InputRequired` for a wait step. The driver
/// calls it lazily — only when it actually parks.
pub(crate) async fn run_to_completion<F, Fut>(
    run: &mut WorkflowRun,
    context: &Arc<ExecutorContext>,
    workflow_store: &Option<Arc<dyn WorkflowStore>>,
    run_task_id: &str,
    create_wait_task: F,
) -> Result<TaskStatus, String>
where
    F: Fn() -> Fut + Send + Sync,
    Fut: std::future::Future<Output = Option<String>> + Send,
{
    // Resumed runs were created before; make sure branch edges are there too.
    run.definition.add_branch_dependencies();
    run.detect_cycles()?;

    loop {
        match run.status {
            TaskStatus::Completed | TaskStatus::Failed | TaskStatus::InputRequired => {
                return Ok(run.status.clone());
            }
            _ => {}
        }

        if run.is_complete() {
            run.status = if run.has_failed() {
                TaskStatus::Failed
            } else {
                TaskStatus::Completed
            };
            return Ok(run.status.clone());
        }

        // `skip_if` / `when` are evaluated once a step's dependencies are done (so they can
        // read `{steps.<dep>.x}`); a skipped step counts as done for its dependents.
        let ready: Vec<usize> = run.runnable_steps().into_iter().map(|(i, _)| i).collect();
        let mut skipped_any = false;
        for i in ready {
            let step = &run.definition.steps[i];
            let skip = step
                .skip_if
                .as_deref()
                .is_some_and(|e| resolve::evaluate_skip_condition(e, &run.context))
                || step
                    .when
                    .as_deref()
                    .is_some_and(|e| !resolve::evaluate_expression(e, &run.context));
            if skip {
                mark_skipped(run, workflow_store, run_task_id, i).await;
                skipped_any = true;
            }
        }
        if skipped_any {
            continue;
        }

        let runnable: Vec<(usize, String, StepExecution, WorkflowStep)> = run
            .runnable_steps()
            .into_iter()
            .map(|(i, s)| (i, s.id.clone(), s.execution, s.clone()))
            .collect();

        if runnable.is_empty() {
            if run.is_stuck() {
                run.status = TaskStatus::Failed;
                return Ok(TaskStatus::Failed);
            }
            // No runnable steps and not stuck — nothing more we can do
            // this iteration. (Shouldn't be reachable in practice since
            // is_complete would have caught it.)
            return Ok(run.status.clone());
        }

        // Requirement check — mark blocked steps Failed.
        let mut executable = Vec::new();
        for (idx, step_id, exec, step) in runnable {
            let unmet = unmet_requirements(&step);
            if !unmet.is_empty() {
                let missing: Vec<String> = unmet.iter().map(|r| r.skill.clone()).collect();
                run.step_runs[idx].status = TaskStatus::Failed;
                run.step_runs[idx].error = Some(format!("Missing skills: {}", missing.join(", ")));
                run.step_runs[idx].completed_at = Some(Utc::now());
                upsert_step_state(workflow_store, run_task_id, row_of(run, idx)).await;
            } else {
                executable.push((idx, step_id, exec, step));
            }
        }

        if executable.is_empty() {
            // Everything runnable was blocked — re-evaluate next iter.
            continue;
        }

        // Pauses before a step: a requested pause (read fresh from the store, so a
        // `POST …/pause` during the run is seen), a run-level breakpoint, or `pause_before`.
        if can_pause(context, workflow_store) {
            let (breakpoints, pause_requested) = match workflow_store.as_ref() {
                Some(store) => match store.get_run(run_task_id).await {
                    Ok(Some(st)) => (st.breakpoints, st.pause_requested),
                    _ => (vec![], false),
                },
                None => (vec![], false),
            };
            let parked = executable.iter().find_map(|(idx, ..)| {
                pause_before(run, *idx, &breakpoints, pause_requested).map(|r| (*idx, r))
            });
            if let Some((idx, reason)) = parked {
                return park_at(run, context, workflow_store, run_task_id, idx, reason, None).await;
            }
        }

        // A person or client_tool step parks the run until someone answers (a pause with
        // reason `person` / `client_tool`).
        if let Some((idx, step_id, _, step)) = executable
            .iter()
            .find(|(_, _, _, s)| {
                matches!(
                    s.kind,
                    StepKind::Person { .. } | StepKind::ClientTool { .. }
                )
            })
            .cloned()
        {
            let kind_name = if matches!(step.kind, StepKind::ClientTool { .. }) {
                "client_tool"
            } else {
                "person"
            };
            start_step(run, idx);
            run.status = TaskStatus::Running;
            run.current_step = idx;
            upsert_step_state(workflow_store, run_task_id, row_of(run, idx)).await;
            emit_step_started(context, &step_id, idx).await;
            let refusal = if step.for_each.is_some() {
                Some(format!("for_each is not supported on {kind_name} steps"))
            } else if !can_pause(context, workflow_store) {
                Some(format!(
                    "{kind_name} steps need a run store to wait for the answer"
                ))
            } else {
                None
            };
            if let Some(error) = refusal {
                commit_step(
                    run,
                    workflow_store,
                    run_task_id,
                    context,
                    idx,
                    StepResult::failed(&error),
                )
                .await;
                if run.has_failed() {
                    run.status = TaskStatus::Failed;
                    return Ok(TaskStatus::Failed);
                }
                continue;
            }
            return if kind_name == "client_tool" {
                park_client_tool(run, context, workflow_store, run_task_id, idx).await
            } else {
                ask_person(run, context, workflow_store, run_task_id, idx).await
            };
        }

        // Wait-style steps park the run. Pick the first one (parallel
        // execution of wait steps would race the parking semantics).
        let (wait_steps, non_wait): (Vec<_>, Vec<_>) = executable
            .into_iter()
            .partition(|(_, _, _, step)| step_is_wait(step));

        if let Some((idx, step_id, _, step)) = wait_steps.into_iter().next() {
            start_step(run, idx);
            run.step_runs[idx].status = TaskStatus::InputRequired;
            run.status = TaskStatus::InputRequired;
            run.current_step = idx;

            // Mint a child Task representing the wait so external
            // parties can resume via /complete-tool or A2A message/send.
            let wait_task_id = create_wait_task().await;

            let (message, schema) = match &step.kind {
                StepKind::WaitForInput { message, schema } => (message.clone(), schema.clone()),
                _ => (String::new(), None),
            };

            // Emit a StepStarted (so the UI shows the step's started)
            // followed by an InputRequired marker so the SSE consumer
            // can render the wait state.
            emit_step_started(context, &step_id, idx).await;
            context
                .emit(AgentEventType::TextMessageContent {
                    message_id: uuid::Uuid::new_v4().to_string(),
                    step_id: step_id.clone(),
                    delta: format!(
                        "\n⏸ Workflow parked at step `{}` ({}) — awaiting input.\n",
                        step_id, message
                    ),
                    stripped_content: None,
                })
                .await;

            let mut row = row_of(run, idx);
            row.wait_task_id = wait_task_id;
            row.result = schema.map(|s| serde_json::json!({"schema": s}));
            upsert_step_state(workflow_store, run_task_id, row).await;

            return Ok(TaskStatus::InputRequired);
        }

        let (parallel, sequential): (Vec<_>, Vec<_>) = non_wait
            .into_iter()
            .partition(|(_, _, exec, _)| *exec == StepExecution::Parallel);

        if !parallel.is_empty() {
            for (idx, step_id, _, step) in &parallel {
                start_step(run, *idx);
                run.status = TaskStatus::Running;
                upsert_step_state(workflow_store, run_task_id, row_of(run, *idx)).await;
                emit_step_started(context, step_id, *idx).await;
                let resolved =
                    execute_started(run, *idx, step, context, workflow_store, run_task_id).await;
                if let Committed::Pause(error) =
                    commit_step(run, workflow_store, run_task_id, context, *idx, resolved).await
                {
                    return park_at(
                        run,
                        context,
                        workflow_store,
                        run_task_id,
                        *idx,
                        PauseReason::Failed,
                        Some(error),
                    )
                    .await;
                }
            }
            continue;
        }

        // Sequential — pick the first.
        if let Some((idx, step_id, _, step)) = sequential.into_iter().next() {
            start_step(run, idx);
            run.status = TaskStatus::Running;
            run.current_step = idx;
            upsert_step_state(workflow_store, run_task_id, row_of(run, idx)).await;
            emit_step_started(context, &step_id, idx).await;
            let resolved =
                execute_started(run, idx, &step, context, workflow_store, run_task_id).await;
            if let Committed::Pause(error) =
                commit_step(run, workflow_store, run_task_id, context, idx, resolved).await
            {
                return park_at(
                    run,
                    context,
                    workflow_store,
                    run_task_id,
                    idx,
                    PauseReason::Failed,
                    Some(error),
                )
                .await;
            }

            // If we just failed, terminate (matches the prior runner's
            // "failure stops workflow" semantics).
            if run.has_failed() {
                run.status = TaskStatus::Failed;
                return Ok(TaskStatus::Failed);
            }
        }
    }
}

fn step_is_wait(step: &WorkflowStep) -> bool {
    matches!(step.kind, StepKind::WaitForInput { .. })
}
