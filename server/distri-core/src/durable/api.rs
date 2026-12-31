//! Orchestrator entry points for durable runs: completing a pending call,
//! listing and claiming pending calls, cancel, starting the worker.

use std::sync::Arc;
use std::time::Duration;

use distri_types::durable::{CallResult, ClientClaimOutcome, CompleteOutcome, PendingCall};
use distri_types::{CallAction, ToolResponse};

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
    /// 403: a question or an approval answered by a credential with no person
    /// behind it ([`super::ResumeHook::caller_is_person`]).
    #[error("pending call {0} is answered by a person: this credential is not one")]
    NotAPerson(String),
    /// 400: the answer does not fit the question or approval it answers.
    #[error("{0}")]
    Invalid(String),
    /// 404 (with the legacy "No pending external tool execution found"
    /// text): no such call, or one the caller may not see; the two are not
    /// told apart.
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
            CompleteToolError::Invalid(_) => "invalid",
            CompleteToolError::NotAPerson(_) => "not_a_person",
            CompleteToolError::Other(_) => "error",
        }
    }
    /// HTTP status the routes map it to.
    pub fn http_status(&self) -> u16 {
        match self {
            CompleteToolError::Conflict(_)
            | CompleteToolError::Expired(_)
            | CompleteToolError::Closed(_) => 409,
            CompleteToolError::NotAPerson(_) => 403,
            CompleteToolError::NotFound(_) => 404,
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
            AnswerError::Complete(CompleteToolError::Invalid(_)) => 400,
            AnswerError::Complete(CompleteToolError::NotAPerson(_)) => 403,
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

/// A step op's `output` read as an answer: `{text?, choice?, approved?}`, a bare string (text)
/// or a bare boolean (approved).
pub fn answer_of_output(output: &serde_json::Value) -> PendingAnswer {
    match output {
        serde_json::Value::String(t) => PendingAnswer {
            text: Some(t.clone()),
            ..Default::default()
        },
        serde_json::Value::Bool(b) => PendingAnswer {
            approved: Some(*b),
            ..Default::default()
        },
        other => serde_json::from_value(other.clone()).unwrap_or_default(),
    }
}

/// A workflow client tool call that waits on a person, seen as the question or approval it
/// asks (so its answer is read and checked the same way). `None` for a look-up.
pub fn person_view(call: &PendingCall) -> Option<PendingCall> {
    use distri_types::{PendingCallKind, WaitsOnPerson};
    let kind = match call.waits_on_person()? {
        WaitsOnPerson::Approval => PendingCallKind::Approval,
        WaitsOnPerson::Question => PendingCallKind::Question,
    };
    let mut asked = call.clone();
    asked.kind = kind;
    Some(asked)
}

/// Read a tool response sent for a question or an approval (by
/// `complete-tool`, an A2A DataPart or an A2A text answer) as an answer:
/// `{text?, choice?, approved?}` data, or plain text. A text that is one of
/// the question's choices is that choice; a yes/no text answers an approval.
pub fn pending_answer_of(call: &PendingCall, response: &ToolResponse) -> PendingAnswer {
    use distri_types::{Part, PendingCallKind};
    use serde_json::Value;
    let mut answer = PendingAnswer::default();
    for part in &response.parts {
        match part {
            Part::Data(Value::String(t)) | Part::Text(t) if answer.text.is_none() => {
                answer.text = Some(t.clone());
            }
            Part::Data(v @ Value::Object(_)) => {
                if let Ok(a) = serde_json::from_value::<PendingAnswer>(v.clone()) {
                    answer.text = answer.text.or(a.text);
                    answer.choice = answer.choice.or(a.choice);
                    answer.approved = answer.approved.or(a.approved);
                }
            }
            _ => {}
        }
    }
    resolve_answer(call, answer)
}

/// The same reading on every path (`/answer`, complete-tool, A2A): a text
/// that is one of the question's choices is that choice; a plain yes/no text
/// answers an approval.
pub fn resolve_answer(call: &PendingCall, mut answer: PendingAnswer) -> PendingAnswer {
    use distri_types::PendingCallKind;
    use serde_json::Value;
    let text = answer.text.as_deref().map(str::trim).unwrap_or("");
    match call.kind {
        PendingCallKind::Question if answer.choice.is_none() && !text.is_empty() => {
            let input = call.request.get("input");
            let is_choice = input
                .and_then(|i| i.get("choices"))
                .and_then(Value::as_array)
                .is_some_and(|c| c.iter().any(|v| v.as_str() == Some(text)));
            if is_choice {
                answer.choice = Some(text.to_string());
                answer.text = None;
            }
        }
        PendingCallKind::Approval if answer.approved.is_none() => {
            // The whole answer must be a plain yes or no: "Yes, but not
            // lesson 4" is not an approval.
            let word = text
                .trim_end_matches(|c: char| c.is_ascii_punctuation() || c.is_whitespace())
                .to_ascii_lowercase();
            match word.as_str() {
                "yes" | "y" | "approve" | "approved" | "ok" | "okay" | "true" => {
                    answer.approved = Some(true)
                }
                "no" | "n" | "deny" | "denied" | "reject" | "rejected" | "false" => {
                    answer.approved = Some(false)
                }
                _ => {}
            }
        }
        _ => {}
    }
    answer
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
        // A workflow's client tool step: the result completes the step and the run continues.
        if let Some(call) = self.workflow_client_tool_call(tool_call_id).await {
            // A tool that waits on a person is answered, whichever route the answer takes.
            let action = if person_view(&call).is_some() {
                CallAction::Answer
            } else {
                CallAction::Complete
            };
            if !self.may_take_workflow_call(&call, action).await {
                return Err(CompleteToolError::NotFound(tool_call_id.to_string()));
            }
            let tool_response = match person_view(&call) {
                Some(asked) => {
                    self.require_person(tool_call_id).await?;
                    let answer = pending_answer_of(&asked, &tool_response);
                    let value = answer_result(&asked, &answer)
                        .map_err(|e| CompleteToolError::Invalid(e.to_string()))?;
                    ToolResponse::from_parts(
                        tool_call_id.to_string(),
                        call.tool_name.clone().unwrap_or_default(),
                        vec![distri_types::Part::Data(value)],
                    )
                }
                None => tool_response,
            };
            return self
                .complete_workflow_call(
                    &call,
                    CallResult::from_tool_response(&tool_response),
                    action,
                )
                .await;
        }
        if let Some(durable) = self.durable.clone() {
            let call = durable
                .pending_calls
                .get(tool_call_id)
                .await
                .map_err(|e| CompleteToolError::Other(e.to_string()))?;
            if let Some(call) = call {
                // A sub-agent's wait is the engine's to answer, never a
                // client's; its tree's calls are the root owner's (T5822).
                if call.kind == distri_types::PendingCallKind::SubAgent
                    || !self.caller_can_read_call(&call).await
                    || !self.call_access.may_act(&call, CallAction::Complete).await
                {
                    return Err(CompleteToolError::NotFound(tool_call_id.to_string()));
                }
                // A stopped task takes no more results, whenever its call was
                // opened (one opened by the step in flight after the cancel
                // too): the call is closed with the task's others (distri#241).
                if self.task_is_canceled(&call.task_id).await {
                    let _ = durable.pending_calls.cancel_for_task(&call.task_id).await;
                    tracing::info!(
                        target: "ext_tool.complete",
                        tool_call_id = %tool_call_id,
                        task_id = %call.task_id,
                        "refused: the task is canceled"
                    );
                    return Err(CompleteToolError::Closed(tool_call_id.to_string()));
                }
                // A question or an approval takes only an answer that fits it,
                // whichever way it arrives (`/answer`, `complete-tool`, A2A).
                let asks_a_person = matches!(
                    call.kind,
                    distri_types::PendingCallKind::Question
                        | distri_types::PendingCallKind::Approval
                );
                if asks_a_person {
                    self.require_person(tool_call_id).await?;
                }
                let tool_response = if asks_a_person {
                    let answer = pending_answer_of(&call, &tool_response);
                    let value = answer_result(&call, &answer)
                        .map_err(|e| CompleteToolError::Invalid(e.to_string()))?;
                    ToolResponse::from_parts(
                        tool_call_id.to_string(),
                        call.tool_name.clone().unwrap_or_default(),
                        vec![distri_types::Part::Data(value)],
                    )
                } else {
                    tool_response
                };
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
            Err(e) if e == CompleteToolError::Closed(tool_call_id.to_string()).to_string() => {
                Err(CompleteToolError::Closed(tool_call_id.to_string()))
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
        // A workflow's client tool step that waits on a person.
        if let Some(call) = self.workflow_client_tool_call(id).await {
            if !self.may_take_workflow_call(&call, CallAction::Answer).await {
                return Err(AnswerError::NotFound(id.to_string()));
            }
            let Some(asked) = person_view(&call) else {
                return Err(AnswerError::NotAQuestion(id.to_string(), "client_tool"));
            };
            self.require_person(id).await?;
            let answer = resolve_answer(&asked, answer.clone());
            let result = answer_result(&asked, &answer)?;
            let response = ToolResponse::from_parts(
                id.to_string(),
                call.tool_name.clone().unwrap_or_default(),
                vec![distri_types::Part::Data(result)],
            );
            return Ok(self
                .complete_workflow_call(
                    &call,
                    CallResult::from_tool_response(&response),
                    CallAction::Answer,
                )
                .await?);
        }
        let Some(durable) = self.durable.clone() else {
            return Err(AnswerError::NotFound(id.to_string()));
        };
        let call = durable
            .pending_calls
            .get(id)
            .await
            .map_err(|e| AnswerError::Complete(CompleteToolError::Other(e.to_string())))?
            .ok_or_else(|| AnswerError::NotFound(id.to_string()))?;
        if !self.caller_can_read_call(&call).await
            || !self.call_access.may_act(&call, CallAction::Answer).await
        {
            return Err(AnswerError::NotFound(id.to_string()));
        }
        // A credential with no person behind it is told so before its answer
        // is read (complete_tool_call checks again).
        let asks_a_person = matches!(
            call.kind,
            distri_types::PendingCallKind::Question | distri_types::PendingCallKind::Approval
        );
        if asks_a_person {
            self.require_person(id).await?;
        }
        let answer = resolve_answer(&call, answer.clone());
        let result = answer_result(&call, &answer)?;
        let tool_name = call.tool_name.clone().unwrap_or_default();
        let response = ToolResponse::from_parts(
            id.to_string(),
            tool_name,
            vec![distri_types::Part::Data(result)],
        );
        Ok(self.complete_tool_call(id, response).await?)
    }

    /// Pending calls of a thread the caller can read (`None`: no such thread
    /// for this caller). Not filtered by the host's [`distri_types::CallAccess`]
    /// (`View`): a host that shows calls to people filters its own lists.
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
            if c.kind != distri_types::PendingCallKind::SubAgent
                && self.caller_can_read_call(&c).await
            {
                readable.push(c);
            }
        }
        Ok(Some(readable))
    }

    /// Pending calls of a task the caller can read, and of its durable
    /// sub-agents (T5822): the ones a client answers, not the engine's own
    /// `SubAgent` waits. Not filtered by `CallAccess` (`View`); the host
    /// filters what it shows.
    pub async fn list_task_pending_calls(
        &self,
        task_id: &str,
    ) -> anyhow::Result<Option<Vec<PendingCall>>> {
        let root = self.durable_root_of(task_id).await;
        if !self.caller_can_read_task(task_id).await
            || (root != task_id && !self.caller_can_read_task(&root).await)
        {
            return Ok(None);
        }
        if self.durable.is_none() {
            return Ok(Some(Vec::new()));
        }
        Ok(Some(self.tree_client_calls(task_id).await?))
    }

    /// A client claims a pending call before running it (S5): a second tab
    /// sees it held. `NotFound` also for a call the caller cannot read.
    pub async fn claim_pending_call(
        &self,
        id: &str,
        instance_id: &str,
        lease: Duration,
    ) -> anyhow::Result<ClientClaimOutcome> {
        if let Some(call) = self.workflow_client_tool_call(id).await {
            if !self.may_take_workflow_call(&call, CallAction::Claim).await {
                return Ok(ClientClaimOutcome::NotFound);
            }
            return self
                .workflow_pending_calls
                .claim_client(id, instance_id, lease)
                .await;
        }
        let Some(durable) = &self.durable else {
            return Ok(ClientClaimOutcome::NotFound);
        };
        let Some(call) = durable.pending_calls.get(id).await? else {
            return Ok(ClientClaimOutcome::NotFound);
        };
        if call.kind == distri_types::PendingCallKind::SubAgent
            || !self.caller_can_read_call(&call).await
            || !self.call_access.may_act(&call, CallAction::Claim).await
        {
            return Ok(ClientClaimOutcome::NotFound);
        }
        durable
            .pending_calls
            .claim_client(id, instance_id, lease)
            .await
    }

    /// The pending call `id` when it is a workflow's `client_tool` step call (`wfrun:` task).
    async fn workflow_client_tool_call(&self, id: &str) -> Option<PendingCall> {
        let call = self.workflow_pending_calls.get(id).await.ok().flatten()?;
        (call.kind == distri_types::PendingCallKind::ClientTool
            && call.workflow_run_task_id().is_some())
        .then_some(call)
    }

    /// The caller can read the call's run and the host lets them take `action` on it.
    async fn may_take_workflow_call(&self, call: &PendingCall, action: CallAction) -> bool {
        let Some(run) = call.workflow_run_task_id() else {
            return false;
        };
        self.caller_can_read_task(run).await && self.call_access.may_act(call, action).await
    }

    /// A question or an approval is answered by a person, never by a key. The host's
    /// [`distri_types::CallAccess::caller_is_person`] is asked whether or not durable runs are on; the
    /// durable runtime's hook, when there is one, must agree too.
    pub(crate) async fn require_person(&self, id: &str) -> Result<(), CompleteToolError> {
        let durable_says_no = match &self.durable {
            Some(d) => !d.resume_hook.caller_is_person().await,
            None => false,
        };
        if durable_says_no || !self.call_access.caller_is_person().await {
            return Err(CompleteToolError::NotAPerson(id.to_string()));
        }
        Ok(())
    }

    /// Complete a workflow client tool call (access already checked): the step completes and
    /// the run continues. First writer wins, as for every pending call.
    async fn complete_workflow_call(
        self: &Arc<Self>,
        call: &PendingCall,
        result: CallResult,
        action: CallAction,
    ) -> Result<CompleteToolOutcome, CompleteToolError> {
        use distri_types::workflow_ops::StepOpError;
        use distri_types::PendingStatus;
        let id = call.id.clone();
        match call.status {
            PendingStatus::Expired => return Err(CompleteToolError::Expired(id)),
            PendingStatus::Canceled | PendingStatus::Interrupted => {
                return Err(CompleteToolError::Closed(id))
            }
            _ => {}
        }
        // A stopped run takes no more results (distri#241).
        if let Some(run) = call.workflow_run_task_id() {
            if self.task_is_canceled(run).await {
                return Err(CompleteToolError::Closed(id));
            }
        }
        let by = distri_auth::context::current_user_id().unwrap_or_else(|| "client".into());
        let output = crate::agent::workflow_ops::client_tool_output(&result);
        match self
            .complete_workflow_client_tool(call, result, &by, action)
            .await
        {
            Ok(_) => Ok(CompleteToolOutcome::Completed),
            Err(StepOpError::AlreadyResolved(prev)) => {
                if prev.op == "complete" && prev.output.as_ref() == Some(&output) {
                    Ok(CompleteToolOutcome::Duplicate)
                } else if prev.op == "deadline" {
                    Err(CompleteToolError::Expired(id))
                } else {
                    Err(CompleteToolError::Conflict(id))
                }
            }
            Err(StepOpError::RunNotFound) => Err(CompleteToolError::NotFound(id)),
            Err(StepOpError::NotPaused) => Err(CompleteToolError::Closed(id)),
            Err(StepOpError::Invalid(m)) => Err(CompleteToolError::Invalid(m)),
            Err(e) => Err(CompleteToolError::Other(e.to_string())),
        }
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
                let thread_id = self
                    .stores
                    .task_store
                    .get_task(task_id)
                    .await
                    .ok()
                    .flatten()
                    .map(|t| t.thread_id)
                    .unwrap_or_default();
                super::worker::publish_terminal(
                    self,
                    task_id,
                    distri_types::AgentEventType::TurnAborted {
                        turn_id: task_id.clone(),
                        thread_id,
                        reason: "user_cancelled".to_string(),
                        stop_reason: distri_types::TurnStopReason::Cancelled,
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
    #[test]
    fn a_choice_typed_as_text_is_the_choice_on_every_path() {
        let call = call(
            PendingCallKind::Question,
            serde_json::json!({"question": "Which?", "choices": ["quiz", "memory"], "allow_text": false}),
        );
        let a = super::resolve_answer(&call, a(Some(" quiz "), None, None));
        assert_eq!(a.choice.as_deref(), Some("quiz"));
        assert!(a.text.is_none());
        assert!(super::answer_result(&call, &a).is_ok());
    }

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
        assert_eq!(
            answer_result(&q, &a(Some("hi"), None, None)).unwrap(),
            json!({"text": "hi"})
        );
        assert_eq!(
            answer_result(&q, &a(None, Some("y"), None)).unwrap(),
            json!({"choice": "y"})
        );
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
    fn answers_read_from_any_response() {
        let q = call(
            PendingCallKind::Question,
            json!({"question": "q", "choices": ["quiz", "memory"], "allow_text": true}),
        );
        let resp = |parts: Vec<distri_types::Part>| {
            ToolResponse::from_parts("c1".into(), "ask_user".into(), parts)
        };
        let a = pending_answer_of(
            &q,
            &resp(vec![distri_types::Part::Data(json!({"text": "memory"}))]),
        );
        assert_eq!(
            a.choice.as_deref(),
            Some("memory"),
            "a text that is a choice is the choice"
        );
        let a = pending_answer_of(&q, &resp(vec![distri_types::Part::Text("chess".into())]));
        assert_eq!(a.text.as_deref(), Some("chess"));
        let ap = call(PendingCallKind::Approval, json!({"summary": "s"}));
        let a = pending_answer_of(
            &ap,
            &resp(vec![distri_types::Part::Data(json!({"text": "Yes!"}))]),
        );
        assert_eq!(a.approved, Some(true));
        let a = pending_answer_of(&ap, &resp(vec![distri_types::Part::Text("No.".into())]));
        assert_eq!(a.approved, Some(false));
        let a = pending_answer_of(
            &ap,
            &resp(vec![distri_types::Part::Text(
                "Yes, but not lesson 4".into(),
            )]),
        );
        assert!(
            answer_result(&ap, &a).is_err(),
            "a qualified yes is not an approval"
        );
        let a = pending_answer_of(
            &ap,
            &resp(vec![distri_types::Part::Data(json!({"text": "maybe"}))]),
        );
        assert!(
            answer_result(&ap, &a).is_err(),
            "an approval needs a yes or a no"
        );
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
