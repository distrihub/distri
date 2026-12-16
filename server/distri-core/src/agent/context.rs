use crate::agent::pricing;
use crate::hooks_runtime::HookRegistry;
use distri_stores::SessionStoreExt;
use distri_types::{
    AgentContextSize, AgentPlan, ContextBudget, ContextSize, ContextUsage, ExecutionHistoryEntry,
    ExecutionResult, ModelSettings, Part, PlanStep, RunUsage, ScratchpadEntry, ScratchpadEntryType,
};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex as StdMutex},
};
use tokio::sync::{mpsc, RwLock};

use crate::agent::prompt_registry::PromptSection;
use crate::{
    servers::registry::McpServerRegistry, tools::Tool, types::Message, AgentError,
    AgentOrchestrator,
};

use super::types::{AgentEvent, AgentEventType};

/// Options for forking ExecutorContext
#[derive(Debug, Clone)]
pub struct ForkOptions {
    pub fork_type: ForkType,
    pub copy_history_limit: Option<usize>,
}

/// Type of fork operation
#[derive(Debug, Clone)]
pub enum ForkType {
    /// Same thread and task, new run ID
    NewRun,
    /// Same thread, new task and run IDs
    NewTask,
    /// New thread, task, and run IDs (complete separation)
    NewThread,
}

pub use distri_types::{AdditionalAttributes, ExecutorContextMetadata};

#[derive(Debug, Clone, Default)]
pub struct PromptTemplateOverride {
    pub system: Option<String>,
    pub user: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct HookPromptState {
    pub dynamic_sections: Vec<PromptSection>,
    pub dynamic_values: HashMap<String, serde_json::Value>,
    pub template_override: PromptTemplateOverride,
    /// The running agent's memory session (`[memory]`); see `agent::agent_memory`.
    pub memory: Option<Arc<crate::agent::agent_memory::MemorySession>>,
}

impl HookPromptState {
    pub fn merge_from(&mut self, other: HookPromptState) {
        if !other.dynamic_sections.is_empty() {
            self.dynamic_sections = other.dynamic_sections;
        }
        if !other.dynamic_values.is_empty() {
            for (k, v) in other.dynamic_values {
                self.dynamic_values.insert(k, v);
            }
        }

        if other.template_override.system.is_some() {
            self.template_override.system = other.template_override.system;
        }
        if other.template_override.user.is_some() {
            self.template_override.user = other.template_override.user;
        }
        if other.memory.is_some() {
            self.memory = other.memory;
        }
    }
}

/// How far above a task its outputs are also kept: a sub-agent's or an agent
/// step's outputs reach the task that started the run.
pub const MAX_OUTPUT_ANCESTORS: usize = 8;

/// Execution context for agent operations
#[derive(Clone)]
pub struct ExecutorContext {
    pub thread_id: String,
    pub task_id: String, // The user task - multiple runs can belong to same task
    pub run_id: String,  // Individual execution strand - each run has separate history
    pub agent_id: String,
    pub session_id: String,
    pub user_id: String,
    /// Identifier ID for tenant/project-level usage tracking (maps to tenant_id in auth)
    pub identifier_id: Option<String>,
    /// Workspace ID for multi-tenant workspace-scoped tracking
    pub workspace_id: Option<String>,
    /// Channel ID for channel-scoped usage tracking
    pub channel_id: Option<String>,
    /// Channel kind ("telegram", "whatsapp", "discord", "slack", "web", …)
    /// for surface-aware prompt rendering. Read by the planning template's
    /// `channel_formatting` partial so the agent emits Telegram-HTML on
    /// Telegram, WhatsApp-markdown on WhatsApp, etc. None for non-channel
    /// callers (web, CLI, A2A direct).
    pub channel_kind: Option<String>,
    /// Tenant context for multi-tenant operations
    /// Stores can use this to filter data by tenant
    pub tenant_context: distri_types::TenantContext,
    /// Browser session ID passed in request metadata, if any
    pub browser_session_id: Option<String>,
    pub additional_attributes: Option<AdditionalAttributes>,
    // External tools per agent
    pub tools: Arc<RwLock<Vec<Arc<dyn Tool>>>>,
    pub orchestrator: Option<Arc<crate::agent::AgentOrchestrator>>,
    /// Optional context-specific stores (e.g., ephemeral stores for this execution)
    /// If provided, these override the orchestrator's default stores
    pub stores: Option<distri_stores::InitializedStores>,
    pub verbose: bool,
    pub tool_metadata: Option<HashMap<String, serde_json::Value>>,
    pub event_tx: Option<Arc<mpsc::Sender<AgentEvent>>>,
    pub usage: Arc<RwLock<ContextUsage>>,
    pub current_plan: Arc<RwLock<Option<AgentPlan>>>,
    pub task_status: Arc<RwLock<Option<crate::types::TaskStatus>>>,
    /// The task id once [`Self::is_canceled`] has seen it canceled: a stop
    /// is final, so later checks read no row (keyed by task id, since
    /// child contexts share it).
    pub canceled_seen: Arc<std::sync::OnceLock<String>>,
    pub final_result: Arc<RwLock<Option<Value>>>,
    pub current_step_id: Arc<RwLock<Option<String>>>,
    pub current_message_id: Arc<RwLock<Option<String>>>,
    /// Environment variables passed from the client, forwarded to skill scripts and plugin contexts.
    /// Wrapped in Arc<RwLock> so tools (e.g., inject_connection_env) can mutate env vars
    /// and child contexts inherit the same mutable map.
    pub env_vars: Arc<RwLock<HashMap<String, String>>>,
    /// Channel for emitting events to parent agent (for subagent communication)
    pub parent_tx: Option<Arc<mpsc::Sender<AgentEvent>>>,
    /// Parent task_id for subagents to share session data with parent
    pub parent_task_id: Option<String>,
    /// For a child run: the call that started it, its title and type. Stamped
    /// on every event this context emits.
    pub child: Option<distri_types::ChildRun>,
    /// How many `invoke` hops separate this run from the root run (root = 0).
    pub depth: u32,
    /// Outer run_id when this context was spawned by a RemoteAgent.
    /// Set by AgentOrchestrator after looking up the parent run mapping in the broadcaster.
    /// Used by OtelHooks to nest the inner invoke_agent span under the outer one.
    pub parent_run_id: Option<String>,

    pub dynamic_tools: Option<Arc<RwLock<Vec<Arc<dyn Tool>>>>>,
    /// Names of tools that are deferred (name+description only in prompt).
    pub deferred_tool_names: Arc<RwLock<HashSet<String>>>,
    /// Deferred tools that the model has explicitly loaded via `tool_search`
    /// with `names: [...]`. Once loaded, a tool's full schema is shipped to
    /// the LLM in every subsequent API call this run, so the model can
    /// invoke it. Starts empty — the model only sees core tools until it
    /// searches.
    pub loaded_deferred_tools: Arc<RwLock<HashSet<String>>>,
    pub hook_prompt_state: Arc<RwLock<HookPromptState>>,
    pub hook_registry: Arc<RwLock<Option<HookRegistry>>>,
    /// Default model settings inherited from the orchestrator/workspace context.
    /// None when no default model is configured yet.
    pub default_model_settings: Option<ModelSettings>,
    /// When true, unsafe tools are simulated via LLM instead of executed.
    /// Safe tools (tool_search, load_skill, final, write_todos) still execute normally.
    pub dry_run: bool,
    /// Runtime mode determines built-in agent tool selection.
    /// Set from metadata at context creation, inherited by child contexts.
    pub runtime_mode: distri_types::RuntimeMode,
    /// LRU cache for file read deduplication (returns FILE_UNCHANGED_STUB for unchanged files)
    pub file_read_cache: Arc<RwLock<distri_types::FileReadCache>>,
    /// Tracks which tool results have been replaced with persisted previews (for prompt cache stability)
    pub content_replacement_state: Arc<RwLock<distri_types::ContentReplacementState>>,
    /// Agent span created by OtelHooks::before_execute; consumed once by StandardAgent::invoke_stream.
    ///
    /// Single-owner contract: only StandardAgent::invoke_stream calls take_otel_agent_span().
    /// Clones share the same Arc, so whichever context calls take() first wins. Do not call
    /// take_otel_agent_span() on inner contexts created by create_inner_context() — those share
    /// this Arc and would silently steal the span from the outer context.
    pub otel_agent_span: Arc<StdMutex<Option<tracing::Span>>>,
    /// Tracks skills loaded inline for re-injection after context compaction
    pub skill_tracker: Arc<RwLock<crate::agent::skill_tracker::ActiveSkillTracker>>,
    /// Cancellation signal for cooperative abort signaling from coordinator.
    /// The agent loop checks this between iterations and exits gracefully.
    pub cancellation_signal: Option<Arc<dyn crate::broadcast::CancellationSignal>>,
    /// Mailbox for receiving inter-agent messages (from SendMessage tool).
    /// The agent loop drains this between iterations.
    pub mailbox: Option<Arc<tokio::sync::Mutex<Box<dyn crate::worker::MailboxReceiver>>>>,
    /// True when this context is executing inside a sandbox container
    /// (the process was started by SandboxLauncher via `distri run ...`, gated
    /// on the `DISTRI_IN_SANDBOX` env var). Tools and prompts can use this to
    /// detect "I'm inside the sandbox, not the host orchestrator".
    pub is_sandbox: bool,
    /// Connection IDs that were actually resolved during this run (via
    /// `inject_connection_env`, the `x-connection-id` HTTP path, or the cloud
    /// proxy). The orchestrator uses this post-run to warn when an agent
    /// declared `connections: [...]` but never used them.
    pub connections_used: Arc<RwLock<HashSet<String>>>,
    /// Arbitrary caller-supplied tags. Recorded on the agent span and merged
    /// into the thread's attributes. Empty by default.
    pub tags: HashMap<String, String>,
    /// A2A extensions the request activated (`A2A-Extensions` header or
    /// `Message.extensions`; all of distri's for a 0.x caller). Inherited by
    /// sub-agents.
    pub a2a_extensions: distri_types::a2a_extensions::ActiveExtensions,
    /// Resolved agent version (provenance). Recorded on the agent span.
    pub agent_version: Option<String>,
    /// The saved version this run is pinned to (`name@N`); `None` runs the
    /// latest. Not inherited by sub-agents (they name their own reference).
    pub agent_version_no: Option<u32>,
    /// Who sent the request that started this run. Inherited by sub-agents
    /// and copied onto every [`distri_types::LlmCallUsage`] for attribution.
    pub caller: Option<distri_types::RequestCaller>,
    /// How the host started this run (`webhook`, `schedule`, `event`, …), set only by the
    /// host's entry paths (its webhook dispatcher, scheduler, event bus), never from a request
    /// or a message. A workflow's waiting steps default their audience from it (`members` for
    /// a webhook, schedule or event start; `owner` when unset). Inherited by sub-agents.
    pub trigger_kind: Option<String>,
    /// The end user this run acts for, from the verified token at the host's
    /// edge (never a request parameter). Inherited by every sub-agent and
    /// child task, kept across durable segments; empty for an owner's run.
    pub identity: distri_types::RunIdentity,
    /// Inbound distributed-trace context. When present (top-level runs only),
    /// the agent's root span and all descendants inherit this trace_id.
    pub trace_context: Option<distri_types::TraceContext>,
    /// Explicit display name for the agent (root) span. When Some and non-empty,
    /// it overrides the default `execute {agent}` span name. Child contexts may
    /// inherit the parent's value or default to None.
    pub span_name: Option<String>,

    /// Lightweight LLM executor used by Tier 2 (semantic) compaction.
    /// Populated by the agent loop before the first planning call; left
    /// `None` on contexts built outside the loop (e.g. the manual
    /// `compact_task` HTTP endpoint), in which case `run_compaction` falls
    /// back to mechanical trim for Summarize-tier hits.
    pub summary_executor: Arc<RwLock<Option<Arc<dyn crate::llm::LLMExecutorTrait>>>>,

    /// The scratchpad's token limit for this run's model, set by the agent
    /// loop from the agent's effective context window
    /// ([`crate::agent::context_size_manager::scratchpad_token_limit_for_agent`]).
    /// `None` on contexts built outside the loop; they size it from
    /// `default_model_settings` instead.
    pub scratchpad_token_limit: Arc<RwLock<Option<usize>>>,

    /// The token budget of one stored tool result for this run's model, set
    /// by the agent loop
    /// ([`crate::agent::context_size_manager::tool_result_token_budget_for_agent`]).
    /// `None` outside the loop; sized from `default_model_settings` instead.
    pub tool_result_token_budget: Arc<RwLock<Option<usize>>>,

    /// The run's last tool call and how many times in a row it was made
    /// (across steps), for the repeated-call guard
    /// ([`crate::agent::tool_repeat_guard`]). A new task starts its own.
    pub tool_repeat_guard: Arc<StdMutex<crate::agent::tool_repeat_guard::ToolRepeatGuard>>,

    /// Skill ids to eagerly load at task start (from
    /// `ExecutorContextMetadata.load_skills`). Inline skills are injected
    /// up-front by `preload_skills` so the run skips the `load_skill`
    /// round-trip. Empty by default.
    pub load_skills: Vec<String>,

    /// The durable segment this context runs (root runs in durable mode).
    /// Never inherited by child contexts.
    pub durable: Option<Arc<crate::durable::DurableRun>>,
}

impl std::fmt::Debug for ExecutorContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExecutorContext")
            .field("thread_id", &self.thread_id)
            .field("task_id", &self.task_id)
            .field("run_id", &self.run_id)
            .field("agent_id", &self.agent_id)
            .field("session_id", &self.session_id)
            .field("user_id", &self.user_id)
            .field("verbose", &self.verbose)
            .finish()
    }
}

impl Default for ExecutorContext {
    fn default() -> Self {
        let user_id = uuid::Uuid::new_v4().to_string();
        let workspace_id = None;
        let tenant_context = distri_types::TenantContext::new(user_id.clone(), workspace_id);

        Self {
            thread_id: uuid::Uuid::new_v4().to_string(),
            task_id: uuid::Uuid::new_v4().to_string(),
            run_id: uuid::Uuid::new_v4().to_string(),
            agent_id: "default".to_string(),
            user_id,
            session_id: uuid::Uuid::new_v4().to_string(),
            identifier_id: None,
            workspace_id: None,
            channel_id: None,
            channel_kind: None,
            tenant_context,
            browser_session_id: None,
            tools: Arc::default(),
            orchestrator: None,
            stores: None,
            verbose: false,
            tool_metadata: None,
            event_tx: None,
            usage: Arc::default(),
            current_plan: Arc::new(RwLock::new(None)),
            task_status: Arc::new(RwLock::new(None)),
            canceled_seen: Arc::default(),
            final_result: Arc::new(RwLock::new(None)),
            current_step_id: Arc::new(RwLock::new(None)),
            current_message_id: Arc::new(RwLock::new(None)),
            additional_attributes: None,
            env_vars: Arc::new(RwLock::new(HashMap::new())),
            parent_tx: None,
            parent_task_id: None,
            child: None,
            depth: 0,
            parent_run_id: None,
            dynamic_tools: None,
            deferred_tool_names: Arc::new(RwLock::new(HashSet::new())),
            loaded_deferred_tools: Arc::new(RwLock::new(HashSet::new())),
            hook_prompt_state: Arc::new(RwLock::new(HookPromptState::default())),
            hook_registry: Arc::new(RwLock::new(None)),
            default_model_settings: None,
            dry_run: false,
            runtime_mode: distri_types::RuntimeMode::default(),
            file_read_cache: Arc::new(RwLock::new(distri_types::FileReadCache::new(200))),
            content_replacement_state: Arc::new(RwLock::new(
                distri_types::ContentReplacementState::default(),
            )),
            otel_agent_span: Arc::new(StdMutex::new(None)),
            skill_tracker: Arc::new(RwLock::new(
                crate::agent::skill_tracker::ActiveSkillTracker::default(),
            )),
            cancellation_signal: None,
            mailbox: None,
            is_sandbox: false,
            connections_used: Arc::new(RwLock::new(HashSet::new())),
            tags: HashMap::new(),
            a2a_extensions: Default::default(),
            agent_version: None,
            agent_version_no: None,
            caller: None,
            trigger_kind: None,
            identity: Default::default(),
            trace_context: None,
            span_name: None,
            summary_executor: Arc::new(RwLock::new(None)),
            scratchpad_token_limit: Arc::new(RwLock::new(None)),
            tool_result_token_budget: Arc::new(RwLock::new(None)),
            tool_repeat_guard: Default::default(),
            load_skills: Vec::new(),
            durable: None,
        }
    }
}

impl ExecutorContext {
    pub async fn get_tools(&self) -> Vec<Arc<dyn Tool>> {
        let tools: tokio::sync::RwLockReadGuard<'_, Vec<Arc<dyn Tool>>> = self.tools.read().await;
        // The server's questions (`ask_user`, `approval`) win over a client
        // tool of the same name: the answer is checked and the run parks.
        let server_asks: HashSet<String> = tools
            .iter()
            .filter(|t| t.waits_on_person().is_some())
            .map(|t| t.get_name())
            .collect();
        tools
            .iter()
            .filter(|t| t.waits_on_person().is_some() || !server_asks.contains(&t.get_name()))
            .cloned()
            .collect()
    }

    /// Number of client-shipped external tools currently bound to this context.
    /// Used by the orchestrator to validate that an agent declaring
    /// `external = ["*"]` actually received tools from the caller.
    pub async fn external_tools_count(&self) -> usize {
        let Some(tools) = self.dynamic_tools.as_ref() else {
            return 0;
        };
        let guard = tools.read().await;
        guard.iter().filter(|t| t.is_external()).count()
    }

    pub fn clone_with_tx(&self, event_tx: mpsc::Sender<AgentEvent>) -> Self {
        Self {
            event_tx: Some(Arc::new(event_tx)),
            ..self.clone()
        }
    }

    pub fn set_otel_agent_span(&self, span: tracing::Span) {
        if let Ok(mut guard) = self.otel_agent_span.lock() {
            *guard = Some(span);
        }
    }

    pub fn take_otel_agent_span(&self) -> Option<tracing::Span> {
        self.otel_agent_span.lock().ok()?.take()
    }

    pub async fn clone_with_tools(&self, tools: Vec<Arc<dyn Tool>>) -> Self {
        Self {
            tools: Arc::new(RwLock::new(tools)),
            hook_registry: Arc::new(RwLock::new(self.hook_registry.read().await.clone())),
            ..self.clone()
        }
    }

    pub async fn close_event_tx(&mut self) {
        drop(self.event_tx.take());
    }

    pub async fn extend_tools(&self, tools: Vec<Arc<dyn Tool>>) {
        let mut guard = self.tools.write().await;
        guard.extend(tools);
    }

    /// Record that a connection was resolved during this run. Called by the
    /// connection resolver any time it resolves a connection_id, so the
    /// orchestrator can post-run warn when a declared connection was unused.
    pub async fn mark_connection_used(&self, connection_id: &str) {
        let mut guard = self.connections_used.write().await;
        guard.insert(connection_id.to_string());
    }

    pub async fn connections_used_snapshot(&self) -> HashSet<String> {
        self.connections_used.read().await.clone()
    }

    /// Set the names of deferred tools (for tool_search awareness).
    pub async fn set_deferred_tool_names(&self, names: HashSet<String>) {
        if !names.is_empty() {
            let mut sorted: Vec<&String> = names.iter().collect();
            sorted.sort();
            self.emit_verbose(format!(
                "[tools] Deferred ({} tools): {}",
                names.len(),
                sorted
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
            .await;
        }
        let mut guard = self.deferred_tool_names.write().await;
        *guard = names;
    }

    /// Check if a tool is deferred (name+description only, no schema in prompt).
    pub async fn is_tool_deferred(&self, name: &str) -> bool {
        self.deferred_tool_names.read().await.contains(name)
    }

    /// Get a copy of all deferred tool names.
    pub async fn get_deferred_tool_names(&self) -> HashSet<String> {
        self.deferred_tool_names.read().await.clone()
    }

    /// Mark deferred tools as loaded so subsequent LLM calls include their
    /// full schemas in the API `tools[]` array. Called from
    /// `ToolSearchTool::execute_with_executor_context` when the model uses
    /// `names: [...]` to fetch specific schemas.
    pub async fn mark_deferred_tools_loaded(&self, names: impl IntoIterator<Item = String>) {
        let mut guard = self.loaded_deferred_tools.write().await;
        for n in names {
            guard.insert(n);
        }
    }

    /// Snapshot of deferred tools the model has loaded via `tool_search` so
    /// far. Read by the LLM-call sites to decide which deferred tools to
    /// include in the API `tools[]` array.
    pub async fn get_loaded_deferred_tools(&self) -> HashSet<String> {
        self.loaded_deferred_tools.read().await.clone()
    }

    /// Tool list to ship to the LLM API as `tools[]`. A deferred tool is
    /// included only after the model has loaded it via `tool_search` — that
    /// way the model sees only core + loaded schemas (a real
    /// progressive-disclosure flow), keeping prompt size down and isolating
    /// remote MCP tools whose schemas haven't been needed (and which might
    /// fail provider-side validation if they're malformed).
    ///
    /// Use this at LLM-call sites (`planning/types.rs::llm`/`llm_stream`).
    /// Other call sites that need the *complete* tool universe — dispatch,
    /// parser construction, system-prompt rendering — should keep calling
    /// `get_tools()`.
    pub async fn get_tools_for_llm(&self) -> Vec<Arc<dyn Tool>> {
        let tools = self.get_tools().await;
        let deferred = self.deferred_tool_names.read().await;
        if deferred.is_empty() {
            return tools;
        }
        let loaded = self.loaded_deferred_tools.read().await;
        tools
            .into_iter()
            .filter(|t| {
                let name = t.get_name();
                !deferred.contains(&name) || loaded.contains(&name)
            })
            .collect()
    }

    pub async fn merge_hook_prompt_state(&self, state: HookPromptState) {
        let mut guard = self.hook_prompt_state.write().await;
        guard.merge_from(state);
    }

    pub async fn hook_prompt_state(&self) -> HookPromptState {
        self.hook_prompt_state.read().await.clone()
    }

    pub fn get_orchestrator(&self) -> Result<&Arc<AgentOrchestrator>, AgentError> {
        let orchestrator = self.orchestrator.as_ref().ok_or(AgentError::Execution(
            "Orchestrator not intialized".to_string(),
        ))?;
        Ok(orchestrator)
    }

    pub fn get_registry(&self) -> Result<Arc<RwLock<McpServerRegistry>>, AgentError> {
        let orchestrator = self.get_orchestrator()?;
        let registry = orchestrator.mcp_registry.clone();
        Ok(registry)
    }

    pub async fn emit(&self, event: AgentEventType) {
        // Clone the sender to avoid holding the lock during async sen
        let tx = {
            let guard = self.event_tx.as_ref().cloned();
            guard.as_ref().cloned()
        };

        let event = AgentEvent {
            timestamp: chrono::Utc::now(),
            thread_id: self.thread_id.clone(),
            run_id: self.run_id.clone(),
            agent_id: self.agent_id.clone(),
            task_id: self.task_id.clone(),
            parent_task_id: self.parent_task_id.clone(),
            child: self.child.clone(),
            event,
            user_id: Some(self.user_id.clone()),
            identifier_id: self.identifier_id.clone(),
            workspace_id: self.workspace_id.clone(),
            channel_id: self.channel_id.clone(),
        };

        // A call record is for the host's ledger (hooks), not the client
        // stream or the task's event log.
        let ledger_only = matches!(event.event, AgentEventType::LlmCall { .. });
        if let (Some(tx), false) = (tx, ledger_only) {
            let _ = tx.send(event.clone()).await;
        }

        // Call on_event on system hooks first, then named hooks
        if let Some(orchestrator) = &self.orchestrator {
            for hook in &orchestrator.system_hooks {
                if let Err(e) = hook.on_event(&event).await {
                    tracing::warn!("System hook on_event failed: {}", e);
                }
            }
            let hooks = orchestrator.hooks.read().await;
            for hook in hooks.values() {
                if let Err(e) = hook.on_event(&event).await {
                    tracing::warn!("Hook on_event failed: {}", e);
                }
            }
        }

        // Skip saving artifacts to the task store through events
        // as they are saved separately
        // And text deltas
        if ledger_only || matches!(event.event, AgentEventType::TextMessageContent { .. }) {
            return;
        }

        if let Some(orchestrator) = &self.orchestrator {
            // Store will use task-local tenant context set at service boundary
            if let Err(e) = orchestrator
                .stores
                .task_store
                .add_event_to_task(&self.task_id, event.clone())
                .await
            {
                tracing::error!("Failed to save event: {}", e);
            }
        }
        self.record_outputs(&event.event).await;
    }

    /// Keep on this task what a tool result says it made (its top-level
    /// `outputs`): the task row's `outputs`. Its ancestor tasks keep them too
    /// (see [`Self::record_output_list`]), so the top task lists all the run made.
    pub async fn record_outputs(&self, event: &AgentEventType) {
        let AgentEventType::ToolResults { results, .. } = event else {
            return;
        };
        let outputs: Vec<distri_types::TaskOutput> = results
            .iter()
            .flat_map(|r| distri_types::TaskOutput::in_parts(&r.parts))
            .collect();
        self.record_output_list(outputs).await;
    }

    /// [`Self::record_outputs`] for outputs already read from a result. They go on
    /// this task and on each of its ancestors (a sub-agent's or an agent step's
    /// outputs show on the task that started the run), up to
    /// [`MAX_OUTPUT_ANCESTORS`] levels.
    pub async fn record_output_list(&self, outputs: Vec<distri_types::TaskOutput>) {
        if outputs.is_empty() {
            return;
        }
        let Some(orchestrator) = &self.orchestrator else {
            return;
        };
        let store = &orchestrator.stores.task_store;
        let mut task_id = self.task_id.clone();
        let mut parent = self.parent_task_id.clone();
        let mut seen = HashSet::new();
        for level in 0..=MAX_OUTPUT_ANCESTORS {
            if !seen.insert(task_id.clone()) {
                break;
            }
            if let Err(e) = store.append_task_outputs(&task_id, &outputs).await {
                tracing::warn!(task_id = %task_id, "Failed to keep task outputs: {}", e);
            }
            // The context knows its own parent; above that, the task rows say.
            let next = if level == 0 {
                parent.take()
            } else {
                match store.get_task(&task_id).await {
                    Ok(Some(t)) => t.parent_task_id,
                    _ => None,
                }
            };
            match next {
                Some(p) if !p.is_empty() => task_id = p,
                _ => break,
            }
        }
    }

    /// Emit a verbose diagnostic message to the client (no-op when not verbose).
    /// This is a client-side diagnostic only — server observability comes from
    /// the gen_ai OTel spans (see otel.rs) which flow to pg-traces.
    pub async fn emit_verbose(&self, message: String) {
        if !self.verbose {
            return;
        }
        tracing::debug!("{}", message);
        self.emit(AgentEventType::DiagnosticLog { message }).await;
    }

    /// Relay a fully-formed AgentEvent (typically from a child run) onto
    /// THIS context's stream WITHOUT rewriting the envelope. Use this in
    /// the dispatch relay loop so the browser sees a sub-agent's tool_calls
    /// stamped with the CHILD's `task_id` (and `parent_task_id` pointing at
    /// us), instead of having the child's IDs overwritten by `emit()`.
    ///
    /// Persistence: saved under THIS task_id (the parent's) so the parent's
    /// task event-feed is the unified history a subscriber on the parent's
    /// task can replay. The saved event's envelope still carries the
    /// child's IDs — consumers route on `event.task_id`, not the
    /// subscription key.
    pub async fn relay_event(&self, event: AgentEvent) {
        let tx = {
            let guard = self.event_tx.as_ref().cloned();
            guard.as_ref().cloned()
        };
        if let Some(tx) = tx {
            let _ = tx.send(event.clone()).await;
        }

        if let Some(orchestrator) = &self.orchestrator {
            for hook in &orchestrator.system_hooks {
                if let Err(e) = hook.on_event(&event).await {
                    tracing::warn!("System hook on_event failed (relay): {}", e);
                }
            }
            let hooks = orchestrator.hooks.read().await;
            for hook in hooks.values() {
                if let Err(e) = hook.on_event(&event).await {
                    tracing::warn!("Hook on_event failed (relay): {}", e);
                }
            }
        }

        // Skip persisting text deltas (matches `emit()`).
        if matches!(event.event, AgentEventType::TextMessageContent { .. }) {
            return;
        }

        if let Some(orchestrator) = &self.orchestrator {
            if let Err(e) = orchestrator
                .stores
                .task_store
                .add_event_to_task(&self.task_id, event.clone())
                .await
            {
                tracing::error!("Failed to save relayed event: {}", e);
            }
        }
        self.record_outputs(&event.event).await;
    }

    /// Emit event to parent agent only (for subagent communication)
    pub async fn emit_parent(&self, event: AgentEventType) {
        let parent_tx = {
            let guard = self.parent_tx.as_ref().cloned();
            guard.as_ref().cloned()
        };

        if let Some(tx) = parent_tx {
            let event = AgentEvent {
                timestamp: chrono::Utc::now(),
                thread_id: self.thread_id.clone(),
                run_id: self.run_id.clone(),
                agent_id: self.agent_id.clone(),
                task_id: self.task_id.clone(),
                parent_task_id: self.parent_task_id.clone(),
                child: self.child.clone(),
                event,
                user_id: Some(self.user_id.clone()),
                identifier_id: self.identifier_id.clone(),
                workspace_id: self.workspace_id.clone(),
                channel_id: self.channel_id.clone(),
            };

            let _ = tx.send(event).await;
        }
    }
    pub async fn increment_usage(&self, input_tokens: u32, output_tokens: u32) {
        self.increment_usage_with_cache(input_tokens, output_tokens, 0)
            .await;
    }

    pub async fn increment_usage_with_cache(
        &self,
        input_tokens: u32,
        output_tokens: u32,
        cached_tokens: u32,
    ) {
        let mut usage = self.usage.write().await;
        usage.tokens += input_tokens + output_tokens;
        usage.input_tokens += input_tokens;
        usage.output_tokens += output_tokens;
        usage.cached_tokens += cached_tokens;
    }

    /// Update the context budget breakdown (populated after each prompt build).
    pub async fn update_context_budget(&self, budget: ContextBudget) {
        let mut u = self.usage.write().await;
        u.context_budget = budget;
    }

    /// Set the model name on the usage context for cost tracking
    pub async fn set_usage_model(&self, model: String) {
        let mut usage = self.usage.write().await;
        usage.model = Some(model);
    }

    /// Increment the current iteration count
    pub async fn increment_iteration(&self) {
        let mut usage = self.usage.write().await;
        usage.current_iteration += 1;
    }

    /// Get current usage information
    pub async fn get_usage(&self) -> ContextUsage {
        self.usage.read().await.clone()
    }

    /// Snapshot the current cumulative token counts as the start of a new step.
    /// Must be called at the top of each step iteration before any LLM calls.
    pub async fn snapshot_step_start(&self) {
        let mut u = self.usage.write().await;
        u.step_input_start = u.input_tokens;
        u.step_output_start = u.output_tokens;
        u.step_cached_start = u.cached_tokens;
    }

    /// Returns a `RunUsage` with per-step deltas (tokens used only in this step) and
    /// an estimated cost derived from those deltas.
    pub async fn get_step_usage(&self) -> RunUsage {
        let u = self.usage.read().await;
        let delta_input = u.input_tokens.saturating_sub(u.step_input_start);
        let delta_output = u.output_tokens.saturating_sub(u.step_output_start);
        let delta_cached = u.cached_tokens.saturating_sub(u.step_cached_start);
        let cost = u
            .model
            .as_deref()
            .and_then(|m| pricing::estimate_cost(m, delta_input, delta_output, delta_cached));
        RunUsage {
            total_tokens: delta_input + delta_output,
            input_tokens: delta_input,
            output_tokens: delta_output,
            cached_tokens: delta_cached,
            estimated_tokens: 0,
            model: u.model.clone(),
            cost_usd: cost,
        }
    }

    /// Returns a `RunUsage` with cumulative totals across the entire run plus total cost.
    pub async fn get_total_usage(&self) -> RunUsage {
        let u = self.usage.read().await;
        let cost = u.model.as_deref().and_then(|m| {
            pricing::estimate_cost(m, u.input_tokens, u.output_tokens, u.cached_tokens)
        });
        RunUsage {
            total_tokens: u.tokens,
            input_tokens: u.input_tokens,
            output_tokens: u.output_tokens,
            cached_tokens: u.cached_tokens,
            estimated_tokens: u.context_size.total_estimated_tokens as u32,
            model: u.model.clone(),
            cost_usd: cost,
        }
    }

    /// Calculate and update context size statistics
    pub async fn calculate_context_size(&self) -> Result<ContextSize, AgentError> {
        use crate::agent::token_estimator::TokenEstimator;
        let mut context_size = ContextSize::default();

        // Calculate message history size and token estimates
        if let Ok(messages) = self.get_message_history().await {
            context_size.message_count = messages.len();
            let message_text: String = messages
                .iter()
                .filter_map(|m| m.as_text())
                .collect::<Vec<_>>()
                .join("\n");

            context_size.message_chars = message_text.len();
            context_size.message_estimated_tokens =
                TokenEstimator::estimate_tokens_max(&message_text);
        }

        // Calculate execution history size and token estimates
        let execution_history = self.get_execution_history().await;
        context_size.execution_history_count = execution_history.len();
        let execution_text: String = execution_history
            .iter()
            .map(|e| e.as_observation())
            .collect::<Vec<_>>()
            .join("\n");

        context_size.execution_history_chars = execution_text.len();
        context_size.execution_history_estimated_tokens =
            TokenEstimator::estimate_tokens_max(&execution_text);

        // Calculate scratchpad size and token estimates
        let scratchpad = self.format_agent_scratchpad(None).await?;
        context_size.scratchpad_chars = scratchpad.len();
        context_size.scratchpad_estimated_tokens = TokenEstimator::estimate_tokens_max(&scratchpad);

        // Calculate per-agent breakdown
        context_size.agent_breakdown = self.calculate_agent_breakdown().await?;

        // Total context size
        context_size.total_chars = context_size.message_chars
            + context_size.execution_history_chars
            + context_size.scratchpad_chars;

        context_size.total_estimated_tokens = context_size.message_estimated_tokens
            + context_size.execution_history_estimated_tokens
            + context_size.scratchpad_estimated_tokens;

        // Store context size in session for persistence
        let session_store = self
            .stores
            .as_ref()
            .and_then(|s| Some(&s.session_store))
            .or_else(|| self.orchestrator.as_ref().map(|o| &o.stores.session_store))
            .ok_or(AgentError::Session("Session store not found".to_string()))?;
        session_store
            .set(
                &self.thread_id,
                &format!("context_size_{}", self.agent_id),
                &context_size,
            )
            .await
            .map_err(|e| {
                AgentError::Session(format!("Failed to set context size in session: {}", e))
            })?;

        // Update the usage stats
        {
            let mut usage = self.usage.write().await;
            usage.context_size = context_size.clone();
        }

        Ok(context_size)
    }

    /// Calculate context size breakdown by agent (based on task_id)
    pub async fn calculate_agent_breakdown(
        &self,
    ) -> Result<HashMap<String, AgentContextSize>, AgentError> {
        let mut agent_breakdown = HashMap::new();

        if let Some(orchestrator) = &self.orchestrator {
            // Get all scratchpad entries to analyze by task_id
            // Clone the Arc to keep stores alive during the async operation
            let scratchpad_store = orchestrator.stores.scratchpad_store.clone();
            if let Ok(entries) = scratchpad_store
                .get_entries(&self.thread_id, &self.task_id, None)
                .await
            {
                let mut task_id_to_agent: HashMap<String, String> = HashMap::new();

                // Group entries by task_id and calculate per-agent stats
                for entry in entries {
                    if let crate::agent::context::ScratchpadEntryType::Execution(exec_entry) =
                        &entry.entry_type
                    {
                        let task_id = &exec_entry.task_id;

                        // Try to determine agent_id from context - for now use task_id prefix or fallback
                        let agent_id =
                            task_id_to_agent.get(task_id).cloned().unwrap_or_else(|| {
                                // Try to infer agent from context or use current agent
                                if task_id == &self.task_id {
                                    self.agent_id.clone()
                                } else {
                                    format!("agent-{}", &task_id[..std::cmp::min(8, task_id.len())])
                                }
                            });

                        task_id_to_agent.insert(task_id.clone(), agent_id.clone());

                        let agent_stats =
                            agent_breakdown.entry(agent_id.clone()).or_insert_with(|| {
                                AgentContextSize {
                                    agent_id: agent_id.clone(),
                                    task_count: 0,
                                    execution_history_count: 0,
                                    execution_history_chars: 0,
                                    execution_history_estimated_tokens: 0,
                                    scratchpad_chars: 0,
                                    scratchpad_estimated_tokens: 0,
                                }
                            });

                        let observation = exec_entry.execution_result.as_observation();
                        agent_stats.execution_history_count += 1;
                        agent_stats.execution_history_chars += observation.len();
                        agent_stats.execution_history_estimated_tokens +=
                            crate::agent::token_estimator::TokenEstimator::estimate_tokens_max(
                                &observation,
                            );
                    }
                }

                // Count unique tasks per agent
                for (_, agent_id) in task_id_to_agent {
                    if let Some(stats) = agent_breakdown.get_mut(&agent_id) {
                        stats.task_count += 1;
                    }
                }

                // Calculate scratchpad size per agent
                for (agent_id, stats) in agent_breakdown.iter_mut() {
                    // Get scratchpad for this agent's tasks (simplified - use current agent's scratchpad for now)
                    if agent_id == &self.agent_id {
                        let scratchpad = self.format_agent_scratchpad(None).await?;
                        stats.scratchpad_chars = scratchpad.len();
                        stats.scratchpad_estimated_tokens =
                            crate::agent::token_estimator::TokenEstimator::estimate_tokens_max(
                                &scratchpad,
                            );
                    }
                }
            }
        }

        Ok(agent_breakdown)
    }

    /// Get current context size without recalculating
    pub async fn get_context_size(&self) -> ContextSize {
        let usage = self.usage.read().await;
        usage.context_size.clone()
    }

    /// Get context size from session storage (persisted)
    pub async fn get_context_size_from_session(&self) -> Result<Option<ContextSize>, AgentError> {
        let session_store = self
            .stores
            .as_ref()
            .and_then(|s| Some(&s.session_store))
            .or_else(|| self.orchestrator.as_ref().map(|o| &o.stores.session_store))
            .ok_or(AgentError::Session("Session store not found".to_string()))?;
        let session_key = format!("context_size_{}", self.agent_id);
        let val = session_store
            .get_value(&self.thread_id, &session_key)
            .await
            .map_err(|e| {
                AgentError::Session(format!("Failed to get context size from session: {}", e))
            })?;
        val.map(|v| {
            serde_json::from_value(v).map_err(|e| {
                AgentError::Parsing(format!("Failed to parse context size from session: {}", e))
            })
        })
        .transpose()
    }

    /// Get current iteration information as a formatted string
    pub async fn get_iteration_info(&self, max_iterations: usize) -> String {
        let usage = self.usage.read().await;
        format!("{}/{}", usage.current_iteration, max_iterations)
    }

    /// Whether this task is stopped: its cancellation signal fired or its row
    /// is `Canceled`. A step already in flight when the task is canceled
    /// asks this before each write, so its results never land in the
    /// task's history after the stop (distri#241). The row covers a cancel
    /// whose signal did not reach this node.
    pub async fn is_canceled(&self) -> bool {
        if self.canceled_seen.get() == Some(&self.task_id) {
            return true;
        }
        let canceled = match &self.cancellation_signal {
            Some(signal) if signal.is_cancelled().await => true,
            _ => match &self.orchestrator {
                Some(orchestrator) => orchestrator.task_is_canceled(&self.task_id).await,
                None => false,
            },
        };
        if canceled {
            let _ = self.canceled_seen.set(self.task_id.clone());
        }
        canceled
    }

    /// Convenience method to add a message to the task store. Nothing is
    /// written once the task is canceled ([`Self::is_canceled`]).
    /// Note: Caller must ensure task-local tenant context is set at service boundary
    pub async fn save_message(&self, message: &Message) {
        if self.is_canceled().await {
            tracing::info!(
                task_id = %self.task_id,
                "task canceled: message not saved"
            );
            return;
        }
        if let Some(orchestrator) = &self.orchestrator {
            tracing::debug!(
                "Saving message to thread_id: {}, task_id: {}, user_id: {}, workspace_id: {:?}",
                self.thread_id,
                self.task_id,
                self.user_id,
                self.workspace_id
            );

            if let Err(e) = orchestrator
                .stores
                .task_store
                .add_message_to_task(&self.task_id, message)
                .await
            {
                tracing::error!("Failed to save message: {}", e);
            } else {
                tracing::debug!(
                    "Successfully saved message to thread_id: {}, task_id: {}",
                    self.thread_id,
                    self.task_id
                );
            }
        } else {
            tracing::error!("No orchestrator found - cannot save message. thread_id: {}, task_id: {}, run_id: {}",
                          self.thread_id, self.task_id, self.run_id);
        }
    }

    /// Update task status and emit event with latest state
    pub async fn update_status(&self, status: crate::types::TaskStatus) {
        if let Some(orchestrator) = &self.orchestrator {
            tracing::debug!(
                "Updating task status to {:?} for task_id: {}",
                status,
                self.task_id
            );

            // A canceled task stays canceled: the step in flight when it was
            // stopped does not move it to Completed, Failed or InputRequired
            // (distri#241). One conditional write, no read.
            let task_store = orchestrator.stores.task_store.clone();
            use distri_types::stores::StatusWrite;
            let written = if status == crate::types::TaskStatus::Canceled {
                task_store
                    .update_task_status(&self.task_id, status.clone())
                    .await
                    .map(|_| StatusWrite::Written)
            } else {
                task_store
                    .update_task_status_unless_canceled(&self.task_id, status.clone())
                    .await
            };
            match written {
                Err(e) => {
                    tracing::error!("Failed to update task status to {:?}: {}", status, e);
                    return;
                }
                Ok(StatusWrite::Canceled) => {
                    tracing::info!(
                        task_id = %self.task_id,
                        "task canceled: status {:?} not recorded",
                        status
                    );
                    return;
                }
                // No row (a context with no stored task): nothing to write,
                // the run's own status is still kept, as before.
                Ok(StatusWrite::Missing) => {
                    tracing::debug!(
                        task_id = %self.task_id,
                        "no task row: status {:?} kept in memory only",
                        status
                    );
                }
                Ok(StatusWrite::Written) => {}
            }

            tracing::debug!(
                "Successfully updated task status to {:?} for task_id: {}",
                status,
                self.task_id
            );
            {
                let mut guard = self.task_status.write().await;
                *guard = Some(status);
            };
        } else {
            tracing::error!("No orchestrator found - cannot update task status. thread_id: {}, task_id: {}, run_id: {}", 
                          self.thread_id, self.task_id, self.run_id);
        }
    }

    pub async fn get_status(&self) -> Option<crate::types::TaskStatus> {
        self.task_status.read().await.clone()
    }

    pub async fn set_final_result(&self, result: Option<Value>) {
        let mut guard = self.final_result.write().await;
        *guard = result;
    }

    pub async fn get_final_result(&self) -> Option<Value> {
        self.final_result.read().await.clone()
    }

    /// Set the current plan
    pub async fn set_current_plan(&self, plan: Option<AgentPlan>) {
        let mut guard = self.current_plan.write().await;
        *guard = plan;
    }

    /// Get the current plan
    pub async fn get_current_plan(&self) -> Option<AgentPlan> {
        self.current_plan.read().await.clone()
    }

    /// Get message history directly from task store
    pub async fn get_message_history(
        &self,
    ) -> Result<Vec<crate::types::Message>, crate::AgentError> {
        self.collect_message_history(None).await
    }

    /// Get message history for the current task/run only
    pub async fn get_current_task_message_history(
        &self,
    ) -> Result<Vec<crate::types::Message>, crate::AgentError> {
        self.collect_message_history(Some(&self.task_id)).await
    }

    /// Conversation history for the LLM prompt, scoped to what the current
    /// task should see:
    ///
    /// - Top-level task (`parent_task_id` is None): messages from all
    ///   top-level sibling tasks in the same thread. This is the
    ///   continuation path — distrijs creates a new top-level task per user
    ///   message, and the LLM needs prior turns to keep conversation memory.
    /// - Sub-agent task (`parent_task_id` is Some): only the current task's
    ///   own messages. Sub-agent execution is isolated; the sub-agent's
    ///   output reaches sibling turns via the parent's saved assistant
    ///   message, not via cross-task message loading.
    pub async fn get_conversation_history(
        &self,
    ) -> Result<Vec<crate::types::Message>, crate::AgentError> {
        if self.parent_task_id.is_none() {
            self.collect_top_level_message_history().await
        } else {
            self.get_current_task_message_history().await
        }
    }

    async fn collect_top_level_message_history(
        &self,
    ) -> Result<Vec<crate::types::Message>, crate::AgentError> {
        tracing::debug!(
            "Loading top-level sibling message history for thread_id: {}",
            self.thread_id
        );

        let Some(orchestrator) = &self.orchestrator else {
            tracing::error!(
                "No orchestrator when loading conversation history for thread_id: {}",
                self.thread_id
            );
            return Ok(Vec::new());
        };

        let task_history = match orchestrator
            .stores
            .task_store
            .get_history(&self.thread_id, None)
            .await
        {
            Ok(h) => h,
            Err(err) => {
                tracing::warn!(
                    "Failed to get history from task store for thread_id {}: {err:?}",
                    self.thread_id
                );
                return Ok(Vec::new());
            }
        };

        let mut messages = Vec::new();
        for (task, task_messages) in &task_history {
            if task.parent_task_id.is_some() {
                continue;
            }
            for task_message in task_messages {
                if let crate::types::TaskMessage::Message(message) = task_message {
                    messages.push(message.clone());
                }
            }
        }
        messages.sort_by_key(|m| m.created_at);
        tracing::debug!(
            "Returning {} top-level sibling messages for thread_id: {}",
            messages.len(),
            self.thread_id
        );
        Ok(messages)
    }

    async fn collect_message_history(
        &self,
        task_filter: Option<&str>,
    ) -> Result<Vec<crate::types::Message>, crate::AgentError> {
        tracing::debug!(
            "Getting message history for thread_id: {} (task filter: {:?})",
            self.thread_id,
            task_filter
        );

        if let Some(orchestrator) = &self.orchestrator {
            // Store will use task-local tenant context set at service boundary
            if let Ok(task_history) = orchestrator
                .stores
                .task_store
                .get_history(&self.thread_id, None)
                .await
            {
                tracing::debug!(
                    "Retrieved task history with {} entries for thread_id: {}",
                    task_history.len(),
                    self.thread_id
                );

                let mut messages = Vec::new();
                for (task, task_messages) in &task_history {
                    if let Some(filter_task_id) = task_filter {
                        if task.id != filter_task_id {
                            continue;
                        }
                    }
                    tracing::debug!(
                        "Processing task {} with {} messages",
                        task.id,
                        task_messages.len()
                    );
                    for task_message in task_messages {
                        if let crate::types::TaskMessage::Message(message) = task_message {
                            tracing::debug!("Found message: {:?}", message);
                            messages.push(message.clone());
                        }
                    }
                }

                messages.sort_by_key(|m| m.created_at);
                tracing::debug!(
                    "Returning {} messages for thread_id: {} (task filter: {:?})",
                    messages.len(),
                    self.thread_id,
                    task_filter
                );
                return Ok(messages);
            } else {
                tracing::warn!(
                    "Failed to get history from task store for thread_id: {}",
                    self.thread_id
                );
            }
        } else {
            tracing::error!(
                "No orchestrator found when getting message history for thread_id: {}",
                self.thread_id
            );
        }
        Ok(Vec::new())
    }

    /// Create a new task context within the same conversation thread.
    /// Child gets its own usage counter to avoid double-counting tokens
    /// when both parent and child emit RunFinished events.
    pub async fn new_task(&self, agent_id: &str) -> Self {
        ExecutorContext {
            thread_id: self.thread_id.clone(),
            agent_id: agent_id.to_string(),
            session_id: self.session_id.clone(),
            user_id: self.user_id.clone(),
            identifier_id: self.identifier_id.clone(),
            workspace_id: self.workspace_id.clone(),
            channel_id: self.channel_id.clone(),
            channel_kind: self.channel_kind.clone(),
            tenant_context: self.tenant_context.clone(),
            // Child gets its own usage counter — NOT shared with parent.
            // This prevents double-counting: child records its own tokens via RunFinished,
            // and parent records only its own LLM calls.
            verbose: self.verbose,
            orchestrator: self.orchestrator.clone(),
            stores: self
                .stores
                .clone()
                .or_else(|| self.orchestrator.as_ref().map(|o| o.stores.clone())),
            dynamic_tools: self.dynamic_tools.clone(),
            event_tx: self.event_tx.clone(),
            parent_task_id: Some(self.task_id.clone()),
            // The run that dispatched this one (usage attribution, span nesting).
            parent_run_id: Some(self.run_id.clone()),
            depth: self.depth + 1,
            tool_metadata: self.tool_metadata.clone(),
            default_model_settings: self.default_model_settings.clone(),
            env_vars: self.env_vars.clone(),
            runtime_mode: self.runtime_mode.clone(),
            skill_tracker: Arc::new(RwLock::new(self.skill_tracker.read().await.clone())),
            is_sandbox: self.is_sandbox,
            caller: self.caller.clone(),
            trigger_kind: self.trigger_kind.clone(),
            identity: self.identity.clone(),

            ..Default::default()
        }
    }

    /// Create a continuation context for agent handover (transfer_to_agent).
    /// Unlike new_task(), this preserves the SAME task_id and scratchpad so the
    /// target agent can see everything the parent already did. Only the agent_id
    /// and run_id change.
    pub async fn continue_as(&self, agent_id: &str) -> Self {
        ExecutorContext {
            thread_id: self.thread_id.clone(),
            agent_id: agent_id.to_string(),
            task_id: self.task_id.clone(), // SAME task — shared history
            run_id: uuid::Uuid::new_v4().to_string(), // new run for the target agent
            session_id: self.session_id.clone(),
            user_id: self.user_id.clone(),
            identifier_id: self.identifier_id.clone(),
            workspace_id: self.workspace_id.clone(),
            channel_id: self.channel_id.clone(),
            channel_kind: self.channel_kind.clone(),
            tenant_context: self.tenant_context.clone(),
            usage: self.usage.clone(),
            verbose: self.verbose,
            orchestrator: self.orchestrator.clone(),
            stores: self
                .stores
                .clone()
                .or_else(|| self.orchestrator.as_ref().map(|o| o.stores.clone())),
            dynamic_tools: self.dynamic_tools.clone(),
            event_tx: self.event_tx.clone(),
            parent_task_id: self.parent_task_id.clone(),
            tool_metadata: self.tool_metadata.clone(),
            default_model_settings: self.default_model_settings.clone(),
            env_vars: self.env_vars.clone(),
            runtime_mode: self.runtime_mode.clone(),
            is_sandbox: self.is_sandbox,
            caller: self.caller.clone(),
            trigger_kind: self.trigger_kind.clone(),
            identity: self.identity.clone(),

            ..Default::default()
        }
    }

    /// Fork the context for branching/compaction
    /// This allows copying selective history and creating new execution strands
    pub async fn fork(&self, options: ForkOptions) -> Self {
        let mut forked_context = self.clone();
        forked_context.durable = None;

        // Create new IDs based on fork type
        match options.fork_type {
            ForkType::NewRun => {
                // Same thread and task, new run
                forked_context.run_id = uuid::Uuid::new_v4().to_string();
            }
            ForkType::NewTask => {
                // Same thread, new task and run
                forked_context.task_id = uuid::Uuid::new_v4().to_string();
                forked_context.run_id = uuid::Uuid::new_v4().to_string();
            }
            ForkType::NewThread => {
                // Completely new thread, task, and run
                forked_context.thread_id = uuid::Uuid::new_v4().to_string();
                forked_context.task_id = uuid::Uuid::new_v4().to_string();
                forked_context.run_id = uuid::Uuid::new_v4().to_string();
            }
        }

        // History is managed in stores, not in context
        // copy_history_limit option can be handled by individual store implementations if needed
        let _ = options.copy_history_limit; // Acknowledge the option but don't use it here

        // Reset volatile state
        {
            let mut usage_guard = forked_context.usage.write().await;
            *usage_guard = ContextUsage::default();
        }
        forked_context.hook_registry = Arc::new(RwLock::new(None));

        // The parent's `tools` field is an `Arc<RwLock<Vec<...>>>` — `self.clone()`
        // copies the Arc handle, so without this reset the parent and child
        // would SHARE the same tools vector. That's how a forked worker ended up
        // with `run_skill` (and previously `call_agent`) in its tool list even
        // though its own agent definition didn't declare them: the orchestrator
        // had `extend_tools`-ed them onto the parent's vec at setup time, and
        // the child saw them through the shared Arc → re-emitted the inherited
        // dispatch instruction → infinite fork recursion. Give the child a
        // fresh empty `tools` Arc so the orchestrator's per-agent setup pass
        // populates ONLY what the child's own definition asked for.
        forked_context.tools = Arc::new(RwLock::new(Vec::new()));

        // `self.clone()` also Arc-clones every other RwLock-wrapped field, which
        // means the fork shares the parent's `current_plan`, `final_result`,
        // `task_status`, etc. That bit us hard: when the parent's planner
        // produced N parallel `run_skill` tool_calls, its `current_plan` had N
        // steps queued. The fork inherited that Arc and the fork's agent_loop
        // read N steps out of the shared plan BEFORE making its own LLM call,
        // tried to execute each one (and failed N times because the fork
        // doesn't have `run_skill` in its own tool list). Reset every
        // per-execution Arc so the fork starts as a clean slate. The parent
        // keeps its own state via the original Arcs.
        forked_context.current_plan = Arc::new(RwLock::new(None));
        forked_context.final_result = Arc::new(RwLock::new(None));
        forked_context.task_status = Arc::new(RwLock::new(None));
        forked_context.current_step_id = Arc::new(RwLock::new(None));
        forked_context.current_message_id = Arc::new(RwLock::new(None));

        forked_context
    }

    /// Create an inner context for stream processing with event forwarding
    /// This creates a new context with a new event channel that can be used for forwarding
    pub async fn create_inner_context(&self) -> (Self, mpsc::Receiver<AgentEvent>) {
        use tokio::sync::mpsc;

        // Create a new event channel for the inner context
        let (inner_tx, inner_rx) = mpsc::channel(10000);

        // Create a completely new ExecutorContext instance with copied attributes
        let inner_context = ExecutorContext {
            depth: self.depth,
            thread_id: self.thread_id.clone(),
            task_id: self.task_id.clone(),
            run_id: self.run_id.clone(), // Keep the same run_id for consistency
            agent_id: self.agent_id.clone(),
            session_id: self.session_id.clone(),
            user_id: self.user_id.clone(),
            identifier_id: self.identifier_id.clone(),
            workspace_id: self.workspace_id.clone(),
            channel_id: self.channel_id.clone(),
            channel_kind: self.channel_kind.clone(),
            tenant_context: self.tenant_context.clone(),
            browser_session_id: self.browser_session_id.clone(),
            tools: self.tools.clone(),               // Arc::clone
            orchestrator: self.orchestrator.clone(), // Arc::clone
            stores: self
                .stores
                .clone()
                .or_else(|| self.orchestrator.as_ref().map(|o| o.stores.clone())),
            verbose: self.verbose,
            tool_metadata: self.tool_metadata.clone(),
            event_tx: Some(Arc::new(inner_tx)), // New event channel
            usage: self.usage.clone(),          // New usage tracking
            current_plan: self.current_plan.clone(), // Arc::clone
            task_status: self.task_status.clone(), // Arc::clone
            canceled_seen: self.canceled_seen.clone(),
            final_result: self.final_result.clone(), // Arc::clone
            current_step_id: self.current_step_id.clone(), // Arc::clone
            current_message_id: self.current_message_id.clone(), // Arc::clone
            additional_attributes: self.additional_attributes.clone(),
            env_vars: self.env_vars.clone(),

            parent_tx: self.parent_tx.clone(),
            parent_task_id: self.parent_task_id.clone(),
            child: None,
            parent_run_id: self.parent_run_id.clone(),
            dynamic_tools: self.dynamic_tools.clone(),
            deferred_tool_names: self.deferred_tool_names.clone(),
            loaded_deferred_tools: self.loaded_deferred_tools.clone(),
            hook_prompt_state: self.hook_prompt_state.clone(),
            hook_registry: self.hook_registry.clone(),
            default_model_settings: self.default_model_settings.clone(),
            dry_run: self.dry_run,
            runtime_mode: self.runtime_mode.clone(),
            file_read_cache: self.file_read_cache.clone(),
            content_replacement_state: self.content_replacement_state.clone(),
            otel_agent_span: self.otel_agent_span.clone(),
            skill_tracker: self.skill_tracker.clone(),
            cancellation_signal: self.cancellation_signal.clone(),
            mailbox: self.mailbox.clone(),
            is_sandbox: self.is_sandbox,
            connections_used: self.connections_used.clone(),
            tags: self.tags.clone(),
            a2a_extensions: self.a2a_extensions.clone(),
            agent_version: self.agent_version.clone(),
            agent_version_no: self.agent_version_no,
            caller: self.caller.clone(),
            trigger_kind: self.trigger_kind.clone(),
            identity: self.identity.clone(),
            trace_context: self.trace_context.clone(),
            span_name: self.span_name.clone(),
            summary_executor: self.summary_executor.clone(),
            scratchpad_token_limit: self.scratchpad_token_limit.clone(),
            tool_result_token_budget: self.tool_result_token_budget.clone(),
            tool_repeat_guard: self.tool_repeat_guard.clone(),
            // A forked child already had its skills handled at dispatch time;
            // don't re-trigger metadata preload in the inner context.
            load_skills: Vec::new(),
            durable: None,
        };

        (inner_context, inner_rx)
    }

    /// Get execution history from scratchpad store with optional task_id filter
    pub async fn get_execution_history(&self) -> Vec<ExecutionResult> {
        if let Some(orchestrator) = &self.orchestrator {
            // Clone the Arc to keep stores alive during the async operation
            let scratchpad_store = orchestrator.stores.scratchpad_store.clone();
            let entries = scratchpad_store
                .get_entries(&self.thread_id, &self.task_id, None)
                .await
                .unwrap_or_default();

            return entries
                .into_iter()
                .filter_map(|entry| match entry.entry_type {
                    ScratchpadEntryType::Execution(exec_entry) => Some(exec_entry.execution_result),
                    _ => None,
                })
                .collect();
        }
        Vec::new()
    }

    /// Store plan step in scratchpad store
    pub async fn store_plan_step(&self, step: &PlanStep) {
        if let Some(orchestrator) = &self.orchestrator {
            let entry = ScratchpadEntry {
                timestamp: chrono::Utc::now().timestamp_millis(),
                entry_type: ScratchpadEntryType::PlanStep(step.clone()),
                task_id: self.task_id.clone(),
                parent_task_id: self.parent_task_id.clone(),
                entry_kind: Some("plan_step".to_string()),
            };
            // Clone the Arc to keep stores alive during the async operation
            let scratchpad_store = orchestrator.stores.scratchpad_store.clone();
            let _ = scratchpad_store.add_entry(&self.thread_id, entry).await;
        }
    }

    pub async fn store_task(&self, task: &Vec<Part>) {
        if let Some(orchestrator) = &self.orchestrator {
            let entry = ScratchpadEntry {
                timestamp: chrono::Utc::now().timestamp_millis(),
                entry_type: ScratchpadEntryType::Task(task.clone()),
                task_id: self.task_id.clone(),
                parent_task_id: self.parent_task_id.clone(),
                entry_kind: Some("task".to_string()),
            };
            // Clone the Arc to keep stores alive during the async operation
            let scratchpad_store = orchestrator.stores.scratchpad_store.clone();
            let _ = scratchpad_store.add_entry(&self.thread_id, entry).await;
        }
    }

    /// Store the tool results a client sends in a message (not through
    /// `complete_tool_call`). Only the answer to an open call of this task is
    /// stored: a call the model made here that has no result yet, once, under
    /// the call's own name, in an entry marked
    /// [`crate::agent::context_size_manager::CLIENT_ANSWER_ENTRY_KIND`] so
    /// compaction pairs it with its call. Any other result (an id no call
    /// has, a call already answered, such as a server question's) is never
    /// stored as sent: when some are accepted the rest are dropped and
    /// logged; when none is, the request fails with a validation error naming
    /// them. A failed scratchpad read fails the request too (the client
    /// retries) rather than dropping a valid answer. Returns how many were
    /// stored.
    pub async fn store_client_tool_results(
        &self,
        step_id: &str,
        parts: Vec<Part>,
    ) -> Result<usize, AgentError> {
        let orchestrator = self.orchestrator.as_ref().ok_or(AgentError::Execution(
            "Orchestrator not initialized".to_string(),
        ))?;
        let entries = orchestrator
            .stores
            .scratchpad_store
            .get_entries(&self.thread_id, &self.task_id, None)
            .await?;
        let mut open = crate::agent::context_size_manager::open_calls(&entries);
        let mut dropped: Vec<String> = Vec::new();
        let accepted: Vec<Part> = parts
            .into_iter()
            .filter_map(|part| match part {
                Part::ToolResult(mut r) => match open.remove(&r.tool_call_id) {
                    Some(name) => {
                        r.tool_name = name;
                        Some(Part::ToolResult(r))
                    }
                    None => {
                        dropped.push(r.tool_call_id.clone());
                        None
                    }
                },
                _ => None,
            })
            .collect();
        if accepted.is_empty() {
            if dropped.is_empty() {
                return Ok(0);
            }
            return Err(AgentError::Validation(format!(
                "not_found: no open tool call for tool result(s) {}",
                dropped.join(", ")
            )));
        }
        if !dropped.is_empty() {
            tracing::warn!(
                task_id = %self.task_id,
                dropped = %dropped.join(", "),
                "client tool results for no open call of this task dropped"
            );
        }
        let stored = accepted.len();
        self.store_execution_result_as(
            &ExecutionResult {
                step_id: step_id.to_string(),
                status: distri_types::ExecutionStatus::Success,
                parts: accepted,
                timestamp: chrono::Utc::now().timestamp_millis(),
                reason: None,
            },
            crate::agent::context_size_manager::CLIENT_ANSWER_ENTRY_KIND,
        )
        .await?;
        Ok(stored)
    }

    /// Store execution result compacted in the scratchpad.
    pub async fn store_execution_result(&self, result: &ExecutionResult) -> Result<(), AgentError> {
        self.store_execution_result_as(result, "execution").await
    }

    /// [`Self::store_execution_result`] under this `entry_kind`.
    async fn store_execution_result_as(
        &self,
        result: &ExecutionResult,
        entry_kind: &str,
    ) -> Result<(), AgentError> {
        // The step in flight when the task was canceled stores nothing.
        if self.is_canceled().await {
            tracing::info!(
                task_id = %self.task_id,
                step_id = %result.step_id,
                "task canceled: step result not stored"
            );
            return Err(AgentError::Canceled);
        }
        tracing::debug!("Storing execution result for task_id: {}", self.task_id);

        // A tool result is kept whole up to the run's budget (a share of
        // the model's window); a person tool's call and result up to its
        // own limits (`PersonTool::storage_limits`).
        let limits =
            distri_types::CompactLimits::from_tokens(self.get_tool_result_token_budget().await);
        let preserved = self.preserved_tools().await;
        let preserved_limits =
            |name: &str| preserved.get(name).map(|kind| kind.storage_limits(limits));
        let mut compacted = result.compact_for_storage_within(limits, &preserved_limits);
        // A declared client tool's call and result share one budget: what
        // the call's input takes is left out of its result's.
        {
            use crate::agent::context_size_manager::PersonTool;
            use distri_types::{cap_parts_total, CompactLimits};
            let cap = CompactLimits::CLIENT_PERSON_MAX_CHARS;
            let inputs: HashMap<String, usize> = compacted
                .parts
                .iter()
                .filter_map(|p| match p {
                    Part::ToolCall(c)
                        if preserved.get(&c.tool_name) == Some(&PersonTool::DeclaredClient) =>
                    {
                        let used = serde_json::to_string(&c.input)
                            .map(|s| s.chars().count())
                            .unwrap_or(cap);
                        Some((c.tool_call_id.clone(), used))
                    }
                    _ => None,
                })
                .collect();
            for part in compacted.parts.iter_mut() {
                if let Part::ToolResult(r) = part {
                    if let Some(used) = inputs.get(&r.tool_call_id) {
                        r.parts = cap_parts_total(&r.parts, cap.saturating_sub(*used));
                    }
                }
            }
        }
        let exec_entry = ExecutionHistoryEntry {
            thread_id: self.thread_id.clone(),
            task_id: self.task_id.clone(),
            run_id: self.run_id.clone(),
            execution_result: compacted,
            stored_at: chrono::Utc::now().timestamp_millis(),
        };

        let entry = ScratchpadEntry {
            timestamp: exec_entry.stored_at,
            entry_type: ScratchpadEntryType::Execution(exec_entry),
            task_id: self.task_id.clone(),
            parent_task_id: self.parent_task_id.clone(),
            entry_kind: Some(entry_kind.to_string()),
        };
        let orchestrator = self.orchestrator.as_ref().ok_or(AgentError::Execution(
            "Orchestrator not intialized".to_string(),
        ))?;

        let scratchpad_store = orchestrator.stores.scratchpad_store.clone();
        scratchpad_store.add_entry(&self.thread_id, entry).await?;
        Ok(())
    }

    /// Check file read cache and return FILE_UNCHANGED_STUB if file hasn't changed.
    ///
    /// Returns `Some(FILE_UNCHANGED_STUB)` if the file is unchanged,
    /// `None` if the file needs to be re-read (cache miss or changed).
    pub async fn check_file_read_cache(
        &self,
        path: &str,
        offset: Option<usize>,
        limit: Option<usize>,
        mtime_ns: Option<i64>,
    ) -> Option<&'static str> {
        let cache = self.file_read_cache.read().await;
        match cache.check(path, offset, limit, mtime_ns) {
            distri_types::CacheCheck::Unchanged => {
                tracing::debug!("File read cache hit (unchanged): {}", path);
                Some(distri_types::FILE_UNCHANGED_STUB)
            }
            _ => None,
        }
    }

    /// Record a file read in the cache (called after successful read).
    pub async fn record_file_read(
        &self,
        path: &str,
        offset: Option<usize>,
        limit: Option<usize>,
        content: &str,
        mtime_ns: Option<i64>,
    ) {
        let mut cache = self.file_read_cache.write().await;
        cache.record(path, offset, limit, content, mtime_ns);
    }

    /// Invalidate file read cache for a path (called after file edits).
    pub async fn invalidate_file_cache(&self, path: &str) {
        let mut cache = self.file_read_cache.write().await;
        cache.invalidate(path);
    }

    /// Format agent scratchpad using scratchpad store with context size management
    pub async fn format_agent_scratchpad(
        &self,
        limit: Option<usize>,
    ) -> Result<String, AgentError> {
        let orchestrator = self.orchestrator.as_ref().ok_or(AgentError::Execution(
            "Orchestrator not intialized".to_string(),
        ))?;

        // Clone the Arc to keep stores alive during the async operation
        let scratchpad_store = orchestrator.stores.scratchpad_store.clone();
        let entries = scratchpad_store
            .get_entries(&self.thread_id, &self.task_id, limit)
            .await
            .unwrap_or_default();

        // Use ContextSizeManager to trim entries based on token count
        let max_tokens = self.get_scratchpad_token_limit().await;
        let context_manager =
            crate::agent::context_size_manager::ContextSizeManager::with_max_tokens(max_tokens)
                .with_preserved_tools(self.preserved_tools().await);
        let trimmed_entries = context_manager.trim_scratchpad_entries(&entries);

        return Ok(
            crate::agent::strategy::planning::scratchpad::format_scratchpad_with_task_filter(
                &trimmed_entries,
                None, // Don't apply additional limit since we already trimmed
                Some(&self.task_id),
            ),
        );
    }

    /// The scratchpad's token limit, from this run's model window: the one the
    /// agent loop recorded, else the default model's, else the fallback for an
    /// unknown window. Trimming and compaction both measure against it.
    pub async fn get_scratchpad_token_limit(&self) -> usize {
        if let Some(limit) = *self.scratchpad_token_limit.read().await {
            return limit;
        }
        crate::agent::context_size_manager::scratchpad_token_limit_for_model(
            self.default_model_settings.as_ref(),
        )
    }

    /// The token budget of one stored tool result: the one the agent loop
    /// recorded, else the default model's, else the fallback window's.
    pub async fn get_tool_result_token_budget(&self) -> usize {
        if let Some(budget) = *self.tool_result_token_budget.read().await {
            return budget;
        }
        crate::agent::context_size_manager::tool_result_token_budget_for_model(
            self.default_model_settings.as_ref(),
        )
    }

    /// The run's person tools and their kind
    /// ([`crate::agent::context_size_manager::preserved_tools`]), resolved
    /// from its tool list: storage, every compaction tier and the
    /// repeated-call guard go by this one set. A sub-agent shares the
    /// parent's client tools (`dynamic_tools`), so a client tool's
    /// declaration holds in the sub-agents of the request that sent it too:
    /// the same client answers them.
    pub async fn preserved_tools(
        &self,
    ) -> std::collections::HashMap<String, crate::agent::context_size_manager::PersonTool> {
        crate::agent::context_size_manager::preserved_tools(&self.get_tools().await)
    }

    /// The names of the run's person tools ([`Self::preserved_tools`]).
    pub async fn preserved_tool_names(&self) -> HashSet<String> {
        crate::agent::context_size_manager::preserved_tool_names(&self.get_tools().await)
    }

    /// Record the token budget of one stored tool result for this run's model.
    pub async fn set_tool_result_token_budget(&self, budget: usize) {
        *self.tool_result_token_budget.write().await = Some(budget);
    }

    /// Record the scratchpad's token limit for this run's model.
    pub async fn set_scratchpad_token_limit(&self, limit: usize) {
        *self.scratchpad_token_limit.write().await = Some(limit);
    }

    /// Get/set current message/step ID - temporary no-ops for compatibility
    pub async fn get_current_message_id(&self) -> Option<String> {
        self.current_message_id.read().await.clone()
    }
    pub async fn set_current_message_id(&self, id: Option<String>) {
        let mut guard = self.current_message_id.write().await;
        *guard = id;
    }
    pub async fn get_current_step_id(&self) -> Option<String> {
        self.current_step_id.read().await.clone()
    }
    pub async fn set_current_step_id(&self, id: Option<String>) {
        let mut guard = self.current_step_id.write().await;
        *guard = id;
    }

    /// Evaluate context size and perform compaction if needed.
    ///
    /// This should be called before each LLM call in the agent loop.
    /// It checks the current context usage ratio against configured thresholds
    /// and applies the appropriate compaction tier:
    /// - Tier 1 (Trim): Mechanical truncation of old entries
    /// - Tier 2 (Summarize): Signals that LLM summarization is needed
    /// - Tier 3 (Reset): Emergency - keeps only task + last 2 entries
    ///
    /// Emits a `ContextCompaction` event when compaction occurs.
    /// Returns the compaction result for the caller to act on (e.g., perform LLM summarization).
    pub async fn evaluate_compaction(
        &self,
    ) -> Result<Option<crate::agent::context_size_manager::CompactionResult>, AgentError> {
        self.run_compaction("auto", false).await
    }

    /// Run compaction unconditionally — used by the manual `/compact` endpoint.
    /// Skips threshold checks and always runs at the highest tier appropriate
    /// for the current scratchpad size (falling back to Tier 1 Trim when usage
    /// is below the configured `summarize_threshold`).
    pub async fn force_compaction(
        &self,
    ) -> Result<Option<crate::agent::context_size_manager::CompactionResult>, AgentError> {
        self.run_compaction("manual", true).await
    }

    async fn run_compaction(
        &self,
        source: &str,
        force: bool,
    ) -> Result<Option<crate::agent::context_size_manager::CompactionResult>, AgentError> {
        let orchestrator = self.orchestrator.as_ref().ok_or(AgentError::Execution(
            "Orchestrator not initialized".to_string(),
        ))?;

        let scratchpad_store = orchestrator.stores.scratchpad_store.clone();
        let entries = scratchpad_store
            .get_entries(&self.thread_id, &self.task_id, None)
            .await
            .unwrap_or_default();

        if entries.is_empty() {
            return Ok(None);
        }

        let max_tokens = self.get_scratchpad_token_limit().await;
        let manager =
            crate::agent::context_size_manager::ContextSizeManager::with_max_tokens(max_tokens)
                .with_preserved_tools(self.preserved_tools().await);
        let mut result = manager.evaluate_and_compact(&entries);

        // Force path: if no tier was selected, escalate to Trim so something happens.
        // Skip when trim would be a no-op (no entries to drop) — emitting a
        // tier:Trim with `entries_affected: 0` would falsely advertise work.
        if force && result.tier.is_none() {
            let trimmed = manager.trim_scratchpad_entries(&entries);
            if trimmed.len() < entries.len() {
                let tokens_after = manager.estimate_scratchpad_tokens(&trimmed);
                let entries_affected = entries.len() - trimmed.len();
                result = crate::agent::context_size_manager::CompactionResult {
                    tier: Some(distri_types::events::CompactionTier::Trim),
                    tokens_before: result.tokens_before,
                    tokens_after,
                    entries_affected,
                    entries: trimmed,
                    usage_ratio: result.usage_ratio,
                };
            }
        }

        // Pre-compaction signal — fire for both auto and manual sources so
        // observers can render an in-flight 'compacting…' UI consistently.
        // Skipped when compaction won't actually run (no tier selected).
        if result.tier.is_some() {
            self.emit(AgentEventType::CompactionRequested {
                source: source.to_string(),
            })
            .await;
        }

        // If compaction was applied, re-inject skills and emit the event
        if let Some(ref tier) = result.tier {
            let start = std::time::Instant::now();

            // Tier 2 (Summarize): run the LLM summarizer when an executor is
            // available, replacing dropped entries with a `Summary`
            // scratchpad entry. Falls back to mechanical trim when no
            // executor is wired (e.g. the manual `/compact` HTTP path).
            let mut summary_text: Option<String> = None;
            let mut final_entries = result.entries.clone();
            if matches!(tier, distri_types::events::CompactionTier::Summarize) {
                let executor_guard = self.summary_executor.read().await;
                if let Some(executor) = executor_guard.clone() {
                    drop(executor_guard);
                    // The dropped entries are everything in `entries` not
                    // carried over to `result.entries`. We summarize those
                    // and re-prepend a `Summary` scratchpad entry to the
                    // trimmed tail.
                    // An entry kept only in part (its person-tool calls) is
                    // summarized too, so the rest of it is not lost.
                    let dropped = crate::agent::context_size_manager::dropped_entries(
                        &entries,
                        &result.entries,
                    );

                    match crate::agent::compaction::perform_tier2_summarization(
                        &dropped,
                        executor.as_ref(),
                        manager.config(),
                    )
                    .await
                    {
                        Ok(summary) if !summary.summary_text.is_empty() => {
                            // Prepend the summary as a Summary scratchpad entry
                            // so build_native_history_messages renders the
                            // `[Context summary — N earlier entries compacted]` line.
                            let summary_entry = distri_types::ScratchpadEntry {
                                // Where the dropped entries were, on a
                                // timestamp no other entry has.
                                timestamp: crate::agent::context_size_manager::unique_timestamp(
                                    dropped
                                        .first()
                                        .map(|e| e.timestamp)
                                        .unwrap_or_else(|| chrono::Utc::now().timestamp_millis()),
                                    entries.iter().chain(final_entries.iter()),
                                ),
                                entry_type: distri_types::ScratchpadEntryType::Summary(
                                    summary.clone(),
                                ),
                                task_id: self.task_id.clone(),
                                parent_task_id: self.parent_task_id.clone(),
                                entry_kind: Some("summary".to_string()),
                            };
                            summary_text = Some(summary.summary_text);
                            final_entries.insert(0, summary_entry);
                        }
                        Ok(_) => {
                            tracing::info!(
                                "Tier 2 summarizer returned empty summary; using trimmed entries"
                            );
                        }
                        Err(e) => {
                            tracing::warn!(
                                "Tier 2 summarization failed ({}); falling back to mechanical trim",
                                e
                            );
                        }
                    }
                } else {
                    tracing::debug!(
                        "Tier 2 compaction triggered but no summary_executor wired; trimming only"
                    );
                }
            }

            // Persist the trimmed (and optionally summary-prepended) entries
            // before re-injecting skills, so the next read sees the post-
            // compact scratchpad rather than the original. Skill re-injection
            // (which appends entries) happens on top of the trimmed list.
            if let Err(e) = scratchpad_store
                .replace_entries(&self.thread_id, &self.task_id, final_entries)
                .await
            {
                tracing::warn!("Failed to persist compacted scratchpad: {e}");
                // Bail out before emitting ContextCompaction — the event
                // would falsely advertise a trim that didn't land.
                return Err(e);
            }

            // Re-inject tracked skill content after compaction
            let reinjected_skills = match self.reinject_skills().await {
                Ok(ids) => {
                    if !ids.is_empty() {
                        tracing::info!(
                            "Re-injected {} skills after {:?} compaction: {:?}",
                            ids.len(),
                            tier,
                            ids
                        );
                    }
                    ids
                }
                Err(e) => {
                    tracing::warn!("Failed to re-inject skills after compaction: {}", e);
                    vec![]
                }
            };

            let duration_ms = start.elapsed().as_millis() as u64;

            // A summarised or reset context is queued for the agent's memory reflection.
            if !matches!(tier, distri_types::events::CompactionTier::Trim) {
                crate::agent::agent_memory::reflect::queue_on_compaction(
                    self,
                    tier,
                    summary_text.as_deref(),
                )
                .await;
            }

            self.emit(AgentEventType::ContextCompaction {
                tier: tier.clone(),
                tokens_before: result.tokens_before,
                tokens_after: result.tokens_after,
                entries_affected: result.entries_affected,
                context_limit: max_tokens,
                usage_ratio: result.usage_ratio,
                summary: summary_text,
                reinjected_skills,
                context_budget: Some(self.get_usage().await.context_budget.clone()),
                source: source.to_string(),
                duration_ms: Some(duration_ms),
            })
            .await;

            tracing::info!(
                "Context compaction ({:?}, {}): {} → {} tokens, {} entries affected, {:.0}% usage",
                tier,
                source,
                result.tokens_before,
                result.tokens_after,
                result.entries_affected,
                result.usage_ratio * 100.0,
            );

            return Ok(Some(result));
        }

        Ok(None)
    }

    /// Emit a `ContextBudgetUpdate` event if utilization has changed significantly.
    ///
    /// Rate-limited: only emits when utilization changes by >5% since last emission,
    /// or when crossing warning (80%) or critical (90%) thresholds.
    pub async fn emit_budget_update(&self) {
        let budget = self.get_usage().await.context_budget.clone();
        let utilization = budget.utilization();
        let is_warning = budget.is_warning();
        let is_critical = budget.is_critical();

        // Rate-limit: only emit if utilization is meaningful (>0) and we have a window
        if budget.context_window_size == 0 {
            return;
        }

        // Always emit when crossing warning/critical thresholds, or on significant change
        // The printer tracks the last state, so duplicates are cheap
        self.emit(AgentEventType::ContextBudgetUpdate {
            budget,
            is_warning,
            is_critical,
        })
        .await;

        tracing::debug!(
            "Context budget update: {:.0}% utilization (warning={}, critical={})",
            utilization * 100.0,
            is_warning,
            is_critical,
        );
    }

    /// Store a compaction summary in the scratchpad.
    /// Called after Tier 2 LLM summarization produces a summary text.
    pub async fn store_compaction_summary(
        &self,
        summary: distri_types::CompactionSummary,
    ) -> Result<(), AgentError> {
        let orchestrator = self.orchestrator.as_ref().ok_or(AgentError::Execution(
            "Orchestrator not initialized".to_string(),
        ))?;

        let entry = ScratchpadEntry {
            timestamp: chrono::Utc::now().timestamp_millis(),
            entry_type: ScratchpadEntryType::Summary(summary),
            task_id: self.task_id.clone(),
            parent_task_id: self.parent_task_id.clone(),
            entry_kind: Some("summary".to_string()),
        };

        let scratchpad_store = orchestrator.stores.scratchpad_store.clone();
        scratchpad_store.add_entry(&self.thread_id, entry).await?;
        Ok(())
    }

    /// Inject a skill body (an `Inline` skill's rendered body, a reinjection
    /// candidate, or a forked skill's gist) into THIS task's scratchpad as a
    /// `SkillContext` entry. The single place that entry shape is built — keeps
    /// `reinject_skills` and the two `preload_skills` branches terse.
    async fn inject_skill_context(
        &self,
        skill_id: impl Into<String>,
        content: impl Into<String>,
        at: i64,
    ) -> Result<(), AgentError> {
        let orchestrator = self.orchestrator.as_ref().ok_or(AgentError::Execution(
            "Orchestrator not initialized".to_string(),
        ))?;
        let entry = distri_types::ScratchpadEntry {
            timestamp: at,
            entry_type: distri_types::ScratchpadEntryType::SkillContext(
                distri_types::SkillContextEntry {
                    skill_id: skill_id.into(),
                    content: content.into(),
                    reinjected_at: at,
                },
            ),
            task_id: self.task_id.clone(),
            parent_task_id: self.parent_task_id.clone(),
            entry_kind: Some("skill_context".to_string()),
        };
        orchestrator
            .stores
            .scratchpad_store
            .add_entry(&self.thread_id, entry)
            .await?;
        Ok(())
    }

    /// Re-inject tracked skill content as SkillContext scratchpad entries.
    /// Called after compaction to ensure skill content survives. A skill that
    /// already has a SkillContext entry in the scratchpad (compaction keeps
    /// them) is not injected again: each skill is in the scratchpad once.
    /// Returns the list of skill IDs that were re-injected.
    pub async fn reinject_skills(&self) -> Result<Vec<String>, AgentError> {
        let tracker = self.skill_tracker.read().await;
        let candidates = tracker.get_reinjection_candidates();

        if candidates.is_empty() {
            return Ok(vec![]);
        }

        let present: HashSet<String> = self
            .get_scratchpad_entries()
            .await?
            .into_iter()
            .filter_map(|e| match e.entry_type {
                ScratchpadEntryType::SkillContext(skill) => Some(skill.skill_id),
                _ => None,
            })
            .collect();

        let mut reinjected_ids = vec![];
        let now = chrono::Utc::now().timestamp_millis();

        for candidate in candidates.iter().filter(|c| !present.contains(&c.skill_id)) {
            self.inject_skill_context(&candidate.skill_id, &candidate.content, now)
                .await?;
            reinjected_ids.push(candidate.skill_id.clone());
        }

        Ok(reinjected_ids)
    }

    /// Eagerly load the skills named in `ExecutorContextMetadata.load_skills`
    /// at task start so the run reaches the actual task without spending a
    /// `load_skill` round-trip (the main driver behind "loading a skill takes
    /// a long time to get to the task").
    ///
    /// Inline skills have their rendered body injected as a `SkillContext`
    /// scratchpad entry and tracked for post-compaction reinjection — exactly
    /// what `LoadSkillTool` + `reinject_skills` do, just up-front instead of on
    /// demand. Fork-type skills are left for explicit dispatch (forking at
    /// startup is handled separately) and only logged here. Failures to resolve
    /// an individual skill are logged and skipped rather than aborting the run.
    /// Returns the ids that were injected inline.
    pub async fn preload_skills(
        self: &Arc<Self>,
        skill_ids: &[String],
    ) -> Result<Vec<String>, AgentError> {
        if skill_ids.is_empty() {
            return Ok(vec![]);
        }

        let orchestrator = self.orchestrator.as_ref().ok_or(AgentError::Execution(
            "Orchestrator not initialized".to_string(),
        ))?;
        let skill_store = match orchestrator.stores.skill_store.as_ref() {
            Some(s) => s.clone(),
            None => {
                tracing::warn!("preload_skills: no skill store configured; skipping {skill_ids:?}");
                return Ok(vec![]);
            }
        };
        let now = chrono::Utc::now().timestamp_millis();
        let mut injected = vec![];

        for skill_id in skill_ids {
            let skill = match skill_store.get(skill_id).await {
                Ok(Some(s)) => s,
                Ok(None) => {
                    tracing::warn!(skill_id = %skill_id, "preload_skills: skill not found; skipping");
                    continue;
                }
                Err(e) => {
                    tracing::warn!(skill_id = %skill_id, "preload_skills: failed to load skill: {e}");
                    continue;
                }
            };

            match skill.context {
                distri_types::stores::ContextExecutionType::Inline => {
                    let template_data = distri_types::prompt::TemplateData {
                        runtime_mode: self.runtime_mode.as_template_name(),
                        ..Default::default()
                    };
                    let rendered = match crate::agent::strategy::planning::formatter::render_prompt(
                        self,
                        &skill.content,
                        &template_data,
                    )
                    .await
                    {
                        Ok(body) => body,
                        Err(e) => {
                            tracing::warn!(
                                skill_id = %skill_id,
                                "preload_skills: template render failed ({e}); skipping"
                            );
                            continue;
                        }
                    };
                    let content = if let Some(ref model) = skill.model {
                        format!("{rendered}\n\n<!-- skill preferred model: {model} -->")
                    } else {
                        rendered
                    };

                    // Track for post-compaction reinjection (same path as
                    // LoadSkillTool), then inject now as a SkillContext entry.
                    {
                        let mut tracker = self.skill_tracker.write().await;
                        tracker.track(skill_id.to_string(), content.clone(), now);
                    }
                    if let Err(e) = self.inject_skill_context(skill_id, content, now).await {
                        tracing::warn!(skill_id = %skill_id, "preload_skills: failed to inject: {e}");
                        continue;
                    }
                    tracing::info!(skill_id = %skill_id, "preload_skills: injected inline skill at startup");
                    injected.push(skill_id.clone());
                }
                distri_types::stores::ContextExecutionType::Fork => {
                    // Metadata-driven fork-as-subtask: a fork-type skill named in
                    // `load_skills` spawns an isolated child task up-front (no
                    // `load_skill` round-trip) and folds the child's *gist* back
                    // into the parent context. Dispatch lives in the orchestrator
                    // (`fork_skill` → typed `invoke()`), NOT here — context only
                    // resolves the skill and records the result. `fork_skill`
                    // returns an already-boxed future, which is what breaks the
                    // fork_skill → invoke → … → preload_skills recursion cycle.
                    // Best-effort — a child failure is logged, not fatal.
                    let fork = (skill_id.clone(), skill.content.clone(), skill.model.clone());
                    match orchestrator.fork_skill(self, fork).await {
                        Ok(agent_result) => {
                            let gist = crate::agent::invoke::skill_gist(skill_id, &agent_result);
                            if let Err(e) = self.inject_skill_context(skill_id, gist, now).await {
                                tracing::warn!(skill_id = %skill_id, "preload_skills: failed to inject fork gist: {e}");
                                continue;
                            }
                            tracing::info!(skill_id = %skill_id, "preload_skills: forked skill and injected gist at startup");
                            injected.push(skill_id.clone());
                        }
                        Err(e) => {
                            tracing::warn!(skill_id = %skill_id, "preload_skills: fork dispatch failed: {e}");
                        }
                    }
                }
            }
        }

        // PROPER ERROR — not best-effort. If the caller explicitly asked to
        // preload a skill and it did NOT end up in context (not found, render
        // failure, inject failure, fork dispatch failure), fail LOUDLY. The
        // silent-skip version caused the "generate lesson wrote prose into the
        // chat" bug: the recipe never loaded, the agent had no instructions, and
        // it produced wrong output with no signal that anything was missing.
        if injected.len() != skill_ids.len() {
            let missing: Vec<String> = skill_ids
                .iter()
                .filter(|s| !injected.contains(s))
                .cloned()
                .collect();
            return Err(AgentError::Execution(format!(
                "preload_skills: failed to preload {}/{} requested skill(s): {missing:?}. \
                 The run would proceed WITHOUT these recipes — failing instead of \
                 silently producing wrong output. (See warnings above for the per-skill cause.)",
                missing.len(),
                skill_ids.len(),
            )));
        }

        Ok(injected)
    }

    /// Store a CompactionSummary as a scratchpad entry
    pub async fn store_summary_entry(
        &self,
        summary: &distri_types::CompactionSummary,
    ) -> Result<(), AgentError> {
        let orchestrator = self.orchestrator.as_ref().ok_or(AgentError::Execution(
            "Orchestrator not initialized".to_string(),
        ))?;
        let scratchpad_store = orchestrator.stores.scratchpad_store.clone();

        let entry = distri_types::ScratchpadEntry {
            timestamp: chrono::Utc::now().timestamp_millis(),
            entry_type: distri_types::ScratchpadEntryType::Summary(summary.clone()),
            task_id: self.task_id.clone(),
            parent_task_id: self.parent_task_id.clone(),
            entry_kind: Some("summary".to_string()),
        };

        scratchpad_store.add_entry(&self.thread_id, entry).await?;
        Ok(())
    }

    /// Get raw scratchpad entries for the current task
    pub async fn get_scratchpad_entries(
        &self,
    ) -> Result<Vec<distri_types::ScratchpadEntry>, AgentError> {
        let orchestrator = self.orchestrator.as_ref().ok_or(AgentError::Execution(
            "Orchestrator not initialized".to_string(),
        ))?;
        let scratchpad_store = orchestrator.stores.scratchpad_store.clone();
        let entries = scratchpad_store
            .get_entries(&self.thread_id, &self.task_id, None)
            .await
            .unwrap_or_default();
        Ok(entries)
    }

    /// Set agent_id - for context switching in multi-agent scenarios
    pub async fn set_agent_id(&mut self, agent_id: String) {
        self.agent_id = agent_id;
    }

    pub fn get_session_store(
        &self,
    ) -> Result<&Arc<dyn distri_types::stores::SessionStore>, AgentError> {
        self.stores
            .as_ref()
            .and_then(|s| Some(&s.session_store))
            .or_else(|| self.orchestrator.as_ref().map(|o| &o.stores.session_store))
            .ok_or(AgentError::Session("Session store not found".to_string()))
    }
}

#[cfg(test)]
impl ExecutorContext {
    /// Minimal context for unit testing tools in isolation.
    pub fn new_minimal_for_test(stores: distri_stores::InitializedStores) -> Self {
        Self {
            stores: Some(stores),
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod otel_tests {
    use super::*;
    #[test]
    fn otel_agent_span_round_trip() {
        let ctx = ExecutorContext::default();
        assert!(ctx.take_otel_agent_span().is_none(), "initially None");
        let span = tracing::info_span!("test");
        ctx.set_otel_agent_span(span);
        let taken = ctx.take_otel_agent_span();
        assert!(taken.is_some(), "should be Some after set");
        assert!(ctx.take_otel_agent_span().is_none(), "None after take");
    }
}
