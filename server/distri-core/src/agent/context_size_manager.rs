use crate::agent::token_estimator::{EstimationMethod, TokenEstimator};
use distri_types::events::CompactionTier;
use distri_types::{
    Action, ModelSettings, Part, ScratchpadEntry, ScratchpadEntryType, StandardDefinition,
    DEFAULT_CONTEXT_SIZE,
};
use serde::{Deserialize, Serialize};

/// Tools whose call and result carry the user's own word (an approval, an
/// answer, a confirmed plan). Compaction keeps them like the task entry, so a
/// run that compacts never forgets what the user said and asks again.
pub const PRESERVED_TOOL_NAMES: &[&str] = &["confirm_plan", "ask_user", "approval"];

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

/// Whether `entry` holds a call to, or the result of, one of
/// [`PRESERVED_TOOL_NAMES`].
pub fn is_preserved_tool_entry(entry: &ScratchpadEntry) -> bool {
    let preserved = |name: &str| PRESERVED_TOOL_NAMES.contains(&name);
    match &entry.entry_type {
        ScratchpadEntryType::Execution(exec) => {
            exec.execution_result.parts.iter().any(|part| match part {
                Part::ToolCall(call) => preserved(&call.tool_name),
                Part::ToolResult(result) => preserved(&result.tool_name),
                _ => false,
            })
        }
        ScratchpadEntryType::PlanStep(step) => match &step.action {
            Action::ToolCalls { tool_calls } => tool_calls.iter().any(|c| preserved(&c.tool_name)),
            Action::Code { .. } => false,
        },
        _ => false,
    }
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
}
impl Default for ContextSizeManager {
    fn default() -> Self {
        Self::new(ContextSizeConfig::default())
    }
}

impl ContextSizeManager {
    pub fn new(config: ContextSizeConfig) -> Self {
        Self { config }
    }

    pub fn with_max_tokens(max_tokens: usize) -> Self {
        Self {
            config: ContextSizeConfig {
                max_tokens,
                ..Default::default()
            },
        }
    }

    /// Trim scratchpad entries to fit within token limits.
    /// Always keeps the user task at the top if present, every skill context
    /// entry, and every call and result of a [`PRESERVED_TOOL_NAMES`] tool.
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

        // Approval and question tools are always kept, like the task.
        let (mut kept, droppable): (Vec<_>, Vec<_>) = other_entries
            .into_iter()
            .partition(|(_, e)| is_preserved_tool_entry(e));

        // Calculate current token count
        let mut current_tokens = self.estimate_scratchpad_tokens(&result)
            + kept
                .iter()
                .map(|(_, e)| self.estimate_entry_tokens(e))
                .sum::<usize>();

        // Always include at least min_entries (minus user task if present)
        let min_threshold = if user_task_entry.is_some() {
            self.config.min_entries.saturating_sub(1)
        } else {
            self.config.min_entries
        };

        // Add entries from most recent backwards until we hit the token limit
        let mut included = 0;
        for (index, entry) in droppable.into_iter().rev() {
            let entry_tokens = self.estimate_entry_tokens(entry);
            if current_tokens + entry_tokens <= self.config.max_tokens || included < min_threshold {
                kept.push((index, entry));
                current_tokens += entry_tokens;
                included += 1;
            } else {
                // We've hit our token limit and have minimum entries
                break;
            }
        }

        // Back to chronological order
        kept.sort_by_key(|(index, _)| *index);
        result.extend(kept.into_iter().map(|(_, e)| e.clone()));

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

    /// Emergency reset: keep only user task + skill context + the calls and
    /// results of [`PRESERVED_TOOL_NAMES`] tools + the last 2 other entries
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

        // Of the rest, keep approval/question tool entries and the last 2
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
        let last_two: Vec<usize> = rest
            .iter()
            .filter(|(_, e)| !is_preserved_tool_entry(e))
            .rev()
            .take(2)
            .map(|(i, _)| *i)
            .collect();
        for (index, entry) in rest {
            if is_preserved_tool_entry(entry) || last_two.contains(&index) {
                result.push(entry.clone());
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
        let mut entries = vec![
            create_test_task_entry(),
            tool_entry(2, vec![call("c-ask", "ask_user")]),
            tool_entry(3, vec![answer("c-ask", "ask_user")]),
            ScratchpadEntry {
                timestamp: 4,
                entry_type: ScratchpadEntryType::PlanStep(distri_types::PlanStep {
                    id: "p-approval".to_string(),
                    thought: None,
                    action: Action::ToolCalls {
                        tool_calls: vec![distri_types::ToolCall {
                            tool_call_id: "c-approval".to_string(),
                            tool_name: "approval".to_string(),
                            input: serde_json::json!({}),
                        }],
                    },
                }),
                task_id: "task_1".to_string(),
                parent_task_id: None,
                entry_kind: Some("plan_step".to_string()),
            },
            tool_entry(5, vec![answer("c-approval", "approval")]),
            tool_entry(
                6,
                vec![
                    call("c-plan", "confirm_plan"),
                    answer("c-plan", "confirm_plan"),
                ],
            ),
        ];
        entries.extend((10..50).map(|i| create_large_execution_entry(i, "task_1")));
        entries
    }

    const PRESERVED_TIMESTAMPS: [i64; 5] = [2, 3, 4, 5, 6];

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

    fn manager_at_ratio(entries: &[ScratchpadEntry], ratio: f64) -> ContextSizeManager {
        let total =
            ContextSizeManager::with_max_tokens(usize::MAX / 2).estimate_scratchpad_tokens(entries);
        ContextSizeManager::with_max_tokens((total as f64 / ratio) as usize)
    }

    #[test]
    fn preserved_tool_names_are_one_list() {
        assert_eq!(
            PRESERVED_TOOL_NAMES,
            &["confirm_plan", "ask_user", "approval"]
        );
        let entries = scratchpad_with_approvals();
        for e in &entries {
            assert_eq!(
                is_preserved_tool_entry(e),
                PRESERVED_TIMESTAMPS.contains(&e.timestamp),
                "entry {}",
                e.timestamp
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
        assert_eq!(stamps, vec![1, 2, 3, 4, 5, 6, 48, 49]);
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
}
