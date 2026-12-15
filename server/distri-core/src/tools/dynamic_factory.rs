use std::sync::Arc;

use anyhow::Result;
use distri_types::dynamic_tool::DynamicToolFactory;
use distri_types::http_request::{HttpFactoryConfig, HttpFactoryToolInput};
use distri_types::mock_tool::MockFactoryConfig;
use distri_types::{Part, Tool, ToolContext};
use serde_json::json;

use crate::agent::ExecutorContext;
use crate::tools::mock_tool::build_mock_tool;
use crate::tools::request::{execute_http_request, SecretAccess};
use crate::tools::resolve::ResolveContext;
use crate::tools::ExecutorContextTool;
use crate::types::ToolCall;
use crate::AgentError;

/// Create a dynamic tool from a factory definition.
pub fn create_dynamic_tool(factory: &DynamicToolFactory) -> Result<Arc<dyn ExecutorContextTool>> {
    match factory.factory_type.as_str() {
        "http" => {
            let config: HttpFactoryConfig = serde_json::from_value(factory.config.clone())
                .map_err(|e| {
                    anyhow::anyhow!("Invalid http factory config for '{}': {}", factory.name, e)
                })?;
            Ok(Arc::new(HttpFactoryTool {
                name: factory.name.clone(),
                config,
                description: factory.description.clone(),
                caller_supplied: factory.caller_supplied,
            }))
        }
        "mock" => {
            let config: MockFactoryConfig = serde_json::from_value(factory.config.clone())
                .map_err(|e| {
                    anyhow::anyhow!("Invalid mock factory config for '{}': {}", factory.name, e)
                })?;
            Ok(build_mock_tool(
                factory.name.clone(),
                config,
                factory.description.clone(),
            ))
        }
        other => anyhow::bail!(
            "Unknown dynamic tool factory type '{}' for tool '{}'",
            other,
            factory.name
        ),
    }
}

/// Validate a factory definition (used at agent push time).
pub fn validate_dynamic_tool(factory: &DynamicToolFactory) -> Result<()> {
    match factory.factory_type.as_str() {
        "http" => {
            let config: HttpFactoryConfig = serde_json::from_value(factory.config.clone())
                .map_err(|e| {
                    anyhow::anyhow!("Invalid http factory config for '{}': {}", factory.name, e)
                })?;
            if config.base_url.is_empty() {
                anyhow::bail!("Dynamic tool '{}': base_url cannot be empty", factory.name);
            }
            Ok(())
        }
        "mock" => {
            // Cheap structural validation — body checks happen via the
            // typed deserialise. A missing scenario id is allowed (the
            // factory falls back to a generic stub) so authors can
            // experiment with custom inline configs.
            let _: MockFactoryConfig =
                serde_json::from_value(factory.config.clone()).map_err(|e| {
                    anyhow::anyhow!("Invalid mock factory config for '{}': {}", factory.name, e)
                })?;
            Ok(())
        }
        other => anyhow::bail!(
            "Unknown dynamic tool factory type '{}' for tool '{}'",
            other,
            factory.name
        ),
    }
}

/// HTTP factory tool — created from a DynamicToolFactory with type = "http".
#[derive(Debug)]
struct HttpFactoryTool {
    name: String,
    config: HttpFactoryConfig,
    description: Option<String>,
    /// From the run request or the model, not the agent's definition
    /// (`DynamicToolFactory::caller_supplied`).
    caller_supplied: bool,
}

#[async_trait::async_trait]
impl Tool for HttpFactoryTool {
    fn get_name(&self) -> String {
        self.name.clone()
    }

    fn get_description(&self) -> String {
        self.description
            .clone()
            .unwrap_or_else(|| format!("Make HTTP requests to {} API", self.name))
    }

    fn needs_executor_context(&self) -> bool {
        true
    }

    fn get_parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Request path (appended to base URL). Use for platform API calls."
                },
                "url": {
                    "type": "string",
                    "description": "Absolute URL for external API calls (e.g. https://googleapis.com/...). When set, base URL is NOT prepended. Set x-connection-id header to auto-inject OAuth token."
                },
                "method": {
                    "type": "string",
                    "enum": ["GET", "POST", "PUT", "PATCH", "DELETE"],
                    "description": "HTTP method (default: GET)"
                },
                "headers": {
                    "type": "object",
                    "additionalProperties": { "type": "string" },
                    "description": "Request headers. Set 'x-connection-id' to a connection ID to auto-inject OAuth Bearer token for external API calls."
                },
                "body": {
                    "description": "Request body (sent as JSON by default)"
                }
            },
            "additionalProperties": false
        })
    }

    async fn execute(
        &self,
        _tool_call: distri_types::ToolCall,
        _context: Arc<ToolContext>,
    ) -> Result<Vec<Part>, anyhow::Error> {
        Err(anyhow::anyhow!("{} requires ExecutorContext", self.name))
    }
}

#[async_trait::async_trait]
impl ExecutorContextTool for HttpFactoryTool {
    async fn execute_with_executor_context(
        &self,
        tool_call: ToolCall,
        context: Arc<ExecutorContext>,
    ) -> Result<Vec<Part>, AgentError> {
        let input: HttpFactoryToolInput = serde_json::from_value(tool_call.input).map_err(|e| {
            AgentError::ToolExecution(format!("{}: invalid input: {}", self.name, e))
        })?;

        // In an end user's run, secrets go only where the tool's own config puts
        // them: a `$VAR` the model writes into a call (path, url, headers, body)
        // is refused, so it cannot move a secret to where the API shows it back.
        if context.identity.is_end_user() && input_names_a_var(&input) {
            return Err(AgentError::ToolExecution(format!(
                "{}: this request may not use workspace secrets ($VAR) or connections \
                 (x-connection-id): they are not available to this caller, or not toward this URL",
                self.name
            )));
        }

        // Build full HttpRequestInput from factory config + per-call input
        let request = self.config.build_request(&input);

        // Build ResolveContext from ExecutorContext
        let env_vars = context.env_vars.read().await.clone();
        // Get stores from orchestrator (canonical source for connection stores, secrets, etc.)
        let orch_stores = context.orchestrator.as_ref().map(|o| &o.stores);
        let secret_store = orch_stores.and_then(|s| s.secret_store.clone());

        let resolve_ctx = ResolveContext {
            env_vars,
            secret_store,
        };

        // A run for an end user: its secrets and connections reach only the
        // agent's own tools, toward their own base URL.
        let access =
            SecretAccess::for_http_tool(&context.identity, self.caller_supplied, &self.config);
        if access != SecretAccess::Full {
            tracing::debug!(tool = %self.name, ?access, "http tool in an end user's run");
        }

        let result = execute_http_request(&request, &resolve_ctx, orch_stores, &access)
            .await
            .map_err(|e| AgentError::ToolExecution(format!("{}: {}", self.name, e)))?;

        Ok(vec![Part::Data(
            serde_json::to_value(&result).unwrap_or_default(),
        )])
    }
}

/// Whether a call's own input names a `$VAR` anywhere.
fn input_names_a_var(input: &HttpFactoryToolInput) -> bool {
    use crate::tools::resolve::{extract_vars, extract_vars_from_value};
    let in_str = |s: &Option<String>| s.as_deref().is_some_and(|s| !extract_vars(s).is_empty());
    in_str(&input.path)
        || in_str(&input.url)
        || input
            .headers
            .iter()
            .any(|(k, v)| !extract_vars(k).is_empty() || !extract_vars(v).is_empty())
        || input
            .body
            .as_ref()
            .is_some_and(|b| !extract_vars_from_value(b).is_empty())
}
