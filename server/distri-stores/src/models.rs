use crate::schema::*;
use chrono::NaiveDateTime;
use diesel::prelude::*;

#[derive(Debug, Clone, Queryable, Identifiable, Selectable)]
#[diesel(table_name = agent_configs, primary_key(name))]
pub struct AgentConfigModel {
    pub name: String,
    pub config: String,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
}

#[derive(Debug, Clone, Insertable)]
#[diesel(table_name = agent_configs)]
pub struct NewAgentConfigModel<'a> {
    pub name: &'a str,
    pub config: &'a str,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
}

#[derive(Debug, Clone, AsChangeset)]
#[diesel(table_name = agent_configs)]
pub struct AgentConfigChangeset<'a> {
    pub config: &'a str,
    pub updated_at: NaiveDateTime,
}

#[derive(Debug, Clone, Queryable, Identifiable, Selectable)]
#[diesel(table_name = threads)]
pub struct ThreadModel {
    pub id: String,
    pub agent_id: String,
    pub title: String,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
    pub message_count: i32,
    pub last_message: Option<String>,
    pub metadata: String,
    pub attributes: String,
    pub external_id: Option<String>,
    pub channel_id: Option<String>,
    pub user_id: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub total_tokens: i64,
    /// JSON-serialized `ContextBudget` from the most recent run. Updated by
    /// the orchestrator's usage hook; `None` until the first event lands.
    pub last_context_budget: Option<String>,
}

#[derive(Debug, Clone, Insertable)]
#[diesel(table_name = threads)]
pub struct NewThreadModel<'a> {
    pub id: &'a str,
    pub agent_id: &'a str,
    pub title: &'a str,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
    pub message_count: i32,
    pub last_message: Option<&'a str>,
    pub metadata: &'a str,
    pub attributes: &'a str,
    pub external_id: Option<&'a str>,
    pub channel_id: Option<&'a str>,
    pub user_id: &'a str,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub total_tokens: i64,
}

#[derive(Debug, Clone, AsChangeset)]
#[diesel(table_name = threads)]
pub struct ThreadChangeset<'a> {
    pub title: Option<&'a str>,
    pub updated_at: NaiveDateTime,
    pub message_count: Option<i32>,
    pub last_message: Option<Option<&'a str>>,
    pub metadata: Option<&'a str>,
    pub attributes: Option<&'a str>,
    pub external_id: Option<Option<&'a str>>,
    pub channel_id: Option<Option<&'a str>>,
    pub last_context_budget: Option<Option<&'a str>>,
}

#[derive(Debug, Clone, Queryable, Identifiable, Selectable, Associations)]
#[diesel(table_name = tasks)]
#[diesel(belongs_to(ThreadModel, foreign_key = thread_id))]
pub struct TaskModel {
    pub id: String,
    pub thread_id: String,
    pub parent_task_id: Option<String>,
    pub status: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub remote: bool,
    pub inner_task_id: Option<String>,
    pub ended_at: Option<i64>,
    pub invocation: String,
    pub title: Option<String>,
    pub kind: Option<String>,
    pub agent_id: Option<String>,
    /// JSON array of strings.
    pub tags: String,
    pub started_by: Option<String>,
    pub via: Option<String>,
    pub n: Option<i64>,
    /// JSON array of `TaskOutput`.
    pub outputs: String,
}

#[derive(Debug, Clone, Insertable)]
#[diesel(table_name = tasks)]
pub struct NewTaskModel<'a> {
    pub id: &'a str,
    pub thread_id: &'a str,
    pub parent_task_id: Option<&'a str>,
    pub status: &'a str,
    pub created_at: i64,
    pub updated_at: i64,
    pub remote: bool,
    pub inner_task_id: Option<&'a str>,
    pub invocation: &'a str,
    pub title: Option<&'a str>,
    pub kind: Option<&'a str>,
    pub agent_id: Option<&'a str>,
    pub tags: &'a str,
    pub started_by: Option<&'a str>,
    pub via: Option<&'a str>,
    pub n: Option<i64>,
    pub outputs: &'a str,
}

#[derive(Debug, Clone, AsChangeset)]
#[diesel(table_name = tasks)]
pub struct TaskStatusChangeset<'a> {
    pub status: &'a str,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Queryable, Identifiable, Associations, Selectable)]
#[diesel(table_name = task_messages)]
#[diesel(belongs_to(TaskModel, foreign_key = task_id))]
pub struct TaskMessageModel {
    pub id: i32,
    pub task_id: String,
    pub kind: String,
    pub payload: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, Insertable)]
#[diesel(table_name = task_messages)]
pub struct NewTaskMessageModel<'a> {
    pub task_id: &'a str,
    pub kind: &'a str,
    pub payload: &'a str,
    pub created_at: i64,
}

#[derive(Debug, Clone, Queryable, Identifiable, Selectable, AsChangeset)]
#[diesel(table_name = session_entries)]
#[diesel(primary_key(thread_id, key))]
pub struct SessionEntryModel {
    pub thread_id: String,
    pub key: String,
    pub value: String,
    pub expiry: Option<NaiveDateTime>,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
}

#[derive(Debug, Clone, Insertable)]
#[diesel(table_name = session_entries)]
pub struct NewSessionEntryModel<'a> {
    pub thread_id: &'a str,
    pub key: &'a str,
    pub value: &'a str,
    pub expiry: Option<NaiveDateTime>,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
}

#[derive(Debug, Clone, AsChangeset)]
#[diesel(table_name = session_entries)]
pub struct SessionEntryChangeset<'a> {
    pub value: &'a str,
    pub expiry: Option<NaiveDateTime>,
    pub updated_at: NaiveDateTime,
}

#[derive(Debug, Clone, Queryable, Identifiable, Selectable)]
#[diesel(table_name = memory_entries)]
pub struct MemoryEntryModel {
    pub id: i32,
    pub user_id: String,
    pub content: String,
    pub created_at: NaiveDateTime,
}

#[derive(Debug, Clone, Insertable)]
#[diesel(table_name = memory_entries)]
pub struct NewMemoryEntryModel<'a> {
    pub user_id: &'a str,
    pub content: &'a str,
    pub created_at: NaiveDateTime,
}

#[derive(Debug, Clone, Queryable, Identifiable, Selectable)]
#[diesel(table_name = scratchpad_entries)]
pub struct ScratchpadEntryModel {
    pub id: i32,
    pub thread_id: String,
    pub task_id: String,
    pub parent_task_id: Option<String>,
    pub entry: String,
    pub entry_type: Option<String>,
    pub timestamp: i64,
    pub created_at: NaiveDateTime,
}

#[derive(Debug, Clone, Insertable)]
#[diesel(table_name = scratchpad_entries)]
pub struct NewScratchpadEntryModel<'a> {
    pub thread_id: &'a str,
    pub task_id: &'a str,
    pub parent_task_id: Option<&'a str>,
    pub entry: &'a str,
    pub entry_type: Option<&'a str>,
    pub timestamp: i64,
    pub created_at: NaiveDateTime,
}

#[derive(Debug, Clone, Queryable, Identifiable)]
#[diesel(table_name = browser_sessions, primary_key(user_id))]
pub struct BrowserSessionModel {
    pub user_id: String,
    pub state: String,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
}

#[derive(Debug, Clone, Insertable)]
#[diesel(table_name = browser_sessions)]
pub struct NewBrowserSessionModel<'a> {
    pub user_id: &'a str,
    pub state: &'a str,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
}

#[derive(Debug, Clone, AsChangeset)]
#[diesel(table_name = browser_sessions)]
pub struct BrowserSessionChangeset<'a> {
    pub state: &'a str,
    pub updated_at: NaiveDateTime,
}

#[derive(Debug, Clone, Queryable, Identifiable, Selectable)]
#[diesel(table_name = integrations)]
pub struct IntegrationModel {
    pub id: String,
    pub user_id: String,
    pub provider: String,
    pub session_data: Option<String>,
    pub secrets_data: Option<String>,
    pub oauth_state: Option<String>,
    pub oauth_state_data: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Insertable)]
#[diesel(table_name = integrations)]
pub struct NewIntegrationModel<'a> {
    pub id: &'a str,
    pub user_id: &'a str,
    pub provider: &'a str,
    pub session_data: Option<&'a str>,
    pub secrets_data: Option<&'a str>,
    pub oauth_state: Option<&'a str>,
    pub oauth_state_data: Option<&'a str>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, AsChangeset)]
#[diesel(table_name = integrations)]
pub struct IntegrationChangeset<'a> {
    pub session_data: Option<&'a str>,
    pub secrets_data: Option<&'a str>,
    pub oauth_state: Option<&'a str>,
    pub oauth_state_data: Option<&'a str>,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Queryable, Identifiable, Selectable)]
#[diesel(table_name = external_tool_calls)]
pub struct ExternalToolCallModel {
    pub id: String,
    pub status: String,
    pub request: Option<String>,
    pub response: Option<String>,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
    pub locked_at: Option<NaiveDateTime>,
}

#[derive(Debug, Clone, Insertable)]
#[diesel(table_name = external_tool_calls)]
pub struct NewExternalToolCallModel<'a> {
    pub id: &'a str,
    pub status: &'a str,
    pub request: Option<&'a str>,
    pub response: Option<&'a str>,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
    pub locked_at: Option<NaiveDateTime>,
}

#[derive(Debug, Clone, AsChangeset)]
#[diesel(table_name = external_tool_calls)]
pub struct ExternalToolCallChangeset<'a> {
    pub status: Option<&'a str>,
    pub request: Option<Option<&'a str>>,
    pub response: Option<Option<&'a str>>,
    pub updated_at: NaiveDateTime,
    pub locked_at: Option<Option<NaiveDateTime>>,
}

#[derive(Debug, Clone, Queryable, Identifiable, Associations, Selectable)]
#[diesel(table_name = external_tool_call_events)]
#[diesel(belongs_to(ExternalToolCallModel, foreign_key = tool_call_id))]
pub struct ExternalToolCallEventModel {
    pub id: i32,
    pub tool_call_id: String,
    pub payload: String,
    pub created_at: NaiveDateTime,
}

#[derive(Debug, Clone, Insertable)]
#[diesel(table_name = external_tool_call_events)]
pub struct NewExternalToolCallEventModel<'a> {
    pub tool_call_id: &'a str,
    pub payload: &'a str,
    pub created_at: NaiveDateTime,
}

// ========== Prompt Templates ==========

#[derive(Debug, Clone, Queryable, Identifiable, Selectable)]
#[diesel(table_name = prompt_templates)]
pub struct PromptTemplateModel {
    pub id: String,
    pub name: String,
    pub template: String,
    pub description: Option<String>,
    pub version: Option<String>,
    pub is_system: i32,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
}

#[derive(Debug, Clone, Insertable)]
#[diesel(table_name = prompt_templates)]
pub struct NewPromptTemplateModel<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub template: &'a str,
    pub description: Option<&'a str>,
    pub version: Option<&'a str>,
    pub is_system: i32,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
}

#[derive(Debug, Clone, AsChangeset)]
#[diesel(table_name = prompt_templates)]
pub struct PromptTemplateChangeset<'a> {
    pub name: &'a str,
    pub template: &'a str,
    pub description: Option<&'a str>,
    pub version: Option<&'a str>,
    pub updated_at: NaiveDateTime,
}

// ========== Server Settings ==========

#[derive(Debug, Clone, Queryable, Identifiable, Selectable)]
#[diesel(table_name = server_settings)]
pub struct ServerSettingsModel {
    pub id: String,
    pub config_json: String,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
}

#[derive(Debug, Clone, Insertable)]
#[diesel(table_name = server_settings)]
pub struct NewServerSettingsModel<'a> {
    pub id: &'a str,
    pub config_json: &'a str,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
}

#[derive(Debug, Clone, AsChangeset)]
#[diesel(table_name = server_settings)]
pub struct ServerSettingsChangeset<'a> {
    pub config_json: &'a str,
    pub updated_at: NaiveDateTime,
}

// ========== Secrets ==========

#[derive(Debug, Clone, Queryable, Identifiable, Selectable)]
#[diesel(table_name = secrets)]
pub struct SecretModel {
    pub id: String,
    pub key: String,
    pub value: String,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
}

#[derive(Debug, Clone, Insertable)]
#[diesel(table_name = secrets)]
pub struct NewSecretModel<'a> {
    pub id: &'a str,
    pub key: &'a str,
    pub value: &'a str,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
}

#[derive(Debug, Clone, AsChangeset)]
#[diesel(table_name = secrets)]
pub struct SecretChangeset<'a> {
    pub value: &'a str,
    pub updated_at: NaiveDateTime,
}

// ========== Skills ==========

#[derive(Debug, Clone, Queryable, Identifiable, Selectable)]
#[diesel(table_name = skills)]
pub struct SkillModel {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub content: String,
    pub tags: String,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
    pub model: Option<String>,
    pub context: String,
}

#[derive(Debug, Clone, Insertable)]
#[diesel(table_name = skills)]
pub struct NewSkillModel<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub description: Option<&'a str>,
    pub content: &'a str,
    pub tags: &'a str,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
    pub model: Option<&'a str>,
    pub context: &'a str,
}

// ========== Message Reads ==========

#[derive(Debug, Clone, Queryable, Identifiable, Selectable)]
#[diesel(table_name = message_reads)]
pub struct MessageReadModel {
    pub id: String,
    pub thread_id: String,
    pub message_id: String,
    pub user_id: String,
    pub read_at: NaiveDateTime,
    pub created_at: NaiveDateTime,
}

#[derive(Debug, Clone, Insertable)]
#[diesel(table_name = message_reads)]
pub struct NewMessageReadModel<'a> {
    pub id: &'a str,
    pub thread_id: &'a str,
    pub message_id: &'a str,
    pub user_id: &'a str,
    pub read_at: NaiveDateTime,
    pub created_at: NaiveDateTime,
}

// ========== Message Votes ==========

#[derive(Debug, Clone, Queryable, Identifiable, Selectable)]
#[diesel(table_name = message_votes)]
pub struct MessageVoteModel {
    pub id: String,
    pub thread_id: String,
    pub message_id: String,
    pub user_id: String,
    pub vote_type: String,
    pub comment: Option<String>,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
}

#[derive(Debug, Clone, Insertable)]
#[diesel(table_name = message_votes)]
pub struct NewMessageVoteModel<'a> {
    pub id: &'a str,
    pub thread_id: &'a str,
    pub message_id: &'a str,
    pub user_id: &'a str,
    pub vote_type: &'a str,
    pub comment: Option<&'a str>,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
}

#[derive(Debug, Clone, AsChangeset)]
#[diesel(table_name = message_votes)]
pub struct MessageVoteChangeset<'a> {
    pub vote_type: &'a str,
    pub comment: Option<Option<&'a str>>,
    pub updated_at: NaiveDateTime,
}

// ── Connection models ──────────────────────────────────────────────────────

#[derive(Debug, Clone, Queryable, Identifiable, Selectable)]
#[diesel(table_name = connections)]
pub struct ConnectionModel {
    pub id: String,
    pub workspace_id: String,
    pub skill_id: String,
    pub name: String,
    pub status: String,
    pub config: String,
    pub connected_by: Option<String>,
    pub auth_scope: String,
    pub auth_type: String,
    pub is_system: i32,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
}

#[derive(Debug, Clone, Insertable)]
#[diesel(table_name = connections)]
pub struct NewConnectionModel<'a> {
    pub id: &'a str,
    pub workspace_id: &'a str,
    pub skill_id: &'a str,
    pub name: &'a str,
    pub status: &'a str,
    pub config: &'a str,
    pub connected_by: Option<&'a str>,
    pub auth_scope: &'a str,
    pub auth_type: &'a str,
    pub is_system: i32,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
}

#[derive(Debug, Clone, AsChangeset)]
#[diesel(table_name = connections)]
pub struct ConnectionChangeset<'a> {
    pub name: Option<&'a str>,
    pub status: Option<&'a str>,
    pub auth_type: Option<&'a str>,
    pub skill_id: Option<&'a str>,
    pub updated_at: NaiveDateTime,
}

// ── ConnectionToken models ─────────────────────────────────────────────────

#[derive(Debug, Clone, Queryable, Identifiable, Selectable)]
#[diesel(table_name = connection_tokens, primary_key(connection_id))]
pub struct ConnectionTokenModel {
    pub connection_id: String,
    pub token_json: String,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
}

#[derive(Debug, Clone, Insertable, AsChangeset)]
#[diesel(table_name = connection_tokens)]
pub struct NewConnectionTokenModel<'a> {
    pub connection_id: &'a str,
    pub token_json: &'a str,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
}

// ── ConnectionOAuthState models ────────────────────────────────────────────

#[derive(Debug, Clone, Queryable, Identifiable, Selectable)]
#[diesel(table_name = connection_oauth_states, primary_key(state_key))]
pub struct ConnectionOAuthStateModel {
    pub state_key: String,
    pub state_json: String,
    pub created_at: NaiveDateTime,
}

#[derive(Debug, Clone, Insertable)]
#[diesel(table_name = connection_oauth_states)]
pub struct NewConnectionOAuthStateModel<'a> {
    pub state_key: &'a str,
    pub state_json: &'a str,
    pub created_at: NaiveDateTime,
}

// ── Note models ────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Queryable, Identifiable, Selectable)]
#[diesel(table_name = crate::schema::notes)]
pub struct NoteModel {
    pub id: String,
    pub workspace_id: String,
    pub title: String,
    pub content: String,
    pub tags: String, // JSON array
    pub created_by: Option<String>,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
}

#[derive(Debug, Clone, Insertable)]
#[diesel(table_name = crate::schema::notes)]
pub struct NewNoteModel<'a> {
    pub id: &'a str,
    pub workspace_id: &'a str,
    pub title: &'a str,
    pub content: &'a str,
    pub tags: &'a str,
    pub created_by: Option<&'a str>,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
}

#[derive(Debug, Clone, AsChangeset)]
#[diesel(table_name = crate::schema::notes)]
pub struct NoteChangeset<'a> {
    pub title: Option<&'a str>,
    pub content: Option<&'a str>,
    pub tags: Option<&'a str>,
    pub updated_at: NaiveDateTime,
}
