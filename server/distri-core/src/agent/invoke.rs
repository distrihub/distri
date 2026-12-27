//! Invocation dispatch — the unified sub-agent entry point.
//!
//! `AgentOrchestrator::invoke()` takes a typed
//! [`Invocation`](distri_types::invocation::Invocation), validates it,
//! persists child task row(s) with the typed invocation blob, runs the
//! agent loop(s), and returns an
//! [`InvocationResult`](distri_types::invocation::InvocationResult)
//! shaped per `invocation.join`.
//!
//! Long-term replacement for `call_agent_stream` + `UniversalAgentTool`
//! + `RunSkillTool::mode = …`. Wired axes today (post-Commit-C):
//!
//! | Axis | Value | Status |
//! |------|-------|--------|
//! | `Join` | Single / All / Detached | ✓ |
//! | `Executor` | Local | ✓ |
//! | `Executor` | Remote | ✓ (only via `ExecutorHint::Force` — `Auto` never falls back to it) |
//! | `ContextScope` | Independent | ✓ |
//! | `ContextScope` | Inherited / Shared | NotImplemented (Commit G) |
//!
//! The dispatch logic lives here rather than in `orchestrator.rs` to
//! keep that file focused on builder + lifecycle concerns. The methods
//! are `impl AgentOrchestrator` blocks rather than free functions so
//! callers see a single `orch.invoke(...)` entry point.

use std::sync::Arc;

use distri_types::invocation::{
    AgentRef, AgentResult, Executor, ExecutorHint, Invocation, InvocationResult, Join, Target,
};
use distri_types::stores::CreateTaskInput;
use distri_types::ChildRun;
use distri_types::{RemoteTaskRunner, RuntimeMode, StandardDefinition};

use crate::agent::orchestrator::AgentOrchestrator;
use crate::agent::ExecutorContext;
use crate::AgentError;

/// How many hops of `invoke` may nest below the root run. A root agent's
/// helper is depth 1, that helper's helper depth 2. Deeper dispatches are
/// refused with an error the calling agent can read. Three nested levels
/// overflowed the server's stack when every level ran inline.
pub const MAX_INVOKE_DEPTH: u32 = 2;

// ── Dispatch decision (shared with `call_agent_stream`) ──────────────────

/// How a single agent invocation will be launched. Computed once per
/// target by [`decide_dispatch`] and consumed by either the in-process
/// `StandardAgent` path or the [`crate::agent::remote::RemoteAgent`]
/// relay.
pub(crate) enum DispatchPlan {
    /// Drive the agent loop in this orchestrator.
    Local,
    /// Hand off to the env-wide [`RemoteTaskRunner`]. The caller spawns
    /// against a fresh inner task_id and relays events onto the outer
    /// task's broadcaster.
    Remote { runner: Arc<dyn RemoteTaskRunner> },
}

/// Decide how to launch a target given the agent's runtime constraint and
/// the caller's `ExecutorHint`. Single source of truth for the runtime-mode
/// dispatch logic — both `invoke()` (typed) and the legacy
/// `call_agent_stream` (untyped) call into this.
///
/// Resolution order:
///   1. `ExecutorHint::Force(Local)` → `DispatchPlan::Local`.
///   2. `ExecutorHint::Force(Remote { .. })` → `DispatchPlan::Remote`
///      (errors if no runner configured).
///   3. `ExecutorHint::Auto`:
///      - The agent may run under the caller's runtime → `Local`. That is:
///        same environment, a server agent (needs no client, runs under any
///        caller), or a legacy agent with no environment. See
///        `StandardDefinition::can_run_under`.
///      - Otherwise: fails fast with a clear error. **`Auto` never falls
///        back to `Remote`** — remote/sandboxed execution only happens
///        when a caller explicitly asks for it via `Force(Remote)` (e.g.
///        the cloud-side `execute_sandbox` tool available to channel
///        invocations). This is deliberate: an agent whose `runtime`
///        constraint the caller can't satisfy should fail loudly, not be
///        silently escalated to a sandbox the caller didn't ask for.
pub(crate) fn decide_dispatch(
    agent_def: &StandardDefinition,
    parent_runtime: &RuntimeMode,
    executor_hint: &ExecutorHint,
    runner: Option<&Arc<dyn RemoteTaskRunner>>,
) -> Result<DispatchPlan, AgentError> {
    match executor_hint {
        ExecutorHint::Force(Executor::Local) => Ok(DispatchPlan::Local),
        ExecutorHint::Force(Executor::Remote { .. }) => {
            let runner = runner.ok_or_else(|| {
                AgentError::Session(format!(
                    "Agent '{}' was invoked with Executor::Force(Remote) but no \
                     RemoteTaskRunner is configured for this orchestrator",
                    agent_def.name
                ))
            })?;
            Ok(DispatchPlan::Remote {
                runner: runner.clone(),
            })
        }
        ExecutorHint::Auto => {
            if agent_def.can_run_under(parent_runtime) {
                return Ok(DispatchPlan::Local);
            }
            let env = agent_def.inferred_environment();
            Err(AgentError::Session(format!(
                "Agent '{}' is a {} agent and cannot run under a {} caller. Web agents need a \
                 browser client and cli agents need the CLI, because those clients supply \
                 their tools; only server agents run under any caller. Remote/sandboxed \
                 execution must be requested explicitly via Executor::Force(Remote), it is \
                 never an automatic fallback.",
                agent_def.name,
                env.display_name(),
                parent_runtime.display_name()
            )))
        }
    }
}

impl AgentOrchestrator {
    /// Single unified entry point for sub-agent dispatch.
    ///
    /// See module docs for the axis support matrix.
    pub async fn invoke(
        self: &Arc<Self>,
        invocation: Invocation,
        parent_ctx: Arc<ExecutorContext>,
    ) -> Result<InvocationResult, AgentError> {
        invocation
            .validate()
            .map_err(|e| AgentError::Validation(e.to_string()))?;

        // Persist the entire typed Invocation as the canonical record.
        // Targets / context / join / executor / tools all live in the
        // JSONB blob.
        let invocation_blob = serde_json::to_value(&invocation)
            .map_err(|e| AgentError::Session(format!("failed to serialize invocation: {e}")))?;

        // Per-target dispatch: independent ContextScope only for now
        // (Inherited / Shared land in Commit G). The Local-vs-Remote
        // decision is made by `decide_dispatch`, which inspects the
        // agent's runtime constraint + the invocation's ExecutorHint.
        ensure_independent_context(&invocation)?;

        if parent_ctx.depth >= MAX_INVOKE_DEPTH {
            return Err(AgentError::Validation(format!(
                "sub-agents may nest at most {MAX_INVOKE_DEPTH} levels deep; this run is already \
                 {} level(s) below the root. Do the work yourself instead of dispatching another \
                 sub-agent.",
                parent_ctx.depth
            )));
        }

        match invocation.join {
            Join::Single => {
                let target = invocation
                    .targets
                    .first()
                    .cloned()
                    .ok_or_else(|| AgentError::Validation("invocation has no target".into()))?;
                // Run the child on its own task, not inline in this future.
                // Inline, each nested level stacks its whole async state
                // machine on the caller's stack; a spawned task gets a
                // fresh one. The tenant task-locals do not cross a spawn,
                // so they are re-established as in `Join::All`. The handle
                // aborts the child if this future is dropped: `tasks/cancel`
                // and a bot's `/stop` signal only the root and rely on the
                // drop to stop a foreground helper.
                let user_id = parent_ctx.user_id.clone();
                let ws_uuid = parent_ctx
                    .workspace_id
                    .as_deref()
                    .and_then(|s| uuid::Uuid::parse_str(s).ok());
                let orch = self.clone();
                let parent = parent_ctx.clone();
                let invocation = invocation.clone();
                let blob = invocation_blob.clone();
                let handle = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(
                    distri_auth::context::with_user_and_workspace(user_id, ws_uuid, async move {
                        // Boxed: the sub-agent's loop is a large future (T5730).
                        Box::pin(orch.dispatch_target_sync(target, &invocation, &blob, &parent))
                            .await
                    }),
                ));
                let result = handle
                    .await
                    .map_err(|e| AgentError::Session(format!("join error on sub-agent: {e}")))??;
                Ok(InvocationResult::Scalar { result })
            }
            Join::All => {
                // Fan-out: spawn each target's loop in parallel, collect
                // results in INPUT ORDER (positions match
                // `invocation.targets` indices). Per-target failures
                // fail the whole invocation — the parent's tool-call
                // gets a single error rather than a partial Vector.
                //
                // The spawned tasks must re-establish the tenant
                // context (TenantTaskStore / TenantAgentStore look up
                // `with_user_and_workspace` task-local). Without the
                // wrapper the spawned task runs with current_user=None
                // and every store lookup fails silently, surfacing as
                // a "stream failed: error decoding response body" on
                // the CLI.
                let user_id = parent_ctx.user_id.clone();
                let ws_uuid = parent_ctx
                    .workspace_id
                    .as_deref()
                    .and_then(|s| uuid::Uuid::parse_str(s).ok());
                let mut handles = Vec::with_capacity(invocation.targets.len());
                for target in invocation.targets.iter().cloned() {
                    let blob = invocation_blob.clone();
                    let parent_ctx = parent_ctx.clone();
                    let orch = self.clone();
                    let invocation = invocation.clone();
                    let user_id = user_id.clone();
                    handles.push(tokio::spawn(distri_auth::context::with_user_and_workspace(
                        user_id,
                        ws_uuid,
                        async move {
                            // Boxed, as the single-target call is.
                            Box::pin(orch.dispatch_target_sync(
                                target,
                                &invocation,
                                &blob,
                                &parent_ctx,
                            ))
                            .await
                        },
                    )));
                }

                let mut results = Vec::with_capacity(handles.len());
                for (idx, h) in handles.into_iter().enumerate() {
                    let r = h.await.map_err(|e| {
                        AgentError::Session(format!("join error on target #{idx}: {e}"))
                    })?;
                    results.push(r?);
                }
                Ok(InvocationResult::Vector { results })
            }
            Join::Detached => {
                // Spawn each target's loop in the background and return
                // task_ids immediately. Parent gets `Vec<task_id>` in
                // input order; the supervisor tools (`wait_task`,
                // `get_task`) take it from there.
                let mut task_ids = Vec::with_capacity(invocation.targets.len());
                for target in invocation.targets.iter().cloned() {
                    let task_id = self
                        .dispatch_target_detached(
                            target,
                            &invocation,
                            &invocation_blob,
                            &parent_ctx,
                        )
                        .await?;
                    task_ids.push(task_id);
                }
                Ok(InvocationResult::TaskIds { task_ids })
            }
        }
    }

    /// Fork a skill body into an isolated child task and return its result.
    ///
    /// This is the single home for *skill forks* — what `LoadSkillTool` does for
    /// a `context = Fork` skill, and what `preload_skills` does for a fork-type
    /// skill named in `metadata.load_skills`. Both now route here instead of
    /// hand-rolling `new_task` + `execute_stream`, so there is exactly ONE fork
    /// mechanism: the typed [`Invocation`] dispatch.
    ///
    /// Shape: `Join::Single` + `ContextScope::Independent`, targeting the SAME
    /// agent that's running (`parent_ctx.agent_id`) with the skill body as an
    /// instruction overlay (`AgentRef::named_with_overlay`). The child gets a
    /// fresh task (same thread, `parent_task_id` = caller), runs its own loop,
    /// and only its final result comes back — "one brief in, one gist out".
    ///
    /// Accepts anything convertible into [`SkillFork`] so call sites stay terse:
    /// `orch.fork_skill(&ctx, (id, body)).await` or `(id, body, model)`.
    ///
    /// Returns an explicit boxed future (rather than an `async fn` opaque type)
    /// on purpose: a fork-type skill re-enters this path
    /// (`fork_skill → invoke → … → create_agent → preload_skills → fork_skill`),
    /// and a recursive `async fn` cycle can't have its size or `Send`-ness
    /// inferred. A concrete `Pin<Box<dyn Future + Send>>` is the indirection that
    /// breaks the cycle for callers, who just `.await` it normally.
    pub fn fork_skill(
        self: &Arc<Self>,
        parent_ctx: &Arc<ExecutorContext>,
        skill: impl Into<SkillFork>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<AgentResult, AgentError>> + Send>>
    {
        let SkillFork {
            skill_id,
            body,
            model,
        } = skill.into();
        let this = self.clone();
        let parent_ctx = parent_ctx.clone();

        Box::pin(async move {
            // Per-skill `model` is surfaced as a hint comment (same treatment the
            // inline-skill path gives it) rather than hard-switching the model —
            // so inline and fork skills handle `skill.model` identically.
            let overlay = match model {
                Some(m) => format!("{body}\n\n<!-- skill preferred model: {m} -->"),
                None => body,
            };

            let message = distri_types::Message {
                id: uuid::Uuid::new_v4().to_string(),
                name: None,
                parts: vec![distri_types::Part::Text(format!(
                    "Execute the skill '{skill_id}' according to your instructions."
                ))],
                role: distri_types::MessageRole::User,
                created_at: chrono::Utc::now().timestamp_millis(),
                agent_id: None,
                parts_metadata: None,
                is_final: false,
            };

            let invocation = Invocation::single(Target::named_with_overlay(
                parent_ctx.agent_id.clone(),
                overlay,
                message,
            ));

            match this.invoke(invocation, parent_ctx.clone()).await? {
                InvocationResult::Scalar { result } => Ok(result),
                other => Err(AgentError::Session(format!(
                    "fork_skill expected a Scalar result from Join::Single, got {other:?}"
                ))),
            }
        })
    }

    /// Synchronous per-target dispatch. Decides Local vs Remote via
    /// `decide_dispatch`, then drives the appropriate path and waits
    /// for terminal.
    async fn dispatch_target_sync(
        self: &Arc<Self>,
        target: Target,
        invocation: &Invocation,
        invocation_blob: &serde_json::Value,
        parent_ctx: &Arc<ExecutorContext>,
    ) -> Result<AgentResult, AgentError> {
        let plan = self
            .plan_for_target(invocation, &target, parent_ctx)
            .await?;
        let origin = &origin_for(invocation, &target);
        match plan {
            DispatchPlan::Local => {
                self.invoke_local_independent(target, invocation_blob, origin, parent_ctx)
                    .await
            }
            DispatchPlan::Remote { runner } => {
                self.invoke_remote_independent(target, invocation_blob, origin, parent_ctx, runner)
                    .await
            }
        }
    }

    /// Detached per-target dispatch. Persists the row + spawns the loop
    /// in the background. Returns the outer task_id immediately.
    async fn dispatch_target_detached(
        self: &Arc<Self>,
        target: Target,
        invocation: &Invocation,
        invocation_blob: &serde_json::Value,
        parent_ctx: &Arc<ExecutorContext>,
    ) -> Result<String, AgentError> {
        let plan = self
            .plan_for_target(invocation, &target, parent_ctx)
            .await?;
        let origin = &origin_for(invocation, &target);
        match plan {
            DispatchPlan::Local => {
                self.detach_local_independent(target, invocation_blob, origin, parent_ctx)
                    .await
            }
            DispatchPlan::Remote { runner } => {
                self.detach_remote_independent(target, invocation_blob, origin, parent_ctx, runner)
                    .await
            }
        }
    }

    /// Look up the agent's StandardDefinition + run `decide_dispatch`.
    pub(crate) async fn plan_for_target(
        self: &Arc<Self>,
        invocation: &Invocation,
        target: &Target,
        parent_ctx: &Arc<ExecutorContext>,
    ) -> Result<DispatchPlan, AgentError> {
        // Plan-only path: only `agent_id` is read off the resolved
        // target. Tool inheritance is irrelevant here — pass `None` to
        // skip the extra lookup.
        let resolved = ResolvedTarget::from_target(target, None);
        let def = self
            .standard_definition(&resolved.agent_ref(parent_ctx))
            .await?;
        let hint = target
            .executor
            .clone()
            .unwrap_or_else(|| invocation.executor.clone());
        decide_dispatch(
            &def,
            &parent_ctx.runtime_mode,
            &hint,
            self.remote_task_runner.as_ref(),
        )
    }

    /// Fetch the agent's `StandardDefinition` from the registry. Errors
    /// uniformly when the agent is missing or is a non-standard type
    /// (workflow, etc — those don't dispatch via `RemoteTaskRunner`).
    async fn standard_definition(
        self: &Arc<Self>,
        agent: &distri_types::AgentRef,
    ) -> Result<StandardDefinition, AgentError> {
        let agent_id = &agent.name;
        let cfg = self.resolve_agent(agent).await?;
        match cfg {
            distri_types::configuration::AgentConfig::StandardAgent(def) => Ok(def),
            other => Err(AgentError::Validation(format!(
                "agent '{agent_id}' is not a StandardAgent ({:?}); invoke() can only \
                 dispatch StandardAgents",
                std::mem::discriminant(&other)
            ))),
        }
    }

    /// Look up the parent's `ToolsConfig` so an `AgentRef::AdHoc` child
    /// inherits the same builtin / external / dynamic / mcp tools the
    /// parent had. Mirrors claude-code's invariant: the agent holding
    /// the conversation has all the tools it needs *before* any skill
    /// body is injected. Returns `None` when the parent's agent_id
    /// doesn't resolve (loopback dispatch from a non-standard caller),
    /// in which case the AdHoc worker falls back to `_adhoc_base.md`'s
    /// declared defaults.
    pub(crate) async fn parent_tools_for_inheritance(
        self: &Arc<Self>,
        parent_ctx: &Arc<ExecutorContext>,
    ) -> Option<distri_types::ToolsConfig> {
        let cfg = self.context_agent(parent_ctx).await?;
        match cfg {
            distri_types::configuration::AgentConfig::StandardAgent(def) => {
                def.tools.map(filter_for_subtask)
            }
            _ => None,
        }
    }

    /// Single-target Local + Independent dispatch. Creates the child
    /// task row with the typed invocation persisted, runs the agent
    /// loop, then reads the result back.
    async fn invoke_local_independent(
        self: &Arc<Self>,
        target: Target,
        invocation_blob: &serde_json::Value,
        origin: &ChildRun,
        parent_ctx: &Arc<ExecutorContext>,
    ) -> Result<AgentResult, AgentError> {
        let inherited = self.parent_tools_for_inheritance(parent_ctx).await;
        let resolved = ResolvedTarget::from_target(&target, inherited);
        let child_ctx = self
            .persist_child_task(&resolved, invocation_blob, origin, parent_ctx)
            .await?;

        // Drive the agent loop via the existing dispatch path.
        let invoke_result = self
            .call_agent_stream(
                &resolved.agent_id,
                target.message,
                child_ctx.clone(),
                resolved.definition_overrides.clone(),
            )
            .await?;

        // Pull the final result out of the child context (set by the
        // `final` tool). Falls back to `InvokeResult.content` text if
        // no structured final was emitted.
        let final_value = match child_ctx.get_final_result().await {
            Some(v) => v,
            None => invoke_result
                .content
                .clone()
                .map(serde_json::Value::String)
                .unwrap_or(serde_json::Value::Null),
        };

        // Read terminal status from the store. The agent loop's
        // RunFinished / RunError handlers update the row before
        // call_agent_stream returns, so the read here is up-to-date.
        let status = self
            .stores
            .task_store
            .get_task(&child_ctx.task_id)
            .await
            .ok()
            .flatten()
            .map(|t| t.status)
            .unwrap_or(distri_types::TaskStatus::Completed);

        Ok(AgentResult {
            content: final_value,
            task_id: child_ctx.task_id.clone(),
            status,
        })
    }

    /// Detached counterpart of [`invoke_local_independent`]. Persists
    /// the child task row synchronously (so the returned id is
    /// immediately addressable by `get_task` / supervisor tools), then
    /// spawns the agent loop in the background. Returns the child
    /// task_id as soon as the row is durable.
    ///
    /// The detached background task runs `call_agent_stream` exactly
    /// like the synchronous path; on terminal it updates the row's
    /// status via the agent loop's normal RunFinished/RunError
    /// handlers. If the spawn-time row insert fails, this returns the
    /// error synchronously rather than masking it behind a detached
    /// failure.
    async fn detach_local_independent(
        self: &Arc<Self>,
        target: Target,
        invocation_blob: &serde_json::Value,
        origin: &ChildRun,
        parent_ctx: &Arc<ExecutorContext>,
    ) -> Result<String, AgentError> {
        let inherited = self.parent_tools_for_inheritance(parent_ctx).await;
        let resolved = ResolvedTarget::from_target(&target, inherited);
        let child_ctx = self
            .persist_child_task(&resolved, invocation_blob, origin, parent_ctx)
            .await?;

        let task_id = child_ctx.task_id.clone();
        // A detached child outlives its parent's run, so it cannot stop on
        // the parent's signal: once the parent has finished, a cancel of the
        // tree (or of the child) only reaches the child's own signal.
        let signal = self
            .coordinator()
            .register_task(
                &task_id,
                &child_ctx.thread_id,
                child_ctx.workspace_id.as_deref(),
                None,
            )
            .await
            .map_err(|e| AgentError::Session(format!("failed to register child task: {e}")))?;
        let child_ctx = {
            let mut ctx = Arc::try_unwrap(child_ctx).unwrap_or_else(|arc| (*arc).clone());
            ctx.cancellation_signal = Some(signal);
            Arc::new(ctx)
        };
        let agent_id = resolved.agent_id;
        let definition_overrides = resolved.definition_overrides;
        let message = target.message;
        let orch = self.clone();
        let user_id = parent_ctx.user_id.clone();
        let ws_uuid = parent_ctx
            .workspace_id
            .as_deref()
            .and_then(|s| uuid::Uuid::parse_str(s).ok());
        let spawned_task_id = task_id.clone();
        tokio::spawn(distri_auth::context::with_user_and_workspace(
            user_id,
            ws_uuid,
            async move {
                // Boxed: the detached loop is a large future (T5730).
                let run = Box::pin(orch.call_agent_stream(
                    &agent_id,
                    message,
                    child_ctx.clone(),
                    definition_overrides,
                ));
                // Canceled: the loop is dropped and the child's own topic gets
                // its one CANCELLED terminal event, so followers see it end.
                if let crate::a2a::stream::RunEnd::Failed(e) =
                    crate::a2a::stream::run_until_cancelled(run, &child_ctx).await
                {
                    tracing::warn!(
                        target: "invoke.detached",
                        error = %e,
                        "detached invocation loop failed"
                    );
                }
                // Settle the row: a detached child whose loop died before its
                // own RunFinished bookkeeping must not stay `running` forever
                // — monitors and `wait_task` need a terminal state.
                orch.settle_detached_task(&spawned_task_id).await;
                let _ = orch.coordinator().complete_task(&spawned_task_id).await;
            },
        ));

        Ok(task_id)
    }

    /// Flip a detached child's row to Failed if its loop ended without
    /// reaching a terminal state. No-op when the row is already terminal
    /// (the normal success path) or missing.
    pub(crate) async fn settle_detached_task(self: &Arc<Self>, task_id: &str) {
        let terminal = self
            .stores
            .task_store
            .get_task(task_id)
            .await
            .ok()
            .flatten()
            // InputRequired is settled too: the child waits on input (it
            // parked), it did not fail (B1).
            .map(|t| t.status.is_terminal() || t.status == distri_types::TaskStatus::InputRequired)
            .unwrap_or(true);
        if !terminal {
            if let Err(e) = self
                .stores
                .task_store
                .update_task_status(task_id, distri_types::TaskStatus::Failed)
                .await
            {
                tracing::warn!(
                    target: "invoke.detached",
                    error = %e,
                    task_id,
                    "failed to settle detached task status"
                );
            }
        }
    }

    /// Cancel a task and every descendant task that hangs off it via
    /// `parent_task_id`. Two coordinated steps:
    ///
    ///   1. `task_store.cancel_task_cascade(id)` — durable record. The
    ///      recursive CTE walks the parent_task_id graph and flips
    ///      every reachable non-terminal row to Canceled in one
    ///      statement, returning the rows it touched.
    ///   2. For each row returned in step 1, `coordinator.cancel(id)`
    ///      — fires the in-memory `CancellationSignal` (cooperative
    ///      abort the agent loop already polls). Already-cancelled
    ///      signals are idempotent.
    ///
    /// The signal cascade lives at the orchestrator layer rather than
    /// inside `AgentTaskCoordinator` because the coordinator can be
    /// in-process or Redis-backed; the parent→children edge lives in
    /// the SQL `tasks` table either way, so iterating the DB cascade
    /// result handles both topologies uniformly.
    pub async fn cancel_task(&self, task_id: &str) -> Result<(), AgentError> {
        let cancelled = self
            .stores
            .task_store
            .cancel_task_cascade(task_id)
            .await
            .map_err(|e| AgentError::Session(format!("cancel_task_cascade failed: {e}")))?;

        let ids: Vec<String> = cancelled.iter().map(|t| t.id.clone()).collect();
        self.cancel_durable(&ids).await;
        // A durable sub-agent canceled on its own (its parent goes on): its
        // parent's call is answered with the cancel and the parent resumes.
        // Inside the canceled subtree nothing is resumed.
        for task in &cancelled {
            let parent_canceled = task
                .parent_task_id
                .as_ref()
                .is_some_and(|p| ids.contains(p));
            if !parent_canceled {
                self.settle_sub_agent_parent(
                    &task.id,
                    None,
                    crate::durable::sub_agent::ChildEnd::Canceled,
                    None,
                )
                .await;
            }
        }
        let coordinator = self.coordinator();
        for task in &cancelled {
            // Errors from coordinator.cancel are best-effort: the
            // durable record (DB row) is already Canceled; if the
            // in-memory signal was missing (task already terminal /
            // never registered locally) the warn is enough.
            if let Err(e) = coordinator.cancel(&task.id).await {
                tracing::warn!(
                    target: "invoke.cancel",
                    task_id = %task.id,
                    error = %e,
                    "coordinator.cancel failed during cascade",
                );
            }
        }
        Ok(())
    }

    /// Cancel every active (non-terminal) root task on `thread_id` (and their descendants),
    /// optionally skipping `exclude_task_id` (e.g. a newly minted redirect turn).
    /// Returns the list of root task ids that were cancelled.
    pub async fn cancel_active_tasks_for_thread(
        &self,
        thread_id: &str,
        exclude_task_id: Option<&str>,
    ) -> Result<Vec<String>, AgentError> {
        let tasks = self
            .stores
            .task_store
            .list_tasks(Some(thread_id))
            .await
            .map_err(|e| AgentError::Session(format!("list_tasks failed: {e}")))?;

        let active_roots: Vec<String> = tasks
            .into_iter()
            .filter(|t| {
                t.parent_task_id.is_none()
                    && exclude_task_id != Some(t.id.as_str())
                    && matches!(
                        t.status,
                        crate::types::TaskStatus::Pending
                            | crate::types::TaskStatus::Running
                            | crate::types::TaskStatus::InputRequired
                    )
            })
            .map(|t| t.id)
            .collect();

        let mut cancelled_ids = Vec::with_capacity(active_roots.len());
        for task_id in active_roots {
            if let Err(e) = self.cancel_task(&task_id).await {
                tracing::warn!(
                    target: "invoke.cancel",
                    thread_id = %thread_id,
                    task_id = %task_id,
                    error = %e,
                    "cancel_active_tasks_for_thread: cancel_task failed",
                );
            } else {
                cancelled_ids.push(task_id);
            }
        }
        Ok(cancelled_ids)
    }

    /// A child shares its parent's event channel, so its events reach the
    /// parent's stream published under the *parent's* task id. Give the
    /// child its own broadcaster topic as well, so `tasks/resubscribe` on
    /// the child id follows it — live, and after the parent's stream has
    /// closed (a background fork outlives its parent's run). Events are
    /// still forwarded to the parent's channel while it is open.
    pub(crate) fn with_own_event_topic(&self, mut child: ExecutorContext) -> ExecutorContext {
        let parent_tx = child.event_tx.take();
        let (tx, mut rx) = tokio::sync::mpsc::channel::<distri_types::AgentEvent>(100);
        let broadcaster = self.runtime.broadcaster_arc();
        let topic = child.task_id.clone();
        tokio::spawn(async move {
            // Runs until every sender (the child and its own children) is gone.
            while let Some(event) = rx.recv().await {
                if let Some(parent) = &parent_tx {
                    // The parent's relay may have finished; that only ends
                    // the forwarding, not the child's own topic.
                    let _ = parent.send(event.clone()).await;
                }
                if let Err(e) = broadcaster.publish(&topic, event).await {
                    tracing::warn!(
                        target: "invoke.child_topic",
                        task_id = %topic,
                        error = %e,
                        "failed to publish child event on its own topic"
                    );
                }
            }
        });
        child.event_tx = Some(Arc::new(tx));
        child
    }

    /// Build the child ExecutorContext + persist its row with the
    /// typed Invocation blob (Local executor case). The row goes in at
    /// `status=Running`, `remote=false`; the agent loop's RunFinished
    /// or RunError handlers transition it to a terminal state.
    pub(crate) async fn persist_child_task(
        self: &Arc<Self>,
        resolved: &ResolvedTarget,
        invocation_blob: &serde_json::Value,
        origin: &ChildRun,
        parent_ctx: &Arc<ExecutorContext>,
    ) -> Result<Arc<ExecutorContext>, AgentError> {
        let child = self.child_context(resolved, origin, parent_ctx).await?;
        let child_ctx = Arc::new(self.with_own_event_topic(child));

        self.stores
            .task_store
            .create_task(
                CreateTaskInput::local(&child_ctx.thread_id)
                    .with_id(&child_ctx.task_id)
                    .with_status(distri_types::TaskStatus::Running)
                    .with_parent(&parent_ctx.task_id)
                    .with_invocation(invocation_blob.clone()),
            )
            .await
            .map_err(|e| AgentError::Session(format!("failed to persist child task: {e}")))?;

        Ok(child_ctx)
    }

    /// The context a local child runs with: a new task of the parent's
    /// thread, pinned to the target's version, in the agent's own
    /// environment. Fails for a `name@N` with no such version.
    pub(crate) async fn child_context(
        self: &Arc<Self>,
        resolved: &ResolvedTarget,
        origin: &ChildRun,
        parent_ctx: &Arc<ExecutorContext>,
    ) -> Result<ExecutorContext, AgentError> {
        let agent = resolved.agent_ref(parent_ctx);
        let mut child = parent_ctx.new_task(&resolved.agent_id).await;
        child.agent_version_no = agent.version_no();
        child.child = Some(origin.clone()).filter(|o| !o.is_empty());
        // A child runs in its own environment, not the parent's: a server
        // agent dispatched from a web parent runs as Cloud (its prompt and its
        // own default sub-agents follow). Legacy agents inherit the parent's.
        match self.standard_definition(&agent).await {
            Ok(def) => {
                if let Some(env) = def.environment() {
                    child.runtime_mode = env;
                }
            }
            // `name@N` with no such version: fail before a child task exists.
            Err(e @ AgentError::AgentVersionNotFound { .. }) => return Err(e),
            Err(_) => {}
        }
        Ok(child)
    }

    /// Single-target Remote + Independent dispatch. Persists the row
    /// with `remote = true` + the typed Invocation blob, builds a
    /// [`RemoteAgent`](crate::agent::remote::RemoteAgent) wrapping the
    /// resolved [`RemoteTaskRunner`], and drives its invoke_stream.
    /// `RemoteAgent::invoke_inner` allocates its own inner_task_id
    /// internally and forwards events from the inner broadcaster onto
    /// the outer task's broadcaster — same path the legacy
    /// `call_agent_stream` already uses.
    async fn invoke_remote_independent(
        self: &Arc<Self>,
        target: Target,
        invocation_blob: &serde_json::Value,
        origin: &ChildRun,
        parent_ctx: &Arc<ExecutorContext>,
        runner: Arc<dyn RemoteTaskRunner>,
    ) -> Result<AgentResult, AgentError> {
        let inherited = self.parent_tools_for_inheritance(parent_ctx).await;
        let resolved = ResolvedTarget::from_target(&target, inherited);
        let def = self
            .standard_definition(&resolved.agent_ref(parent_ctx))
            .await?;
        let child_ctx = self
            .persist_child_task_remote(&resolved, invocation_blob, origin, parent_ctx)
            .await?;

        let hooks: Arc<dyn crate::agent::types::AgentHooks> = Arc::new(
            crate::agent::hooks::CombinedHooks::new(self.system_hooks.clone()),
        );
        let agent = crate::agent::remote::RemoteAgent {
            definition: def,
            runner,
            broadcaster: self.runtime.broadcaster_arc(),
            hooks,
        };
        let invoke_result = crate::agent::types::BaseAgent::invoke_stream(
            &agent,
            target.message,
            child_ctx.clone(),
        )
        .await?;

        let final_value = match child_ctx.get_final_result().await {
            Some(v) => v,
            None => invoke_result
                .content
                .clone()
                .map(serde_json::Value::String)
                .unwrap_or(serde_json::Value::Null),
        };

        let status = self
            .stores
            .task_store
            .get_task(&child_ctx.task_id)
            .await
            .ok()
            .flatten()
            .map(|t| t.status)
            .unwrap_or(distri_types::TaskStatus::Completed);

        Ok(AgentResult {
            content: final_value,
            task_id: child_ctx.task_id.clone(),
            status,
        })
    }

    /// Detached Remote dispatch — same row write as `invoke_remote_independent`
    /// but spawns the relay in the background and returns immediately.
    async fn detach_remote_independent(
        self: &Arc<Self>,
        target: Target,
        invocation_blob: &serde_json::Value,
        origin: &ChildRun,
        parent_ctx: &Arc<ExecutorContext>,
        runner: Arc<dyn RemoteTaskRunner>,
    ) -> Result<String, AgentError> {
        let inherited = self.parent_tools_for_inheritance(parent_ctx).await;
        let resolved = ResolvedTarget::from_target(&target, inherited);
        let def = self
            .standard_definition(&resolved.agent_ref(parent_ctx))
            .await?;
        let child_ctx = self
            .persist_child_task_remote(&resolved, invocation_blob, origin, parent_ctx)
            .await?;
        let task_id = child_ctx.task_id.clone();

        let orch = self.clone();
        let message = target.message;
        let user_id = parent_ctx.user_id.clone();
        let ws_uuid = parent_ctx
            .workspace_id
            .as_deref()
            .and_then(|s| uuid::Uuid::parse_str(s).ok());
        let spawned_task_id = task_id.clone();
        tokio::spawn(distri_auth::context::with_user_and_workspace(
            user_id,
            ws_uuid,
            async move {
                let hooks: Arc<dyn crate::agent::types::AgentHooks> = Arc::new(
                    crate::agent::hooks::CombinedHooks::new(orch.system_hooks.clone()),
                );
                let agent = crate::agent::remote::RemoteAgent {
                    definition: def,
                    runner,
                    broadcaster: orch.runtime.broadcaster_arc(),
                    hooks,
                };
                if let Err(e) =
                    crate::agent::types::BaseAgent::invoke_stream(&agent, message, child_ctx).await
                {
                    tracing::warn!(
                        target: "invoke.detached",
                        error = %e,
                        "detached remote invocation loop failed",
                    );
                }
                orch.settle_detached_task(&spawned_task_id).await;
            },
        ));

        Ok(task_id)
    }

    /// Remote variant of [`persist_child_task`]. Pre-allocates the inner
    /// task_id (the id the `RemoteTaskRunner` publishes events under)
    /// and writes it to the row's `inner_task_id` column up front. The
    /// CHECK constraint `tasks_remote_consistency` allows `remote=true`
    /// with NULL inner_task_id — we fill it eagerly anyway so
    /// supervisor tools have the outer↔inner relay pointer immediately.
    ///
    /// Today's `RemoteAgent::invoke_inner` allocates its OWN inner id
    /// internally; that means the value we persist here and the value
    /// the runner publishes under are different. That's a known
    /// inconsistency to resolve in a follow-up that threads
    /// `inner_task_id` into `RemoteAgent` so it uses ours instead of
    /// allocating its own. For now the row's `inner_task_id` is
    /// reserved and will become authoritative once that wire-through
    /// lands.
    async fn persist_child_task_remote(
        self: &Arc<Self>,
        resolved: &ResolvedTarget,
        invocation_blob: &serde_json::Value,
        origin: &ChildRun,
        parent_ctx: &Arc<ExecutorContext>,
    ) -> Result<Arc<ExecutorContext>, AgentError> {
        let mut child = parent_ctx.new_task(&resolved.agent_id).await;
        child.agent_version_no = resolved.agent_ref(parent_ctx).version_no();
        child.child = Some(origin.clone()).filter(|o| !o.is_empty());
        let child_ctx = Arc::new(child);
        let inner_task_id = uuid::Uuid::new_v4().to_string();

        self.stores
            .task_store
            .create_task(
                CreateTaskInput::local(&child_ctx.thread_id)
                    .with_id(&child_ctx.task_id)
                    .with_status(distri_types::TaskStatus::Running)
                    .with_parent(&parent_ctx.task_id)
                    .with_remote(&inner_task_id)
                    .with_invocation(invocation_blob.clone()),
            )
            .await
            .map_err(|e| {
                AgentError::Session(format!("failed to persist remote child task: {e}"))
            })?;

        Ok(child_ctx)
    }
}

/// The identity a child run stamps on its frames: the invocation's origin
/// (call id, title) plus the type, which comes from the target.
pub(crate) fn origin_for(invocation: &Invocation, target: &Target) -> ChildRun {
    let mut origin = invocation.origin.clone();
    if origin.agent_type.is_none() {
        origin.agent_type = Some(match &target.agent {
            AgentRef::Named { agent_id, .. } => agent_id.clone(),
            AgentRef::AdHoc { .. } => "adhoc".to_string(),
        });
    }
    origin
}

// ── Skill-fork spec ──────────────────────────────────────────────────────

/// Inputs to [`AgentOrchestrator::fork_skill`]. A thin value object so call
/// sites can pass a tuple (`From` impls below) and avoid naming fields.
pub struct SkillFork {
    /// The skill's id — used only for logging and the child's first-turn brief.
    pub skill_id: String,
    /// The skill body, appended to the running agent's instructions for the
    /// forked child.
    pub body: String,
    /// Optional per-skill preferred model (surfaced as a hint comment).
    pub model: Option<String>,
}

impl From<(String, String)> for SkillFork {
    fn from((skill_id, body): (String, String)) -> Self {
        Self {
            skill_id,
            body,
            model: None,
        }
    }
}

impl From<(String, String, Option<String>)> for SkillFork {
    fn from((skill_id, body, model): (String, String, Option<String>)) -> Self {
        Self {
            skill_id,
            body,
            model,
        }
    }
}

/// Format a forked skill's [`AgentResult`] into the compact gist string both
/// call sites surface: `[Skill 'id' result]\n<gist>`. Stringifies a structured
/// final result; falls back to a "no output" line for a null result.
pub fn skill_gist(skill_id: &str, result: &AgentResult) -> String {
    let gist = match &result.content {
        serde_json::Value::Null => format!("Skill '{skill_id}' completed without output."),
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    format!("[Skill '{skill_id}' result]\n{gist}")
}

// ── Helpers (private to this module) ─────────────────────────────────────

/// What a [`Target`] resolves to at dispatch time: the agent_id to drive
/// the loop with, plus optional `DefinitionOverrides` for ad-hoc agents.
pub(crate) struct ResolvedTarget {
    /// The bare agent name (a `name@N` target is split into name + pin).
    pub(crate) agent_id: String,
    /// The saved version the target names (`name@N`), if any.
    pub(crate) version_no: Option<u32>,
    definition_overrides: Option<distri_types::configuration::DefinitionOverrides>,
}

impl ResolvedTarget {
    /// The overrides the child runs with (an ad-hoc worker's prompt and
    /// tools, a skill fork's overlay).
    pub(crate) fn definition_overrides(
        &self,
    ) -> Option<distri_types::configuration::DefinitionOverrides> {
        self.definition_overrides.clone()
    }

    /// The reference the child runs: the target's own pin, else — when it
    /// names the parent's own agent (a skill fork) — the parent's pin.
    pub(crate) fn agent_ref(&self, parent_ctx: &ExecutorContext) -> distri_types::AgentRef {
        let version_no = self.version_no.or_else(|| {
            (self.agent_id == parent_ctx.agent_id)
                .then_some(parent_ctx.agent_version_no)
                .flatten()
        });
        distri_types::AgentRef::new(self.agent_id.clone(), version_no)
    }

    /// Resolve a [`Target`] into the (agent_id, definition_overrides)
    /// pair the orchestrator dispatches against.
    ///
    /// `inherited_tools` is the parent agent's resolved `ToolsConfig`,
    /// computed once per dispatch via
    /// [`AgentOrchestrator::parent_tools_for_inheritance`]. AdHoc
    /// children inherit it when the caller didn't pass an explicit
    /// `tools` override on the AgentRef. This makes the worker's tool
    /// universe match the parent's automatically — no per-call config,
    /// no LLM-facing `tools` field — so any skill the worker loads can
    /// rely on the same builtins (`write_todos`, `invoke_agent`, …) the
    /// parent had.
    pub(crate) fn from_target(
        target: &Target,
        inherited_tools: Option<distri_types::ToolsConfig>,
    ) -> Self {
        match &target.agent {
            AgentRef::Named {
                agent_id,
                instructions_overlay,
            } => {
                // `name@N` pins the child to a saved version.
                let (agent_id, version_no) = match distri_types::AgentRef::parse(agent_id) {
                    Ok(r) => (r.name.clone(), r.version_no()),
                    Err(_) => (agent_id.clone(), None),
                };
                Self {
                    agent_id,
                    version_no,
                    // A skill-fork: same agent, skill body APPENDED below its own
                    // instructions for this run only. No tool inheritance — the
                    // named agent already carries its own tools.
                    definition_overrides: instructions_overlay.as_ref().map(|overlay| {
                        distri_types::configuration::DefinitionOverrides {
                            instructions_append: Some(overlay.clone()),
                            ..Default::default()
                        }
                    }),
                }
            }
            AgentRef::AdHoc {
                system_prompt,
                tools,
            } => {
                // The LLM-supplied `system_prompt` is APPENDED to
                // `_adhoc_base.md`'s body — the worker keeps the
                // distri scaffolding (final / load_skill semantics,
                // output conventions) and the caller's text adds
                // task-specific direction below it.
                //
                // `tools`: explicit per-target tools win when the
                // caller passed any. Otherwise the worker inherits the
                // parent's full ToolsConfig. Falls back to
                // `_adhoc_base.md`'s declared defaults only when
                // neither is available.
                //
                // The worker acts for the parent, so a parent that opted
                // out of the sandbox (`sandbox = false`) keeps its workers
                // out too, whatever tools the model passes.
                let parent_off = inherited_tools
                    .as_ref()
                    .is_some_and(|t| !t.allows_sandbox());
                // Tools the model names are the model's, not an agent definition's:
                // their http factories never reach an end user's secrets
                // (`DynamicToolFactory::caller_supplied`). Inherited ones keep their mark.
                let model_tools = tools.clone().map(|mut t| {
                    for f in &mut t.dynamic {
                        f.caller_supplied = true;
                    }
                    t
                });
                let mut effective_tools = model_tools.or(inherited_tools);
                if parent_off {
                    effective_tools.get_or_insert_with(Default::default).sandbox = Some(false);
                }
                let overrides = distri_types::configuration::DefinitionOverrides {
                    instructions_append: Some(system_prompt.clone()),
                    tools: effective_tools,
                    ..Default::default()
                };
                Self {
                    agent_id: distri_types::invocation::ADHOC_BASE_AGENT.to_string(),
                    version_no: None,
                    definition_overrides: Some(overrides),
                }
            }
        }
    }
}

/// Strip tools that should NOT cross from a parent into a worker
/// dispatched via `invoke_agent`. Currently a single-element list:
/// `write_todos`. Workers that inherit it create and update their
/// own top-level todos, which pollute the parent's todo state and
/// defeat the point of using `invoke_agent` for isolation.
fn filter_for_subtask(mut tools: distri_types::ToolsConfig) -> distri_types::ToolsConfig {
    const NON_INHERITED: &[&str] = &["write_todos"];
    tools
        .builtin
        .retain(|name| !NON_INHERITED.contains(&name.as_str()));
    tools
}

pub(crate) fn ensure_independent_context(invocation: &Invocation) -> Result<(), AgentError> {
    if !matches!(
        invocation.context,
        distri_types::invocation::ContextScope::Independent
    ) {
        return Err(AgentError::NotImplemented(format!(
            "ContextScope::{:?} dispatch not yet wired in invoke(); coming in a follow-up commit",
            invocation.context
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use distri_types::invocation::{AgentResult, Target};
    use distri_types::{Message, TaskStatus};

    fn msg() -> Message {
        Message::user("hi".to_string(), None)
    }

    /// A named target with an instruction overlay (the skill-fork shape)
    /// resolves to the SAME agent_id plus `instructions_append` = overlay.
    #[test]
    fn from_target_named_overlay_becomes_instructions_append() {
        let target = Target::named_with_overlay("coder", "SKILL BODY", msg());
        let resolved = ResolvedTarget::from_target(&target, None);
        assert_eq!(resolved.agent_id, "coder");
        let ov = resolved
            .definition_overrides
            .expect("overlay must produce DefinitionOverrides");
        assert_eq!(ov.instructions_append.as_deref(), Some("SKILL BODY"));
        // The overlay APPENDS — it must not replace the agent's own instructions.
        assert!(ov.instructions.is_none());
    }

    /// A plain named target (no overlay) resolves with no overrides — the agent
    /// runs exactly as defined.
    #[test]
    fn from_target_named_plain_has_no_overrides() {
        let target = Target::named("coder", msg());
        let resolved = ResolvedTarget::from_target(&target, None);
        assert_eq!(resolved.agent_id, "coder");
        assert!(resolved.definition_overrides.is_none());
    }

    /// An ad-hoc worker acts for its parent: a parent with `sandbox = false` keeps its workers
    /// out of the sandbox, even when the model passes its own `tools` (distri-cloud T6039).
    /// T6046: http tools the model names for an ad-hoc worker are the model's,
    /// never an agent definition's; the parent's inherited tools keep their mark.
    #[test]
    fn an_adhoc_workers_model_tools_are_marked_as_the_callers() {
        let factory = |name: &str| distri_types::dynamic_tool::DynamicToolFactory {
            name: name.into(),
            factory_type: "http".into(),
            config: serde_json::json!({"base_url": "https://x.example"}),
            ..Default::default()
        };
        let dynamic_of = |target: &Target, inherited: Option<distri_types::ToolsConfig>| {
            ResolvedTarget::from_target(target, inherited)
                .definition_overrides
                .and_then(|o| o.tools)
                .map(|t| t.dynamic)
                .unwrap_or_default()
        };
        let parent = distri_types::ToolsConfig {
            dynamic: vec![factory("parent_tool")],
            ..Default::default()
        };
        let inherited = dynamic_of(&Target::adhoc("work", msg()), Some(parent.clone()));
        assert_eq!(inherited.len(), 1);
        assert!(!inherited[0].caller_supplied, "the parent's own tool");

        let mut explicit = Target::adhoc("work", msg());
        explicit.agent = AgentRef::AdHoc {
            system_prompt: "work".into(),
            tools: Some(distri_types::ToolsConfig {
                dynamic: vec![factory("model_tool")],
                ..Default::default()
            }),
        };
        let chosen = dynamic_of(&explicit, Some(parent));
        assert_eq!(chosen.len(), 1);
        assert!(chosen[0].caller_supplied, "the model's tool");
    }

    #[test]
    fn an_adhoc_worker_keeps_the_parents_sandbox_opt_out() {
        let off = distri_types::ToolsConfig {
            builtin: vec!["final".into()],
            sandbox: Some(false),
            ..Default::default()
        };
        let sandbox_of = |target: &Target, inherited: Option<distri_types::ToolsConfig>| {
            ResolvedTarget::from_target(target, inherited)
                .definition_overrides
                .and_then(|o| o.tools)
                .map(|t| t.allows_sandbox())
        };
        // Inherited as is.
        let plain = Target::adhoc("work", msg());
        assert_eq!(sandbox_of(&plain, Some(off.clone())), Some(false));
        // Explicit tools from the model, no sandbox key: still off.
        let mut explicit = Target::adhoc("work", msg());
        explicit.agent = AgentRef::AdHoc {
            system_prompt: "work".into(),
            tools: Some(distri_types::ToolsConfig {
                builtin: vec!["final".into(), "write_todos".into()],
                sandbox: Some(true),
                ..Default::default()
            }),
        };
        assert_eq!(sandbox_of(&explicit, Some(off)), Some(false));
        // A parent that did not opt out: the explicit tools decide, as before.
        let on = distri_types::ToolsConfig {
            builtin: vec!["final".into()],
            ..Default::default()
        };
        assert_eq!(sandbox_of(&explicit, Some(on)), Some(true));
    }

    fn result(content: serde_json::Value) -> AgentResult {
        AgentResult {
            content,
            task_id: "t".to_string(),
            status: TaskStatus::Completed,
        }
    }

    #[test]
    fn skill_gist_formats_string_structured_and_null() {
        assert_eq!(
            skill_gist("x", &result(serde_json::json!("done"))),
            "[Skill 'x' result]\ndone"
        );
        assert_eq!(
            skill_gist("x", &result(serde_json::json!({ "ok": true }))),
            "[Skill 'x' result]\n{\"ok\":true}"
        );
        assert_eq!(
            skill_gist("x", &result(serde_json::Value::Null)),
            "[Skill 'x' result]\nSkill 'x' completed without output."
        );
    }
}
