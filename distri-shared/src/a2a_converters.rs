#[allow(unused_imports)]
pub use distri_types::a2a_converters::*;
use distri_a2a::{Message, Part, PartContent, Role, StreamResponse, Task, TaskState, TaskStatus};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::a2a_extensions::PART_TYPE_KEY;
use crate::{AgentError, core::FileType};

impl TryFrom<distri_a2a::TaskStatusUpdateEvent> for crate::TaskEvent {
    type Error = AgentError;

    fn try_from(event: distri_a2a::TaskStatusUpdateEvent) -> Result<Self, Self::Error> {
        let metadata = event
            .metadata
            .ok_or_else(|| AgentError::Validation("missing metadata on status update".into()))?;
        let is_final = metadata
            .get("final")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| event.status.state.is_terminal());
        let agent_event: crate::events::AgentEventType =
            serde_json::from_value(Value::Object(metadata))
                .map_err(|e| AgentError::Validation(format!("invalid event metadata: {}", e)))?;

        let created_at = event
            .status
            .timestamp
            .map(|t| t.timestamp_millis())
            .unwrap_or(0);

        Ok(crate::TaskEvent {
            event: agent_event,
            created_at,
            is_final,
        })
    }
}

impl TryFrom<StreamResponse> for crate::TaskMessage {
    type Error = AgentError;

    fn try_from(sr: StreamResponse) -> Result<Self, Self::Error> {
        match sr {
            StreamResponse::Message(msg) => {
                Ok(crate::TaskMessage::Message(crate::Message::try_from(msg)?))
            }
            StreamResponse::StatusUpdate(evt) => {
                Ok(crate::TaskMessage::Event(crate::TaskEvent::try_from(evt)?))
            }
            StreamResponse::ArtifactUpdate(_) | StreamResponse::Task(_) => Err(
                AgentError::Validation("only messages and status updates convert".into()),
            ),
        }
    }
}
