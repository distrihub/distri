//! WorkflowAgent — executes a workflow DAG as an agent.
//!
//! Instead of an LLM loop, this agent runs workflow steps in dependency order,
//! streaming events through the standard ExecutorContext event channel.

use crate::{
    agent::{
        types::{AgentDag, AgentHooks, BaseAgent, DagNode},
        ExecutorContext, InvokeResult,
    },
    types::Message,
    AgentError,
};
use async_trait::async_trait;
use distri_types::configuration::WorkflowAgentDefinition;
use distri_workflow::*;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Typed input envelope for workflow agent invocation.
///
/// Workflow-control fields (entry_point) are parsed explicitly;
/// everything else is forwarded as the workflow's user input via `#[serde(flatten)]`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WorkflowInput {
    /// Optional entry point ID to start the workflow from a specific step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry_point: Option<String>,

    /// Run-level breakpoints: the run pauses before each of these steps.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub breakpoints: Vec<String>,

    /// What started the run (`{kind, detail?}`, e.g. `{"kind": "schedule", "detail": "09:07"}`),
    /// set by the host's entry paths. A control field like `entry_point`: it is kept on the run
    /// state (`WorkflowExecutionState::trigger`), not in the workflow's input, so an
    /// `input_schema` never sees it.
    #[serde(rename = "_trigger", default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<serde_json::Value>,

    /// All remaining fields are forwarded as workflow user input.
    #[serde(flatten)]
    pub data: serde_json::Value,
}

/// A workflow-based agent that executes a workflow DAG.
#[derive(Clone, Debug)]
pub struct WorkflowAgent {
    pub definition: WorkflowAgentDefinition,
    pub hooks: Arc<dyn AgentHooks>,
}

impl WorkflowAgent {
    pub fn new(definition: WorkflowAgentDefinition, hooks: Arc<dyn AgentHooks>) -> Self {
        Self { definition, hooks }
    }
}

/// Create a child `Task` under the run task representing a parked
/// wait-style step. The returned `task_id` becomes the step row's
/// `wait_task_id`, and is what an external party uses to resume the
/// workflow via `/complete-tool` or A2A `message/send` with `taskId`.
pub(crate) async fn create_wait_task(
    context: &Arc<ExecutorContext>,
    run_task_id: &str,
) -> Option<String> {
    use distri_types::stores::CreateTaskInput;
    let orchestrator = context.orchestrator.as_ref()?;
    let task_store = orchestrator.stores.task_store.clone();
    let wait_task_id = uuid::Uuid::new_v4().to_string();
    let input = CreateTaskInput::local(&context.thread_id)
        .with_id(&wait_task_id)
        .with_status(distri_types::TaskStatus::InputRequired);
    if let Err(e) = task_store.create_task(input).await {
        tracing::warn!(
            error = %e,
            run_task_id,
            "wait-task create_task failed"
        );
        return None;
    }
    if let Err(e) = task_store
        .update_parent_task(&wait_task_id, Some(run_task_id))
        .await
    {
        tracing::warn!(
            error = %e,
            run_task_id,
            wait_task_id = %wait_task_id,
            "wait-task update_parent_task failed"
        );
    }
    Some(wait_task_id)
}

use distri_types::channel_commands::{ChannelButton, ChannelReply, ReplyButtonSpec};

/// Resolve a `StepKind::Reply` into a concrete `ChannelReply` against
/// the workflow context. `buttons_from` resolves to an array; each
/// element is bound under `item` for `button_template` interpolation
/// using the `{item.x}` namespace (supported by `distri_workflow::resolve`).
pub(crate) fn resolve_reply_step(
    text: &str,
    buttons: &[Vec<ReplyButtonSpec>],
    buttons_from: &Option<String>,
    button_template: &Option<ReplyButtonSpec>,
    wf_context: &serde_json::Value,
) -> ChannelReply {
    fn spec_to_button(spec: &ReplyButtonSpec, ctx: &serde_json::Value) -> ChannelButton {
        let s = |v: &str| distri_workflow::resolve::resolve_template(v, ctx);
        match spec {
            ReplyButtonSpec::Url { label, url } => ChannelButton::Url {
                label: s(label),
                url: s(url),
            },
            ReplyButtonSpec::WebApp { label, url } => ChannelButton::WebApp {
                label: s(label),
                url: s(url),
            },
            ReplyButtonSpec::Callback {
                label,
                callback_data,
            } => ChannelButton::Callback {
                label: s(label),
                callback_data: s(callback_data),
            },
        }
    }

    let mut rows: Vec<Vec<ChannelButton>> = buttons
        .iter()
        .map(|row| row.iter().map(|b| spec_to_button(b, wf_context)).collect())
        .collect();

    if let (Some(path), Some(tmpl)) = (buttons_from, button_template) {
        let resolved = distri_workflow::resolve::resolve_value(
            &serde_json::Value::String(path.clone()),
            wf_context,
        );
        if let serde_json::Value::Array(items) = resolved {
            for item in items {
                // Bind the element under `item` so `{item.x}` resolves
                // via the `item` namespace in distri_workflow::resolve.
                let mut item_ctx = wf_context.clone();
                if let Some(obj) = item_ctx.as_object_mut() {
                    obj.insert("item".to_string(), item);
                }
                rows.push(vec![spec_to_button(tmpl, &item_ctx)]);
            }
        }
    }

    ChannelReply {
        text: distri_workflow::resolve::resolve_template(text, wf_context),
        buttons: rows,
    }
}

#[async_trait]
impl BaseAgent for WorkflowAgent {
    async fn invoke_stream(
        &self,
        mut message: Message,
        context: Arc<ExecutorContext>,
    ) -> Result<InvokeResult, AgentError> {
        // Create OTel span for this workflow execution
        self.hooks
            .before_execute(&mut message, context.clone())
            .await
            .map_err(|e| AgentError::Execution(e.to_string()))?;
        // Mark as workflow execution so the span gets the right execution_type label
        self.hooks.mark_run_as_workflow(&context.run_id);
        let agent_span = context
            .take_otel_agent_span()
            .unwrap_or_else(tracing::Span::none);

        use tracing::Instrument as _;
        let result = self
            .run_workflow(message, context.clone())
            .instrument(agent_span)
            .await;

        // A run that errored before or around the driver (bad definition,
        // cycle, invalid input) ends Failed with its error as the terminal
        // event; a cancel is recorded by whoever canceled it.
        if let Err(e) = &result {
            if !matches!(e, AgentError::Canceled)
                && !matches!(
                    context.get_status().await,
                    Some(distri_types::TaskStatus::Canceled)
                )
            {
                context
                    .update_status(distri_types::TaskStatus::Failed)
                    .await;
                if let Some(store) = context
                    .orchestrator
                    .as_ref()
                    .and_then(|o| o.workflow_store.clone())
                {
                    let _ = store
                        .set_run_status(&context.task_id, &distri_types::TaskStatus::Failed)
                        .await;
                }
                context
                    .emit(distri_types::AgentEventType::RunError {
                        message: e.to_string(),
                        code: Some(crate::a2a::agent_run_error_code(e).to_string()),
                        usage: Some(context.get_total_usage().await),
                    })
                    .await;
            }
            return result;
        }

        // Emit RunFinished so OtelHooks records output.value and usage
        let usage = context.get_total_usage().await;
        let success = !matches!(
            context.get_status().await,
            Some(distri_types::TaskStatus::Failed)
        );
        context
            .emit(distri_types::AgentEventType::RunFinished {
                success,
                total_steps: 0,
                failed_steps: 0,
                usage: Some(usage),
                context_budget: None,
            })
            .await;

        result
    }

    fn clone_box(&self) -> Box<dyn BaseAgent> {
        Box::new(self.clone())
    }

    fn get_name(&self) -> &str {
        &self.definition.name
    }

    fn get_description(&self) -> &str {
        &self.definition.description
    }

    fn get_definition(&self) -> distri_types::configuration::AgentConfig {
        distri_types::configuration::AgentConfig::WorkflowAgent(self.definition.clone())
    }

    fn get_tools(&self) -> Vec<Arc<dyn distri_types::Tool>> {
        vec![]
    }

    fn get_dag(&self) -> AgentDag {
        let steps: Vec<serde_json::Value> = self
            .definition
            .definition
            .get("steps")
            .and_then(|s| s.as_array())
            .cloned()
            .unwrap_or_default();

        let nodes = steps
            .iter()
            .map(|step| {
                let id = step["id"].as_str().unwrap_or("unknown").to_string();
                let label = step["label"].as_str().unwrap_or(&id).to_string();
                let kind = step["kind"]["type"]
                    .as_str()
                    .unwrap_or("unknown")
                    .to_string();
                let deps: Vec<String> = step["depends_on"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();

                DagNode {
                    id,
                    name: label,
                    node_type: format!("workflow_{}", kind),
                    dependencies: deps,
                    metadata: step.clone(),
                }
            })
            .collect();

        AgentDag {
            nodes,
            agent_name: self.definition.name.clone(),
            description: self.definition.description.clone(),
        }
    }
}

/// The run context as it is kept in the workflow store: without the `env` namespace, which
/// holds resolved connection tokens and secrets. A sync webhook answers with the kept context
/// and the run page reads it; a resume refills `env` from the executor context.
pub(crate) fn context_to_keep(context: &serde_json::Value) -> serde_json::Value {
    let mut kept = context.clone();
    if let Some(obj) = kept.as_object_mut() {
        obj.remove("env");
    }
    kept
}

/// Hydrate an in-memory `WorkflowRun` from the persisted
/// `WorkflowExecutionState` + per-step rows. Used on resume so the
/// runner picks up exactly where the previous invocation parked.
///
/// `WorkflowRun.status` is forced to `Running` (the resume itself
/// flips the parked run back) and each `step_run` is populated from
/// the corresponding stored `WorkflowStepState` by `step_id`. Steps
/// with no stored row are left at their fresh defaults (`Pending`).
///
/// The step rows are the truth for step outputs: `context.steps.<id>` is rebuilt from them,
/// so an output set by an operation (`complete`), a skip (`null`) or a reset (`rerun`, the
/// entry removed) reaches the steps after it.
pub(crate) fn hydrate_run(
    state: WorkflowExecutionState,
    step_states: Vec<WorkflowStepState>,
) -> WorkflowRun {
    let mut run = WorkflowRun::new(state.definition);
    run.context = state.context;
    run.status = distri_types::TaskStatus::Running;
    if !run.context.is_object() {
        run.context = serde_json::json!({});
    }
    for (i, step) in run.definition.steps.iter().enumerate() {
        let Some(saved) = step_states.iter().find(|s| s.step_id == step.id) else {
            continue;
        };
        let sr = &mut run.step_runs[i];
        sr.status = saved.status.clone();
        sr.result = saved.result.clone();
        sr.error = saved.error.clone();
        sr.started_at = saved.started_at;
        sr.completed_at = saved.completed_at;
        sr.input = saved.input.clone();
        sr.mark = saved.mark;
        sr.attempt = saved.attempt;
        sr.child_task_id = saved.child_task_id.clone();
        sr.input_override = saved.input_override.clone();
        sr.released = saved.released;
        sr.items = saved.items.clone();
        sr.script_calls = saved.script_calls.clone();

        let steps = run
            .context
            .as_object_mut()
            .expect("context is an object")
            .entry("steps")
            .or_insert(serde_json::json!({}));
        if !steps.is_object() {
            *steps = serde_json::json!({});
        }
        let steps = steps.as_object_mut().expect("steps is an object");
        match (&saved.status, saved.mark) {
            (_, Some(StepMark::Skipped)) => {
                steps.insert(step.id.clone(), serde_json::Value::Null);
            }
            (distri_types::TaskStatus::Completed, _) => {
                steps.insert(
                    step.id.clone(),
                    saved.result.clone().unwrap_or(serde_json::Value::Null),
                );
            }
            // Skipped by a branch, `when` or the entry point: whatever the context had (a
            // preset result) stays.
            (distri_types::TaskStatus::Canceled, _) => {}
            // Not done (pending after a reset, running, paused, failed): no output.
            _ => {
                steps.remove(&step.id);
            }
        }
    }
    run
}

impl WorkflowAgent {
    /// Core workflow execution logic, instrumented under the OTel agent span.
    ///
    /// Two paths:
    ///   - **Fresh run** — no `WorkflowExecutionState` for this task
    ///     id. Parse the message as `WorkflowInput`, validate, apply
    ///     entry point, persist the new state, drive the runner.
    ///   - **Resume** — `WorkflowExecutionState` already exists for
    ///     this task id (set by a previous invocation that parked).
    ///     Hydrate `WorkflowRun` from it + the stored step rows and
    ///     drive the runner from the parked frontier. Input parsing
    ///     is skipped — the resume trigger is allowed to send an
    ///     empty message.
    async fn run_workflow(
        &self,
        message: Message,
        context: Arc<ExecutorContext>,
    ) -> Result<InvokeResult, AgentError> {
        // Save user message to thread (like StandardAgent does)
        context.save_message(&message).await;
        context
            .update_status(distri_types::TaskStatus::Running)
            .await;

        let workflow_store = context
            .orchestrator
            .as_ref()
            .and_then(|o| o.workflow_store.clone());

        // Resume detection: a stored state for this task id means the
        // previous invocation parked. Hydrate from it.
        let saved_state = match workflow_store.as_ref() {
            Some(store) => store.get_run(&context.task_id).await.ok().flatten(),
            None => None,
        };

        let mut run = if let Some(saved) = saved_state {
            tracing::info!(
                task_id = %context.task_id,
                "resuming workflow from workflow_store"
            );
            let step_states = workflow_store
                .as_ref()
                .map(|s| s.list_steps(&context.task_id))
                .unwrap()
                .await
                .unwrap_or_default();
            let mut run = hydrate_run(saved, step_states);
            // A resumed run has not completed (again) yet: a result kept from an earlier
            // completion is not its result, whatever happens next.
            if let Some(ctx_obj) = run.context.as_object_mut() {
                ctx_obj.remove("result");
            }
            run
        } else {
            // Fresh run: parse input + apply entry point.
            let definition: WorkflowDefinition =
                serde_json::from_value(self.definition.definition.clone()).map_err(|e| {
                    AgentError::Execution(format!("Invalid workflow definition: {}", e))
                })?;
            let workflow_input: WorkflowInput = message
                .parts
                .iter()
                .find_map(|p| {
                    if let distri_types::Part::Text(text) = p {
                        serde_json::from_str::<WorkflowInput>(text).ok()
                    } else {
                        None
                    }
                })
                .unwrap_or_default();

            let entry_point_for_record = workflow_input.entry_point.clone();
            let breakpoints_for_record = workflow_input.breakpoints.clone();
            let trigger_for_record = workflow_input.trigger.clone();
            let input_for_record = workflow_input.data.clone();

            let mut run = WorkflowRun::new(definition);
            run = run
                .with_input(workflow_input.data)
                .map_err(AgentError::Validation)?;

            if let Some(entry_id) = workflow_input.entry_point {
                run = run
                    .apply_entry_point(&entry_id)
                    .map_err(AgentError::Validation)?;
            }

            // Persist initial WorkflowExecutionState (definition
            // snapshot + entry point + input + initial context +
            // tenant context). The tenant fields (user_id,
            // workspace_id) are snapshotted at run start so resume
            // can rebuild an ExecutorContext without an upstream
            // task-store lookup.
            if let Some(store) = workflow_store.as_ref() {
                let state = WorkflowExecutionState::new(
                    &context.task_id,
                    &context.agent_id,
                    &context.thread_id,
                    &context.user_id,
                    run.definition.clone(),
                )
                .with_workspace_id(context.workspace_id.clone())
                .with_end_user_key(context.identity.end_user_key.clone())
                .with_entry_point(entry_point_for_record)
                .with_breakpoints(breakpoints_for_record)
                .with_trigger(trigger_for_record)
                // The default audience reads this, never the input's `_trigger`.
                .with_trigger_kind(context.trigger_kind.clone())
                .with_input(input_for_record)
                .with_context(context_to_keep(&run.context));
                if let Err(e) = store.create_run(state).await {
                    tracing::warn!(
                        error = %e,
                        task_id = %context.task_id,
                        "workflow_store create_run failed; continuing without persistence"
                    );
                }
            }

            run
        };

        if let Some(store) = workflow_store.as_ref() {
            let _ = store
                .set_run_status(&context.task_id, &distri_types::TaskStatus::Running)
                .await;
        }

        // Refresh env namespace from current executor context — fresh
        // values on every invocation (resume picks up any new env
        // vars set since the previous park).
        if let Some(ctx_obj) = run.context.as_object_mut() {
            let env: &mut serde_json::Map<String, serde_json::Value> = ctx_obj
                .entry("env")
                .or_insert(serde_json::json!({}))
                .as_object_mut()
                .unwrap();
            let env_vars = context.env_vars.read().await;
            for (k, v) in env_vars.iter() {
                env.insert(k.clone(), serde_json::Value::String(v.clone()));
            }
        }

        // Load the workflow's state (kept between runs) as the `state` namespace.
        if let Some(orchestrator) = context.orchestrator.as_ref() {
            let key = distri_types::WorkflowStateKey::new(
                context.workspace_id.as_deref(),
                &context.agent_id,
            );
            match orchestrator.workflow_state_store.get_state(&key).await {
                Ok(state) => {
                    if let Some(ctx_obj) = run.context.as_object_mut() {
                        ctx_obj.insert("state".to_string(), state);
                    }
                }
                Err(e) => tracing::warn!(error = %e, "workflow state load failed"),
            }
        }

        // Drive the workflow directly. The driver walks the DAG,
        // calls `workflow_step_exec::execute_step` per node, emits
        // `AgentEventType::Step*` through `context.emit`, and persists
        // each step's `WorkflowStepState` via `workflow_store.upsert_step`.
        // Returns when the run reaches a terminal status or parks on a
        // wait-style step.
        let run_task_id_for_wait = context.task_id.clone();
        let context_for_wait = context.clone();
        let driven = super::workflow_driver::run_to_completion(
            &mut run,
            &context,
            &workflow_store,
            &context.task_id,
            move || {
                let ctx = context_for_wait.clone();
                let run_task_id = run_task_id_for_wait.clone();
                async move { create_wait_task(&ctx, &run_task_id).await }
            },
        )
        .await;
        let status = match driven {
            Ok(status) => status,
            Err(e) => {
                // The kept context loses any earlier result (the resume above dropped it).
                if let Some(store) = workflow_store.as_ref() {
                    if let Err(err) = store
                        .update_context(&context.task_id, context_to_keep(&run.context))
                        .await
                    {
                        tracing::warn!(error = %err, task_id = %context.task_id, "workflow_store update_context failed");
                    }
                }
                return Err(AgentError::Execution(e));
            }
        };
        // A completed run's result: the definition's `result` template, evaluated once over
        // the run's own `input` and `steps` (never `env` or `state`) and kept at
        // `context.result`, which the context saved below carries. A failed, canceled or
        // parked run has none (a result left from an earlier completion is dropped).
        // A run canceled while its steps finished is not completed.
        let completed =
            status == distri_types::TaskStatus::Completed && !context.is_canceled().await;
        let result = if completed {
            run.definition
                .evaluate_result(&context_to_keep(&run.context))
        } else {
            None
        };
        if let Some(ctx_obj) = run.context.as_object_mut() {
            match result {
                Some(result) => {
                    ctx_obj.insert("result".to_string(), result);
                }
                None => {
                    ctx_obj.remove("result");
                }
            }
        }
        let final_state = run;

        // The run's task carries its status (the conversation's status is
        // its newest task's): Completed / Failed, or InputRequired when it
        // parked on a wait step. Nothing else settles a workflow run.
        context.update_status(status.clone()).await;
        if let Some(store) = workflow_store.as_ref() {
            if let Err(e) = store.set_run_status(&context.task_id, &status).await {
                tracing::warn!(error = %e, task_id = %context.task_id, "workflow_store set_run_status failed");
            }
        }

        // Persist the final accumulated context back so the workflow
        // store reflects the terminal state (useful for debugging +
        // future resume).
        if let Some(workflow_store) = context
            .orchestrator
            .as_ref()
            .and_then(|o| o.workflow_store.clone())
        {
            if let Err(e) = workflow_store
                .update_context(&context.task_id, context_to_keep(&final_state.context))
                .await
            {
                tracing::warn!(
                    error = %e,
                    task_id = %context.task_id,
                    "workflow_store update_context failed"
                );
            }
        }

        let summary = serde_json::to_value(WorkflowRunSummary::from_run(&final_state, status))
            .map_err(|e| AgentError::Execution(format!("summary serialize: {e}")))?;

        let summary_text = serde_json::to_string_pretty(&summary).unwrap_or_default();

        // The summary is the run's final answer: the A2A layer persists it once
        // as the `is_final` message and sends it as the live trailing frame.
        context
            .set_final_result(Some(serde_json::Value::String(summary_text.clone())))
            .await;

        Ok(InvokeResult {
            content: Some(summary_text),
            tool_calls: vec![],
        })
    }
}

// Template resolution: uses distri_workflow::resolve (imported via `use distri_workflow::*`)

/// Convert the concatenated text output of a tool call into a structured JSON value.
///
/// If `result_text` is valid JSON it is returned as-is (preserving structured MCP
#[cfg(test)]
mod hydrate_tests {
    use super::*;
    use distri_types::TaskStatus;

    fn def() -> WorkflowDefinition {
        serde_json::from_value(serde_json::json!({
            "id": "d",
            "steps": [
                {"id": "x", "label": "X", "kind": {"type": "checkpoint", "message": "x"}},
                {"id": "y", "label": "Y", "depends_on": ["x"],
                 "kind": {"type": "set_state", "values": {"got": "{steps.x.value}"}}},
                {"id": "z", "label": "Z", "kind": {"type": "checkpoint", "message": "z"}},
                {"id": "w", "label": "W", "kind": {"type": "checkpoint", "message": "w"}}
            ]
        }))
        .unwrap()
    }

    /// `_trigger` is a control field: it is read off the input, never forwarded as data.
    #[test]
    fn trigger_is_a_control_field_not_input() {
        let input: WorkflowInput = serde_json::from_str(
            r#"{"entry_point":"go","_trigger":{"kind":"schedule","detail":"09:07"},"url":"x"}"#,
        )
        .unwrap();
        assert_eq!(
            input.trigger,
            Some(serde_json::json!({"kind": "schedule", "detail": "09:07"}))
        );
        assert_eq!(input.data, serde_json::json!({"url": "x"}));
        let none: WorkflowInput = serde_json::from_str(r#"{"url":"x"}"#).unwrap();
        assert!(none.trigger.is_none());
        let state = WorkflowExecutionState::new("run", "agent", "thread", "user", def())
            .with_trigger(input.trigger);
        let back: WorkflowExecutionState =
            serde_json::from_value(serde_json::to_value(&state).unwrap()).unwrap();
        assert_eq!(back.trigger.unwrap()["kind"], "schedule");
    }

    /// U4: an output set on a step row (by `complete`) reaches `context.steps.<id>` on resume,
    /// whatever the saved context said; a skipped step reads `null`; a reset step has none.
    #[test]
    fn u4_hydrate_rebuilds_context_steps_from_rows() {
        let state = WorkflowExecutionState::new("run", "agent", "thread", "user", def())
            .with_context(serde_json::json!({
                "steps": {"x": {"value": "stale"}, "z": {"old": true}, "w": "kept"}
            }));
        let rows = vec![
            WorkflowStepState {
                step_id: "x".into(),
                status: TaskStatus::Completed,
                result: Some(serde_json::json!({"value": "given"})),
                ..Default::default()
            },
            WorkflowStepState {
                step_id: "z".into(),
                status: TaskStatus::Pending,
                attempt: 2,
                ..Default::default()
            },
            WorkflowStepState {
                step_id: "w".into(),
                status: TaskStatus::Canceled,
                mark: Some(StepMark::Skipped),
                ..Default::default()
            },
        ];
        let run = hydrate_run(state, rows);
        assert_eq!(run.context["steps"]["x"]["value"], "given");
        assert!(run.context["steps"].get("z").is_none());
        assert!(run.context["steps"]["w"].is_null());
        assert_eq!(run.step_runs[2].attempt, 2);
        // A later step reads it.
        let y = &run.definition.steps[1];
        let resolved = distri_workflow::resolve::resolve_value(
            &serde_json::to_value(&y.kind).unwrap(),
            &run.context,
        );
        assert_eq!(resolved["values"]["got"], "given");
        assert_eq!(run.runnable_steps().len(), 2); // y (x done) and z (reset)
    }
}

#[cfg(test)]
mod reply_step_tests {
    use super::*;
    use distri_types::channel_commands::{ChannelButton, ReplyButtonSpec};

    #[test]
    fn resolves_static_text_and_buttons() {
        let ctx = serde_json::json!({
            "input": {}, "env": {},
            "steps": {"resume": {"result": {"navigate_to": "https://a.app/l/1"}}}
        });
        let buttons = vec![vec![ReplyButtonSpec::WebApp {
            label: "Continue".into(),
            url: "{steps.resume.result.navigate_to}".into(),
        }]];
        let reply = resolve_reply_step("Tap:", &buttons, &None, &None, &ctx);
        assert_eq!(reply.text, "Tap:");
        match &reply.buttons[0][0] {
            ChannelButton::WebApp { url, .. } => assert_eq!(url, "https://a.app/l/1"),
            _ => panic!("expected WebApp"),
        }
    }

    #[test]
    fn expands_buttons_from_with_template() {
        let ctx = serde_json::json!({
            "input": {}, "env": {},
            "steps": {"list": {"result": {"classes": [
                {"id": "m1", "name": "Math"},
                {"id": "s1", "name": "Science"}
            ]}}}
        });
        let template = Some(ReplyButtonSpec::Callback {
            label: "{item.name}".into(),
            callback_data: "wf:open:{item.id}".into(),
        });
        let reply = resolve_reply_step(
            "Classes:",
            &[],
            &Some("{steps.list.result.classes}".into()),
            &template,
            &ctx,
        );
        assert_eq!(reply.buttons.len(), 2);
        match (&reply.buttons[0][0], &reply.buttons[1][0]) {
            (
                ChannelButton::Callback {
                    label: l0,
                    callback_data: c0,
                },
                ChannelButton::Callback {
                    label: l1,
                    callback_data: c1,
                },
            ) => {
                assert_eq!((l0.as_str(), c0.as_str()), ("Math", "wf:open:m1"));
                assert_eq!((l1.as_str(), c1.as_str()), ("Science", "wf:open:s1"));
            }
            _ => panic!("expected callback buttons"),
        }
    }

    #[test]
    fn buttons_from_without_template_is_noop() {
        // buttons_from is set but button_template is None — the `if let (Some, Some)`
        // guard is not entered, so no extra rows are generated beyond the static buttons.
        let ctx = serde_json::json!({
            "input": {}, "env": {},
            "steps": {"list": {"items": [{"id": "x1"}, {"id": "x2"}]}}
        });
        let static_buttons = vec![vec![ReplyButtonSpec::Callback {
            label: "Static".into(),
            callback_data: "static_action".into(),
        }]];
        let reply = resolve_reply_step(
            "Pick:",
            &static_buttons,
            &Some("{steps.list.items}".into()),
            &None,
            &ctx,
        );
        // Only the one static row — no extra rows from buttons_from
        assert_eq!(reply.buttons.len(), 1);
        match &reply.buttons[0][0] {
            ChannelButton::Callback {
                label,
                callback_data,
            } => {
                assert_eq!(label.as_str(), "Static");
                assert_eq!(callback_data.as_str(), "static_action");
            }
            _ => panic!("expected callback button"),
        }
    }

    #[test]
    fn buttons_from_empty_array_yields_no_extra_buttons() {
        // buttons_from resolves to [] — the for loop body never runs.
        let ctx = serde_json::json!({
            "input": {}, "env": {},
            "steps": {"list": {"items": []}}
        });
        let template = Some(ReplyButtonSpec::Callback {
            label: "{item.name}".into(),
            callback_data: "wf:open:{item.id}".into(),
        });
        let reply = resolve_reply_step(
            "Empty:",
            &[],
            &Some("{steps.list.items}".into()),
            &template,
            &ctx,
        );
        assert_eq!(reply.buttons.len(), 0);
    }

    #[test]
    fn multi_row_static_buttons_resolved() {
        // Static buttons with two rows; both rows should resolve and interpolate.
        let ctx = serde_json::json!({
            "input": {"action_a": "go_a", "action_b": "go_b"}, "env": {}, "steps": {}
        });
        let buttons = vec![
            vec![ReplyButtonSpec::Callback {
                label: "Row One".into(),
                callback_data: "{input.action_a}".into(),
            }],
            vec![ReplyButtonSpec::Callback {
                label: "Row Two".into(),
                callback_data: "{input.action_b}".into(),
            }],
        ];
        let reply = resolve_reply_step("Choose:", &buttons, &None, &None, &ctx);
        assert_eq!(reply.buttons.len(), 2);
        match &reply.buttons[0][0] {
            ChannelButton::Callback { callback_data, .. } => {
                assert_eq!(callback_data.as_str(), "go_a")
            }
            _ => panic!("expected callback"),
        }
        match &reply.buttons[1][0] {
            ChannelButton::Callback { callback_data, .. } => {
                assert_eq!(callback_data.as_str(), "go_b")
            }
            _ => panic!("expected callback"),
        }
    }

    #[test]
    fn url_button_variant_resolves() {
        // A static ReplyButtonSpec::Url resolves to ChannelButton::Url
        // with label and url both interpolated.
        let ctx = serde_json::json!({
            "input": {"link_label": "Open Docs", "link_url": "https://docs.example.com"},
            "env": {}, "steps": {}
        });
        let buttons = vec![vec![ReplyButtonSpec::Url {
            label: "{input.link_label}".into(),
            url: "{input.link_url}".into(),
        }]];
        let reply = resolve_reply_step("Visit:", &buttons, &None, &None, &ctx);
        assert_eq!(reply.buttons.len(), 1);
        match &reply.buttons[0][0] {
            ChannelButton::Url { label, url } => {
                assert_eq!(label.as_str(), "Open Docs");
                assert_eq!(url.as_str(), "https://docs.example.com");
            }
            _ => panic!("expected Url button"),
        }
    }
}

#[cfg(test)]
mod tool_result_value_tests {
    use super::super::workflow_step_exec::tool_result_value;

    #[test]
    fn json_array_string_is_parsed_to_array_value() {
        // MCP tools that return JSON arrays should produce a parsed array,
        // not a string-wrapped {"output": "..."} object.
        let input = r#"[{"id":"1","name":"Math"},{"id":"2","name":"Science"}]"#.to_string();
        let result = tool_result_value(input);
        assert!(result.is_array(), "expected JSON array, got: {result}");
        let arr = result.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["id"], "1");
        assert_eq!(arr[1]["name"], "Science");
    }

    #[test]
    fn plain_text_falls_back_to_output_wrapper() {
        // Non-JSON tool output (e.g. shell stdout) should be wrapped so the
        // result object is still a valid JSON object with an "output" key.
        let input = "Hello from the tool".to_string();
        let result = tool_result_value(input.clone());
        assert!(result.is_object(), "expected object, got: {result}");
        assert_eq!(result["output"], serde_json::Value::String(input));
    }

    #[test]
    fn json_object_string_is_parsed_to_object_value() {
        // MCP tools returning a JSON object should surface the parsed object so
        // template expressions like {steps.x.result.navigate_to} resolve correctly.
        let input = r#"{"navigate_to":"https://app.example.com/l/1","token":"abc"}"#.to_string();
        let result = tool_result_value(input);
        assert!(result.is_object());
        assert_eq!(result["navigate_to"], "https://app.example.com/l/1");
        assert_eq!(result["token"], "abc");
    }

    #[test]
    fn empty_string_falls_back_to_output_wrapper() {
        // An empty tool result should not panic and should produce the fallback.
        let result = tool_result_value(String::new());
        assert_eq!(result["output"], serde_json::Value::String(String::new()));
    }
}
