use crate::agent::token_estimator::{EstimationMethod, TokenEstimator};
use distri_types::events::CompactionTier;
use distri_types::{
    Action, ModelSettings, Part, ScratchpadEntry, ScratchpadEntryType, StandardDefinition,
    DEFAULT_CONTEXT_SIZE,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

/// A tool whose call and result carry the user's own word (an approval, an
/// answer). Decided from the resolved tool, never from its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersonTool {
    /// A server tool that waits on a person
    /// ([`distri_types::Tool::waits_on_person`]: `ask_user`, `approval`).
    Server,
    /// A client tool whose definition says it waits on a person
    /// ([`distri_types::ExternalTool::waits_on_person`], e.g. `confirm_plan`).
    DeclaredClient,
}

impl PersonTool {
    /// The storage limits of this tool's calls and results, for a run whose
    /// tool results get `budget`: a server person tool the larger of the
    /// budget and [`distri_types::CompactLimits::PRESERVED_MIN_CHARS`]; a
    /// declared client tool [`distri_types::CompactLimits::CLIENT_PERSON_MAX_CHARS`]
    /// whatever the budget, so what the client returns never pins more.
    pub fn storage_limits(
        self,
        budget: distri_types::CompactLimits,
    ) -> distri_types::CompactLimits {
        use distri_types::CompactLimits;
        match self {
            PersonTool::Server => budget.at_least(CompactLimits::PRESERVED_MIN_CHARS),
            PersonTool::DeclaredClient => {
                CompactLimits::total(CompactLimits::CLIENT_PERSON_MAX_CHARS)
            }
        }
    }
}

/// Whether `tool` is a person tool, and which: a server tool (not external,
/// not MCP) whose `waits_on_person` is set, or a client tool whose definition
/// declares it (`client_waits_on_person`). MCP and integration tools are never
/// one; a client tool that only takes the name `approval` or `ask_user` is not
/// one.
pub fn person_tool(tool: &dyn distri_types::Tool) -> Option<PersonTool> {
    if tool.is_mcp() {
        return None;
    }
    if tool.is_external() {
        tool.client_waits_on_person()
            .map(|_| PersonTool::DeclaredClient)
    } else {
        tool.waits_on_person().map(|_| PersonTool::Server)
    }
}

/// Whether `tool` is a person tool ([`person_tool`]).
pub fn is_person_tool(tool: &dyn distri_types::Tool) -> bool {
    person_tool(tool).is_some()
}

/// The run's person tools ([`person_tool`]) by name, resolved as a call
/// resolves them: the first tool of a name decides, so a server tool keeps
/// its name over a client tool's declaration.
pub fn preserved_tools(tools: &[Arc<dyn distri_types::Tool>]) -> HashMap<String, PersonTool> {
    let mut seen = HashSet::new();
    tools
        .iter()
        .filter(|t| seen.insert(t.get_name()))
        .filter_map(|t| person_tool(t.as_ref()).map(|kind| (t.get_name(), kind)))
        .collect()
}

/// The names of the run's person tools ([`preserved_tools`]). Compaction
/// keeps their calls and results like the task entry (a declared client
/// tool's latest [`CLIENT_PERSON_PINS_MAX_CALLS`]), and storage keeps them
/// whole up to a cap. Only server person tools are exempt from the
/// repeated-call guard ([`crate::agent::tool_repeat_guard::is_exempt`]).
pub fn preserved_tool_names(tools: &[Arc<dyn distri_types::Tool>]) -> HashSet<String> {
    preserved_tools(tools).into_keys().collect()
}

/// Tokens of the model's window kept for the system prompt, tool schemas and
/// skills, outside the scratchpad.
pub const SCRATCHPAD_PROMPT_RESERVE_TOKENS: usize = 16_000;

/// Tokens of the model's window kept for the reply when the model's settings
/// do not name `max_tokens`.
pub const SCRATCHPAD_OUTPUT_RESERVE_TOKENS: usize = 8_192;

/// The scratchpad's token limit for a model with `context_window` tokens: the
/// window less the prompt reserve and the reply (`max_output_tokens`, or
/// [`SCRATCHPAD_OUTPUT_RESERVE_TOKENS`]). The reserve never takes more than
/// half the window, so a small window still leaves the scratchpad half of it.
pub fn scratchpad_token_limit(context_window: u32, max_output_tokens: Option<u32>) -> usize {
    let window = context_window as usize;
    let output = max_output_tokens
        .filter(|&t| t > 0)
        .map(|t| t as usize)
        .unwrap_or(SCRATCHPAD_OUTPUT_RESERVE_TOKENS);
    let reserve = (SCRATCHPAD_PROMPT_RESERVE_TOKENS + output).min(window / 2);
    window - reserve
}

/// The scratchpad limit for a run on `model`: its window from
/// [`ModelSettings::effective_context_size`] (override, then the model
/// catalog, then [`DEFAULT_CONTEXT_SIZE`]). With no model at all, the limit
/// of a [`DEFAULT_CONTEXT_SIZE`] window.
pub fn scratchpad_token_limit_for_model(model: Option<&ModelSettings>) -> usize {
    match model {
        Some(ms) => scratchpad_token_limit(ms.effective_context_size(), ms.inner.max_tokens),
        None => scratchpad_token_limit(DEFAULT_CONTEXT_SIZE, None),
    }
}

/// The scratchpad limit for a run of `agent`: the agent's effective window
/// ([`StandardDefinition::get_effective_context_size`]) and its model's reply size.
pub fn scratchpad_token_limit_for_agent(agent: &StandardDefinition) -> usize {
    scratchpad_token_limit(
        agent.get_effective_context_size(),
        agent.model_settings().and_then(|ms| ms.inner.max_tokens),
    )
}

/// The entries of `before` that compaction did not keep as they were: dropped,
/// or kept only in part ([`preserved_part`]). Compared by content, never by
/// timestamp: a summary or a reduced entry may share one with another entry.
pub fn dropped_entries(
    before: &[ScratchpadEntry],
    kept: &[ScratchpadEntry],
) -> Vec<ScratchpadEntry> {
    let serialize = |e: &ScratchpadEntry| serde_json::to_string(e).unwrap_or_default();
    let kept: HashSet<String> = kept.iter().map(serialize).collect();
    before
        .iter()
        .filter(|e| !kept.contains(&serialize(e)))
        .cloned()
        .collect()
}

/// `preferred`, or the nearest earlier timestamp no entry of `taken` has: a
/// new entry (a Tier 2 summary) never shares a timestamp with another.
pub fn unique_timestamp<'a>(
    preferred: i64,
    taken: impl IntoIterator<Item = &'a ScratchpadEntry>,
) -> i64 {
    let taken: HashSet<i64> = taken.into_iter().map(|e| e.timestamp).collect();
    let mut timestamp = preferred;
    while taken.contains(&timestamp) {
        timestamp -= 1;
    }
    timestamp
}

/// The SkillContext entries of `entries`, one per skill: the latest, in
/// their original order. Older copies of a skill re-injected again are dead
/// weight (7.45k tokens a cycle on staging).
fn latest_skill_contexts(entries: &[ScratchpadEntry]) -> Vec<ScratchpadEntry> {
    let skill_id = |e: &ScratchpadEntry| match &e.entry_type {
        ScratchpadEntryType::SkillContext(skill) => Some(skill.skill_id.clone()),
        _ => None,
    };
    entries
        .iter()
        .enumerate()
        .filter(|(i, e)| {
            skill_id(e).is_some_and(|id| {
                !entries[i + 1..]
                    .iter()
                    .any(|later| skill_id(later).as_deref() == Some(id.as_str()))
            })
        })
        .map(|(_, e)| e.clone())
        .collect()
}

/// One tool result may take up to 1/this of the model's context window in the
/// scratchpad (25%) before it is cut to a preview.
pub const TOOL_RESULT_WINDOW_DIVISOR: usize = 4;

/// The token budget of one stored tool result for a model with
/// `context_window` tokens.
pub fn tool_result_token_budget(context_window: u32) -> usize {
    context_window as usize / TOOL_RESULT_WINDOW_DIVISOR
}

/// [`tool_result_token_budget`] for a run on `model` (its effective window),
/// or for the [`DEFAULT_CONTEXT_SIZE`] window with no model.
pub fn tool_result_token_budget_for_model(model: Option<&ModelSettings>) -> usize {
    tool_result_token_budget(
        model
            .map(|ms| ms.effective_context_size())
            .unwrap_or(DEFAULT_CONTEXT_SIZE),
    )
}

/// [`tool_result_token_budget`] for a run of `agent` (its effective window).
pub fn tool_result_token_budget_for_agent(agent: &StandardDefinition) -> usize {
    tool_result_token_budget(agent.get_effective_context_size())
}

/// The part of `entry` that compaction must keep ([`pinned_parts`] of the
/// entry alone): its calls to and results of the `preserved` tools, and
/// nothing else from the entry (an approval in the same step as a large
/// fetch must not pin the fetch). `None` when the entry has none.
pub fn preserved_part(
    entry: &ScratchpadEntry,
    preserved: &HashMap<String, PersonTool>,
) -> Option<ScratchpadEntry> {
    pinned_parts(&[(0, entry)], preserved, usize::MAX).remove(&0)
}

/// How many declared client person tool calls (a call and its result) a run
/// keeps through compaction, the newest first; older ones compact like any
/// entry. The declaration is the client's claim and the guard does not
/// exempt these tools, so their pins are bounded by count (and each by
/// [`distri_types::CompactLimits::CLIENT_PERSON_MAX_CHARS`]).
pub const CLIENT_PERSON_PINS_MAX_CALLS: usize = 4;

/// Where one call's part sits: the entry, and the part (or plan-step call)
/// in it.
type Slot = (usize, usize);

/// The parts of `entries` (by entry index) that compaction must keep, each
/// entry reduced to them:
///
/// - A call's kind comes from its tool name in `preserved` (calls are the
///   model's: a `ToolCall` part or a plan step's call). A result is pinned
///   only in the same entry as its call (the engine writes a step's calls
///   and results together, inline and on a durable fold), or in a checked
///   client answer entry ([`CLIENT_ANSWER_ENTRY_KIND`]) after its call, and
///   always under the call's name: the name and id a client puts on a result decide nothing (a
///   result labelled `ask_user` is not a server answer, and a result sent
///   later reusing a call's id is not that call's answer).
/// - Per call id, only the newest copy of the call (a plan step's call and
///   the step's `ToolCall` part are the same input) and the newest result
///   are kept: a reused id takes one slot and one copy.
/// - Every server person tool call is kept; of the declared client tool
///   calls, the newest `max_declared`.
/// - A declared call's input and result share one budget of
///   [`distri_types::CompactLimits::CLIENT_PERSON_MAX_CHARS`]: the input
///   first, the rest to the result (inline files replaced). Applied here, at
///   pin time, so an entry stored before the tool was declared never pins
///   more.
pub fn pinned_parts(
    entries: &[(usize, &ScratchpadEntry)],
    preserved: &HashMap<String, PersonTool>,
    max_declared: usize,
) -> BTreeMap<usize, ScratchpadEntry> {
    use distri_types::{cap_json_chars, cap_parts_total, CompactLimits};
    if preserved.is_empty() {
        return BTreeMap::new();
    }
    let cap = CompactLimits::CLIENT_PERSON_MAX_CHARS;

    let kind_of_tool = |name: &str| preserved.get(name).copied();
    // The calls the model made in one execution entry: id -> tool name. The
    // engine writes a step's calls and their results in one entry (inline
    // and on a durable fold), so a result counts only next to its call.
    fn entry_calls(parts: &[Part]) -> HashMap<String, String> {
        parts
            .iter()
            .filter_map(|p| match p {
                Part::ToolCall(c) => Some((c.tool_call_id.clone(), c.tool_name.clone())),
                _ => None,
            })
            .collect()
    }

    // Calls by id with where they first appear, for the checked client
    // answers stored apart from their call ([`CLIENT_ANSWER_ENTRY_KIND`]).
    let mut first_call: HashMap<&str, (usize, &str)> = HashMap::new();
    for (position, (_, entry)) in entries.iter().enumerate() {
        let calls: Vec<&distri_types::ToolCall> = match &entry.entry_type {
            ScratchpadEntryType::Execution(exec) => exec
                .execution_result
                .parts
                .iter()
                .filter_map(|p| match p {
                    Part::ToolCall(c) => Some(c),
                    _ => None,
                })
                .collect(),
            ScratchpadEntryType::PlanStep(step) => match &step.action {
                Action::ToolCalls { tool_calls } => tool_calls.iter().collect(),
                _ => vec![],
            },
            _ => vec![],
        };
        for c in calls {
            first_call
                .entry(c.tool_call_id.as_str())
                .or_insert((position, c.tool_name.as_str()));
        }
    }
    // The call a result answers: in its own entry; for a checked client
    // answer, also a call made before it.
    let call_of = |position: usize,
                   entry: &ScratchpadEntry,
                   calls_here: &HashMap<String, String>,
                   id: &str|
     -> Option<String> {
        calls_here.get(id).cloned().or_else(|| {
            (entry.entry_kind.as_deref() == Some(CLIENT_ANSWER_ENTRY_KIND))
                .then(|| first_call.get(id))
                .flatten()
                .filter(|(at, _)| *at < position)
                .map(|(_, name)| name.to_string())
        })
    };

    // Newest first: pick the call and result copies to keep.
    let mut kept_call: HashMap<&str, Slot> = HashMap::new();
    let mut kept_result: HashMap<&str, Slot> = HashMap::new();
    let admit = |id: &str, kind: PersonTool, declared: &mut Vec<String>| -> bool {
        match kind {
            PersonTool::Server => true,
            PersonTool::DeclaredClient => {
                if declared.iter().any(|d| d == id) {
                    true
                } else if declared.len() < max_declared {
                    declared.push(id.to_string());
                    true
                } else {
                    false
                }
            }
        }
    };
    let mut declared_ids: Vec<String> = Vec::new();
    for (position, (_, entry)) in entries.iter().enumerate().rev() {
        match &entry.entry_type {
            ScratchpadEntryType::Execution(exec) => {
                let calls_here = entry_calls(&exec.execution_result.parts);
                for (i, part) in exec.execution_result.parts.iter().enumerate().rev() {
                    let (id, kind, is_call) = match part {
                        Part::ToolCall(c) => {
                            (c.tool_call_id.as_str(), kind_of_tool(&c.tool_name), true)
                        }
                        Part::ToolResult(r) => (
                            r.tool_call_id.as_str(),
                            call_of(position, entry, &calls_here, &r.tool_call_id)
                                .and_then(|name| kind_of_tool(&name)),
                            false,
                        ),
                        _ => continue,
                    };
                    let Some(kind) = kind else { continue };
                    let slots = if is_call {
                        &mut kept_call
                    } else {
                        &mut kept_result
                    };
                    if !slots.contains_key(id) && admit(id, kind, &mut declared_ids) {
                        slots.insert(id, (position, i));
                    }
                }
            }
            ScratchpadEntryType::PlanStep(step) => {
                if let Action::ToolCalls { tool_calls } = &step.action {
                    for (i, c) in tool_calls.iter().enumerate().rev() {
                        let id = c.tool_call_id.as_str();
                        let Some(kind) = kind_of_tool(&c.tool_name) else {
                            continue;
                        };
                        if !kept_call.contains_key(id) && admit(id, kind, &mut declared_ids) {
                            kept_call.insert(id, (position, i));
                        }
                    }
                }
            }
            _ => {}
        }
    }

    // A declared call's budget: what its kept input leaves for its result.
    let mut result_budget: HashMap<String, usize> = HashMap::new();
    let input_of = |slot: Slot| -> Option<&serde_json::Value> {
        let (_, entry) = entries[slot.0];
        match &entry.entry_type {
            ScratchpadEntryType::Execution(exec) => match exec.execution_result.parts.get(slot.1) {
                Some(Part::ToolCall(c)) => Some(&c.input),
                _ => None,
            },
            ScratchpadEntryType::PlanStep(step) => match &step.action {
                Action::ToolCalls { tool_calls } => tool_calls.get(slot.1).map(|c| &c.input),
                _ => None,
            },
            _ => None,
        }
    };
    for id in &declared_ids {
        let used = kept_call
            .get(id.as_str())
            .and_then(|slot| input_of(*slot))
            .map(|input| {
                serde_json::to_string(&cap_json_chars(input, cap))
                    .map(|s| s.chars().count())
                    .unwrap_or(cap)
            })
            .unwrap_or(0);
        result_budget.insert(id.clone(), cap.saturating_sub(used));
    }
    let is_declared = |id: &str| result_budget.contains_key(id);

    // Reduce each entry to its kept parts.
    let calls: HashSet<Slot> = kept_call.values().copied().collect();
    let results: HashSet<Slot> = kept_result.values().copied().collect();
    let mut pins = BTreeMap::new();
    for (position, (index, entry)) in entries.iter().enumerate() {
        let mut reduced = (*entry).clone();
        let keep = match &mut reduced.entry_type {
            ScratchpadEntryType::Execution(exec) => {
                let before = exec.execution_result.parts.len();
                let parts = std::mem::take(&mut exec.execution_result.parts);
                let calls_here = entry_calls(&parts);
                for (i, part) in parts.into_iter().enumerate() {
                    match part {
                        Part::ToolCall(mut c) if calls.contains(&(position, i)) => {
                            if is_declared(&c.tool_call_id) {
                                c.input = cap_json_chars(&c.input, cap);
                            }
                            exec.execution_result.parts.push(Part::ToolCall(c));
                        }
                        Part::ToolResult(mut r) if results.contains(&(position, i)) => {
                            if let Some(name) =
                                call_of(position, entry, &calls_here, &r.tool_call_id)
                            {
                                r.tool_name = name;
                            }
                            if let Some(budget) = result_budget.get(&r.tool_call_id) {
                                r.parts = cap_parts_total(&r.parts, *budget);
                            }
                            exec.execution_result.parts.push(Part::ToolResult(r));
                        }
                        _ => {}
                    }
                }
                if exec.execution_result.parts.len() < before {
                    exec.execution_result.reason = None;
                }
                !exec.execution_result.parts.is_empty()
            }
            ScratchpadEntryType::PlanStep(step) => match &mut step.action {
                Action::ToolCalls { tool_calls } => {
                    let before = tool_calls.len();
                    let all = std::mem::take(tool_calls);
                    for (i, mut c) in all.into_iter().enumerate() {
                        if calls.contains(&(position, i)) {
                            if is_declared(&c.tool_call_id) {
                                c.input = cap_json_chars(&c.input, cap);
                            }
                            tool_calls.push(c);
                        }
                    }
                    if tool_calls.len() < before {
                        step.thought = None;
                    }
                    !tool_calls.is_empty()
                }
                Action::Code { .. } => false,
            },
            _ => false,
        };
        if keep {
            pins.insert(*index, reduced);
        }
    }
    pins
}

/// The `entry_kind` of an entry holding checked client answers
/// ([`crate::agent::ExecutorContext::store_client_tool_results`]): each
/// result in it answers a call the model made earlier in the task that had no
/// result yet. Compaction pairs these with their call; any other result
/// counts only next to its call.
pub const CLIENT_ANSWER_ENTRY_KIND: &str = "client_answer";

/// The open calls in `entries`: calls the model made (`ToolCall` parts and
/// plan-step calls) with no result for their id yet, by id -> tool name.
pub fn open_calls(entries: &[ScratchpadEntry]) -> HashMap<String, String> {
    let mut calls: HashMap<String, String> = HashMap::new();
    let mut answered: HashSet<String> = HashSet::new();
    for entry in entries {
        match &entry.entry_type {
            ScratchpadEntryType::Execution(exec) => {
                for part in &exec.execution_result.parts {
                    match part {
                        Part::ToolCall(c) => {
                            calls.insert(c.tool_call_id.clone(), c.tool_name.clone());
                        }
                        Part::ToolResult(r) => {
                            answered.insert(r.tool_call_id.clone());
                        }
                        _ => {}
                    }
                }
            }
            ScratchpadEntryType::PlanStep(step) => {
                if let Action::ToolCalls { tool_calls } = &step.action {
                    for c in tool_calls {
                        calls.insert(c.tool_call_id.clone(), c.tool_name.clone());
                    }
                }
            }
            _ => {}
        }
    }
    calls.retain(|id, _| !answered.contains(id));
    calls
}

/// Configuration for context size management
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextSizeConfig {
    /// Maximum number of tokens allowed in the formatted scratchpad
    pub max_tokens: usize,
    /// Token estimation method to use
    pub estimation_method: EstimationMethod,
    /// Minimum number of entries to keep (including user task)
    pub min_entries: usize,
    /// Whether to preserve the user task entry at the top
    pub preserve_user_task: bool,
    /// Usage ratio threshold to trigger Tier 1 (mechanical) compaction (default: 0.6)
    pub trim_threshold: f64,
    /// Usage ratio threshold to trigger Tier 2 (semantic) compaction (default: 0.8)
    pub summarize_threshold: f64,
    /// Usage ratio threshold to trigger Tier 3 (emergency reset) (default: 0.95)
    pub reset_threshold: f64,
    /// Target usage ratio after compaction (default: 0.4)
    pub post_compaction_target: f64,
    /// Maximum tokens for re-injected skill content (default: 25_000)
    pub max_skill_reinjection_tokens: usize,
    /// Maximum tokens for the Tier 2 summary output (default: 2_000)
    pub max_summary_tokens: usize,
    /// Model to use for Tier 2 summarization (None = use agent's model)
    pub summary_model: Option<String>,
}

impl Default for ContextSizeConfig {
    fn default() -> Self {
        Self {
            // The limit for a model of unknown window; a run sizes it from
            // its own model (`scratchpad_token_limit_for_agent`).
            max_tokens: scratchpad_token_limit(DEFAULT_CONTEXT_SIZE, None),
            estimation_method: EstimationMethod::Max,
            min_entries: 3, // User task + at least 2 entries for context
            preserve_user_task: true,
            trim_threshold: 0.6,
            summarize_threshold: 0.8,
            reset_threshold: 0.95,
            post_compaction_target: 0.4,
            max_skill_reinjection_tokens: 25_000,
            max_summary_tokens: 2_000,
            summary_model: None,
        }
    }
}

/// Result of a compaction evaluation
#[derive(Debug, Clone)]
pub struct CompactionResult {
    /// Which tier was applied, if any
    pub tier: Option<CompactionTier>,
    /// Token count before compaction
    pub tokens_before: usize,
    /// Token count after compaction
    pub tokens_after: usize,
    /// Number of entries affected
    pub entries_affected: usize,
    /// The compacted entries
    pub entries: Vec<ScratchpadEntry>,
    /// Usage ratio that triggered compaction
    pub usage_ratio: f64,
}

/// Manages context size by trimming scratchpad entries based on token count
#[derive(Debug)]
pub struct ContextSizeManager {
    config: ContextSizeConfig,
    /// The run's person tools ([`preserved_tools`]) and their kind; their
    /// calls and results survive every tier (a declared client tool's latest
    /// [`CLIENT_PERSON_PINS_MAX_CALLS`]).
    preserved_tools: HashMap<String, PersonTool>,
}
impl Default for ContextSizeManager {
    fn default() -> Self {
        Self::new(ContextSizeConfig::default())
    }
}

impl ContextSizeManager {
    pub fn new(config: ContextSizeConfig) -> Self {
        Self {
            config,
            preserved_tools: HashMap::new(),
        }
    }

    pub fn with_max_tokens(max_tokens: usize) -> Self {
        Self::new(ContextSizeConfig {
            max_tokens,
            ..Default::default()
        })
    }

    /// Keep the calls and results of these tools (the run's
    /// [`preserved_tools`]) through every tier.
    pub fn with_preserved_tools(mut self, preserved_tools: HashMap<String, PersonTool>) -> Self {
        self.preserved_tools = preserved_tools;
        self
    }

    /// The pinned part of each of `rest` (by index): [`pinned_parts`], with
    /// the latest [`CLIENT_PERSON_PINS_MAX_CALLS`] declared client tool
    /// calls. An older declared call is not pinned; its entry is trimmed like
    /// any other.
    fn pins(&self, rest: &[(usize, &ScratchpadEntry)]) -> BTreeMap<usize, ScratchpadEntry> {
        pinned_parts(rest, &self.preserved_tools, CLIENT_PERSON_PINS_MAX_CALLS)
    }

    /// Trim scratchpad entries to fit within token limits.
    /// Always keeps the user task at the top if present, every skill context
    /// entry, and the preserved part ([`preserved_part`]) of every entry.
    pub fn trim_scratchpad_entries(&self, entries: &[ScratchpadEntry]) -> Vec<ScratchpadEntry> {
        if entries.is_empty() {
            return Vec::new();
        }

        // Find the user task entry (should be first, but let's be safe)
        let mut user_task_entry = None;
        // One entry per skill, the latest.
        let skill_context_entries = latest_skill_contexts(entries);
        // Everything else, with its place in `entries` so the kept ones go
        // back in their original order.
        let mut other_entries: Vec<(usize, &ScratchpadEntry)> = Vec::new();

        for (index, entry) in entries.iter().enumerate() {
            match &entry.entry_type {
                ScratchpadEntryType::Task(_) if self.config.preserve_user_task => {
                    if user_task_entry.is_none() {
                        user_task_entry = Some(entry.clone());
                    }
                }
                ScratchpadEntryType::SkillContext(_) => {}
                _ => {
                    other_entries.push((index, entry));
                }
            }
        }

        // Start with user task if we want to preserve it
        let mut result = Vec::new();
        if let Some(task_entry) = &user_task_entry {
            result.push(task_entry.clone());
        }
        // Always preserve skill context entries
        result.extend(skill_context_entries);

        // If we have very few entries, just return them all
        if other_entries.len() <= self.config.min_entries {
            result.extend(other_entries.into_iter().map(|(_, e)| e.clone()));
            return result;
        }

        // The preserved part of every entry (a person tool's call or result)
        // is always kept, like the task; the rest of the entry only as room
        // allows.
        let mut kept: BTreeMap<usize, ScratchpadEntry> = self.pins(&other_entries);

        // Calculate current token count
        let mut current_tokens = self.estimate_scratchpad_tokens(&result)
            + kept
                .values()
                .map(|e| self.estimate_entry_tokens(e))
                .sum::<usize>();

        // Always include at least min_entries (minus user task if present)
        let min_threshold = if user_task_entry.is_some() {
            self.config.min_entries.saturating_sub(1)
        } else {
            self.config.min_entries
        };

        // Add whole entries from most recent backwards until we hit the token limit
        let mut included = 0;
        for (index, entry) in other_entries.into_iter().rev() {
            let whole = self.estimate_entry_tokens(entry);
            let already = kept
                .get(&index)
                .map(|part| self.estimate_entry_tokens(part))
                .unwrap_or(0);
            let entry_tokens = whole.saturating_sub(already);
            if current_tokens + entry_tokens <= self.config.max_tokens || included < min_threshold {
                kept.insert(index, entry.clone());
                current_tokens += entry_tokens;
                included += 1;
            } else {
                // We've hit our token limit and have minimum entries
                break;
            }
        }

        // Back to chronological order
        result.extend(kept.into_values());

        result
    }

    /// Estimate token count for a scratchpad entry
    fn estimate_entry_tokens(&self, entry: &ScratchpadEntry) -> usize {
        let entry_text = self.format_entries_for_estimation(&[entry.clone()]);
        self.estimate_text_tokens(&entry_text)
    }

    /// Estimate token count for a collection of scratchpad entries
    pub fn estimate_scratchpad_tokens(&self, entries: &[ScratchpadEntry]) -> usize {
        let formatted_text = self.format_entries_for_estimation(entries);
        self.estimate_text_tokens(&formatted_text)
    }

    /// Estimate tokens for text using the configured method
    fn estimate_text_tokens(&self, text: &str) -> usize {
        TokenEstimator::estimate_tokens(text, self.config.estimation_method.clone())
            .map(|est| est.estimated_tokens)
            .unwrap_or(0)
    }

    /// Format entries for token estimation using existing scratchpad formatting
    fn format_entries_for_estimation(&self, entries: &[ScratchpadEntry]) -> String {
        // Use the existing scratchpad formatting logic instead of duplicating it
        crate::agent::strategy::planning::scratchpad::format_scratchpad_with_task_filter(
            entries, None, None,
        )
    }

    /// Validate that messages don't exceed context size limit
    pub fn validate_context_size(
        &self,
        messages: &[crate::types::Message],
        context_limit: u32,
    ) -> Result<(), crate::AgentError> {
        tracing::debug!(
            "🔍 Starting token estimation for {} messages",
            messages.len()
        );
        let mut total_tokens = 0;

        // Estimate tokens for each message
        for (i, message) in messages.iter().enumerate() {
            tracing::debug!(
                "📝 Processing message {}/{}: {} parts",
                i + 1,
                messages.len(),
                message.parts.len()
            );
            let message_tokens = self.estimate_message_tokens(message);
            total_tokens += message_tokens;
            tracing::debug!(
                "📊 Message {} tokens: {} (total so far: {})",
                i + 1,
                message_tokens,
                total_tokens
            );
        }

        tracing::debug!("🏁 Token estimation complete");

        tracing::debug!(
            "🔢 Token count estimate: {} tokens (context limit: {})",
            total_tokens,
            context_limit
        );

        if total_tokens > context_limit as usize {
            let err = format!(
                "Context size exceeded: {} tokens > {} limit. Consider reducing message history or using artifacts.",
                total_tokens,
                context_limit
            );
            tracing::warn!("{err}");
            // return Err(crate::AgentError::LLMError(err));
        }

        Ok(())
    }

    /// Estimate tokens for a single Message
    fn estimate_message_tokens(&self, message: &crate::types::Message) -> usize {
        let mut total_tokens = 0;

        // Add tokens for message text content
        for part in &message.parts {
            match part {
                crate::types::Part::Text(text) => {
                    let estimate = TokenEstimator::estimate_tokens(
                        text,
                        self.config.estimation_method.clone(),
                    );
                    if let Ok(estimate) = estimate {
                        total_tokens += estimate.estimated_tokens;
                    }
                }
                crate::types::Part::ToolCall(tool_call) => {
                    // Estimate tokens for tool call name and input
                    let tool_call_text = format!(
                        "{}: {}",
                        tool_call.tool_name,
                        serde_json::to_string(&tool_call.input).unwrap_or_default()
                    );
                    let estimate = TokenEstimator::estimate_tokens(
                        &tool_call_text,
                        self.config.estimation_method.clone(),
                    );
                    if let Ok(estimate) = estimate {
                        total_tokens += estimate.estimated_tokens;
                    }
                }
                crate::types::Part::ToolResult(tool_result) => {
                    // Estimate tokens for tool result
                    let result_text = serde_json::to_string(tool_result).unwrap_or_default();
                    let estimate = TokenEstimator::estimate_tokens(
                        &result_text,
                        self.config.estimation_method.clone(),
                    );
                    if let Ok(estimate) = estimate {
                        total_tokens += estimate.estimated_tokens;
                    }
                }
                crate::types::Part::Image(_) => {
                    // Images are roughly equivalent to ~170 tokens for vision models
                    total_tokens += 170;
                }
                crate::types::Part::File(_) => {
                    total_tokens += 170;
                }
                crate::types::Part::Data(value) => {
                    let data_text = serde_json::to_string(value).unwrap_or_default();
                    let estimate = TokenEstimator::estimate_tokens(
                        &data_text,
                        self.config.estimation_method.clone(),
                    );
                    if let Ok(estimate) = estimate {
                        total_tokens += estimate.estimated_tokens;
                    }
                }
                crate::types::Part::Artifact(metadata) => {
                    // Artifact references are small, just the metadata
                    let metadata_text = format!(
                        "Artifact: {} ({})",
                        metadata.file_id,
                        metadata.content_type.as_deref().unwrap_or("unknown")
                    );
                    let estimate = TokenEstimator::estimate_tokens(
                        &metadata_text,
                        self.config.estimation_method.clone(),
                    );
                    if let Ok(estimate) = estimate {
                        total_tokens += estimate.estimated_tokens;
                    }
                }
                crate::types::Part::ResourceLink(link) => {
                    let link_text = format!("{} {}", link.uri, link.text.as_deref().unwrap_or(""));
                    let estimate = TokenEstimator::estimate_tokens(
                        &link_text,
                        self.config.estimation_method.clone(),
                    );
                    if let Ok(estimate) = estimate {
                        total_tokens += estimate.estimated_tokens;
                    }
                }
            }
        }

        total_tokens
    }

    /// Evaluate whether compaction is needed and apply the appropriate tier.
    ///
    /// Returns a `CompactionResult` describing what happened:
    /// - `tier: None` means no compaction was needed
    /// - `tier: Some(Trim)` means mechanical compaction was applied
    /// - `tier: Some(Summarize)` means semantic compaction is recommended
    ///   (caller must perform LLM summarization and replace entries)
    /// - `tier: Some(Reset)` means emergency — only essentials preserved
    pub fn evaluate_and_compact(&self, entries: &[ScratchpadEntry]) -> CompactionResult {
        let tokens_before = self.estimate_scratchpad_tokens(entries);
        let usage_ratio = if self.config.max_tokens > 0 {
            tokens_before as f64 / self.config.max_tokens as f64
        } else {
            0.0
        };

        // No compaction needed
        if usage_ratio < self.config.trim_threshold {
            return CompactionResult {
                tier: None,
                tokens_before,
                tokens_after: tokens_before,
                entries_affected: 0,
                entries: entries.to_vec(),
                usage_ratio,
            };
        }

        // Tier 3: Emergency reset — keep only task + last 2 entries
        if usage_ratio >= self.config.reset_threshold {
            let trimmed = self.emergency_reset(entries);
            let tokens_after = self.estimate_scratchpad_tokens(&trimmed);
            let entries_affected = entries.len().saturating_sub(trimmed.len());
            return CompactionResult {
                tier: Some(CompactionTier::Reset),
                tokens_before,
                tokens_after,
                entries_affected,
                entries: trimmed,
                usage_ratio,
            };
        }

        // Tier 2: Semantic compaction recommended (>= summarize_threshold)
        // We return the mechanically trimmed entries but signal that LLM summarization
        // should be performed by the caller.
        if usage_ratio >= self.config.summarize_threshold {
            let trimmed = self.trim_scratchpad_entries(entries);
            let tokens_after = self.estimate_scratchpad_tokens(&trimmed);
            let entries_affected = entries.len().saturating_sub(trimmed.len());
            return CompactionResult {
                tier: Some(CompactionTier::Summarize),
                tokens_before,
                tokens_after,
                entries_affected,
                entries: trimmed,
                usage_ratio,
            };
        }

        // Tier 1: Mechanical trim
        let trimmed = self.trim_scratchpad_entries(entries);
        let tokens_after = self.estimate_scratchpad_tokens(&trimmed);
        let entries_affected = entries.len().saturating_sub(trimmed.len());
        CompactionResult {
            tier: Some(CompactionTier::Trim),
            tokens_before,
            tokens_after,
            entries_affected,
            entries: trimmed,
            usage_ratio,
        }
    }

    /// Emergency reset: keep only user task + skill context + the last 2
    /// other entries + the preserved part ([`preserved_part`]) of the rest
    fn emergency_reset(&self, entries: &[ScratchpadEntry]) -> Vec<ScratchpadEntry> {
        let mut result = Vec::new();

        // Preserve user task
        if self.config.preserve_user_task {
            if let Some(task) = entries
                .iter()
                .find(|e| matches!(e.entry_type, ScratchpadEntryType::Task(_)))
            {
                result.push(task.clone());
            }
        }

        // Preserve skill context entries, one per skill
        result.extend(latest_skill_contexts(entries));

        // Of the rest, keep the last 2 whole and the preserved part of the
        // others, in their original order.
        let rest: Vec<(usize, &ScratchpadEntry)> = entries
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                !matches!(
                    e.entry_type,
                    ScratchpadEntryType::Task(_) | ScratchpadEntryType::SkillContext(_)
                )
            })
            .collect();
        let last_two: Vec<usize> = rest.iter().rev().take(2).map(|(i, _)| *i).collect();
        let pins = self.pins(&rest);
        for (index, entry) in rest {
            if last_two.contains(&index) {
                result.push(entry.clone());
            } else if let Some(part) = pins.get(&index) {
                result.push(part.clone());
            }
        }

        result
    }

    /// Get current configuration
    pub fn config(&self) -> &ContextSizeConfig {
        &self.config
    }

    /// Update maximum token limit
    pub fn set_max_tokens(&mut self, max_tokens: usize) {
        self.config.max_tokens = max_tokens;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use distri_types::{ExecutionHistoryEntry, ExecutionResult, ExecutionStatus, Part};

    fn create_test_task_entry() -> ScratchpadEntry {
        ScratchpadEntry {
            timestamp: 1,
            entry_type: ScratchpadEntryType::Task(vec![Part::Text(
                "Find information about the Singapore Cabinet".to_string(),
            )]),
            task_id: "task_1".to_string(),
            parent_task_id: None,
            entry_kind: Some("task".to_string()),
        }
    }

    fn create_test_execution_entry(timestamp: i64, task_id: &str) -> ScratchpadEntry {
        let result = ExecutionResult {
            step_id: format!("step_{}", timestamp),
            parts: vec![Part::Text("Found 10 cabinet ministers".to_string())],
            status: ExecutionStatus::Success,
            reason: None,
            timestamp,
        };

        let exec_entry = ExecutionHistoryEntry {
            task_id: task_id.to_string(),
            thread_id: "thread_1".to_string(),
            run_id: "run_1".to_string(),
            execution_result: result,
            stored_at: timestamp,
        };

        ScratchpadEntry {
            timestamp,
            entry_type: ScratchpadEntryType::Execution(exec_entry),
            task_id: task_id.to_string(),
            parent_task_id: None,
            entry_kind: Some("execution".to_string()),
        }
    }

    #[test]
    fn test_preserves_user_task() {
        let manager = ContextSizeManager::new(ContextSizeConfig::default());

        let entries = vec![
            create_test_task_entry(),
            create_test_execution_entry(2, "task_1"),
            create_test_execution_entry(3, "task_1"),
        ];

        let trimmed = manager.trim_scratchpad_entries(&entries);

        // Should preserve user task at the top
        assert!(!trimmed.is_empty());
        matches!(trimmed[0].entry_type, ScratchpadEntryType::Task(_));
    }

    #[test]
    fn test_respects_min_entries() {
        let config = ContextSizeConfig {
            max_tokens: 1, // Very low limit
            min_entries: 2,
            ..Default::default()
        };
        let manager = ContextSizeManager::new(config);

        let entries = vec![
            create_test_task_entry(),
            create_test_execution_entry(2, "task_1"),
            create_test_execution_entry(3, "task_1"),
        ];

        let trimmed = manager.trim_scratchpad_entries(&entries);

        // Should keep at least min_entries despite token limit
        assert!(trimmed.len() >= 2);
    }

    #[test]
    fn test_trims_older_entries_first() {
        let config = ContextSizeConfig {
            max_tokens: 500, // Moderate limit
            min_entries: 1,
            ..Default::default()
        };
        let manager = ContextSizeManager::new(config);

        let entries = vec![
            create_test_task_entry(),
            create_test_execution_entry(2, "task_1"), // Older
            create_test_execution_entry(3, "task_1"), // Newer
            create_test_execution_entry(4, "task_1"), // Newest
        ];

        let trimmed = manager.trim_scratchpad_entries(&entries);

        // Should include user task and most recent entries
        assert!(trimmed.len() >= 2);
        matches!(trimmed[0].entry_type, ScratchpadEntryType::Task(_));

        // Check that we kept more recent entries
        if trimmed.len() > 2 {
            assert!(trimmed.last().unwrap().timestamp >= 3);
        }
    }

    #[test]
    fn test_token_estimation() {
        let manager = ContextSizeManager::default();
        let entry = create_test_task_entry();

        let tokens = manager.estimate_entry_tokens(&entry);
        assert!(tokens > 0);
    }

    /// Helper: create many execution entries to inflate token count
    fn create_large_execution_entry(timestamp: i64, task_id: &str) -> ScratchpadEntry {
        let large_text = "x".repeat(500); // ~125 tokens at 4 chars/token
        let result = ExecutionResult {
            step_id: format!("step_{}", timestamp),
            parts: vec![Part::Text(large_text)],
            status: ExecutionStatus::Success,
            reason: None,
            timestamp,
        };
        let exec_entry = ExecutionHistoryEntry {
            task_id: task_id.to_string(),
            thread_id: "thread_1".to_string(),
            run_id: "run_1".to_string(),
            execution_result: result,
            stored_at: timestamp,
        };
        ScratchpadEntry {
            timestamp,
            entry_type: ScratchpadEntryType::Execution(exec_entry),
            task_id: task_id.to_string(),
            parent_task_id: None,
            entry_kind: Some("execution".to_string()),
        }
    }

    #[test]
    fn test_no_compaction_when_under_threshold() {
        // Large budget so entries fit comfortably
        let config = ContextSizeConfig {
            max_tokens: 100_000,
            ..Default::default()
        };
        let manager = ContextSizeManager::new(config);

        let entries = vec![
            create_test_task_entry(),
            create_test_execution_entry(2, "task_1"),
            create_test_execution_entry(3, "task_1"),
        ];

        let result = manager.evaluate_and_compact(&entries);
        assert!(result.tier.is_none(), "Expected no compaction");
        assert_eq!(result.entries.len(), entries.len());
        assert_eq!(result.entries_affected, 0);
    }

    #[test]
    fn test_tier1_trim_when_above_trim_threshold() {
        // First measure how big our entries are, then set max_tokens so usage is between 0.6-0.8
        let manager_measure = ContextSizeManager::new(ContextSizeConfig {
            max_tokens: 100_000,
            ..Default::default()
        });

        let entries: Vec<_> = std::iter::once(create_test_task_entry())
            .chain((2..=10).map(|i| create_large_execution_entry(i, "task_1")))
            .collect();

        let total_tokens = manager_measure.estimate_scratchpad_tokens(&entries);

        // Set max_tokens so usage_ratio is ~0.7 (between trim 0.6 and summarize 0.8)
        let max_tokens = (total_tokens as f64 / 0.7) as usize;
        let config = ContextSizeConfig {
            max_tokens,
            ..Default::default()
        };
        let manager = ContextSizeManager::new(config);

        let result = manager.evaluate_and_compact(&entries);
        assert!(
            matches!(result.tier, Some(CompactionTier::Trim)),
            "Expected Tier 1 Trim, got {:?}",
            result.tier
        );
        assert!(result.entries.len() <= entries.len());
    }

    #[test]
    fn test_tier2_summarize_when_above_summarize_threshold() {
        let manager_measure = ContextSizeManager::new(ContextSizeConfig {
            max_tokens: 100_000,
            ..Default::default()
        });

        let entries: Vec<_> = std::iter::once(create_test_task_entry())
            .chain((2..=10).map(|i| create_large_execution_entry(i, "task_1")))
            .collect();

        let total_tokens = manager_measure.estimate_scratchpad_tokens(&entries);

        // Set max_tokens so usage_ratio is ~0.85 (between summarize 0.8 and reset 0.95)
        let max_tokens = (total_tokens as f64 / 0.85) as usize;
        let config = ContextSizeConfig {
            max_tokens,
            ..Default::default()
        };
        let manager = ContextSizeManager::new(config);

        let result = manager.evaluate_and_compact(&entries);
        assert!(
            matches!(result.tier, Some(CompactionTier::Summarize)),
            "Expected Tier 2 Summarize, got {:?}",
            result.tier
        );
    }

    #[test]
    fn test_tier3_reset_when_above_reset_threshold() {
        let manager_measure = ContextSizeManager::new(ContextSizeConfig {
            max_tokens: 100_000,
            ..Default::default()
        });

        let entries: Vec<_> = std::iter::once(create_test_task_entry())
            .chain((2..=10).map(|i| create_large_execution_entry(i, "task_1")))
            .collect();

        let total_tokens = manager_measure.estimate_scratchpad_tokens(&entries);

        // Set max_tokens so usage_ratio is ~0.97 (above reset 0.95)
        let max_tokens = (total_tokens as f64 / 0.97) as usize;
        let config = ContextSizeConfig {
            max_tokens,
            ..Default::default()
        };
        let manager = ContextSizeManager::new(config);

        let result = manager.evaluate_and_compact(&entries);
        assert!(
            matches!(result.tier, Some(CompactionTier::Reset)),
            "Expected Tier 3 Reset, got {:?}",
            result.tier
        );
        // Reset keeps task + last 2 entries
        assert!(result.entries.len() <= 3);
        assert!(matches!(
            result.entries[0].entry_type,
            ScratchpadEntryType::Task(_)
        ));
    }

    #[test]
    fn test_emergency_reset_preserves_task_and_last_entries() {
        let config = ContextSizeConfig {
            max_tokens: 10, // Extremely low — guarantees reset
            ..Default::default()
        };
        let manager = ContextSizeManager::new(config);

        let entries: Vec<_> = std::iter::once(create_test_task_entry())
            .chain((2..=8).map(|i| create_test_execution_entry(i, "task_1")))
            .collect();

        let result = manager.emergency_reset(&entries);

        // Should have task + 2 most recent
        assert_eq!(result.len(), 3);
        assert!(matches!(result[0].entry_type, ScratchpadEntryType::Task(_)));
        // Last two entries should be the most recent (timestamps 7, 8)
        assert_eq!(result[1].timestamp, 7);
        assert_eq!(result[2].timestamp, 8);
    }

    fn create_skill_context_entry(timestamp: i64, task_id: &str) -> ScratchpadEntry {
        ScratchpadEntry {
            timestamp,
            entry_type: ScratchpadEntryType::SkillContext(distri_types::SkillContextEntry {
                skill_id: "rubric".to_string(),
                content: "# Rubric Skill\nJSON examples and format spec...".to_string(),
                reinjected_at: timestamp,
            }),
            task_id: task_id.to_string(),
            parent_task_id: None,
            entry_kind: Some("skill_context".to_string()),
        }
    }

    #[test]
    fn test_skill_context_preserved_during_trim() {
        let config = ContextSizeConfig {
            max_tokens: 500,
            min_entries: 1,
            ..Default::default()
        };
        let manager = ContextSizeManager::new(config);

        let entries = vec![
            create_test_task_entry(),
            create_skill_context_entry(2, "task_1"),
            create_test_execution_entry(3, "task_1"),
            create_test_execution_entry(4, "task_1"),
            create_test_execution_entry(5, "task_1"),
        ];

        let trimmed = manager.trim_scratchpad_entries(&entries);

        let has_skill = trimmed
            .iter()
            .any(|e| matches!(e.entry_type, ScratchpadEntryType::SkillContext(_)));
        assert!(has_skill, "SkillContext entry must survive trimming");
    }

    #[test]
    fn test_skill_context_preserved_during_emergency_reset() {
        let config = ContextSizeConfig {
            max_tokens: 10,
            ..Default::default()
        };
        let manager = ContextSizeManager::new(config);

        let entries = vec![
            create_test_task_entry(),
            create_skill_context_entry(2, "task_1"),
            create_test_execution_entry(3, "task_1"),
            create_test_execution_entry(4, "task_1"),
            create_test_execution_entry(5, "task_1"),
            create_test_execution_entry(6, "task_1"),
            create_test_execution_entry(7, "task_1"),
            create_test_execution_entry(8, "task_1"),
        ];

        let result = manager.emergency_reset(&entries);

        let has_skill = result
            .iter()
            .any(|e| matches!(e.entry_type, ScratchpadEntryType::SkillContext(_)));
        assert!(has_skill, "SkillContext entry must survive emergency reset");
        assert!(result.len() <= 4); // Task + SkillContext + last 2 executions
    }

    #[test]
    fn test_compaction_result_tracks_tokens() {
        let manager_measure = ContextSizeManager::new(ContextSizeConfig {
            max_tokens: 100_000,
            ..Default::default()
        });

        let entries: Vec<_> = std::iter::once(create_test_task_entry())
            .chain((2..=10).map(|i| create_large_execution_entry(i, "task_1")))
            .collect();

        let total_tokens = manager_measure.estimate_scratchpad_tokens(&entries);

        // Force reset tier so entries are definitely dropped
        let max_tokens = (total_tokens as f64 / 0.97) as usize;
        let manager = ContextSizeManager::new(ContextSizeConfig {
            max_tokens,
            ..Default::default()
        });

        let result = manager.evaluate_and_compact(&entries);
        assert_eq!(result.tokens_before, total_tokens);
        assert!(result.tokens_after <= result.tokens_before);
        assert!(result.entries_affected > 0);
        assert!(result.usage_ratio > 0.0);
    }

    // ── T5638: approvals survive compaction; the limit follows the model ──

    fn tool_entry(timestamp: i64, parts: Vec<Part>) -> ScratchpadEntry {
        ScratchpadEntry {
            timestamp,
            entry_type: ScratchpadEntryType::Execution(ExecutionHistoryEntry {
                task_id: "task_1".to_string(),
                thread_id: "thread_1".to_string(),
                run_id: "run_1".to_string(),
                execution_result: ExecutionResult {
                    step_id: format!("step_{timestamp}"),
                    parts,
                    status: ExecutionStatus::Success,
                    reason: None,
                    timestamp,
                },
                stored_at: timestamp,
            }),
            task_id: "task_1".to_string(),
            parent_task_id: None,
            entry_kind: Some("execution".to_string()),
        }
    }

    fn call(id: &str, name: &str) -> Part {
        Part::ToolCall(distri_types::ToolCall {
            tool_call_id: id.to_string(),
            tool_name: name.to_string(),
            input: serde_json::json!({"question": "may I send it?"}),
        })
    }

    fn answer(id: &str, name: &str) -> Part {
        Part::ToolResult(distri_types::ToolResponse::direct(
            id.to_string(),
            name.to_string(),
            serde_json::json!({"approved": true, "answer": "yes, send it"}),
        ))
    }

    /// A task, the calls and results of every preserved tool early on (the
    /// approval as a plan step, its result as an execution), then 40 large
    /// entries that push the scratchpad far past any limit.
    fn scratchpad_with_approvals() -> Vec<ScratchpadEntry> {
        // A step's calls and results are written in one entry.
        let mut entries = vec![
            create_test_task_entry(),
            tool_entry(
                2,
                vec![call("c-ask", "ask_user"), answer("c-ask", "ask_user")],
            ),
            tool_entry(
                3,
                vec![
                    call("c-approval", "approval"),
                    answer("c-approval", "approval"),
                ],
            ),
            tool_entry(
                4,
                vec![
                    call("c-plan", "confirm_plan"),
                    answer("c-plan", "confirm_plan"),
                ],
            ),
        ];
        entries.extend((10..50).map(|i| create_large_execution_entry(i, "task_1")));
        entries
    }

    const PRESERVED_TIMESTAMPS: [i64; 3] = [2, 3, 4];

    fn assert_approvals_kept(label: &str, kept: &[ScratchpadEntry]) {
        let stamps: Vec<i64> = kept.iter().map(|e| e.timestamp).collect();
        for ts in PRESERVED_TIMESTAMPS {
            assert!(
                stamps.contains(&ts),
                "{label}: the preserved tool entry at {ts} was dropped (kept {stamps:?})"
            );
        }
        assert!(
            matches!(kept[0].entry_type, ScratchpadEntryType::Task(_)),
            "{label}: the task stays first"
        );
        // Calls before their results, in their original order.
        let order: Vec<i64> = stamps
            .iter()
            .copied()
            .filter(|t| PRESERVED_TIMESTAMPS.contains(t))
            .collect();
        assert_eq!(order, PRESERVED_TIMESTAMPS.to_vec(), "{label}: order");
    }

    /// The run's resolved person tools, as `preserved_tool_names` gives them.
    fn preserved() -> HashMap<String, PersonTool> {
        ["confirm_plan", "ask_user", "approval"]
            .into_iter()
            .map(|n| (n.to_string(), PersonTool::Server))
            .collect()
    }

    fn manager_at_ratio(entries: &[ScratchpadEntry], ratio: f64) -> ContextSizeManager {
        let total =
            ContextSizeManager::with_max_tokens(usize::MAX / 2).estimate_scratchpad_tokens(entries);
        ContextSizeManager::with_max_tokens((total as f64 / ratio) as usize)
            .with_preserved_tools(preserved())
    }

    /// A tool for resolving the preserved set.
    #[derive(Debug)]
    struct FakeTool {
        name: &'static str,
        external: bool,
        mcp: bool,
        waits: bool,
    }

    #[async_trait::async_trait]
    impl distri_types::Tool for FakeTool {
        fn get_name(&self) -> String {
            self.name.to_string()
        }
        fn get_parameters(&self) -> serde_json::Value {
            serde_json::json!({})
        }
        fn get_description(&self) -> String {
            String::new()
        }
        fn is_external(&self) -> bool {
            self.external
        }
        fn is_mcp(&self) -> bool {
            self.mcp
        }
        fn waits_on_person(&self) -> Option<distri_types::PendingCallKind> {
            self.waits
                .then_some(distri_types::PendingCallKind::Approval)
        }
        async fn execute(
            &self,
            _call: distri_types::ToolCall,
            _ctx: Arc<distri_types::ToolContext>,
        ) -> Result<Vec<Part>, anyhow::Error> {
            Ok(vec![])
        }
    }

    fn fake(
        name: &'static str,
        external: bool,
        mcp: bool,
        waits: bool,
    ) -> Arc<dyn distri_types::Tool> {
        Arc::new(FakeTool {
            name,
            external,
            mcp,
            waits,
        })
    }

    /// Review (security): preservation goes by the resolved server tool,
    /// never by name. A client, external or MCP tool, or a plain server tool,
    /// that takes a reserved name is not preserved.
    #[test]
    fn preserved_tools_are_resolved_server_person_tools() {
        let tools = vec![
            fake("approval", false, false, true),
            fake("ask_user", true, false, true),
            fake("confirm_plan", false, false, false),
            fake("mcp_question", false, true, true),
            fake("sign_off", false, false, true),
            // A later tool of a taken name does not decide.
            fake("approval", true, false, false),
            fake("read_course_plan", false, false, true),
            fake("read_course_plan", false, false, false),
        ];
        let set = preserved_tool_names(&tools);
        let mut names: Vec<_> = set.into_iter().collect();
        names.sort();
        assert_eq!(names, vec!["approval", "read_course_plan", "sign_off"]);

        // Names alone pin nothing: with no resolved set, the reset keeps only
        // the task and the last two entries.
        let entries = scratchpad_with_approvals();
        let total = ContextSizeManager::with_max_tokens(usize::MAX / 2)
            .estimate_scratchpad_tokens(&entries);
        let by_name_only =
            ContextSizeManager::with_max_tokens(total / 2).evaluate_and_compact(&entries);
        let stamps: Vec<i64> = by_name_only.entries.iter().map(|e| e.timestamp).collect();
        assert_eq!(stamps, vec![1, 48, 49]);
    }

    /// Review (security): only the preserved parts of an entry are pinned;
    /// an approval in the same step as a large fetch does not pin the fetch.
    #[test]
    fn an_approval_does_not_pin_a_fetch_in_the_same_step() {
        let fetch = Part::ToolResult(distri_types::ToolResponse::direct(
            "c-fetch".into(),
            "fetch".into(),
            serde_json::json!({"page": "p".repeat(20_000)}),
        ));
        let mut entries = vec![
            create_test_task_entry(),
            tool_entry(
                2,
                vec![
                    call("c-approval", "approval"),
                    call("c-fetch", "fetch"),
                    answer("c-approval", "approval"),
                    fetch,
                ],
            ),
        ];
        entries.extend((10..30).map(|i| create_large_execution_entry(i, "task_1")));
        let total = ContextSizeManager::with_max_tokens(usize::MAX / 2)
            .estimate_scratchpad_tokens(&entries);
        for (label, kept) in [
            (
                "reset",
                manager_at_ratio(&entries, 2.0)
                    .evaluate_and_compact(&entries)
                    .entries,
            ),
            (
                "trim",
                ContextSizeManager::with_max_tokens(total / 4)
                    .with_preserved_tools(preserved())
                    .trim_scratchpad_entries(&entries),
            ),
        ] {
            let step = kept
                .iter()
                .find(|e| e.timestamp == 2)
                .unwrap_or_else(|| panic!("{label}: the approval's step is kept"));
            let ScratchpadEntryType::Execution(exec) = &step.entry_type else {
                panic!("{label}: an execution entry");
            };
            let names: Vec<&str> = exec
                .execution_result
                .parts
                .iter()
                .map(|p| match p {
                    Part::ToolCall(c) => c.tool_name.as_str(),
                    Part::ToolResult(r) => r.tool_name.as_str(),
                    _ => "other",
                })
                .collect();
            assert_eq!(
                names,
                vec!["approval", "approval"],
                "{label}: only the approval"
            );
        }
    }

    #[test]
    fn approval_survives_every_compaction_tier() {
        let entries = scratchpad_with_approvals();
        for (ratio, tier) in [
            (0.7, CompactionTier::Trim),
            (0.85, CompactionTier::Summarize),
            (2.0, CompactionTier::Reset),
        ] {
            let result = manager_at_ratio(&entries, ratio).evaluate_and_compact(&entries);
            assert_eq!(result.tier, Some(tier.clone()), "ratio {ratio}");
            assert_approvals_kept(&format!("{tier:?}"), &result.entries);
        }
    }

    #[test]
    fn emergency_reset_keeps_approvals_and_last_two_others() {
        let entries = scratchpad_with_approvals();
        let result = manager_at_ratio(&entries, 2.0).evaluate_and_compact(&entries);
        assert_eq!(result.tier, Some(CompactionTier::Reset));
        let stamps: Vec<i64> = result.entries.iter().map(|e| e.timestamp).collect();
        assert_eq!(stamps, vec![1, 2, 3, 4, 48, 49]);
    }

    #[test]
    fn trim_drops_old_entries_but_keeps_approvals() {
        let entries = scratchpad_with_approvals();
        // Room for a fraction of the large entries only.
        let manager = manager_at_ratio(&entries, 4.0);
        let trimmed = manager.trim_scratchpad_entries(&entries);
        assert!(
            trimmed.len() < entries.len() / 2,
            "trim dropped most of the large entries ({} of {})",
            trimmed.len(),
            entries.len()
        );
        assert_approvals_kept("trim", &trimmed);
        // What is kept besides them is the most recent tail.
        assert_eq!(trimmed.last().unwrap().timestamp, 49);
    }

    #[test]
    fn scratchpad_limit_comes_from_the_model_window() {
        // A large-window model in the built-in catalog.
        let big = ModelSettings::new("gpt-4.1");
        let window = big.effective_context_size();
        assert!(window >= 128_000, "gpt-4.1's catalog window ({window})");
        let limit = scratchpad_token_limit_for_model(Some(&big));
        assert_eq!(
            limit,
            window as usize - SCRATCHPAD_PROMPT_RESERVE_TOKENS - SCRATCHPAD_OUTPUT_RESERVE_TOKENS
        );
        assert!(limit > 10 * 8000, "far more than the old 8000 ({limit})");

        // The model's own reply size is reserved when it names one.
        let mut capped = ModelSettings::new("gpt-4.1");
        capped.inner.max_tokens = Some(32_000);
        assert_eq!(
            scratchpad_token_limit_for_model(Some(&capped)),
            window as usize - SCRATCHPAD_PROMPT_RESERVE_TOKENS - 32_000
        );

        // An agent sizes it from its effective window.
        let agent = StandardDefinition {
            model_settings: Some(big.clone()),
            ..Default::default()
        };
        assert_eq!(scratchpad_token_limit_for_agent(&agent), limit);

        // An unknown model, or none, gets the fallback window's limit.
        let fallback = scratchpad_token_limit(DEFAULT_CONTEXT_SIZE, None);
        assert_eq!(fallback, DEFAULT_CONTEXT_SIZE as usize / 2);
        let unknown = ModelSettings::new("model-nobody-registered");
        assert_eq!(scratchpad_token_limit_for_model(Some(&unknown)), fallback);
        assert_eq!(scratchpad_token_limit_for_model(None), fallback);
        assert_eq!(ContextSizeConfig::default().max_tokens, fallback);
    }

    fn skill_entry(timestamp: i64, skill_id: &str) -> ScratchpadEntry {
        ScratchpadEntry {
            timestamp,
            entry_type: ScratchpadEntryType::SkillContext(distri_types::SkillContextEntry {
                skill_id: skill_id.to_string(),
                content: format!("{skill_id} body {timestamp}"),
                reinjected_at: timestamp,
            }),
            task_id: "task_1".to_string(),
            parent_task_id: None,
            entry_kind: Some("skill_context".to_string()),
        }
    }

    /// T5638 (b): compaction keeps one copy of each skill, the latest.
    #[test]
    fn compaction_keeps_one_copy_of_each_skill() {
        let mut entries = vec![create_test_task_entry()];
        entries.push(skill_entry(2, "teacher"));
        entries.push(skill_entry(3, "course"));
        entries.extend((10..30).map(|i| create_large_execution_entry(i, "task_1")));
        entries.push(skill_entry(40, "teacher"));
        entries.push(skill_entry(41, "course"));
        entries.extend((50..55).map(|i| create_large_execution_entry(i, "task_1")));

        let skills = |kept: &[ScratchpadEntry]| -> Vec<i64> {
            kept.iter()
                .filter(|e| matches!(e.entry_type, ScratchpadEntryType::SkillContext(_)))
                .map(|e| e.timestamp)
                .collect()
        };
        let reset = manager_at_ratio(&entries, 2.0).evaluate_and_compact(&entries);
        assert_eq!(reset.tier, Some(CompactionTier::Reset));
        assert_eq!(skills(&reset.entries), vec![40, 41], "reset");
        let trimmed = manager_at_ratio(&entries, 4.0).trim_scratchpad_entries(&entries);
        assert_eq!(skills(&trimmed), vec![40, 41], "trim");
    }

    /// Re-review (a): Tier 2 picks what it summarizes by content, and its
    /// summary takes a timestamp no entry has, so an entry kept only in part
    /// is never merged with the summary on the next Tier 2. Two rounds.
    #[test]
    fn tier2_selection_survives_a_partly_kept_entry_twice() {
        let fetch = Part::ToolResult(distri_types::ToolResponse::direct(
            "c-fetch".into(),
            "fetch".into(),
            serde_json::json!({"page": "p".repeat(8_000)}),
        ));
        let mut before = vec![
            create_test_task_entry(),
            tool_entry(
                2,
                vec![
                    call("c-approval", "approval"),
                    answer("c-approval", "approval"),
                    fetch,
                ],
            ),
        ];
        before.extend((10..30).map(|i| create_large_execution_entry(i, "task_1")));
        let total =
            ContextSizeManager::with_max_tokens(usize::MAX / 2).estimate_scratchpad_tokens(&before);
        let manager =
            ContextSizeManager::with_max_tokens(total / 4).with_preserved_tools(preserved());

        let summary = |ts: i64| ScratchpadEntry {
            timestamp: ts,
            entry_type: ScratchpadEntryType::Summary(distri_types::CompactionSummary {
                summary_text: format!("summary at {ts}"),
                entries_summarized: 1,
                from_timestamp: ts,
                to_timestamp: ts,
                tokens_saved: 0,
            }),
            task_id: "task_1".to_string(),
            parent_task_id: None,
            entry_kind: Some("summary".to_string()),
        };
        let partly_kept = |kept: &[ScratchpadEntry]| -> ScratchpadEntry {
            kept.iter()
                .find(|e| e.timestamp == 2)
                .cloned()
                .expect("the approval's step is kept in part")
        };

        // Round 1: the mixed step is kept in part, so it is summarized.
        let kept = manager.trim_scratchpad_entries(&before);
        let reduced = partly_kept(&kept);
        let dropped = dropped_entries(&before, &kept);
        assert!(
            dropped.iter().any(|e| e.timestamp == 2),
            "the fetch is summarized"
        );
        // The old rule put the summary on dropped[0]'s timestamp: 2, the
        // partly kept entry's.
        assert_eq!(dropped[0].timestamp, 2);
        let ts = unique_timestamp(dropped[0].timestamp, before.iter().chain(kept.iter()));
        assert!(before.iter().chain(kept.iter()).all(|e| e.timestamp != ts));
        let mut after = vec![summary(ts)];
        after.extend(kept);

        // Round 2: the reduced entry is kept as it is, never dropped or
        // confused with the summary.
        after.extend((40..45).map(|i| create_large_execution_entry(i, "task_1")));
        let kept2 = manager.trim_scratchpad_entries(&after);
        assert_eq!(
            serde_json::to_string(&partly_kept(&kept2)).unwrap(),
            serde_json::to_string(&reduced).unwrap(),
            "kept as it was"
        );
        let dropped2 = dropped_entries(&after, &kept2);
        assert!(
            !dropped2
                .iter()
                .any(|e| serde_json::to_string(e).unwrap()
                    == serde_json::to_string(&reduced).unwrap()),
            "the partly kept entry is not dropped"
        );
        let ts2 = unique_timestamp(
            dropped2.first().map(|e| e.timestamp).unwrap_or(0),
            after.iter().chain(kept2.iter()),
        );
        assert!(after.iter().chain(kept2.iter()).all(|e| e.timestamp != ts2));
    }

    // ── T5678: declared client person tools: at most four pinned, each capped ──

    fn declared() -> HashMap<String, PersonTool> {
        [
            ("confirm_plan".to_string(), PersonTool::DeclaredClient),
            ("ask_user".to_string(), PersonTool::Server),
        ]
        .into_iter()
        .collect()
    }

    fn big_answer(id: &str, name: &str, chars: usize) -> Part {
        Part::ToolResult(distri_types::ToolResponse::direct(
            id.to_string(),
            name.to_string(),
            serde_json::json!({"approved": true, "plan": "p".repeat(chars)}),
        ))
    }

    fn declared_ids(entries: &[ScratchpadEntry]) -> Vec<String> {
        let mut ids: Vec<String> = Vec::new();
        for e in entries {
            if let ScratchpadEntryType::Execution(x) = &e.entry_type {
                for p in &x.execution_result.parts {
                    let id = match p {
                        Part::ToolCall(c) if c.tool_name == "confirm_plan" => &c.tool_call_id,
                        Part::ToolResult(r) if r.tool_name == "confirm_plan" => &r.tool_call_id,
                        _ => continue,
                    };
                    if !ids.contains(id) {
                        ids.push(id.clone());
                    }
                }
            }
        }
        ids
    }

    /// `n` declared calls (each a call entry and a result entry), a server
    /// person tool answer after each, then filler that pushes them all out.
    fn declared_calls_then_filler(n: usize) -> Vec<ScratchpadEntry> {
        let mut entries = vec![create_test_task_entry()];
        let mut ts = 10i64;
        for i in 0..n {
            let id = format!("c-{i}");
            entries.push(tool_entry(
                ts,
                vec![
                    call(&id, "confirm_plan"),
                    big_answer(&id, "confirm_plan", 2_000),
                ],
            ));
            entries.push(tool_entry(
                ts + 2,
                vec![
                    call(&format!("a-{i}"), "ask_user"),
                    answer(&format!("a-{i}"), "ask_user"),
                ],
            ));
            ts += 3;
        }
        for i in 0..30 {
            entries.push(create_large_execution_entry(ts + i, "task_1"));
        }
        entries
    }

    /// A run keeps at most CLIENT_PERSON_PINS_MAX_CALLS declared calls (call
    /// and result) through compaction, newest first: a 5th evicts the
    /// oldest. Every server person tool's pin is kept.
    #[test]
    fn a_fifth_declared_call_evicts_the_oldest_pin() {
        assert_eq!(CLIENT_PERSON_PINS_MAX_CALLS, 4);
        let manager = ContextSizeManager::with_max_tokens(3_000).with_preserved_tools(declared());
        let server_answers = |entries: &[ScratchpadEntry]| {
            entries
                .iter()
                .filter(|e| match &e.entry_type {
                    ScratchpadEntryType::Execution(x) => x
                        .execution_result
                        .parts
                        .iter()
                        .any(|p| matches!(p, Part::ToolResult(r) if r.tool_name == "ask_user")),
                    _ => false,
                })
                .count()
        };
        // Both a call and its result are kept for each pinned id.
        let calls_and_results = |entries: &[ScratchpadEntry], id: &str| {
            let mut call = false;
            let mut result = false;
            for e in entries {
                if let ScratchpadEntryType::Execution(x) = &e.entry_type {
                    for p in &x.execution_result.parts {
                        match p {
                            Part::ToolCall(c) if c.tool_call_id == id => call = true,
                            Part::ToolResult(r) if r.tool_call_id == id => result = true,
                            _ => {}
                        }
                    }
                }
            }
            call && result
        };

        let four = manager.trim_scratchpad_entries(&declared_calls_then_filler(4));
        assert_eq!(declared_ids(&four), vec!["c-0", "c-1", "c-2", "c-3"]);
        assert!((0..4).all(|i| calls_and_results(&four, &format!("c-{i}"))));
        assert_eq!(server_answers(&four), 4);

        let five_entries = declared_calls_then_filler(5);
        let five = manager.trim_scratchpad_entries(&five_entries);
        assert_eq!(
            declared_ids(&five),
            vec!["c-1", "c-2", "c-3", "c-4"],
            "the 5th evicts the oldest"
        );
        assert!((1..5).all(|i| calls_and_results(&five, &format!("c-{i}"))));
        assert_eq!(server_answers(&five), 5, "server pins are not counted");

        // Emergency reset keeps the same four.
        let reset = manager.emergency_reset(&five_entries);
        assert_eq!(declared_ids(&reset), vec!["c-1", "c-2", "c-3", "c-4"]);
        assert_eq!(server_answers(&reset), 5);

        // Ten declared calls: still four.
        let ten = manager.trim_scratchpad_entries(&declared_calls_then_filler(10));
        assert_eq!(declared_ids(&ten), vec!["c-6", "c-7", "c-8", "c-9"]);
    }

    /// The pin is capped again: a declared tool's entry stored before it was
    /// declared (under a larger budget), with many parts and an inline image,
    /// pins at most CLIENT_PERSON_MAX_CHARS of each call and result; a plan
    /// step's call input too.
    #[test]
    fn a_declared_pin_is_capped_at_pin_time() {
        use distri_types::{CompactLimits, FileType};
        let cap = CompactLimits::CLIENT_PERSON_MAX_CHARS;
        let mut parts: Vec<Part> = (0..50).map(|_| Part::Text("t".repeat(16_000))).collect();
        parts.push(Part::Image(FileType::Bytes {
            bytes: "A".repeat(2_000_000),
            mime_type: "image/png".into(),
            name: None,
        }));
        let entry = tool_entry(
            2,
            vec![
                Part::ToolCall(distri_types::ToolCall {
                    tool_call_id: "c".into(),
                    tool_name: "confirm_plan".into(),
                    input: serde_json::json!({"plan": "q".repeat(100_000)}),
                }),
                Part::ToolResult(distri_types::ToolResponse {
                    tool_call_id: "c".into(),
                    tool_name: "confirm_plan".into(),
                    parts,
                    parts_metadata: None,
                }),
            ],
        );
        let pinned = preserved_part(&entry, &declared()).unwrap();
        let ScratchpadEntryType::Execution(x) = &pinned.entry_type else {
            panic!()
        };
        for part in &x.execution_result.parts {
            let size = match part {
                Part::ToolCall(c) => serde_json::to_string(&c.input).unwrap().len(),
                Part::ToolResult(r) => serde_json::to_string(&r.parts).unwrap().len(),
                other => panic!("{other:?}"),
            };
            assert!(size <= cap + 500, "{size}");
        }

        let step = ScratchpadEntry {
            timestamp: 3,
            entry_type: ScratchpadEntryType::PlanStep(distri_types::PlanStep {
                id: "p".into(),
                thought: None,
                action: Action::ToolCalls {
                    tool_calls: vec![distri_types::ToolCall {
                        tool_call_id: "c2".into(),
                        tool_name: "confirm_plan".into(),
                        input: serde_json::json!({"plan": "q".repeat(100_000)}),
                    }],
                },
            }),
            task_id: "task_1".into(),
            parent_task_id: None,
            entry_kind: Some("plan_step".into()),
        };
        let pinned = preserved_part(&step, &declared()).unwrap();
        let ScratchpadEntryType::PlanStep(p) = &pinned.entry_type else {
            panic!()
        };
        let Action::ToolCalls { tool_calls } = &p.action else {
            panic!()
        };
        assert!(serde_json::to_string(&tool_calls[0].input).unwrap().len() <= cap + 500);
    }
}
