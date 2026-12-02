#[allow(unused_imports)]
pub use distri_types::core::*;
use anyhow::Context;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{self, Value, json};
use std::default::Default;
use std::{collections::HashMap, time::SystemTime};
use utoipa::ToSchema;

use crate::filesystem::FileMetadata;

use crate::events::AgentEventType;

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

/// Was `impl From<ToolDefinition>`: the orphan rule refuses it once the type lives in distri-types.
pub fn tool_definition_to_openai(definition: ToolDefinition) -> async_openai::types::chat::ChatCompletionTools {
    {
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

/// Was `impl From<async_openai Role> for MessageRole`.
pub fn message_role_from_openai(role: async_openai::types::chat::Role) -> MessageRole {
    {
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

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct TaskEvent {
    pub event: AgentEventType,
    pub created_at: i64,
    pub is_final: bool,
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
}
