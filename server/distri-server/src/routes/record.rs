//! The record API: an external runtime (canopy's hub recording Claude Code
//! sessions, for one) writes threads, tasks and messages into distri-server
//! without running an agent, and follows a whole thread live.
//!
//! Every write goes through the store traits an agent run uses
//! (`ThreadStore`, `TaskStore`), so what it records reads back through the
//! existing thread and task routes, and each message or status change is
//! published on the task's `AgentEventBroadcaster` like a run's own events.
//! The thread-wide live feed (`GET /v1/threads/{thread_id}/events`) comes from
//! [`ThreadEventHub`], a per-thread channel this module keeps in the process:
//! the broadcaster is keyed by task, and a follower of a thread must also see
//! the tasks created after it subscribed.
//!
//! Task status on this API's wire uses the A2A names (`submitted`, `working`,
//! `input-required`, `completed`, `failed`, `canceled`); the schema names the
//! other task routes serialize (`running`, `input_required`, …) are accepted
//! on input too.

use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use actix_web::{web, Either, HttpMessage, HttpRequest, HttpResponse};
use actix_web_lab::sse::{self, Sse};
use dashmap::DashMap;
use distri_core::agent::AgentOrchestrator;
use distri_types::events::ChildRun;
use distri_types::invocation::{Invocation, Target, RECORD_METADATA_KEY};
use distri_types::stores::{CreateTaskInput, ThreadListFilter};
use distri_types::{
    AgentEvent, AgentEventType, CreateThreadRequest, Message, Part, Task, TaskMessage, TaskStatus,
    UpdateThreadRequest,
};
use futures_util::Stream;
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::broadcast;
use utoipa::ToSchema;

use crate::context::UserContext;

/// How often the thread event stream sends a comment line when nothing
/// happened, so proxies and clients know the connection is alive.
pub const THREAD_EVENTS_KEEP_ALIVE: Duration = Duration::from_secs(10);

// ── Status names ─────────────────────────────────────────────────────────

/// The A2A name of a task status, this API's wire form.
pub fn status_name(status: &TaskStatus) -> &'static str {
    match status {
        TaskStatus::Pending => "submitted",
        TaskStatus::Running => "working",
        TaskStatus::InputRequired => "input-required",
        TaskStatus::Completed => "completed",
        TaskStatus::Failed => "failed",
        TaskStatus::Canceled => "canceled",
    }
}

/// A status from its A2A name or its schema name; `None` for anything else.
pub fn parse_status(name: &str) -> Option<TaskStatus> {
    Some(match name {
        "submitted" | "pending" => TaskStatus::Pending,
        "working" | "running" => TaskStatus::Running,
        "input-required" | "input_required" => TaskStatus::InputRequired,
        "completed" => TaskStatus::Completed,
        "failed" => TaskStatus::Failed,
        "canceled" | "cancelled" => TaskStatus::Canceled,
        _ => return None,
    })
}

// ── Wire types ───────────────────────────────────────────────────────────

/// `POST /v1/threads`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateRecordThread {
    /// The caller's own id for the thread (a session id). A second create
    /// with the same `external_id` returns the thread it made the first time.
    pub external_id: Option<String>,
    pub title: Option<String>,
    /// The agent the thread is shown under; need not be a registered agent.
    pub agent_id: String,
    #[serde(default)]
    #[schema(value_type = Object)]
    pub metadata: HashMap<String, Value>,
}

/// `POST /v1/threads/{thread_id}/tasks`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateRecordTask {
    /// The caller's id for the task. A second create with the same `id`
    /// returns the task it made the first time.
    pub id: Option<String>,
    /// Defaults to the thread's agent.
    pub agent_id: Option<String>,
    /// What the task is for; shown as the task's title.
    pub name: Option<String>,
    /// Caller-defined, kept as given. `metadata.to` is what
    /// `GET /v1/tasks?to=` matches.
    #[serde(default)]
    #[schema(value_type = Object)]
    pub metadata: Value,
}

/// `POST /v1/tasks/{task_id}/messages`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct AppendRecordMessage {
    /// A distri `Message`: `{id?, role, parts, created_at?, name?, agent_id?}`
    /// with parts in the wire form `{"part_type": "text", "data": "…"}`.
    /// A part may also be given in the short form `{"Text": "…"}`,
    /// `{"ToolCall": {tool_call_id, tool_name, input}}`,
    /// `{"ToolResult": {tool_call_id, tool_name?, result}}`, `{"Data": …}` or
    /// `{"Artifact": …}` (see [`message_from_value`]); it is stored and
    /// returned in the wire form.
    #[schema(value_type = Object)]
    pub message: Value,
}

/// A [`Message`] from the request's JSON, with short-form parts rewritten
/// to the wire form first. `Err` is what was wrong, for a 400.
pub fn message_from_value(mut value: Value) -> Result<Message, String> {
    if let Some(parts) = value.get_mut("parts").and_then(Value::as_array_mut) {
        for part in parts.iter_mut() {
            if let Some(wire) = short_part_to_wire(part) {
                *part = wire;
            }
        }
    }
    serde_json::from_value(value).map_err(|e| format!("invalid message: {e}"))
}

/// `{"Text": "…"}` and friends as `{"part_type": …, "data": …}`; `None`
/// when `part` is not a one-key short form (already the wire form, or
/// something else serde will report).
fn short_part_to_wire(part: &Value) -> Option<Value> {
    let obj = part.as_object()?;
    if obj.len() != 1 || obj.contains_key("part_type") {
        return None;
    }
    let (kind, inner) = obj.iter().next()?;
    let (part_type, data) = match kind.as_str() {
        "Text" => ("text", inner.clone()),
        "ToolCall" => ("tool_call", inner.clone()),
        "ToolResult" => {
            // `{tool_call_id, tool_name?, result}` → a `ToolResponse` whose one
            // part carries the result; a full `ToolResponse` passes as is.
            let mut response = inner.as_object()?.clone();
            if let Some(result) = response.remove("result") {
                response
                    .entry("tool_name")
                    .or_insert_with(|| Value::String(String::new()));
                response.insert(
                    "parts".to_string(),
                    json!([{ "part_type": "data", "data": result }]),
                );
            }
            ("tool_result", Value::Object(response))
        }
        "Data" => ("data", inner.clone()),
        "Artifact" => ("artifact", inner.clone()),
        "Image" => ("image", inner.clone()),
        "File" => ("file", inner.clone()),
        _ => return None,
    };
    Some(json!({ "part_type": part_type, "data": data }))
}

/// `PATCH /v1/tasks/{task_id}`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct SetRecordTaskStatus {
    /// `submitted`, `working`, `input-required`, `completed`, `failed` or
    /// `canceled`.
    pub status: String,
    pub reason: Option<String>,
}

/// A task as the record API returns it: the task row with what was requested
/// of it (`agent_id`, `name`, `metadata`) and its status under the A2A name.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct RecordedTask {
    pub id: String,
    pub thread_id: String,
    pub parent_task_id: Option<String>,
    pub agent_id: Option<String>,
    pub name: Option<String>,
    #[schema(value_type = Object)]
    pub metadata: Value,
    pub status: String,
    pub created_at: i64,
    pub updated_at: i64,
}

impl RecordedTask {
    /// Reads `agent_id` and `name` from the task's stored invocation and
    /// `metadata` from beside it ([`RECORD_METADATA_KEY`]).
    pub fn from_task(task: &Task, invocation: &Value) -> Self {
        let parsed = Invocation::deserialize(invocation).ok();
        Self {
            id: task.id.clone(),
            thread_id: task.thread_id.clone(),
            parent_task_id: task.parent_task_id.clone(),
            agent_id: parsed
                .as_ref()
                .and_then(|i| i.primary_agent_id().map(str::to_string)),
            name: parsed.and_then(|i| i.origin.title),
            metadata: invocation
                .get(RECORD_METADATA_KEY)
                .cloned()
                .unwrap_or_else(|| json!({})),
            status: status_name(&task.status).to_string(),
            created_at: task.created_at,
            updated_at: task.updated_at,
        }
    }
}

/// What `GET /v1/tasks?to=` matches: `metadata.to` of a recorded task.
pub fn invocation_metadata_to(invocation: &Value) -> Option<&str> {
    invocation
        .get(RECORD_METADATA_KEY)
        .and_then(|m| m.get("to"))
        .and_then(Value::as_str)
}

/// What `GET /v1/tasks?from=` matches: the agent of the task's stored
/// invocation (a recorded task's `agent_id`).
pub fn invocation_agent_id(invocation: &Value) -> Option<String> {
    Invocation::deserialize(invocation)
        .ok()
        .and_then(|i| i.primary_agent_id().map(str::to_string))
}

/// Key, beside the invocation, marking the task that carries a thread's
/// messages written with no task (`POST /v1/threads/{thread_id}/messages`).
const THREAD_MESSAGES_KEY: &str = "thread_messages";

/// Id of the task that carries a thread's messages with no task: one per
/// thread, made on first use. Messages are stored per task, so a thread's
/// own messages need a row to hang on; it is terminal from the start so the
/// thread never looks live because of it, and the task lists leave it out.
pub fn thread_messages_task_id(thread_id: &str) -> String {
    format!("{thread_id}:thread")
}

/// Whether a stored invocation blob is the carrier of a thread's own
/// messages (see [`thread_messages_task_id`]).
pub fn is_thread_messages_task(invocation: &Value) -> bool {
    invocation
        .get(THREAD_MESSAGES_KEY)
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// The thread's carrier task, created when the thread has none yet.
async fn ensure_thread_messages_task(
    executor: &AgentOrchestrator,
    thread_id: &str,
) -> anyhow::Result<Task> {
    let tasks = &executor.stores.task_store;
    let id = thread_messages_task_id(thread_id);
    if let Some(task) = tasks.get_task(&id).await? {
        return Ok(task);
    }
    tasks
        .create_task(
            CreateTaskInput::local(thread_id)
                .with_id(id)
                .with_status(TaskStatus::Completed)
                .with_invocation(json!({ THREAD_MESSAGES_KEY: true })),
        )
        .await
}

// ── The thread event hub ─────────────────────────────────────────────────

/// One event on a thread's live feed (`GET /v1/threads/{thread_id}/events`).
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum ThreadEvent {
    /// A message appended to one of the thread's tasks, or to the thread
    /// itself (`task_id` null). The SSE `id` is the message's id.
    Message {
        thread_id: String,
        task_id: Option<String>,
        message: Message,
    },
    /// A task's status set through the record API, including the `working`
    /// a task is created in. The SSE `id` is the change's own id.
    Status {
        id: String,
        thread_id: String,
        task_id: String,
        /// The A2A name.
        status: String,
        reason: Option<String>,
        /// Epoch milliseconds.
        at: i64,
    },
}

impl ThreadEvent {
    /// The SSE `id:` of the event: what `?after=` resumes from.
    pub fn id(&self) -> &str {
        match self {
            ThreadEvent::Message { message, .. } => &message.id,
            ThreadEvent::Status { id, .. } => id,
        }
    }

    /// The SSE `event:` name.
    pub fn kind(&self) -> &'static str {
        match self {
            ThreadEvent::Message { .. } => "message",
            ThreadEvent::Status { .. } => "status",
        }
    }

    /// Epoch milliseconds, for ordering a replay.
    fn at(&self) -> i64 {
        match self {
            ThreadEvent::Message { message, .. } => message.created_at,
            ThreadEvent::Status { at, .. } => *at,
        }
    }

    /// The SSE `data:` line: the event without its `event` tag, which the
    /// SSE frame carries.
    pub fn data(&self) -> Value {
        let mut value = serde_json::to_value(self).unwrap_or_else(|_| json!({}));
        if let Some(obj) = value.as_object_mut() {
            obj.remove("event");
        }
        value
    }

    fn into_sse(self) -> sse::Event {
        sse::Event::Data(
            sse::Data::new(self.data().to_string())
                .event(self.kind())
                .id(self.id().to_string()),
        )
    }
}

const THREAD_CHANNEL_CAPACITY: usize = 256;

/// Per-thread live channels of [`ThreadEvent`]s, kept in the process. The
/// record handlers publish here after persisting; the thread event stream
/// subscribes before it reads history, so nothing falls between replay and
/// live.
#[derive(Default)]
pub struct ThreadEventHub {
    channels: DashMap<String, broadcast::Sender<ThreadEvent>>,
}

impl ThreadEventHub {
    fn sender(&self, thread_id: &str) -> broadcast::Sender<ThreadEvent> {
        self.channels
            .entry(thread_id.to_string())
            .or_insert_with(|| broadcast::channel(THREAD_CHANNEL_CAPACITY).0)
            .clone()
    }

    pub fn publish(&self, event: ThreadEvent) {
        let thread_id = match &event {
            ThreadEvent::Message { thread_id, .. } | ThreadEvent::Status { thread_id, .. } => {
                thread_id.clone()
            }
        };
        // No subscriber is not an error: the record is in the store.
        let _ = self.sender(&thread_id).send(event);
    }

    pub fn subscribe(&self, thread_id: &str) -> broadcast::Receiver<ThreadEvent> {
        self.sender(thread_id).subscribe()
    }
}

/// The process's hub. A static, not app data, so every embedder of
/// `routes::distri` (the CLI server, distri-cloud, a test `App`) has it
/// without registering anything.
pub static THREAD_EVENTS: Lazy<ThreadEventHub> = Lazy::new(ThreadEventHub::default);

// ── Helpers ──────────────────────────────────────────────────────────────

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn error(status: actix_web::http::StatusCode, message: impl std::fmt::Display) -> HttpResponse {
    HttpResponse::build(status).json(json!({ "error": message.to_string() }))
}

fn not_found(what: &str, id: &str) -> HttpResponse {
    error(
        actix_web::http::StatusCode::NOT_FOUND,
        format!("{what} '{id}' not found"),
    )
}

fn internal(context: &str, err: impl std::fmt::Display) -> HttpResponse {
    error(
        actix_web::http::StatusCode::INTERNAL_SERVER_ERROR,
        format!("{context}: {err}"),
    )
}

/// An event on the task's broadcaster, stamped like a run's own events.
fn agent_event(task: &Task, agent_id: &str, event: AgentEventType) -> AgentEvent {
    let mut ev = AgentEvent::new(event);
    ev.thread_id = task.thread_id.clone();
    ev.task_id = task.id.clone();
    ev.run_id = task.id.clone();
    ev.parent_task_id = task.parent_task_id.clone();
    ev.agent_id = agent_id.to_string();
    ev
}

/// The agent a task was recorded for, or the thread's.
async fn task_agent_id(executor: &AgentOrchestrator, task: &Task) -> String {
    let from_task = executor
        .stores
        .task_store
        .task_invocation(&task.id)
        .await
        .ok()
        .flatten()
        .and_then(|inv| {
            Invocation::deserialize(&inv)
                .ok()
                .and_then(|i| i.primary_agent_id().map(str::to_string))
        });
    if let Some(agent_id) = from_task {
        return agent_id;
    }
    executor
        .stores
        .thread_store
        .get_thread(&task.thread_id)
        .await
        .ok()
        .flatten()
        .map(|t| t.agent_id)
        .unwrap_or_default()
}

/// Records a status change: persists it on the task (so a replay of the
/// thread's events has it), publishes it on the task's broadcaster and on
/// the thread's live feed. A terminal status also ends the task's own event
/// stream the way a run's end does, so a follower of
/// `GET /v1/tasks/{task_id}/events` sees it close.
async fn record_status(
    executor: &AgentOrchestrator,
    task: &Task,
    status: TaskStatus,
    reason: Option<String>,
) -> anyhow::Result<ThreadEvent> {
    let agent_id = task_agent_id(executor, task).await;
    let id = uuid::Uuid::new_v4().to_string();
    let change = AgentEventType::TaskStatusChanged {
        id: id.clone(),
        status: status.clone(),
        reason: reason.clone(),
    };
    executor
        .stores
        .task_store
        .add_event_to_task(&task.id, agent_event(task, &agent_id, change.clone()))
        .await?;
    let broadcaster = executor.broadcaster();
    broadcaster
        .publish(&task.id, agent_event(task, &agent_id, change))
        .await?;
    let terminal = match &status {
        TaskStatus::Completed => Some(AgentEventType::RunFinished {
            success: true,
            total_steps: 0,
            failed_steps: 0,
            usage: None,
            context_budget: None,
        }),
        TaskStatus::Failed => Some(AgentEventType::RunError {
            message: reason.clone().unwrap_or_else(|| "failed".to_string()),
            code: None,
            usage: None,
        }),
        TaskStatus::Canceled => Some(AgentEventType::TurnAborted {
            turn_id: task.id.clone(),
            thread_id: task.thread_id.clone(),
            reason: reason.clone().unwrap_or_else(|| "canceled".to_string()),
            stop_reason: distri_types::TurnStopReason::Cancelled,
            usage: None,
        }),
        _ => None,
    };
    if let Some(end) = terminal {
        broadcaster
            .publish(&task.id, agent_event(task, &agent_id, end))
            .await?;
    }
    let event = ThreadEvent::Status {
        id,
        thread_id: task.thread_id.clone(),
        task_id: task.id.clone(),
        status: status_name(&status).to_string(),
        reason,
        at: now_ms(),
    };
    THREAD_EVENTS.publish(event.clone());
    Ok(event)
}

// ── Handlers ─────────────────────────────────────────────────────────────

/// `POST /v1/threads`: a thread for an external runtime to record into.
#[utoipa::path(
    post,
    path = "/v1/threads",
    tag = "Threads",
    request_body = CreateRecordThread,
    responses(
        (status = 201, description = "The thread, created"),
        (status = 200, description = "The thread an earlier create with this external_id made")
    )
)]
pub async fn create_thread_handler(
    body: web::Json<CreateRecordThread>,
    executor: web::Data<Arc<AgentOrchestrator>>,
    http_request: HttpRequest,
) -> HttpResponse {
    let body = body.into_inner();
    let threads = &executor.stores.thread_store;

    if let Some(external_id) = body.external_id.as_deref() {
        let filter = ThreadListFilter {
            external_id: Some(external_id.to_string()),
            ..Default::default()
        };
        let existing = match threads.list_threads(&filter, Some(1), None).await {
            Ok(page) => page.threads.into_iter().next(),
            Err(e) => return internal("Failed to look the thread up", e),
        };
        if let Some(summary) = existing {
            return match executor.get_thread(&summary.id).await {
                Ok(Some(thread)) => HttpResponse::Ok().json(thread),
                Ok(None) => not_found("thread", &summary.id),
                Err(e) => internal("Failed to read the thread", e),
            };
        }
    }

    let user_id = http_request
        .extensions()
        .get::<UserContext>()
        .map(|ctx| ctx.user_id())
        .unwrap_or_else(|| "local_dev_user".to_string());
    let created = threads
        .create_thread(CreateThreadRequest {
            agent_id: body.agent_id,
            title: body.title,
            thread_id: None,
            attributes: None,
            user_id: Some(user_id),
            external_id: body.external_id,
            channel_id: None,
        })
        .await;
    let thread = match created {
        Ok(thread) => thread,
        Err(e) => return internal("Failed to create the thread", e),
    };
    if body.metadata.is_empty() {
        return HttpResponse::Created().json(thread);
    }
    let update = UpdateThreadRequest {
        title: None,
        metadata: Some(body.metadata),
        attributes: None,
        user_id: None,
    };
    match threads.update_thread(&thread.id, update).await {
        Ok(thread) => HttpResponse::Created().json(thread),
        Err(e) => internal("Failed to set the thread's metadata", e),
    }
}

/// `POST /v1/threads/{thread_id}/tasks`: a task to record messages into,
/// created `working`.
#[utoipa::path(
    post,
    path = "/v1/threads/{thread_id}/tasks",
    tag = "Threads",
    params(("thread_id" = String, Path, description = "Thread ID")),
    request_body = CreateRecordTask,
    responses(
        (status = 201, description = "The task, created working", body = RecordedTask),
        (status = 200, description = "The task an earlier create with this id made", body = RecordedTask),
        (status = 404, description = "Unknown thread"),
        (status = 409, description = "The id names a task of another thread")
    )
)]
pub async fn create_task_handler(
    path: web::Path<String>,
    body: web::Json<CreateRecordTask>,
    executor: web::Data<Arc<AgentOrchestrator>>,
) -> HttpResponse {
    let thread_id = path.into_inner();
    let body = body.into_inner();
    let tasks = &executor.stores.task_store;

    let thread = match executor.stores.thread_store.get_thread(&thread_id).await {
        Ok(Some(thread)) => thread,
        Ok(None) => return not_found("thread", &thread_id),
        Err(e) => return internal("Failed to read the thread", e),
    };

    if let Some(id) = body.id.as_deref() {
        match tasks.get_task(id).await {
            Ok(Some(task)) if task.thread_id != thread_id => {
                return error(
                    actix_web::http::StatusCode::CONFLICT,
                    format!("task '{id}' belongs to thread '{}'", task.thread_id),
                );
            }
            Ok(Some(task)) => {
                let invocation = tasks
                    .task_invocation(id)
                    .await
                    .ok()
                    .flatten()
                    .unwrap_or_else(|| json!({}));
                return HttpResponse::Ok().json(RecordedTask::from_task(&task, &invocation));
            }
            Ok(None) => {}
            Err(e) => return internal("Failed to read the task", e),
        }
    }

    let metadata = match body.metadata {
        Value::Null => json!({}),
        Value::Object(_) => body.metadata,
        _ => {
            return error(
                actix_web::http::StatusCode::BAD_REQUEST,
                "metadata must be an object",
            )
        }
    };
    let agent_id = body.agent_id.unwrap_or(thread.agent_id);
    let mut invocation = Invocation::single(Target::named(
        agent_id.clone(),
        Message::user(body.name.clone().unwrap_or_default(), None),
    ));
    invocation.origin = ChildRun {
        parent_tool_call_id: None,
        title: body.name,
        agent_type: Some(agent_id),
    };
    let mut blob = match serde_json::to_value(&invocation) {
        Ok(value) => value,
        Err(e) => return internal("Failed to encode the task", e),
    };
    if let Some(obj) = blob.as_object_mut() {
        obj.insert(RECORD_METADATA_KEY.to_string(), metadata);
    }

    let mut input = CreateTaskInput::local(&thread_id)
        .with_status(TaskStatus::Running)
        .with_invocation(blob.clone());
    if let Some(id) = body.id {
        input = input.with_id(id);
    }
    let task = match tasks.create_task(input).await {
        Ok(task) => task,
        Err(e) => return internal("Failed to create the task", e),
    };
    if let Err(e) = record_status(&executor, &task, TaskStatus::Running, None).await {
        return internal("Failed to publish the task", e);
    }
    HttpResponse::Created().json(RecordedTask::from_task(&task, &blob))
}

/// `POST /v1/tasks/{task_id}/messages`: appends a message to the task.
#[utoipa::path(
    post,
    path = "/v1/tasks/{task_id}/messages",
    tag = "Agents",
    params(("task_id" = String, Path, description = "Task ID")),
    request_body = AppendRecordMessage,
    responses(
        (status = 201, description = "The stored message, with its id and created_at"),
        (status = 400, description = "A message with no parts"),
        (status = 404, description = "Unknown task")
    )
)]
pub async fn append_message_handler(
    path: web::Path<String>,
    body: web::Json<AppendRecordMessage>,
    executor: web::Data<Arc<AgentOrchestrator>>,
) -> HttpResponse {
    let task_id = path.into_inner();
    let message = match message_from_value(body.into_inner().message) {
        Ok(message) => message,
        Err(e) => return error(actix_web::http::StatusCode::BAD_REQUEST, e),
    };
    let tasks = &executor.stores.task_store;

    let task = match tasks.get_task(&task_id).await {
        Ok(Some(task)) => task,
        Ok(None) => return not_found("task", &task_id),
        Err(e) => return internal("Failed to read the task", e),
    };
    if message.parts.is_empty() {
        return error(
            actix_web::http::StatusCode::BAD_REQUEST,
            "message has no parts",
        );
    }

    if let Err(e) = tasks.add_message_to_task(&task.id, &message).await {
        return internal("Failed to store the message", e);
    }
    if let Some(text) = message.parts.iter().find_map(|p| match p {
        Part::Text(text) => Some(text.as_str()),
        _ => None,
    }) {
        if let Err(e) = executor
            .stores
            .thread_store
            .update_thread_with_message(&task.thread_id, text)
            .await
        {
            tracing::warn!(error = %e, thread_id = %task.thread_id, "thread preview not updated");
        }
    }

    let agent_id = match message.agent_id.clone() {
        Some(agent_id) => agent_id,
        None => task_agent_id(&executor, &task).await,
    };
    let recorded = AgentEventType::MessageRecorded {
        message: message.clone(),
    };
    if let Err(e) = executor
        .broadcaster()
        .publish(&task.id, agent_event(&task, &agent_id, recorded))
        .await
    {
        return internal("Failed to publish the message", e);
    }
    THREAD_EVENTS.publish(ThreadEvent::Message {
        thread_id: task.thread_id.clone(),
        task_id: Some(task.id.clone()),
        message: message.clone(),
    });
    HttpResponse::Created().json(message)
}

/// `POST /v1/threads/{thread_id}/messages`: a message on the thread with no
/// task (a note). Shown in the thread's messages and events like any other,
/// with no task id.
#[utoipa::path(
    post,
    path = "/v1/threads/{thread_id}/messages",
    tag = "Threads",
    params(("thread_id" = String, Path, description = "Thread ID")),
    request_body = AppendRecordMessage,
    responses(
        (status = 201, description = "The stored message, with its id and created_at"),
        (status = 400, description = "A message with no parts, or not a message"),
        (status = 404, description = "Unknown thread")
    )
)]
pub async fn append_thread_message_handler(
    path: web::Path<String>,
    body: web::Json<AppendRecordMessage>,
    executor: web::Data<Arc<AgentOrchestrator>>,
) -> HttpResponse {
    let thread_id = path.into_inner();
    let message = match message_from_value(body.into_inner().message) {
        Ok(message) => message,
        Err(e) => return error(actix_web::http::StatusCode::BAD_REQUEST, e),
    };
    let thread = match executor.stores.thread_store.get_thread(&thread_id).await {
        Ok(Some(thread)) => thread,
        Ok(None) => return not_found("thread", &thread_id),
        Err(e) => return internal("Failed to read the thread", e),
    };
    if message.parts.is_empty() {
        return error(
            actix_web::http::StatusCode::BAD_REQUEST,
            "message has no parts",
        );
    }
    let carrier = match ensure_thread_messages_task(&executor, &thread_id).await {
        Ok(task) => task,
        Err(e) => return internal("Failed to open the thread's messages", e),
    };
    if let Err(e) = executor
        .stores
        .task_store
        .add_message_to_task(&carrier.id, &message)
        .await
    {
        return internal("Failed to store the message", e);
    }
    if let Some(text) = message.parts.iter().find_map(|p| match p {
        Part::Text(text) => Some(text.as_str()),
        _ => None,
    }) {
        if let Err(e) = executor
            .stores
            .thread_store
            .update_thread_with_message(&thread_id, text)
            .await
        {
            tracing::warn!(error = %e, thread_id = %thread_id, "thread preview not updated");
        }
    }
    let agent_id = message.agent_id.clone().unwrap_or(thread.agent_id);
    let recorded = AgentEventType::MessageRecorded {
        message: message.clone(),
    };
    if let Err(e) = executor
        .broadcaster()
        .publish(&carrier.id, agent_event(&carrier, &agent_id, recorded))
        .await
    {
        return internal("Failed to publish the message", e);
    }
    THREAD_EVENTS.publish(ThreadEvent::Message {
        thread_id,
        task_id: None,
        message: message.clone(),
    });
    HttpResponse::Created().json(message)
}

/// `PATCH /v1/tasks/{task_id}`: sets the task's status.
#[utoipa::path(
    patch,
    path = "/v1/tasks/{task_id}",
    tag = "Agents",
    params(("task_id" = String, Path, description = "Task ID")),
    request_body = SetRecordTaskStatus,
    responses(
        (status = 200, description = "The task with its new status", body = RecordedTask),
        (status = 400, description = "Unknown status name"),
        (status = 404, description = "Unknown task")
    )
)]
pub async fn set_task_status_handler(
    path: web::Path<String>,
    body: web::Json<SetRecordTaskStatus>,
    executor: web::Data<Arc<AgentOrchestrator>>,
) -> HttpResponse {
    let task_id = path.into_inner();
    let body = body.into_inner();
    let tasks = &executor.stores.task_store;

    let Some(status) = parse_status(&body.status) else {
        return error(
            actix_web::http::StatusCode::BAD_REQUEST,
            format!(
                "unknown status '{}': one of submitted, working, input-required, completed, failed, canceled",
                body.status
            ),
        );
    };
    let task = match tasks.get_task(&task_id).await {
        Ok(Some(task)) => task,
        Ok(None) => return not_found("task", &task_id),
        Err(e) => return internal("Failed to read the task", e),
    };
    if let Err(e) = tasks.update_task_status(&task.id, status.clone()).await {
        return internal("Failed to update the task", e);
    }
    if let Err(e) = record_status(&executor, &task, status, body.reason).await {
        return internal("Failed to publish the status", e);
    }
    let updated = match tasks.get_task(&task.id).await {
        Ok(Some(task)) => task,
        Ok(None) => return not_found("task", &task_id),
        Err(e) => return internal("Failed to read the task", e),
    };
    let invocation = tasks
        .task_invocation(&task.id)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| json!({}));
    HttpResponse::Ok().json(RecordedTask::from_task(&updated, &invocation))
}

/// `GET /v1/threads/{thread_id}/events?after=`.
#[derive(Debug, Deserialize)]
pub struct ThreadEventsQuery {
    /// The SSE id (a message id, or a status change's id) to resume after.
    /// Unknown or absent: the whole history is replayed first.
    pub after: Option<String>,
}

/// The thread's recorded history as thread events, oldest first: every
/// message, and every status change the record API made.
fn history_events(thread_id: &str, history: Vec<(Task, Vec<TaskMessage>)>) -> Vec<ThreadEvent> {
    let mut events: Vec<ThreadEvent> = history
        .into_iter()
        .flat_map(|(task, messages)| {
            let carrier = task.id == thread_messages_task_id(thread_id);
            let task_id = task.id;
            messages
                .into_iter()
                .filter_map(move |entry| match entry {
                    TaskMessage::Message(message) => Some(ThreadEvent::Message {
                        thread_id: thread_id.to_string(),
                        task_id: (!carrier).then(|| task_id.clone()),
                        message,
                    }),
                    TaskMessage::Event(event) => match event.event {
                        AgentEventType::TaskStatusChanged { id, status, reason } => {
                            Some(ThreadEvent::Status {
                                id,
                                thread_id: thread_id.to_string(),
                                task_id: task_id.clone(),
                                status: status_name(&status).to_string(),
                                reason,
                                at: event.created_at,
                            })
                        }
                        _ => None,
                    },
                })
                .collect::<Vec<_>>()
        })
        .collect();
    // Stable: a task's own entries keep their stored order on equal stamps.
    events.sort_by_key(ThreadEvent::at);
    events
}

/// The SSE body of a thread's events: `replay` first, then what arrives on
/// `live` that the replay did not already carry, with a comment line every
/// `keep_alive` of silence. Never ends on its own: a thread outlives its
/// tasks, so the client closes.
pub fn thread_events_sse(
    replay: Vec<ThreadEvent>,
    mut live: broadcast::Receiver<ThreadEvent>,
    keep_alive: Duration,
) -> Sse<impl Stream<Item = Result<sse::Event, Infallible>>> {
    let replayed: HashSet<String> = replay.iter().map(|e| e.id().to_string()).collect();
    let stream = async_stream::stream! {
        for event in replay {
            yield Ok(event.into_sse());
        }
        loop {
            match live.recv().await {
                Ok(event) => {
                    if !replayed.contains(event.id()) {
                        yield Ok(event.into_sse());
                    }
                }
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    tracing::warn!(lagged = n, "thread events subscriber lagged");
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    };
    Sse::from_stream(stream).with_keep_alive(keep_alive)
}

/// `GET /v1/threads/{thread_id}/events`: every message and status change on
/// any task of the thread, as SSE. `id:` is the message id (or the status
/// change's id); `?after=<id>` replays what came after it, then follows live.
/// A comment line every 10 seconds keeps the connection alive.
#[utoipa::path(
    get,
    path = "/v1/threads/{thread_id}/events",
    tag = "Threads",
    params(
        ("thread_id" = String, Path, description = "Thread ID"),
        ("after" = Option<String>, Query, description = "SSE id to resume after")
    ),
    responses(
        (status = 200, description = "SSE stream: `message` and `status` events, replayed from `after` then live"),
        (status = 404, description = "Unknown thread")
    )
)]
pub async fn thread_events_handler(
    path: web::Path<String>,
    query: web::Query<ThreadEventsQuery>,
    executor: web::Data<Arc<AgentOrchestrator>>,
) -> Either<Sse<impl Stream<Item = Result<sse::Event, Infallible>>>, HttpResponse> {
    let thread_id = path.into_inner();
    match executor.stores.thread_store.get_thread(&thread_id).await {
        Ok(Some(_)) => {}
        Ok(None) => return Either::Right(not_found("thread", &thread_id)),
        Err(e) => return Either::Right(internal("Failed to read the thread", e)),
    }
    // Subscribe first: an event published while history loads is then on
    // the live side, and the replayed-id set keeps it from showing twice.
    let live = THREAD_EVENTS.subscribe(&thread_id);
    let history = match executor
        .stores
        .task_store
        .get_history(&thread_id, None)
        .await
    {
        Ok(history) => history,
        Err(e) => return Either::Right(internal("Failed to read the thread's history", e)),
    };
    let mut replay = history_events(&thread_id, history);
    if let Some(after) = query.after.as_deref() {
        if let Some(pos) = replay.iter().position(|e| e.id() == after) {
            replay.drain(..=pos);
        }
    }
    Either::Left(thread_events_sse(replay, live, THREAD_EVENTS_KEEP_ALIVE))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_names_round_trip_and_accept_schema_names() {
        for status in [
            TaskStatus::Pending,
            TaskStatus::Running,
            TaskStatus::InputRequired,
            TaskStatus::Completed,
            TaskStatus::Failed,
            TaskStatus::Canceled,
        ] {
            assert_eq!(parse_status(status_name(&status)), Some(status));
        }
        assert_eq!(parse_status("running"), Some(TaskStatus::Running));
        assert_eq!(
            parse_status("input_required"),
            Some(TaskStatus::InputRequired)
        );
        assert_eq!(parse_status("pending"), Some(TaskStatus::Pending));
        assert_eq!(parse_status("done"), None);
    }

    #[test]
    fn recorded_task_reads_the_invocation_and_its_metadata() {
        let task = Task {
            id: "t1".into(),
            thread_id: "th".into(),
            status: TaskStatus::Running,
            ..Default::default()
        };
        let mut blob = serde_json::to_value(Invocation::single(Target::named(
            "claude-code",
            Message::user("Fix the build".into(), None),
        )))
        .unwrap();
        blob["origin"] = json!({ "title": "Fix the build", "agent_type": "claude-code" });
        blob[RECORD_METADATA_KEY] = json!({ "to": "hub", "session": "abc" });

        let recorded = RecordedTask::from_task(&task, &blob);
        assert_eq!(recorded.agent_id.as_deref(), Some("claude-code"));
        assert_eq!(recorded.name.as_deref(), Some("Fix the build"));
        assert_eq!(recorded.metadata["session"], "abc");
        assert_eq!(recorded.status, "working");
        assert_eq!(invocation_metadata_to(&blob), Some("hub"));

        // An agent run's task: nothing recorded beside the row.
        let plain = RecordedTask::from_task(&task, &json!({}));
        assert_eq!(plain.agent_id, None);
        assert_eq!(plain.metadata, json!({}));
        assert_eq!(invocation_metadata_to(&json!({})), None);
    }

    #[test]
    fn short_form_parts_become_the_wire_form() {
        let message = message_from_value(json!({
            "role": "assistant",
            "parts": [
                {"Text": "hi"},
                {"ToolCall": {"tool_call_id": "c1", "tool_name": "Bash", "input": {"command": "ls"}}},
                {"ToolResult": {"tool_call_id": "c1", "result": {"out": "a b"}}},
                {"ToolResult": {"tool_call_id": "c2", "tool_name": "Read", "parts": [{"part_type": "text", "data": "x"}]}},
                {"Data": {"k": 1}},
                {"part_type": "text", "data": "already wire"}
            ]
        }))
        .unwrap();
        assert_eq!(message.role, distri_types::MessageRole::Assistant);
        assert!(!message.id.is_empty());
        assert_eq!(message.parts.len(), 6);
        assert!(matches!(&message.parts[0], Part::Text(t) if t == "hi"));
        assert!(matches!(&message.parts[1], Part::ToolCall(c) if c.tool_name == "Bash"));
        match &message.parts[2] {
            Part::ToolResult(r) => {
                assert_eq!(r.tool_call_id, "c1");
                assert_eq!(r.tool_name, "");
                assert!(matches!(&r.parts[0], Part::Data(v) if v["out"] == "a b"));
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(&message.parts[3], Part::ToolResult(r) if r.tool_name == "Read"));
        assert!(matches!(&message.parts[4], Part::Data(v) if v["k"] == 1));
        assert!(matches!(&message.parts[5], Part::Text(t) if t == "already wire"));

        let err = message_from_value(json!({"role": "user", "parts": [{"Bogus": 1}]})).unwrap_err();
        assert!(err.starts_with("invalid message"), "{err}");
    }

    #[test]
    fn thread_event_data_drops_the_tag_and_keeps_the_id() {
        let message = Message::user("hi".into(), None);
        let event = ThreadEvent::Message {
            thread_id: "th".into(),
            task_id: Some("t".into()),
            message: message.clone(),
        };
        assert_eq!(event.kind(), "message");
        assert_eq!(event.id(), message.id);
        let data = event.data();
        assert!(data.get("event").is_none(), "{data}");
        assert_eq!(data["task_id"], "t");
        assert_eq!(data["message"]["id"], message.id);

        let status = ThreadEvent::Status {
            id: "s1".into(),
            thread_id: "th".into(),
            task_id: "t".into(),
            status: "completed".into(),
            reason: None,
            at: 5,
        };
        assert_eq!(status.kind(), "status");
        assert_eq!(status.id(), "s1");
        assert_eq!(status.data()["status"], "completed");
    }

    #[test]
    fn history_events_are_ordered_by_time_across_tasks() {
        let task = |id: &str| Task {
            id: id.into(),
            thread_id: "th".into(),
            ..Default::default()
        };
        let msg = |id: &str, at: i64| {
            TaskMessage::Message(Message {
                id: id.into(),
                created_at: at,
                ..Message::user("x".into(), None)
            })
        };
        let status = |id: &str, at: i64| {
            TaskMessage::Event(distri_types::TaskEvent {
                event: AgentEventType::TaskStatusChanged {
                    id: id.into(),
                    status: TaskStatus::Completed,
                    reason: None,
                },
                created_at: at,
                is_final: false,
            })
        };
        let other = TaskMessage::Event(distri_types::TaskEvent {
            event: AgentEventType::RunStarted {},
            created_at: 1,
            is_final: false,
        });
        let history = vec![
            (task("a"), vec![other, msg("m1", 10), status("s1", 30)]),
            (task("b"), vec![msg("m2", 20)]),
            (task(&thread_messages_task_id("th")), vec![msg("note", 25)]),
        ];
        let events = history_events("th", history);
        let ids: Vec<String> = events.iter().map(|e| e.id().to_string()).collect();
        assert_eq!(ids, vec!["m1", "m2", "note", "s1"]);
        // The thread's own message carries no task id.
        assert!(matches!(
            &events[2],
            ThreadEvent::Message { task_id: None, .. }
        ));
        assert!(matches!(&events[1], ThreadEvent::Message { task_id: Some(t), .. } if t == "b"));
    }
}
