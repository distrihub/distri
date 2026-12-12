//! Orchestrator entry points for durable runs: completing a pending call,
//! listing and claiming pending calls, cancel, starting the worker.

use std::sync::Arc;
use std::time::Duration;

use distri_types::durable::{CallResult, ClientClaimOutcome, CompleteOutcome, PendingCall};
use distri_types::ToolResponse;

use super::RunWorker;
use crate::AgentOrchestrator;

/// The "no pending call" text old clients and the CLI match on (S3).
pub fn not_found_message(tool_call_id: &str) -> String {
    format!("No pending external tool execution found for session: {tool_call_id}")
}

/// A completion that was accepted.
#[derive(Debug, Clone, PartialEq)]
pub enum CompleteToolOutcome {
    Completed,
    /// Already completed with the same answer (200 `{status:"duplicate"}`).
    Duplicate,
}

/// A completion that was refused.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum CompleteToolError {
    /// 409: already completed with a different answer.
    #[error("pending call {0} was already completed with a different result")]
    Conflict(String),
    /// 409: its deadline passed first.
    #[error("pending call {0} expired before the result arrived")]
    Expired(String),
    /// 409: canceled or interrupted.
    #[error("pending call {0} is closed")]
    Closed(String),
    /// 400 with the legacy "No pending external tool execution found" text.
    #[error("{}", not_found_message(.0))]
    NotFound(String),
    #[error("{0}")]
    Other(String),
}

impl CompleteToolError {
    /// Wire status word (`conflict`, `expired`, `closed`, `not_found`, `error`).
    pub fn status(&self) -> &'static str {
        match self {
            CompleteToolError::Conflict(_) => "conflict",
            CompleteToolError::Expired(_) => "expired",
            CompleteToolError::Closed(_) => "closed",
            CompleteToolError::NotFound(_) => "not_found",
            CompleteToolError::Other(_) => "error",
        }
    }
    /// HTTP status the routes map it to.
    pub fn http_status(&self) -> u16 {
        match self {
            CompleteToolError::Conflict(_)
            | CompleteToolError::Expired(_)
            | CompleteToolError::Closed(_) => 409,
            _ => 400,
        }
    }
}

/// A person's answer to a question the server asked (`ask_user`) or an
/// approval it asked for: `POST /pending-calls/{id}/answer`.
#[derive(Debug, Clone, Default, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct PendingAnswer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choice: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved: Option<bool>,
}

/// An answer that was refused.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum AnswerError {
    /// 404: no such call, or the caller cannot read its task.
    #[error("pending call '{0}' not found")]
    NotFound(String),
    /// 400: the call is not a question or an approval (answer it with complete-tool).
    #[error("pending call '{0}' is a {1} call, not a question or an approval")]
    NotAQuestion(String, &'static str),
    /// 400: the answer does not fit the question.
    #[error("{0}")]
    Invalid(String),
    /// The completion was refused (409 conflict / expired / closed).
    #[error(transparent)]
    Complete(#[from] CompleteToolError),
}

impl AnswerError {
    pub fn http_status(&self) -> u16 {
        match self {
            AnswerError::NotFound(_) => 404,
            AnswerError::NotAQuestion(..) | AnswerError::Invalid(_) => 400,
            AnswerError::Complete(CompleteToolError::NotFound(_)) => 404,
            AnswerError::Complete(e) => e.http_status(),
        }
    }
    pub fn status(&self) -> &'static str {
        match self {
            AnswerError::NotFound(_) => "not_found",
            AnswerError::NotAQuestion(..) => "not_a_question",
            AnswerError::Invalid(_) => "invalid",
            AnswerError::Complete(e) => e.status(),
        }
    }
}

/// The tool result an answer gives `call`, or why it does not fit.
pub fn answer_result(
    call: &PendingCall,
    answer: &PendingAnswer,
) -> Result<serde_json::Value, AnswerError> {
    use distri_types::PendingCallKind;
    use serde_json::{json, Value};
    let input = call.request.get("input").cloned().unwrap_or(Value::Null);
    let text = answer
        .text
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty());
    match call.kind {
        PendingCallKind::Question => {
            if answer.approved.is_some() {
                return Err(AnswerError::Invalid(
                    "a question is answered with `text` or `choice`, not `approved`".into(),
                ));
            }
            match (&answer.choice, text) {
                (Some(_), Some(_)) => Err(AnswerError::Invalid(
                    "give either `text` or `choice`, not both".into(),
                )),
                (Some(choice), None) => {
                    let choices: Vec<&str> = input
                        .get("choices")
                        .and_then(Value::as_array)
                        .map(|a| a.iter().filter_map(Value::as_str).collect())
                        .unwrap_or_default();
                    if !choices.contains(&choice.as_str()) {
                        return Err(AnswerError::Invalid(format!(
                            "`{choice}` is not one of the choices"
                        )));
                    }
                    Ok(json!({ "choice": choice }))
                }
                (None, Some(text)) => {
                    let allow_text = input
                        .get("allow_text")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    if !allow_text {
                        return Err(AnswerError::Invalid(
                            "this question takes one of its choices, not text".into(),
                        ));
                    }
                    Ok(json!({ "text": text }))
                }
                (None, None) => Err(AnswerError::Invalid(
                    "an answer needs `text` or `choice`".into(),
                )),
            }
        }
        PendingCallKind::Approval => {
            if answer.choice.is_some() {
                return Err(AnswerError::Invalid(
                    "an approval is answered with `approved`, not `choice`".into(),
                ));
            }
            let Some(approved) = answer.approved else {
                return Err(AnswerError::Invalid(
                    "an approval needs `approved: true|false`".into(),
                ));
            };
            let mut v = json!({ "approved": approved });
            if let Some(text) = text {
                v["text"] = json!(text);
            }
            Ok(v)
        }
        other => Err(AnswerError::NotAQuestion(call.id.clone(), other.as_str())),
    }
}

impl AgentOrchestrator {
    /// Start the durable worker loops (wake listener, queue poll every second,
    /// deadline/lease tick every 15 s). `None` when durable mode is off.
    /// A host whose scheduler drives the tick passes `tick: false` and calls
    /// [`RunWorker::tick`] itself.
    pub fn start_durable_worker(self: &Arc<Self>, tick: bool) -> Option<Arc<RunWorker>> {
        let worker = RunWorker::new(self)?;
        worker.spawn_loops(
            Duration::from_secs(1),
            tick.then_some(Duration::from_secs(15)),
        );
        Some(worker)
    }

    pub fn durable_runs_enabled(&self) -> bool {
        self.durable.is_some()
    }

    /// Whether runs of the current caller's workspace are durable: the
    /// orchestrator has a durable runtime and the host's
    /// [`ResumeHook::durable_enabled`](super::ResumeHook::durable_enabled)
    /// allows the workspace in the task-local context.
    pub async fn durable_runs_for_caller(&self) -> bool {
        match &self.durable {
            Some(d) => {
                let ws = distri_auth::context::current_workspace_id().map(|w| w.to_string());
                d.resume_hook.durable_enabled(ws.as_deref()).await
            }
            None => false,
        }
    }

    /// Complete a client tool call (N3: pending calls first, then a workflow
    /// wait, then the legacy in-memory receiver). First writer wins (S3).
    pub async fn complete_tool_call(
        self: Arc<Self>,
        tool_call_id: &str,
        tool_response: ToolResponse,
    ) -> Result<CompleteToolOutcome, CompleteToolError> {
        if let Some(durable) = self.durable.clone() {
            let call = durable
                .pending_calls
                .get(tool_call_id)
                .await
                .map_err(|e| CompleteToolError::Other(e.to_string()))?;
            if let Some(call) = call {
                if !self.caller_can_read_task(&call.task_id).await {
                    return Err(CompleteToolError::NotFound(tool_call_id.to_string()));
                }
                let by = distri_auth::context::current_user_id().unwrap_or_else(|| "client".into());
                let outcome = durable
                    .pending_calls
                    .complete(
                        tool_call_id,
                        CallResult::from_tool_response(&tool_response),
                        &by,
                    )
                    .await
                    .map_err(|e| CompleteToolError::Other(e.to_string()))?;
                tracing::info!(
                    target: "ext_tool.complete",
                    tool_call_id = %tool_call_id,
                    task_id = %call.task_id,
                    outcome = ?outcome,
                    "pending call completion"
                );
                return match outcome {
                    CompleteOutcome::Completed => {
                        let _ = durable.notifier.publish(&call.task_id).await;
                        Ok(CompleteToolOutcome::Completed)
                    }
                    CompleteOutcome::Duplicate(_) => Ok(CompleteToolOutcome::Duplicate),
                    CompleteOutcome::Conflict => {
                        Err(CompleteToolError::Conflict(tool_call_id.to_string()))
                    }
                    CompleteOutcome::Expired => {
                        Err(CompleteToolError::Expired(tool_call_id.to_string()))
                    }
                    CompleteOutcome::Closed => {
                        Err(CompleteToolError::Closed(tool_call_id.to_string()))
                    }
                    CompleteOutcome::NotFound => {
                        Err(CompleteToolError::NotFound(tool_call_id.to_string()))
                    }
                };
            }
        }
        match self.complete_tool_legacy(tool_call_id, tool_response).await {
            Ok(()) => Ok(CompleteToolOutcome::Completed),
            Err(e) if e.starts_with("No pending external tool execution found") => {
                Err(CompleteToolError::NotFound(tool_call_id.to_string()))
            }
            Err(e) => Err(CompleteToolError::Other(e)),
        }
    }

    /// Answer a question (`ask_user`) or an approval: the answer is checked
    /// against the question, then completed through [`Self::complete_tool_call`]
    /// (which checks the caller may read the task, and wakes the run).
    pub async fn answer_pending_call(
        self: Arc<Self>,
        id: &str,
        answer: &PendingAnswer,
    ) -> Result<CompleteToolOutcome, AnswerError> {
        let Some(durable) = self.durable.clone() else {
            return Err(AnswerError::NotFound(id.to_string()));
        };
        let call = durable
            .pending_calls
            .get(id)
            .await
            .map_err(|e| AnswerError::Complete(CompleteToolError::Other(e.to_string())))?
            .ok_or_else(|| AnswerError::NotFound(id.to_string()))?;
        if !self.caller_can_read_task(&call.task_id).await {
            return Err(AnswerError::NotFound(id.to_string()));
        }
        let result = answer_result(&call, answer)?;
        let tool_name = call.tool_name.clone().unwrap_or_default();
        let response = ToolResponse::from_parts(
            id.to_string(),
            tool_name,
            vec![distri_types::Part::Data(result)],
        );
        Ok(self.complete_tool_call(id, response).await?)
    }

    /// Pending calls of a thread the caller can read (`None`: no such thread
    /// for this caller).
    pub async fn list_thread_pending_calls(
        &self,
        thread_id: &str,
    ) -> anyhow::Result<Option<Vec<PendingCall>>> {
        let Some(durable) = &self.durable else {
            return Ok(Some(Vec::new()));
        };
        if self
            .stores
            .thread_store
            .get_thread(thread_id)
            .await?
            .is_none()
        {
            return Ok(None);
        }
        let mut calls = durable
            .pending_calls
            .list_pending_for_thread(thread_id)
            .await?;
        let mut readable = Vec::with_capacity(calls.len());
        for c in calls.drain(..) {
            if self.caller_can_read_task(&c.task_id).await {
                readable.push(c);
            }
        }
        Ok(Some(readable))
    }

    /// Pending calls of a task the caller can read.
    pub async fn list_task_pending_calls(
        &self,
        task_id: &str,
    ) -> anyhow::Result<Option<Vec<PendingCall>>> {
        if !self.caller_can_read_task(task_id).await {
            return Ok(None);
        }
        let Some(durable) = &self.durable else {
            return Ok(Some(Vec::new()));
        };
        Ok(Some(durable.pending_calls.list_pending(task_id).await?))
    }

    /// A client claims a pending call before running it (S5): a second tab
    /// sees it held. `NotFound` also for a call the caller cannot read.
    pub async fn claim_pending_call(
        &self,
        id: &str,
        instance_id: &str,
        lease: Duration,
    ) -> anyhow::Result<ClientClaimOutcome> {
        let Some(durable) = &self.durable else {
            return Ok(ClientClaimOutcome::NotFound);
        };
        let Some(call) = durable.pending_calls.get(id).await? else {
            return Ok(ClientClaimOutcome::NotFound);
        };
        if !self.caller_can_read_task(&call.task_id).await {
            return Ok(ClientClaimOutcome::NotFound);
        }
        durable
            .pending_calls
            .claim_client(id, instance_id, lease)
            .await
    }

    /// Durable side of a cancel: the task's pending calls are canceled and it
    /// leaves the queue; a parked task (no live loop) gets its one terminal
    /// CANCELLED event so open streams end (S13).
    pub(crate) async fn cancel_durable(&self, task_ids: &[String]) {
        let Some(durable) = &self.durable else {
            return;
        };
        for task_id in task_ids {
            let parked = durable
                .run_queue
                .get_entry(task_id)
                .await
                .ok()
                .flatten()
                .is_some_and(|e| e.waiting_on.is_some() && e.lease_id.is_none());
            let _ = durable.pending_calls.cancel_for_task(task_id).await;
            let _ = durable.run_queue.cancel(task_id).await;
            if parked {
                super::worker::publish_terminal(
                    self,
                    task_id,
                    distri_types::AgentEventType::RunError {
                        message: "Task cancelled".to_string(),
                        code: Some("CANCELLED".to_string()),
                        usage: None,
                    },
                )
                .await;
            }
        }
    }
}

#[cfg(test)]
mod answer_tests {
    use super::*;
    use distri_types::{PendingCallKind, PendingStatus};
    use serde_json::json;

    fn call(kind: PendingCallKind, input: serde_json::Value) -> PendingCall {
        serde_json::from_value(json!({
            "id": "c1", "workspace_id": null, "task_id": "t1", "thread_id": "th1",
            "kind": kind, "tool_name": "ask_user",
            "request": { "input": input }, "status": PendingStatus::Pending,
            "result": null, "deadline": null, "claimed_by": null, "claimed_until": null,
            "completed_by": null, "created_at": chrono::Utc::now(), "completed_at": null
        }))
        .unwrap()
    }

    fn a(text: Option<&str>, choice: Option<&str>, approved: Option<bool>) -> PendingAnswer {
        PendingAnswer {
            text: text.map(String::from),
            choice: choice.map(String::from),
            approved,
        }
    }

    #[test]
    fn question_answers() {
        let q = call(
            PendingCallKind::Question,
            json!({"question": "q", "choices": ["x", "y"], "allow_text": true}),
        );
        assert_eq!(answer_result(&q, &a(Some("hi"), None, None)).unwrap(), json!({"text": "hi"}));
        assert_eq!(answer_result(&q, &a(None, Some("y"), None)).unwrap(), json!({"choice": "y"}));
        assert!(answer_result(&q, &a(None, Some("z"), None)).is_err());
        assert!(answer_result(&q, &a(Some("hi"), Some("x"), None)).is_err());
        assert!(answer_result(&q, &a(None, None, Some(true))).is_err());
        assert!(answer_result(&q, &a(Some("  "), None, None)).is_err());
        let closed = call(
            PendingCallKind::Question,
            json!({"question": "q", "choices": ["x"], "allow_text": false}),
        );
        assert!(answer_result(&closed, &a(Some("hi"), None, None)).is_err());
    }

    #[test]
    fn approval_answers() {
        let c = call(PendingCallKind::Approval, json!({"summary": "s"}));
        assert_eq!(
            answer_result(&c, &a(Some("ok"), None, Some(false))).unwrap(),
            json!({"approved": false, "text": "ok"})
        );
        assert!(answer_result(&c, &a(Some("ok"), None, None)).is_err());
        let tool = call(PendingCallKind::ClientTool, json!({}));
        assert!(matches!(
            answer_result(&tool, &a(Some("x"), None, None)),
            Err(AnswerError::NotAQuestion(..))
        ));
    }
}
