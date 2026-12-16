//! Durable runs in the engine: the per-segment handle the agent loop and the
//! executor write through ([`DurableRun`]), the host hook a resume runs
//! through ([`ResumeHook`]), and the worker that claims, runs, parks and reaps
//! segments ([`worker`]).
//!
//! Enabled per orchestrator with `AgentOrchestratorBuilder::with_durable_runs`
//! (OSS server: `DISTRI_DURABLE_RUNS=1`). When off, nothing here runs and the
//! old in-memory wait path is used unchanged.

pub mod api;
pub mod sub_agent;
pub mod worker;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use distri_types::configuration::DefinitionOverrides;
use distri_types::durable::{
    Claim, PendingCallStore, PendingStep, RunInputs, RunPrincipal, RunQueue, RunState,
    SkillSnapshotState, WaitingOn, WakeNotifier,
};
use distri_types::{Part, ToolCall, ToolResponse};
use tokio::sync::{Mutex, RwLock};

use crate::agent::ExecutorContext;
use crate::AgentError;

pub use api::{AnswerError, CompleteToolError, CompleteToolOutcome, PendingAnswer};
pub use worker::{RunWorker, SegmentStart, TickReport};

/// Host hook run before every resumed segment (B7, S1): re-establish the
/// tenant task-locals the host needs beyond user/workspace, re-validate the
/// principal (a revoked key or removed member fails the task), and rebuild
/// what is not stored (env vars, connections, bot env). The OSS default does
/// nothing.
#[async_trait]
pub trait ResumeHook: Send + Sync {
    /// Called with the stored inputs and the context rebuilt from them,
    /// inside `with_user_and_workspace(principal)`. An error fails the task
    /// with that message. The hook may refill what it kept out of the stored
    /// inputs (e.g. a short-lived credential in `definition_overrides`); the
    /// segment runs with the inputs as the hook leaves them (not saved).
    async fn before_resume(
        &self,
        task_id: &str,
        inputs: &mut RunInputs,
        context: &mut ExecutorContext,
    ) -> Result<(), AgentError> {
        let _ = (task_id, inputs, context);
        Ok(())
    }

    /// Wrap the whole resumed segment (e.g. a cloud `ResumeScope` task-local).
    /// Default: run it as is.
    async fn scope(
        &self,
        inputs: &RunInputs,
        segment: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>,
    ) {
        let _ = inputs;
        segment.await
    }

    /// Fill host-specific principal fields when the first request stores its
    /// inputs (`api_key_id`, `auth_scope`, …). Default: leave as built.
    ///
    /// A host whose task rows record `started_by` must fill `token_type` and
    /// `auth_scope` here (`main` and `workspace` for a person acting in person,
    /// never `main` for a credential issued on someone's behalf), or implement
    /// [`ResumeHook::continues_in_person`] itself: the default rule
    /// refuses a principal with no `token_type` on such a row.
    async fn on_store_inputs(&self, inputs: &mut RunInputs) {
        let _ = inputs;
    }

    /// Whether a new run of this workspace goes through durable mode (a
    /// host's per-workspace switch). `false`: the request runs the legacy
    /// in-memory path even though the orchestrator has a durable runtime.
    /// Default: always.
    async fn durable_enabled(&self, workspace_id: Option<&str>) -> bool {
        let _ = workspace_id;
        true
    }

    /// Whether the request's caller is a person who may answer a question or
    /// an approval (`ask_user`, `approval`): a host refuses credentials with no
    /// person behind them (a run's own token, an execute-only key), so an agent
    /// cannot grant its own approval. Client-tool calls are not affected.
    /// Default: everyone.
    async fn caller_is_person(&self) -> bool {
        true
    }

    /// Whether `request` may continue `task`, a run that stored no inputs: with nothing
    /// stored to rebuild the starter's context from, only the starter, acting in person, may.
    /// A host overrides it when its task rows name a starter in another format than the
    /// principal's `user_id`, or when some of its credentials that are not a person in
    /// person (a start replayed from its own queue, say) may still continue.
    /// Default: [`may_continue_without_inputs`].
    async fn continues_in_person(
        &self,
        task: &distri_types::Task,
        request: &RunPrincipal,
    ) -> bool {
        may_continue_without_inputs(task.started_by.as_deref(), request)
    }

    /// The run finished (not parked, not failed or canceled) at the end of
    /// a segment. `state.segments > 1` means it parked at least once, so the
    /// request stream that started it may be gone: a host delivers the final
    /// answer to `inputs.reply_to` here (B6). Called after the claim is
    /// released. Default: nothing.
    async fn on_finished(
        &self,
        task_id: &str,
        inputs: &RunInputs,
        state: &RunState,
        context: &ExecutorContext,
    ) {
        let _ = (task_id, inputs, state, context);
    }
}

/// The OSS default [`ResumeHook`].
#[derive(Debug, Default)]
pub struct NoopResumeHook;
#[async_trait]
impl ResumeHook for NoopResumeHook {}

/// Everything durable mode needs, owned by the orchestrator.
#[derive(Clone)]
pub struct DurableRuntime {
    pub run_queue: Arc<dyn RunQueue>,
    pub pending_calls: Arc<dyn PendingCallStore>,
    pub notifier: Arc<dyn WakeNotifier>,
    pub resume_hook: Arc<dyn ResumeHook>,
    /// This process's worker id (lease owner).
    pub worker_id: String,
    pub lease: Duration,
    pub renew_every: Duration,
}

impl std::fmt::Debug for DurableRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DurableRuntime")
            .field("worker_id", &self.worker_id)
            .finish()
    }
}

impl DurableRuntime {
    pub fn new(
        run_queue: Arc<dyn RunQueue>,
        pending_calls: Arc<dyn PendingCallStore>,
        notifier: Arc<dyn WakeNotifier>,
        resume_hook: Arc<dyn ResumeHook>,
    ) -> Self {
        Self {
            run_queue,
            pending_calls,
            notifier,
            resume_hook,
            worker_id: format!("worker-{}", uuid::Uuid::new_v4()),
            lease: Duration::from_secs(distri_types::durable::DEFAULT_LEASE_SECS),
            renew_every: Duration::from_secs(distri_types::durable::LEASE_RENEW_EVERY_SECS),
        }
    }

    /// In-memory stores and an in-process notifier.
    pub fn in_memory() -> Self {
        let stores = distri_stores::DurableStores::in_memory();
        Self::new(
            stores.run_queue,
            stores.pending_calls,
            Arc::new(distri_stores::InProcessWakeNotifier::new()),
            Arc::new(NoopResumeHook),
        )
    }
}

/// How a segment starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentKind {
    /// A request's message starts the run (or a new turn of it).
    Fresh,
    /// A wake continues a parked (or crashed) step; no new user message.
    Resume,
    /// A new user message reaches a parked task (N1): its pending calls were
    /// canceled; fold them, then process the message.
    ResumeWithMessage,
}

/// The handle of one running segment: its claim and the run state it writes
/// (fenced by the claim's lease).
pub struct DurableRun {
    pub claim: Claim,
    pub runtime: Arc<DurableRuntime>,
    pub kind: SegmentKind,
    pub state: Mutex<RunState>,
    /// Set by the agent loop when the segment parks.
    pub parked: Mutex<Option<WaitingOn>>,
    /// Set when a fenced write was refused or a renewal failed.
    pub lease_lost: AtomicBool,
    /// Fires when the lease is lost: the worker drops the segment.
    pub lease_lost_token: tokio_util::sync::CancellationToken,
    /// Deadline of client tool calls this segment creates.
    pub deadline_secs: RwLock<Option<u64>>,
}

impl std::fmt::Debug for DurableRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DurableRun")
            .field("task_id", &self.claim.task_id)
            .field("kind", &self.kind)
            .finish()
    }
}

impl DurableRun {
    pub fn new(
        claim: Claim,
        runtime: Arc<DurableRuntime>,
        kind: SegmentKind,
        state: RunState,
    ) -> Self {
        Self {
            claim,
            runtime,
            kind,
            state: Mutex::new(state),
            parked: Mutex::new(None),
            lease_lost: AtomicBool::new(false),
            lease_lost_token: tokio_util::sync::CancellationToken::new(),
            deadline_secs: RwLock::new(None),
        }
    }

    pub fn is_resume(&self) -> bool {
        matches!(
            self.kind,
            SegmentKind::Resume | SegmentKind::ResumeWithMessage
        )
    }

    pub fn lost(&self) -> bool {
        self.lease_lost.load(Ordering::SeqCst)
    }

    pub fn mark_lost(&self) {
        self.lease_lost.store(true, Ordering::SeqCst);
        self.lease_lost_token.cancel();
    }

    /// Save the state under the claim. `false` (and the segment is marked
    /// lost) when fenced out.
    pub async fn save(&self) -> bool {
        let state = self.state.lock().await.clone();
        self.save_state(&state).await
    }

    async fn save_state(&self, state: &RunState) -> bool {
        match self.runtime.run_queue.save_state(&self.claim, state).await {
            Ok(true) => true,
            Ok(false) => {
                tracing::warn!(task_id = %self.claim.task_id, "run state write fenced out: lease lost");
                self.mark_lost();
                false
            }
            Err(e) => {
                tracing::warn!(task_id = %self.claim.task_id, error = %e, "failed to save run state");
                false
            }
        }
    }

    /// Journal a step before its tool calls are dispatched (S2).
    pub async fn begin_step(
        &self,
        step_id: &str,
        assistant_parts: Vec<Part>,
        tool_calls: &[ToolCall],
    ) {
        {
            let mut s = self.state.lock().await;
            s.pending_step = Some(PendingStep {
                step_id: step_id.to_string(),
                assistant_parts,
                tool_calls: tool_calls.to_vec(),
                ..Default::default()
            });
        }
        self.save().await;
    }

    /// Record the dispatch facts of the journaled step: which calls wait
    /// outside the worker, which inline ones are replay-safe.
    pub async fn set_dispatch(&self, pending: Vec<String>, replay_safe: Vec<String>) {
        {
            let mut s = self.state.lock().await;
            if let Some(step) = s.pending_step.as_mut() {
                step.pending = pending;
                step.replay_safe = replay_safe;
            }
        }
        self.save().await;
    }

    pub async fn mark_in_flight(&self, tool_call_id: &str) {
        {
            let mut s = self.state.lock().await;
            if let Some(step) = s.pending_step.as_mut() {
                if !step.in_flight.iter().any(|i| i == tool_call_id) {
                    step.in_flight.push(tool_call_id.to_string());
                }
            }
        }
        self.save().await;
    }

    /// Save an inline result as it finishes (S2).
    pub async fn record_result(&self, response: &ToolResponse) {
        {
            let mut s = self.state.lock().await;
            if let Some(step) = s.pending_step.as_mut() {
                step.in_flight.retain(|i| i != &response.tool_call_id);
                step.results
                    .retain(|r| r.tool_call_id != response.tool_call_id);
                step.results.push(response.clone());
            }
        }
        self.save().await;
    }

    /// The step is fully stored in the scratchpad: drop the journal.
    pub async fn clear_step(&self) {
        self.state.lock().await.pending_step = None;
        self.save().await;
    }

    /// Copy the per-run state that lives on the context (usage, iterations,
    /// loaded deferred tools, skills) into the run state and save it.
    pub async fn sync_from_context(&self, ctx: &ExecutorContext) -> bool {
        let usage = ctx.get_usage().await;
        let loaded = ctx.get_loaded_deferred_tools().await;
        let skills = ctx.skill_tracker.read().await.snapshots();
        let mut s = self.state.lock().await;
        s.input_tokens = usage.input_tokens;
        s.output_tokens = usage.output_tokens;
        s.cached_tokens = usage.cached_tokens;
        s.model = usage.model.clone();
        s.iterations = usage.current_iteration;
        let mut loaded: Vec<String> = loaded.into_iter().collect();
        loaded.sort();
        s.loaded_deferred_tools = loaded;
        s.skills = skills
            .into_iter()
            .map(|k| SkillSnapshotState {
                skill_id: k.skill_id,
                content: k.content,
                loaded_at: k.loaded_at,
                estimated_tokens: k.estimated_tokens,
            })
            .collect();
        let state = s.clone();
        drop(s);
        self.save_state(&state).await
    }
}

/// Put a stored run state back on a fresh context (S1, S29).
pub async fn restore_state(ctx: &ExecutorContext, state: &RunState) {
    {
        let mut u = ctx.usage.write().await;
        u.input_tokens = state.input_tokens;
        u.output_tokens = state.output_tokens;
        u.cached_tokens = state.cached_tokens;
        u.tokens = state.input_tokens + state.output_tokens;
        u.current_iteration = state.iterations;
        if u.model.is_none() {
            u.model = state.model.clone();
        }
    }
    ctx.mark_deferred_tools_loaded(state.loaded_deferred_tools.iter().cloned())
        .await;
    let mut tracker = ctx.skill_tracker.write().await;
    for k in &state.skills {
        tracker.track(k.skill_id.clone(), k.content.clone(), k.loaded_at);
    }
}

/// How a resumer is named on the run's record: `end_user:<key>` for an end user, else
/// `user:<id>`.
pub fn actor_of(principal: &RunPrincipal) -> String {
    match &principal.identity.end_user_key {
        Some(key) => format!("end_user:{key}"),
        None => format!("user:{}", principal.user_id),
    }
}

/// The default of [`ResumeHook::continues_in_person`]: whether the request may continue a
/// run that stored no inputs, whose task row names who started it (`started_by`, a user id
/// or an end user's key, as the request's principal names them). A row that names no one
/// (a standalone server's) leaves it to the request. An end user matches by its key. A user
/// matches by `user_id` only when it acts in person ([`acts_in_person`]): credentials
/// issued on a user's behalf (end-user and embed tokens, run tokens, API keys) carry its
/// `user_id` too.
pub fn may_continue_without_inputs(started_by: Option<&str>, request: &RunPrincipal) -> bool {
    let Some(owner) = started_by else {
        return true;
    };
    (owner == request.user_id && acts_in_person(request))
        || request.identity.end_user_key.as_deref() == Some(owner)
}

/// Whether `principal` is its `user_id` acting in person: a `main` token, a `workspace` scope
/// (or none recorded), and no end user, public (embed) client or API key. Fail-closed: a
/// principal with no `token_type`, or any other token type or scope, is not.
pub fn acts_in_person(principal: &RunPrincipal) -> bool {
    principal.token_type.as_deref() == Some("main")
        && principal.auth_scope.as_deref().is_none_or(|s| s == "workspace")
        && principal.identity.end_user_key.is_none()
        && principal.end_user_external_id.is_none()
        && principal.public_client_id.is_none()
        && principal.api_key_id.is_none()
}

/// Whether `request` is the run's starter: the same user, workspace and end user as the
/// principal the run stored (a different key or scope of the same person still is).
pub fn is_starter(stored: &RunPrincipal, request: &RunPrincipal) -> bool {
    stored.user_id == request.user_id
        && stored.workspace_id == request.workspace_id
        && stored.identity == request.identity
}

/// What a request saves for the run it starts or resumes (T7314). The run stays the
/// starter's:
/// - the first request stores its own inputs;
/// - the starter's resume saves its own inputs, principal included: a narrower key, a
///   demotion or a revoked key takes effect from this segment on (the host's scope is built
///   from what is saved), never the wider principal of an earlier request;
/// - another member's resume saves nothing new: everything stored (principal, overrides,
///   prompt sections and values, model settings, agent version, `reply_to`, client tools, …)
///   is kept. Its message is the segment's message, and its client's tools are offered to
///   that segment only (see [`starter_context`]), never saved for later segments.
///
/// The second value is `true` when another member resumed the run.
pub fn inputs_for_request(stored: Option<RunInputs>, request: RunInputs) -> (RunInputs, bool) {
    match stored {
        Some(stored) if !is_starter(&stored.principal, &request.principal) => (stored, true),
        _ => (request, false),
    }
}

/// The client tools a segment resumed by another member offers: the run's own (stored) dynamic
/// tools as they are, plus the resumer's client's tools with no say over the run: no
/// `prompt` (no text into the run's prompt), never `is_final` (cannot end the run), and none
/// that shares a name with one of the run's own (it cannot replace it). Used for that one
/// segment, never saved.
pub fn segment_client_tools(
    run_tools: &[distri_types::ExternalTool],
    resumer_tools: Vec<distri_types::ExternalTool>,
) -> Vec<distri_types::ExternalTool> {
    let mut tools = run_tools.to_vec();
    for mut t in resumer_tools {
        if tools.iter().any(|own| own.name == t.name) {
            continue;
        }
        t.prompt = None;
        t.is_final = false;
        tools.push(t);
    }
    tools
}

/// The context a segment runs with when another member resumed the run: rebuilt from the
/// stored inputs and given to the host's [`ResumeHook::before_resume`] inside its
/// [`ResumeHook::scope`] and the starter's task-locals, as the worker's own resume is. The
/// resumer's request context (its credentials, env vars, overrides) never reaches it.
/// `client_tools` are the resumer's client's tools, offered to this segment only (see
/// [`segment_client_tools`]).
/// Returns the context and the inputs as the hook left them (not saved).
pub async fn starter_context(
    orchestrator: Arc<crate::AgentOrchestrator>,
    runtime: &DurableRuntime,
    task_id: &str,
    inputs: &RunInputs,
    client_tools: Vec<distri_types::ExternalTool>,
) -> Result<(ExecutorContext, RunInputs), AgentError> {
    let mut seg_inputs = inputs.clone();
    seg_inputs.external_tools = segment_client_tools(&inputs.external_tools, client_tools);
    // As the worker's resume: an end user's own run keeps only what its request may set (T6046).
    if seg_inputs.principal.identity.is_end_user() && seg_inputs.principal.parent_task_id.is_none()
    {
        seg_inputs.definition_overrides = seg_inputs.definition_overrides.take().map(|o| {
            o.for_end_user(|f| {
                f.name == crate::a2a::service::END_USER_HTTP_TOOL && f.factory_type == "http"
            })
        });
    }
    let mut ctx = context_from_inputs(orchestrator, task_id, &seg_inputs);
    let hook = runtime.resume_hook.clone();
    let task = task_id.to_string();
    let owner = crate::agent::orchestrator::RelayOwner::new(
        inputs.principal.user_id.clone(),
        inputs
            .principal
            .workspace_id
            .as_deref()
            .and_then(|w| uuid::Uuid::parse_str(w).ok()),
    );
    let (tx, rx) = tokio::sync::oneshot::channel();
    let rebuild = async move {
        let r = hook.before_resume(&task, &mut seg_inputs, &mut ctx).await;
        let _ = tx.send(r.map(|_| (ctx, seg_inputs)));
    };
    runtime
        .resume_hook
        .scope(inputs, Box::pin(owner.scope(rebuild)))
        .await;
    let (ctx, seg_inputs) = rx
        .await
        .map_err(|_| AgentError::Session("the resume hook did not finish".into()))??;
    if seg_inputs.caller_env_supplied && ctx.env_vars.read().await.is_empty() {
        return Err(AgentError::Validation(
            "this run was started with caller-supplied env vars, which are not stored; \
             another member cannot continue it"
                .into(),
        ));
    }
    Ok((ctx, seg_inputs))
}

/// The inputs a resume needs, from the request's context (S1, B7).
pub async fn run_inputs_from_context(
    ctx: &ExecutorContext,
    overrides: Option<&DefinitionOverrides>,
    caller_env_supplied: bool,
) -> RunInputs {
    let external_tools = match &ctx.dynamic_tools {
        Some(tools) => tools
            .read()
            .await
            .iter()
            .filter(|t| t.is_external())
            .map(|t| {
                let def = t.get_tool_definition();
                distri_types::ExternalTool {
                    name: def.name,
                    description: def.description,
                    parameters: def.parameters,
                    is_final: t.is_final(),
                    prompt: def.prompt,
                    waits_on_person: t.client_waits_on_person(),
                }
            })
            .collect(),
        None => Vec::new(),
    };
    let hook_state = ctx.hook_prompt_state.read().await.clone();
    RunInputs {
        agent_id: ctx.agent_id.clone(),
        thread_id: ctx.thread_id.clone(),
        principal: RunPrincipal {
            user_id: ctx.user_id.clone(),
            workspace_id: ctx.workspace_id.clone(),
            identifier_id: ctx.identifier_id.clone(),
            channel_id: ctx.channel_id.clone(),
            channel_kind: ctx.channel_kind.clone(),
            caller: ctx.caller.clone(),
            parent_task_id: ctx.parent_task_id.clone(),
            depth: ctx.depth,
            child: ctx.child.clone(),
            identity: ctx.identity.clone(),
            ..Default::default()
        },
        external_tools,
        dynamic_sections: hook_state.dynamic_sections,
        dynamic_values: hook_state.dynamic_values,
        definition_overrides: overrides.cloned(),
        tool_metadata: ctx.tool_metadata.clone(),
        browser_session_id: ctx.browser_session_id.clone(),
        runtime_mode: ctx.runtime_mode.clone(),
        model_settings: ctx.default_model_settings.clone(),
        agent_version: ctx.agent_version.clone(),
        agent_version_no: ctx.agent_version_no,
        reply_to: ctx
            .channel_id
            .clone()
            .map(|channel_id| distri_types::ReplyTo {
                channel_id,
                kind: ctx.channel_kind.clone().unwrap_or_default(),
            }),
        is_sandbox: ctx.is_sandbox,
        dry_run: ctx.dry_run,
        verbose: ctx.verbose,
        tags: ctx.tags.clone(),
        trace_context: ctx.trace_context.clone(),
        load_skills: ctx.load_skills.clone(),
        additional_attributes: ctx.additional_attributes.clone(),
        caller_env_supplied,
        root_task_id: None,
        parent_call_id: None,
        parent_run_id: None,
        start_message: None,
    }
}

/// A context for a resumed segment, rebuilt from the stored inputs.
pub fn context_from_inputs(
    orchestrator: Arc<crate::AgentOrchestrator>,
    task_id: &str,
    inputs: &RunInputs,
) -> ExecutorContext {
    let tools: Vec<Arc<dyn crate::tools::Tool>> = inputs
        .external_tools
        .iter()
        .cloned()
        .map(|t| Arc::new(t) as Arc<dyn crate::tools::Tool>)
        .collect();
    let hook_state = crate::agent::context::HookPromptState {
        dynamic_sections: inputs.dynamic_sections.clone(),
        dynamic_values: inputs.dynamic_values.clone(),
        ..Default::default()
    };
    let p = &inputs.principal;
    let ws_uuid = p
        .workspace_id
        .as_deref()
        .and_then(|w| uuid::Uuid::parse_str(w).ok());
    ExecutorContext {
        thread_id: inputs.thread_id.clone(),
        task_id: task_id.to_string(),
        agent_id: inputs.agent_id.clone(),
        session_id: inputs.thread_id.clone(),
        user_id: p.user_id.clone(),
        identifier_id: p.identifier_id.clone(),
        workspace_id: p.workspace_id.clone(),
        channel_id: p.channel_id.clone(),
        channel_kind: p.channel_kind.clone(),
        tenant_context: distri_types::TenantContext::new(p.user_id.clone(), ws_uuid),
        browser_session_id: inputs.browser_session_id.clone(),
        additional_attributes: inputs.additional_attributes.clone(),
        orchestrator: Some(orchestrator),
        verbose: inputs.verbose,
        tool_metadata: inputs.tool_metadata.clone(),
        parent_task_id: p.parent_task_id.clone(),
        parent_run_id: inputs.parent_run_id.clone(),
        child: p.child.clone(),
        depth: p.depth,
        dynamic_tools: Some(Arc::new(RwLock::new(tools))),
        hook_prompt_state: Arc::new(RwLock::new(hook_state)),
        default_model_settings: inputs.model_settings.clone(),
        dry_run: inputs.dry_run,
        runtime_mode: inputs.runtime_mode.clone(),
        is_sandbox: inputs.is_sandbox,
        tags: inputs.tags.clone(),
        agent_version: inputs.agent_version.clone(),
        agent_version_no: inputs.agent_version_no,
        caller: p.caller.clone(),
        identity: p.identity.clone(),
        trace_context: inputs.trace_context.clone(),
        ..Default::default()
    }
}
