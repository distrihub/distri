use distri_types::configuration::AgentConfig;
use distri_types::{ExecutionResult, PlanStep};
use serde::{Deserialize, Serialize};

use std::sync::Arc;

use crate::{
    tools::Tool,
    types::{Message, ToolCall},
    AgentError,
};
pub use distri_types::{AgentEvent, AgentEventType};

// Re-export from context module
pub use super::context::{ExecutorContext, ExecutorContextMetadata, ForkOptions, ForkType};

// Re-export strategy enums from main types module
pub use crate::types::{ExecutionKind, MemoryKind};

pub const MAX_ITERATIONS: usize = 10;

/// DAG node representation for agent visualization
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DagNode {
    /// Unique node ID
    pub id: String,
    /// Display name
    pub name: String,
    /// Node type (agent, tool, workflow_step)
    pub node_type: String,
    /// Dependencies (list of node IDs this node depends on)
    pub dependencies: Vec<String>,
    /// Additional metadata
    pub metadata: serde_json::Value,
}

/// DAG representation of agent execution flow
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentDag {
    /// List of nodes in the DAG
    pub nodes: Vec<DagNode>,
    /// Agent name
    pub agent_name: String,
    /// Agent description
    pub description: String,
}

// New lifecycle hooks for strategy-based execution
#[async_trait::async_trait]
pub trait AgentHooks: Send + Sync + std::fmt::Debug {
    async fn before_execute(
        &self,
        _message: &mut Message,
        _context: Arc<ExecutorContext>,
    ) -> Result<(), AgentError> {
        Ok(())
    }
    async fn on_plan_start(
        &self,
        _message: &mut Message,
        _context: Arc<ExecutorContext>,
    ) -> Result<(), AgentError> {
        Ok(())
    }

    async fn on_plan_end(
        &self,
        _message: &mut Message,
        _context: Arc<ExecutorContext>,
        _plan: &[PlanStep],
    ) -> Result<(), AgentError> {
        Ok(())
    }

    async fn on_step_start(&self, _step: &PlanStep) -> Result<(), AgentError> {
        Ok(())
    }

    async fn on_step_end(
        &self,
        _context: Arc<ExecutorContext>,
        _step: &PlanStep,
        _result: &ExecutionResult,
    ) -> Result<(), AgentError> {
        Ok(())
    }

    async fn on_halt(&self, _reason: &str) -> Result<(), AgentError> {
        Ok(())
    }

    async fn on_turn_start(
        &self,
        _turn_id: &str,
        _thread_id: &str,
        _message_id: Option<&str>,
    ) -> Result<(), AgentError> {
        Ok(())
    }

    async fn on_turn_end(
        &self,
        _turn_id: &str,
        _thread_id: &str,
        _success: bool,
        _stop_reason: distri_types::TurnStopReason,
    ) -> Result<(), AgentError> {
        Ok(())
    }

    async fn on_turn_abort(
        &self,
        _turn_id: &str,
        _thread_id: &str,
        _reason: &str,
    ) -> Result<(), AgentError> {
        Ok(())
    }

    /// Called when any agent event is emitted
    /// This allows hooks to listen to all events including RunFinished with usage info
    async fn on_event(&self, _event: &AgentEvent) -> Result<(), AgentError> {
        Ok(())
    }

    /// Mark a run as being handled by a RemoteAgent (i.e. the actual execution happens
    /// in an inner container). OtelHooks uses this to suppress duplicate step/plan/tool
    /// spans that would otherwise be created from forwarded events — the inner execution's
    /// OtelHooks creates those spans directly, so the outer one should skip them.
    fn mark_run_as_remote(&self, _run_id: &str) {}

    /// Mark this run as a workflow execution (for OTel span labeling).
    fn mark_run_as_workflow(&self, _run_id: &str) {}
}

/// Result of agent invocation
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvokeResult {
    pub content: Option<String>,
    pub tool_calls: Vec<ToolCall>,
}

impl Default for InvokeResult {
    fn default() -> Self {
        Self {
            content: None,
            tool_calls: vec![],
        }
    }
}

#[async_trait::async_trait]
pub trait BaseAgent: Send + Sync + std::fmt::Debug {
    async fn validate(&self) -> Result<(), AgentError> {
        self.get_definition()
            .validate()
            .map_err(|e| AgentError::Validation(e.to_string()))?;
        Ok(())
    }

    async fn invoke_stream(
        &self,
        _message: Message,
        _context: Arc<ExecutorContext>,
    ) -> Result<InvokeResult, AgentError> {
        return Err(AgentError::NotImplemented(
            "BaseAgent::invoke_stream not implemented".to_string(),
        ));
    }

    /// Clone the agent (required for object safety)
    fn clone_box(&self) -> Box<dyn BaseAgent>;

    /// Get the agent's name/id
    fn get_name(&self) -> &str;

    fn get_description(&self) -> &str;
    fn get_definition(&self) -> AgentConfig;
    fn get_tools(&self) -> Vec<Arc<dyn Tool>>;

    /// Get DAG representation of this agent's execution flow
    fn get_dag(&self) -> AgentDag;
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentType {
    #[default]
    StandardAgent,
    WorkflowAgent,
}
