use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{Part, PlanStep, TaskStatus, ToolResponse, core::FileType};

/// Execution strategy types
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum ExecutionType {
    Interleaved,
    Retriable,
    React,
    Code,
}

/// Execution result with detailed information
#[derive(Debug, Clone, JsonSchema, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ExecutionResult {
    pub step_id: String,
    pub parts: Vec<Part>,
    pub status: ExecutionStatus,
    pub reason: Option<String>, // for rejection or failure
    pub timestamp: i64,
}

/// Size limits for compacting an [`ExecutionResult`]'s text and JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactLimits {
    /// A text part longer than this is cut, with a note of what was cut.
    pub max_text_chars: usize,
    /// A JSON value longer than this (serialized) is replaced by a preview.
    pub max_json_chars: usize,
    /// How much of an over-limit JSON value the preview keeps.
    pub json_preview_chars: usize,
    /// One budget for the whole call input or result instead of one per
    /// part ([`cap_parts_total`]): every part shares it, and inline images
    /// and files are replaced by a note. For a declared client person tool.
    pub total_chars: Option<usize>,
}

/// The note that replaces an inline image or file in a capped result.
pub const INLINE_FILE_OMITTED: &str = "[Inline file omitted: this result is capped]";

/// Room a preview's wrapper and a cut note take, so a capped value stays
/// within its cap.
const CAP_OVERHEAD_CHARS: usize = 200;

fn truncate_with_note(value: &str, max: usize) -> String {
    let count = value.chars().count();
    if count <= max {
        return value.to_string();
    }
    let kept: String = value.chars().take(max).collect();
    format!(
        "{kept}\n...[truncated {} chars for history]",
        count.saturating_sub(max)
    )
}

/// `value` whole when its JSON is at most `max_chars`; else a preview that
/// stays within `max_chars` in all.
pub fn cap_json_chars(value: &serde_json::Value, max_chars: usize) -> serde_json::Value {
    let serialized = match serde_json::to_string(value) {
        Ok(s) => s,
        Err(_) => {
            return json!({ "summary": "JSON payload omitted from history (serialization failed)" });
        }
    };
    let count = serialized.chars().count();
    if count <= max_chars {
        return value.clone();
    }
    let preview: String = serialized
        .chars()
        .take(max_chars.saturating_sub(CAP_OVERHEAD_CHARS))
        .collect();
    json!({
        "summary": "JSON payload omitted from history due to size",
        "preview": preview,
        "truncated": true,
        "original_chars": count
    })
}

/// `parts` within one budget of `max_chars` in all (each part's text, or its
/// JSON): parts are kept in order while they fit, the one that does not fit
/// is cut to what is left, and the rest are replaced by one note. Inline
/// images and files are replaced by [`INLINE_FILE_OMITTED`]; URL references
/// count like any part. Many small parts cannot add up past the cap.
pub fn cap_parts_total(parts: &[Part], max_chars: usize) -> Vec<Part> {
    let mut out = Vec::new();
    let mut used = 0usize;
    let mut omitted = 0usize;
    for part in parts {
        let part = match part {
            Part::Image(crate::FileType::Bytes { .. })
            | Part::File(crate::FileType::Bytes { .. }) => {
                Part::Text(INLINE_FILE_OMITTED.to_string())
            }
            other => other.clone(),
        };
        let size = match &part {
            Part::Text(t) => t.chars().count(),
            other => serde_json::to_string(other)
                .map(|s| s.chars().count())
                .unwrap_or(usize::MAX),
        };
        let left = max_chars.saturating_sub(used);
        if omitted == 0 && size <= left {
            used += size;
            out.push(part);
            continue;
        }
        if omitted == 0 && left > CAP_OVERHEAD_CHARS * 2 {
            match &part {
                Part::Text(t) => {
                    out.push(Part::Text(truncate_with_note(t, left - CAP_OVERHEAD_CHARS)));
                    used = max_chars;
                    continue;
                }
                Part::Data(d) => {
                    out.push(Part::Data(cap_json_chars(d, left)));
                    used = max_chars;
                    continue;
                }
                _ => {}
            }
        }
        omitted += 1;
    }
    if omitted > 0 {
        out.push(Part::Text(format!(
            "[{omitted} more part(s) omitted: this result is capped at {max_chars} chars]"
        )));
    }
    out
}

impl CompactLimits {
    /// The floor of a preserved (person-tool) call's or result's limit: it is
    /// kept up to the larger of the run's budget and this, never uncapped.
    pub const PRESERVED_MIN_CHARS: usize = 16_000;

    /// The cap of a client tool's call or result when its definition says it
    /// waits on a person: the run pins it through compaction, so a big page
    /// returned by such a tool never pins more than this, whatever the budget.
    pub const CLIENT_PERSON_MAX_CHARS: usize = 16_000;

    /// `chars` for text and JSON alike, as [`Self::from_tokens`] does.
    pub fn chars(chars: usize) -> Self {
        Self {
            max_text_chars: chars,
            max_json_chars: chars,
            json_preview_chars: chars,
            total_chars: None,
        }
    }

    /// One budget of `chars` for a whole call input or result
    /// ([`Self::total_chars`]).
    pub fn total(chars: usize) -> Self {
        Self {
            total_chars: Some(chars),
            ..Self::chars(chars)
        }
    }

    /// These limits, raised to at least `chars` each.
    pub fn at_least(self, chars: usize) -> Self {
        Self {
            max_text_chars: self.max_text_chars.max(chars),
            max_json_chars: self.max_json_chars.max(chars),
            json_preview_chars: self.json_preview_chars.max(chars),
            total_chars: self.total_chars.map(|t| t.max(chars)),
        }
    }

    /// The fixed limits of the prompt-history slice: 2,000-char text, JSON
    /// over 4,000 chars replaced by a 500-char preview.
    pub const HISTORY: Self = Self {
        max_text_chars: 2_000,
        max_json_chars: 4_000,
        json_preview_chars: 500,
        total_chars: None,
    };

    /// Limits for a budget of `tokens` (about 4 chars a token): a text or
    /// JSON part up to the budget is kept whole; past it, a preview of the
    /// budget's size.
    pub fn from_tokens(tokens: usize) -> Self {
        Self::chars(tokens.saturating_mul(4))
    }
}

impl ExecutionResult {
    pub fn is_success(&self) -> bool {
        self.status == ExecutionStatus::Success || self.status == ExecutionStatus::InputRequired
    }
    pub fn is_failed(&self) -> bool {
        self.status == ExecutionStatus::Failed
    }
    pub fn is_rejected(&self) -> bool {
        self.status == ExecutionStatus::Rejected
    }
    pub fn is_input_required(&self) -> bool {
        self.status == ExecutionStatus::InputRequired
    }

    pub fn as_observation(&self) -> String {
        // No per-turn truncation. The function used to chop
        // `Part::Text` at 1_000 chars and `Part::Data` /
        // `Part::ToolResult` at 500 — that silently strips skill
        // bodies, large tool outputs, and anything else the LLM needs
        // verbatim on the next turn. Bounding is the emitting tool's
        // job (planned: `Tool::output_budget`), not the prompt
        // builder's. See
        // `docs/specs/2026-05-10-tool-output-bounds-and-context-compaction.md`.

        // Phase 6.4: Empty result guard — prevents model issues with empty tool results
        let has_content = self.parts.iter().any(|p| match p {
            Part::Text(t) => !t.trim().is_empty(),
            _ => true,
        });
        if !has_content && self.reason.is_none() {
            return format!("({} completed with no output)", self.step_id);
        }

        let mut txt = String::new();
        if let Some(reason) = &self.reason {
            txt.push_str(reason);
        }
        let parts_txt = self
            .parts
            .iter()
            .map(|p| match p {
                Part::Text(text) => text.clone(),
                Part::ToolCall(tool_call) => format!(
                    "Action: {} with {}",
                    tool_call.tool_name,
                    serde_json::to_string(&tool_call.input).unwrap_or_default()
                ),
                Part::Data(data) => serde_json::to_string(&data).unwrap_or_default(),
                Part::ToolResult(tool_result) => {
                    serde_json::to_string(&tool_result.result()).unwrap_or_default()
                }
                Part::Image(image) => match image {
                    FileType::Url { url, .. } => format!("[Image: {}]", url),
                    FileType::Bytes {
                        name, mime_type, ..
                    } => format!(
                        "[Image: {} ({})]",
                        name.as_deref().unwrap_or("unnamed"),
                        mime_type
                    ),
                },
                Part::File(file) => match file {
                    FileType::Url { url, .. } => format!("[File: {}]", url),
                    FileType::Bytes {
                        name, mime_type, ..
                    } => format!(
                        "[File: {} ({})]",
                        name.as_deref().unwrap_or("unnamed"),
                        mime_type
                    ),
                },
                // Phase 6.2: Include artifact preview in observation
                Part::Artifact(artifact) => {
                    let preview = artifact
                        .preview
                        .as_deref()
                        .map(|p| format!("\nPreview:\n{}", p))
                        .unwrap_or_default();
                    let stats_info = artifact
                        .stats
                        .as_ref()
                        .map(|s| format!("{} — ", s.context_info()))
                        .unwrap_or_default();
                    format!(
                        "[Artifact: {}{}\n... ({}use artifact tools for full content)]",
                        artifact.file_id, preview, stats_info
                    )
                }
                Part::ResourceLink(link) => match link.text.as_deref() {
                    Some(text) if !text.is_empty() => text.to_string(),
                    _ => format!("[Resource: {}]", link.uri),
                },
            })
            .collect::<Vec<_>>()
            .join("\n");
        if !parts_txt.is_empty() {
            txt.push('\n');
            txt.push_str(&parts_txt);
        }
        txt
    }

    /// Compact execution results for the prompt history slice.
    ///
    /// `strip_inline_files = true` replaces `Image` / `File` parts with text
    /// placeholders — appropriate for entries that are NOT the latest tool
    /// result, where we don't want N copies of the same image fattening
    /// every subsequent turn. `strip_inline_files = false` keeps the
    /// inline bytes — appropriate at storage time and for the latest
    /// tool result, so the very next planning turn can actually see the
    /// image the tool just returned.
    pub fn compact_for_history(&self) -> Self {
        self.compact_for_history_with(true)
    }

    pub fn compact_for_history_with(&self, strip_inline_files: bool) -> Self {
        self.compact_with(strip_inline_files, CompactLimits::HISTORY, &|_| None)
    }

    /// Compact with explicit size `limits`. A tool call or result for which
    /// `preserved` returns limits (a person tool: an approval, an answer) is
    /// compacted with those instead; inline files follow `strip_inline_files`
    /// as usual.
    pub fn compact_with(
        &self,
        strip_inline_files: bool,
        limits: CompactLimits,
        preserved: &dyn Fn(&str) -> Option<CompactLimits>,
    ) -> Self {
        let max_text_chars = limits.max_text_chars;
        let max_json_chars = limits.max_json_chars;
        let preview_chars = limits.json_preview_chars;
        let limits_for = |tool_name: &str| preserved(tool_name).unwrap_or(limits);

        fn truncate(value: &str, max: usize) -> String {
            if value.chars().count() <= max {
                return value.to_string();
            }

            let truncated: String = value.chars().take(max).collect();
            format!(
                "{}\n...[truncated {} chars for history]",
                truncated,
                value.chars().count().saturating_sub(max)
            )
        }

        let compact_json_with = |value: &serde_json::Value,
                                 max: usize,
                                 preview_chars: usize|
         -> serde_json::Value {
            match serde_json::to_string(value) {
                Ok(serialized) if serialized.chars().count() > max => json!({
                    "summary": "JSON payload omitted from history due to size",
                    "preview": truncate(&serialized, std::cmp::min(preview_chars, max)),
                    "truncated": true,
                    "original_chars": serialized.chars().count()
                }),
                Ok(_) => value.clone(),
                Err(_) => {
                    json!({ "summary": "JSON payload omitted from history (serialization failed)" })
                }
            }
        };
        let compact_json =
            |value: &serde_json::Value, max: usize| compact_json_with(value, max, preview_chars);

        let compacted_parts = self
            .parts
            .iter()
            .map(|part| match part {
                Part::Text(text) => Part::Text(truncate(text, max_text_chars)),
                Part::Data(data) => Part::Data(compact_json(data, max_json_chars)),
                Part::ToolCall(tool_call) => {
                    let call_limits = limits_for(&tool_call.tool_name);
                    let mut compacted_call = tool_call.clone();
                    compacted_call.input = match call_limits.total_chars {
                        Some(total) => cap_json_chars(&tool_call.input, total),
                        None => compact_json_with(
                            &tool_call.input,
                            call_limits.max_json_chars,
                            call_limits.json_preview_chars,
                        ),
                    };
                    Part::ToolCall(compacted_call)
                }
                Part::ToolResult(tool_result) => {
                    let kept = limits_for(&tool_result.tool_name);
                    // Do NOT `filter_for_save()` here. This history is the agent's
                    // OWN working memory — it's re-read in the SAME turn (via
                    // `get_execution_history`) so the agent can act on a tool's
                    // result, e.g. a human-in-the-loop checkpoint's approval
                    // (`{ approved: true, ... }`). Stripping `save: false` parts
                    // here blinds the agent to that data the instant it's
                    // produced (it `final`s instead of continuing). The
                    // `save: false` flag is a PERSISTENCE / chat-transcript
                    // concern and is honored where it belongs — `filter_for_save`
                    // in `add_message_to_task` (the chat DB) and
                    // `complete_external_tool_call` (the stored tool-call row).
                    // We still compact for SIZE (truncate long text/JSON, strip
                    // inline images). `parts_metadata` is dropped (`None`): the
                    // agent's working history doesn't need the save flags, and
                    // persistence filters off the ORIGINAL message's metadata
                    // (add_message_to_task), not this compacted copy. Keeping the
                    // usize-keyed map here also broke scratchpad de/serialization.
                    let compacted_tool_parts = if let Some(total) = kept.total_chars {
                        cap_parts_total(&tool_result.parts, total)
                    } else {
                        tool_result
                            .parts
                            .iter()
                            .map(|tool_part| {
                                match tool_part {
                            Part::Text(text) => Part::Text(truncate(text, kept.max_text_chars)),
                            Part::Data(data) => Part::Data(compact_json_with(
                                data,
                                kept.max_json_chars,
                                kept.json_preview_chars,
                            )),
                            Part::Image(image) if strip_inline_files => Part::Text(
                                "[Image omitted from history; use artifact/reference if needed]"
                                    .to_string(),
                            ),
                            Part::Image(image) => Part::Image(image.clone()),
                            other => other.clone(),
                        }
                            })
                            .collect()
                    };

                    Part::ToolResult(ToolResponse {
                        tool_call_id: tool_result.tool_call_id.clone(),
                        tool_name: tool_result.tool_name.clone(),
                        parts: compacted_tool_parts,
                        parts_metadata: None,
                    })
                }
                Part::Image(_) if strip_inline_files => {
                    Part::Text("[Image omitted from history to reduce context size]".to_string())
                }
                Part::Image(image) => Part::Image(image.clone()),
                Part::File(_) if strip_inline_files => {
                    Part::Text("[File omitted from history to reduce context size]".to_string())
                }
                Part::File(file) => Part::File(file.clone()),
                Part::Artifact(artifact) => Part::Artifact(artifact.clone()),
                Part::ResourceLink(link) => Part::ResourceLink(link.clone()),
            })
            .collect();

        Self {
            step_id: self.step_id.clone(),
            parts: compacted_parts,
            status: self.status.clone(),
            reason: self.reason.as_ref().map(|r| truncate(r, max_text_chars)),
            timestamp: self.timestamp,
        }
    }

    /// Maximum tokens for a single tool result in the scratchpad.
    pub const MAX_TOOL_RESULT_TOKENS: usize = 500;

    /// Ensure the result has at least one part. If empty, injects a "[No output]" guard.
    pub fn with_empty_guard(mut self) -> Self {
        if self.parts.is_empty() {
            self.parts.push(Part::Text("[No output]".to_string()));
        }
        self
    }

    /// Compact for storage. Truncates oversized text/JSON but **keeps inline
    /// images and files**, so the very next planning turn can still see the
    /// image a tool just returned. Display-time compaction
    /// (`compact_for_history`, called by the formatter for non-latest
    /// scratchpad entries) is what strips images from the rolling context.
    pub fn compact_for_storage(&self) -> Self {
        self.compact_for_history_with(false).with_empty_guard()
    }

    /// Compact for storage within a run's own `limits` (sized from its
    /// model's window); the calls and results of the tools `preserved`
    /// returns limits for (person tools) are compacted with those. Keeps
    /// inline images and files, as [`Self::compact_for_storage`] does.
    pub fn compact_for_storage_within(
        &self,
        limits: CompactLimits,
        preserved: &dyn Fn(&str) -> Option<CompactLimits>,
    ) -> Self {
        self.compact_with(false, limits, preserved)
            .with_empty_guard()
    }
}

#[derive(Debug, Clone, JsonSchema, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionStatus {
    Success,
    Failed,
    Rejected,
    InputRequired,
}

impl From<ExecutionStatus> for TaskStatus {
    fn from(val: ExecutionStatus) -> Self {
        match val {
            ExecutionStatus::Success => TaskStatus::Completed,
            ExecutionStatus::Failed => TaskStatus::Failed,
            ExecutionStatus::Rejected => TaskStatus::Canceled,
            ExecutionStatus::InputRequired => TaskStatus::InputRequired,
        }
    }
}

pub enum ToolResultWithSkip {
    ToolResult(ToolResponse),
    // Skip tool call if it is external
    Skip {
        tool_call_id: String,
        reason: String,
    },
}

pub fn from_tool_results(tool_results: Vec<ToolResultWithSkip>) -> Vec<Part> {
    tool_results
        .iter()
        .filter_map(|result| match result {
            ToolResultWithSkip::ToolResult(tool_result) => {
                // Simply extract parts from the tool response
                Some(tool_result.parts.clone())
            }
            _ => None,
        })
        .flatten()
        .collect()
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ContextUsage {
    pub tokens: u32,
    pub input_tokens: u32,
    pub output_tokens: u32,
    /// Tokens read from provider cache (e.g., Anthropic prompt caching)
    #[serde(default)]
    pub cached_tokens: u32,
    pub current_iteration: usize,
    pub context_size: ContextSize,
    /// Model used for LLM calls in this context
    #[serde(default)]
    pub model: Option<String>,
    /// Per-component token budget tracking for context optimization
    #[serde(default)]
    pub context_budget: ContextBudget,
    /// Snapshot taken at the start of each step — used to compute per-step deltas
    #[serde(default)]
    pub step_input_start: u32,
    #[serde(default)]
    pub step_output_start: u32,
    #[serde(default)]
    pub step_cached_start: u32,
}

/// Tracks token usage by component for context optimization.
///
/// Each field represents the estimated token count for a specific component
/// of the prompt. This enables:
/// - Monitoring which components consume the most context
/// - Triggering compaction when utilization exceeds thresholds
/// - Informing deferred loading decisions (tools, skills)
/// - API-side prompt caching optimization
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ContextBudget {
    /// Static system prompt tokens (cacheable across sessions)
    pub system_prompt_static_tokens: usize,
    /// Dynamic system prompt tokens (per-session: env, memory, hooks)
    pub system_prompt_dynamic_tokens: usize,
    /// Tool schema tokens (full schemas for core tools)
    pub tool_schema_tokens: usize,
    /// Deferred tool listing tokens (name + description only)
    pub deferred_tool_tokens: usize,
    /// Skill listing tokens in system prompt
    pub skill_listing_tokens: usize,
    /// Conversation history tokens (all messages)
    pub conversation_tokens: usize,
    /// Tool result tokens in current turn
    pub tool_result_tokens: usize,
    /// Total estimated context window size for the model
    pub context_window_size: usize,
    /// Whether the static prompt prefix hash has changed (cache bust)
    pub static_prefix_cache_hit: bool,
    /// Hash of the static system prompt prefix for cache tracking
    #[serde(default)]
    pub static_prefix_hash: Option<String>,
}

impl ContextBudget {
    /// Total tokens currently consumed across all components
    pub fn total_tokens(&self) -> usize {
        self.system_prompt_static_tokens
            + self.system_prompt_dynamic_tokens
            + self.tool_schema_tokens
            + self.deferred_tool_tokens
            + self.skill_listing_tokens
            + self.conversation_tokens
            + self.tool_result_tokens
    }

    /// Context utilization as a percentage (0.0 - 1.0)
    pub fn utilization(&self) -> f64 {
        if self.context_window_size == 0 {
            return 0.0;
        }
        self.total_tokens() as f64 / self.context_window_size as f64
    }

    /// Remaining tokens available in the context window
    pub fn remaining_tokens(&self) -> usize {
        self.context_window_size.saturating_sub(self.total_tokens())
    }

    /// Whether context utilization exceeds the warning threshold (80%)
    pub fn is_warning(&self) -> bool {
        self.utilization() > 0.80
    }

    /// Whether context utilization exceeds the critical threshold (90%)
    pub fn is_critical(&self) -> bool {
        self.utilization() > 0.90
    }

    /// Tokens saved by deferring tools (vs loading all schemas)
    pub fn deferred_savings(&self) -> usize {
        // This would be set externally by comparing full vs deferred tool tokens
        0 // Placeholder - actual savings tracked by tool resolution
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ContextSize {
    pub message_count: usize,
    pub message_chars: usize,
    pub message_estimated_tokens: usize,
    pub execution_history_count: usize,
    pub execution_history_chars: usize,
    pub execution_history_estimated_tokens: usize,
    pub scratchpad_chars: usize,
    pub scratchpad_estimated_tokens: usize,
    pub total_chars: usize,
    pub total_estimated_tokens: usize,
    /// Per-agent context size breakdown
    pub agent_breakdown: std::collections::HashMap<String, AgentContextSize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AgentContextSize {
    pub agent_id: String,
    pub task_count: usize,
    pub execution_history_count: usize,
    pub execution_history_chars: usize,
    pub execution_history_estimated_tokens: usize,
    pub scratchpad_chars: usize,
    pub scratchpad_estimated_tokens: usize,
}

/// Enriched execution history entry that includes context metadata
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutionHistoryEntry {
    pub thread_id: String, // Conversation context
    pub task_id: String,   // Individual user task/request
    pub run_id: String,    // Specific execution strand
    pub execution_result: ExecutionResult,
    pub stored_at: i64, // When this was stored
}

/// Entry for scratchpad formatting
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScratchpadEntry {
    pub timestamp: i64,
    #[serde(flatten)]
    pub entry_type: ScratchpadEntryType,
    pub task_id: String,
    #[serde(default)]
    pub parent_task_id: Option<String>,
    pub entry_kind: Option<String>,
}

/// Type of scratchpad entry - only for Thought/Action/Observation tracking
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type", content = "data")]
pub enum ScratchpadEntryType {
    #[serde(rename = "task")]
    Task(Vec<Part>),
    #[serde(rename = "plan")]
    PlanStep(PlanStep),
    #[serde(rename = "execution")]
    Execution(ExecutionHistoryEntry),
    /// Compressed summary produced by Tier 2 (semantic) compaction
    #[serde(rename = "summary")]
    Summary(CompactionSummary),
    /// Skill content re-injected after compaction
    #[serde(rename = "skill_context")]
    SkillContext(SkillContextEntry),
}

/// Skill content re-injected after compaction to preserve agent instructions
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillContextEntry {
    /// Skill identifier
    pub skill_id: String,
    /// Full skill content (markdown)
    pub content: String,
    /// Timestamp when this was re-injected
    pub reinjected_at: i64,
}

/// Summary produced by semantic compaction of older scratchpad entries
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompactionSummary {
    /// LLM-generated summary of compacted history
    pub summary_text: String,
    /// Number of entries that were summarized
    pub entries_summarized: usize,
    /// Timestamp range of summarized entries
    pub from_timestamp: i64,
    pub to_timestamp: i64,
    /// Token count saved by this compaction
    pub tokens_saved: usize,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_scratchpad_large_observation_issue() {
        println!("=== TESTING LARGE DATA OBSERVATION IN SCRATCHPAD ===");

        // Create a very large tool response observation (similar to search results)
        let large_data = json!({
            "results": (0..100).map(|i| json!({
                "id": i,
                "name": format!("Minister {}", i),
                "email": format!("minister{}@gov.sg", i),
                "portfolio": format!("Ministry of Complex Affairs {}", i),
                "biography": format!("Very long biography text that goes on and on for minister {} with lots of details about their career, education, achievements, and political history. This is intentionally verbose to demonstrate the issue with large content in scratchpad observations.", i),
            })).collect::<Vec<_>>()
        });

        println!(
            "Large data size: {} bytes",
            serde_json::to_string(&large_data).unwrap().len()
        );

        // Test 1: Direct Part::Data (BROKEN - causes scratchpad bloat)
        let execution_result_data = ExecutionResult {
            step_id: "test-step-1".to_string(),
            parts: vec![Part::Data(large_data.clone())],
            status: ExecutionStatus::Success,
            reason: None,
            timestamp: 1234567890,
        };

        let observation_data = execution_result_data.as_observation();
        println!(
            "🚨 BROKEN: Direct Part::Data observation size: {} chars",
            observation_data.len()
        );
        println!(
            "Preview (first 200 chars): {}",
            &observation_data.chars().take(200).collect::<String>()
        );

        // Test 2: File metadata (GOOD - concise)
        let file_metadata = crate::filesystem::FileMetadata {
            file_id: "large-search-results.json".to_string(),
            relative_path: "thread123/task456/large-search-results.json".to_string(),
            size: serde_json::to_string(&large_data).unwrap().len() as u64,
            content_type: Some("application/json".to_string()),
            original_filename: Some("search_results.json".to_string()),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            checksum: Some("abc123".to_string()),
            stats: None,
            preview: Some("JSON search results with 100 minister entries".to_string()),
        };

        let execution_result_file = ExecutionResult {
            step_id: "test-step-2".to_string(),
            parts: vec![Part::Artifact(file_metadata)],
            status: ExecutionStatus::Success,
            reason: None,
            timestamp: 1234567890,
        };

        let observation_file = execution_result_file.as_observation();
        println!(
            "✅ GOOD: File metadata observation size: {} chars",
            observation_file.len()
        );
        println!("Content: {}", observation_file);

        // Demonstrate the problem
        println!("\n=== SCRATCHPAD IMPACT ===");
        println!(
            "❌ Direct approach adds {} chars to scratchpad (CAUSES LOOPS!)",
            observation_data.len()
        );
        println!(
            "✅ File metadata adds only {} chars to scratchpad",
            observation_file.len()
        );
        println!(
            "💡 Size reduction: {:.1}%",
            (1.0 - (observation_file.len() as f64 / observation_data.len() as f64)) * 100.0
        );

        // This test shows the fix is working - observations are now truncated
        assert!(observation_data.len() < 1000, "Large data is now truncated"); // Fixed expectation
        assert!(
            observation_file.len() < 300,
            "File metadata stays reasonably concise"
        ); // Updated for detailed format

        println!("\n🚨 CONCLUSION: as_observation() needs to truncate large Part::Data!");
    }

    #[test]
    fn test_observation_truncation_fix() {
        println!("=== TESTING OBSERVATION TRUNCATION FIX ===");

        // Test large data truncation
        let large_data = json!({
            "big_array": (0..200).map(|i| format!("item_{}", i)).collect::<Vec<_>>()
        });

        let execution_result = ExecutionResult {
            step_id: "test-truncation".to_string(),
            parts: vec![Part::Data(large_data)],
            status: ExecutionStatus::Success,
            reason: None,
            timestamp: 1234567890,
        };

        let observation = execution_result.as_observation();
        println!("Truncated observation size: {} chars", observation.len());
        println!("Content: {}", observation);

        // Should be truncated and include total char count
        assert!(
            observation.len() < 600,
            "Observation should be truncated to <600 chars"
        );
        assert!(
            observation.contains("truncated"),
            "Should indicate truncation"
        );
        assert!(
            observation.contains("total chars"),
            "Should show total char count"
        );

        // Test long text truncation
        let long_text = "This is a very long text. ".repeat(100);
        let text_result = ExecutionResult {
            step_id: "test-text-truncation".to_string(),
            parts: vec![Part::Text(long_text.clone())],
            status: ExecutionStatus::Success,
            reason: None,
            timestamp: 1234567890,
        };

        let text_observation = text_result.as_observation();
        println!("Text observation size: {} chars", text_observation.len());
        assert!(
            text_observation.len() < 1100,
            "Text should be truncated to ~1000 chars"
        );
        if long_text.len() > 1000 {
            assert!(
                text_observation.contains("truncated"),
                "Long text should be truncated"
            );
        }

        println!("✅ Observation truncation is working!");
    }

    #[test]
    fn test_compact_for_history_keeps_save_false_but_truncates_large_parts() {
        let mut parts_metadata = std::collections::HashMap::new();
        parts_metadata.insert(
            1,
            crate::PartMetadata {
                save: false,
                ..Default::default()
            },
        );

        let tool_response = ToolResponse {
            tool_call_id: "call-1".to_string(),
            tool_name: "search".to_string(),
            parts: vec![
                Part::Data(json!({"small": "kept"})),
                Part::Data(json!({"secret": "do not persist"})),
            ],
            parts_metadata: Some(parts_metadata),
        };

        let huge = "x".repeat(6_000);
        let execution_result = ExecutionResult {
            step_id: "step-1".to_string(),
            parts: vec![
                Part::Text("y".repeat(2_500)),
                Part::Data(json!({"huge": huge})),
                Part::ToolResult(tool_response),
            ],
            status: ExecutionStatus::Success,
            reason: Some("z".repeat(2_500)),
            timestamp: 0,
        };

        let compacted = execution_result.compact_for_history();

        assert_eq!(compacted.parts.len(), 3);
        let text = match &compacted.parts[0] {
            Part::Text(value) => value,
            other => panic!("unexpected part: {:?}", other),
        };
        assert!(text.contains("[truncated"));

        let data = match &compacted.parts[1] {
            Part::Data(value) => value,
            other => panic!("unexpected part: {:?}", other),
        };
        assert_eq!(data["truncated"], json!(true));

        let tool = match &compacted.parts[2] {
            Part::ToolResult(value) => value,
            other => panic!("unexpected part: {:?}", other),
        };
        // save:false parts are KEPT in the agent's history (it's the agent's own
        // working memory; save:false is a persistence-only concern filtered off
        // the original message elsewhere). parts_metadata is dropped from the
        // compacted copy (not needed here; keeping the usize-keyed map broke
        // scratchpad serialization).
        assert_eq!(tool.parts.len(), 2);
        assert!(tool.parts_metadata.is_none());
    }

    #[test]
    fn test_context_budget_total_tokens() {
        let budget = ContextBudget {
            system_prompt_static_tokens: 3000,
            system_prompt_dynamic_tokens: 2000,
            tool_schema_tokens: 5000,
            deferred_tool_tokens: 200,
            skill_listing_tokens: 500,
            conversation_tokens: 10000,
            tool_result_tokens: 1000,
            context_window_size: 200_000,
            static_prefix_cache_hit: false,
            static_prefix_hash: None,
        };

        assert_eq!(budget.total_tokens(), 21700);
        assert!((budget.utilization() - 0.1085).abs() < 0.001);
        assert_eq!(budget.remaining_tokens(), 178300);
        assert!(!budget.is_warning());
        assert!(!budget.is_critical());
    }

    #[test]
    fn test_context_budget_warning_threshold() {
        let budget = ContextBudget {
            conversation_tokens: 85000,
            context_window_size: 100_000,
            ..Default::default()
        };
        assert!(budget.is_warning());
        assert!(!budget.is_critical());
    }

    #[test]
    fn test_context_budget_critical_threshold() {
        let budget = ContextBudget {
            conversation_tokens: 95000,
            context_window_size: 100_000,
            ..Default::default()
        };
        assert!(budget.is_warning());
        assert!(budget.is_critical());
    }

    #[test]
    fn test_context_budget_zero_window() {
        let budget = ContextBudget::default();
        assert_eq!(budget.utilization(), 0.0);
        assert_eq!(budget.remaining_tokens(), 0);
    }
}
