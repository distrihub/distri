use actix_web::Either;
use actix_web::{web, HttpMessage, HttpRequest, HttpResponse};
use actix_web_lab::sse::{self, Sse};
use chrono::{DateTime, Utc};
use dirs::home_dir;
use distri_a2a::AgentCard;
use distri_a2a::JsonRpcRequest;
use distri_core::a2a::messages::get_a2a_messages;
use distri_core::a2a::A2AHandler;
use distri_core::agent::{parse_agent_markdown_content, AgentOrchestrator};
use distri_core::secrets::SecretResolver;
use distri_core::types::UpdateThreadRequest;
use distri_core::{AgentError, MessageFilter};
use distri_types::configuration::AgentConfigWithTools;
use distri_types::configuration::ServerConfig;
use distri_types::stores::{VoteMessageRequest, VoteType};
use distri_types::StandardDefinition;
use distri_types::{
    ExternalTool, InlineHookResponse, Message, ModelSettings, ModelSettingsOverride,
};
use futures_util::StreamExt;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::fs;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::agent_server::VerboseLog;
use crate::auth_routes;
use crate::context::UserContext;
use crate::routes_catalog::Route;

pub mod artifacts;
pub mod connections;
pub mod decisions;
mod files;
mod llm_helpers;
pub mod models;
pub mod notes;
pub mod prompt_templates;
pub mod providers;
pub mod record;
pub mod runs;
pub mod secrets;
pub mod session;
pub mod skills;
pub mod spans;
pub mod tools;
pub mod usage;
pub mod workflow_sdk;

pub fn all(cfg: &mut web::ServiceConfig) {
    cfg.configure(distri);
}

// https://github.com/google-a2a/A2A/blob/main/specification/json/a2a.json
pub fn distri(cfg: &mut web::ServiceConfig) {
    cfg.service(
        web::resource(Route::Token.path()).route(web::post().to(crate::token_auth::issue_token)),
    )
    .service(
        web::resource(Route::WorkflowSdkCall.path())
            .route(web::post().to(workflow_sdk::workflow_sdk_call)),
    )
    .service(web::resource(Route::AgentCard.path()).route(web::get().to(get_agent_card)))
    .service(
        web::resource(Route::AgentCardLegacy.path()).route(web::get().to(get_agent_card_legacy)),
    )
    .service(web::resource(Route::AgentCards.path()).route(web::get().to(list_agent_cards)))
    .service(
        web::resource(Route::Agents.path())
            .route(web::get().to(list_agents))
            .route(web::post().to(create_agent)),
    )
    .service(
        web::resource(Route::AgentValidate.path()).route(web::get().to(validate_agent_handler)),
    )
    .service(
        web::resource(Route::AgentCompleteTool.path()).route(web::post().to(complete_tool_handler)),
    )
    .service(web::resource(Route::AgentDag.path()).route(web::get().to(get_agent_dag)))
    .service(
        web::resource(Route::AgentDispatch.path())
            .route(web::get().to(get_agent_definition))
            .route(web::post().to(a2a_handler))
            .route(web::put().to(update_agent))
            .route(web::delete().to(delete_agent)),
    )
    .service(web::resource(Route::EventHooks.path()).route(web::post().to(complete_hook_handler)))
    .service(web::resource(Route::Tasks.path()).route(web::get().to(list_tasks)))
    .service(web::resource(Route::TaskCompact.path()).route(web::post().to(compact_task_handler)))
    // Specific /tasks/{id}/events before the bare /tasks/{id} resource.
    .service(web::resource(Route::TaskEvents.path()).route(web::get().to(task_events_handler)))
    .service(
        web::resource(Route::TaskGet.path())
            .route(web::get().to(get_task_handler))
            .route(web::patch().to(record::set_task_status_handler)),
    )
    .service(
        web::resource(Route::TaskMessages.path())
            .route(web::post().to(record::append_message_handler)),
    )
    .service(
        web::resource(Route::TaskPendingCalls.path())
            .route(web::get().to(task_pending_calls_handler)),
    )
    .service(
        web::resource(Route::ThreadPendingCalls.path())
            .route(web::get().to(thread_pending_calls_handler)),
    )
    .service(
        web::resource(Route::PendingCallClaim.path())
            .route(web::post().to(claim_pending_call_handler)),
    )
    .service(
        web::resource(Route::PendingCallAnswer.path())
            .route(web::post().to(answer_pending_call_handler)),
    )
    .service(web::resource(Route::Tools.path()).route(web::get().to(list_tools)))
    // Webhook endpoint for triggering agents
    // Thread endpoints
    .service(
        web::resource(Route::Threads.path())
            .route(web::get().to(list_threads_handler))
            .route(web::post().to(record::create_thread_handler)),
    )
    .service(web::resource(Route::ThreadsAgents.path()).route(web::get().to(list_agents_by_usage)))
    .service(
        web::resource(Route::ThreadMessages.path())
            .route(web::get().to(get_thread_messages))
            .route(web::post().to(record::append_thread_message_handler)),
    )
    .service(
        web::resource(Route::ThreadTasks.path()).route(web::post().to(record::create_task_handler)),
    )
    .service(
        web::resource(Route::ThreadEvents.path())
            .route(web::get().to(record::thread_events_handler)),
    )
    .service(
        web::resource(Route::Thread.path())
            .route(web::get().to(get_thread_handler))
            .route(web::put().to(update_thread_handler))
            .route(web::delete().to(delete_thread_handler)),
    )
    // Message read status endpoints
    .service(
        web::resource(Route::ThreadMessageRead.path())
            .route(web::post().to(mark_message_read_handler))
            .route(web::get().to(get_message_read_status_handler)),
    )
    .service(
        web::resource(Route::ThreadReadStatus.path())
            .route(web::get().to(get_thread_read_status_handler)),
    )
    // Message voting endpoints
    .service(
        web::resource(Route::ThreadMessageVote.path())
            .route(web::post().to(vote_message_handler))
            .route(web::delete().to(remove_vote_handler))
            .route(web::get().to(get_message_vote_summary_handler)),
    )
    .service(
        web::resource(Route::ThreadMessageVotes.path())
            .route(web::get().to(get_message_votes_handler)),
    )
    .service(web::resource(Route::SchemaAgent.path()).route(web::get().to(get_agent_schema))) // Note: External tools and approvals are now handled via message metadata
    // Workspace file endpoints
    .service(web::scope(Route::FilesScope.path()).configure(files::configure_file_routes))
    .service(web::scope(Route::SessionsScope.path()).configure(session::configure_session_routes))
    // Artifact endpoints (session storage for thread/task artifacts)
    .service(
        web::scope(Route::ArtifactsScope.path()).configure(artifacts::configure_artifact_routes),
    )
    .service(web::resource(Route::Build.path()).route(web::post().to(build_workspace)))
    .configure(tools::configure)
    // LLM execute
    .service(web::resource(Route::LlmExecute.path()).route(web::post().to(llm_execute)))
    // Configuration endpoints
    .service(web::resource(Route::Device.path()).route(web::get().to(get_device_info)))
    .service(web::resource(Route::HomeStats.path()).route(web::get().to(get_home_stats)))
    .configure(prompt_templates::configure_prompt_template_routes)
    // HTTP request proxy — resolves secrets/connections server-side
    .service(web::resource(Route::Request.path()).route(web::post().to(proxy_request_handler)))
    .configure(secrets::configure_secret_routes)
    .configure(providers::configure_provider_routes)
    .configure(decisions::configure_decision_routes)
    .configure(runs::configure_run_routes)
    .configure(skills::configure_skill_routes)
    .configure(models::configure_model_routes)
    // Connection management endpoints
    .configure(connections::configure_connection_routes)
    // Notes CRUD endpoints
    .configure(notes::configure_note_routes)
    // Spans / traces endpoints
    .configure(spans::configure_spans_routes)
    // Usage stats endpoint
    .configure(usage::configure_usage_routes)
    // Authentication endpoints
    .configure(auth_routes::configure_auth_routes);
}

/// Agent with stats response
#[derive(Debug, Serialize, ToSchema)]
pub struct AgentWithStats {
    #[serde(flatten)]
    #[schema(value_type = Object)]
    config: distri_types::configuration::AgentConfig,
    #[serde(skip_serializing_if = "Option::is_none")]
    stats: Option<distri_types::stores::AgentStatsInfo>,
    /// Cloud-specific metadata (optional, only present in cloud responses)
    #[serde(flatten, default)]
    cloud: distri_types::configuration::AgentCloudMetadata,
    /// Whether this agent can execute in the caller's runtime (set by the
    /// `?runtime=cli|cloud|browser` query param). When the query param is
    /// omitted this stays `None` and is omitted from the JSON.
    #[serde(skip_serializing_if = "Option::is_none")]
    runnable: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct ListAgentsQuery {
    /// Filter by caller runtime: `cli`, `cloud`, or `browser`. When set, each
    /// returned agent gets a `runnable: bool` field indicating whether a
    /// caller in that runtime may call it (see
    /// `StandardDefinition::resolve_request_runtime`).
    #[serde(default)]
    runtime: Option<distri_types::RuntimeMode>,
}

#[utoipa::path(
    get,
    path = "/v1/agents",
    tag = "Agents",
    responses((status = 200, description = "List all agents with stats", body = Vec<AgentWithStats>))
)]
async fn list_agents(
    executor: web::Data<Arc<AgentOrchestrator>>,
    query: web::Query<ListAgentsQuery>,
) -> HttpResponse {
    let (agents_with_metadata, _) = executor
        .stores
        .agent_store
        .list_with_cloud_metadata(None, None)
        .await;

    // Get stats from thread store
    let stats_map = executor
        .stores
        .thread_store
        .get_agent_stats_map()
        .await
        .unwrap_or_default();

    let caller_runtime = query.runtime.clone();

    let agents_with_stats: Vec<AgentWithStats> = agents_with_metadata
        .into_iter()
        .map(|(config, cloud)| {
            let name = config.get_name().to_string();
            let stats = stats_map.get(&name).cloned();
            // Compute the `runnable` flag only when the caller specified a runtime.
            let runnable = caller_runtime.as_ref().map(|current| {
                match &config {
                    distri_types::configuration::AgentConfig::StandardAgent(def) => {
                        def.resolve_request_runtime(current).is_ok()
                    }
                    // Non-standard agents (workflows etc.) have no runtime constraint;
                    // they run wherever they're called.
                    _ => true,
                }
            });
            AgentWithStats {
                config,
                stats,
                cloud,
                runnable,
            }
        })
        .collect();

    HttpResponse::Ok().json(agents_with_stats)
}

/// Client/external agent list. Returns only the lightweight A2A [`AgentCard`]
/// for each agent (name, description, version, icon, skills) — never the system
/// prompt, tools, or model settings. The full-definition list (`GET /agents`)
/// is the admin/console surface.
async fn list_agent_cards(
    executor: web::Data<Arc<AgentOrchestrator>>,
    server_config: web::Data<ServerConfig>,
) -> HttpResponse {
    let (agents_with_metadata, _) = executor
        .stores
        .agent_store
        .list_with_cloud_metadata(None, None)
        .await;

    let server_config = server_config.get_ref();
    let durable = executor.durable_runs_for_caller().await;
    let cards: Vec<AgentCard> = agents_with_metadata
        .into_iter()
        .map(|(config, _cloud)| {
            let mut card = config.to_card(server_config);
            distri_types::a2a_extensions::set_card_extensions(&mut card, durable);
            card
        })
        .collect();

    HttpResponse::Ok().json(cards)
}

#[derive(Debug, Serialize, Deserialize, Clone, ToSchema, JsonSchema)]
pub struct DeviceMetadata {
    #[serde(default = "new_device_id")]
    device_id: String,
    #[serde(default = "default_device_type")]
    device_type: String,
    #[serde(default = "default_os")]
    os: String,
    #[serde(default = "default_arch")]
    arch: String,
    #[serde(default = "detect_hostname")]
    hostname: Option<String>,
    #[serde(default = "utc_now")]
    created_at: DateTime<Utc>,
    #[serde(default = "utc_now")]
    updated_at: DateTime<Utc>,
}

#[derive(Debug, Serialize, ToSchema, JsonSchema)]
pub struct DeviceResponse {
    #[serde(flatten)]
    device: DeviceMetadata,
    storage_path: String,
    storage_scope: DeviceStorageScope,
}

#[derive(Debug, Serialize, ToSchema, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DeviceStorageScope {
    Home,
    Workspace,
}

#[utoipa::path(
    get,
    path = "/v1/device",
    tag = "Configuration",
    responses((status = 200, description = "Get device info", body = DeviceResponse))
)]
async fn get_device_info() -> HttpResponse {
    match load_device_profile().await {
        Ok(device) => HttpResponse::Ok().json(device),
        Err(err) => HttpResponse::InternalServerError().json(json!({
            "error": format!("Failed to load device information: {}", err)
        })),
    }
}

async fn load_device_profile() -> anyhow::Result<DeviceResponse> {
    let (path, scope) = resolve_device_file_path().await?;
    let device = load_device_metadata(&path).await;
    persist_device_metadata(&path, &device).await?;

    Ok(DeviceResponse {
        device,
        storage_path: path.to_string_lossy().to_string(),
        storage_scope: scope,
    })
}

async fn resolve_device_file_path() -> anyhow::Result<(PathBuf, DeviceStorageScope)> {
    if let Some(home) = home_dir() {
        let home_distri = home.join(".distri");
        if let Err(err) = fs::create_dir_all(&home_distri).await {
            tracing::warn!(
                "Failed to prepare ~/.distri directory ({}), falling back to workspace .distri",
                err
            );
        } else {
            return Ok((home_distri.join("device.json"), DeviceStorageScope::Home));
        }
    }

    let workspace_dir = std::env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join(".distri");
    fs::create_dir_all(&workspace_dir).await.map_err(|err| {
        anyhow::anyhow!(
            "Failed to create local .distri directory at {}: {}",
            workspace_dir.display(),
            err
        )
    })?;

    Ok((
        workspace_dir.join("device.json"),
        DeviceStorageScope::Workspace,
    ))
}

async fn persist_device_metadata(path: &Path, device: &DeviceMetadata) -> anyhow::Result<()> {
    let contents = serde_json::to_string_pretty(device)?;
    fs::write(path, contents)
        .await
        .map_err(|err| anyhow::anyhow!("Failed to write device file {}: {}", path.display(), err))
}

async fn load_device_metadata(path: &Path) -> DeviceMetadata {
    if path.exists() {
        match fs::read_to_string(path).await {
            Ok(contents) => match serde_json::from_str::<DeviceMetadata>(&contents) {
                Ok(existing) => return normalize_device_metadata(existing),
                Err(err) => tracing::warn!(
                    "Failed to parse device metadata at {}: {}. Regenerating.",
                    path.display(),
                    err
                ),
            },
            Err(err) => tracing::warn!(
                "Failed to read device metadata at {}: {}. Regenerating.",
                path.display(),
                err
            ),
        }
    }

    normalize_device_metadata(DeviceMetadata::new())
}

impl DeviceMetadata {
    fn new() -> Self {
        let now = Utc::now();
        Self {
            device_id: new_device_id(),
            device_type: default_device_type(),
            os: default_os(),
            arch: default_arch(),
            hostname: detect_hostname(),
            created_at: now,
            updated_at: now,
        }
    }
}

fn normalize_device_metadata(mut device: DeviceMetadata) -> DeviceMetadata {
    if device.device_id.trim().is_empty() {
        device.device_id = new_device_id();
    }
    if device.device_type.trim().is_empty() {
        device.device_type = default_device_type();
    }
    if device.os.trim().is_empty() {
        device.os = default_os();
    }
    if device.arch.trim().is_empty() {
        device.arch = default_arch();
    }
    if device.hostname.is_none() {
        device.hostname = detect_hostname();
    }
    device.updated_at = Utc::now();

    device
}

fn detect_device_type() -> String {
    match std::env::consts::OS {
        "android" | "ios" => "mobile".to_string(),
        "macos" | "linux" | "windows" => "desktop".to_string(),
        _ => "desktop".to_string(),
    }
}

fn detect_hostname() -> Option<String> {
    std::env::var("HOSTNAME")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var("COMPUTERNAME").ok().filter(|v| !v.is_empty()))
}

fn new_device_id() -> String {
    Uuid::new_v4().to_string()
}

fn default_device_type() -> String {
    detect_device_type()
}

fn default_os() -> String {
    std::env::consts::OS.to_string()
}

fn default_arch() -> String {
    std::env::consts::ARCH.to_string()
}

fn utc_now() -> DateTime<Utc> {
    Utc::now()
}

#[derive(Debug, Serialize, ToSchema, JsonSchema)]
pub struct ToolListItem {
    tool_name: String,
    description: String,
    input_schema: serde_json::Value,
}

#[derive(Debug, Deserialize, ToSchema, JsonSchema)]
pub struct ToolSearchQuery {
    search: Option<String>,
}

fn canonical_tool_name(tool: &Arc<dyn distri_core::tools::Tool>) -> String {
    let raw_name = tool.get_name();
    if let Some(plugin) = tool.get_plugin_name() {
        let simple = raw_name
            .split('.')
            .next_back()
            .unwrap_or(raw_name.as_str())
            .to_string();
        format!("{}::{}", plugin, simple)
    } else {
        raw_name
    }
}

#[utoipa::path(
    get,
    path = "/v1/tools",
    tag = "Tools",
    responses((status = 200, description = "List available tools", body = Vec<ToolListItem>))
)]
async fn list_tools(
    query: web::Query<ToolSearchQuery>,
    executor: web::Data<Arc<AgentOrchestrator>>,
) -> HttpResponse {
    let tools = match executor.get_all_available_tools().await {
        Ok(list) => list,
        Err(e) => {
            return HttpResponse::InternalServerError().json(json!({
                "error": format!("Failed to load tools: {}", e)
            }));
        }
    };

    let search = query
        .search
        .as_ref()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty());

    let mut seen = HashSet::new();
    let mut items = Vec::new();

    for tool in tools {
        if tool.is_external() || tool.is_final() {
            continue;
        }

        let canonical_name = canonical_tool_name(&tool);
        if !seen.insert(canonical_name.clone()) {
            continue;
        }

        let description = tool.get_description();
        if let Some(term) = &search {
            let matches_name = canonical_name.to_lowercase().contains(term);
            let matches_description = description.to_lowercase().contains(term);
            if !matches_name && !matches_description {
                continue;
            }
        }

        items.push(ToolListItem {
            tool_name: canonical_name,
            description,
            input_schema: tool.get_parameters(),
        });
    }

    HttpResponse::Ok().json(json!({ "tools": items }))
}

async fn build_workspace(_executor: web::Data<Arc<AgentOrchestrator>>) -> HttpResponse {
    HttpResponse::Ok().json(json!({ "status": "built" }))
}

#[utoipa::path(
    get,
    path = "/v1/agents/{id}",
    tag = "Agents",
    params(("id" = String, Path, description = "Agent ID")),
    responses((status = 200, description = "Get agent definition"))
)]
async fn get_agent_definition(
    id: web::Path<String>,
    executor: web::Data<Arc<AgentOrchestrator>>,
) -> HttpResponse {
    let agent_id = agent_ref_from_path(&id.into_inner());
    // `name@N`: that saved version's definition.
    if let Ok(agent) = distri_types::AgentRef::parse(&agent_id) {
        if agent.version_no().is_some() {
            if let Err(e) = executor.resolve_agent(&agent).await {
                if let Some(resp) = agent_ref_error(&e) {
                    return resp;
                }
            }
        }
    }

    // Try store with cloud metadata first, then fall back to orchestrator resolution
    let (agent, cloud_metadata) = if let Some((cfg, meta)) = executor
        .stores
        .agent_store
        .get_with_cloud_metadata(&agent_id)
        .await
    {
        (Some(cfg), meta)
    } else if let Some(cfg) = executor.get_agent(&agent_id).await {
        (Some(cfg), Default::default())
    } else {
        (None, Default::default())
    };

    let context = Arc::default();
    match agent {
        Some(agent) => match &agent {
            distri_types::configuration::AgentConfig::StandardAgent(def) => {
                let markdown = build_markdown_from_definition(def);
                let tools = executor
                    .get_agent_tools(def, &context)
                    .await
                    .map(|r| r.all_tools)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|t| t.get_tool_definition())
                    .collect();
                HttpResponse::Ok().json(AgentConfigWithTools {
                    agent: agent.clone(),
                    resolved_tools: tools,
                    markdown: Some(markdown),
                    cloud: cloud_metadata,
                })
            }
            distri_types::configuration::AgentConfig::WorkflowAgent(_) => {
                // Workflow agents have no LLM-callable tools and no markdown
                // body. The DAG / triggers / input_schema all live on the
                // flattened `agent` envelope.
                HttpResponse::Ok().json(AgentConfigWithTools {
                    agent,
                    resolved_tools: Vec::new(),
                    markdown: None,
                    cloud: cloud_metadata,
                })
            }
        },
        None => HttpResponse::NotFound().finish(),
    }
}

fn build_markdown_from_definition(def: &StandardDefinition) -> String {
    let mut frontmatter_def = def.clone();
    let instructions = frontmatter_def.instructions.clone();
    frontmatter_def.instructions = String::new();

    let toml_str = toml::to_string(&frontmatter_def).unwrap_or_default();
    format!("---\n{}---\n\n{}", toml_str, instructions)
}

/// Warning severity levels
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "lowercase")]
#[allow(dead_code)]
enum WarningSeverity {
    Warning,
    Error,
}

/// A single validation warning
#[derive(Debug, Clone, Serialize)]
struct ValidationWarning {
    code: String,
    message: String,
    severity: WarningSeverity,
}

/// Response from agent validation endpoint
#[derive(Debug, Serialize)]
struct AgentValidationResponse {
    valid: bool,
    warnings: Vec<ValidationWarning>,
}

/// Validate an agent's configuration and return any warnings
#[utoipa::path(
    get,
    path = "/v1/agents/{id}/validate",
    tag = "Agents",
    params(("id" = String, Path, description = "Agent ID")),
    responses((status = 200, description = "Validation result"))
)]
async fn validate_agent_handler(
    id: web::Path<String>,
    executor: web::Data<Arc<AgentOrchestrator>>,
) -> HttpResponse {
    let agent_id = id.into_inner();
    let mut warnings = Vec::new();

    // Get agent configuration
    let agent = match executor.get_agent(&agent_id).await {
        Some(agent) => agent,
        None => {
            return HttpResponse::NotFound().json(json!({
                "error": "Agent not found"
            }));
        }
    };

    // Extract provider from agent config
    let def = match &agent {
        distri_types::configuration::AgentConfig::StandardAgent(d) => d,
        _ => {
            return HttpResponse::BadRequest().json(json!({
                "error": "WorkflowAgent does not support this endpoint"
            }));
        }
    };
    let provider = def
        .model_settings()
        .map(|ms| ms.inner.provider.clone())
        .unwrap_or(distri_types::ModelProvider::OpenAI {});

    // Check for missing provider secrets
    let secret_store = executor.stores.secret_store.clone();
    let resolver = SecretResolver::new(secret_store);
    let missing_secrets = resolver.get_missing_secrets(&provider).await;

    if !missing_secrets.is_empty() {
        let provider_name = provider.display_name();
        warnings.push(ValidationWarning {
            code: "missing_provider_secret".to_string(),
            message: format!(
                "Missing API key for {}. Configure {} in Settings > Secrets.",
                provider_name,
                missing_secrets.join(", ")
            ),
            severity: WarningSeverity::Error,
        });
    }

    // Check for invalid builtin tool names
    if let Some(ref tools) = def.tools {
        let invalid = tools.invalid_builtin_tools();
        if !invalid.is_empty() {
            warnings.push(ValidationWarning {
                code: "unknown_builtin_tool".to_string(),
                message: format!("Unknown builtin tool(s): {}", invalid.join(", ")),
                severity: WarningSeverity::Error,
            });
        }
        for factory in &tools.dynamic {
            if let Err(e) = distri_core::tools::dynamic_factory::validate_dynamic_tool(factory) {
                warnings.push(ValidationWarning {
                    code: "invalid_dynamic_tool".to_string(),
                    message: e.to_string(),
                    severity: WarningSeverity::Error,
                });
            }
        }
    }

    HttpResponse::Ok().json(AgentValidationResponse {
        valid: warnings.is_empty(),
        warnings,
    })
}

/// An agent path segment as written: `name` or `name@N` (spec
/// agent-versions V1). `@` may arrive raw or as `%40`, and the `/` of a
/// package name as `%2F`.
pub fn agent_ref_from_path(raw: &str) -> String {
    if !raw.contains('%') {
        return raw.to_string();
    }
    raw.replace("%40", "@")
        .replace("%2F", "/")
        .replace("%2f", "/")
}

/// The HTTP answer to an agent reference that names no agent or version.
fn agent_ref_error(e: &AgentError) -> Option<HttpResponse> {
    match e {
        AgentError::NotFound(m) => Some(HttpResponse::NotFound().json(json!({ "error": m }))),
        AgentError::AgentVersionNotFound { agent, version } => {
            Some(HttpResponse::NotFound().json(json!({
                "error": "agent version not found",
                "agent": agent,
                "version": version,
            })))
        }
        AgentError::Validation(m) => Some(HttpResponse::BadRequest().json(json!({ "error": m }))),
        _ => None,
    }
}

async fn get_agent_card(
    agent_name: web::Path<String>,
    executor: web::Data<Arc<AgentOrchestrator>>,
    server_config: web::Data<ServerConfig>,
) -> HttpResponse {
    agent_card_response(agent_name.into_inner(), executor, server_config, false).await
}

/// The pre-1.0 path: the same card plus the 0.x fields old clients read
/// (`distri_a2a::legacy::legacy_card`).
async fn get_agent_card_legacy(
    agent_name: web::Path<String>,
    executor: web::Data<Arc<AgentOrchestrator>>,
    server_config: web::Data<ServerConfig>,
) -> HttpResponse {
    agent_card_response(agent_name.into_inner(), executor, server_config, true).await
}

async fn agent_card_response(
    agent_name: String,
    executor: web::Data<Arc<AgentOrchestrator>>,
    server_config: web::Data<ServerConfig>,
    legacy: bool,
) -> HttpResponse {
    let agent_name = agent_ref_from_path(&agent_name);

    let handler = A2AHandler::new(executor.get_ref().clone());
    match handler
        .agent_def_to_card(agent_name.clone(), Some(server_config.get_ref().clone()))
        .await
    {
        Ok(card) if legacy => HttpResponse::Ok().json(distri_a2a::legacy::legacy_card(&card)),
        Ok(card) => HttpResponse::Ok().json(card),
        Err(distri_core::a2a::A2AError::AgentError(e)) if agent_ref_error(&e).is_some() => {
            agent_ref_error(&e).unwrap_or_else(|| HttpResponse::NotFound().finish())
        }
        Err(e) => {
            let e: distri_a2a::JsonRpcError = e.into();
            HttpResponse::InternalServerError().json(e)
        }
    }
}

/// A2A handler for processing JSON-RPC requests to agents.
/// To provide a custom context implementation:
/// 1. Implement the `GetContext` trait for your custom type
async fn a2a_handler(
    id: web::Path<String>,
    req: web::Json<JsonRpcRequest>,
    executor: web::Data<Arc<AgentOrchestrator>>,
    server_config: Option<web::Data<ServerConfig>>,
    http_request: HttpRequest,
    verbose: Option<web::Data<Option<VerboseLog>>>,
) -> Either<
    actix_web::CustomizeResponder<
        Sse<impl futures_util::stream::Stream<Item = Result<sse::Event, std::convert::Infallible>>>,
    >,
    HttpResponse,
> {
    use actix_web::Responder as _;
    // `name` or `name@N`; the service resolves the reference.
    let agent_id = agent_ref_from_path(&id.into_inner());
    let req = req.into_inner();

    // A2A extensions: activated by the `A2A-Extensions` header (comma-
    // separated or repeated) and `Message.extensions`; echoed back.
    let header_extensions = distri_a2a::parse_extensions_header(
        http_request
            .headers()
            .get_all(distri_a2a::EXTENSIONS_HEADER)
            .filter_map(|v| v.to_str().ok()),
    );
    let activation = distri_core::a2a::service::request_activation(&req, &header_extensions);
    let durable = executor.durable_runs_for_caller().await;
    let mut card_extensions = server_config
        .as_ref()
        .map(|c| c.capabilities.extensions.clone())
        .unwrap_or_default();
    card_extensions.extend(distri_types::a2a_extensions::card_extensions(durable));
    if let Some(uri) = activation.missing_required(&card_extensions) {
        let resp = distri_a2a::JsonRpcResponse::error(
            req.id.clone(),
            distri_a2a::JsonRpcError::extension_support_required(uri),
        );
        return actix_web::Either::Right(HttpResponse::Ok().json(resp));
    }
    let supported: Vec<String> = card_extensions.iter().map(|e| e.uri.clone()).collect();
    let echo = if activation.is_legacy() {
        Vec::new()
    } else {
        activation.echo(&supported)
    };
    let echo_header = (!echo.is_empty()).then(|| echo.join(", "));
    let executor = executor.get_ref();
    let verbose = verbose
        .as_ref()
        .and_then(|data| data.get_ref().as_ref())
        .map(|v| v.is_verbose())
        .unwrap_or(false);

    let (user_id, workspace_id) = http_request
        .extensions()
        .get::<UserContext>()
        .map(|ctx| (ctx.user_id(), ctx.workspace_id()))
        .unwrap_or_else(|| ("local_dev_user".to_string(), None));

    // Workspace-level default model settings, injected by cloud middleware.
    let workspace_model_settings = http_request
        .extensions()
        .get::<distri_types::ModelSettings>()
        .cloned();

    // Who is calling, injected by cloud's auth middleware.
    let caller = http_request
        .extensions()
        .get::<distri_types::RequestCaller>()
        .cloned();

    // The end user the run acts for, injected by cloud's auth middleware
    // from the verified token.
    let identity = http_request
        .extensions()
        .get::<distri_types::RunIdentity>()
        .cloned()
        .unwrap_or_default();

    let result = distri_core::a2a::A2AService::new(executor.clone())
        .with_stream_idle(A2A_STREAM_MAX_IDLE)
        .handle(distri_core::a2a::ServiceRequest {
            agent_id,
            user_id,
            workspace_id,
            req,
            executor_context: None,
            verbose,
            workspace_model_settings,
            caller,
            identity,
            extensions: header_extensions,
        })
        .await;
    match result {
        futures_util::future::Either::Left(stream) => {
            let mut sse = message_stream_sse(stream, A2aStreamLimits::DEFAULT).customize();
            if let Some(v) = &echo_header {
                sse = sse.insert_header((distri_a2a::EXTENSIONS_HEADER, v.clone()));
            }
            actix_web::Either::Left(sse)
        }
        futures_util::future::Either::Right(response) => {
            // A message naming a task that already ended: 409, the JSON-RPC error as its body.
            let mut builder = if response
                .error
                .as_ref()
                .is_some_and(distri_a2a::JsonRpcError::is_task_terminal)
            {
                HttpResponse::Conflict()
            } else {
                HttpResponse::Ok()
            };
            if let Some(v) = &echo_header {
                builder.insert_header((distri_a2a::EXTENSIONS_HEADER, v.clone()));
            }
            actix_web::Either::Right(builder.json(response))
        }
    }
}

/// How often an idle A2A event stream (`message/stream`, a task's events)
/// sends an SSE comment line. A run parked on a question or an approval sends
/// nothing for minutes, and a proxy cuts a silent stream (Cloudflare after
/// 100 s); a comment keeps it open without an event the client must handle.
pub const A2A_SSE_KEEP_ALIVE: std::time::Duration = std::time::Duration::from_secs(15);

/// The idle limit of an A2A event stream; see
/// [`distri_core::a2a::A2A_STREAM_MAX_IDLE`].
pub use distri_core::a2a::A2A_STREAM_MAX_IDLE;

/// Keep-alive interval and idle limit of an A2A SSE body.
#[derive(Debug, Clone, Copy)]
struct A2aStreamLimits {
    keep_alive: std::time::Duration,
    max_idle: std::time::Duration,
}

impl A2aStreamLimits {
    const DEFAULT: Self = Self {
        keep_alive: A2A_SSE_KEEP_ALIVE,
        max_idle: A2A_STREAM_MAX_IDLE,
    };
}

/// The SSE body of an A2A event stream: a `: keep-alive` comment after every
/// `keep_alive` of silence. Every A2A SSE response is built here. The idle
/// limit is applied to the stream before (keep-alives are added outside it,
/// so they never reset it): by the A2A service for `message/stream` and
/// `tasks/resubscribe`, by [`task_events_sse`] for a task's events.
fn a2a_sse<S, E>(
    stream: S,
    limits: A2aStreamLimits,
) -> Sse<impl futures_util::Stream<Item = Result<sse::Event, E>>>
where
    S: futures_util::Stream<Item = Result<sse::Event, E>> + 'static,
    E: Into<Box<dyn std::error::Error>> + 'static,
{
    Sse::from_stream(stream).with_keep_alive(limits.keep_alive)
}

/// A task's event stream: ends after `limits.max_idle` with no event, with a
/// last `event: stream_closed` frame (`{"type": "stream_closed", "reason"}`),
/// unless `probe` says the run waits on its client (a parked client tool
/// call before its deadline), when it stays open.
fn task_events_sse<S, E>(
    stream: S,
    limits: A2aStreamLimits,
    probe: distri_core::a2a::IdleProbe,
) -> Sse<impl futures_util::Stream<Item = Result<sse::Event, E>>>
where
    S: futures_util::Stream<Item = Result<sse::Event, E>> + 'static,
    E: Into<Box<dyn std::error::Error>> + 'static,
{
    let held = distri_core::a2a::end_when_idle_unless_waiting(
        stream,
        limits.max_idle,
        probe,
        |reason: distri_core::a2a::IdleEnd, _parked: bool| {
            let data = json!({ "type": "stream_closed", "reason": reason.as_str() });
            Some(Ok(sse::Event::Data(
                sse::Data::new(data.to_string()).event("stream_closed"),
            )))
        },
    );
    a2a_sse(held, limits)
}

/// The `message/stream` SSE body for the A2A service's stream (whose idle
/// limit the service applies: see `A2AService::run_streaming_session_with_idle`).
fn message_stream_sse<S, E>(
    stream: S,
    limits: A2aStreamLimits,
) -> Sse<impl futures_util::Stream<Item = Result<sse::Event, E>>>
where
    S: futures_util::Stream<Item = Result<distri_core::a2a::SseMessage, E>> + 'static,
    E: Into<Box<dyn std::error::Error>> + 'static,
{
    a2a_sse(
        stream.map(|r| {
            r.map(|m| {
                let mut data = sse::Data::new(m.data);
                if let Some(event) = m.event {
                    data.set_event(event);
                }
                sse::Event::Data(data)
            })
        }),
        limits,
    )
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct LLmRequest {
    messages: Vec<Message>,
    #[serde(default)]
    tools: Vec<ExternalTool>,
    #[serde(default)]
    thread_id: Option<String>,
    #[serde(default)]
    parent_task_id: Option<String>,
    #[serde(default)]
    run_id: Option<String>,
    /// Leave out `model` to run on the default model with these options on top.
    #[serde(default)]
    model_settings: Option<ModelSettingsOverride>,
    #[serde(default)]
    is_sub_task: bool,
    #[serde(default)]
    headers: Option<HashMap<String, String>>,
    /// Optional agent ID to associate with the thread (default: "llm_execute")
    #[serde(default)]
    agent_id: Option<String>,
    /// Optional external ID for linking to external systems
    #[serde(default)]
    external_id: Option<String>,
    /// Whether to load thread history when thread_id is provided (default: true)
    #[serde(default = "default_load_history")]
    load_history: bool,
    /// Optional title for the thread (auto-generated if not provided)
    #[serde(default)]
    title: Option<String>,
    /// Optional searchable tags recorded on the agent span as `distri.tags`
    #[serde(default)]
    tags: Option<HashMap<String, String>>,
}

fn default_load_history() -> bool {
    true
}

async fn llm_execute(
    executor: web::Data<Arc<AgentOrchestrator>>,
    http_request: HttpRequest,
    payload: web::Json<LLmRequest>,
) -> HttpResponse {
    let (user_id, workspace_id_str) = http_request
        .extensions()
        .get::<UserContext>()
        .map(|ctx| (ctx.user_id(), ctx.workspace_id()))
        .unwrap_or_else(|| ("anonymous".to_string(), None));

    // Parse workspace_id from string to Uuid for task-local context
    let workspace_id_uuid = workspace_id_str
        .as_ref()
        .and_then(|ws| uuid::Uuid::parse_str(ws).ok());

    // Log request to file for debugging (if LOG_REQUESTS env var is set)
    if std::env::var("LOG_REQUESTS").is_ok() {
        tokio::spawn({
            let payload_clone = payload.0.clone();
            let user_id = user_id.clone();
            let workspace_id_str = workspace_id_str.clone();
            async move {
                let home = home_dir().unwrap_or_else(|| PathBuf::from("."));
                let requests_dir = home.join(".distri/requests");
                if let Err(e) = fs::create_dir_all(&requests_dir).await {
                    tracing::warn!("Failed to create requests directory: {}", e);
                    return;
                }

                let timestamp = chrono::Utc::now().format("%Y%m%d_%H%M%S_%3f");
                let filename = format!("llm_execute_{}_{}.json", timestamp, user_id);
                let filepath = requests_dir.join(filename);

                let log_data = serde_json::json!({
                    "timestamp": chrono::Utc::now().to_rfc3339(),
                    "user_id": user_id,
                    "workspace_id": workspace_id_str,
                    "payload": payload_clone,
                });

                if let Ok(json_str) = serde_json::to_string_pretty(&log_data) {
                    if let Err(e) = fs::write(&filepath, json_str).await {
                        tracing::warn!("Failed to write request log: {}", e);
                    }
                }
            }
        });
    }

    // Use provided agent_id or default to "llm_execute"
    let agent_id = payload
        .agent_id
        .clone()
        .unwrap_or_else(|| "llm_execute".to_string());

    // Generate or use provided thread_id (needed for history loading)
    let thread_id = payload
        .thread_id
        .clone()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    // Load agent configuration and prepend system message if agent_id is provided
    let mut all_messages = Vec::new();

    // Verify agent exists and load system message if agent_id is provided (and not the default)
    // IMPORTANT: Wrap in task-local context so TenantAgentStore can access user_id and workspace_id
    if let Some(ref aid) = payload.agent_id {
        if aid != "llm_execute" {
            tracing::info!("Verifying and loading agent: {}", aid);

            let agent_exists = executor.get_agent(aid).await.is_some();

            if !agent_exists {
                tracing::error!("Agent '{}' not found", aid);
                return HttpResponse::NotFound().json(json!({
                    "error": format!("Agent '{}' not found", aid),
                }));
            }

            // Load agent system message
            if let Some(system_msg) =
                llm_helpers::load_agent_system_message(&executor, Some(aid.as_str())).await
            {
                tracing::info!("Successfully loaded system message for agent: {}", aid);
                all_messages.push(system_msg);
            } else {
                tracing::warn!(
                    "Agent '{}' found but no system message loaded (empty instructions?)",
                    aid
                );
            }
        }
    }

    // Load thread history if requested
    if payload.load_history && payload.thread_id.is_some() {
        match executor
            .stores
            .task_store
            .get_history(&thread_id, None)
            .await
        {
            Ok(history) => {
                for (_task, task_messages) in history {
                    for task_msg in task_messages {
                        if let distri_types::TaskMessage::Message(msg) = task_msg {
                            all_messages.push(msg);
                        }
                    }
                }
                tracing::debug!(
                    "Loaded {} messages from thread history for thread_id: {}",
                    all_messages.len(),
                    thread_id
                );
            }
            Err(e) => {
                tracing::warn!("Failed to load thread history for {}: {}", thread_id, e);
            }
        }
    }

    // Append the new messages from the request
    all_messages.extend(payload.messages.clone());

    // Load agent model settings if agent_id is provided, then workspace settings.
    let workspace_model_settings = http_request
        .extensions()
        .get::<distri_types::ModelSettings>()
        .cloned();

    // Injected settings win over the server's own stored default, same as in
    // `A2AService::initialize_task`.
    let default_model_settings = match executor
        .effective_default_model_settings(workspace_model_settings)
        .await
    {
        Ok(ms) => ms,
        Err(e) => {
            return HttpResponse::BadRequest().json(json!({ "error": e.to_string() }));
        }
    };

    let base_model_settings: Option<ModelSettings> =
        llm_helpers::load_agent_model_settings(&executor, payload.agent_id.as_deref())
            .await
            .or(default_model_settings);

    // Merge with request's model_settings if provided
    let model_settings = match &payload.model_settings {
        Some(request_ms) => request_ms.resolve(base_model_settings.as_ref()),
        None => base_model_settings,
    };
    if model_settings.is_none() {
        return HttpResponse::BadRequest().json(json!({
            "error": "No model given and no default model is set for the workspace. \
                      Set the workspace's default model or name one in model_settings.model.",
        }));
    }

    let tools = payload
        .tools
        .iter()
        .map(|t| Arc::new(t.clone()) as Arc<dyn distri_types::Tool>)
        .collect();

    let headers = payload.headers.clone();

    // Log final request that will be sent to LLM (if LOG_REQUESTS is set)
    if std::env::var("LOG_REQUESTS").is_ok() {
        tokio::spawn({
            let all_messages_clone = all_messages.clone();
            let user_id = user_id.clone();
            let workspace_id_str = workspace_id_str.clone();
            let agent_id = payload.agent_id.clone();
            async move {
                let home = home_dir().unwrap_or_else(|| PathBuf::from("."));
                let requests_dir = home.join(".distri/requests");
                if let Err(e) = fs::create_dir_all(&requests_dir).await {
                    tracing::warn!("Failed to create requests directory: {}", e);
                    return;
                }

                let timestamp = chrono::Utc::now().format("%Y%m%d_%H%M%S_%3f");
                let filename = format!("llm_execute_final_{}_{}.json", timestamp, user_id);
                let filepath = requests_dir.join(filename);

                let log_data = serde_json::json!({
                    "timestamp": chrono::Utc::now().to_rfc3339(),
                    "user_id": user_id,
                    "workspace_id": workspace_id_str,
                    "agent_id": agent_id,
                    "final_messages": all_messages_clone,
                    "message_count": all_messages_clone.len(),
                });

                if let Ok(json_str) = serde_json::to_string_pretty(&log_data) {
                    if let Err(e) = fs::write(&filepath, json_str).await {
                        tracing::warn!("Failed to write final request log: {}", e);
                    }
                }
            }
        });
    }

    // Generate title from first user message
    let title = payload.title.clone().or_else(|| {
        payload
            .messages
            .iter()
            .find(|m| m.role == distri_types::MessageRole::User)
            .and_then(|m| {
                m.parts.iter().find_map(|p| {
                    if let distri_types::Part::Text(text) = p {
                        Some(text.chars().take(100).collect::<String>())
                    } else {
                        None
                    }
                })
            })
    });

    // Use the new LlmExecuteService to handle thread/task creation and execution
    let caller = http_request
        .extensions()
        .get::<distri_types::RequestCaller>()
        .cloned();
    let service = distri_core::llm_service::LlmExecuteService::new(executor.get_ref().clone())
        .with_caller(caller);

    // Middleware already set task-local context - just call service directly
    let result = service
        .execute(
            user_id.clone(),
            workspace_id_uuid,
            agent_id.clone(),
            Some(thread_id.clone()),
            payload.run_id.clone(),
            payload.parent_task_id.clone(),
            all_messages,
            tools,
            model_settings,
            headers,
            title,
            payload.external_id.clone(),
            payload.is_sub_task,
            payload.tags.clone(),
        )
        .await;

    match result {
        Ok(exec_result) => HttpResponse::Ok().json(json!({
            "finish_reason": format!("{:?}", exec_result.response.finish_reason),
            "content": exec_result.response.content,
            "tool_calls": exec_result.response.tool_calls,
            "usage": exec_result.response.usage,
            "thread_id": exec_result.thread_id,
            "task_id": exec_result.task_id,
        })),
        Err(error) => {
            tracing::error!("[/llm/execute] LLM call failed: {}", error);
            HttpResponse::BadGateway().json(json!({
                "error": error.to_string(),
            }))
        }
    }
}

// Thread handlers
#[derive(Deserialize)]
struct ListThreadsQuery {
    agent_id: Option<String>,
    external_id: Option<String>,
    search: Option<String>,
    from_date: Option<String>, // ISO 8601 format
    to_date: Option<String>,   // ISO 8601 format
    tags: Option<String>,      // Comma-separated
    limit: Option<u32>,
    offset: Option<u32>,
    filter: Option<serde_json::Value>, // Attributes filter
}

#[utoipa::path(
    get,
    path = "/v1/threads",
    tag = "Threads",
    responses((status = 200, description = "List threads"))
)]
async fn list_threads_handler(
    query: web::Query<ListThreadsQuery>,
    coordinator: web::Data<Arc<AgentOrchestrator>>,
) -> HttpResponse {
    // Parse dates from ISO 8601 format
    let from_date = query
        .from_date
        .as_ref()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&chrono::Utc));
    let to_date = query
        .to_date
        .as_ref()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&chrono::Utc));

    // Parse comma-separated tags
    let tags = query
        .tags
        .as_ref()
        .map(|s| s.split(',').map(String::from).collect());

    let filter = distri_types::stores::ThreadListFilter {
        agent_id: query.agent_id.clone(),
        external_id: query.external_id.clone(),
        attributes: query.filter.clone(),
        search: query.search.clone(),
        from_date,
        to_date,
        tags,
    };

    match coordinator
        .list_threads(&filter, query.limit, query.offset)
        .await
    {
        Ok(response) => HttpResponse::Ok().json(response),
        Err(e) => HttpResponse::InternalServerError().json(json!({
            "error": format!("Failed to list threads: {}", e)
        })),
    }
}

#[utoipa::path(
    get,
    path = "/v1/threads/agents",
    tag = "Threads",
    responses((status = 200, description = "List agents by usage"))
)]
async fn list_agents_by_usage(
    coordinator: web::Data<Arc<AgentOrchestrator>>,
    query: web::Query<std::collections::HashMap<String, String>>,
) -> HttpResponse {
    let search = query.get("search").map(|s| s.as_str());
    match coordinator.get_agents_by_usage(search).await {
        Ok(agents) => HttpResponse::Ok().json(agents),
        Err(e) => HttpResponse::InternalServerError().json(json!({
            "error": format!("Failed to get agents by usage: {}", e)
        })),
    }
}

// create_thread_handler removed - threads are now auto-created from first messages

#[utoipa::path(
    get,
    path = "/v1/threads/{thread_id}",
    tag = "Threads",
    params(("thread_id" = String, Path, description = "Thread ID")),
    responses((status = 200, description = "Get thread"))
)]
async fn get_thread_handler(
    path: web::Path<String>,
    coordinator: web::Data<Arc<AgentOrchestrator>>,
) -> HttpResponse {
    let thread_id = path.into_inner();
    match coordinator.get_thread(&thread_id).await {
        Ok(Some(thread)) => HttpResponse::Ok().json(thread),
        Ok(None) => HttpResponse::NotFound().json(json!({
            "error": "Thread not found"
        })),
        Err(e) => HttpResponse::InternalServerError().json(json!({
            "error": format!("Failed to get thread: {}", e)
        })),
    }
}

#[utoipa::path(
    put,
    path = "/v1/threads/{thread_id}",
    tag = "Threads",
    params(("thread_id" = String, Path, description = "Thread ID")),
    responses((status = 200, description = "Update thread"))
)]
async fn update_thread_handler(
    path: web::Path<String>,
    request: web::Json<UpdateThreadRequest>,
    coordinator: web::Data<Arc<AgentOrchestrator>>,
) -> HttpResponse {
    let thread_id = path.into_inner();
    match coordinator
        .update_thread(&thread_id, request.into_inner())
        .await
    {
        Ok(thread) => HttpResponse::Ok().json(thread),
        Err(e) => HttpResponse::BadRequest().json(json!({
            "error": format!("Failed to update thread: {}", e)
        })),
    }
}

#[utoipa::path(
    delete,
    path = "/v1/threads/{thread_id}",
    tag = "Threads",
    params(("thread_id" = String, Path, description = "Thread ID")),
    responses((status = 204, description = "Thread deleted"))
)]
async fn delete_thread_handler(
    path: web::Path<String>,
    coordinator: web::Data<Arc<AgentOrchestrator>>,
) -> HttpResponse {
    let thread_id = path.into_inner();
    match coordinator.delete_thread(&thread_id).await {
        Ok(_) => HttpResponse::NoContent().finish(),
        Err(e) => HttpResponse::InternalServerError().json(json!({
            "error": format!("Failed to delete thread: {}", e)
        })),
    }
}

// ========== Message Read Status Handlers ==========

#[utoipa::path(
    post,
    path = "/v1/threads/{thread_id}/messages/{message_id}/read",
    tag = "Threads",
    params(
        ("thread_id" = String, Path, description = "Thread ID"),
        ("message_id" = String, Path, description = "Message ID"),
    ),
    responses((status = 200, description = "Message marked as read"))
)]
async fn mark_message_read_handler(
    path: web::Path<(String, String)>,
    executor: web::Data<Arc<AgentOrchestrator>>,
) -> HttpResponse {
    let (thread_id, message_id) = path.into_inner();
    match executor
        .stores
        .thread_store
        .mark_message_read(&thread_id, &message_id)
        .await
    {
        Ok(status) => HttpResponse::Ok().json(status),
        Err(e) => HttpResponse::InternalServerError().json(json!({
            "error": format!("Failed to mark message as read: {}", e)
        })),
    }
}

#[utoipa::path(
    get,
    path = "/v1/threads/{thread_id}/messages/{message_id}/read",
    tag = "Threads",
    params(
        ("thread_id" = String, Path, description = "Thread ID"),
        ("message_id" = String, Path, description = "Message ID"),
    ),
    responses((status = 200, description = "Get message read status"))
)]
async fn get_message_read_status_handler(
    path: web::Path<(String, String)>,
    executor: web::Data<Arc<AgentOrchestrator>>,
) -> HttpResponse {
    let (thread_id, message_id) = path.into_inner();
    match executor
        .stores
        .thread_store
        .get_message_read_status(&thread_id, &message_id)
        .await
    {
        Ok(Some(status)) => HttpResponse::Ok().json(status),
        Ok(None) => HttpResponse::NotFound().json(json!({
            "error": "Message not marked as read"
        })),
        Err(e) => HttpResponse::InternalServerError().json(json!({
            "error": format!("Failed to get read status: {}", e)
        })),
    }
}

#[utoipa::path(
    get,
    path = "/v1/threads/{thread_id}/read-status",
    tag = "Threads",
    params(("thread_id" = String, Path, description = "Thread ID")),
    responses((status = 200, description = "Get thread read status"))
)]
async fn get_thread_read_status_handler(
    path: web::Path<String>,
    executor: web::Data<Arc<AgentOrchestrator>>,
) -> HttpResponse {
    let thread_id = path.into_inner();
    match executor
        .stores
        .thread_store
        .get_thread_read_status(&thread_id)
        .await
    {
        Ok(statuses) => HttpResponse::Ok().json(statuses),
        Err(e) => HttpResponse::InternalServerError().json(json!({
            "error": format!("Failed to get thread read status: {}", e)
        })),
    }
}

// ========== Message Voting Handlers ==========

#[derive(Debug, Deserialize, ToSchema)]
struct VoteRequest {
    vote_type: VoteType,
    comment: Option<String>,
}

#[utoipa::path(
    post,
    path = "/v1/threads/{thread_id}/messages/{message_id}/vote",
    tag = "Threads",
    params(
        ("thread_id" = String, Path, description = "Thread ID"),
        ("message_id" = String, Path, description = "Message ID"),
    ),
    responses((status = 200, description = "Vote on message"))
)]
async fn vote_message_handler(
    path: web::Path<(String, String)>,
    request: web::Json<VoteRequest>,
    executor: web::Data<Arc<AgentOrchestrator>>,
) -> HttpResponse {
    let (thread_id, message_id) = path.into_inner();
    let vote_request = VoteMessageRequest {
        thread_id,
        message_id,
        vote_type: request.vote_type,
        comment: request.comment.clone(),
    };

    match executor
        .stores
        .thread_store
        .vote_message(vote_request)
        .await
    {
        Ok(vote) => HttpResponse::Ok().json(vote),
        Err(e) => {
            let error_msg = e.to_string();
            if error_msg.contains("require a comment") {
                HttpResponse::BadRequest().json(json!({
                    "error": error_msg
                }))
            } else {
                HttpResponse::InternalServerError().json(json!({
                    "error": format!("Failed to vote on message: {}", e)
                }))
            }
        }
    }
}

#[utoipa::path(
    delete,
    path = "/v1/threads/{thread_id}/messages/{message_id}/vote",
    tag = "Threads",
    params(
        ("thread_id" = String, Path, description = "Thread ID"),
        ("message_id" = String, Path, description = "Message ID"),
    ),
    responses((status = 204, description = "Vote removed"))
)]
async fn remove_vote_handler(
    path: web::Path<(String, String)>,
    executor: web::Data<Arc<AgentOrchestrator>>,
) -> HttpResponse {
    let (thread_id, message_id) = path.into_inner();
    match executor
        .stores
        .thread_store
        .remove_vote(&thread_id, &message_id)
        .await
    {
        Ok(()) => HttpResponse::NoContent().finish(),
        Err(e) => HttpResponse::InternalServerError().json(json!({
            "error": format!("Failed to remove vote: {}", e)
        })),
    }
}

#[utoipa::path(
    get,
    path = "/v1/threads/{thread_id}/messages/{message_id}/vote",
    tag = "Threads",
    params(
        ("thread_id" = String, Path, description = "Thread ID"),
        ("message_id" = String, Path, description = "Message ID"),
    ),
    responses((status = 200, description = "Get vote summary"))
)]
async fn get_message_vote_summary_handler(
    path: web::Path<(String, String)>,
    executor: web::Data<Arc<AgentOrchestrator>>,
) -> HttpResponse {
    let (thread_id, message_id) = path.into_inner();
    match executor
        .stores
        .thread_store
        .get_message_vote_summary(&thread_id, &message_id)
        .await
    {
        Ok(summary) => HttpResponse::Ok().json(summary),
        Err(e) => HttpResponse::InternalServerError().json(json!({
            "error": format!("Failed to get vote summary: {}", e)
        })),
    }
}

#[utoipa::path(
    get,
    path = "/v1/threads/{thread_id}/messages/{message_id}/votes",
    tag = "Threads",
    params(
        ("thread_id" = String, Path, description = "Thread ID"),
        ("message_id" = String, Path, description = "Message ID"),
    ),
    responses((status = 200, description = "Get message votes"))
)]
async fn get_message_votes_handler(
    path: web::Path<(String, String)>,
    executor: web::Data<Arc<AgentOrchestrator>>,
) -> HttpResponse {
    let (thread_id, message_id) = path.into_inner();
    match executor
        .stores
        .thread_store
        .get_message_votes(&thread_id, &message_id)
        .await
    {
        Ok(votes) => HttpResponse::Ok().json(votes),
        Err(e) => HttpResponse::InternalServerError().json(json!({
            "error": format!("Failed to get message votes: {}", e)
        })),
    }
}

// Tasks endpoints

#[derive(Deserialize)]
pub struct ListTasksQuery {
    pub thread_id: Option<String>,
    /// Scope to the sub-tree rooted at this task (root + all descendants) —
    /// how a monitor asks "what are the children of task X doing?".
    pub parent_task_id: Option<String>,
    /// Filter by status: the schema name (`pending`/`running`/`input_required`/
    /// `completed`/`failed`/`canceled`) or the A2A name the record API uses
    /// (`submitted`/`working`/`input-required`/…).
    pub status: Option<String>,
    /// Only tasks the record API created with this `metadata.to`.
    pub to: Option<String>,
    /// Only tasks run by this agent (a recorded task's `agent_id`).
    pub from: Option<String>,
    /// Only tasks run by this agent (the same as `from`).
    pub agent_id: Option<String>,
    /// `agent_id`'s older spelling.
    pub agent: Option<String>,
    /// Only tasks with no parent.
    #[serde(default)]
    pub roots_only: bool,
    /// Only tasks started as tasks (a kind or a starter): no chat or agent runs.
    #[serde(default)]
    pub started_only: bool,
    /// Only tasks of this kind (the agent file's `[task] kind`).
    pub kind: Option<String>,
    /// Only tasks this starter started (a row's `started_by.id`). distri-cloud also takes
    /// `me`: the caller's own.
    pub started_by: Option<String>,
    /// Only tasks carrying every one of these labels: `tag` repeated
    /// (`tag=unit:3&tag=class:1A`), each may also be comma-separated. Read
    /// from the raw query (see [`query_tags`]).
    #[serde(skip)]
    pub tag: Vec<String>,
    /// Filter by what the task is doing: `queued`, `working`, `needs_input`,
    /// `done`, `failed`, `canceled`.
    pub state: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
}

use distri_types::stores::TaskWithActivity;

/// The store filter for a `GET /v1/tasks` request (its query, repeated `tag`s,
/// and a `parent_task_id` sub-tree resolved through the caller's scope), or
/// the response refusing it.
pub async fn request_task_filter(
    store: &dyn distri_types::stores::TaskStore,
    req: &HttpRequest,
    mut query: ListTasksQuery,
) -> Result<distri_types::stores::TaskListFilter, HttpResponse> {
    query.tag = query_tags(req.query_string());
    let filter = task_list_filter(&query)
        .map_err(|message| HttpResponse::BadRequest().json(json!({ "error": message })))?;
    Ok(match query.parent_task_id.as_deref() {
        // Sub-tree scope: the descendants of the root, not the root itself
        // (the caller already has it). The walk is scoped like every read.
        Some(root) => {
            let tasks = store.list_descendant_tasks(root).await.map_err(|e| {
                HttpResponse::InternalServerError().json(json!({
                    "error": format!("Failed to list tasks: {}", e)
                }))
            })?;
            distri_types::stores::TaskListFilter {
                task_ids: Some(
                    tasks
                        .into_iter()
                        .map(|t| t.id)
                        .filter(|id| id != root)
                        .collect(),
                ),
                ..filter
            }
        }
        None => filter,
    })
}

/// Every `tag` of a raw query string, repeated or comma-separated.
pub fn query_tags(query_string: &str) -> Vec<String> {
    let mut tags: Vec<String> = Vec::new();
    let pairs: Vec<(String, String)> = serde_urlencoded::from_str(query_string).unwrap_or_default();
    for (k, v) in pairs {
        if k == "tag" {
            for t in v.split(',').map(str::trim).filter(|t| !t.is_empty()) {
                if !tags.iter().any(|have| have == t) {
                    tags.push(t.to_string());
                }
            }
        }
    }
    tags
}

/// The store filter for `GET /v1/tasks`, or what is wrong with the query.
pub fn task_list_filter(
    query: &ListTasksQuery,
) -> Result<distri_types::stores::TaskListFilter, String> {
    let mut statuses: Option<Vec<distri_types::TaskStatus>> = None;
    if let Some(status) = query.status.as_deref() {
        // An unknown name matches nothing, as before.
        statuses = Some(record::parse_status(status).into_iter().collect());
    }
    if let Some(state) = query.state.as_deref() {
        let state = distri_types::RunState::parse(state)
            .ok_or_else(|| format!("unknown state {state:?}"))?;
        let wanted: Vec<_> = state
            .task_statuses()
            .iter()
            .filter_map(|s| record::parse_status(s))
            .collect();
        statuses = Some(match statuses {
            Some(prev) => prev.into_iter().filter(|s| wanted.contains(s)).collect(),
            None => wanted,
        });
    }
    let mut named: Vec<&str> = [
        query.agent_id.as_deref(),
        query.agent.as_deref(),
        query.from.as_deref(),
    ]
    .into_iter()
    .flatten()
    .collect();
    named.dedup();
    if named.len() > 1 {
        return Err("agent_id, agent and from name different agents".into());
    }
    let agent_id = named.first().map(|a| a.to_string());
    let tags = query.tag.clone();
    Ok(distri_types::stores::TaskListFilter {
        thread_id: query.thread_id.clone(),
        task_ids: None,
        statuses,
        kind: query.kind.clone(),
        started_by: query.started_by.clone().filter(|s| !s.is_empty()),
        agent_id,
        tags,
        to: query.to.clone(),
        roots_only: query.roots_only,
        started_only: query.started_only,
        limit: query.limit.unwrap_or(50).min(200),
        offset: query.offset.unwrap_or(0),
    })
}

/// A task row + its monitor projection (typed; serde flattens both).
fn task_with_activity(
    task: &distri_types::Task,
    activity: Option<distri_types::stores::TaskActivity>,
) -> TaskWithActivity {
    TaskWithActivity {
        task: task.clone(),
        activity: activity.unwrap_or_default(),
    }
}

#[utoipa::path(
    get,
    path = "/v1/tasks",
    tag = "Agents",
    responses((status = 200, description = "List tasks (optionally scoped to a parent task's sub-tree), newest first, with a latest-update preview per task"))
)]
async fn list_tasks(
    req: HttpRequest,
    query: web::Query<ListTasksQuery>,
    executor: web::Data<Arc<AgentOrchestrator>>,
) -> HttpResponse {
    let store = &executor.stores.task_store;
    let filter = match request_task_filter(store.as_ref(), &req, query.into_inner()).await {
        Ok(filter) => filter,
        Err(response) => return response,
    };
    // Every filter, the order and the page run in the store.
    match store.list_tasks_filtered(&filter).await {
        Ok(page) => {
            // Enrich the page with each task's latest activity (preview +
            // last_event_at). Page-sized, so the N+1 stays bounded.
            let mut enriched = Vec::with_capacity(page.len());
            for (t, invocation) in &page {
                let activity = store.task_activity(&t.id).await.unwrap_or(None);
                let mut row = task_with_activity(t, activity);
                row.activity.apply_invocation(invocation);
                row.settle();
                enriched.push(row);
            }
            HttpResponse::Ok().json(enriched)
        }
        Err(e) => HttpResponse::InternalServerError().json(json!({
            "error": format!("Failed to list tasks: {}", e)
        })),
    }
}

#[utoipa::path(
    get,
    path = "/v1/tasks/{task_id}",
    tag = "Agents",
    params(("task_id" = String, Path, description = "Task ID")),
    responses((status = 200, description = "Get one task with its latest-update preview"), (status = 404, description = "Unknown task"))
)]
async fn get_task_handler(
    path: web::Path<String>,
    executor: web::Data<Arc<AgentOrchestrator>>,
) -> HttpResponse {
    let task_id = path.into_inner();
    match executor.stores.task_store.get_task(&task_id).await {
        Ok(Some(task)) => {
            let activity = executor
                .stores
                .task_store
                .task_activity(&task.id)
                .await
                .unwrap_or(None);
            let mut row = task_with_activity(&task, activity);
            // A recorded task's agent, title and metadata, from its invocation.
            if let Ok(Some(invocation)) = executor.stores.task_store.task_invocation(&task.id).await
            {
                row.activity.apply_invocation(&invocation);
            }
            row.settle();
            HttpResponse::Ok().json(row)
        }
        Ok(None) => {
            HttpResponse::NotFound().json(json!({ "error": format!("task '{task_id}' not found") }))
        }
        Err(e) => HttpResponse::InternalServerError().json(json!({
            "error": format!("Failed to get task: {}", e)
        })),
    }
}

#[utoipa::path(
    get,
    path = "/v1/tasks/{task_id}/events",
    tag = "Agents",
    params(("task_id" = String, Path, description = "Task ID")),
    responses((status = 200, description = "SSE stream of the task's agent events; closes when the task reaches a terminal state"), (status = 404, description = "Unknown task, or one the caller cannot read"))
)]
async fn task_events_handler(
    path: web::Path<String>,
    executor: web::Data<Arc<AgentOrchestrator>>,
    http_request: HttpRequest,
) -> Either<
    actix_web::CustomizeResponder<
        Sse<impl futures_util::stream::Stream<Item = Result<sse::Event, std::convert::Infallible>>>,
    >,
    HttpResponse,
> {
    use actix_web::Responder as _;
    let task_id = path.into_inner();
    // This is `event-stream`'s own method, so it activates `event-stream`;
    // envelopes of `client-tools` / `durable-runs` follow the request's
    // `A2A-Extensions` header, as on a stream (G3).
    let active = distri_core::a2a::mapper::task_events_activation(
        http_request
            .headers()
            .get_all(distri_a2a::EXTENSIONS_HEADER)
            .filter_map(|v| v.to_str().ok()),
    );
    let echo = active.echo(
        &distri_types::a2a_extensions::card_extensions(executor.durable_runs_for_caller().await)
            .iter()
            .map(|e| e.uri.clone())
            .collect::<Vec<_>>(),
    );
    // The broadcaster is keyed by task id alone; the task store decides who
    // may read a task (a multi-tenant host scopes it to the caller), so a task
    // it does not return is not found and its events are never streamed.
    match executor.stores.task_store.get_task(&task_id).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return actix_web::Either::Right(
                HttpResponse::NotFound().json(json!({ "error": "Task not found" })),
            )
        }
        Err(e) => {
            return actix_web::Either::Right(HttpResponse::InternalServerError().json(json!({
                "error": format!("Failed to read task: {}", e)
            })))
        }
    }
    // follow_stream ends on the task's own terminal event, so monitors don't
    // hold connections open after a child finishes. Cloud's Redis broadcaster
    // replays buffered events first; the in-process one is live-only.
    match executor.broadcaster().follow_stream(&task_id).await {
        Ok(stream) => {
            let stream = stream
                .filter(move |event| {
                    futures_util::future::ready(distri_core::a2a::mapper::task_events_include(
                        &active, event,
                    ))
                })
                .map(|event| {
                    let payload =
                        serde_json::to_string(&event).unwrap_or_else(|_| "{}".to_string());
                    Ok(sse::Event::Data(sse::Data::new(payload)))
                });
            let probe = {
                let orchestrator = executor.get_ref().clone();
                let task_id = task_id.clone();
                std::sync::Arc::new(move || {
                    let orchestrator = orchestrator.clone();
                    let task_id = task_id.clone();
                    Box::pin(async move {
                        distri_core::a2a::service::waiting_on_client(&orchestrator, &task_id).await
                    }) as futures_util::future::BoxFuture<'static, _>
                }) as distri_core::a2a::IdleProbe
            };
            let mut sse = task_events_sse(stream, A2aStreamLimits::DEFAULT, probe).customize();
            if !echo.is_empty() {
                sse = sse.insert_header((distri_a2a::EXTENSIONS_HEADER, echo.join(", ")));
            }
            actix_web::Either::Left(sse)
        }
        Err(e) => actix_web::Either::Right(HttpResponse::InternalServerError().json(json!({
            "error": format!("Failed to subscribe to task events: {}", e)
        }))),
    }
}

#[utoipa::path(
    post,
    path = "/v1/tasks/{task_id}/compact",
    tag = "Agents",
    params(("task_id" = String, Path, description = "Task ID")),
    responses((status = 200, description = "Compaction result"))
)]
async fn compact_task_handler(
    path: web::Path<String>,
    executor: web::Data<Arc<AgentOrchestrator>>,
) -> HttpResponse {
    let task_id = path.into_inner();
    match executor.compact_task(&task_id).await {
        Ok(Some(result)) => HttpResponse::Ok().json(distri_types::CompactTaskResponse {
            compacted: true,
            reason: None,
            tier: result.tier.clone(),
            tokens_before: Some(result.tokens_before),
            tokens_after: Some(result.tokens_after),
            entries_affected: Some(result.entries_affected),
            usage_ratio: Some(result.usage_ratio),
        }),
        Ok(None) => HttpResponse::Ok().json(distri_types::CompactTaskResponse::nothing_to_compact(
            "No entries to compact",
        )),
        Err(e) => HttpResponse::InternalServerError().json(json!({
            "error": format!("Failed to compact task: {}", e)
        })),
    }
}

// Thread messages endpoint
#[utoipa::path(
    get,
    path = "/v1/threads/{thread_id}/messages",
    tag = "Threads",
    params(("thread_id" = String, Path, description = "Thread ID")),
    responses((status = 200, description = "Get thread messages"))
)]
async fn get_thread_messages(
    path: web::Path<String>,
    executor: web::Data<Arc<AgentOrchestrator>>,
    query: Option<web::Query<MessageFilter>>,
) -> HttpResponse {
    let thread_id = path.into_inner();

    let query = query.map(|q| q.into_inner());
    match get_a2a_messages(executor.stores.task_store.clone(), &thread_id, query).await {
        Ok(messages) => HttpResponse::Ok().json(messages),
        Err(e) => HttpResponse::InternalServerError().json(json!({
            "error": format!("Failed to get thread messages: {}", e)
        })),
    }
}

#[utoipa::path(
    get,
    path = "/v1/home/stats",
    tag = "Configuration",
    responses((status = 200, description = "Get home stats"))
)]
async fn get_home_stats(executor: web::Data<Arc<AgentOrchestrator>>) -> HttpResponse {
    match executor.stores.thread_store.get_home_stats().await {
        Ok(stats) => HttpResponse::Ok().json(stats),
        Err(e) => {
            tracing::error!(error = ?e, "Failed to get home stats");
            HttpResponse::InternalServerError().json(json!({
                "error": format!("Failed to load home stats: {}", e)
            }))
        }
    }
}

#[utoipa::path(
    post,
    path = "/v1/agents",
    tag = "Agents",
    request_body(content = String, content_type = "text/markdown", description = "Agent definition in markdown with TOML frontmatter"),
    responses((status = 200, description = "Create a new agent"))
)]
async fn create_agent(
    req: actix_web::HttpRequest,
    body: web::Bytes,
    executor: web::Data<Arc<AgentOrchestrator>>,
) -> HttpResponse {
    let mut agent_config = match parse_agent_body(content_type(&req), &body).await {
        Ok(config) => config,
        Err(refused) => return refused,
    };
    if let Some(refused) = agent_save_refusal(&agent_config) {
        return refused;
    }

    // One environment per agent: fill in a missing environment and check
    // tools, sub-agents and workflow steps against it.
    if let Err(e) = executor.prepare_agent_for_save(&mut agent_config).await {
        return HttpResponse::UnprocessableEntity().json(json!({ "error": e }));
    }

    if let Err(e) = executor.register_agent_config(agent_config.clone()).await {
        return HttpResponse::BadRequest().json(json!({
            "error": format!("Failed to create agent: {}", e)
        }));
    }
    saved_agent_response(&executor, agent_config).await
}

fn content_type(req: &actix_web::HttpRequest) -> &str {
    req.headers()
        .get(actix_web::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
}

/// An agent body as create (`POST /v1/agents`) and update (`PUT /v1/agents/{id}`) read it.
/// JSON is the tagged [`AgentConfig`] (`agent_type`: `standard_agent` or `workflow_agent`, so a
/// workflow stays a workflow with its steps), else `{"markdown": "..."}`, else a bare
/// [`StandardDefinition`] (older clients). Any other body is markdown with TOML frontmatter.
async fn parse_agent_body(
    content_type: &str,
    body: &[u8],
) -> Result<distri_types::configuration::AgentConfig, HttpResponse> {
    use distri_types::configuration::AgentConfig;
    if content_type.contains("application/json") {
        if let Ok(config) = serde_json::from_slice::<AgentConfig>(body) {
            return Ok(config);
        }
        return match serde_json::from_slice::<UpdateAgentRequest>(body) {
            Ok(UpdateAgentRequest::MarkdownOnly { markdown }) => {
                parse_agent_markdown_content(&markdown)
                    .await
                    .map(AgentConfig::StandardAgent)
                    .map_err(|e| {
                        HttpResponse::BadRequest().json(json!({
                            "error": format!("Failed to parse agent markdown: {}", e)
                        }))
                    })
            }
            Ok(UpdateAgentRequest::Full(def)) => Ok(AgentConfig::StandardAgent(def)),
            Err(e) => Err(HttpResponse::BadRequest().json(json!({
                "error": format!("Failed to parse agent JSON: {}", e)
            }))),
        };
    }
    let content = String::from_utf8(body.to_vec()).map_err(|e| {
        HttpResponse::BadRequest().json(json!({
            "error": format!("Invalid UTF-8 body: {}", e)
        }))
    })?;
    parse_agent_markdown_content(&content)
        .await
        .map(AgentConfig::StandardAgent)
        .map_err(|e| {
            HttpResponse::BadRequest().json(json!({
                "error": format!("Failed to parse agent markdown: {}", e)
            }))
        })
}

/// The checks an agent passes before it is saved (create and update): a standard agent's
/// builtin and dynamic tools, a workflow's [`workflow_save_refusal`]. `None` when it may be saved.
fn agent_save_refusal(
    agent_config: &distri_types::configuration::AgentConfig,
) -> Option<HttpResponse> {
    let distri_types::configuration::AgentConfig::StandardAgent(definition) = agent_config else {
        return workflow_save_refusal(agent_config);
    };
    let tools = definition.tools.as_ref()?;
    let invalid = tools.invalid_builtin_tools();
    if !invalid.is_empty() {
        return Some(HttpResponse::BadRequest().json(json!({
            "error": format!(
                "Unknown builtin tool(s): {}. Valid tools: {}",
                invalid.join(", "),
                distri_types::VALID_BUILTIN_TOOLS.join(", ")
            )
        })));
    }
    for factory in &tools.dynamic {
        if let Err(e) = distri_core::tools::dynamic_factory::validate_dynamic_tool(factory) {
            return Some(HttpResponse::BadRequest().json(json!({ "error": e.to_string() })));
        }
    }
    None
}

/// What create and update answer with a saved agent: a standard agent with its resolved tools
/// and round-tripped markdown; a workflow as stored (no tools, no markdown).
async fn saved_agent_response(
    executor: &AgentOrchestrator,
    agent_config: distri_types::configuration::AgentConfig,
) -> HttpResponse {
    let Some((agent, cloud)) = executor
        .stores
        .agent_store
        .get_with_cloud_metadata(agent_config.get_name())
        .await
    else {
        return HttpResponse::Ok().json(agent_config);
    };
    match &agent_config {
        distri_types::configuration::AgentConfig::StandardAgent(definition) => {
            let markdown = build_markdown_from_definition(definition);
            let context = Arc::default();
            let tools = executor
                .get_agent_tools(definition, &context)
                .await
                .map(|r| {
                    r.all_tools
                        .into_iter()
                        .map(|t| t.get_tool_definition())
                        .collect()
                })
                .unwrap_or_default();
            HttpResponse::Ok().json(AgentConfigWithTools {
                agent,
                resolved_tools: tools,
                markdown: Some(markdown),
                cloud,
            })
        }
        distri_types::configuration::AgentConfig::WorkflowAgent(_) => {
            HttpResponse::Ok().json(AgentConfigWithTools {
                agent,
                resolved_tools: Vec::new(),
                markdown: None,
                cloud,
            })
        }
    }
}

/// The checks a workflow definition passes before it is saved (create and update): it parses,
/// its channel surface is valid, every waiting step's audience is written out
/// (`validate_audiences`), its triggers pass their checks (`validate_triggers`) and its `result`
/// template reads only `input` and `steps` (`validate_result`). `None` when it may be saved (or
/// is not a workflow).
fn workflow_save_refusal(
    agent_config: &distri_types::configuration::AgentConfig,
) -> Option<HttpResponse> {
    let distri_types::configuration::AgentConfig::WorkflowAgent(def) = agent_config else {
        return None;
    };
    match serde_json::from_value::<distri_workflow::WorkflowDefinition>(def.definition.clone()) {
        Ok(wf) => {
            if let Err(e) = wf.validate_channel_surface() {
                return Some(HttpResponse::UnprocessableEntity().json(json!({
                    "error": format!("Invalid workflow channel surface: {e}")
                })));
            }
            if let Err(e) = wf.validate_audiences() {
                return Some(HttpResponse::UnprocessableEntity().json(json!({
                    "error": format!("Invalid workflow audience: {e}")
                })));
            }
            if let Err(e) = wf.validate_triggers() {
                return Some(HttpResponse::UnprocessableEntity().json(json!({
                    "error": format!("Invalid workflow trigger: {e}")
                })));
            }
            if let Err(e) = wf.validate_result() {
                return Some(HttpResponse::UnprocessableEntity().json(json!({
                    "error": format!("Invalid workflow result: {e}")
                })));
            }
            None
        }
        Err(e) => Some(HttpResponse::BadRequest().json(json!({
            "error": format!("Invalid workflow definition: {e}")
        }))),
    }
}

/// A JSON body that is only an agent's markdown (`{"markdown": "..."}`), or a bare
/// standard definition.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum UpdateAgentRequest {
    MarkdownOnly { markdown: String },
    Full(StandardDefinition),
}

#[utoipa::path(
    put,
    path = "/v1/agents/{id}",
    tag = "Agents",
    params(("id" = String, Path, description = "Agent ID")),
    request_body(content = String, content_type = "text/markdown", description = "Agent definition in markdown with TOML frontmatter"),
    responses((status = 200, description = "Update an agent"))
)]
async fn update_agent(
    id: web::Path<String>,
    req: actix_web::HttpRequest,
    body: web::Bytes,
    executor: web::Data<Arc<AgentOrchestrator>>,
) -> HttpResponse {
    // The same parsing and checks as create: a workflow stays a workflow with its steps.
    let mut agent_config = match parse_agent_body(content_type(&req), &body).await {
        Ok(config) => config,
        Err(refused) => return refused,
    };
    if let Some(refused) = agent_save_refusal(&agent_config) {
        return refused;
    }

    // The name is the path's.
    let agent_id = id.into_inner();
    match &mut agent_config {
        distri_types::configuration::AgentConfig::StandardAgent(def) => def.name = agent_id,
        distri_types::configuration::AgentConfig::WorkflowAgent(def) => def.name = agent_id,
    }

    // One environment per agent (same rules as create).
    if let Err(e) = executor.prepare_agent_for_save(&mut agent_config).await {
        return HttpResponse::UnprocessableEntity().json(json!({ "error": e }));
    }

    if let Err(e) = executor.update_agent_config(agent_config.clone()).await {
        // An agent the caller has no row of (a system agent, another's): a bare 404 that
        // says nothing of it.
        if matches!(
            e.downcast_ref::<distri_types::AgentError>(),
            Some(distri_types::AgentError::AgentNotFound(_))
        ) {
            return HttpResponse::NotFound().json(json!({ "error": "agent not found" }));
        }
        return HttpResponse::BadRequest().json(json!({
            "error": format!("Failed to update agent: {}", e)
        }));
    }
    saved_agent_response(&executor, agent_config).await
}

/// Proxy an HTTP request with server-side secret resolution.
///
/// Accepts `HttpRequestInput`, resolves `$VAR_NAME` from secrets/connections,
/// executes the request, and returns `HttpRequestResponse`. Secrets never
/// appear in the response.
///
/// A caller that acts for an end user or an embed visitor (its `RunIdentity`,
/// set by the host from the verified token) may not resolve the workspace's
/// secrets or connections: such a request is refused.
async fn proxy_request_handler(
    req: HttpRequest,
    executor: web::Data<Arc<AgentOrchestrator>>,
    body: web::Json<distri_types::http_request::HttpRequestInput>,
) -> HttpResponse {
    use distri_core::tools::request::{execute_http_request, SecretAccess};
    use distri_core::tools::resolve::ResolveContext;

    let end_user = req
        .extensions()
        .get::<distri_types::RunIdentity>()
        .is_some_and(|i| i.is_end_user());
    let access = if end_user {
        SecretAccess::None
    } else {
        SecretAccess::Full
    };

    let secret_store = executor.stores.secret_store.clone();

    let resolve_ctx = ResolveContext {
        env_vars: std::collections::HashMap::new(),
        secret_store,
    };

    match execute_http_request(&body, &resolve_ctx, Some(&executor.stores), &access).await {
        Ok(response) => HttpResponse::Ok().json(response),
        Err(e) => {
            tracing::warn!(error = ?e, "Request proxy failed");
            HttpResponse::BadRequest().json(serde_json::json!({ "error": e.to_string() }))
        }
    }
}

#[utoipa::path(
    delete,
    path = "/v1/agents/{id}",
    tag = "Agents",
    params(("id" = String, Path, description = "Agent ID")),
    responses((status = 204, description = "Agent deleted"))
)]
async fn delete_agent(
    executor: web::Data<Arc<AgentOrchestrator>>,
    path: web::Path<String>,
) -> HttpResponse {
    let id = path.into_inner();
    // Triggers are indexed by agent name; read it before the row goes.
    let name = executor
        .stores
        .agent_store
        .get(&id)
        .await
        .map(|config| config.get_name().to_string());
    match executor.stores.agent_store.delete(&id).await {
        Ok(()) => {
            // A deleted workflow agent's schedules, webhooks and tools stop
            // firing with it.
            if let (Some(registry), Some(name)) =
                (executor.workflow_trigger_registry.as_ref(), name)
            {
                // Bindings are per workspace; the caller's is the agent's.
                let workspace_id =
                    distri_types::context::current_workspace_id().map(|w| w.to_string());
                if let Err(err) = registry.unregister(&name, workspace_id.as_deref()).await {
                    tracing::warn!(error = %err, agent = %name, "unregister workflow triggers");
                }
            }
            HttpResponse::NoContent().finish()
        }
        Err(err) => {
            tracing::warn!(error = ?err, "Failed to delete agent");
            HttpResponse::NotFound().json(json!({ "error": format!("Agent not found: {}", id) }))
        }
    }
}

#[utoipa::path(
    get,
    path = "/v1/schema/agent",
    tag = "Agents",
    responses((status = 200, description = "Get agent JSON schema"))
)]
async fn get_agent_schema() -> HttpResponse {
    use schemars::schema_for;
    let schema = schema_for!(StandardDefinition);
    HttpResponse::Ok().json(schema)
}

/// Get DAG representation for an agent
#[utoipa::path(
    get,
    path = "/v1/agents/{id}/dag",
    tag = "Agents",
    params(("id" = String, Path, description = "Agent ID")),
    responses((status = 200, description = "Get agent DAG"))
)]
async fn get_agent_dag(
    id: web::Path<String>,
    executor: web::Data<Arc<AgentOrchestrator>>,
) -> HttpResponse {
    let agent_id = id.into_inner();

    // Get agent config and create agent instance to get DAG
    let agent_config = match executor.get_agent(&agent_id).await {
        Some(config) => config,
        None => {
            return HttpResponse::NotFound().json(json!({
                "error": "Agent not found"
            }));
        }
    };

    // Create temporary context for agent instantiation
    let context = Arc::new(distri_core::agent::ExecutorContext {
        agent_id: agent_id.clone(),
        orchestrator: Some(executor.get_ref().clone()),
        ..Default::default()
    });

    // Create agent instance and get DAG
    match executor
        .create_agent_from_config(agent_config, context)
        .await
    {
        Ok(agent) => {
            let dag = agent.get_dag();
            HttpResponse::Ok().json(dag)
        }
        Err(e) => HttpResponse::InternalServerError().json(json!({
            "error": format!("Failed to create agent: {}", e)
        })),
    }
}

#[derive(Deserialize)]
struct CompleteToolRequest {
    tool_call_id: String,
    tool_response: distri_types::ToolResponse,
}

/// Complete an external tool execution. Durable mode (S3): a duplicate is
/// 200 `{status:"duplicate"}`, a conflict or a late (expired) result 409, an
/// unknown call (or one the caller may not see) 404 with the legacy "No
/// pending external tool execution found" text.
///
/// The path's agent (`name` or `name@N`) is not used: the answer resumes the
/// task at the version it is pinned to (spec agent-versions V3).
async fn complete_tool_handler(
    request: web::Json<CompleteToolRequest>,
    executor: web::Data<Arc<AgentOrchestrator>>,
) -> HttpResponse {
    let req = request.into_inner();

    let orchestrator: Arc<AgentOrchestrator> = executor.get_ref().clone();
    let outcome = orchestrator
        .clone()
        .complete_tool_call(&req.tool_call_id, req.tool_response)
        .await;
    match outcome {
        Ok(distri_core::durable::CompleteToolOutcome::Completed) => {
            HttpResponse::Ok().json(json!({
                "success": true,
                "status": "completed",
                "message": "Tool completed successfully"
            }))
        }
        Ok(distri_core::durable::CompleteToolOutcome::Duplicate) => {
            HttpResponse::Ok().json(json!({
                "success": true,
                "status": "duplicate",
                "message": "Tool already completed with this result"
            }))
        }
        Err(e) => {
            let mut builder = match e.http_status() {
                409 => HttpResponse::Conflict(),
                403 => HttpResponse::Forbidden(),
                404 => HttpResponse::NotFound(),
                _ => HttpResponse::BadRequest(),
            };
            builder.json(json!({
                "success": false,
                "status": e.status(),
                "error": e.to_string()
            }))
        }
    }
}

/// `GET /tasks/{task_id}/pending-calls` — the task's pending calls (bare
/// array).
async fn task_pending_calls_handler(
    path: web::Path<String>,
    executor: web::Data<Arc<AgentOrchestrator>>,
) -> HttpResponse {
    let task_id = path.into_inner();
    match executor.list_task_pending_calls(&task_id).await {
        Ok(Some(calls)) => {
            HttpResponse::Ok().json(distri_core::a2a::service::pending_calls_json(&calls))
        }
        // A task that does not exist (yet) or that the caller cannot read:
        // an empty list, so the answer reveals nothing either way (G4).
        Ok(None) => HttpResponse::Ok().json(json!([])),
        Err(e) => HttpResponse::InternalServerError().json(json!({ "error": e.to_string() })),
    }
}

/// `GET /threads/{thread_id}/pending-calls` — pending calls of the thread's
/// tasks (bare array), for a client that reloaded (S4).
async fn thread_pending_calls_handler(
    path: web::Path<String>,
    executor: web::Data<Arc<AgentOrchestrator>>,
) -> HttpResponse {
    let thread_id = path.into_inner();
    match executor.list_thread_pending_calls(&thread_id).await {
        Ok(Some(calls)) => {
            HttpResponse::Ok().json(distri_core::a2a::service::pending_calls_json(&calls))
        }
        // Unknown or not the caller's: empty, as for a thread with no calls (G4).
        Ok(None) => HttpResponse::Ok().json(json!([])),
        Err(e) => HttpResponse::InternalServerError().json(json!({ "error": e.to_string() })),
    }
}

#[derive(Deserialize)]
struct ClaimPendingCallRequest {
    instance_id: String,
    /// Lease in seconds (default 60).
    #[serde(default)]
    lease_secs: Option<u64>,
}

/// `POST /pending-calls/{id}/claim {instance_id}` — 200 `{claimed:true,
/// until}`; 409 `{claimed:false, claimed_by, until}` when another instance
/// holds it (or `{status}` when it is no longer pending); 404 unknown (S5).
async fn claim_pending_call_handler(
    path: web::Path<String>,
    request: web::Json<ClaimPendingCallRequest>,
    executor: web::Data<Arc<AgentOrchestrator>>,
) -> HttpResponse {
    use distri_types::ClientClaimOutcome;
    let id = path.into_inner();
    let req = request.into_inner();
    let lease = std::time::Duration::from_secs(req.lease_secs.unwrap_or(60).clamp(1, 3600));
    match executor
        .claim_pending_call(&id, &req.instance_id, lease)
        .await
    {
        Ok(ClientClaimOutcome::Claimed { until }) => {
            HttpResponse::Ok().json(json!({ "claimed": true, "until": until.to_rfc3339() }))
        }
        Ok(ClientClaimOutcome::Held { by, until }) => HttpResponse::Conflict().json(json!({
            "claimed": false,
            "claimed_by": by,
            "until": until.to_rfc3339()
        })),
        Ok(ClientClaimOutcome::Closed(status)) => {
            HttpResponse::Conflict().json(json!({ "claimed": false, "status": status.as_str() }))
        }
        Ok(ClientClaimOutcome::NotFound) => HttpResponse::NotFound()
            .json(json!({ "error": format!("pending call '{id}' not found") })),
        Err(e) => HttpResponse::InternalServerError().json(json!({ "error": e.to_string() })),
    }
}

/// `POST /pending-calls/{id}/answer {text? | choice? | approved?}` — a
/// person answers a question (`ask_user`) or an approval. 200
/// `{status:"completed"|"duplicate"}`; 400 an answer that does not fit (or a
/// call that is not a question); 404 unknown or not the caller's; 409 already
/// answered differently, or closed.
async fn answer_pending_call_handler(
    path: web::Path<String>,
    request: web::Json<distri_core::durable::PendingAnswer>,
    executor: web::Data<Arc<AgentOrchestrator>>,
) -> HttpResponse {
    let id = path.into_inner();
    let orchestrator: Arc<AgentOrchestrator> = executor.get_ref().clone();
    match orchestrator
        .answer_pending_call(&id, &request.into_inner())
        .await
    {
        Ok(distri_core::durable::CompleteToolOutcome::Completed) => {
            HttpResponse::Ok().json(json!({ "id": id, "status": "completed" }))
        }
        Ok(distri_core::durable::CompleteToolOutcome::Duplicate) => {
            HttpResponse::Ok().json(json!({ "id": id, "status": "duplicate" }))
        }
        Err(e) => {
            let code = actix_web::http::StatusCode::from_u16(e.http_status())
                .unwrap_or(actix_web::http::StatusCode::BAD_REQUEST);
            HttpResponse::build(code).json(json!({
                "id": id,
                "status": e.status(),
                "error": e.to_string()
            }))
        }
    }
}

/// Complete an inline hook call. This is used when hooks are configured as `inline`
/// and the agent is awaiting a mutation before resuming execution.
async fn complete_hook_handler(
    request: web::Json<InlineHookResponse>,
    executor: web::Data<Arc<AgentOrchestrator>>,
) -> HttpResponse {
    let req = request.into_inner();
    match executor
        .complete_inline_hook(&req.hook_id, req.mutation)
        .await
    {
        Ok(()) => HttpResponse::Ok().json(json!({
            "success": true,
            "message": "Hook completed successfully"
        })),
        Err(e) => HttpResponse::BadRequest().json(json!({
            "success": false,
            "error": e
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::http::header;
    use actix_web::test::TestRequest;
    use distri_core::agent::PromptRegistry;
    use distri_core::types::configuration::{DbConnectionConfig, StoreConfig};
    use distri_core::AgentOrchestratorBuilder;
    use std::path::Path;
    use tempfile::tempdir;

    async fn build_executor(temp_path: &Path) -> Arc<AgentOrchestrator> {
        let db_path = temp_path.join("agents.db");

        let mut store_config = StoreConfig::default();
        store_config.session.ephemeral = true;
        store_config.metadata.db_config = Some(DbConnectionConfig {
            database_url: db_path.to_string_lossy().to_string(),
            max_connections: 1,
        });

        let stores = distri_core::initialize_stores(&store_config).await.unwrap();
        let prompt_registry = Arc::new(PromptRegistry::with_defaults().await.unwrap());

        let workspace_fs = {
            use distri_core::types::configuration::ObjectStorageConfig;
            use distri_filesystem::{create_file_system, FileSystemConfig};
            let fs_config = FileSystemConfig {
                object_store: ObjectStorageConfig::FileSystem {
                    base_path: temp_path.to_string_lossy().to_string(),
                },
                root_prefix: None,
            };
            std::sync::Arc::new(create_file_system(fs_config).await.unwrap())
        };

        let orchestrator = AgentOrchestratorBuilder::default()
            .with_stores(stores)
            .with_prompt_registry(prompt_registry)
            .with_store_config(store_config)
            .with_workspace_filesystem(workspace_fs)
            .build()
            .await
            .unwrap();

        Arc::new(orchestrator)
    }

    #[actix_rt::test]
    async fn delete_agent_unregisters_its_triggers() {
        use distri_types::workflow_triggers::WorkflowTrigger;
        use distri_workflow::{
            EntryPoint, InMemoryWorkflowTriggerRegistry, WorkflowDefinition, WorkflowStep,
            WorkflowTriggerRegistry,
        };

        let temp_dir = tempdir().unwrap();
        let registry = Arc::new(InMemoryWorkflowTriggerRegistry::new());
        let mut executor = Arc::try_unwrap(build_executor(temp_dir.path()).await)
            .unwrap_or_else(|_| panic!("executor is not shared yet"));
        executor.workflow_trigger_registry = Some(registry.clone());
        let executor = Arc::new(executor);

        let definition = StandardDefinition {
            name: "morning_brief_schedule".to_string(),
            description: "Scheduled".to_string(),
            instructions: "Do something".to_string(),
            ..Default::default()
        };
        let request = TestRequest::default()
            .insert_header((header::CONTENT_TYPE, "application/json"))
            .to_http_request();
        let created = create_agent(
            request,
            web::Bytes::from(serde_json::to_vec(&definition).unwrap()),
            web::Data::new(executor.clone()),
        )
        .await;
        assert_eq!(created.status(), actix_web::http::StatusCode::OK);

        let workflow = WorkflowDefinition::new(vec![WorkflowStep::checkpoint("s", "S", "ok")])
            .with_entry_points(vec![EntryPoint {
                id: "main".into(),
                label: "Main".into(),
                description: None,
                starts_at: "s".into(),
                preset_results: Default::default(),
                required_inputs: vec![],
                triggers: vec![WorkflowTrigger::Schedule {
                    cron: "0 0 8 * * *".into(),
                    timezone: None,
                    enabled: true,
                    input: None,
                    deliver_to: None,
                }],
                tags: vec![],
            }]);
        registry
            .register("morning_brief_schedule", None, &workflow)
            .await
            .unwrap();
        assert_eq!(registry.list_schedules().await.unwrap().len(), 1);

        let deleted = delete_agent(
            web::Data::new(executor.clone()),
            web::Path::from("morning_brief_schedule".to_string()),
        )
        .await;
        assert_eq!(deleted.status(), actix_web::http::StatusCode::NO_CONTENT);
        assert!(registry.list_schedules().await.unwrap().is_empty());
    }

    #[actix_rt::test]
    async fn create_agent_persists_to_agent_store() {
        let temp_dir = tempdir().unwrap();
        let executor = build_executor(temp_dir.path()).await;

        let request = TestRequest::default()
            .insert_header((header::CONTENT_TYPE, "application/json"))
            .to_http_request();

        let definition = StandardDefinition {
            name: "test_agent_store".to_string(),
            description: "Test agent".to_string(),
            instructions: "Do something".to_string(),
            ..Default::default()
        };
        let body = serde_json::to_vec(&definition).unwrap();

        let response = create_agent(
            request,
            web::Bytes::from(body),
            web::Data::new(executor.clone()),
        )
        .await;
        assert_eq!(response.status(), actix_web::http::StatusCode::OK);

        let stored = executor.stores.agent_store.get("test_agent_store").await;
        assert!(stored.is_some(), "agent config should be persisted");
    }

    fn workflow_with_audience(name: &str, to: serde_json::Value) -> Vec<u8> {
        let def = distri_types::configuration::WorkflowAgentDefinition {
            name: name.to_string(),
            description: "desk".into(),
            version: "0.1.0".into(),
            definition: json!({"id": name, "steps": [{"id": "look", "label": "Look",
                "kind": {"type": "client_tool", "tool": "lookup_customer", "to": to}}]}),
            input_schema: None,
            triggers: vec![],
            channels: None,
            connections: vec![],
            tools: None,
            memory: None,
            task: None,
        };
        serde_json::to_vec(&distri_types::configuration::AgentConfig::WorkflowAgent(
            def,
        ))
        .unwrap()
    }

    #[actix_rt::test]
    async fn saving_a_workflow_refuses_an_audience_the_payload_could_pick() {
        let temp_dir = tempdir().unwrap();
        let executor = build_executor(temp_dir.path()).await;
        let json_req = || {
            TestRequest::default()
                .insert_header((header::CONTENT_TYPE, "application/json"))
                .to_http_request()
        };
        for forged in [json!(["{input.to}"]), json!(["role:{input.role}"])] {
            let created = create_agent(
                json_req(),
                web::Bytes::from(workflow_with_audience("desk", forged.clone())),
                web::Data::new(executor.clone()),
            )
            .await;
            assert_eq!(
                created.status(),
                actix_web::http::StatusCode::UNPROCESSABLE_ENTITY,
                "create {forged}"
            );
            let updated = update_agent(
                web::Path::from("desk".to_string()),
                json_req(),
                web::Bytes::from(workflow_with_audience("desk", forged.clone())),
                web::Data::new(executor.clone()),
            )
            .await;
            assert_eq!(
                updated.status(),
                actix_web::http::StatusCode::UNPROCESSABLE_ENTITY,
                "update {forged}"
            );
            let body = body_json(updated).await;
            assert!(
                body["error"].as_str().unwrap().contains("audience"),
                "{body}"
            );
        }
        assert!(executor.stores.agent_store.get("desk").await.is_none());

        // Written out (a template only after `user:`): saved.
        let created = create_agent(
            json_req(),
            web::Bytes::from(workflow_with_audience(
                "desk",
                json!(["group:support", "user:{input.assignee}"]),
            )),
            web::Data::new(executor.clone()),
        )
        .await;
        assert_eq!(created.status(), actix_web::http::StatusCode::OK);
    }

    #[actix_rt::test]
    async fn updating_a_workflow_keeps_its_kind_and_steps() {
        let temp_dir = tempdir().unwrap();
        let executor = build_executor(temp_dir.path()).await;
        let json_req = || {
            TestRequest::default()
                .insert_header((header::CONTENT_TYPE, "application/json"))
                .to_http_request()
        };
        let created = create_agent(
            json_req(),
            web::Bytes::from(workflow_with_audience("desk", json!(["group:support"]))),
            web::Data::new(executor.clone()),
        )
        .await;
        assert_eq!(created.status(), actix_web::http::StatusCode::OK);

        // The same workflow with a second step, sent to PUT under another name in the body.
        let mut changed: serde_json::Value =
            serde_json::from_slice(&workflow_with_audience("other", json!(["group:support"])))
                .unwrap();
        changed["definition"]["steps"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id": "tell", "label": "Tell",
                "kind": {"type": "client_tool", "tool": "notify", "to": ["group:support"]}}));
        let updated = update_agent(
            web::Path::from("desk".to_string()),
            json_req(),
            web::Bytes::from(serde_json::to_vec(&changed).unwrap()),
            web::Data::new(executor.clone()),
        )
        .await;
        assert_eq!(updated.status(), actix_web::http::StatusCode::OK);
        let body = body_json(updated).await;
        assert_eq!(body["agent_type"], "workflow_agent", "{body}");

        let stored = executor.stores.agent_store.get("desk").await;
        let Some(distri_types::configuration::AgentConfig::WorkflowAgent(def)) = stored else {
            panic!("PUT must keep a workflow a workflow: {stored:?}");
        };
        assert_eq!(def.name, "desk");
        let steps: Vec<&str> = def.definition["steps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["id"].as_str().unwrap())
            .collect();
        assert_eq!(steps, ["look", "tell"]);
        assert!(executor.stores.agent_store.get("other").await.is_none());
    }

    #[actix_rt::test]
    async fn updating_a_standard_agent_keeps_it_standard() {
        let temp_dir = tempdir().unwrap();
        let executor = build_executor(temp_dir.path()).await;
        let json_req = || {
            TestRequest::default()
                .insert_header((header::CONTENT_TYPE, "application/json"))
                .to_http_request()
        };
        let def = |instructions: &str| StandardDefinition {
            name: "helper".to_string(),
            description: "Helps".to_string(),
            instructions: instructions.to_string(),
            ..Default::default()
        };
        let created = create_agent(
            json_req(),
            web::Bytes::from(serde_json::to_vec(&def("Help.")).unwrap()),
            web::Data::new(executor.clone()),
        )
        .await;
        assert_eq!(created.status(), actix_web::http::StatusCode::OK);

        // A bare definition, then the tagged form, then markdown only: each stays standard.
        let tagged = serde_json::to_vec(
            &distri_types::configuration::AgentConfig::StandardAgent(def("Help twice.")),
        )
        .unwrap();
        let markdown = serde_json::to_vec(&json!({
            "markdown": build_markdown_from_definition(&def("Help thrice."))
        }))
        .unwrap();
        for (body, instructions) in [
            (serde_json::to_vec(&def("Help once.")).unwrap(), "Help once."),
            (tagged, "Help twice."),
            (markdown, "Help thrice."),
        ] {
            let updated = update_agent(
                web::Path::from("helper".to_string()),
                json_req(),
                web::Bytes::from(body),
                web::Data::new(executor.clone()),
            )
            .await;
            assert_eq!(updated.status(), actix_web::http::StatusCode::OK, "{instructions}");
            let answer = body_json(updated).await;
            assert_eq!(answer["agent_type"], "standard_agent", "{answer}");
            assert!(answer["markdown"].is_string(), "{answer}");
            let stored = executor.stores.agent_store.get("helper").await;
            let Some(distri_types::configuration::AgentConfig::StandardAgent(saved)) = stored
            else {
                panic!("PUT must keep a standard agent standard: {stored:?}");
            };
            assert_eq!(saved.instructions.trim(), instructions);
        }
    }

    fn memory_store_config() -> StoreConfig {
        let mut store_config = StoreConfig::default();
        store_config.metadata.db_config = Some(DbConnectionConfig {
            database_url: format!("file:{}?mode=memory&cache=shared", uuid::Uuid::new_v4()),
            max_connections: 1,
        });
        store_config
    }

    async fn durable_executor(store: distri_core::InMemoryDurableStore) -> Arc<AgentOrchestrator> {
        let runtime = distri_core::durable::DurableRuntime::new(
            Arc::new(store.clone()),
            Arc::new(store),
            Arc::new(distri_core::InProcessWakeNotifier::new()),
            Arc::new(distri_core::durable::NoopResumeHook),
        );
        Arc::new(
            AgentOrchestratorBuilder::default()
                .with_store_config(memory_store_config())
                .with_durable_runtime(runtime)
                .build()
                .await
                .unwrap(),
        )
    }

    async fn body_json(resp: HttpResponse) -> serde_json::Value {
        let bytes = actix_web::body::to_bytes(resp.into_body()).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn pending_call(id: &str, task_id: &str, thread_id: &str) -> distri_types::NewPendingCall {
        distri_types::NewPendingCall {
            id: id.into(),
            workspace_id: None,
            task_id: task_id.into(),
            thread_id: thread_id.into(),
            kind: distri_types::PendingCallKind::ClientTool,
            tool_name: Some("pick".into()),
            request: json!({ "tool_call_id": id, "tool_name": "pick", "input": {} }),
            deadline: None,
        }
    }

    /// G4: a thread or task that does not exist (yet), or one the caller's
    /// stores do not return (another user's), lists no pending calls with
    /// 200 — never a 404 that tells the two apart, never the other's calls.
    #[actix_rt::test]
    async fn pending_calls_of_unknown_or_unreadable_threads_are_empty() {
        use distri_types::PendingCallStore as _;
        let store = distri_core::InMemoryDurableStore::default();
        let executor = durable_executor(store.clone()).await;
        // Someone else's run: its rows are not in this caller's stores.
        store
            .create(pending_call("call_theirs", "task-theirs", "thread-theirs"))
            .await
            .unwrap();
        // The caller's own task, as a control.
        executor
            .stores
            .task_store
            .get_or_create_task("thread-mine", "task-mine")
            .await
            .unwrap();
        store
            .create(pending_call("call_mine", "task-mine", "thread-mine"))
            .await
            .unwrap();

        for (path, want) in [("thread-unknown", json!([])), ("thread-theirs", json!([]))] {
            let resp = thread_pending_calls_handler(
                web::Path::from(path.to_string()),
                web::Data::new(executor.clone()),
            )
            .await;
            assert_eq!(resp.status(), actix_web::http::StatusCode::OK, "{path}");
            assert_eq!(body_json(resp).await, want, "{path}");
        }
        for (path, len) in [("task-unknown", 0), ("task-theirs", 0), ("task-mine", 1)] {
            let resp = task_pending_calls_handler(
                web::Path::from(path.to_string()),
                web::Data::new(executor.clone()),
            )
            .await;
            assert_eq!(resp.status(), actix_web::http::StatusCode::OK, "{path}");
            let body = body_json(resp).await;
            assert_eq!(body.as_array().unwrap().len(), len, "{path}: {body}");
            assert!(!body.to_string().contains("call_theirs"));
        }
    }

    /// G3: `GET /tasks/{id}/events` sends `client-tools` envelopes only when
    /// the request's `A2A-Extensions` header activates the extension.
    #[actix_rt::test]
    async fn task_events_follow_the_extensions_header() {
        use actix_web::Responder as _;
        use distri_types::{AgentEvent, AgentEventType};
        let temp_dir = tempdir().unwrap();
        let executor = build_executor(temp_dir.path()).await;

        for header in [
            None,
            Some(distri_types::a2a_extensions::DistriExtension::ClientTools.uri()),
        ] {
            let task_id = uuid::Uuid::new_v4().to_string();
            executor
                .stores
                .task_store
                .get_or_create_task("thread-events", &task_id)
                .await
                .unwrap();
            let mut req = TestRequest::get();
            if let Some(h) = header {
                req = req.insert_header((distri_a2a::EXTENSIONS_HEADER, h));
            }
            let http_request = req.to_http_request();
            let resp = match task_events_handler(
                web::Path::from(task_id.clone()),
                web::Data::new(executor.clone()),
                http_request.clone(),
            )
            .await
            {
                Either::Left(sse) => sse.respond_to(&http_request).map_into_boxed_body(),
                Either::Right(r) => panic!("expected a stream, got {}", r.status()),
            };
            let echoed = resp
                .headers()
                .get(distri_a2a::EXTENSIONS_HEADER)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_string();
            assert!(
                echoed.contains("event-stream"),
                "event-stream echoed: {echoed}"
            );
            let orch = executor.clone();
            let tid = task_id.clone();
            tokio::spawn(async move {
                let broadcaster = orch.broadcaster();
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                for e in [
                    AgentEventType::RunStarted {},
                    AgentEventType::ToolCalls {
                        step_id: "s".into(),
                        parent_message_id: None,
                        tool_calls: vec![],
                    },
                    AgentEventType::RunFinished {
                        success: true,
                        total_steps: 1,
                        failed_steps: 0,
                        usage: None,
                        context_budget: None,
                    },
                ] {
                    let mut ev = AgentEvent::new(e);
                    ev.task_id = tid.clone();
                    broadcaster.publish(&tid, ev).await.unwrap();
                }
            });
            let body = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                actix_web::body::to_bytes(resp.into_body()),
            )
            .await
            .expect("stream ends on the task's end")
            .unwrap();
            let body = String::from_utf8_lossy(&body);
            assert!(body.contains("run_started"), "{body}");
            assert!(body.contains("run_finished"), "{body}");
            assert_eq!(
                body.contains("tool_calls"),
                header.is_some(),
                "header {header:?}: {body}"
            );
        }
    }

    /// An agent store with history: each save is a version (spec
    /// agent-versions V2), like cloud's `agent_config_versions`.
    #[derive(Default)]
    struct HistoryStore(std::sync::Mutex<HashMap<String, Vec<distri_types::AgentConfig>>>);

    #[async_trait::async_trait]
    impl distri_types::stores::AgentStore for HistoryStore {
        async fn list(
            &self,
            _c: Option<String>,
            _l: Option<usize>,
        ) -> (Vec<distri_types::AgentConfig>, Option<String>) {
            let all = self.0.lock().unwrap();
            (
                all.values().filter_map(|v| v.last().cloned()).collect(),
                None,
            )
        }
        async fn get(&self, name: &str) -> Option<distri_types::AgentConfig> {
            self.0.lock().unwrap().get(name)?.last().cloned()
        }
        async fn get_version(&self, name: &str, n: u32) -> Option<distri_types::AgentConfig> {
            let all = self.0.lock().unwrap();
            all.get(name)?.get((n as usize).checked_sub(1)?).cloned()
        }
        async fn register(&self, c: distri_types::AgentConfig) -> anyhow::Result<()> {
            self.0
                .lock()
                .unwrap()
                .entry(c.get_name().to_string())
                .or_default()
                .push(c);
            Ok(())
        }
        async fn update(&self, c: distri_types::AgentConfig) -> anyhow::Result<()> {
            self.register(c).await
        }
        async fn clear(&self) -> anyhow::Result<()> {
            Ok(())
        }
        async fn delete(&self, _id: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    async fn versioned_executor(history: bool) -> Arc<AgentOrchestrator> {
        let mut stores = distri_core::initialize_stores(&memory_store_config())
            .await
            .unwrap();
        if history {
            stores.agent_store = Arc::new(HistoryStore::default());
        }
        let executor = Arc::new(
            AgentOrchestratorBuilder::default()
                .with_stores(stores)
                .build()
                .await
                .unwrap(),
        );
        for (name, instructions) in [("helper", "v1"), ("helper", "v2"), ("pkg/agent", "v1")] {
            executor
                .register_agent_definition(StandardDefinition {
                    name: name.into(),
                    description: "versioned".into(),
                    instructions: instructions.into(),
                    ..Default::default()
                })
                .await
                .unwrap();
        }
        executor
    }

    macro_rules! versioned_app {
        ($history:expr) => {
            actix_web::test::init_service(
                actix_web::App::new()
                    .app_data(web::Data::new(versioned_executor($history).await))
                    .app_data(web::Data::new(ServerConfig {
                        base_url: "http://h/v1".into(),
                        ..Default::default()
                    }))
                    .configure(distri),
            )
            .await
        };
    }

    macro_rules! get_json {
        ($app:expr, $uri:expr) => {{
            let resp =
                actix_web::test::call_service(&$app, TestRequest::get().uri($uri).to_request())
                    .await;
            let status = resp.status().as_u16();
            let body = actix_web::test::read_body(resp).await;
            (
                status,
                serde_json::from_slice::<serde_json::Value>(&body).unwrap_or_default(),
            )
        }};
    }

    #[test]
    fn agent_path_segments_decode_at_and_slash() {
        assert_eq!(agent_ref_from_path("a@3"), "a@3");
        assert_eq!(agent_ref_from_path("a%403"), "a@3");
        assert_eq!(agent_ref_from_path("pkg%2Fa%402"), "pkg/a@2");
        assert_eq!(agent_ref_from_path("pkg%2fa"), "pkg/a");
    }

    #[actix_rt::test]
    async fn a_pinned_card_is_served_on_name_at_n() {
        let app = versioned_app!(true);
        for uri in [
            "/agents/helper@1/.well-known/agent-card.json",
            "/agents/helper%401/.well-known/agent-card.json",
            "/agents/helper@1/.well-known/agent.json",
        ] {
            let (status, card) = get_json!(app, uri);
            assert_eq!(status, 200, "{uri}: {card}");
            assert_eq!(card["name"], "helper", "{uri}");
            assert_eq!(
                card["supportedInterfaces"][0]["url"], "http://h/v1/agents/helper@1",
                "{uri}"
            );
            let ext = card["capabilities"]["extensions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["uri"] == distri_types::a2a_extensions::AGENT_EXTENSION_URI)
                .cloned()
                .unwrap();
            assert_eq!(ext["params"]["version_no"], 1, "{uri}");
        }
        // A package name with `/` sent as %2F.
        let (status, card) = get_json!(app, "/agents/pkg%2Fagent%401/.well-known/agent-card.json");
        assert_eq!(status, 200, "{card}");
        assert_eq!(
            card["supportedInterfaces"][0]["url"],
            "http://h/v1/agents/pkg/agent@1"
        );

        // An unknown version is a 404.
        let (status, body) = get_json!(app, "/agents/helper@9/.well-known/agent-card.json");
        assert_eq!(status, 404);
        assert_eq!(body["error"], "agent version not found");
        // `name@N` on the definition route: that version.
        let (status, body) = get_json!(app, "/agents/helper@1");
        assert_eq!(status, 200);
        let text = body.to_string();
        assert!(text.contains(r#""instructions":"v1""#), "{text}");
        let (status, _) = get_json!(app, "/agents/helper@9");
        assert_eq!(status, 404);
    }

    #[actix_rt::test]
    async fn a_server_without_history_only_has_latest() {
        let app = versioned_app!(false);
        let (status, card) = get_json!(app, "/agents/helper@latest/.well-known/agent-card.json");
        assert_eq!(status, 200, "{card}");
        assert_eq!(
            card["supportedInterfaces"][0]["url"],
            "http://h/v1/agents/helper"
        );
        let (status, body) = get_json!(app, "/agents/helper@1/.well-known/agent-card.json");
        assert_eq!(status, 404);
        assert_eq!(body["error"], "agent version not found");

        // A2A on an unknown version: -32001 with the agent and version.
        let req = TestRequest::post()
            .uri("/agents/helper%401")
            .set_json(json!({
                "jsonrpc": "2.0", "id": "1", "method": "SendMessage",
                "params": { "message": {
                    "messageId": "m1", "role": "ROLE_USER",
                    "parts": [{ "text": "hi" }]
                }}
            }))
            .to_request();
        let resp = actix_web::test::call_service(&app, req).await;
        let body: serde_json::Value =
            serde_json::from_slice(&actix_web::test::read_body(resp).await).unwrap();
        assert_eq!(body["error"]["code"], -32001, "{body}");
        assert_eq!(
            body["error"]["data"],
            json!({ "agent": "helper", "version": 1 })
        );
    }

    /// Poll the next frame of an SSE body, within `within`.
    async fn next_frame<B: actix_web::body::MessageBody + Unpin>(
        body: &mut B,
        within: std::time::Duration,
    ) -> Option<Result<actix_web::web::Bytes, B::Error>> {
        tokio::time::timeout(
            within,
            futures_util::future::poll_fn(|cx| std::pin::Pin::new(&mut *body).poll_next(cx)),
        )
        .await
        .expect("a frame (or the end) within the timeout")
    }

    /// A `message/stream` whose run sent one event and then parked (an
    /// approval with no deadline): it never yields again.
    fn parked_message_stream(
    ) -> impl futures_util::Stream<Item = Result<distri_core::a2a::SseMessage, std::convert::Infallible>>
    {
        futures_util::stream::once(async {
            Ok(distri_core::a2a::SseMessage::new(
                None,
                "{\"working\":true}".into(),
            ))
        })
        .chain(futures_util::stream::pending())
    }

    /// T5638: a parked run sends nothing; its `message/stream` keeps sending
    /// comment frames every interval and does not end on its own (within its
    /// idle limit).
    #[actix_web::test]
    async fn parked_stream_stays_open_with_keep_alives() {
        use std::time::{Duration, Instant};

        let every = Duration::from_millis(20);
        let limits = A2aStreamLimits {
            keep_alive: every,
            max_idle: Duration::from_secs(60),
        };
        let mut body = Box::pin(message_stream_sse(parked_message_stream(), limits));
        let first = next_frame(&mut body, Duration::from_secs(2)).await;
        assert!(
            matches!(&first, Some(Ok(b)) if b.starts_with(b"data: ")),
            "the run's event first: {first:?}"
        );

        // Then keep-alives, one per interval: from the first to the sixth
        // takes five intervals (four, allowing for timer jitter).
        match next_frame(&mut body, Duration::from_secs(2)).await {
            Some(Ok(bytes)) => assert_eq!(bytes, ": keep-alive\n\n", "frame 0"),
            other => panic!("frame 0: {other:?}"),
        }
        let started = Instant::now();
        for i in 1..6 {
            match next_frame(&mut body, Duration::from_secs(2)).await {
                Some(Ok(bytes)) => assert_eq!(bytes, ": keep-alive\n\n", "frame {i}"),
                other => panic!("frame {i}: {other:?}"),
            }
        }
        assert!(
            started.elapsed() >= every * 4,
            "frames come one per interval, not all at once ({:?})",
            started.elapsed()
        );
        assert!(
            matches!(
                next_frame(&mut body, Duration::from_secs(2)).await,
                Some(Ok(_))
            ),
            "the stream has not ended"
        );
        assert_eq!(A2aStreamLimits::DEFAULT.keep_alive, Duration::from_secs(15));
    }

    /// A task's event stream as the route builds its body: the run's events
    /// as SSE data.
    fn parked_task_events(
    ) -> impl futures_util::Stream<Item = Result<sse::Event, std::convert::Infallible>> {
        futures_util::stream::once(async {
            Ok(sse::Event::Data(sse::Data::new("{\"working\":true}")))
        })
        .chain(futures_util::stream::pending())
    }

    fn probe(check: distri_core::a2a::IdleCheck) -> distri_core::a2a::IdleProbe {
        std::sync::Arc::new(move || {
            Box::pin(async move { check }) as futures_util::future::BoxFuture<'static, _>
        })
    }

    /// A task's event stream whose run waits on nothing ends cleanly after its
    /// idle limit with no data event (keep-alives do not count), with a last
    /// `stream_closed` frame. The client resumes and is checked again.
    #[actix_web::test]
    async fn an_idle_task_event_stream_ends_with_stream_closed() {
        use std::time::{Duration, Instant};

        let idle = Duration::from_millis(150);
        let limits = A2aStreamLimits {
            keep_alive: Duration::from_millis(20),
            max_idle: idle,
        };
        let started = Instant::now();
        let mut body = Box::pin(task_events_sse(
            parked_task_events(),
            limits,
            probe(distri_core::a2a::IdleCheck::Close {
                reason: distri_core::a2a::IdleEnd::Idle,
                parked: false,
            }),
        ));
        let mut data = Vec::new();
        let mut keep_alives = 0;
        loop {
            match next_frame(&mut body, Duration::from_secs(5)).await {
                Some(Ok(b)) if b.starts_with(b":") => keep_alives += 1,
                Some(Ok(b)) => data.push(String::from_utf8_lossy(&b).to_string()),
                Some(Err(e)) => panic!("stream error: {e}"),
                None => break,
            }
        }
        assert!(started.elapsed() >= idle, "{:?}", started.elapsed());
        assert_eq!(data.len(), 2, "{data:?}");
        assert!(
            data[1].starts_with("event: stream_closed\n")
                && data[1].contains("\"reason\":\"idle\""),
            "the last frame says the stream closed: {data:?}"
        );
        assert!(
            keep_alives >= 2,
            "kept alive until then, and keep-alives did not reset the limit ({keep_alives})"
        );
        assert_eq!(A2aStreamLimits::DEFAULT.max_idle, Duration::from_secs(300));
    }

    /// A task's event stream whose run is parked on its client's tool stays
    /// open across many idle limits, with keep-alives.
    #[actix_web::test]
    async fn a_task_event_stream_waiting_on_its_client_stays_open() {
        use std::time::Duration;

        let idle = Duration::from_millis(50);
        let limits = A2aStreamLimits {
            keep_alive: Duration::from_millis(20),
            max_idle: idle,
        };
        let mut body = Box::pin(task_events_sse(
            parked_task_events(),
            limits,
            probe(distri_core::a2a::IdleCheck::Hold),
        ));
        let started = std::time::Instant::now();
        while started.elapsed() < idle * 8 {
            match next_frame(&mut body, Duration::from_secs(2)).await {
                Some(Ok(_)) => {}
                other => panic!("the stream ended or failed while held: {other:?}"),
            }
        }
    }

    /// An active run is never cut: a stream that keeps sending data events
    /// well past the idle limit (each sooner than the limit) stays open until
    /// the run's own stream ends, and the probe is never asked.
    #[actix_web::test]
    async fn an_active_stream_is_not_ended_by_the_idle_limit() {
        use std::time::{Duration, Instant};

        let idle = Duration::from_millis(100);
        let limits = A2aStreamLimits {
            keep_alive: Duration::from_secs(60),
            max_idle: idle,
        };
        // 12 events 40 ms apart: about 480 ms, nearly five idle limits.
        let active = futures_util::stream::iter(0..12).then(|i| async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            Ok::<_, std::convert::Infallible>(sse::Event::Data(sse::Data::new(format!(
                "{{\"event\":{i}}}"
            ))))
        });
        let started = Instant::now();
        let mut body = Box::pin(task_events_sse(
            active,
            limits,
            probe(distri_core::a2a::IdleCheck::Close {
                reason: distri_core::a2a::IdleEnd::Idle,
                parked: false,
            }),
        ));
        let mut data = 0;
        while let Some(frame) = next_frame(&mut body, Duration::from_secs(5)).await {
            let bytes = frame.unwrap_or_else(|e| panic!("stream error: {e}"));
            // The keep-alive timer's first tick comes at once; only data counts.
            if bytes.starts_with(b"data: ") {
                data += 1;
            } else {
                assert!(bytes.starts_with(b":"), "{bytes:?}");
            }
        }
        assert_eq!(data, 12, "every event arrived; the stream was not cut");
        assert!(started.elapsed() >= idle * 4, "{:?}", started.elapsed());
    }
}
