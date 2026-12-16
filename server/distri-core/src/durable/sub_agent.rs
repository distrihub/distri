//! Durable sub-agents (T5822).
//!
//! In durable mode a wait-mode `invoke_agent` call does not run its child
//! inline in the parent's segment. The step instead:
//!
//! 1. writes a `SubAgent` pending call on the parent (id = the tool call id),
//! 2. creates the child task (`parent_task_id` set, depth + 1) and stores its
//!    [`RunInputs`]: the parent's own run identity (workspace, owner, end-user
//!    identity, caller, the client's external tool definitions), the target's
//!    agent, version and overrides, and the message it starts with,
//! 3. makes the child ready; any worker runs it,
//!
//! and the parent parks on the call, freeing its worker and lease. The
//! child's client-tool and question calls are its own pending calls (with
//! their deadlines); the root's caller finds them through
//! [`PendingCallStore::list_pending_in_tree`] and its stream (the child's
//! events are published on the root's topic too). When the child ends, in
//! any end state, [`AgentOrchestrator::settle_sub_agent_parent`] completes the
//! parent's call with the child's result or failure, which wakes the parent.
//!
//! The child's end and its parent's call are written in one transaction
//! where the store has one ([`PendingCallStore::complete_finishing`]); the
//! worker's tick reconciles any call a child left open (a crash between two
//! writes, a store without transactions): [`AgentOrchestrator::reconcile_sub_agents`].
//!
//! The child's task id is derived from the parent's task id and the call
//! id, so a step re-run after a crash finds the child it made, never a
//! second one.
//!
//! A cancel cascades through `parent_task_id` (`cancel_task`); only the top of
//! a canceled subtree completes its (live) parent's call. A parent that fails
//! cancels the children it waits on.
//!
//! Non-durable runs are unchanged: their sub-agents run inline.

use std::sync::Arc;

use futures::future::BoxFuture;

use distri_types::durable::{
    CallResult, Claim, CompleteOutcome, NewPendingCall, PendingCall, RunInputs,
};
use distri_types::invocation::{AgentResult, InvocationResult, Join};
use distri_types::stores::CreateTaskInput;
use distri_types::{Message, Part, PendingCallKind, TaskStatus, ToolCall, ToolResponse};

use crate::agent::invoke::{
    ensure_independent_context, origin_for, DispatchPlan, ResolvedTarget, MAX_INVOKE_DEPTH,
};
use crate::agent::ExecutorContext;
use crate::{AgentError, AgentOrchestrator};

/// The tool whose wait-mode calls run as durable children.
pub const INVOKE_AGENT_TOOL: &str = "invoke_agent";

/// Who answers a `SubAgent` call: the engine, never a client.
const COMPLETED_BY: &str = "sub_agent";

/// How many open `SubAgent` calls one tick reconciles at most.
const RECONCILE_BATCH: usize = 100;

/// The durable child's task id for call `call_id` of task `parent_task_id`:
/// the same on every re-run of the step (T5822).
pub fn child_task_id_for(parent_task_id: &str, call_id: &str) -> String {
    const NAMESPACE: uuid::Uuid = uuid::Uuid::from_u128(0x6a1f_4c2e_9b0d_4e57_8f3a_d5c1_2b7e_9a40);
    uuid::Uuid::new_v5(
        &NAMESPACE,
        format!("{parent_task_id}\u{1f}{call_id}").as_bytes(),
    )
    .to_string()
}

/// What the tick's reconciliation did with one call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reconciled {
    /// Completed from the child's end: its parent is woken.
    Completed,
    /// Closed otherwise (its parent ended): nothing to wake.
    Closed,
    /// The child has not ended after all, or a read failed: next tick.
    NotYet,
    /// The child cannot settle it: the caller closes it.
    Undeliverable,
}

/// How a durable child ended.
#[derive(Debug, Clone)]
pub enum ChildEnd {
    /// The run finished: its final result (or last answer).
    Finished {
        content: serde_json::Value,
    },
    /// The run failed (an error, a crashed run given up, a resume refused).
    Failed(String),
    Canceled,
}

/// The inputs a durable child runs with: the parent's run identity, the
/// target's agent, and nothing of the parent's request beyond that (as an
/// inline child gets from [`ExecutorContext::new_task`]).
fn child_inputs(
    parent: &RunInputs,
    parent_ctx: &ExecutorContext,
    child: &ExecutorContext,
    resolved: &ResolvedTarget,
    call_id: &str,
    message: Message,
) -> RunInputs {
    let mut inputs = parent.clone();
    inputs.agent_id = resolved.agent_id.clone();
    inputs.thread_id = child.thread_id.clone();
    inputs.principal.parent_task_id = Some(parent_ctx.task_id.clone());
    inputs.principal.depth = child.depth;
    inputs.principal.child = child.child.clone();
    inputs.definition_overrides = resolved.definition_overrides();
    inputs.runtime_mode = child.runtime_mode.clone();
    inputs.agent_version = None;
    inputs.agent_version_no = child.agent_version_no;
    inputs.tags = child.tags.clone();
    // Not the parent's: a child's answer goes to its parent, not a channel.
    inputs.reply_to = None;
    inputs.dynamic_sections = Vec::new();
    inputs.dynamic_values = Default::default();
    inputs.load_skills = Vec::new();
    inputs.additional_attributes = None;
    inputs.browser_session_id = None;
    inputs.root_task_id = Some(
        parent
            .root_task_id
            .clone()
            .unwrap_or_else(|| parent_ctx.task_id.clone()),
    );
    inputs.parent_call_id = Some(call_id.to_string());
    inputs.parent_run_id = Some(parent_ctx.run_id.clone());
    inputs.start_message = Some(message);
    inputs
}

impl AgentOrchestrator {
    /// Start `tool_call` (an `invoke_agent` call of a durable step) as a
    /// durable child: its `SubAgent` pending call, the child's task and
    /// inputs, ready to run. `Ok(None)`: not a call that runs durably (no
    /// durable segment, background mode, an input or a target the tool
    /// refuses, a remote target, the depth limit, caller env vars a resume
    /// cannot rebuild); it runs inline as before, which also reports any
    /// error. `Ok(Some(child_task_id))`: the call is pending.
    pub(crate) fn start_durable_sub_agent<'a>(
        self: &'a Arc<Self>,
        ctx: &'a Arc<ExecutorContext>,
        tool_call: &'a ToolCall,
    ) -> BoxFuture<'a, Result<Option<String>, AgentError>> {
        // Boxed: awaited deep inside a run's step (worker stack, m4720).
        Box::pin(self.start_durable_sub_agent_inner(ctx, tool_call))
    }

    async fn start_durable_sub_agent_inner(
        self: &Arc<Self>,
        ctx: &Arc<ExecutorContext>,
        tool_call: &ToolCall,
    ) -> Result<Option<String>, AgentError> {
        let Some(durable) = ctx.durable.clone() else {
            return Ok(None);
        };
        if ctx.dry_run || ctx.depth >= MAX_INVOKE_DEPTH {
            return Ok(None);
        }
        let Some(invocation) = crate::tools::invoke_agent::wait_invocation(
            &tool_call.input,
            &ctx.runtime_mode,
            &tool_call.tool_call_id,
        ) else {
            return Ok(None);
        };
        if !matches!(invocation.join, Join::Single)
            || invocation.validate().is_err()
            || ensure_independent_context(&invocation).is_err()
        {
            return Ok(None);
        }
        let Some(target) = invocation.targets.first().cloned() else {
            return Ok(None);
        };
        if !matches!(
            self.plan_for_target(&invocation, &target, ctx).await,
            Ok(DispatchPlan::Local)
        ) {
            return Ok(None);
        }
        let parent_inputs = match durable.runtime.run_queue.get_inputs(&ctx.task_id).await {
            Ok(Some(inputs)) if !inputs.caller_env_supplied => inputs,
            _ => return Ok(None),
        };
        let inherited = self.parent_tools_for_inheritance(ctx).await;
        let resolved = ResolvedTarget::from_target(&target, inherited);
        let origin = origin_for(&invocation, &target);
        let Ok(mut child) = self.child_context(&resolved, &origin, ctx).await else {
            return Ok(None);
        };
        let call_id = tool_call.tool_call_id.clone();
        child.task_id = child_task_id_for(&ctx.task_id, &call_id);
        let invocation_blob = serde_json::to_value(&invocation)
            .map_err(|e| AgentError::Session(format!("failed to serialize invocation: {e}")))?;
        let child_task_id = child.task_id.clone();

        // The parent's wait first: a child that ends at once always finds it.
        durable
            .runtime
            .pending_calls
            .create(NewPendingCall {
                id: call_id.clone(),
                workspace_id: ctx.workspace_id.clone(),
                task_id: ctx.task_id.clone(),
                thread_id: ctx.thread_id.clone(),
                kind: PendingCallKind::SubAgent,
                tool_name: Some(tool_call.tool_name.clone()),
                request: serde_json::json!({
                    "tool_call_id": call_id,
                    "tool_name": tool_call.tool_name,
                    "input": tool_call.input,
                    "child_task_id": child_task_id,
                }),
                deadline: None,
            })
            .await
            .map_err(|e| {
                AgentError::ToolExecution(format!("failed to record pending call {call_id}: {e}"))
            })?;

        let inputs = child_inputs(
            &parent_inputs,
            ctx,
            &child,
            &resolved,
            &call_id,
            target.message.clone(),
        );
        // Idempotent: a re-run of this step (a crash before the parent
        // parked) finds the child it made and goes on from where it was.
        let started: anyhow::Result<()> = async {
            let rq = &durable.runtime.run_queue;
            if self
                .stores
                .task_store
                .get_task(&child_task_id)
                .await?
                .is_none()
            {
                self.stores
                    .task_store
                    .create_task(
                        CreateTaskInput::local(&child.thread_id)
                            .with_id(&child_task_id)
                            .with_status(TaskStatus::Running)
                            .with_parent(&ctx.task_id)
                            .with_invocation(invocation_blob),
                    )
                    .await?;
            }
            if rq.get_inputs(&child_task_id).await?.is_none() {
                rq.put_inputs(&child_task_id, &inputs).await?;
            }
            // Never started a segment: ready it (again). One that did runs,
            // waits or ended on its own; a wake would cut its wait short.
            let started = rq
                .get_state(&child_task_id)
                .await?
                .is_some_and(|s| s.segments > 0);
            if !started {
                rq.wake(&child_task_id, None).await?;
            }
            Ok(())
        }
        .await;
        if let Err(e) = started {
            // The call answers with the error; the parent goes on.
            tracing::warn!(
                task_id = %ctx.task_id,
                child_task_id,
                error = %e,
                "durable sub-agent did not start"
            );
            let _ = self
                .stores
                .task_store
                .update_task_status(&child_task_id, TaskStatus::Failed)
                .await;
            let response = ToolResponse::from_parts(
                call_id.clone(),
                tool_call.tool_name.clone(),
                vec![Part::Text(format!("the sub-agent did not start: {e}"))],
            );
            let _ = durable
                .runtime
                .pending_calls
                .complete(
                    &call_id,
                    CallResult::from_tool_response(&response),
                    COMPLETED_BY,
                )
                .await;
        }
        Ok(Some(child_task_id))
    }

    /// Run a durable child that is ready: claim it on this server now, and
    /// publish its wake for any other.
    pub(crate) fn kick_durable_child<'a>(
        self: &'a Arc<Self>,
        child_task_id: &'a str,
    ) -> BoxFuture<'a, ()> {
        Box::pin(self.kick_durable_child_inner(child_task_id))
    }

    async fn kick_durable_child_inner(self: &Arc<Self>, child_task_id: &str) {
        let Some(durable) = self.durable.clone() else {
            return;
        };
        if let Some(worker) = super::RunWorker::new(self) {
            if worker.claim_and_run(child_task_id).await {
                return;
            }
        }
        let _ = durable.notifier.publish(child_task_id).await;
    }

    /// A durable task ended: finish its `claim` (when it holds one) and, for
    /// a durable child, complete its parent's `SubAgent` call with the result
    /// (or the failure), which wakes the parent. Both in one transaction
    /// where the store has one; else the finish first, and a crash before the
    /// call is completed is the tick's to reconcile. No call to complete for
    /// a task that is not a durable child, or whose parent ended already (a
    /// parent canceled with it, or one that failed and canceled it).
    /// `inputs`: the child's, when the caller has them. Returns `true` when
    /// the store failed to complete the call (the call stays open for a later
    /// tick to retry).
    pub(crate) fn settle_sub_agent_parent<'a>(
        &'a self,
        task_id: &'a str,
        inputs: Option<&'a RunInputs>,
        end: ChildEnd,
        finish: Option<&'a Claim>,
    ) -> BoxFuture<'a, bool> {
        // Boxed: awaited at the end of a segment (worker stack, m4720).
        Box::pin(self.settle_sub_agent_parent_inner(task_id, inputs, end, finish))
    }

    async fn settle_sub_agent_parent_inner(
        &self,
        task_id: &str,
        inputs: Option<&RunInputs>,
        end: ChildEnd,
        finish: Option<&Claim>,
    ) -> bool {
        let Some(durable) = self.durable.clone() else {
            return false;
        };
        let finish_alone = || {
            let rq = durable.run_queue.clone();
            async move {
                if let Some(claim) = finish {
                    let _ = rq.finish(claim).await;
                }
            }
        };
        let inputs = match inputs {
            Some(i) => i.clone(),
            None => match durable.run_queue.get_inputs(task_id).await {
                Ok(Some(i)) => i,
                _ => {
                    finish_alone().await;
                    return false;
                }
            },
        };
        let (Some(call_id), Some(parent_id)) = (
            inputs.parent_call_id.clone(),
            inputs.principal.parent_task_id.clone(),
        ) else {
            finish_alone().await;
            return false;
        };
        if let Ok(Some(parent)) = self.stores.task_store.get_task(&parent_id).await {
            if matches!(
                parent.status,
                TaskStatus::Canceled | TaskStatus::Failed | TaskStatus::Completed
            ) {
                finish_alone().await;
                // Nothing to resume: close the call (it wakes nothing) so it
                // is never reconciled again.
                let _ = durable
                    .pending_calls
                    .close(
                        &call_id,
                        distri_types::PendingStatus::Canceled,
                        CallResult::canceled("the parent run ended"),
                    )
                    .await;
                return false;
            }
        }
        let status = self
            .stores
            .task_store
            .get_task(task_id)
            .await
            .ok()
            .flatten()
            .map(|t| t.status);
        let parts = match end {
            ChildEnd::Finished { content } => {
                let result = InvocationResult::Scalar {
                    result: AgentResult {
                        content,
                        task_id: task_id.to_string(),
                        status: status.unwrap_or(TaskStatus::Completed),
                    },
                };
                vec![Part::Data(
                    serde_json::to_value(&result).unwrap_or(serde_json::Value::Null),
                )]
            }
            ChildEnd::Failed(message) => vec![Part::Text(format!(
                "the sub-agent (task {task_id}) failed: {message}"
            ))],
            ChildEnd::Canceled => vec![Part::Text(format!(
                "the sub-agent (task {task_id}) was canceled"
            ))],
        };
        let response = ToolResponse::from_parts(call_id.clone(), INVOKE_AGENT_TOOL.into(), parts);
        let result = CallResult::from_tool_response(&response);
        let together = match finish {
            Some(claim) => durable
                .pending_calls
                .complete_finishing(&call_id, result.clone(), COMPLETED_BY, claim)
                .await
                .transpose(),
            None => None,
        };
        let outcome = match together {
            Some(outcome) => outcome,
            None => {
                // No shared transaction: the child's end first, then the
                // call (a crash in between: the tick reconciles it).
                finish_alone().await;
                durable
                    .pending_calls
                    .complete(&call_id, result, COMPLETED_BY)
                    .await
            }
        };
        match outcome {
            Ok(CompleteOutcome::Completed) => {
                let _ = durable.notifier.publish(&parent_id).await;
                false
            }
            Ok(other) => {
                tracing::debug!(task_id, call_id, outcome = ?other, "sub-agent parent call already settled");
                false
            }
            Err(e) => {
                tracing::warn!(task_id, call_id, error = %e, "failed to settle the sub-agent's parent call");
                true
            }
        }
    }

    /// Complete the open `SubAgent` calls whose child ended without settling
    /// them (a crash between the child's end and its parent's call, a store
    /// without transactions, a cancel cut short) from the child's end state,
    /// and wake their parents. A child a worker holds or will run is left to
    /// it. Each settles in the child's own run scope (its user, workspace and
    /// the host's [`super::ResumeHook::scope`]), as its segment would: the
    /// tick itself has no caller. Returns the parents woken. Run by the
    /// worker's tick (T5822).
    pub fn reconcile_sub_agents(self: &Arc<Self>) -> BoxFuture<'_, anyhow::Result<Vec<String>>> {
        Box::pin(self.reconcile_sub_agents_inner())
    }

    async fn reconcile_sub_agents_inner(self: &Arc<Self>) -> anyhow::Result<Vec<String>> {
        let Some(durable) = self.durable.clone() else {
            return Ok(Vec::new());
        };
        let calls = durable
            .pending_calls
            .list_sub_agent_calls_to_reconcile(RECONCILE_BATCH)
            .await?;
        let mut woken = Vec::new();
        for call in calls {
            let child_id = call
                .request
                .get("child_task_id")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            // Only the call's own child (its inputs name the call and the
            // parent): a call no child can ever settle is closed, once.
            let inputs = match &child_id {
                Some(child) => match durable.run_queue.get_inputs(child).await {
                    Ok(Some(i))
                        if i.parent_call_id.as_deref() == Some(call.id.as_str())
                            && i.principal.parent_task_id.as_deref()
                                == Some(call.task_id.as_str()) =>
                    {
                        Some(i)
                    }
                    Ok(_) => None,
                    // A store error: try again next tick.
                    Err(_) => continue,
                },
                None => None,
            };
            let (Some(child_id), Some(inputs)) = (child_id, inputs) else {
                if self
                    .close_undeliverable(&call, "its child does not name it")
                    .await
                {
                    woken.push(call.task_id.clone());
                }
                continue;
            };
            // That no worker holds or will run (its end and its parent's call
            // may still be on the way).
            let idle = match durable.run_queue.get_entry(&child_id).await {
                Ok(Some(e)) => e.lease_id.is_none() && e.ready_at.is_none(),
                Ok(None) => true,
                Err(_) => false,
            };
            if !idle {
                continue;
            }
            let user_id = inputs.principal.user_id.clone();
            let ws_uuid = inputs
                .principal
                .workspace_id
                .as_deref()
                .and_then(|w| uuid::Uuid::parse_str(w).ok());
            let (tx, rx) = tokio::sync::oneshot::channel();
            let me = self.clone();
            let scoped_inputs = inputs.clone();
            let call_id = call.id.clone();
            let scoped_child = child_id.clone();
            let settle = async move {
                let settled = distri_auth::context::with_user_and_workspace(
                    user_id,
                    ws_uuid,
                    me.settle_ended_child(&scoped_child, &call_id, &scoped_inputs),
                )
                .await;
                let _ = tx.send(settled);
            };
            durable.resume_hook.scope(&inputs, Box::pin(settle)).await;
            match rx.await.unwrap_or(Reconciled::NotYet) {
                Reconciled::Completed => woken.push(call.task_id.clone()),
                Reconciled::Closed | Reconciled::NotYet => {}
                Reconciled::Undeliverable => {
                    if self
                        .close_undeliverable(&call, "its child's end could not be delivered")
                        .await
                    {
                        woken.push(call.task_id.clone());
                    }
                }
            }
        }
        woken.sort();
        woken.dedup();
        Ok(woken)
    }

    /// Close a `SubAgent` call no child can settle (`Interrupted`, which
    /// wakes its parent with the error), so the tick does not meet it again.
    /// Outside any caller's scope: the tick's own. `true` when it closed it.
    async fn close_undeliverable(&self, call: &PendingCall, why: &str) -> bool {
        let Some(durable) = self.durable.clone() else {
            return false;
        };
        tracing::warn!(
            parent_task_id = %call.task_id,
            call_id = %call.id,
            why,
            "durable tick: closing a sub-agent call no child can settle"
        );
        let result = CallResult(serde_json::json!({
            "error": format!("the sub-agent's result could not be delivered: {why}"),
            "status": "interrupted",
        }));
        let closed = matches!(
            durable
                .pending_calls
                .close(&call.id, distri_types::PendingStatus::Interrupted, result)
                .await,
            Ok(CompleteOutcome::Completed)
        );
        if closed {
            let _ = durable.notifier.publish(&call.task_id).await;
        }
        closed
    }

    /// [`Self::reconcile_sub_agents`] for one call, in the child's scope.
    async fn settle_ended_child(
        &self,
        child_id: &str,
        call_id: &str,
        inputs: &RunInputs,
    ) -> Reconciled {
        let Some(durable) = self.durable.clone() else {
            return Reconciled::NotYet;
        };
        let child = match self.stores.task_store.get_task(child_id).await {
            Ok(Some(child)) => child,
            Ok(None) => return Reconciled::Undeliverable,
            Err(_) => return Reconciled::NotYet,
        };
        let end = match child.status {
            TaskStatus::Completed => ChildEnd::Finished {
                content: self.child_answer(&child.thread_id, child_id).await,
            },
            TaskStatus::Failed => ChildEnd::Failed("the run ended in failure".to_string()),
            TaskStatus::Canceled => ChildEnd::Canceled,
            // Not ended after all (its store and the queue raced): next tick.
            _ => return Reconciled::NotYet,
        };
        tracing::warn!(
            child_task_id = child_id,
            call_id,
            "durable tick: settling a sub-agent call its ended child left open"
        );
        if self
            .settle_sub_agent_parent(child_id, Some(inputs), end, None)
            .await
        {
            // A passing store error: retry on the next tick, never close.
            return Reconciled::NotYet;
        }
        match durable.pending_calls.get(call_id).await {
            Ok(Some(c)) if c.status == distri_types::PendingStatus::Completed => {
                Reconciled::Completed
            }
            Ok(Some(c)) if c.status != distri_types::PendingStatus::Pending => Reconciled::Closed,
            Err(_) => Reconciled::NotYet,
            // Still open, or not visible in the child's own scope.
            _ => Reconciled::Undeliverable,
        }
    }

    /// A child's answer from its history: its last assistant text, if any
    /// (the reconcile path; a live end passes its `final` result).
    async fn child_answer(&self, thread_id: &str, task_id: &str) -> serde_json::Value {
        let Ok(history) = self.stores.task_store.get_history(thread_id, None).await else {
            return serde_json::Value::Null;
        };
        history
            .into_iter()
            .filter(|(row, _)| row.id == task_id)
            .flat_map(|(_, msgs)| msgs)
            .filter_map(|m| match m {
                distri_types::TaskMessage::Message(m)
                    if m.role == distri_types::MessageRole::Assistant =>
                {
                    m.as_text().filter(|t| !t.trim().is_empty())
                }
                _ => None,
            })
            .next_back()
            .map(serde_json::Value::String)
            .unwrap_or(serde_json::Value::Null)
    }

    /// A durable task failed: cancel its open calls and the durable children
    /// it waits on (their ends then wake nothing).
    pub(crate) fn cancel_sub_agents_of_failed<'a>(&'a self, task_id: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(self.cancel_sub_agents_of_failed_inner(task_id))
    }

    async fn cancel_sub_agents_of_failed_inner(&self, task_id: &str) {
        let Some(durable) = self.durable.clone() else {
            return;
        };
        let open = durable
            .pending_calls
            .list_pending(task_id)
            .await
            .unwrap_or_default();
        if !open.iter().any(|c| c.kind == PendingCallKind::SubAgent) {
            return;
        }
        let _ = durable.pending_calls.cancel_for_task(task_id).await;
        self.cancel_sub_agents_of(&open).await;
    }

    /// The root of a durable task's tree (itself for a root, or a task that
    /// is not durable).
    pub async fn durable_root_of(&self, task_id: &str) -> String {
        if let Some(durable) = &self.durable {
            if let Ok(Some(inputs)) = durable.run_queue.get_inputs(task_id).await {
                if let Some(root) = inputs.root_task_id {
                    return root;
                }
            }
        }
        task_id.to_string()
    }

    /// Whether the current caller may see and answer `call`: it may read the
    /// root task of the call's tree (T5822: a sub-agent's call is answered
    /// by whoever owns the run it serves).
    pub(crate) async fn caller_can_read_call(&self, call: &PendingCall) -> bool {
        let root = self.durable_root_of(&call.task_id).await;
        if root != call.task_id && !self.caller_can_read_task(&root).await {
            return false;
        }
        self.caller_can_read_task(&call.task_id).await
    }

    /// The pending calls of `task_id` and of its durable descendants, oldest
    /// first, in the task's workspace, `SubAgent` waits included (an engine
    /// wait, not a client's). Unscoped: callers check the caller first.
    pub async fn tree_pending_calls(&self, task_id: &str) -> anyhow::Result<Vec<PendingCall>> {
        let Some(durable) = &self.durable else {
            return Ok(Vec::new());
        };
        let workspace_id = match durable.run_queue.get_inputs(task_id).await? {
            Some(inputs) => inputs.principal.workspace_id,
            // Not a durable task: its own calls, as before.
            None => return durable.pending_calls.list_pending(task_id).await,
        };
        durable
            .pending_calls
            .list_pending_in_tree(task_id, workspace_id.as_deref(), MAX_INVOKE_DEPTH)
            .await
    }

    /// [`Self::tree_pending_calls`] a client may answer: no `SubAgent` waits.
    pub async fn tree_client_calls(&self, task_id: &str) -> anyhow::Result<Vec<PendingCall>> {
        Ok(self
            .tree_pending_calls(task_id)
            .await?
            .into_iter()
            .filter(|c| c.kind != PendingCallKind::SubAgent)
            .collect())
    }

    /// Cancel the durable children `task_id` waits on (a new message to a
    /// parked task replaces its wait, N1). Call after its own calls are
    /// canceled: the children's ends then wake nothing.
    pub(crate) async fn cancel_sub_agents_of(&self, calls: &[PendingCall]) {
        for call in calls.iter().filter(|c| c.kind == PendingCallKind::SubAgent) {
            if let Some(child) = call.request.get("child_task_id").and_then(|v| v.as_str()) {
                if let Err(e) = self.cancel_task(child).await {
                    tracing::warn!(child_task_id = child, error = %e, "failed to cancel a sub-agent");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_inputs_keep_the_parents_identity() {
        let mut parent = RunInputs::default();
        parent.agent_id = "lead".into();
        parent.thread_id = "th".into();
        parent.principal.user_id = "u1".into();
        parent.principal.workspace_id = Some("ws".into());
        parent.principal.end_user_external_id = Some("kid-1".into());
        parent.principal.api_key_id = Some("key".into());
        parent
            .principal
            .extra
            .insert("cloud_user".into(), "1".into());
        parent.external_tools = vec![distri_types::ExternalTool {
            name: "read_course_plan".into(),
            description: "d".into(),
            parameters: serde_json::json!({}),
            is_final: false,
            prompt: None,
            waits_on_person: None,
        }];
        parent.reply_to = Some(distri_types::ReplyTo {
            channel_id: "c".into(),
            kind: "telegram".into(),
        });
        parent.load_skills = vec!["s".into()];
        let parent_ctx = ExecutorContext {
            task_id: "root".into(),
            ..Default::default()
        };
        let child = ExecutorContext {
            task_id: "child".into(),
            thread_id: "th".into(),
            depth: 1,
            agent_version_no: Some(3),
            ..Default::default()
        };
        let resolved = ResolvedTarget::from_target(
            &distri_types::invocation::Target::named(
                "zippy_browser",
                Message::user("go".into(), None),
            ),
            None,
        );
        let i = child_inputs(
            &parent,
            &parent_ctx,
            &child,
            &resolved,
            "call-1",
            Message::user("go".into(), None),
        );
        assert_eq!(i.agent_id, "zippy_browser");
        assert_eq!(i.principal.user_id, "u1");
        assert_eq!(i.principal.workspace_id.as_deref(), Some("ws"));
        assert_eq!(i.principal.end_user_external_id.as_deref(), Some("kid-1"));
        assert_eq!(i.principal.api_key_id.as_deref(), Some("key"));
        assert_eq!(
            i.principal.extra.get("cloud_user").map(String::as_str),
            Some("1")
        );
        assert_eq!(i.principal.parent_task_id.as_deref(), Some("root"));
        assert_eq!(i.principal.depth, 1);
        assert_eq!(i.agent_version_no, Some(3));
        assert_eq!(i.external_tools.len(), 1, "the client's tools go with it");
        assert!(i.reply_to.is_none());
        assert!(i.load_skills.is_empty());
        assert_eq!(i.root_task_id.as_deref(), Some("root"));
        assert_eq!(i.parent_call_id.as_deref(), Some("call-1"));
        assert!(i.start_message.is_some());

        // A grandchild keeps the root.
        let mut child_stored = i.clone();
        child_stored.root_task_id = Some("root".into());
        let grand = child_inputs(
            &child_stored,
            &child,
            &ExecutorContext {
                depth: 2,
                ..Default::default()
            },
            &resolved,
            "call-2",
            Message::user("go".into(), None),
        );
        assert_eq!(grand.root_task_id.as_deref(), Some("root"));
        assert_eq!(grand.principal.parent_task_id.as_deref(), Some("child"));
    }
}
