pub mod answer;
mod handler;
pub mod service;
pub mod stream;
use distri_a2a::{JsonRpcError, Message, Role, TaskStatus, TaskStatusUpdateEvent};
use distri_types::{a2a_converters::MessageMetadata, AgentError};
pub use handler::A2AHandler;
use serde::{Deserialize, Serialize};
pub use service::{
    A2AService, BoxedSseStream, ResubscribeSession, ServiceRequest, StreamingSession,
};
use thiserror::Error;
pub mod mapper;
pub mod messages;

/// How long an A2A event stream (`message/stream`, `tasks/resubscribe`, a
/// task's events) stays open with no data event (keep-alives do not count;
/// every data event resets it). Access is checked when a stream opens; a
/// stream whose run waits on nobody it serves ends cleanly after this much
/// silence, with a last `stream_closed` frame, and the client resumes through
/// the task's event stream (and is checked again). A run parked on this
/// stream's own client (an open client tool call, before its deadline) keeps
/// it open: the answer comes from that client and its events must reach it
/// ([`end_when_idle_unless_waiting`]). An idle limit, not a lifetime: an
/// active run is never cut, since distrijs resubscribes at most 3 times
/// (durable servers) or not at all (non-durable).
pub const A2A_STREAM_MAX_IDLE: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// `stream`, ended cleanly once `idle` passes with no item from it; every
/// item resets the timer. A2A streams use [`end_when_idle_unless_waiting`],
/// which keeps a stream whose run waits on its client.
pub fn end_when_idle<S>(
    stream: S,
    idle: std::time::Duration,
) -> impl futures_util::Stream<Item = S::Item>
where
    S: futures_util::Stream,
{
    async_stream::stream! {
        futures_util::pin_mut!(stream);
        while let Ok(Some(item)) =
            tokio::time::timeout(idle, futures_util::StreamExt::next(&mut stream)).await
        {
            yield item;
        }
    }
}

/// What an A2A stream that went idle does next (see [`end_when_idle_unless_waiting`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleCheck {
    /// The run waits on this stream's client (an open client tool call before
    /// its deadline): stay open, and check again after another idle period.
    Hold,
    /// End the stream, with a last `stream_closed` frame naming why; `parked`
    /// when the run waits on input (its state then reads `input-required`).
    Close { reason: IdleEnd, parked: bool },
}

/// Why an idle A2A stream ended; the `reason` of its `stream_closed` frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleEnd {
    /// Nothing for [`A2A_STREAM_MAX_IDLE`] and the run waits on no client call.
    Idle,
    /// The client tool calls the run waited on are past their deadline.
    Deadline,
}

impl IdleEnd {
    pub fn as_str(self) -> &'static str {
        match self {
            IdleEnd::Idle => "idle",
            IdleEnd::Deadline => "deadline",
        }
    }
}

/// Asked each time a stream reaches its idle limit.
pub type IdleProbe =
    std::sync::Arc<dyn Fn() -> futures_util::future::BoxFuture<'static, IdleCheck> + Send + Sync>;

/// [`end_when_idle`], except that a stream whose run is going or waits on its
/// own client stays open: at each idle limit `probe` is asked, and on [`IdleCheck::Hold`]
/// the stream waits another `idle`. A run parked on a client tool (a
/// `confirm_plan` on a phone) is answered on this stream's client, and its
/// events after the answer must reach it; closing it would leave the resumed
/// run with nobody listening. On [`IdleCheck::Close`] the stream ends with
/// `closing(reason, parked)`, if it gives a frame, so the client knows the end is
/// not the run's.
pub fn end_when_idle_unless_waiting<S, C>(
    stream: S,
    idle: std::time::Duration,
    probe: IdleProbe,
    closing: C,
) -> impl futures_util::Stream<Item = S::Item>
where
    S: futures_util::Stream,
    C: FnOnce(IdleEnd, bool) -> Option<S::Item>,
{
    async_stream::stream! {
        futures_util::pin_mut!(stream);
        let mut closing = Some(closing);
        loop {
            match tokio::time::timeout(idle, futures_util::StreamExt::next(&mut stream)).await {
                Ok(Some(item)) => yield item,
                Ok(None) => break,
                Err(_) => match probe().await {
                    IdleCheck::Hold => continue,
                    IdleCheck::Close { reason, parked } => {
                        if let Some(frame) = closing.take().and_then(|c| c(reason, parked)) {
                            yield frame;
                        }
                        break;
                    }
                },
            }
        }
    }
}

/// Validate that a `Message` is well-formed before dispatching to an agent.
///
/// Shared by `A2AService::send_message`, `A2AService::prepare_streaming_session`
/// (via `init_thread_get_message`), and the legacy `A2AHandler` adapter.
pub fn validate_message(message: &crate::types::Message) -> Result<(), AgentError> {
    if message.parts.is_empty() {
        return Err(AgentError::Validation(
            "Message must have at least one part".to_string(),
        ));
    }
    for part in message.parts.iter() {
        match &part {
            crate::types::Part::ToolResult(tool_result) => match &tool_result.result() {
                serde_json::Value::Null => {
                    return Err(AgentError::Validation(
                        "Tool result must have a result".to_string(),
                    ));
                }

                _ => {
                    continue;
                }
            },
            _ => {
                continue;
            }
        }
    }
    Ok(())
}

pub fn extract_text_from_message(message: &Message) -> Option<String> {
    message.text().filter(|t| !t.is_empty())
}

/// `RunError.code` for a failed run: `AUTH_REQUIRED` (A2A `auth-required`)
/// when the run stopped on missing authorization, else `EXECUTION_ERROR`.
pub fn run_error_code(error: &anyhow::Error) -> &'static str {
    match error.downcast_ref::<AgentError>() {
        Some(e) => agent_run_error_code(e),
        None => "EXECUTION_ERROR",
    }
}

/// [`run_error_code`] for an [`AgentError`].
pub fn agent_run_error_code(error: &AgentError) -> &'static str {
    match error {
        AgentError::AuthRequired(_) => distri_types::RUN_ERROR_AUTH_REQUIRED,
        _ => "EXECUTION_ERROR",
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SseMessage {
    pub event: Option<String>,
    pub data: String,
}

impl SseMessage {
    pub fn new(event: Option<String>, data: String) -> Self {
        Self { event, data }
    }

    pub fn data(&self) -> Self {
        Self {
            event: self.event.clone(),
            data: serde_json::to_string(&self).unwrap(),
        }
    }

    /// Serialize a JSON-RPC response as an SSE frame with no `event:` field.
    pub fn from_jsonrpc(resp: &distri_a2a::JsonRpcResponse) -> Self {
        Self {
            event: None,
            data: serde_json::to_string(resp).unwrap_or_default(),
        }
    }

    /// Build an SSE frame that wraps a JSON-RPC success response.
    pub fn success_frame(id: Option<serde_json::Value>, result: serde_json::Value) -> Self {
        Self::from_jsonrpc(&distri_a2a::JsonRpcResponse::success(id, result))
    }

    /// Build an SSE frame that wraps a JSON-RPC error response.
    pub fn error_frame(id: Option<serde_json::Value>, error: distri_a2a::JsonRpcError) -> Self {
        Self::from_jsonrpc(&distri_a2a::JsonRpcResponse::error(id, error))
    }
}

/// Produce a single-frame SSE stream carrying a JSON-RPC error. Useful as an
/// early-return shortcut from routes that must hand an SSE stream back to the
/// framework even when preparation failed.
pub fn single_error_frame_stream(
    id: Option<serde_json::Value>,
    error: distri_a2a::JsonRpcError,
) -> impl futures_util::stream::Stream<Item = Result<SseMessage, std::convert::Infallible>> + Send {
    futures_util::stream::once(async move { Ok(SseMessage::error_frame(id, error)) })
}

/// Map an [`AgentError`] onto the A2A JSON-RPC error codes. Validation
/// errors are `-32602 Invalid params`; `NotFound` is `-32001 TaskNotFound`
/// (the A2A methods look tasks up); everything else `-32603 Internal error`.
pub fn agent_error_to_jsonrpc(e: AgentError) -> distri_a2a::JsonRpcError {
    match e {
        AgentError::Validation(m) => distri_a2a::JsonRpcError::invalid_params(m),
        AgentError::NotFound(m) => distri_a2a::JsonRpcError::task_not_found(m),
        // `name@N` with no such version (spec agent-versions V1): -32001
        // with the agent and version the caller named.
        AgentError::AgentVersionNotFound { agent, version } => {
            let mut e = distri_a2a::JsonRpcError::task_not_found("agent version not found");
            e.data = Some(serde_json::json!({ "agent": agent, "version": version }));
            e
        }
        AgentError::NotImplemented(m) => distri_a2a::JsonRpcError::unsupported_operation(m),
        e @ AgentError::TaskTerminal { .. } => {
            let AgentError::TaskTerminal { task_id, state } = &e else {
                unreachable!()
            };
            distri_a2a::JsonRpcError::task_terminal(e.to_string(), task_id, state)
        }
        other => distri_a2a::JsonRpcError::internal(other.to_string()),
    }
}

/// Set `metadata["distri/created_at"]` on a message from a stored time
/// (ms since the epoch; G1).
pub fn stamp_message(message: &mut Message, created_at_ms: i64) {
    if let Some(at) = chrono::DateTime::from_timestamp_millis(created_at_ms) {
        distri_types::a2a_extensions::stamp_created_at(&mut message.metadata, at);
    }
}

pub fn to_a2a_message(message: &distri_types::Message, task: &distri_types::Task) -> Message {
    to_a2a_message_parts(
        message,
        &task.id,
        &task.thread_id,
        task.parent_task_id.as_deref(),
    )
}

/// Map a stored message onto the A2A wire. Shared by thread history
/// (`to_a2a_message`) and the live final-answer frame (`build_final_message`)
/// so both carry the same id and metadata.
pub fn to_a2a_message_parts(
    message: &distri_types::Message,
    task_id: &str,
    thread_id: &str,
    parent_task_id: Option<&str>,
) -> Message {
    let content = &message.parts.clone();

    // Build metadata with message type and optional agent info
    let mut metadata = distri_a2a::Metadata::new();
    metadata.insert(
        "message_type".into(),
        serde_json::to_value(MessageMetadata::from(message.clone())).unwrap_or_default(),
    );

    // Add agent metadata if agent_id is present (for Assistant messages)
    if let Some(agent_id) = &message.agent_id {
        metadata.insert(
            "agent".into(),
            serde_json::json!({
                "agent_id": agent_id,
            }),
        );
    }

    // Carry the task's parent task hint so the chat store can place sub-
    // agent messages under their parent in the rendered tree. Matches the
    // routing convention used by status-update envelopes.
    if let Some(parent_task_id) = parent_task_id {
        metadata.insert("parent_task_id".into(), serde_json::json!(parent_task_id));
    }

    // Same `metadata.parts` shape the client sends, so developer-only parts
    // stay hidden when history is replayed.
    if let Some(parts_metadata) = &message.parts_metadata {
        metadata.insert(
            "parts".into(),
            serde_json::to_value(parts_metadata).unwrap_or_default(),
        );
    }

    // The turn's final answer; earlier same-turn assistant text is a draft.
    if message.is_final {
        metadata.insert("is_final".into(), serde_json::json!(true));
    }

    Message {
        role: match &message.role {
            distri_types::MessageRole::User => Role::User,
            distri_types::MessageRole::Assistant => Role::Agent,
            // Should be filtered out
            _ => Role::Agent,
        },
        parts: content.iter().map(|c| c.clone().into()).collect(),
        context_id: Some(thread_id.to_string()),
        task_id: Some(task_id.to_string()),
        message_id: message.id.clone(),
        metadata: Some(metadata),
        ..Default::default()
    }
}

pub fn to_a2a_task_update(
    event: &distri_types::TaskEvent,
    task: &distri_types::Task,
) -> TaskStatusUpdateEvent {
    // Embed the typed AgentEventEnvelope (same shape as the live-wire path
    // in `map_agent_event`) so the frontend can route sub-agent events to
    // their parent via `metadata.parent_task_id`. Without this, history
    // replay strips the envelope down to the bare event variant and every
    // sub-agent task arrives at the browser as a root — breaking
    // SubTaskTree linkage on page reload.
    //
    // `agent_id` isn't denormalized onto persisted TaskEvent / Task rows
    // today; the live path takes it from the executor context. Use empty
    // string here — consumers that need the display name look up the
    // thread's agent separately. parent_task_id is what unblocks the
    // visible bug and that field IS on the Task row.
    let envelope = distri_types::AgentEventEnvelope {
        event: event.event.clone(),
        agent_id: String::new(),
        parent_task_id: task.parent_task_id.clone(),
        child: Default::default(),
        attempt: None,
        runtime: Default::default(),
    };

    let mut metadata = match serde_json::to_value(&envelope) {
        Ok(serde_json::Value::Object(m)) => m,
        _ => distri_a2a::Metadata::new(),
    };
    if event.is_final {
        metadata.insert("final".into(), serde_json::Value::Bool(true));
    }

    TaskStatusUpdateEvent {
        status: TaskStatus {
            state: task.status.clone().into(),
            message: None,
            timestamp: chrono::DateTime::from_timestamp_millis(event.created_at),
        },
        context_id: task.thread_id.clone(),
        task_id: task.id.clone(),
        metadata: Some(metadata),
    }
}

#[derive(Error, Debug)]
pub enum A2AError {
    #[error(transparent)]
    AgentError(#[from] AgentError),

    #[error("API error: {0}")]
    ApiError(String),

    #[error(transparent)]
    SerdeError(#[from] serde_json::Error),
}

impl From<A2AError> for JsonRpcError {
    fn from(error: A2AError) -> Self {
        JsonRpcError::internal(error.to_string())
    }
}
