use anyhow::Context;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{self, Value, json};
use std::default::Default;
use std::{collections::HashMap, time::SystemTime};
use utoipa::ToSchema;

use crate::filesystem::FileMetadata;

use crate::events::AgentEventType;

/// Token usage breakdown from an LLM call.
#[derive(Debug, Clone, Serialize, Deserialize, Default, JsonSchema, ToSchema)]
pub struct TokenUsage {
    #[serde(default)]
    pub input_tokens: u32,
    #[serde(default)]
    pub output_tokens: u32,
    #[serde(default)]
    pub total_tokens: u32,
}

/// External tool that delegates execution to the frontend
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, ToSchema)]
pub struct ExternalTool {
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub parameters: serde_json::Value,
    #[serde(default)]
    pub is_final: bool,
    /// Detailed usage instructions injected into the system prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    /// The client says this tool waits on a person (`"approval"` or
    /// `"question"`), e.g. a `confirm_plan` the user answers. The run keeps
    /// its latest calls and results through compaction (a few, each capped).
    ///
    /// It is the client's claim, never proof that a person answered: nothing
    /// about how the call is answered or authorised changes (whether the
    /// answer comes from a person is still decided from the caller's token,
    /// `ResumeHook::caller_is_person`), the client still answers the call,
    /// the run parks as for any client tool, and the repeated-call guard
    /// treats it like any other tool. It holds for the request that sends it,
    /// and for that request's sub-agents, which share its client tools (the
    /// same client answers them).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waits_on_person: Option<ClientPersonWait>,
}

/// What a client tool waits on, when its definition says it waits on a
/// person ([`ExternalTool::waits_on_person`]).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ClientPersonWait {
    /// The person approves or rejects (e.g. a plan).
    Approval,
    /// The person answers a question.
    Question,
}

#[async_trait::async_trait]
impl crate::Tool for ExternalTool {
    fn get_name(&self) -> String {
        self.name.clone()
    }

    fn get_description(&self) -> String {
        self.description.clone()
    }

    fn get_parameters(&self) -> serde_json::Value {
        self.parameters.clone()
    }

    fn is_external(&self) -> bool {
        true // ExternalTool is always external by definition
    }

    fn is_final(&self) -> bool {
        self.is_final
    }

    fn prompt(&self) -> Option<String> {
        self.prompt.clone()
    }

    fn client_waits_on_person(&self) -> Option<ClientPersonWait> {
        self.waits_on_person
    }

    async fn execute(
        &self,
        _tool_call: crate::ToolCall,
        _context: std::sync::Arc<crate::ToolContext>,
    ) -> Result<Vec<crate::Part>, anyhow::Error> {
        // External tools are handled by the frontend, not executed in Rust
        Err(anyhow::anyhow!(
            "External tools cannot be executed directly in Rust"
        ))
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, JsonSchema, ToSchema)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub examples: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<serde_json::Value>,
    /// Detailed usage instructions injected into the system prompt.
    /// Tells the LLM HOW to use this tool (behavioral guidelines, not just schema).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
}

impl From<ToolDefinition> for async_openai::types::chat::ChatCompletionTools {
    fn from(definition: ToolDefinition) -> Self {
        async_openai::types::chat::ChatCompletionTools::Function(
            async_openai::types::chat::ChatCompletionTool {
                function: async_openai::types::chat::FunctionObject {
                    name: definition.name,
                    description: Some(definition.description),
                    parameters: Some(definition.parameters),
                    strict: None,
                },
            },
        )
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, JsonSchema, PartialEq, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MessageRole {
    /// Represents a system message.
    System,
    /// Represents a message from the assistant.
    Assistant,
    /// Represents a message from the user.
    User,
    /// Represents a message from a tool.
    Tool,
    /// Represents a developer message for adding context.
    /// Maps to "developer" for OpenAI, "user" for other providers.
    /// Hidden in UI by default, shown only in debug mode.
    Developer,
}

impl From<async_openai::types::chat::Role> for MessageRole {
    fn from(role: async_openai::types::chat::Role) -> Self {
        match role {
            async_openai::types::chat::Role::User => MessageRole::User,
            async_openai::types::chat::Role::Assistant => MessageRole::Assistant,
            async_openai::types::chat::Role::System => MessageRole::System,
            async_openai::types::chat::Role::Tool => MessageRole::Tool,
            // Note: Developer role is handled via catch-all since async_openai
            // may not have the Developer variant yet
            _ => MessageRole::Assistant,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, JsonSchema, PartialEq)]
#[serde(rename_all = "snake_case", tag = "part_type", content = "data")]
#[allow(clippy::large_enum_variant)]
pub enum Part {
    Text(String),
    ToolCall(ToolCall),
    ToolResult(ToolResponse),
    Image(FileType),
    File(FileType),
    Data(Value),
    /// Artifact stored in filesystem - reference + metadata for large content
    Artifact(FileMetadata),
    /// MCP resource reference returned by a tool. Used to surface
    /// `ui://`-scheme resources from MCP-Apps tools so chat hosts (distrijs,
    /// Claude, ChatGPT) can fetch and render them in a sandboxed iframe
    /// instead of seeing only the flattened text fallback.
    ResourceLink(ResourceLink),
}

impl Part {
    pub fn type_name(&self) -> String {
        match self {
            Part::Text(_) => "text".to_string(),
            Part::ToolCall(_) => "tool_call".to_string(),
            Part::ToolResult(_) => "tool_result".to_string(),
            Part::Image(_) => "image".to_string(),
            Part::File(_) => "file".to_string(),
            Part::Data(_) => "data".to_string(),
            Part::Artifact(_) => "artifact".to_string(),
            Part::ResourceLink(_) => "resource_link".to_string(),
        }
    }
}

/// MCP resource reference. Mirrors the shape an MCP server returns under
/// `tools/call`'s `content[].resource`, plus the `_meta` blob that hosts use
/// to discover MCP-Apps UI capabilities (`_meta.ui.resourceUri`).
#[derive(Debug, Serialize, Deserialize, Clone, JsonSchema, PartialEq)]
pub struct ResourceLink {
    /// Resource URI (e.g. `ui://zippy/new/<id>` for MCP-Apps).
    pub uri: String,
    /// MIME type the server claims for this resource. MCP-Apps hosts look
    /// for `text/html;profile=mcp-app` to decide whether to iframe it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    /// Optional text fallback to show to users / models when the host can't
    /// render the resource (e.g. CLI clients).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Server-supplied `_meta` object. Hosts inspect `_meta.ui.resourceUri`
    /// + sizing hints here without us having to model every MCP extension.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<Value>,
}

/// Instruction for how to handle additional parts
#[derive(Debug, Serialize, Deserialize, Clone, JsonSchema, PartialEq, Eq, ToSchema)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub enum AdditionalPartsInstruction {
    /// Replace existing additional parts with new ones
    #[default]
    Replace,
    /// Append new parts to existing ones
    Append,
}

/// Structure for managing additional user message parts
/// This allows control over how parts are added and whether artifacts should be expanded
#[derive(Debug, Serialize, Deserialize, Clone, JsonSchema, Default, ToSchema)]
pub struct AdditionalParts {
    /// The parts to include in the user message
    #[schema(value_type = Vec<Object>)]
    pub parts: Vec<Part>,
    /// Whether to replace or append to existing parts
    #[serde(default)]
    pub instruction: AdditionalPartsInstruction,
    /// If true, artifacts will be expanded to their actual content (e.g., image artifacts become Part::Image)
    #[serde(default)]
    pub include_artifacts: bool,
}

/// Metadata for individual message parts.
/// Used to control part behavior such as persistence and rendering.
#[derive(Debug, Serialize, Deserialize, Clone, JsonSchema, Default, PartialEq, ToSchema)]
pub struct PartMetadata {
    /// If false, this part will be filtered out before saving to the database.
    /// Useful for ephemeral/dynamic content that should only be sent in the current turn.
    /// Defaults to true.
    #[serde(default = "default_save")]
    pub save: bool,
    /// If true, this part is "developer context" — the model still receives it,
    /// but chat UIs should skip it when rendering the message. Independent of
    /// `save`: a developer part can still be persisted (so it stays in the
    /// model's conversation history across turns) while never appearing in the
    /// transcript. Common pairing for big inline payloads (e.g. attached
    /// images, dumped context blocks): `{ developer: true, save: false }`.
    /// Defaults to false.
    #[serde(default)]
    pub developer: bool,
}

impl PartMetadata {
    /// True when this entry carries no information: saved, not developer-only.
    pub fn is_default(&self) -> bool {
        self.save && !self.developer
    }
}

fn default_save() -> bool {
    true
}

fn default_message_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn default_created_at() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Mapping of part indices to their metadata.
/// Used in message metadata to specify per-part behavior.
pub type PartsMetadata = std::collections::HashMap<usize, PartMetadata>;

#[derive(Debug, Serialize, Deserialize, Clone, JsonSchema, ToSchema)]
pub struct Message {
    /// On deserialize, defaults to a fresh UUID when omitted — LLM-emitted
    /// payloads (`invoke_agent` targets, etc.) don't fill this. Always
    /// present on serialize.
    #[serde(default = "default_message_id")]
    pub id: String,
    pub name: Option<String>,
    pub role: MessageRole,
    #[schema(value_type = Vec<Object>)]
    pub parts: Vec<Part>,
    /// Defaults to current epoch-ms when omitted on deserialize.
    #[serde(default = "default_created_at")]
    pub created_at: i64,
    /// The ID of the agent that generated this message (for Assistant messages)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// Per-part metadata, keyed by part index.
    /// Parts with `save: false` are filtered out before saving to the database;
    /// the remaining non-default entries (e.g. `developer: true`) are persisted,
    /// re-indexed to the saved parts, so history replays them like the live turn.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub parts_metadata: Option<PartsMetadata>,
    /// True on the one assistant message that carries the turn's final answer
    /// (the `final` tool's result). Earlier same-turn assistant text is a draft.
    #[serde(skip_serializing_if = "std::ops::Not::not", default)]
    pub is_final: bool,
}

impl Default for Message {
    fn default() -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            role: MessageRole::User,
            name: None,
            parts: vec![],
            created_at: chrono::Utc::now().timestamp_millis(),
            agent_id: None,
            parts_metadata: None,
            is_final: false,
        }
    }
}
impl Message {
    pub fn user(task: String, name: Option<String>) -> Self {
        Self {
            role: MessageRole::User,
            name,
            parts: vec![Part::Text(task)],
            ..Default::default()
        }
    }
    pub fn system(task: String, name: Option<String>) -> Self {
        Self {
            role: MessageRole::System,
            name,
            parts: vec![Part::Text(task)],
            ..Default::default()
        }
    }

    pub fn assistant(task: String, name: Option<String>) -> Self {
        Self {
            role: MessageRole::Assistant,
            name,
            parts: vec![Part::Text(task)],
            ..Default::default()
        }
    }

    /// The turn's final answer. Its id is derived from the task id, so the
    /// persisted message and the live SSE trailing frame share one id.
    pub fn final_answer(task_id: &str, text: String) -> Self {
        Self {
            id: Self::final_answer_id(task_id),
            role: MessageRole::Assistant,
            parts: vec![Part::Text(text)],
            is_final: true,
            ..Default::default()
        }
    }

    pub fn final_answer_id(task_id: &str) -> String {
        uuid::Uuid::new_v5(
            &uuid::Uuid::NAMESPACE_OID,
            format!("{task_id}:final").as_bytes(),
        )
        .to_string()
    }

    pub fn developer(task: String, name: Option<String>) -> Self {
        Self {
            role: MessageRole::Developer,
            name,
            parts: vec![Part::Text(task)],
            ..Default::default()
        }
    }
    pub fn tool_response(
        tool_call_id: String,
        tool_name: String,
        result: &serde_json::Value,
    ) -> Self {
        Self {
            parts: vec![Part::ToolResult(ToolResponse::direct(
                tool_call_id,
                tool_name,
                result.clone(),
            ))],
            ..Default::default()
        }
    }

    pub fn as_text(&self) -> Option<String> {
        let parts = self
            .parts
            .iter()
            .filter_map(|part| match part {
                Part::Text(text) => Some(text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        if !parts.is_empty() {
            Some(parts.join("\n\n"))
        } else {
            None
        }
    }

    pub fn tool_calls(&self) -> Vec<ToolCall> {
        let mut tool_calls = vec![];
        for part in self.parts.iter() {
            if let Part::ToolCall(tool_call) = part {
                tool_calls.push(tool_call.clone());
            }
        }
        tool_calls
    }

    pub fn tool_responses(&self) -> Vec<ToolResponse> {
        let mut tool_responses = vec![];
        for part in self.parts.iter() {
            if let Part::ToolResult(tool_response) = part {
                tool_responses.push(tool_response.clone());
            }
        }
        tool_responses
    }

    pub fn has_tool_response(&self) -> bool {
        self.parts
            .iter()
            .any(|part| matches!(part, Part::ToolResult(_)))
    }

    /// Filter parts based on metadata, returning a new Message with only saveable parts.
    /// Parts with `save: false` in the parts_metadata will be filtered out.
    /// If parts_metadata is None, all parts are included.
    pub fn filter_for_save(&self, parts_metadata: Option<&PartsMetadata>) -> Self {
        let mut message = self.clone();
        message.parts_metadata = parts_metadata.cloned();
        message.retain_parts(|index, _| {
            parts_metadata
                .and_then(|meta| meta.get(&index))
                .map(|meta| meta.save)
                .unwrap_or(true) // Default to save=true if not specified
        })
    }

    /// Keep only the parts matching `keep`, re-indexing `parts_metadata` to
    /// the kept parts. Entries left at their defaults are dropped, and an
    /// empty map becomes `None`.
    pub fn retain_parts(&self, keep: impl Fn(usize, &Part) -> bool) -> Self {
        let mut parts = Vec::new();
        let mut parts_metadata = PartsMetadata::new();
        for (index, part) in self.parts.iter().enumerate() {
            if !keep(index, part) {
                continue;
            }
            if let Some(meta) = self
                .parts_metadata
                .as_ref()
                .and_then(|m| m.get(&index))
                .filter(|meta| !meta.is_default())
            {
                parts_metadata.insert(parts.len(), meta.clone());
            }
            parts.push(part.clone());
        }

        Self {
            parts,
            parts_metadata: (!parts_metadata.is_empty()).then_some(parts_metadata),
            ..self.clone()
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum TaskMessage {
    Message(Message),
    Event(TaskEvent),
}

impl TaskMessage {
    pub fn created_at(&self) -> i64 {
        match self {
            TaskMessage::Message(message) => message.created_at,
            TaskMessage::Event(event) => event.created_at,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, JsonSchema, Default, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum ToolCallStatus {
    #[default]
    Pending,
    Running,
    Completed,
    Failed,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct TaskEvent {
    pub event: AgentEventType,
    pub created_at: i64,
    pub is_final: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default, JsonSchema, ToSchema)]
pub struct AgentPlan {
    pub steps: Vec<PlanStep>,
    pub reasoning: Option<String>,
}
impl AgentPlan {
    pub fn new(steps: Vec<PlanStep>) -> Self {
        Self {
            steps,
            reasoning: None,
        }
    }
}

/// Plan step for execution
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, ToSchema)]
#[serde(rename_all = "snake_case")]
pub struct PlanStep {
    pub id: String,
    pub thought: Option<String>,
    pub action: Action,
}

/// Action can be either a tool call or an LLM call
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, ToSchema)]
#[serde(untagged)]
pub enum Action {
    ToolCalls { tool_calls: Vec<ToolCall> },
    Code { code: String, language: String },
}

#[derive(Debug, Serialize, Deserialize, Clone, JsonSchema, PartialEq, ToSchema)]
pub struct ToolResponse {
    pub tool_call_id: String,
    pub tool_name: String,
    /// Content as parts - automatically converts large content to Part::Artifact
    #[schema(value_type = Vec<Object>)]
    pub parts: Vec<Part>,
    /// Metadata for parts (e.g., which parts to save)
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub parts_metadata: Option<PartsMetadata>,
}

impl ToolResponse {
    /// Create a ToolResponse with direct content (simple parts, no conversion)
    pub fn direct(tool_call_id: String, tool_name: String, result: serde_json::Value) -> Self {
        Self {
            tool_call_id,
            tool_name,
            parts: vec![Part::Data(result)],
            parts_metadata: None,
        }
    }

    /// Create a ToolResponse from parts (allows for pre-converted artifacts)
    pub fn from_parts(tool_call_id: String, tool_name: String, parts: Vec<Part>) -> Self {
        Self {
            tool_call_id,
            tool_name,
            parts,
            parts_metadata: None,
        }
    }

    /// Filter parts based on metadata, returning a new ToolResponse with only saveable parts.
    /// Parts with `save: false` in the parts_metadata will be filtered out.
    /// If parts_metadata is None, all parts are included.
    pub fn filter_for_save(&self) -> Self {
        let parts_metadata = match &self.parts_metadata {
            Some(meta) => meta,
            None => return self.clone(),
        };

        let filtered_parts: Vec<Part> = self
            .parts
            .iter()
            .cloned()
            .enumerate()
            .filter(|(index, _)| {
                parts_metadata
                    .get(index)
                    .map(|meta| meta.save)
                    .unwrap_or(true) // Default to save=true if not specified
            })
            .map(|(_, part)| part)
            .collect();

        Self {
            tool_call_id: self.tool_call_id.clone(),
            tool_name: self.tool_name.clone(),
            parts: filtered_parts,
            parts_metadata: None, // Don't persist parts_metadata
        }
    }

    /// Get all artifacts from this response
    pub fn get_artifacts(&self) -> Vec<&FileMetadata> {
        self.parts
            .iter()
            .filter_map(|part| {
                if let Part::Artifact(artifact) = part {
                    Some(artifact)
                } else {
                    None
                }
            })
            .collect()
    }

    /// Legacy method for backward compatibility - will be deprecated
    pub fn result(&self) -> serde_json::Value {
        // If there's only one part, return it directly for backward compatibility
        if self.parts.len() == 1 {
            match &self.parts[0] {
                Part::Text(text) => serde_json::Value::String(text.clone()),
                Part::Data(data) => data.clone(),
                Part::Artifact(artifact) => {
                    // Return artifact metadata for backward compatibility
                    serde_json::json!({
                        "artifact_reference": {
                            "file_id": artifact.file_id,
                            "size": artifact.size,
                            "preview": artifact.preview,
                            "summary": artifact.summary()
                        }
                    })
                }
                _ => serde_json::json!({"unsupported_part_type": "legacy_method_deprecated"}),
            }
        } else {
            // Multiple parts - return as array
            serde_json::json!(self.parts)
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, JsonSchema, Default, ToSchema, PartialEq)]
pub struct Task {
    pub id: String,
    pub thread_id: String,
    pub parent_task_id: Option<String>,
    pub status: TaskStatus,
    pub created_at: i64,
    pub updated_at: i64,
    /// What the task is, in plain words ("Create lessons: unit 3, 1A").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The kind it was started as: the agent file's `[task] kind`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// The agent that runs it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// Labels, each `key:value` (or a bare word).
    #[serde(default)]
    pub tags: Vec<String>,
    /// Who started it, in the host's own format (a user id or an end user's
    /// key), set from the token by the start route, never from a parameter.
    /// A durable run that stored no inputs is continued only by this starter,
    /// as the host's `ResumeHook::continues_in_person` decides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_by: Option<String>,
    /// How it was started (`api`, `batch`, `chat`, …).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
    /// Short number, rising per workspace (per store in the standalone server).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub n: Option<i64>,
    /// What the task made elsewhere: each tool result's top-level `outputs`. A cache of
    /// those tool results (merged by kind+id as they come), stored so a list need not
    /// rebuild it from the thread's events.
    #[serde(default)]
    pub outputs: Vec<TaskOutput>,
}

/// One thing a task made, named by a tool result's top-level `outputs`
/// (`{"outputs": [{"kind": "lesson", "id": "42", "title": "…", "url": "…"}]}`).
#[derive(Debug, Serialize, Deserialize, Clone, JsonSchema, Default, ToSchema, PartialEq)]
pub struct TaskOutput {
    pub kind: String,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

impl TaskOutput {
    /// The `outputs` a tool result names: a data part's `outputs`, or a text
    /// part's when the text is a JSON object. An entry without a `kind` and an
    /// `id` is skipped; a numeric id is kept as text. At most [`Self::MAX_OUTPUTS`].
    pub fn in_parts(parts: &[Part]) -> Vec<TaskOutput> {
        let mut found = Vec::new();
        for part in parts {
            let value = match part {
                Part::Data(v) => Some(v.clone()),
                Part::Text(t) if t.trim_start().starts_with('{') => serde_json::from_str(t).ok(),
                _ => None,
            };
            if let Some(list) = value
                .as_ref()
                .and_then(|v| v.get("outputs"))
                .and_then(Value::as_array)
            {
                found.extend(list.iter().filter_map(Self::from_value));
            }
        }
        found.truncate(Self::MAX_OUTPUTS);
        found
    }

    /// An entry a tool result names, when it is well formed: `kind` and `id` of at most
    /// [`Self::MAX_FIELD`] characters, a `title` cut to that length, and a `url` only when
    /// it is `https:` or `http:` (a tool result is not trusted: clients render the url as
    /// a link, so a `javascript:` url is dropped).
    fn from_value(v: &Value) -> Option<TaskOutput> {
        let text = |k: &str| match v.get(k)? {
            Value::String(s) if !s.is_empty() => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        };
        let short = |s: String| (s.chars().count() <= Self::MAX_FIELD).then_some(s);
        let url = text("url").filter(|u| {
            let lower = u.trim().to_ascii_lowercase();
            u.len() <= Self::MAX_URL && (lower.starts_with("https://") || lower.starts_with("http://"))
        });
        Some(TaskOutput {
            kind: short(text("kind")?)?,
            id: short(text("id")?)?,
            title: text("title").map(|t| t.chars().take(Self::MAX_FIELD).collect()),
            url,
        })
    }

    /// Longest `kind`, `id` and `title`.
    pub const MAX_FIELD: usize = 200;
    /// Longest `url`.
    pub const MAX_URL: usize = 2048;
    /// Most outputs one task keeps.
    pub const MAX_OUTPUTS: usize = 100;

    /// `existing` with `new` added; an output already there (same kind and id)
    /// is replaced in place. At most [`Self::MAX_OUTPUTS`] are kept: new ones past
    /// that are dropped.
    pub fn merge(mut existing: Vec<TaskOutput>, new: Vec<TaskOutput>) -> Vec<TaskOutput> {
        for out in new {
            match existing
                .iter()
                .position(|e| e.kind == out.kind && e.id == out.id)
            {
                Some(i) => existing[i] = out,
                None if existing.len() < Self::MAX_OUTPUTS => existing.push(out),
                None => {}
            }
        }
        existing
    }
}

/// The descriptive fields a task is created with ([`Task::title`] …
/// [`Task::via`]); the store assigns [`Task::n`].
#[derive(Debug, Serialize, Deserialize, Clone, JsonSchema, Default, ToSchema, PartialEq)]
pub struct TaskFields {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
}

/// Lifecycle state of a task. Snake-case in JSON to match the
/// `tasks.status` schema column ("pending" / "running" /
/// "input_required" / "completed" / "failed" / "canceled") and the
/// SDK's typed `AgentTaskStatus` enum.
#[derive(Debug, Serialize, Deserialize, Clone, JsonSchema, PartialEq, Default, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    #[default]
    Pending,
    Running,
    InputRequired,
    Completed,
    Failed,
    Canceled,
}

impl TaskStatus {
    /// Whether this status represents a terminal state (no further transitions).
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            TaskStatus::Completed | TaskStatus::Canceled | TaskStatus::Failed
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct McpSession {
    /// The token for the MCP session.
    pub token: String,
    /// The expiry time of the session, if specified.
    #[schema(value_type = Option<String>)]
    pub expiry: Option<SystemTime>,
}

#[derive(Debug, Serialize, Deserialize, Clone, JsonSchema, PartialEq, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ToolCall {
    pub tool_call_id: String,
    pub tool_name: String,
    pub input: Value,
}

pub fn validate_parameters(
    schema: &mut serde_json::Value,
    params: Option<serde_json::Value>,
) -> anyhow::Result<()> {
    if schema.is_null() {
        return Ok(());
    }

    let params = params.unwrap_or(serde_json::Value::Null);
    let obj = schema
        .as_object_mut()
        .context("parameters must be an object")?;

    // Add type: "object" if not present
    if !obj.contains_key("type") {
        obj.insert("type".to_string(), json!("object"));
    } else if obj["type"].as_str().unwrap_or_default() != "object" {
        return Err(anyhow::anyhow!("type must be an object",));
    }

    // Add required: [] if not present
    if !obj.contains_key("required") {
        obj.insert("required".to_string(), json!([]));
    }

    let validator = jsonschema::validator_for(schema)?;

    validator
        .validate(&params)
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, ToSchema)]
pub struct Thread {
    pub id: String,
    pub title: String,
    pub agent_id: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
    pub message_count: u32,
    pub last_message: Option<String>,
    pub metadata: HashMap<String, serde_json::Value>,
    #[serde(default)]
    pub attributes: serde_json::Value,
    pub user_id: Option<String>,
    pub external_id: Option<String>,
    /// Channel ID if this thread originated from a messaging channel
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<String>,
    /// Input tokens used across all runs in this thread
    #[serde(default)]
    pub input_tokens: u64,
    /// Output tokens used across all runs in this thread
    #[serde(default)]
    pub output_tokens: u64,
    /// Total tokens used across all runs in this thread
    #[serde(default)]
    pub total_tokens: u64,
    /// When the thread has an active (non-terminal) task, its ID. Computed at
    /// read time in `AgentOrchestrator::get_thread()`; never persisted to DB.
    /// Clients use this to decide whether to resubscribe on thread reopen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_task_id: Option<String>,
    /// Last-known `ContextBudget` from the most recent run. Persisted per
    /// thread so non-live surfaces (channel bots, post-run UI) can show the
    /// context breakdown without a live event stream.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_context_budget: Option<serde_json::Value>,
}

impl Thread {
    pub fn new(
        agent_id: String,
        title: Option<String>,
        thread_id: Option<String>,
        user_id: Option<String>,
        external_id: Option<String>,
    ) -> Self {
        let now = chrono::Utc::now();
        Self {
            id: thread_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            title: title.unwrap_or_else(|| "New conversation".to_string()),
            agent_id,
            created_at: now,
            updated_at: now,
            message_count: 0,
            last_message: None,
            metadata: HashMap::new(),
            attributes: serde_json::Value::Null,
            user_id,
            external_id,
            channel_id: None,
            input_tokens: 0,
            output_tokens: 0,
            total_tokens: 0,
            active_task_id: None,
            last_context_budget: None,
        }
    }

    pub fn update_with_message(&mut self, message: &str) {
        self.updated_at = chrono::Utc::now();
        self.message_count += 1;
        self.last_message = Some(message.chars().take(100).collect());

        // Auto-generate title from first message if it's still default
        if self.title == "New conversation" && self.message_count == 1 {
            self.title = message
                .chars()
                .take(50)
                .collect::<String>()
                .trim()
                .to_string();
            if self.title.is_empty() {
                self.title = "Untitled conversation".to_string();
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, ToSchema)]
pub struct ThreadSummary {
    pub id: String,
    pub title: String,
    pub agent_id: String,
    pub agent_name: String,
    pub updated_at: chrono::DateTime<chrono::Utc>,
    pub message_count: u32,
    pub last_message: Option<String>,
    pub user_id: Option<String>,
    pub external_id: Option<String>,
    /// Channel ID if this thread originated from a messaging channel
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<String>,
    /// Friendly channel name (e.g., "Telegram" or custom channel name)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel_name: Option<String>,
    /// Tags extracted from thread attributes
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
    /// Input tokens used across all runs in this thread
    #[serde(default)]
    pub input_tokens: u64,
    /// Output tokens used across all runs in this thread
    #[serde(default)]
    pub output_tokens: u64,
    /// Total tokens used across all runs in this thread
    #[serde(default)]
    pub total_tokens: u64,
}

// CreateThreadRequest removed - threads are now auto-created from first messages
// Thread creation is handled internally when a message is sent with a context_id
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, ToSchema)]
pub struct CreateThreadRequest {
    pub agent_id: String,
    pub title: Option<String>,
    pub thread_id: Option<String>,
    #[serde(default)]
    pub attributes: Option<serde_json::Value>,
    #[serde(default)]
    pub user_id: Option<String>,
    pub external_id: Option<String>,
    #[serde(default)]
    pub channel_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct UpdateThreadRequest {
    pub title: Option<String>,
    #[schema(value_type = Option<Object>)]
    pub metadata: Option<HashMap<String, serde_json::Value>>,
    pub attributes: Option<serde_json::Value>,
    pub user_id: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone, JsonSchema, PartialEq, ToSchema)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum FileType {
    Bytes {
        bytes: String,
        mime_type: String,
        name: Option<String>,
    },
    Url {
        url: String,
        mime_type: String,
        name: Option<String>,
    },
}

impl FileType {
    pub fn as_image_url(&self) -> Option<String> {
        match self {
            FileType::Url { url, .. } => Some(url.clone()),
            FileType::Bytes {
                bytes, mime_type, ..
            } => Some(format!("data:{};base64,{}", mime_type, bytes)),
        }
    }

    /// Borrow the MIME type regardless of variant.
    pub fn mime_type(&self) -> &str {
        match self {
            FileType::Bytes { mime_type, .. } | FileType::Url { mime_type, .. } => mime_type,
        }
    }

    /// Borrow the optional display name regardless of variant.
    pub fn name(&self) -> Option<&str> {
        match self {
            FileType::Bytes { name, .. } | FileType::Url { name, .. } => name.as_deref(),
        }
    }
}

/// Inbound distributed-trace context, propagated by callers so an agent run
/// (and all of its descendant spans) nests under a remote parent trace.
///
/// Both fields are W3C trace-context hex strings:
/// - `trace_id`: 32 lowercase hex chars
/// - `parent_span_id`: 16 lowercase hex chars
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TraceContext {
    /// W3C trace-id: 32 lowercase hex chars.
    pub trace_id: String,
    /// W3C span-id of the remote parent: 16 lowercase hex chars.
    pub parent_span_id: String,
}

/// Additional attributes for thread/task metadata.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdditionalAttributes {
    pub thread: Option<serde_json::Value>,
    pub task: Option<serde_json::Value>,
}

/// Metadata sent by clients (CLI, browser SDK, etc.) alongside A2A messages.
/// Deserialized by the server to configure execution context.
/// This is the canonical schema — all clients should serialize this struct.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ExecutorContextMetadata {
    /// Additional context for tools to use, passed as meta in tool calls
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_metadata: Option<std::collections::HashMap<String, serde_json::Value>>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub additional_attributes: Option<AdditionalAttributes>,

    /// External tools that delegate execution to the client
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_tools: Option<Vec<ExternalTool>>,

    /// Definition overrides supplied by the client
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub definition_overrides: Option<crate::configuration::DefinitionOverrides>,

    /// Dynamic prompt sections to inject into the template per-call
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dynamic_sections: Option<Vec<crate::prompt::PromptSection>>,

    /// Dynamic key-value pairs available in templates per-call
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dynamic_values: Option<HashMap<String, serde_json::Value>>,

    /// Skills to auto-load at task start, by id, WITHOUT the agent having to
    /// call `load_skill` first. Inline skills have their rendered body injected
    /// into the context up-front so the run reaches the actual task without a
    /// wasted round-trip (the main driver behind "loading a skill takes a long
    /// time to get to the task"). Fork-type skills are left for explicit
    /// dispatch (see `load_skill` / a fork directive) since forking at startup
    /// is handled separately.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load_skills: Option<Vec<String>>,

    /// Browser session ID for browser tool integration
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser_session_id: Option<String>,

    /// Environment variables passed from the client for execution
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_vars: Option<HashMap<String, String>>,

    /// When true, unsafe tools are simulated via LLM instead of executed
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dry_run: Option<bool>,

    /// Runtime environment. Determines which system agent variants to use.
    #[serde(default)]
    pub runtime_mode: crate::RuntimeMode,

    /// When true, the caller is running inside a distri sandbox container
    /// (gated on `DISTRI_IN_SANDBOX=1` in the sandbox entrypoint).
    /// Server copies this onto `ExecutorContext.is_sandbox` so tools and
    /// prompts can detect sandbox-context execution.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_sandbox: bool,

    /// Arbitrary caller-supplied tags. Recorded on the agent span (as a JSON
    /// object under `distri.tags`) and merged into the thread's attributes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<std::collections::HashMap<String, String>>,

    /// Inbound distributed-trace context. When present, the agent's root span
    /// and all descendants inherit this trace_id / parent_span_id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_context: Option<TraceContext>,

    /// Explicit task id to cancel atomically before starting this turn
    /// (mid-turn interrupt-and-redirect).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interrupt_task_id: Option<String>,

    /// Delivery mode for this message: `"next_turn"` (default) or `"interrupt"`
    /// (cancel any active root task on the thread before starting this turn).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_mode: Option<String>,

    /// Client-supplied idempotency key for deduplicating retries and redirects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
}
