use crate::ToolDefinition;
use crate::agent::StandardDefinition;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Cloud-specific metadata for agents (optional, only present in cloud responses).
/// The marketplace surface (`published`, `published_at`, `is_system`, the
/// "agent from another workspace" cross-publish concept) was removed.
/// Agents are workspace-scoped only.
#[derive(Debug, Clone, Serialize, Deserialize, Default, ToSchema, JsonSchema)]
pub struct AgentCloudMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_owner: Option<bool>,
    /// A system agent: defined in the system workspace, callable from every
    /// workspace but not listed, read or shadowed there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_system: Option<bool>,
    /// True when the agent belongs to the current workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_workspace: Option<bool>,
    /// Workspace slug the agent belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_slug: Option<String>,
    /// When the agent row was last modified. Used as a cache epoch — e.g. the
    /// gateway keys its compiled `CommandRouter` on `(agent_id, updated_at)`
    /// so a workflow/command edit invalidates the router.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, JsonSchema)]
pub struct AgentConfigWithTools {
    #[serde(flatten)]
    #[schema(value_type = Object)]
    pub agent: AgentConfig,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resolved_tools: Vec<ToolDefinition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub markdown: Option<String>,
    /// Cloud-specific metadata (optional, only present in cloud responses)
    #[serde(flatten, default)]
    pub cloud: AgentCloudMetadata,
}

/// Unified agent configuration enum
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, JsonSchema)]
#[serde(tag = "agent_type", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum AgentConfig {
    /// Standard markdown-based agent
    #[schema(value_type = Object)]
    StandardAgent(StandardDefinition),
    /// Workflow-based agent — executes a workflow DAG instead of an LLM loop
    #[schema(value_type = Object)]
    WorkflowAgent(WorkflowAgentDefinition),
}

/// Definition for a workflow-based agent.
/// The workflow definition is stored as JSON to avoid crate dependency on distri-workflow.
/// Deserialize to `distri_workflow::WorkflowDefinition` at execution time.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WorkflowAgentDefinition {
    pub name: String,
    pub description: String,
    #[serde(default = "default_version")]
    pub version: String,
    /// The workflow definition as JSON.
    pub definition: serde_json::Value,
    /// JSON Schema for required inputs (validated before execution).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_schema: Option<serde_json::Value>,
    /// Agent-level triggers — applied to the default entry point.
    /// Empty = `Manual` only (direct API/UI invocation). Entry-point
    /// triggers (in `WorkflowDefinition.entry_points[*].triggers`)
    /// take precedence per-entry-point.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub triggers: Vec<crate::WorkflowTrigger>,
    /// Channel chrome when this workflow agent backs a bot. Optional.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channels: Option<crate::channel_commands::ChannelBindings>,
    /// Workspace connections this workflow needs. Resolved at run start —
    /// each connection's tokens are injected into `ExecutorContext.env_vars`
    /// (usable from `api_call` steps via `{env.X}`), and the connection's
    /// MCP tools become available to `tool_call` steps by name.
    ///
    /// Same shape as `StandardDefinition.connections`; the connection's
    /// own `auth_scope` (Workspace vs User) determines the fire mode for
    /// triggered runs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub connections: Vec<crate::connections::ConnectionRequirement>,
    /// Explicit tool allowlist (mirrors `StandardDefinition.tools`).
    /// Optional — when absent, the workflow agent gets the MCP tools
    /// implied by its declared `connections` plus nothing else.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<crate::ToolsConfig>,
    /// The workflow's memory (`[memory]`): what its `memory` steps write to by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<crate::memory::MemoryConfig>,
    /// How the workflow is started as a task (`[task]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<crate::TaskSpec>,
}

fn default_version() -> String {
    "0.1.0".to_string()
}

impl AgentConfig {
    /// Get the name of the agent
    pub fn get_name(&self) -> &str {
        match self {
            AgentConfig::StandardAgent(def) => &def.name,
            AgentConfig::WorkflowAgent(def) => &def.name,
        }
    }

    pub fn get_definition(&self) -> &StandardDefinition {
        match self {
            AgentConfig::StandardAgent(def) => def,
            AgentConfig::WorkflowAgent(_) => {
                panic!("WorkflowAgent does not have a StandardDefinition")
            }
        }
    }

    /// Resolved agent version. Standard agents fall back to
    /// `default_agent_version()`; workflow agents carry a required version.
    pub fn version(&self) -> Option<String> {
        match self {
            AgentConfig::StandardAgent(def) => def
                .version
                .clone()
                .or_else(crate::agent::default_agent_version),
            AgentConfig::WorkflowAgent(def) => Some(def.version.clone()),
        }
    }

    /// The agent's `[task]` block, if it may be started as a task.
    pub fn task_spec(&self) -> Option<&crate::TaskSpec> {
        match self {
            AgentConfig::StandardAgent(def) => def.task.as_ref(),
            AgentConfig::WorkflowAgent(def) => def.task.as_ref(),
        }
    }

    /// Get the description of the agent
    pub fn get_description(&self) -> &str {
        match self {
            AgentConfig::StandardAgent(def) => &def.description,
            AgentConfig::WorkflowAgent(def) => &def.description,
        }
    }

    /// Get the tools configuration, if this is a standard agent.
    pub fn get_tools_config(&self) -> Option<&crate::ToolsConfig> {
        match self {
            AgentConfig::StandardAgent(def) => def.tools.as_ref(),
            AgentConfig::WorkflowAgent(_) => None,
        }
    }

    /// Get schedule triggers for this agent (only workflow agents
    /// can have them). Walks both the agent-level `triggers` and
    /// each entry point's `triggers` since both layers may declare
    /// `Schedule`.
    pub fn get_schedule_triggers(&self) -> Vec<&crate::WorkflowTrigger> {
        match self {
            AgentConfig::StandardAgent(_) => vec![],
            AgentConfig::WorkflowAgent(def) => def
                .triggers
                .iter()
                .filter(|t| matches!(t, crate::WorkflowTrigger::Schedule { .. }))
                .collect(),
        }
    }

    /// Validate the configuration
    pub fn validate(&self) -> anyhow::Result<()> {
        match self {
            AgentConfig::StandardAgent(def) => def.validate(),
            AgentConfig::WorkflowAgent(_def) => Ok(()), // Workflow validation happens at execution
        }
    }

    /// Build the public A2A [`AgentCard`] for this agent.
    ///
    /// This is the **cheap, card-only** projection of an agent: it pulls just the
    /// discovery metadata (name, description, version, icon, skills) and combines
    /// it with the server's static A2A settings. It deliberately does **not**
    /// touch the system prompt / instructions, tools, model settings, or any
    /// other execution config — callers that only need the card (the public
    /// `.well-known/agent.json` endpoint, agent listings, CLI agent pickers)
    /// should go through here instead of loading + matching the full definition.
    pub fn to_card(
        &self,
        server_config: &crate::configuration::ServerConfig,
    ) -> distri_a2a::AgentCard {
        let (name, description, version, icon_url, skills) = match self {
            AgentConfig::StandardAgent(def) => (
                def.name.clone(),
                def.description.clone(),
                def.version.clone(),
                def.icon_url.clone(),
                def.skills_description.clone(),
            ),
            AgentConfig::WorkflowAgent(def) => (
                def.name.clone(),
                def.description.clone(),
                Some(def.version.clone()),
                None,
                Vec::new(),
            ),
        };

        // The agent's own version; the protocol version rides on each
        // supported interface.
        let version = version
            .or_else(crate::agent::default_agent_version)
            .unwrap_or_else(|| "0.1.0".to_string());

        let binding = server_config
            .preferred_transport
            .clone()
            .unwrap_or_else(|| distri_a2a::TRANSPORT_PROTOCOL_JSONRPC.to_string());
        let mut default_input_modes = server_config.default_input_modes.clone();
        if default_input_modes.is_empty() {
            default_input_modes = vec!["text/plain".to_string()];
        }
        let mut default_output_modes = server_config.default_output_modes.clone();
        if default_output_modes.is_empty() {
            default_output_modes = vec!["text/plain".to_string()];
        }

        let descriptor = crate::a2a_extensions::AgentDescriptor::of(self, None);
        let mut capabilities = server_config.capabilities.clone();
        capabilities
            .extensions
            .retain(|e| e.uri != crate::a2a_extensions::AGENT_EXTENSION_URI);
        capabilities.extensions.push(descriptor.agent_extension());

        distri_a2a::AgentCard {
            version,
            supported_interfaces: vec![distri_a2a::AgentInterface {
                url: format!("{}/agents/{}", server_config.base_url, name),
                protocol_binding: binding,
                protocol_version: distri_a2a::A2A_VERSION.to_string(),
                tenant: None,
            }],
            name,
            description,
            icon_url,
            documentation_url: server_config.documentation_url.clone(),
            provider: Some(server_config.agent_provider.clone()),
            capabilities,
            default_input_modes,
            default_output_modes,
            skills,
            security_schemes: server_config
                .security_schemes
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            security_requirements: server_config
                .security
                .iter()
                .map(|r| {
                    distri_a2a::SecurityRequirement(
                        r.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
                    )
                })
                .collect(),
            signatures: vec![],
        }
    }
}

#[cfg(test)]
mod card_tests {
    use super::*;
    use crate::a2a_extensions::{AGENT_EXTENSION_URI, AgentDescriptor};

    /// R7: the card is the public descriptor — never the definition.
    #[tokio::test]
    async fn card_never_carries_the_definition() {
        let def: StandardDefinition = serde_json::from_value(serde_json::json!({
            "name": "shop",
            "description": "shops",
            "version": "1.2.0",
            "instructions": "TOP SECRET PROMPT",
            "runtime": "browser",
            "tools": {
                "external": ["add_to_cart", "search"],
                "builtin": ["SECRET_BUILTIN_TOOL"],
                "mcp": [{"server": "SECRET_MCP_SERVER"}]
            },
            "mcp_servers": [{"name": "SECRET_MCP_SERVER"}],
            "model_settings": {"model": "SECRET-MODEL-X"},
            "connections": [{"provider": "SECRET_CONNECTION"}]
        }))
        .expect("definition");
        let config = AgentConfig::StandardAgent(def);
        let card = config.to_card(&crate::configuration::ServerConfig::default());
        let raw = serde_json::to_string(&card).unwrap();
        for secret in [
            "TOP SECRET PROMPT",
            "SECRET_BUILTIN_TOOL",
            "SECRET_MCP_SERVER",
            "SECRET-MODEL-X",
            "SECRET_CONNECTION",
        ] {
            assert!(
                !raw.contains(secret),
                "{secret} leaked onto the card: {raw}"
            );
        }
        for key in [
            "instructions",
            "tools",
            "mcp_servers",
            "model_settings",
            "connections",
        ] {
            assert!(
                !raw.contains(&format!("\"{key}\"")),
                "{key} on the card: {raw}"
            );
        }
        let d = AgentDescriptor::from_card(&card).expect("agent extension");
        assert_eq!(d.agent_type, "standard_agent");
        assert_eq!(d.external_tools, vec!["add_to_cart", "search"]);
        assert!(!d.any_tool);
        assert_eq!(d.runtime.as_deref(), Some("web"));
        assert_eq!(d.version_no, None);
        assert_eq!(
            card.capabilities
                .extensions
                .iter()
                .filter(|e| e.uri == AGENT_EXTENSION_URI)
                .count(),
            1
        );
    }
}

#[cfg(test)]
mod channel_binding_tests {
    use super::*;

    #[test]
    fn workflow_agent_accepts_channels_field() {
        let json = serde_json::json!({
            "name": "z", "description": "d",
            "definition": {"id":"w","steps":[]},
            "channels": {"telegram": {"web_app_base": "https://a.app"}}
        });
        let def: WorkflowAgentDefinition = serde_json::from_value(json).unwrap();
        assert!(def.channels.is_some());
    }

    #[test]
    fn workflow_agent_channels_optional() {
        let json = serde_json::json!({
            "name": "z", "description": "d", "definition": {"id":"w","steps":[]}
        });
        let def: WorkflowAgentDefinition = serde_json::from_value(json).unwrap();
        assert!(def.channels.is_none());
    }
}
