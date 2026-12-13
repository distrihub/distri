use anyhow::Result;
use std::{collections::HashMap, sync::Arc};
use tokio::sync::mpsc;

use crate::Part;
use crate::{
    ToolCall, ToolDefinition, auth::AuthMetadata, events::AgentEvent, stores::SessionStore,
};

/// Tool execution context - lighter weight than ExecutorContext
#[derive(Debug, Clone)]
pub struct ToolContext {
    /// Agent ID executing the tool
    pub agent_id: String,
    /// Session ID for the current conversation
    pub session_id: String,
    /// Task ID for the current task
    pub task_id: String,
    /// Run ID for the current execution
    pub run_id: String,
    /// Thread ID for conversation grouping
    pub thread_id: String,
    /// User ID if available
    pub user_id: String,
    /// Session store for persistent state across tool calls
    pub session_store: Arc<dyn SessionStore>,
    /// Event sender for emitting events during tool execution
    pub event_tx: Option<Arc<mpsc::Sender<AgentEvent>>>,

    /// Additional metadata for the tool. Useful in direct inline agent invocation.
    pub metadata: Option<HashMap<String, serde_json::Value>>,
}

/// Tool trait for implementing tools that can be called by agents
#[async_trait::async_trait]
pub trait Tool: Send + Sync + std::fmt::Debug + std::any::Any {
    fn get_name(&self) -> String;

    /// Get the tool definition for the LLM
    fn get_tool_definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.get_name(),
            description: self.get_description(),
            parameters: self.get_parameters(),
            output_schema: None,
            examples: self.get_tool_examples(),
            prompt: self.prompt(),
        }
    }

    fn get_parameters(&self) -> serde_json::Value;
    fn get_description(&self) -> String;

    fn get_tool_examples(&self) -> Option<String> {
        None
    }

    /// Optional detailed prompt/instructions for this tool.
    /// When provided, these instructions are injected into the system prompt
    /// so the LLM knows HOW to use the tool (not just what parameters it takes).
    /// This mirrors claude-code's per-tool `prompt()` pattern.
    fn prompt(&self) -> Option<String> {
        None
    }

    /// Check if this tool is external (handled by frontend)
    fn is_external(&self) -> bool {
        false // Default to false for built-in tools
    }

    /// A server tool that waits on a person (`ask_user`, `approval`): under
    /// durable runs the call becomes a pending call of this kind and the step
    /// parks until it is answered. `None` for every other tool.
    fn waits_on_person(&self) -> Option<crate::PendingCallKind> {
        None
    }

    /// A client tool whose definition says it waits on a person
    /// ([`crate::ExternalTool::waits_on_person`]). Only a client tool
    /// declares it; wrappers (integration, MCP) never forward it. Unlike
    /// [`Self::waits_on_person`] it does not change how the call runs or is
    /// authorised, and it is not exempt from the repeated-call guard: it is a
    /// client's claim, and only keeps the latest calls and results through
    /// compaction.
    fn client_waits_on_person(&self) -> Option<crate::ClientPersonWait> {
        None
    }

    /// Check if this tool is an MCP tool
    fn is_mcp(&self) -> bool {
        false // Default to false for built-in tools
    }

    fn is_sync(&self) -> bool {
        false // Default to false for built-in tools
    }

    fn is_final(&self) -> bool {
        false // Default to false for built-in tools
    }

    /// Whether this tool is safe to execute concurrently with other tool
    /// calls emitted in the same LLM turn.
    ///
    /// When the model returns several tool calls at once they are grouped into
    /// a single execution step and run in parallel. Tools that mutate shared
    /// state (write a file, save content, edit a document) should override this
    /// to `false` so the batch is serialized and writes cannot race. Read-only
    /// tools (search, fetch, list) can keep the default and run in parallel.
    fn concurrency_safe(&self) -> bool {
        true // Default: most tools are read-only / independent
    }

    /// Whether the tool may be run again after a crash interrupted it (reads:
    /// Read, Glob, Grep, web fetch, search). A tool that is not replay-safe
    /// and was in flight when its worker died gets an "interrupted, outcome
    /// unknown" result instead of a second run.
    fn replay_safe(&self) -> bool {
        false
    }

    /// Check if this tool needs ExecutorContext instead of ToolContext
    fn needs_executor_context(&self) -> bool {
        false // Default to false - most tools use ToolContext
    }

    /// Get authentication metadata for this tool
    fn get_auth_metadata(&self) -> Option<Box<dyn AuthMetadata>> {
        None // Default to no authentication required
    }

    /// Get the plugin name this tool belongs to (nullable)
    /// If this returns Some, the tool is part of a plugin
    /// If None, the tool is standalone
    fn get_plugin_name(&self) -> Option<String> {
        None // Default to standalone tool
    }

    /// Execute the tool with given arguments, returning content parts
    async fn execute(
        &self,
        tool_call: ToolCall,
        context: Arc<ToolContext>,
    ) -> Result<Vec<Part>, anyhow::Error>;

    /// Synchronous execution of the tool, returning content parts (default unsupported)
    fn execute_sync(
        &self,
        _tool_call: ToolCall,
        _context: Arc<ToolContext>,
    ) -> Result<Vec<Part>, anyhow::Error> {
        Err(anyhow::anyhow!("Sync execution not supported"))
    }
}
