//! `invoke_agent` — single LLM-facing tool. Dispatches one sub-agent
//! synchronously and returns its result. Fan-out is achieved by
//! emitting multiple `invoke_agent` tool_calls in one assistant turn
//! — providers that support parallel tool calls (Anthropic, OpenAI,
//! Gemini) execute them concurrently. Matches Claude Code's `Task`
//! tool ergonomics.
//!
//! ## Wire shape — three flat fields
//!
//! ```jsonc
//! { "prompt": "Identify the person in /tmp/img.png", "agent": "distri_runner" }
//! { "prompt": "id is 3", "system": "You are a leaf worker. Write the id and final." }
//! { "prompt": "summarise this PR" }   // dispatches to the default code agent
//! ```
//!
//! - `prompt` — required string. The work for the sub-agent.
//! - `agent` — optional registered agent name. Defaults to the
//!   runtime-resolved code agent (`distri_runner` for Cli/Cloud,
//!   `distri_browser_runner` for Browser).
//! - `system` — optional ad-hoc system prompt. The worker extends
//!   `_adhoc_base.md`'s body (final / load_skill semantics, output
//!   conventions) and the LLM's `system` is appended below it.
//!
//! Mutually exclusive: pass at most one of `agent` / `system`. The
//! orchestrator hard-codes everything else (Join, ExecutorHint,
//! ContextScope, ToolPolicy) — the LLM never thinks about runner
//! choice or context scope.
//!
//! ## Output
//!
//! [`InvocationResult::Scalar`](distri_types::invocation::InvocationResult)
//! — single dispatch, single result. Returned as one `Part::Data`.

use std::sync::Arc;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

use crate::agent::ExecutorContext;
use crate::tools::ExecutorContextTool;
use crate::AgentError;
use distri_types::invocation::{
    AgentRef, ContextScope, ExecutorHint, Invocation, Join, Target, ToolPolicy,
};
use distri_types::{ChildRun, Message};
use distri_types::{Part, RuntimeMode, Tool, ToolCall, ToolContext};

// ── LLM-facing input ──────────────────────────────────────────────────────
//
// Three flat fields. `JsonSchema` is derived so `get_parameters()`
// cannot drift from `Deserialize`. `deny_unknown_fields` rejects any
// hallucinated field (`targets`, `context`, `join`, `executor`, `wait`,
// `message`, …) up front.
//
// Everything the LLM does NOT control is hard-coded below:
//   - `Join::Single` (one tool call → one result; fan-out via parallel
//     tool_calls).
//   - `ExecutorHint::Auto` (orchestrator picks runner from agent
//     constraints + caller runtime).
//   - `ContextScope::Independent` (worker starts with a fresh history;
//     anything it needs from the parent is in `prompt`).
//   - `ToolPolicy::Inherit` (worker inherits parent's external tools).

/// How the parent waits on the dispatched sub-agent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum InvokeMode {
    /// Block until the sub-agent finishes and return its result (default).
    #[default]
    Wait,
    /// Fire-and-forget: the sub-agent runs as a background child task and
    /// this call returns `{ task_ids }` immediately. Manage it with the
    /// supervisor tools (`get_task` / `wait_task` / `cancel_task` /
    /// `list_my_tasks`).
    Background,
}

/// LLM-facing input for `invoke_agent`. Five flat fields; everything
/// else is filled by the orchestrator.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct InvokeAgentInput {
    /// What the sub-agent should do. Required. Plain text — no need
    /// to wrap it in any role/parts/Message structure.
    prompt: String,

    /// Optional registered agent name (e.g. "distri_runner",
    /// "explore"). Omit to dispatch to the default code/runner agent
    /// for the current runtime.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    agent: Option<String>,

    /// Optional ad-hoc system prompt. The worker uses `_adhoc_base.md`'s
    /// body as scaffolding and appends this text below it. Mutually
    /// exclusive with `agent`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    system: Option<String>,

    /// "wait" (default) blocks and returns the sub-agent's result.
    /// "background" detaches: returns `{ task_ids }` immediately so the
    /// parent can keep working and check in with the supervisor tools.
    #[serde(default)]
    mode: InvokeMode,

    /// Optional short label for the sub-agent (a few words, e.g. the lesson
    /// it is writing). Shown to the person watching in place of the agent id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    title: Option<String>,
}

impl InvokeAgentInput {
    fn into_invocation(
        self,
        parent_runtime: &RuntimeMode,
        parent_tool_call_id: &str,
    ) -> Result<Invocation, String> {
        if self.prompt.trim().is_empty() {
            return Err("`prompt` must be a non-empty string".into());
        }

        let agent = match (self.agent, self.system) {
            (Some(_), Some(_)) => {
                return Err(
                    "specify either `agent` (registered agent) OR `system` (ad-hoc worker), not both"
                        .into(),
                );
            }
            (Some(agent_id), None) => AgentRef::named(agent_id),
            (None, Some(system)) => AgentRef::AdHoc {
                system_prompt: system,
                tools: None,
            },
            (None, None) => AgentRef::named(resolve_code_agent(parent_runtime)),
        };

        let target = Target {
            agent,
            message: Message::user(self.prompt, None),
            executor: None,
        };

        let join = match self.mode {
            InvokeMode::Wait => Join::Single,
            InvokeMode::Background => Join::Detached,
        };

        Ok(Invocation {
            targets: vec![target],
            context: ContextScope::Independent,
            join,
            executor: ExecutorHint::Auto,
            tools: ToolPolicy::default(),
            origin: ChildRun {
                parent_tool_call_id: Some(parent_tool_call_id.to_string())
                    .filter(|id| !id.is_empty()),
                title: self
                    .title
                    .map(|t| t.trim().to_string())
                    .filter(|t| !t.is_empty()),
                agent_type: None,
            },
        })
    }
}

/// The invocation a wait-mode `invoke_agent` call asks for, or `None` (a
/// background call, or an input the tool itself refuses with its error). In
/// durable mode such a call runs as a durable child task (T5822).
pub(crate) fn wait_invocation(
    input: &Value,
    parent_runtime: &RuntimeMode,
    tool_call_id: &str,
) -> Option<Invocation> {
    let raw: InvokeAgentInput = serde_json::from_value(input.clone()).ok()?;
    if raw.mode != InvokeMode::Wait {
        return None;
    }
    raw.into_invocation(parent_runtime, tool_call_id).ok()
}

/// Generate the LLM-facing JSON Schema by deriving it from
/// [`InvokeAgentInput`]. Single source of truth — the schema can never
/// drift from the deserializer.
fn invoke_agent_parameters_schema() -> Value {
    let schema = schemars::schema_for!(InvokeAgentInput);
    serde_json::to_value(&schema).unwrap_or_else(|_| {
        // schema_for! always succeeds for a derived schema; the
        // serialise step is infallible for plain JSON. This branch is
        // unreachable; fall back to an empty object so a hypothetical
        // failure doesn't crash the agent loop.
        serde_json::json!({"type": "object"})
    })
}

// ── Agent-access policy ──────────────────────────────────────────────────
//
// These helpers govern WHICH agents an invoking agent is allowed to dispatch
// via `invoke_agent`. They moved here from the deleted `universal_agent`
// module — same semantics, same callers.

/// Built-in agent names that are always available regardless of `sub_agents`
/// config. Seeded by cloud's `seed_default_agents()` on startup.
pub const ALWAYS_AVAILABLE_BUILTINS: &[&str] = &[
    "distri",
    "distri_runner",
    "distri_browser_runner",
    "distri_server_runner",
    // Ad-hoc agent base: invoke_agent with AgentRef::AdHoc resolves here
    // and applies overrides at dispatch time.
    distri_types::invocation::ADHOC_BASE_AGENT,
    "plan",
    "explore",
];

/// Strip the `_system/` namespace prefix if present. Cloud seeds system
/// agents under the bare name (`plan`, `explore`); standalone server seeds
/// the prefixed form. Normalising lets either form match.
pub fn strip_system_prefix(name: &str) -> &str {
    name.strip_prefix("_system/").unwrap_or(name)
}

/// Whether an agent is dispatchable from the calling agent's context.
///
/// Accessible if:
/// - It's in [`ALWAYS_AVAILABLE_BUILTINS`] (either form), OR
/// - The caller's `sub_agents` contains `"*"`, OR
/// - It's explicitly listed in the caller's `sub_agents`.
pub fn is_agent_accessible(agent_name: &str, sub_agents: &[String]) -> bool {
    let stripped = strip_system_prefix(agent_name);
    if ALWAYS_AVAILABLE_BUILTINS.contains(&agent_name)
        || ALWAYS_AVAILABLE_BUILTINS.contains(&stripped)
    {
        return true;
    }
    if sub_agents.iter().any(|sa| sa == "*") {
        return true;
    }
    sub_agents
        .iter()
        .any(|sa| sa == agent_name || sa == stripped || strip_system_prefix(sa) == stripped)
}

/// Resolve the logical "code" alias to the system runner for the caller's
/// environment: web → `distri_browser_runner` (code in the page), cli →
/// `distri_runner` (code on the user's machine), server →
/// `distri_server_runner` (code in the thread's sandbox).
pub fn resolve_code_agent(runtime_mode: &RuntimeMode) -> &'static str {
    match runtime_mode {
        RuntimeMode::Browser => "distri_browser_runner",
        RuntimeMode::Cli => "distri_runner",
        RuntimeMode::Cloud => "distri_server_runner",
    }
}

/// LLM-facing dispatch tool. Takes a typed Invocation, routes it
/// through `AgentOrchestrator::invoke()`, returns the typed
/// `InvocationResult` as JSON.
#[derive(Debug)]
pub struct InvokeAgentTool;

#[async_trait]
impl Tool for InvokeAgentTool {
    fn get_name(&self) -> String {
        "invoke_agent".to_string()
    }

    fn get_description(&self) -> String {
        "Dispatch one sub-agent to do a focused piece of work. Pass \
         `prompt` (required) plus optionally `agent` (a registered \
         agent name) OR `system` (an ad-hoc system prompt for a \
         one-off worker). By default this waits and returns the \
         sub-agent's result; pass `mode: \"background\"` to detach — \
         it returns `{ task_ids }` immediately and you manage the \
         child with get_task / wait_task / cancel_task / \
         list_my_tasks. Pass `title` (a few words) to label the \
         sub-agent for the person watching. To run several sub-tasks in parallel, emit \
         multiple `invoke_agent` tool calls in a single assistant \
         turn — they are executed concurrently."
            .to_string()
    }

    fn get_parameters(&self) -> Value {
        // Schema is derived from `InvokeAgentInput` via schemars — single
        // source of truth, cannot drift from the deserializer. Three
        // flat fields: `prompt` (required), `agent`, `system`.
        invoke_agent_parameters_schema()
    }

    fn needs_executor_context(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        _tool_call: ToolCall,
        _context: Arc<ToolContext>,
    ) -> Result<Vec<Part>, anyhow::Error> {
        anyhow::bail!("InvokeAgentTool requires ExecutorContext")
    }
}

#[async_trait]
impl ExecutorContextTool for InvokeAgentTool {
    async fn execute_with_executor_context(
        &self,
        tool_call: ToolCall,
        context: Arc<ExecutorContext>,
    ) -> Result<Vec<Part>, AgentError> {
        let raw: InvokeAgentInput = serde_json::from_value(tool_call.input.clone())
            .map_err(|e| AgentError::ToolExecution(format!("invoke_agent: invalid input: {e}")))?;
        let invocation = raw
            .into_invocation(&context.runtime_mode, &tool_call.tool_call_id)
            .map_err(|e| AgentError::ToolExecution(format!("invoke_agent: {e}")))?;
        let orch = context.get_orchestrator()?;
        let result = orch.invoke(invocation, context.clone()).await?;
        let json = serde_json::to_value(&result)
            .map_err(|e| AgentError::ToolExecution(format!("serialize result: {e}")))?;
        Ok(vec![Part::Data(json)])
    }
}
