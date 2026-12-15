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
//! A cancel cascades through `parent_task_id` (`cancel_task`); only the top of
//! a canceled subtree completes its (live) parent's call.
//!
//! Non-durable runs are unchanged: their sub-agents run inline.

use std::sync::Arc;

use distri_types::durable::{CallResult, CompleteOutcome, NewPendingCall, PendingCall, RunInputs};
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
    pub(crate) async fn start_durable_sub_agent(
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
        let Ok(child) = self.child_context(&resolved, &origin, ctx).await else {
            return Ok(None);
        };
        let invocation_blob = serde_json::to_value(&invocation)
            .map_err(|e| AgentError::Session(format!("failed to serialize invocation: {e}")))?;
        let call_id = tool_call.tool_call_id.clone();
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
        let started: anyhow::Result<()> = async {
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
            durable
                .runtime
                .run_queue
                .put_inputs(&child_task_id, &inputs)
                .await?;
            durable.runtime.run_queue.wake(&child_task_id, None).await?;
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
    pub(crate) async fn kick_durable_child(self: &Arc<Self>, child_task_id: &str) {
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

    /// A durable child ended: complete its parent's `SubAgent` call with the
    /// result (or the failure), which wakes the parent. Nothing for a task
    /// that is not a durable child, or whose parent was canceled with it.
    /// `inputs`: the child's, when the caller has them.
    pub(crate) async fn settle_sub_agent_parent(
        &self,
        task_id: &str,
        inputs: Option<&RunInputs>,
        end: ChildEnd,
    ) {
        let Some(durable) = self.durable.clone() else {
            return;
        };
        let inputs = match inputs {
            Some(i) => i.clone(),
            None => match durable.run_queue.get_inputs(task_id).await {
                Ok(Some(i)) => i,
                _ => return,
            },
        };
        let (Some(call_id), Some(parent_id)) = (
            inputs.parent_call_id.clone(),
            inputs.principal.parent_task_id.clone(),
        ) else {
            return;
        };
        if let Ok(Some(parent)) = self.stores.task_store.get_task(&parent_id).await {
            if parent.status == TaskStatus::Canceled {
                return;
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
        match durable
            .pending_calls
            .complete(
                &call_id,
                CallResult::from_tool_response(&response),
                COMPLETED_BY,
            )
            .await
        {
            Ok(CompleteOutcome::Completed) => {
                let _ = durable.notifier.publish(&parent_id).await;
            }
            Ok(other) => {
                tracing::debug!(task_id, call_id, outcome = ?other, "sub-agent parent call already settled");
            }
            Err(e) => {
                tracing::warn!(task_id, call_id, error = %e, "failed to settle the sub-agent's parent call");
            }
        }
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
