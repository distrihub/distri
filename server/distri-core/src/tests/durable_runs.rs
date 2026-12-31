//! Durable runs (spec 2026-11-20): a run parks on a client tool instead of
//! waiting in memory, resumes when the call is answered, survives a crashed
//! worker, and streams one event log across segments.
//!
//! Everything runs through the real A2A service, agent loop and worker with
//! in-memory durable stores, sqlite task stores and a scripted LLM
//! (`MockLLMScenario::Custom`) plugged in through
//! `AgentOrchestratorBuilder::with_llm_executor_factory`.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use distri_a2a::JsonRpcRequest;
use distri_types::configuration::{AgentConfig, StoreConfig};
use distri_types::stores::NewSecret;
use distri_types::{
    AgentEvent, AgentEventType, Message, MessageRole, Part, PendingStatus, TaskStatus, ToolCall,
    ToolResponse,
};
use futures::future::Either;
use futures_util::StreamExt;
use serde_json::json;

use crate::a2a::service::{A2AService, ServiceRequest};
use crate::agent::{parse_agent_markdown_content, ExecutorContext};
use crate::durable::{CompleteToolError, CompleteToolOutcome, DurableRuntime, NoopResumeHook};
use crate::llm::{LLMExecutorTrait, LLMResponse, LlmExecutorFactory, StreamResult};
use crate::tests::helpers::test_store_config;
use crate::tests::mock_llm::{MockLLM, MockLLMScenario};
use crate::tools::Tool;
use crate::{AgentError, AgentOrchestrator, AgentOrchestratorBuilder};

const AGENT: &str = "durable_agent";

// ── scripted LLM ─────────────────────────────────────────────────────────────

type Hook = Box<dyn Fn(usize, &Arc<ExecutorContext>) + Send + Sync>;
/// Awaited before call `n` is answered: what happens while the model works.
type AsyncHook = Box<
    dyn Fn(usize, Arc<ExecutorContext>) -> futures::future::BoxFuture<'static, ()> + Send + Sync,
>;

/// A `MockLLMScenario::Custom` script that records what each call was sent.
struct ScriptedLlm {
    mock: MockLLM,
    /// Calls that fail instead (1-based call numbers).
    fail_calls: Vec<usize>,
    calls: Mutex<usize>,
    seen: Mutex<Vec<Vec<Message>>>,
    /// Per streamed call: the user in the host's (`distri_auth`) task-locals and the run
    /// context's user.
    who: Mutex<Vec<(Option<String>, String)>>,
    hook: Option<Hook>,
    during: Option<AsyncHook>,
}

impl std::fmt::Debug for ScriptedLlm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ScriptedLlm")
    }
}

impl ScriptedLlm {
    fn new(responses: Vec<LLMResponse>) -> Self {
        Self {
            mock: MockLLM {
                calls: Mutex::new(0),
                scenario: MockLLMScenario::Custom(responses),
            },
            fail_calls: Vec::new(),
            calls: Mutex::new(0),
            seen: Mutex::new(Vec::new()),
            who: Mutex::new(Vec::new()),
            hook: None,
            during: None,
        }
    }
    fn calls(&self) -> usize {
        *self.calls.lock().unwrap()
    }
    fn seen(&self, call: usize) -> Vec<Message> {
        self.seen.lock().unwrap()[call - 1].clone()
    }
}

#[derive(Debug)]
struct ScriptedExec(Arc<ScriptedLlm>);

#[async_trait::async_trait]
impl LLMExecutorTrait for ScriptedExec {
    async fn execute(&self, messages: &[Message]) -> Result<LLMResponse, AgentError> {
        let n = {
            let mut c = self.0.calls.lock().unwrap();
            *c += 1;
            *c
        };
        self.0.seen.lock().unwrap().push(messages.to_vec());
        if self.0.fail_calls.contains(&n) {
            return Err(AgentError::LLMError(format!(
                "scripted failure on call {n}"
            )));
        }
        self.0.mock.invoke(messages).await
    }

    async fn execute_stream(
        &self,
        messages: &[Message],
        context: Arc<ExecutorContext>,
    ) -> Result<StreamResult, AgentError> {
        let n = *self.0.calls.lock().unwrap() + 1;
        self.0.who.lock().unwrap().push((
            distri_auth::context::current_user_id(),
            context.user_id.clone(),
        ));
        if let Some(hook) = &self.0.hook {
            hook(n, &context);
        }
        if let Some(during) = &self.0.during {
            during(n, context.clone()).await;
        }
        let r = self.execute(messages).await?;
        Ok(StreamResult {
            finish_reason: r.finish_reason,
            tool_calls: r.tool_calls,
            content: r.content,
        })
    }
}

struct Factory(Arc<ScriptedLlm>);
impl LlmExecutorFactory for Factory {
    fn create(
        &self,
        _llm_def: &distri_types::LlmDefinition,
        _tools: &[Arc<dyn Tool>],
        _context: Arc<ExecutorContext>,
    ) -> Option<Box<dyn LLMExecutorTrait>> {
        Some(Box::new(ScriptedExec(self.0.clone())))
    }
}

fn call(id: &str, name: &str, input: serde_json::Value) -> LLMResponse {
    LLMResponse {
        finish_reason: async_openai::types::chat::FinishReason::ToolCalls,
        tool_calls: vec![ToolCall {
            tool_call_id: id.into(),
            tool_name: name.into(),
            input,
        }],
        content: String::new(),
        usage: None,
    }
}

fn calls(list: &[(&str, &str)]) -> LLMResponse {
    LLMResponse {
        finish_reason: async_openai::types::chat::FinishReason::ToolCalls,
        tool_calls: list
            .iter()
            .map(|(id, name)| ToolCall {
                tool_call_id: (*id).into(),
                tool_name: (*name).into(),
                input: json!({}),
            })
            .collect(),
        content: String::new(),
        usage: None,
    }
}

fn final_answer(text: &str) -> LLMResponse {
    call("call_final", "final", json!({ "input": text }))
}

// ── inline test tools ───────────────────────────────────────────────────────

/// An inline tool that never returns (a crash happens while it runs).
#[derive(Debug)]
struct HangTool;
#[async_trait::async_trait]
impl Tool for HangTool {
    fn get_name(&self) -> String {
        "hang".into()
    }
    fn get_description(&self) -> String {
        "never returns".into()
    }
    fn get_parameters(&self) -> serde_json::Value {
        json!({"type": "object"})
    }
    async fn execute(
        &self,
        _call: ToolCall,
        _ctx: Arc<distri_types::ToolContext>,
    ) -> anyhow::Result<Vec<Part>> {
        futures::future::pending::<()>().await;
        unreachable!()
    }
}

/// An inline tool that answers the step's client call itself while the step
/// runs: the call is completed before the segment parks (S19).
#[derive(Debug)]
struct AnswerPickTool(Arc<std::sync::OnceLock<Arc<AgentOrchestrator>>>);
#[async_trait::async_trait]
impl Tool for AnswerPickTool {
    fn get_name(&self) -> String {
        "answer_pick".into()
    }
    fn get_description(&self) -> String {
        "answers pick".into()
    }
    fn get_parameters(&self) -> serde_json::Value {
        json!({"type": "object"})
    }
    async fn execute(
        &self,
        _call: ToolCall,
        _ctx: Arc<distri_types::ToolContext>,
    ) -> anyhow::Result<Vec<Part>> {
        let orch = self.0.get().expect("orchestrator").clone();
        orch.complete_tool_call("call_pick", pick_result("call_pick", "early"))
            .await
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        Ok(vec![Part::Text("answered".into())])
    }
}

/// A tool that only echoes.
#[derive(Debug)]
struct EchoTool;
#[async_trait::async_trait]
impl Tool for EchoTool {
    fn get_name(&self) -> String {
        "echo".into()
    }
    fn get_description(&self) -> String {
        "echo".into()
    }
    fn get_parameters(&self) -> serde_json::Value {
        json!({"type": "object"})
    }
    async fn execute(
        &self,
        _call: ToolCall,
        _ctx: Arc<distri_types::ToolContext>,
    ) -> anyhow::Result<Vec<Part>> {
        Ok(vec![Part::Text("echoed".into())])
    }
}

fn pick_result(id: &str, value: &str) -> ToolResponse {
    ToolResponse::from_parts(
        id.into(),
        "pick".into(),
        vec![Part::Data(json!({ "picked": value }))],
    )
}

// ── harness ─────────────────────────────────────────────────────────────────

struct Harness {
    orch: Arc<AgentOrchestrator>,
    service: A2AService,
    llm: Arc<ScriptedLlm>,
    store: distri_stores::InMemoryDurableStore,
    worker: Option<Arc<crate::durable::RunWorker>>,
    thread_id: String,
}

struct Opts {
    durable: bool,
    timeout_secs: Option<u64>,
    store_config: Option<StoreConfig>,
    store: Option<distri_stores::InMemoryDurableStore>,
    late_orch: Option<Arc<std::sync::OnceLock<Arc<AgentOrchestrator>>>>,
    /// The host says the caller is not a person (a run's own token).
    not_a_person: bool,
    /// The pending-call store the durable runtime uses, over `store`.
    pending_calls: Option<Arc<dyn distri_types::PendingCallStore>>,
    /// The host's resume hook (overrides `not_a_person`).
    resume_hook: Option<Arc<dyn crate::durable::ResumeHook>>,
}

/// A host hook that notes the caller of the principal each segment's scope is built from
/// (as a cloud `ResumeScope` builds its user from the stored inputs).
#[derive(Default)]
struct ScopeRecorder(Mutex<Vec<Option<String>>>);
#[async_trait::async_trait]
impl crate::durable::ResumeHook for ScopeRecorder {
    async fn scope(
        &self,
        inputs: &distri_types::durable::RunInputs,
        segment: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>,
    ) {
        self.0.lock().unwrap().push(
            inputs
                .principal
                .caller
                .as_ref()
                .and_then(|c| c.source_id.clone()),
        );
        segment.await
    }
}

/// A host hook that refuses every caller as a person.
struct NotAPersonHook;
#[async_trait::async_trait]
impl crate::durable::ResumeHook for NotAPersonHook {
    async fn caller_is_person(&self) -> bool {
        false
    }
}

impl Default for Opts {
    fn default() -> Self {
        Self {
            durable: true,
            timeout_secs: None,
            store_config: None,
            store: None,
            late_orch: None,
            not_a_person: false,
            pending_calls: None,
            resume_hook: None,
        }
    }
}

async fn harness(llm: ScriptedLlm, opts: Opts) -> Harness {
    let llm = Arc::new(llm);
    let store = opts.store.unwrap_or_default();
    let late = opts
        .late_orch
        .unwrap_or_else(|| Arc::new(std::sync::OnceLock::new()));
    let mut tools: std::collections::HashMap<String, Vec<Arc<dyn Tool>>> = Default::default();
    tools.insert(
        AGENT.to_string(),
        vec![
            Arc::new(HangTool) as Arc<dyn Tool>,
            Arc::new(EchoTool),
            Arc::new(AnswerPickTool(late.clone())),
        ],
    );
    let mut builder = AgentOrchestratorBuilder::default()
        .with_store_config(opts.store_config.unwrap_or_else(test_store_config))
        .with_llm_executor_factory(Arc::new(Factory(llm.clone())))
        .with_additional_tools(tools);
    if opts.durable {
        builder = builder.with_durable_runtime(DurableRuntime::new(
            Arc::new(store.clone()),
            opts.pending_calls
                .clone()
                .unwrap_or_else(|| Arc::new(store.clone()) as Arc<dyn distri_types::PendingCallStore>),
            Arc::new(distri_stores::InProcessWakeNotifier::new()),
            if let Some(hook) = opts.resume_hook.clone() {
                hook
            } else if opts.not_a_person {
                Arc::new(NotAPersonHook) as Arc<dyn crate::durable::ResumeHook>
            } else {
                Arc::new(NoopResumeHook)
            },
        ));
    }
    let orch = Arc::new(builder.build().await.unwrap());
    let _ = late.set(orch.clone());
    if let Some(secrets) = &orch.stores.secret_store {
        let _ = secrets
            .create(NewSecret {
                key: "OPENAI_API_KEY".into(),
                value: "test".into(),
            })
            .await;
    }
    let timeout = opts
        .timeout_secs
        .map(|s| format!("[strategy]\nexternal_tool_timeout_secs = {s}\n"))
        .unwrap_or_default();
    let md = format!(
        "---\nname = \"{AGENT}\"\ndescription = \"durable test agent\"\nmax_iterations = 10\ntool_format = \"provider\"\n\
         [model_settings]\nmodel = \"gpt-4.1-mini\"\n[tools]\nexternal = [\"*\"]\nbuiltin = [\"ask_user\", \"approval\", \"invoke_agent\"]\n{timeout}---\nDo the task.\n"
    );
    let def = parse_agent_markdown_content(&md).await.unwrap();
    orch.stores
        .agent_store
        .register(AgentConfig::StandardAgent(def))
        .await
        .unwrap();
    let worker = orch.start_durable_worker(false);
    Harness {
        service: A2AService::new(orch.clone()),
        orch,
        llm,
        store,
        worker,
        thread_id: uuid::Uuid::new_v4().to_string(),
    }
}

fn request(
    method: &str,
    thread_id: &str,
    task_id: Option<&str>,
    parts: serde_json::Value,
) -> JsonRpcRequest {
    let mut message = json!({
        "kind": "message",
        "messageId": uuid::Uuid::new_v4().to_string(),
        "role": "user",
        "parts": parts,
        "contextId": thread_id,
    });
    if let Some(t) = task_id {
        message["taskId"] = json!(t);
    }
    serde_json::from_value(json!({
        "jsonrpc": "2.0",
        "id": "1",
        "method": method,
        "params": {
            "message": message,
            "metadata": {
                "external_tools": [{
                    "name": "pick",
                    "description": "ask the person to pick",
                    "parameters": {"type": "object"}
                }]
            }
        }
    }))
    .unwrap()
}

fn service_request(h: &Harness, req: JsonRpcRequest) -> ServiceRequest {
    ServiceRequest {
        agent_id: AGENT.to_string(),
        user_id: "u-1".into(),
        workspace_id: None,
        req,
        executor_context: None,
        verbose: false,
        workspace_model_settings: None,
        caller: None,
        identity: Default::default(),
        extensions: vec![],
    }
    .with_harness(h)
}

trait WithHarness {
    fn with_harness(self, h: &Harness) -> Self;
}
impl WithHarness for ServiceRequest {
    fn with_harness(self, _h: &Harness) -> Self {
        self
    }
}

/// Start a run with `message/stream`; returns (task id, the SSE frames
/// collected in the background).
async fn start(h: &Harness, text: &str) -> (String, Arc<Mutex<Vec<serde_json::Value>>>) {
    let req = request(
        "message/stream",
        &h.thread_id,
        None,
        json!([{ "kind": "text", "text": text }]),
    );
    let session = h
        .service
        .prepare_streaming_session(service_request(h, req))
        .await
        .expect("session");
    let task_id = session.task_id.clone();
    let frames = Arc::new(Mutex::new(Vec::new()));
    let sink = frames.clone();
    tokio::spawn(async move {
        let mut stream = A2AService::run_streaming_session(session);
        while let Some(Ok(frame)) = stream.next().await {
            let v: serde_json::Value = serde_json::from_str(&frame.data).unwrap_or_default();
            sink.lock().unwrap().push(v);
        }
        sink.lock().unwrap().push(json!({ "stream": "closed" }));
    });
    (task_id, frames)
}

async fn status(h: &Harness, task_id: &str) -> TaskStatus {
    h.orch
        .stores
        .task_store
        .get_task(task_id)
        .await
        .unwrap()
        .map(|t| t.status)
        .unwrap_or_default()
}

async fn wait_for<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    // Up to 30 s: a loaded machine runs the whole suite at once.
    for _ in 0..3000 {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for {what}");
}

async fn wait_status(h: &Harness, task_id: &str, want: TaskStatus) {
    wait_for(&format!("task {task_id} to be {want:?}"), || async {
        status(h, task_id).await == want
    })
    .await;
}

/// The task's persisted events, in order.
async fn events(h: &Harness, task_id: &str) -> Vec<AgentEventType> {
    let history = h
        .orch
        .stores
        .task_store
        .get_history(&h.thread_id, None)
        .await
        .unwrap();
    history
        .into_iter()
        .filter(|(row, _)| row.id == task_id)
        .flat_map(|(_, m)| m)
        .filter_map(|m| match m {
            distri_types::TaskMessage::Event(e) => Some(e.event),
            _ => None,
        })
        .collect()
}

fn count(events: &[AgentEventType], pred: impl Fn(&AgentEventType) -> bool) -> usize {
    events.iter().filter(|e| pred(e)).count()
}

fn is_parked(e: &AgentEventType) -> bool {
    matches!(e, AgentEventType::RunParked { .. })
}
fn is_finished(e: &AgentEventType) -> bool {
    matches!(e, AgentEventType::RunFinished { .. })
}
fn is_error(e: &AgentEventType) -> bool {
    matches!(e, AgentEventType::RunError { .. })
}

/// S32: the request carries an assistant message calling each of `expect`
/// (the transcript does not merely omit the step), and every assistant
/// `tool_use` is answered by a `tool_result` in the messages right after it,
/// in call order, before the next assistant turn.
fn assert_valid_transcript(messages: &[Message], expect: &[&str]) {
    let roles: Vec<String> = messages.iter().map(|m| format!("{:?}", m.role)).collect();
    for id in expect {
        assert!(
            messages.iter().any(|m| m.role == MessageRole::Assistant
                && m.parts
                    .iter()
                    .any(|p| matches!(p, Part::ToolCall(c) if c.tool_call_id == *id))),
            "no assistant message calls {id}; roles {roles:?}"
        );
    }
    for (i, m) in messages.iter().enumerate() {
        if m.role != MessageRole::Assistant {
            continue;
        }
        let ids: Vec<String> = m
            .parts
            .iter()
            .filter_map(|p| match p {
                Part::ToolCall(c) => Some(c.tool_call_id.clone()),
                _ => None,
            })
            .collect();
        if ids.is_empty() {
            continue;
        }
        let answered: Vec<String> = messages[i + 1..]
            .iter()
            .take_while(|n| n.role == MessageRole::Tool)
            .flat_map(|n| n.parts.iter())
            .filter_map(|p| match p {
                Part::ToolResult(r) => Some(r.tool_call_id.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            answered, ids,
            "tool_use {ids:?} must be answered in order; got {answered:?}"
        );
    }
}

fn tool_result_text(messages: &[Message], id: &str) -> String {
    messages
        .iter()
        .flat_map(|m| m.parts.iter())
        .filter_map(|p| match p {
            Part::ToolResult(r) if r.tool_call_id == id => Some(serde_json::to_string(r).unwrap()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

// ── scenarios ───────────────────────────────────────────────────────────────

/// S1, S18: a client tool parks the task: InputRequired, not ready, a
/// pending call, no worker holds it, `RunParked` and no terminal event.
#[tokio::test]
async fn s1_client_tool_parks_the_task() {
    let h = harness(
        ScriptedLlm::new(vec![call("call_pick", "pick", json!({"q": "colour"}))]),
        Opts::default(),
    )
    .await;
    let (task_id, frames) = start(&h, "pick a colour").await;
    wait_status(&h, &task_id, TaskStatus::InputRequired).await;
    wait_for("park", || async {
        h.store
            .get_entry_sync(&task_id)
            .is_some_and(|e| e.waiting_on.is_some())
    })
    .await;

    let entry = h.store.get_entry_sync(&task_id).unwrap();
    assert!(entry.ready_at.is_none(), "parked task is not ready");
    assert!(entry.lease_owner.is_none(), "no worker holds a parked task");
    assert_eq!(
        entry.waiting_on.unwrap().pending,
        vec!["call_pick".to_string()]
    );

    let pending = h
        .orch
        .list_task_pending_calls(&task_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].id, "call_pick");
    assert_eq!(pending[0].request["tool_call_id"], "call_pick");
    assert!(
        pending[0].deadline.is_some(),
        "client calls get the 15 min deadline"
    );
    let deadline_in = pending[0].deadline.unwrap() - chrono::Utc::now();
    assert!(
        deadline_in > chrono::Duration::minutes(14),
        "default deadline is 15 minutes (S7)"
    );

    let ev = events(&h, &task_id).await;
    assert_eq!(count(&ev, is_parked), 1);
    assert_eq!(count(&ev, is_finished), 0, "park is not an end (B1)");
    assert_eq!(count(&ev, is_error), 0);
    // The open stream stays open across the park (B5).
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!frames
        .lock()
        .unwrap()
        .iter()
        .any(|f| f["stream"] == "closed"));
}

/// S2, S18, S32, S20: completing the call wakes the task; a worker resumes it,
/// the model sees the result in a valid transcript, the task completes; the
/// same stream follows the second segment and ends once; a resubscribe
/// replays both segments with one terminal.
#[tokio::test]
async fn s2_completion_resumes_and_completes() {
    let h = harness(
        ScriptedLlm::new(vec![
            call("call_pick", "pick", json!({"q": "colour"})),
            final_answer("teal"),
        ]),
        Opts::default(),
    )
    .await;
    let (task_id, frames) = start(&h, "pick a colour").await;
    wait_status(&h, &task_id, TaskStatus::InputRequired).await;

    let out = h
        .orch
        .clone()
        .complete_tool_call("call_pick", pick_result("call_pick", "teal"))
        .await
        .unwrap();
    assert_eq!(out, CompleteToolOutcome::Completed);
    wait_status(&h, &task_id, TaskStatus::Completed).await;

    assert_eq!(h.llm.calls(), 2);
    let second = h.llm.seen(2);
    assert_valid_transcript(&second, &["call_pick"]);
    assert!(tool_result_text(&second, "call_pick").contains("teal"));

    wait_for("stream close", || async {
        frames
            .lock()
            .unwrap()
            .iter()
            .any(|f| f["stream"] == "closed")
    })
    .await;
    let frames = frames.lock().unwrap().clone();
    let finals = frames
        .iter()
        .filter(|f| f["result"]["final"] == json!(true))
        .count();
    assert_eq!(finals, 1, "exactly one terminal frame across both segments");
    let parked_frames = frames
        .iter()
        .filter(|f| f["result"]["metadata"]["type"] == "run_parked")
        .count();
    assert_eq!(
        parked_frames, 1,
        "the stream followed the park and the resume"
    );
    let last_message = frames
        .iter()
        .rev()
        .find(|f| f["result"]["kind"] == "message")
        .expect("trailing final-answer frame");
    assert!(
        last_message.to_string().contains("teal"),
        "B3: answer from the later segment"
    );

    // S20: a resubscribe replays both segments, one terminal.
    let ev = events(&h, &task_id).await;
    assert_eq!(
        count(&ev, |e| matches!(e, AgentEventType::RunStarted {})),
        2
    );
    assert_eq!(count(&ev, is_parked), 1);
    assert_eq!(count(&ev, is_finished), 1);
    assert_eq!(count(&ev, is_error), 0);
    let session = h
        .service
        .prepare_resubscribe(json!({ "id": task_id }), Some(json!("r")))
        .await
        .unwrap();
    let replay: Vec<serde_json::Value> = A2AService::run_resubscribe_session(session)
        .filter_map(|f| async move { f.ok() })
        .map(|f| serde_json::from_str(&f.data).unwrap_or_default())
        .collect()
        .await;
    // One run end in the replay (the synthesized closing status frame of a
    // finished task aside): the park did not end the run.
    let replay_ends = replay
        .iter()
        .filter(|f| {
            matches!(
                f["result"]["metadata"]["type"].as_str(),
                Some("run_finished") | Some("run_error")
            )
        })
        .count();
    assert_eq!(replay_ends, 1);
    assert!(replay
        .iter()
        .any(|f| f["result"]["metadata"]["type"] == "run_parked"));
}

/// T5638: the A2A idle limit does not lose a parked run. The run parks on a
/// client tool with no deadline; its `message/stream` ends cleanly at the idle
/// limit, through the same `end_when_idle` wrapper distri-server puts around
/// every A2A SSE body (here with a short limit; keep-alives are added outside
/// it and never reset it). The answer comes "later" (no deadline, so how much
/// later does not matter); it resumes the run, and a new subscribe, as the
/// client makes after its stream ended, gets the post-resume events and the
/// terminal Completed status.
#[tokio::test]
async fn s2b_idle_ended_stream_then_late_answer_and_resubscribe() {
    let h = harness(
        ScriptedLlm::new(vec![
            call("call_pick", "pick", json!({"q": "colour"})),
            final_answer("teal"),
        ]),
        Opts::default(),
    )
    .await;
    // Long enough that the turn before the park (a scripted LLM call) never takes
    // it under a full parallel test run: at 300 ms the stream sometimes ended
    // idle before the park frame, and the test failed on a loaded runner.
    let idle = Duration::from_secs(2);

    // The first stream, wrapped as the route wraps it, with a short limit.
    let req = request(
        "message/stream",
        &h.thread_id,
        None,
        json!([{ "kind": "text", "text": "pick a colour" }]),
    );
    let session = h
        .service
        .prepare_streaming_session(service_request(&h, req))
        .await
        .expect("session");
    let task_id = session.task_id.clone();
    let first = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let sink = first.clone();
    tokio::spawn(async move {
        let stream = crate::a2a::end_when_idle(A2AService::run_streaming_session(session), idle);
        futures_util::pin_mut!(stream);
        while let Some(Ok(frame)) = stream.next().await {
            let v: serde_json::Value = serde_json::from_str(&frame.data).unwrap_or_default();
            sink.lock().unwrap().push(v);
        }
        sink.lock().unwrap().push(json!({ "stream": "closed" }));
    });
    wait_status(&h, &task_id, TaskStatus::InputRequired).await;

    // Parked and silent: the first stream ends at the idle limit, with no
    // terminal frame, and the run stays parked.
    wait_for("the first stream to end at the idle limit", || async {
        first
            .lock()
            .unwrap()
            .iter()
            .any(|f| f["stream"] == "closed")
    })
    .await;
    let first = first.lock().unwrap().clone();
    assert!(
        first
            .iter()
            .any(|f| f["result"]["metadata"]["type"] == "run_parked"),
        "the first stream saw the park: {first:?}"
    );
    assert!(
        !first.iter().any(|f| f["result"]["final"] == json!(true)),
        "the idle end is not a terminal frame: {first:?}"
    );
    tokio::time::sleep(idle).await;
    assert_eq!(status(&h, &task_id).await, TaskStatus::InputRequired);
    assert_eq!(h.llm.calls(), 1, "nothing ran while parked");

    // A new subscribe (tasks/resubscribe, as the client resumes), wrapped
    // the same way with the real limit.
    let session = h
        .service
        .prepare_resubscribe(json!({ "id": task_id }), Some(json!("r")))
        .await
        .unwrap();
    let second = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let sink = second.clone();
    tokio::spawn(async move {
        let stream = crate::a2a::end_when_idle(
            A2AService::run_resubscribe_session(session),
            crate::a2a::A2A_STREAM_MAX_IDLE,
        );
        futures_util::pin_mut!(stream);
        while let Some(Ok(frame)) = stream.next().await {
            let v: serde_json::Value = serde_json::from_str(&frame.data).unwrap_or_default();
            sink.lock().unwrap().push(v);
        }
        sink.lock().unwrap().push(json!({ "stream": "closed" }));
    });

    // The late answer resumes the run.
    let out = h
        .orch
        .clone()
        .complete_tool_call("call_pick", pick_result("call_pick", "teal"))
        .await
        .unwrap();
    assert_eq!(out, CompleteToolOutcome::Completed);
    wait_status(&h, &task_id, TaskStatus::Completed).await;
    assert_eq!(h.llm.calls(), 2);
    assert!(tool_result_text(&h.llm.seen(2), "call_pick").contains("teal"));

    // The new subscribe followed the resumed segment to its end.
    wait_for("the resubscribe to end", || async {
        second
            .lock()
            .unwrap()
            .iter()
            .any(|f| f["stream"] == "closed")
    })
    .await;
    let second = second.lock().unwrap().clone();
    assert!(
        second
            .iter()
            .any(|f| f["result"]["kind"] == "message" && f.to_string().contains("teal")),
        "the post-resume answer reached the new subscribe: {second:?}"
    );
    let finals: Vec<_> = second
        .iter()
        .filter(|f| f["result"]["final"] == json!(true))
        .collect();
    assert_eq!(finals.len(), 1, "one terminal frame: {second:?}");
    assert_eq!(
        finals[0]["result"]["status"]["state"], "completed",
        "{:?}",
        finals[0]
    );
}

/// Open `message/stream` for `text` as the service serves it (its idle limit
/// `idle`), collecting its frames; `{"stream": "closed"}` marks its end.
async fn held_stream(
    h: &Harness,
    text: &str,
    idle: Duration,
) -> (String, Arc<Mutex<Vec<serde_json::Value>>>) {
    let req = request(
        "message/stream",
        &h.thread_id,
        None,
        json!([{ "kind": "text", "text": text }]),
    );
    let session = h
        .service
        .prepare_streaming_session(service_request(h, req))
        .await
        .expect("session");
    let task_id = session.task_id.clone();
    let frames = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let sink = frames.clone();
    let stream = h.service.run_streaming_session_with_idle(session, idle);
    tokio::spawn(async move {
        futures_util::pin_mut!(stream);
        while let Some(Ok(frame)) = stream.next().await {
            let v: serde_json::Value = serde_json::from_str(&frame.data).unwrap_or_default();
            sink.lock().unwrap().push(v);
        }
        sink.lock().unwrap().push(json!({ "stream": "closed" }));
    });
    (task_id, frames)
}

fn stream_closed(frames: &[serde_json::Value]) -> Option<&serde_json::Value> {
    frames
        .iter()
        .find(|f| f["result"]["metadata"]["type"] == "stream_closed")
}

/// Staging, task b48aad62: a phone's stream ended at the idle limit while its
/// run was parked on `confirm_plan`; the late answer resumed the run with
/// nobody listening. A run parked on a client tool keeps its stream open past
/// the idle limit (here six limits; on the server, six minutes against five),
/// and the answer's events arrive on that same stream, to the end.
#[tokio::test]
async fn s2c_a_stream_parked_on_its_client_stays_open_and_gets_the_answer() {
    let h = harness(
        ScriptedLlm::new(vec![
            call("call_pick", "pick", json!({"q": "colour"})),
            final_answer("teal"),
        ]),
        Opts::default(),
    )
    .await;
    let idle = Duration::from_millis(300);
    let (task_id, frames) = held_stream(&h, "pick a colour", idle).await;
    wait_status(&h, &task_id, TaskStatus::InputRequired).await;

    tokio::time::sleep(idle * 6).await;
    {
        let seen = frames.lock().unwrap().clone();
        assert!(
            !seen.iter().any(|f| f["stream"] == "closed"),
            "a stream parked on its client stays open: {seen:?}"
        );
        assert!(stream_closed(&seen).is_none(), "{seen:?}");
    }

    let out = h
        .orch
        .clone()
        .complete_tool_call("call_pick", pick_result("call_pick", "teal"))
        .await
        .unwrap();
    assert_eq!(out, CompleteToolOutcome::Completed);
    wait_for("the same stream to end with the run", || async {
        frames
            .lock()
            .unwrap()
            .iter()
            .any(|f| f["stream"] == "closed")
    })
    .await;
    let seen = frames.lock().unwrap().clone();
    assert!(
        seen.iter()
            .any(|f| f["result"]["kind"] == "message" && f.to_string().contains("teal")),
        "the answer's events reached the parked stream: {seen:?}"
    );
    assert!(
        seen.iter().any(|f| matches!(
            f["result"]["metadata"]["type"].as_str(),
            Some("run_finished")
        )),
        "{seen:?}"
    );
    assert!(
        stream_closed(&seen).is_none(),
        "the run ended it, not the limit"
    );
}

/// A run parked on a person (an `ask_user` question, answered elsewhere) does
/// not hold the stream: it ends at the idle limit with a last
/// `stream_closed` frame (`reason: idle`, not final, `input-required`), and
/// the run stays parked.
#[tokio::test]
async fn s2d_an_idle_stream_not_waiting_on_its_client_ends_with_stream_closed() {
    let h = harness(
        ScriptedLlm::new(vec![
            call(
                "call_ask",
                "ask_user",
                json!({"question": "Which game for page 3?", "choices": ["quiz", "memory"]}),
            ),
            final_answer("memory it is"),
        ]),
        Opts::default(),
    )
    .await;
    let idle = Duration::from_millis(300);
    let (task_id, frames) = held_stream(&h, "make a lesson", idle).await;
    wait_status(&h, &task_id, TaskStatus::InputRequired).await;
    wait_for("the stream to end at the idle limit", || async {
        frames
            .lock()
            .unwrap()
            .iter()
            .any(|f| f["stream"] == "closed")
    })
    .await;
    let seen = frames.lock().unwrap().clone();
    let closed = stream_closed(&seen).unwrap_or_else(|| panic!("a stream_closed frame: {seen:?}"));
    assert_eq!(closed["result"]["metadata"]["reason"], "idle");
    assert_eq!(closed["result"]["metadata"]["final"], json!(false));
    // `input-required` (A2A 1.0) or `inputRequired` (the 0.x encoding this
    // request gets).
    assert!(
        matches!(
            closed["result"]["status"]["state"].as_str(),
            Some("input-required") | Some("inputRequired")
        ),
        "the run is parked, so the state says so: {closed:?}"
    );
    assert_eq!(
        seen[seen.len() - 2]["result"]["metadata"]["type"],
        "stream_closed",
        "it is the last frame: {seen:?}"
    );
    assert_eq!(status(&h, &task_id).await, TaskStatus::InputRequired);
}

/// Between an answer and the resumed segment's first event the run sends
/// nothing: its queue entry is ready (woken), then held by a worker. An idle
/// stream holds through both, and closes only once the run neither waits on
/// its client nor is going. (A store with no worker, so nothing claims.)
#[tokio::test]
async fn s2e_an_idle_stream_holds_while_its_run_is_woken_or_running() {
    use crate::a2a::service::waiting_on_client;
    use crate::a2a::{IdleCheck, IdleEnd};
    use distri_types::RunQueue;

    let store = distri_stores::InMemoryDurableStore::default();
    let orch = AgentOrchestratorBuilder::default()
        .with_store_config(test_store_config())
        .with_durable_runtime(DurableRuntime::new(
            Arc::new(store.clone()),
            Arc::new(store.clone()),
            Arc::new(distri_stores::InProcessWakeNotifier::new()),
            Arc::new(NoopResumeHook),
        ))
        .build()
        .await
        .unwrap();
    let task = uuid::Uuid::new_v4().to_string();
    let closed = IdleCheck::Close {
        reason: IdleEnd::Idle,
        parked: false,
    };

    store
        .put_inputs(&task, &distri_types::RunInputs::default())
        .await
        .unwrap();
    assert_eq!(
        waiting_on_client(&orch, &task).await,
        closed,
        "in the queue, not ready"
    );

    store.wake(&task, None).await.unwrap();
    assert_eq!(
        waiting_on_client(&orch, &task).await,
        IdleCheck::Hold,
        "woken"
    );

    let claim = store
        .claim_task(&task, "w1", std::time::Duration::from_secs(60))
        .await
        .unwrap()
        .expect("claimed");
    assert_eq!(
        waiting_on_client(&orch, &task).await,
        IdleCheck::Hold,
        "running"
    );

    store.finish(&claim).await.unwrap();
    assert_eq!(waiting_on_client(&orch, &task).await, closed, "finished");
}

/// T5678: an invalid `waits_on_person` on a client tool definition is
/// refused on the real request path with `Invalid metadata`.
#[tokio::test]
async fn an_invalid_waits_on_person_is_invalid_metadata() {
    let h = harness(
        ScriptedLlm::new(vec![final_answer("unused")]),
        Opts::default(),
    )
    .await;
    let mut req = request(
        "message/stream",
        &h.thread_id,
        None,
        json!([{ "kind": "text", "text": "pick" }]),
    );
    req.params["metadata"]["external_tools"][0]["waits_on_person"] = json!("sometimes");
    let err = match h
        .service
        .prepare_streaming_session(service_request(&h, req))
        .await
    {
        Ok(_) => panic!("an invalid waits_on_person was accepted"),
        Err(e) => e,
    };
    assert!(err.to_string().contains("Invalid metadata"), "{err}");
    assert!(
        err.to_string().contains("waits_on_person") || err.to_string().contains("sometimes"),
        "{err}"
    );

    // The valid value goes through.
    let mut req = request(
        "message/stream",
        &h.thread_id,
        None,
        json!([{ "kind": "text", "text": "pick" }]),
    );
    req.params["metadata"]["external_tools"][0]["waits_on_person"] = json!("approval");
    assert!(h
        .service
        .prepare_streaming_session(service_request(&h, req))
        .await
        .is_ok());
}

/// S5, S30: nobody answers before the deadline → the call expires, the agent
/// continues with a timed-out result; a late result is refused (409).
#[tokio::test]
async fn s5_deadline_expires_and_late_result_is_refused() {
    let h = harness(
        ScriptedLlm::new(vec![
            call("call_pick", "pick", json!({})),
            final_answer("gave up"),
        ]),
        Opts {
            timeout_secs: Some(1),
            ..Default::default()
        },
    )
    .await;
    let (task_id, _frames) = start(&h, "pick").await;
    wait_status(&h, &task_id, TaskStatus::InputRequired).await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let report = h
        .worker
        .as_ref()
        .unwrap()
        .tick(chrono::Utc::now())
        .await
        .unwrap();
    assert_eq!(report.expired, vec!["call_pick".to_string()]);
    wait_status(&h, &task_id, TaskStatus::Completed).await;
    let second = h.llm.seen(2);
    assert_valid_transcript(&second, &["call_pick"]);
    assert!(tool_result_text(&second, "call_pick").contains("timed out"));

    let late = h
        .orch
        .clone()
        .complete_tool_call("call_pick", pick_result("call_pick", "late"))
        .await;
    assert!(matches!(late, Err(CompleteToolError::Expired(_))));
    assert_eq!(late.unwrap_err().http_status(), 409);
}

/// S7, S31: the worker dies while a non-replay-safe inline tool runs; the
/// lease expires, another worker re-runs from the journal and the tool gets
/// `interrupted` instead of a second run.
#[tokio::test]
async fn s7_crashed_segment_interrupts_in_flight_tool() {
    let h = harness(
        ScriptedLlm::new(vec![
            call("call_hang", "hang", json!({})),
            final_answer("recovered"),
        ]),
        Opts::default(),
    )
    .await;
    let (task_id, _frames) = start(&h, "do it").await;
    wait_for("hang in flight", || async {
        h.store.get_state_sync(&task_id).is_some_and(|s| {
            s.pending_step
                .is_some_and(|p| p.in_flight.contains(&"call_hang".to_string()))
        })
    })
    .await;
    let old_lease = h.store.get_entry_sync(&task_id).unwrap().lease_id.unwrap();

    // Crash: the lease runs out; the reaper makes the task ready again.
    h.store
        .expire_lease_for_test(&task_id, chrono::Utc::now() - chrono::Duration::seconds(1));
    let report = h
        .worker
        .as_ref()
        .unwrap()
        .tick(chrono::Utc::now())
        .await
        .unwrap();
    assert_eq!(report.reaped, vec![task_id.clone()]);

    wait_status(&h, &task_id, TaskStatus::Completed).await;
    let second = h.llm.seen(2);
    assert_valid_transcript(&second, &["call_hang"]);
    assert!(tool_result_text(&second, "call_hang").contains("interrupted"));
    assert_eq!(h.store.get_entry_sync(&task_id).unwrap().attempts, 1);

    // S31: the zombie's fenced writes are refused.
    let zombie = distri_types::Claim {
        task_id: task_id.clone(),
        workspace_id: None,
        lease_id: old_lease,
        attempt: 0,
        worker: "dead".into(),
        lease_ms: 30_000,
    };
    use distri_types::RunQueue;
    assert!(!h
        .store
        .save_state(&zombie, &Default::default())
        .await
        .unwrap());
    assert!(!h.store.renew(&zombie).await.unwrap());
}

/// S32 (durable off): a multi-step run's next model request carries the
/// previous step's assistant tool call and its tool result, in order.
#[tokio::test]
async fn s32_non_durable_next_step_sees_the_tool_call_and_result() {
    let h = harness(
        ScriptedLlm::new(vec![
            call("call_echo", "echo", json!({})),
            final_answer("echo done"),
        ]),
        Opts {
            durable: false,
            ..Default::default()
        },
    )
    .await;
    let (task_id, _frames) = start(&h, "echo something").await;
    wait_status(&h, &task_id, TaskStatus::Completed).await;
    assert_eq!(h.llm.calls(), 2);
    let second = h.llm.seen(2);
    assert_valid_transcript(&second, &["call_echo"]);
    assert!(tool_result_text(&second, "call_echo").contains("echoed"));
}

/// S11: (durable off) a client call that times out at step 2+ leaves the
/// task InputRequired with its tool-call parts saved — not Completed.
#[tokio::test]
async fn s11_timed_out_step_stays_input_required() {
    let h = harness(
        ScriptedLlm::new(vec![
            call("call_echo", "echo", json!({})),
            call("call_pick", "pick", json!({})),
        ]),
        Opts {
            durable: false,
            timeout_secs: Some(1),
            ..Default::default()
        },
    )
    .await;
    let (task_id, _frames) = start(&h, "pick").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    wait_for("timed-out run to end", || async {
        count(&events(&h, &task_id).await, is_finished) == 1
    })
    .await;
    assert_eq!(status(&h, &task_id).await, TaskStatus::InputRequired);
    let entries = h
        .orch
        .stores
        .scratchpad_store
        .get_entries(&h.thread_id, &task_id, None)
        .await
        .unwrap();
    let has_pick_call = entries.iter().any(|e| match &e.entry_type {
        distri_types::ScratchpadEntryType::Execution(x) => x
            .execution_result
            .parts
            .iter()
            .any(|p| matches!(p, Part::ToolCall(c) if c.tool_call_id == "call_pick")),
        _ => false,
    });
    assert!(
        has_pick_call,
        "the timed-out step's tool-call parts are saved"
    );
}

/// S12: a planning error the loop retries emits no terminal event; the run
/// completes.
#[tokio::test]
async fn s12_retried_planning_error_does_not_end_the_stream() {
    let mut llm = ScriptedLlm::new(vec![final_answer("fine")]);
    // Call 1 fails; the mock's script continues at its own call 1.
    llm.fail_calls = vec![1];
    let h = harness(llm, Opts::default()).await;
    let (task_id, frames) = start(&h, "hi").await;
    wait_status(&h, &task_id, TaskStatus::Completed).await;
    let ev = events(&h, &task_id).await;
    assert_eq!(
        count(&ev, is_error),
        0,
        "no RunError for a retried planning error"
    );
    assert_eq!(count(&ev, is_finished), 1);
    wait_for("stream close", || async {
        frames
            .lock()
            .unwrap()
            .iter()
            .any(|f| f["stream"] == "closed")
    })
    .await;
    assert!(frames
        .lock()
        .unwrap()
        .iter()
        .any(|f| f.to_string().contains("fine")));
}

/// S13: canceling a parked task cancels its pending calls; it is not woken;
/// a late result is refused; open streams end with one CANCELLED.
#[tokio::test]
async fn s13_cancel_parked_task() {
    let h = harness(
        ScriptedLlm::new(vec![call("call_pick", "pick", json!({}))]),
        Opts::default(),
    )
    .await;
    let (task_id, frames) = start(&h, "pick").await;
    wait_status(&h, &task_id, TaskStatus::InputRequired).await;
    wait_for("park", || async {
        h.store
            .get_entry_sync(&task_id)
            .is_some_and(|e| e.waiting_on.is_some())
    })
    .await;
    h.orch.cancel_task(&task_id).await.unwrap();
    assert_eq!(status(&h, &task_id).await, TaskStatus::Canceled);
    use distri_types::PendingCallStore;
    assert_eq!(
        h.store.get("call_pick").await.unwrap().unwrap().status,
        PendingStatus::Canceled
    );
    assert!(h.store.get_entry_sync(&task_id).unwrap().ready_at.is_none());
    let late = h
        .orch
        .clone()
        .complete_tool_call("call_pick", pick_result("call_pick", "x"))
        .await;
    assert!(matches!(late, Err(CompleteToolError::Closed(_))));
    wait_for("stream close", || async {
        frames
            .lock()
            .unwrap()
            .iter()
            .any(|f| f["stream"] == "closed")
    })
    .await;
    assert_eq!(h.llm.calls(), 1, "a canceled task is not resumed");
}

/// S19 (B4): the call is completed before the segment parks; the park finds
/// it closed and the worker continues at once.
#[tokio::test]
async fn s19_completed_before_park_continues() {
    let h = harness(
        ScriptedLlm::new(vec![
            calls(&[("call_pick", "pick"), ("call_answer", "answer_pick")]),
            final_answer("done early"),
        ]),
        Opts::default(),
    )
    .await;
    let (task_id, _frames) = start(&h, "pick").await;
    wait_status(&h, &task_id, TaskStatus::Completed).await;
    let second = h.llm.seen(2);
    assert_valid_transcript(&second, &["call_pick", "call_answer"]);
    assert!(tool_result_text(&second, "call_pick").contains("early"));
    assert!(tool_result_text(&second, "call_answer").contains("answered"));
}

/// S21 (B3): the run parks on server A, resumes and finishes on server B
/// (same database and queue); the trailing final answer built from A's
/// first-segment context still comes out right — from the saved message.
#[tokio::test]
async fn s21_final_answer_after_resume_on_second_server() {
    let mut cfg = test_store_config();
    cfg.session.ephemeral = false;
    cfg.session.db_config = cfg.metadata.db_config.clone();
    let store = distri_stores::InMemoryDurableStore::new();
    let a = harness(
        ScriptedLlm::new(vec![call("call_pick", "pick", json!({}))]),
        Opts {
            store_config: Some(cfg.clone()),
            store: Some(store.clone()),
            ..Default::default()
        },
    )
    .await;
    let req = request(
        "message/stream",
        &a.thread_id,
        None,
        json!([{ "kind": "text", "text": "pick" }]),
    );
    let session = a
        .service
        .prepare_streaming_session(service_request(&a, req))
        .await
        .unwrap();
    let task_id = session.task_id.clone();
    let first_ctx = session.executor_context.clone();
    wait_status(&a, &task_id, TaskStatus::InputRequired).await;
    wait_for("park", || async {
        store
            .get_entry_sync(&task_id)
            .is_some_and(|e| e.waiting_on.is_some())
    })
    .await;

    let mut b = harness(
        ScriptedLlm::new(vec![final_answer("from server B")]),
        Opts {
            store_config: Some(cfg),
            store: Some(store.clone()),
            ..Default::default()
        },
    )
    .await;
    b.thread_id = a.thread_id.clone();
    b.orch
        .clone()
        .complete_tool_call("call_pick", pick_result("call_pick", "red"))
        .await
        .unwrap();
    wait_status(&b, &task_id, TaskStatus::Completed).await;
    assert_eq!(a.llm.calls(), 1);
    assert_eq!(b.llm.calls(), 1, "server B ran the second segment");

    let msg = crate::a2a::service::final_message(&first_ctx, a.orch.stores.task_store.as_ref())
        .await
        .expect("final answer");
    assert!(serde_json::to_string(&msg)
        .unwrap()
        .contains("from server B"));
    drop(session);
}

/// S22 (B1): a child waiting on input is settled, not Failed; the in-process
/// coordinator does not turn InputRequired into Completed.
#[tokio::test]
async fn s22_waiting_child_is_not_failed() {
    let h = harness(ScriptedLlm::new(vec![]), Opts::default()).await;
    let thread = h
        .orch
        .create_thread(distri_types::CreateThreadRequest {
            agent_id: AGENT.into(),
            title: None,
            thread_id: Some(h.thread_id.clone()),
            attributes: None,
            user_id: None,
            external_id: None,
            channel_id: None,
        })
        .await
        .unwrap();
    let child = uuid::Uuid::new_v4().to_string();
    h.orch
        .stores
        .task_store
        .create_task(
            distri_types::stores::CreateTaskInput::local(&thread.id)
                .with_id(&child)
                .with_status(TaskStatus::InputRequired),
        )
        .await
        .unwrap();
    h.orch.settle_detached_task(&child).await;
    assert_eq!(status(&h, &child).await, TaskStatus::InputRequired);
    h.orch.coordinator().complete_task(&child).await.unwrap();
    assert_eq!(status(&h, &child).await, TaskStatus::InputRequired);
}

/// S23 (B5): `message/send` returns input-required with the pending calls.
#[tokio::test]
async fn s23_message_send_returns_input_required() {
    let h = harness(
        ScriptedLlm::new(vec![call("call_pick", "pick", json!({}))]),
        Opts::default(),
    )
    .await;
    let req = request(
        "message/send",
        &h.thread_id,
        None,
        json!([{ "kind": "text", "text": "pick" }]),
    );
    let resp = match h.service.handle(service_request(&h, req)).await {
        Either::Right(r) => serde_json::to_value(r).unwrap(),
        Either::Left(_) => panic!("message/send answers with JSON"),
    };
    assert_eq!(resp["result"]["status"]["state"], "inputRequired", "{resp}");
    let pending = &resp["result"]["metadata"]["pending_calls"];
    assert_eq!(pending[0]["id"], "call_pick");
    assert_eq!(pending[0]["kind"], "client_tool");
    assert_eq!(pending[0]["request"]["tool_name"], "pick");
}

/// S26 (S4): an old client's `role:tool` message on a parked task completes
/// the pending call and follows the run; no second segment starts for it.
#[tokio::test]
async fn s26_tool_result_message_completes_parked_task() {
    let h = harness(
        ScriptedLlm::new(vec![
            call("call_pick", "pick", json!({})),
            final_answer("via message"),
        ]),
        Opts::default(),
    )
    .await;
    let (task_id, _frames) = start(&h, "pick").await;
    wait_status(&h, &task_id, TaskStatus::InputRequired).await;
    wait_for("park", || async {
        h.store
            .get_entry_sync(&task_id)
            .is_some_and(|e| e.waiting_on.is_some())
    })
    .await;
    let result = serde_json::to_value(pick_result("call_pick", "blue")).unwrap();
    let req = request(
        "message/stream",
        &h.thread_id,
        Some(&task_id),
        json!([{ "kind": "data", "data": { "part_type": "tool_result", "data": result } }]),
    );
    let session = h
        .service
        .prepare_streaming_session(service_request(&h, req))
        .await;
    let session = session.expect("attaches to the parked run");
    wait_status(&h, &task_id, TaskStatus::Completed).await;
    assert_eq!(h.llm.calls(), 2);
    assert!(tool_result_text(&h.llm.seen(2), "call_pick").contains("blue"));
    drop(session);
}

/// S27 (S3): duplicate → Ok/duplicate; conflict → 409; unknown → the legacy
/// "No pending external tool execution found" text.
#[tokio::test]
async fn s27_duplicate_conflict_and_not_found() {
    let h = harness(
        ScriptedLlm::new(vec![
            call("call_pick", "pick", json!({})),
            final_answer("ok"),
        ]),
        Opts::default(),
    )
    .await;
    let (task_id, _frames) = start(&h, "pick").await;
    wait_status(&h, &task_id, TaskStatus::InputRequired).await;
    let first = h
        .orch
        .clone()
        .complete_tool_call("call_pick", pick_result("call_pick", "a"))
        .await;
    assert_eq!(first.unwrap(), CompleteToolOutcome::Completed);
    let dup = h
        .orch
        .clone()
        .complete_tool_call("call_pick", pick_result("call_pick", "a"))
        .await;
    assert_eq!(dup.unwrap(), CompleteToolOutcome::Duplicate);
    let conflict = h
        .orch
        .clone()
        .complete_tool_call("call_pick", pick_result("call_pick", "b"))
        .await;
    let err = conflict.unwrap_err();
    assert!(matches!(err, CompleteToolError::Conflict(_)));
    assert_eq!(err.http_status(), 409);
    let missing = h
        .orch
        .clone()
        .complete_tool_call("nope", pick_result("nope", "a"))
        .await;
    let err = missing.unwrap_err();
    assert_eq!(err.http_status(), 404);
    assert!(err
        .to_string()
        .contains("No pending external tool execution found"));
    // The legacy entry point treats a duplicate as success.
    assert!(h
        .orch
        .clone()
        .complete_tool("call_pick", pick_result("call_pick", "a"))
        .await
        .is_ok());
    wait_status(&h, &task_id, TaskStatus::Completed).await;
}

/// S29 (S1): a deferred tool loaded in segment 1 is still loaded in segment 2.
#[tokio::test]
async fn s29_loaded_deferred_tool_survives_the_park() {
    let mut llm = ScriptedLlm::new(vec![
        call("call_pick", "pick", json!({})),
        final_answer("ok"),
    ]);
    let seen_loaded = Arc::new(Mutex::new(Vec::new()));
    let sink = seen_loaded.clone();
    llm.hook = Some(Box::new(move |n, ctx| {
        let ctx = ctx.clone();
        let sink = sink.clone();
        // Runs inside the LLM call; the context's locks are free here.
        futures::executor::block_on(async move {
            if n == 1 {
                ctx.mark_deferred_tools_loaded(["deferred_x".to_string()])
                    .await;
            } else {
                let mut loaded: Vec<String> =
                    ctx.get_loaded_deferred_tools().await.into_iter().collect();
                loaded.sort();
                sink.lock().unwrap().push(loaded);
            }
        });
    }));
    let h = harness(llm, Opts::default()).await;
    let (task_id, _frames) = start(&h, "pick").await;
    wait_status(&h, &task_id, TaskStatus::InputRequired).await;
    h.orch
        .clone()
        .complete_tool_call("call_pick", pick_result("call_pick", "x"))
        .await
        .unwrap();
    wait_status(&h, &task_id, TaskStatus::Completed).await;
    assert_eq!(
        seen_loaded.lock().unwrap().clone(),
        vec![vec!["deferred_x".to_string()]]
    );
}

/// Durable off: the agent card says nothing; durable on: the card lists the
/// durable-runs A2A extension in `capabilities.extensions` (no custom field).
#[tokio::test]
async fn agent_card_advertises_durable_runs() {
    let on = harness(ScriptedLlm::new(vec![]), Opts::default()).await;
    let card = on
        .service
        .agent_def_to_card(AGENT.into(), None)
        .await
        .unwrap();
    assert!(distri_types::card_supports_durable_runs(&card));
    let v = serde_json::to_value(&card).unwrap();
    assert!(v.get("durable_runs").is_none());
    let ext = v["capabilities"]["extensions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["uri"] == json!(distri_types::DURABLE_RUNS_EXTENSION_URI))
        .cloned()
        .expect("durable-runs extension");
    assert_eq!(ext["required"], json!(false));
    assert_eq!(
        ext["params"]["pending_calls"],
        json!("/v1/tasks/{task_id}/pending-calls")
    );
    assert_eq!(ext["params"]["events"], json!(["run_parked"]));
    let off = harness(
        ScriptedLlm::new(vec![]),
        Opts {
            durable: false,
            ..Default::default()
        },
    )
    .await;
    let card = off
        .service
        .agent_def_to_card(AGENT.into(), None)
        .await
        .unwrap();
    assert!(!distri_types::card_supports_durable_runs(&card));
    assert!(serde_json::to_value(&card)
        .unwrap()
        .get("durable_runs")
        .is_none());
}

/// A2: `ask_user` under durable runs: a `question` pending call with no
/// deadline and `allow_text` made explicit, listed by `waiting_calls`; the
/// answer resumes the run and the model sees it.
#[tokio::test]
async fn s40_ask_user_parks_as_a_question_and_the_answer_resumes() {
    let h = harness(
        ScriptedLlm::new(vec![
            call(
                "call_ask",
                "ask_user",
                json!({"question": "Which game for page 3?", "choices": ["quiz", "memory"]}),
            ),
            final_answer("memory it is"),
        ]),
        Opts::default(),
    )
    .await;
    let (task_id, _frames) = start(&h, "make a lesson").await;
    wait_status(&h, &task_id, TaskStatus::InputRequired).await;
    wait_for("park", || async {
        h.store
            .get_entry_sync(&task_id)
            .is_some_and(|e| e.waiting_on.is_some())
    })
    .await;

    let pending = h
        .orch
        .list_task_pending_calls(&task_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].kind, distri_types::PendingCallKind::Question);
    assert_eq!(pending[0].tool_name.as_deref(), Some("ask_user"));
    assert!(pending[0].deadline.is_none(), "a question does not expire");
    assert_eq!(pending[0].request["input"]["allow_text"], json!(true));
    assert_eq!(
        pending[0].request["input"]["choices"],
        json!(["quiz", "memory"])
    );

    let waiting = h.orch.waiting_calls(&task_id).await;
    assert_eq!(waiting.len(), 1, "waiting_calls lists the question");
    assert_eq!(waiting[0].tool_name, "ask_user");

    let answer = ToolResponse::from_parts(
        "call_ask".into(),
        "ask_user".into(),
        vec![Part::Data(json!({ "choice": "memory" }))],
    );
    let out = h
        .orch
        .clone()
        .complete_tool_call("call_ask", answer)
        .await
        .unwrap();
    assert_eq!(out, CompleteToolOutcome::Completed);
    wait_status(&h, &task_id, TaskStatus::Completed).await;
    let second = h.llm.seen(2);
    assert_valid_transcript(&second, &["call_ask"]);
    assert!(tool_result_text(&second, "call_ask").contains("memory"));
}

/// A2: `approval` parks as an `approval` pending call.
#[tokio::test]
async fn s41_approval_parks_as_an_approval() {
    let h = harness(
        ScriptedLlm::new(vec![
            call(
                "call_ok",
                "approval",
                json!({"summary": "Publish 4 lessons", "details": "unit 3"}),
            ),
            final_answer("published"),
        ]),
        Opts::default(),
    )
    .await;
    let (task_id, _frames) = start(&h, "publish").await;
    wait_status(&h, &task_id, TaskStatus::InputRequired).await;
    let pending = h
        .orch
        .list_task_pending_calls(&task_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].kind, distri_types::PendingCallKind::Approval);
    assert_eq!(pending[0].request["input"]["summary"], "Publish 4 lessons");
    // Any way of answering takes only a yes or a no (complete-tool, A2A text).
    let vague = ToolResponse::from_parts(
        "call_ok".into(),
        "approval".into(),
        vec![Part::Text("maybe later".into())],
    );
    let err = h
        .orch
        .clone()
        .complete_tool_call("call_ok", vague)
        .await
        .unwrap_err();
    assert!(matches!(err, CompleteToolError::Invalid(_)), "{err:?}");
    let answer = ToolResponse::from_parts(
        "call_ok".into(),
        "approval".into(),
        vec![Part::Data(json!({ "approved": true }))],
    );
    h.orch
        .clone()
        .complete_tool_call("call_ok", answer)
        .await
        .unwrap();
    wait_status(&h, &task_id, TaskStatus::Completed).await;
    assert!(tool_result_text(&h.llm.seen(2), "call_ok").contains("approved"));
}

/// A2: a bad question is answered with an error at once, never parked.
#[tokio::test]
async fn s42_empty_question_is_an_error_not_a_park() {
    let h = harness(
        ScriptedLlm::new(vec![
            call("call_ask", "ask_user", json!({"question": " "})),
            final_answer("fine"),
        ]),
        Opts::default(),
    )
    .await;
    let (task_id, _frames) = start(&h, "ask nothing").await;
    wait_status(&h, &task_id, TaskStatus::Completed).await;
    assert!(h
        .orch
        .list_task_pending_calls(&task_id)
        .await
        .unwrap()
        .unwrap()
        .is_empty());
    assert!(tool_result_text(&h.llm.seen(2), "call_ask").contains("non-empty"));
}

/// A2: a credential with no person behind it (the host's hook says so) cannot
/// answer a question or an approval: 403 `not_a_person`. A client tool's call
/// is not affected.
#[tokio::test]
async fn s44_only_a_person_answers() {
    let h = harness(
        ScriptedLlm::new(vec![call(
            "call_ok",
            "approval",
            json!({"summary": "Publish 4 lessons"}),
        )]),
        Opts {
            not_a_person: true,
            ..Default::default()
        },
    )
    .await;
    let (task_id, _frames) = start(&h, "publish").await;
    wait_status(&h, &task_id, TaskStatus::InputRequired).await;
    let yes = ToolResponse::from_parts(
        "call_ok".into(),
        "approval".into(),
        vec![Part::Data(json!({ "approved": true }))],
    );
    let err = h
        .orch
        .clone()
        .complete_tool_call("call_ok", yes)
        .await
        .unwrap_err();
    assert!(matches!(err, CompleteToolError::NotAPerson(_)), "{err:?}");
    assert_eq!((err.http_status(), err.status()), (403, "not_a_person"));
    let err = h
        .orch
        .clone()
        .answer_pending_call(
            "call_ok",
            &crate::durable::PendingAnswer {
                approved: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!((err.http_status(), err.status()), (403, "not_a_person"));
    let still = h
        .orch
        .list_task_pending_calls(&task_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(still.len(), 1, "the approval is still open");
    assert_eq!(status(&h, &task_id).await, TaskStatus::InputRequired);
}

/// A client tool's call is answered as before under the same host.
#[tokio::test]
async fn s45_client_tools_keep_their_rule() {
    let h = harness(
        ScriptedLlm::new(vec![
            call("call_pick", "pick", json!({"q": "colour"})),
            final_answer("teal"),
        ]),
        Opts {
            not_a_person: true,
            ..Default::default()
        },
    )
    .await;
    let (task_id, _frames) = start(&h, "pick a colour").await;
    wait_status(&h, &task_id, TaskStatus::InputRequired).await;
    h.orch
        .clone()
        .complete_tool_call("call_pick", pick_result("call_pick", "teal"))
        .await
        .unwrap();
    wait_status(&h, &task_id, TaskStatus::Completed).await;
}

/// A2: without durable runs `ask_user` is refused with a clear error.
#[tokio::test]
async fn s43_ask_user_is_refused_without_durable_runs() {
    let h = harness(
        ScriptedLlm::new(vec![
            call("call_ask", "ask_user", json!({"question": "Which game?"})),
            final_answer("went on"),
        ]),
        Opts {
            durable: false,
            ..Default::default()
        },
    )
    .await;
    let (task_id, _frames) = start(&h, "ask").await;
    wait_status(&h, &task_id, TaskStatus::Completed).await;
    // Look for the refusal in every call the model got, not only the 2nd:
    // this test failed about once in 20 full-suite runs and was never
    // caught again (240 runs), so on failure it prints every call it saw.
    let calls = h.llm.calls();
    let per_call: Vec<String> = (1..=calls)
        .map(|n| tool_result_text(&h.llm.seen(n), "call_ask"))
        .collect();
    let text = per_call
        .iter()
        .find(|t| !t.is_empty())
        .cloned()
        .unwrap_or_default();
    let context = || {
        let seen: Vec<Vec<Message>> = (1..=calls).map(|n| h.llm.seen(n)).collect();
        format!("{calls} LLM call(s); call_ask result per call: {per_call:?}; seen: {seen:?}")
    };
    assert!(text.contains("refused"), "{}", context());
    assert!(text.contains("DISTRI_DURABLE_RUNS"), "{}", context());
}

// Keep the unused-import lint quiet for helpers some scenarios skip.
// ── distri#241: Stop refuses in-flight results and late tool calls ──────────

/// Two servers on one database and one durable store: `a` runs the task,
/// `b` takes the cancel (as `POST /v1/tasks/{id}/cancel` landing on another
/// node). `a`'s first model call is in flight when `b` cancels: `a`'s
/// cancellation signal never fires, only the task's row says it is stopped.
async fn stopped_while_the_model_works(
    responses: Vec<LLMResponse>,
) -> (Harness, Harness, String, Arc<Mutex<Vec<serde_json::Value>>>) {
    let mut cfg = test_store_config();
    cfg.session.ephemeral = false;
    cfg.session.db_config = cfg.metadata.db_config.clone();
    let store = distri_stores::InMemoryDurableStore::new();
    let other: Arc<std::sync::OnceLock<Arc<AgentOrchestrator>>> = Default::default();
    let canceler = other.clone();
    let mut llm = ScriptedLlm::new(responses);
    llm.during = Some(Box::new(move |n, ctx: Arc<ExecutorContext>| {
        let canceler = canceler.clone();
        Box::pin(async move {
            if n == 1 {
                let b = canceler.get().expect("server b").clone();
                b.cancel_task(&ctx.task_id).await.expect("cancel on b");
            }
        })
    }));
    let b = harness(
        ScriptedLlm::new(vec![]),
        Opts {
            store_config: Some(cfg.clone()),
            store: Some(store.clone()),
            ..Default::default()
        },
    )
    .await;
    let _ = other.set(b.orch.clone());
    let a = harness(
        llm,
        Opts {
            store_config: Some(cfg),
            store: Some(store),
            ..Default::default()
        },
    )
    .await;
    let (task_id, frames) = start(&a, "go").await;
    run_ended_or_parked(&a, &task_id, &frames).await;
    (a, b, task_id, frames)
}

/// Until the run has ended (its stream closed) or parked, for at most 10 s:
/// the assertions that follow say what went wrong. Without the fix the run
/// can hang (its queue entry is gone with the cancel), and a red run then
/// fails on what landed (a call left pending, a stored step), not on a
/// timeout.
async fn run_ended_or_parked(
    h: &Harness,
    task_id: &str,
    frames: &Arc<Mutex<Vec<serde_json::Value>>>,
) {
    for _ in 0..1000 {
        let closed = frames
            .lock()
            .unwrap()
            .iter()
            .any(|f| f["stream"] == "closed");
        if closed || count(&events(h, task_id).await, is_parked) > 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// The task's stored step results (scratchpad `Execution` entries).
async fn stored_steps(h: &Harness, task_id: &str) -> usize {
    h.orch
        .stores
        .scratchpad_store
        .get_entries(&h.thread_id, task_id, None)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| {
            matches!(
                e.entry_type,
                distri_types::ScratchpadEntryType::Execution(_)
            )
        })
        .count()
}

/// distri#241 (1): a step in flight when the task is canceled stores
/// nothing and runs none of its tools: its model reply (a server tool call)
/// comes back after the cancel. The task stays Canceled, one CANCELLED end.
#[tokio::test]
async fn t241_in_flight_step_stores_no_result_after_cancel() {
    let (a, _b, task_id, _frames) =
        stopped_while_the_model_works(vec![call("call_echo", "echo", json!({}))]).await;

    assert_eq!(a.llm.calls(), 1);
    assert_eq!(status(&a, &task_id).await, TaskStatus::Canceled);
    assert_eq!(stored_steps(&a, &task_id).await, 0, "no step result stored");
    let ev = events(&a, &task_id).await;
    assert_eq!(
        count(&ev, |e| matches!(
            e,
            AgentEventType::ToolExecutionStart { .. }
        )),
        0,
        "the step's tool did not run"
    );
    assert_eq!(count(&ev, is_finished), 0, "a canceled run does not finish");
    assert_eq!(
        count(&ev, |e| matches!(
            e,
            AgentEventType::TurnAborted {
                stop_reason: distri_types::TurnStopReason::Cancelled,
                ..
            }
        )),
        1,
        "one TurnAborted end"
    );
    assert_eq!(count(&ev, is_error), 0, "canceled run must not emit RunError");
}

/// distri#241 (2): the step in flight when the task is canceled opens no
/// pending call: a client tool call it makes after the cancel is never
/// recorded, the run does not park, and a `complete-tool` for it is refused.
#[tokio::test]
async fn t241_no_pending_call_opened_after_cancel() {
    let (a, b, task_id, _frames) =
        stopped_while_the_model_works(vec![call("call_pick", "pick", json!({}))]).await;

    assert_eq!(status(&a, &task_id).await, TaskStatus::Canceled);
    use distri_types::PendingCallStore;
    assert!(
        a.store.get("call_pick").await.unwrap().is_none(),
        "no pending call opened after the cancel"
    );
    let ev = events(&a, &task_id).await;
    assert_eq!(count(&ev, is_parked), 0, "a canceled run does not park");
    assert_eq!(
        count(&ev, |e| matches!(e, AgentEventType::ToolCalls { .. })),
        0,
        "no client was told to run the call"
    );
    for orch in [&a.orch, &b.orch] {
        let late = orch
            .clone()
            .complete_tool_call("call_pick", pick_result("call_pick", "x"))
            .await;
        assert!(late.is_err(), "complete-tool refused, got {late:?}");
    }
    assert_eq!(status(&a, &task_id).await, TaskStatus::Canceled);
    assert_eq!(stored_steps(&a, &task_id).await, 0);
}

/// distri#241 (2): a pending call still `pending` on a canceled task (one
/// opened after `cancel_for_task` ran) is refused by `complete-tool`: 409
/// closed, the call is closed with the task, nothing is stored and the task
/// is not resumed.
#[tokio::test]
async fn t241_complete_tool_refused_for_a_call_of_a_canceled_task() {
    let h = harness(
        ScriptedLlm::new(vec![
            call("call_pick", "pick", json!({})),
            final_answer("should not run"),
        ]),
        Opts::default(),
    )
    .await;
    let (task_id, _frames) = start(&h, "pick").await;
    wait_status(&h, &task_id, TaskStatus::InputRequired).await;
    wait_for("park", || async {
        h.store
            .get_entry_sync(&task_id)
            .is_some_and(|e| e.waiting_on.is_some())
    })
    .await;
    let steps_before = stored_steps(&h, &task_id).await;
    // The row is canceled; the call was not closed with it (it was opened
    // after `cancel_for_task`).
    h.orch
        .stores
        .task_store
        .cancel_task_cascade(&task_id)
        .await
        .unwrap();
    use distri_types::PendingCallStore;
    assert_eq!(
        h.store.get("call_pick").await.unwrap().unwrap().status,
        PendingStatus::Pending
    );

    let late = h
        .orch
        .clone()
        .complete_tool_call("call_pick", pick_result("call_pick", "x"))
        .await;
    let err = late.unwrap_err();
    assert!(matches!(err, CompleteToolError::Closed(_)), "got {err:?}");
    assert_eq!(err.http_status(), 409);
    assert_eq!(
        h.store.get("call_pick").await.unwrap().unwrap().status,
        PendingStatus::Canceled,
        "the call is closed with its task"
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(h.llm.calls(), 1, "a canceled task is not resumed");
    assert_eq!(status(&h, &task_id).await, TaskStatus::Canceled);
    assert_eq!(stored_steps(&h, &task_id).await, steps_before);
}

/// distri#241 (2): `/answer` to a question of a canceled task is refused too.
#[tokio::test]
async fn t241_answer_refused_for_a_question_of_a_canceled_task() {
    let h = harness(
        ScriptedLlm::new(vec![
            call(
                "call_ask",
                "ask_user",
                json!({"question": "Which?", "choices": ["a", "b"]}),
            ),
            final_answer("should not run"),
        ]),
        Opts::default(),
    )
    .await;
    let (task_id, _frames) = start(&h, "ask").await;
    wait_status(&h, &task_id, TaskStatus::InputRequired).await;
    h.orch
        .stores
        .task_store
        .cancel_task_cascade(&task_id)
        .await
        .unwrap();
    let answer = crate::durable::PendingAnswer {
        choice: Some("a".into()),
        ..Default::default()
    };
    let late = h
        .orch
        .clone()
        .answer_pending_call("call_ask", &answer)
        .await;
    let err = late.unwrap_err();
    assert_eq!(err.http_status(), 409, "got {err:?}");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(h.llm.calls(), 1, "a canceled task is not resumed");
    assert_eq!(status(&h, &task_id).await, TaskStatus::Canceled);
}

/// distri#241 (2), durable runs off: the in-memory wait of a canceled task
/// takes no result either.
#[tokio::test]
async fn t241_complete_tool_refused_for_a_canceled_task_without_durable_runs() {
    let h = harness(
        ScriptedLlm::new(vec![
            call("call_pick", "pick", json!({})),
            final_answer("should not run"),
        ]),
        Opts {
            durable: false,
            ..Default::default()
        },
    )
    .await;
    let (task_id, _frames) = start(&h, "pick").await;
    use distri_types::stores::ExternalToolCallsStore as _;
    // The call is waited on in memory once it is registered (the task's
    // status write races the registration; it is not what is tested here).
    wait_for("the call to be registered", || async {
        h.orch
            .stores
            .external_tool_calls_store
            .pending_task_id("call_pick")
            .await
            .ok()
            .flatten()
            .is_some()
    })
    .await;
    h.orch
        .stores
        .task_store
        .cancel_task_cascade(&task_id)
        .await
        .unwrap();
    let late = h
        .orch
        .clone()
        .complete_tool_call("call_pick", pick_result("call_pick", "x"))
        .await;
    let err = late.unwrap_err();
    assert!(matches!(err, CompleteToolError::Closed(_)), "got {err:?}");
    assert_eq!(status(&h, &task_id).await, TaskStatus::Canceled);
}

/// A pending-call store whose first `create` is preceded by a cancel on
/// another server: the cancel's `cancel_for_task` runs before the call
/// exists (the race in distri#241 gap 2).
struct CancelBeforeCreate {
    inner: distri_stores::InMemoryDurableStore,
    canceler: Arc<std::sync::OnceLock<Arc<AgentOrchestrator>>>,
    fired: std::sync::atomic::AtomicBool,
}

use distri_types::PendingCallStore as _;

#[async_trait::async_trait]
impl distri_types::PendingCallStore for CancelBeforeCreate {
    async fn create(&self, call: distri_types::NewPendingCall) -> anyhow::Result<()> {
        if !self.fired.swap(true, std::sync::atomic::Ordering::SeqCst) {
            let b = self.canceler.get().expect("server b").clone();
            b.cancel_task(&call.task_id).await?;
        }
        self.inner.create(call).await
    }
    async fn complete(
        &self,
        id: &str,
        result: distri_types::CallResult,
        by: &str,
    ) -> anyhow::Result<distri_types::CompleteOutcome> {
        self.inner.complete(id, result, by).await
    }
    async fn close(
        &self,
        id: &str,
        status: PendingStatus,
        result: distri_types::CallResult,
    ) -> anyhow::Result<distri_types::CompleteOutcome> {
        self.inner.close(id, status, result).await
    }
    async fn get(&self, id: &str) -> anyhow::Result<Option<distri_types::PendingCall>> {
        self.inner.get(id).await
    }
    async fn list_pending(&self, task_id: &str) -> anyhow::Result<Vec<distri_types::PendingCall>> {
        self.inner.list_pending(task_id).await
    }
    async fn list_for_task(&self, task_id: &str) -> anyhow::Result<Vec<distri_types::PendingCall>> {
        self.inner.list_for_task(task_id).await
    }
    async fn list_pending_for_thread(
        &self,
        thread_id: &str,
    ) -> anyhow::Result<Vec<distri_types::PendingCall>> {
        self.inner.list_pending_for_thread(thread_id).await
    }
    async fn list_pending_in_tree(
        &self,
        root_task_id: &str,
        workspace_id: Option<&str>,
        max_depth: u32,
    ) -> anyhow::Result<Vec<distri_types::PendingCall>> {
        self.inner
            .list_pending_in_tree(root_task_id, workspace_id, max_depth)
            .await
    }
    async fn list_sub_agent_calls_to_reconcile(
        &self,
        limit: usize,
    ) -> anyhow::Result<Vec<distri_types::PendingCall>> {
        self.inner.list_sub_agent_calls_to_reconcile(limit).await
    }
    async fn expire_due(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<Vec<distri_types::PendingCall>> {
        self.inner.expire_due(now).await
    }
    async fn cancel_for_task(&self, task_id: &str) -> anyhow::Result<usize> {
        self.inner.cancel_for_task(task_id).await
    }
    async fn claim_client(
        &self,
        id: &str,
        instance: &str,
        lease: Duration,
    ) -> anyhow::Result<distri_types::ClientClaimOutcome> {
        self.inner.claim_client(id, instance, lease).await
    }
}

/// distri#241 (2), the race: the model has planned a client tool call and
/// the step is opening it when the task is canceled on another server, so
/// the cancel closes the task's calls before this one exists. The step
/// reads the task again after opening its calls: the call ends canceled, no
/// client is told to run it, the run does not park, and `complete-tool` is
/// refused.
#[tokio::test]
async fn t241_a_call_opened_while_the_cancel_runs_is_closed() {
    let mut cfg = test_store_config();
    cfg.session.ephemeral = false;
    cfg.session.db_config = cfg.metadata.db_config.clone();
    let store = distri_stores::InMemoryDurableStore::new();
    let canceler: Arc<std::sync::OnceLock<Arc<AgentOrchestrator>>> = Default::default();
    let b = harness(
        ScriptedLlm::new(vec![]),
        Opts {
            store_config: Some(cfg.clone()),
            store: Some(store.clone()),
            ..Default::default()
        },
    )
    .await;
    let _ = canceler.set(b.orch.clone());
    let a = harness(
        ScriptedLlm::new(vec![
            call("call_pick", "pick", json!({})),
            final_answer("should not run"),
        ]),
        Opts {
            store_config: Some(cfg),
            store: Some(store.clone()),
            pending_calls: Some(Arc::new(CancelBeforeCreate {
                inner: store.clone(),
                canceler,
                fired: Default::default(),
            })),
            ..Default::default()
        },
    )
    .await;
    let (task_id, frames) = start(&a, "pick").await;
    run_ended_or_parked(&a, &task_id, &frames).await;

    use distri_types::PendingCallStore;
    assert_eq!(
        store.get("call_pick").await.unwrap().expect("the call was opened").status,
        PendingStatus::Canceled,
        "the call opened after the cancel's cancel_for_task is closed"
    );
    assert_eq!(status(&a, &task_id).await, TaskStatus::Canceled);
    let ev = events(&a, &task_id).await;
    assert_eq!(count(&ev, is_parked), 0, "a canceled run does not park");
    assert_eq!(
        count(&ev, |e| matches!(e, AgentEventType::ToolCalls { .. })),
        0,
        "no client was told to run the call"
    );
    assert_eq!(
        count(&ev, |e| matches!(
            e,
            AgentEventType::TurnAborted {
                stop_reason: distri_types::TurnStopReason::Cancelled,
                ..
            }
        )),
        1
    );
    let late = a
        .orch
        .clone()
        .complete_tool_call("call_pick", pick_result("call_pick", "x"))
        .await;
    assert!(
        matches!(late, Err(CompleteToolError::Closed(_))),
        "complete-tool refused, got {late:?}"
    );
    assert_eq!(a.llm.calls(), 1);
    assert_eq!(stored_steps(&a, &task_id).await, 0);
}

#[allow(dead_code)]
fn _unused(_: AgentEvent) {}

// ── A2A 1.0: standard vs event-stream mode, activation ──────────────────────

const EVENT_STREAM: &str = "https://distri.dev/a2a/extensions/event-stream/v1";
const CLIENT_TOOLS: &str = "https://distri.dev/a2a/extensions/client-tools/v1";

/// A 1.0 request (`ROLE_USER`, field-presence parts), optionally activating
/// extensions through `Message.extensions`.
fn request_v1(
    method: &str,
    thread_id: &str,
    parts: serde_json::Value,
    message_extensions: &[&str],
    metadata: serde_json::Value,
) -> JsonRpcRequest {
    let mut message = json!({
        "messageId": uuid::Uuid::new_v4().to_string(),
        "role": "ROLE_USER",
        "parts": parts,
        "contextId": thread_id,
    });
    if !message_extensions.is_empty() {
        message["extensions"] = json!(message_extensions);
    }
    // The test agent declares `external = ["*"]`: always ship `pick`.
    let mut metadata = metadata;
    metadata["external_tools"] = json!([{
        "name": "pick", "description": "pick", "parameters": {"type": "object"}
    }]);
    serde_json::from_value(json!({
        "jsonrpc": "2.0", "id": "1", "method": method,
        "params": { "message": message, "metadata": metadata }
    }))
    .unwrap()
}

/// Run a streaming request to the end; the `result` of every frame.
async fn stream_all(h: &Harness, req: ServiceRequest) -> Vec<serde_json::Value> {
    let stream = match h.service.handle(req).await {
        Either::Left(s) => s,
        Either::Right(r) => panic!("expected a stream, got {r:?}"),
    };
    let frames: Vec<_> = tokio::time::timeout(Duration::from_secs(10), stream.collect::<Vec<_>>())
        .await
        .expect("stream ends");
    frames
        .into_iter()
        .map(|f| {
            let v: serde_json::Value = serde_json::from_str(&f.unwrap().data).unwrap();
            assert!(v.get("error").is_none(), "error frame: {v}");
            v["result"].clone()
        })
        .collect()
}

fn one_key(frame: &serde_json::Value) -> &str {
    let obj = frame.as_object().expect("object");
    assert_eq!(obj.len(), 1, "a StreamResponse has one field: {frame}");
    obj.keys().next().unwrap()
}

#[tokio::test]
async fn standard_mode_streams_plain_a2a() {
    let h = harness(
        ScriptedLlm::new(vec![
            call("c1", "echo", json!({})),
            final_answer("all done"),
        ]),
        Opts::default(),
    )
    .await;
    let req = request_v1(
        "SendStreamingMessage",
        &h.thread_id,
        json!([{ "text": "go" }]),
        &[],
        json!({}),
    );
    let frames = stream_all(&h, service_request(&h, req)).await;
    let kinds: Vec<&str> = frames.iter().map(one_key).collect();
    assert_eq!(kinds.first(), Some(&"task"), "{kinds:?}");
    assert_eq!(kinds.last(), Some(&"task"), "{kinds:?}");
    for f in &frames {
        if let Some(u) = f.get("statusUpdate") {
            assert!(u.get("metadata").is_none(), "no distri envelope: {u}");
            let ts = u["status"]["timestamp"].as_str().expect("timestamp");
            assert!(
                chrono::DateTime::parse_from_rfc3339(ts).is_ok(),
                "ISO: {ts}"
            );
            assert!(u["status"]["state"]
                .as_str()
                .unwrap()
                .starts_with("TASK_STATE_"));
        }
    }
    let terminal = frames
        .iter()
        .rev()
        .find_map(|f| f.get("statusUpdate"))
        .expect("terminal status");
    assert_eq!(
        terminal["status"]["state"], "TASK_STATE_COMPLETED",
        "{terminal}"
    );
    assert_eq!(
        terminal["status"]["message"]["parts"][0]["text"],
        "all done"
    );
    assert_eq!(terminal["status"]["message"]["role"], "ROLE_AGENT");
    let task = &frames.last().unwrap()["task"];
    assert_eq!(task["status"]["state"], "TASK_STATE_COMPLETED");
}

#[tokio::test]
async fn event_stream_activated_by_header_carries_envelopes() {
    let h = harness(
        ScriptedLlm::new(vec![call("c1", "echo", json!({})), final_answer("done")]),
        Opts::default(),
    )
    .await;
    let req = request_v1(
        "SendStreamingMessage",
        &h.thread_id,
        json!([{ "text": "go" }]),
        &[],
        json!({}),
    );
    let mut sr = service_request(&h, req);
    sr.extensions = vec![format!("{EVENT_STREAM}, {CLIENT_TOOLS}")]
        .iter()
        .flat_map(|v| distri_a2a::parse_extensions_header([v.as_str()]))
        .collect();
    let frames = stream_all(&h, sr).await;
    let envelopes: Vec<&serde_json::Value> = frames
        .iter()
        .filter_map(|f| f.get("statusUpdate"))
        .map(|u| u.get("metadata").expect("envelope on every status update"))
        .collect();
    let types: Vec<&str> = envelopes
        .iter()
        .filter_map(|m| m["type"].as_str())
        .collect();
    assert!(types.contains(&"run_started"), "{types:?}");
    assert!(
        types.contains(&"tool_calls"),
        "client-tools active: {types:?}"
    );
    let finished = envelopes
        .iter()
        .find(|m| m["type"] == "run_finished")
        .expect("run_finished");
    assert_eq!(finished["final"], true, "final on the root's end");
    assert!(finished["step_id"].is_string(), "step_id set: {finished}");
    assert_eq!(
        one_key(frames.last().unwrap()),
        "message",
        "trailing answer"
    );
}

#[tokio::test]
async fn event_stream_activated_by_message_extensions() {
    let h = harness(
        ScriptedLlm::new(vec![final_answer("done")]),
        Opts::default(),
    )
    .await;
    let req = request_v1(
        "SendStreamingMessage",
        &h.thread_id,
        json!([{ "text": "go" }]),
        &[EVENT_STREAM],
        json!({}),
    );
    let frames = stream_all(&h, service_request(&h, req)).await;
    let updates: Vec<_> = frames
        .iter()
        .filter_map(|f| f.get("statusUpdate"))
        .collect();
    assert!(!updates.is_empty());
    assert!(updates.iter().all(|u| u["metadata"]["type"].is_string()));
    // tool_calls belong to client-tools, not activated: no envelope for them.
    assert!(!updates
        .iter()
        .any(|u| u["metadata"]["type"] == "tool_calls"));
}

#[tokio::test]
async fn standard_mode_park_is_input_required_with_the_call() {
    let h = harness(
        ScriptedLlm::new(vec![call("call_pick", "pick", json!({}))]),
        Opts::default(),
    )
    .await;
    // Client-tools metadata without activating client-tools: deprecated,
    // still honoured.
    let req = request_v1(
        "SendStreamingMessage",
        &h.thread_id,
        json!([{ "text": "pick" }]),
        &[],
        json!({ "external_tools": [{
            "name": "pick", "description": "pick", "parameters": {"type": "object"}
        }] }),
    );
    let frames = stream_all(&h, service_request(&h, req)).await;
    let task = &frames.last().unwrap()["task"];
    assert_eq!(
        task["status"]["state"], "TASK_STATE_INPUT_REQUIRED",
        "{frames:#?}"
    );
    let parts = task["status"]["message"]["parts"].as_array().unwrap();
    let call = parts
        .iter()
        .find(|p| p["metadata"]["distri/part_type"] == "tool_call")
        .expect("the pending call as a DataPart");
    assert_eq!(call["data"]["tool_call_id"], "call_pick");
}

#[tokio::test]
async fn send_message_v1_accepts_a_plain_data_part() {
    let h = harness(
        ScriptedLlm::new(vec![final_answer("got it")]),
        Opts::default(),
    )
    .await;
    let req = request_v1(
        "SendMessage",
        &h.thread_id,
        json!([{ "text": "here" }, { "data": { "city": "Paris" } }]),
        &[],
        json!({}),
    );
    let resp = match h.service.handle(service_request(&h, req)).await {
        Either::Right(r) => serde_json::to_value(r).unwrap(),
        Either::Left(_) => panic!("SendMessage answers with JSON"),
    };
    assert!(resp.get("error").is_none(), "{resp}");
    let task = &resp["result"]["task"];
    assert_eq!(task["status"]["state"], "TASK_STATE_COMPLETED", "{resp}");
    assert_eq!(task["status"]["message"]["parts"][0]["text"], "got it");
    assert!(task["metadata"].get("pending_calls").is_none());
}

#[tokio::test]
async fn v1_send_message_hides_pending_calls_unless_durable_runs_is_active() {
    let h = harness(
        ScriptedLlm::new(vec![call("call_pick", "pick", json!({}))]),
        Opts::default(),
    )
    .await;
    let req = request_v1(
        "SendMessage",
        &h.thread_id,
        json!([{ "text": "pick" }]),
        &[
            CLIENT_TOOLS,
            "https://distri.dev/a2a/extensions/durable-runs/v1",
        ],
        json!({ "external_tools": [{
            "name": "pick", "description": "pick", "parameters": {"type": "object"}
        }] }),
    );
    let resp = match h.service.handle(service_request(&h, req)).await {
        Either::Right(r) => serde_json::to_value(r).unwrap(),
        Either::Left(_) => panic!("JSON"),
    };
    let task = &resp["result"]["task"];
    assert_eq!(
        task["status"]["state"], "TASK_STATE_INPUT_REQUIRED",
        "{resp}"
    );
    assert_eq!(task["metadata"]["pending_calls"][0]["id"], "call_pick");
}

#[tokio::test]
async fn get_list_and_cancel_tasks_v1() {
    let h = harness(ScriptedLlm::new(vec![final_answer("ok")]), Opts::default()).await;
    let req = request_v1(
        "SendMessage",
        &h.thread_id,
        json!([{ "text": "hi" }]),
        &[],
        json!({}),
    );
    let resp = match h.service.handle(service_request(&h, req)).await {
        Either::Right(r) => serde_json::to_value(r).unwrap(),
        Either::Left(_) => panic!("JSON"),
    };
    let task_id = resp["result"]["task"]["id"].as_str().unwrap().to_string();
    let call = |method: &str, params: serde_json::Value| {
        serde_json::from_value::<JsonRpcRequest>(
            json!({"jsonrpc":"2.0","id":"1","method":method,"params":params}),
        )
        .unwrap()
    };
    let rpc = |req| async {
        match h.service.handle(service_request(&h, req)).await {
            Either::Right(r) => serde_json::to_value(r).unwrap(),
            Either::Left(_) => panic!("JSON"),
        }
    };
    let got = rpc(call(
        "GetTask",
        json!({ "id": task_id, "historyLength": 10 }),
    ))
    .await;
    assert_eq!(got["result"]["id"], task_id.as_str());
    assert_eq!(got["result"]["status"]["message"]["parts"][0]["text"], "ok");
    assert!(got["result"]["history"]
        .as_array()
        .is_some_and(|h| !h.is_empty()));
    let listed = rpc(call("ListTasks", json!({ "contextId": h.thread_id }))).await;
    assert!(listed["result"]["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["id"] == task_id.as_str()));
    assert_eq!(listed["result"]["totalSize"], 1);
    let cancel = rpc(call("CancelTask", json!({ "id": task_id }))).await;
    assert_eq!(
        cancel["error"]["code"], -32002,
        "a completed task is not cancelable"
    );
    let missing = rpc(call("GetTask", json!({ "id": "nope" }))).await;
    assert_eq!(missing["error"]["code"], -32001);
}

#[tokio::test]
async fn legacy_method_names_get_0x_shapes() {
    let h = harness(
        ScriptedLlm::new(vec![final_answer("done")]),
        Opts::default(),
    )
    .await;
    let req = request(
        "message/stream",
        &h.thread_id,
        None,
        json!([{ "kind": "text", "text": "go" }]),
    );
    let frames = stream_all(&h, service_request(&h, req)).await;
    assert!(frames.iter().all(|f| f["kind"].is_string()), "{frames:#?}");
    let fin = frames
        .iter()
        .find(|f| f["kind"] == "status-update" && f["final"] == true)
        .expect("0.x final frame");
    assert_eq!(fin["metadata"]["type"], "run_finished");
    assert_eq!(frames.last().unwrap()["kind"], "message");
}

#[tokio::test]
async fn send_message_return_immediately_does_not_wait() {
    let h = harness(
        ScriptedLlm::new(vec![call("c1", "hang", json!({}))]),
        Opts::default(),
    )
    .await;
    let mut req = request_v1(
        "SendMessage",
        &h.thread_id,
        json!([{ "text": "go" }]),
        &[],
        json!({}),
    );
    req.params["configuration"] = json!({ "returnImmediately": true });
    let resp = tokio::time::timeout(
        Duration::from_secs(5),
        h.service.handle(service_request(&h, req)),
    )
    .await
    .expect("returns without waiting for the (hanging) run");
    let resp = match resp {
        Either::Right(r) => serde_json::to_value(r).unwrap(),
        Either::Left(_) => panic!("JSON"),
    };
    let state = resp["result"]["task"]["status"]["state"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        state == "TASK_STATE_SUBMITTED" || state == "TASK_STATE_WORKING",
        "{resp}"
    );
}

// ── G1: distri/created_at ───────────────────────────────────────────────────

const CREATED_AT: &str = "distri/created_at";

fn has_created_at(v: &serde_json::Value) -> bool {
    v.to_string().contains(CREATED_AT)
}

fn assert_iso_ms(v: &serde_json::Value) {
    let at = v
        .as_str()
        .unwrap_or_else(|| panic!("created_at string: {v}"));
    assert!(at.ends_with('Z'), "{at}");
    assert_eq!(
        at.len(),
        "2026-11-20T12:00:00.000Z".len(),
        "ms precision: {at}"
    );
    assert!(chrono::DateTime::parse_from_rfc3339(at).is_ok(), "{at}");
}

fn with_header(mut sr: ServiceRequest, uris: &[&str]) -> ServiceRequest {
    sr.extensions = distri_a2a::parse_extensions_header([uris.join(", ").as_str()]);
    sr
}

async fn rpc(h: &Harness, sr: ServiceRequest) -> serde_json::Value {
    match h.service.handle(sr).await {
        Either::Right(r) => serde_json::to_value(r).unwrap(),
        Either::Left(_) => panic!("expected a JSON answer"),
    }
}

fn plain_call(method: &str, params: serde_json::Value) -> JsonRpcRequest {
    serde_json::from_value(json!({"jsonrpc":"2.0","id":"1","method":method,"params":params}))
        .unwrap()
}

#[tokio::test]
async fn g1_created_at_only_with_event_stream_and_always_on_thread_messages() {
    let h = harness(
        ScriptedLlm::new(vec![final_answer("one"), final_answer("two")]),
        Opts::default(),
    )
    .await;
    // Standard mode: no stamp anywhere.
    let req = request_v1(
        "SendStreamingMessage",
        &h.thread_id,
        json!([{ "text": "go" }]),
        &[],
        json!({}),
    );
    let frames = stream_all(&h, service_request(&h, req)).await;
    assert!(
        !frames.iter().any(has_created_at),
        "standard frames carry no created_at: {frames:#?}"
    );
    let task_id = frames.last().unwrap()["task"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    // Event-stream: the trailing message is stamped.
    let req = request_v1(
        "SendStreamingMessage",
        &h.thread_id,
        json!([{ "text": "again" }]),
        &[],
        json!({}),
    );
    let frames = stream_all(&h, with_header(service_request(&h, req), &[EVENT_STREAM])).await;
    let trailing = frames.last().unwrap();
    assert_eq!(one_key(trailing), "message");
    assert_iso_ms(&trailing["message"]["metadata"][CREATED_AT]);

    // GetTask history: stamped with event-stream, not without.
    let params = json!({ "id": task_id, "historyLength": 10 });
    let plain = rpc(
        &h,
        service_request(&h, plain_call("GetTask", params.clone())),
    )
    .await;
    assert!(!plain["result"]["history"].as_array().unwrap().is_empty());
    assert!(!has_created_at(&plain), "{plain}");
    let stamped = rpc(
        &h,
        with_header(
            service_request(&h, plain_call("GetTask", params)),
            &[EVENT_STREAM],
        ),
    )
    .await;
    for m in stamped["result"]["history"].as_array().unwrap() {
        assert_iso_ms(&m["metadata"][CREATED_AT]);
    }
    assert_iso_ms(&stamped["result"]["status"]["message"]["metadata"][CREATED_AT]);
    // ListTasks under event-stream has no messages to stamp but still works.
    let listed = rpc(
        &h,
        with_header(
            service_request(
                &h,
                plain_call("ListTasks", json!({ "contextId": h.thread_id })),
            ),
            &[EVENT_STREAM],
        ),
    )
    .await;
    assert_eq!(listed["result"]["totalSize"], 2);

    // distri's own thread history: always stamped.
    let history = crate::a2a::messages::get_a2a_messages(
        h.orch.stores.task_store.clone(),
        &h.thread_id,
        None,
    )
    .await
    .unwrap();
    let messages: Vec<_> = history.iter().filter_map(|f| f.get("message")).collect();
    assert!(!messages.is_empty());
    for m in messages {
        assert_iso_ms(&m["metadata"][CREATED_AT]);
    }
}

// ── G2: answering input-required with a message on the task ─────────────────

/// Start a run with a blocking standard `SendMessage`; it returns
/// input-required. Returns the task.
async fn send_until_input_required(h: &Harness) -> serde_json::Value {
    let req = request_v1(
        "SendMessage",
        &h.thread_id,
        json!([{ "text": "pick" }]),
        &[],
        json!({}),
    );
    let resp = tokio::time::timeout(Duration::from_secs(10), rpc(h, service_request(h, req)))
        .await
        .expect("blocking SendMessage returns at the park");
    let task = resp["result"]["task"].clone();
    assert_eq!(
        task["status"]["state"], "TASK_STATE_INPUT_REQUIRED",
        "{resp}"
    );
    task
}

/// A message on `task_id` with `parts`.
fn answer_req(
    h: &Harness,
    method: &str,
    task_id: &str,
    parts: serde_json::Value,
) -> ServiceRequest {
    let mut req = request_v1(method, &h.thread_id, parts, &[], json!({}));
    req.params["message"]["taskId"] = json!(task_id);
    service_request(h, req)
}

fn tool_call_parts(message: &serde_json::Value) -> Vec<serde_json::Value> {
    message["parts"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["metadata"]["distri/part_type"] == "tool_call")
        .map(|p| p["data"].clone())
        .collect()
}

#[tokio::test]
async fn g2_tagged_data_part_answers_durable() {
    let h = harness(
        ScriptedLlm::new(vec![
            call("call_pick", "pick", json!({ "q": "colour" })),
            final_answer("you picked teal"),
        ]),
        Opts::default(),
    )
    .await;
    let task = send_until_input_required(&h).await;
    let task_id = task["id"].as_str().unwrap();
    let calls = tool_call_parts(&task["status"]["message"]);
    assert_eq!(
        calls,
        vec![
            json!({ "tool_call_id": "call_pick", "tool_name": "pick", "input": { "q": "colour" } })
        ]
    );
    let resp = rpc(
        &h,
        answer_req(
            &h,
            "SendMessage",
            task_id,
            json!([{
                "data": { "tool_call_id": "call_pick", "tool_name": "pick", "result": { "picked": "teal" } },
                "metadata": { "distri/part_type": "tool_result" }
            }]),
        ),
    )
    .await;
    let done = &resp["result"]["task"];
    assert_eq!(done["status"]["state"], "TASK_STATE_COMPLETED", "{resp}");
    assert_eq!(
        done["status"]["message"]["parts"][0]["text"],
        "you picked teal"
    );
    assert_eq!(h.llm.calls(), 2);
    assert!(tool_result_text(&h.llm.seen(2), "call_pick").contains("teal"));
}

async fn plain_data_part_answers(durable: bool) {
    let h = harness(
        ScriptedLlm::new(vec![
            call("call_pick", "pick", json!({})),
            final_answer("blue it is"),
        ]),
        Opts {
            durable,
            ..Default::default()
        },
    )
    .await;
    let task = send_until_input_required(&h).await;
    let task_id = task["id"].as_str().unwrap();
    let resp = rpc(
        &h,
        answer_req(
            &h,
            "SendMessage",
            task_id,
            json!([{ "data": { "tool_call_id": "call_pick", "result": "blue" } }]),
        ),
    )
    .await;
    assert_eq!(
        resp["result"]["task"]["status"]["state"], "TASK_STATE_COMPLETED",
        "{resp}"
    );
    assert!(tool_result_text(&h.llm.seen(2), "call_pick").contains("blue"));
}

#[tokio::test]
async fn g2_plain_data_part_answers_durable() {
    plain_data_part_answers(true).await;
}

#[tokio::test]
async fn g2_plain_data_part_answers_non_durable() {
    plain_data_part_answers(false).await;
}

/// Text with one call pending answers it with `{"text": …}`; the streaming
/// answer streams the rest of the task to completion.
async fn text_answer_streams_to_completion(durable: bool) {
    let h = harness(
        ScriptedLlm::new(vec![
            call("call_pick", "pick", json!({})),
            final_answer("teal noted"),
        ]),
        Opts {
            durable,
            ..Default::default()
        },
    )
    .await;
    let task = send_until_input_required(&h).await;
    let task_id = task["id"].as_str().unwrap();
    let frames = stream_all(
        &h,
        answer_req(
            &h,
            "SendStreamingMessage",
            task_id,
            json!([{ "text": "teal" }]),
        ),
    )
    .await;
    let first = &frames.first().unwrap()["task"];
    assert_eq!(first["id"], task_id);
    assert_eq!(
        first["status"]["state"], "TASK_STATE_WORKING",
        "{frames:#?}"
    );
    let last = &frames.last().unwrap()["task"];
    assert_eq!(
        last["status"]["state"], "TASK_STATE_COMPLETED",
        "{frames:#?}"
    );
    assert_eq!(last["status"]["message"]["parts"][0]["text"], "teal noted");
    let seen = tool_result_text(&h.llm.seen(2), "call_pick");
    assert!(seen.contains("\"text\"") && seen.contains("teal"), "{seen}");
}

#[tokio::test]
async fn g2_text_answer_streams_to_completion_durable() {
    text_answer_streams_to_completion(true).await;
}

#[tokio::test]
async fn g2_text_answer_streams_to_completion_non_durable() {
    text_answer_streams_to_completion(false).await;
}

async fn text_with_two_pending_is_refused(durable: bool) {
    let h = harness(
        ScriptedLlm::new(vec![
            calls(&[("call_a", "pick"), ("call_b", "pick")]),
            final_answer("both"),
        ]),
        Opts {
            durable,
            ..Default::default()
        },
    )
    .await;
    let task = send_until_input_required(&h).await;
    let task_id = task["id"].as_str().unwrap();
    // The input-required message lists every pending call.
    let ids: Vec<_> = tool_call_parts(&task["status"]["message"])
        .iter()
        .map(|c| c["tool_call_id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(ids, vec!["call_a", "call_b"]);
    let resp = rpc(
        &h,
        answer_req(&h, "SendMessage", task_id, json!([{ "text": "teal" }])),
    )
    .await;
    assert_eq!(resp["error"]["code"], -32602, "{resp}");
    let pending = resp["error"]["data"]["pending"].as_array().unwrap();
    assert_eq!(pending.len(), 2, "{resp}");
    assert_eq!(pending[0]["tool_call_id"], "call_a");
    assert_eq!(pending[0]["tool_name"], "pick");
    // GetTask shows both calls too.
    let got = rpc(
        &h,
        service_request(&h, plain_call("GetTask", json!({ "id": task_id }))),
    )
    .await;
    assert_eq!(
        tool_call_parts(&got["result"]["status"]["message"]).len(),
        2
    );
    // Answering both with DataParts completes the run.
    let resp = rpc(
        &h,
        answer_req(
            &h,
            "SendMessage",
            task_id,
            json!([
                { "data": { "tool_call_id": "call_a", "result": "x" } },
                { "data": { "tool_call_id": "call_b", "result": "y" } }
            ]),
        ),
    )
    .await;
    assert_eq!(
        resp["result"]["task"]["status"]["state"], "TASK_STATE_COMPLETED",
        "{resp}"
    );
}

#[tokio::test]
async fn g2_text_with_two_pending_is_refused_durable() {
    text_with_two_pending_is_refused(true).await;
}

#[tokio::test]
async fn g2_text_with_two_pending_is_refused_non_durable() {
    text_with_two_pending_is_refused(false).await;
}

#[tokio::test]
async fn g2_duplicate_answer_is_ok() {
    let h = harness(
        ScriptedLlm::new(vec![
            call("call_pick", "pick", json!({})),
            final_answer("done"),
        ]),
        Opts::default(),
    )
    .await;
    let task = send_until_input_required(&h).await;
    let task_id = task["id"].as_str().unwrap();
    let answer = json!([{ "data": { "tool_call_id": "call_pick", "result": "red" } }]);
    let first = rpc(&h, answer_req(&h, "SendMessage", task_id, answer.clone())).await;
    assert_eq!(
        first["result"]["task"]["status"]["state"], "TASK_STATE_COMPLETED",
        "{first}"
    );
    let again = tokio::time::timeout(
        Duration::from_secs(5),
        rpc(&h, answer_req(&h, "SendMessage", task_id, answer)),
    )
    .await
    .expect("a duplicate to a finished task returns at once");
    assert!(again.get("error").is_none(), "duplicate is ok: {again}");
    assert_eq!(
        again["result"]["task"]["status"]["state"],
        "TASK_STATE_COMPLETED"
    );
    // A different answer now conflicts.
    let conflict = rpc(
        &h,
        answer_req(
            &h,
            "SendMessage",
            task_id,
            json!([{ "data": { "tool_call_id": "call_pick", "result": "green" } }]),
        ),
    )
    .await;
    assert_eq!(conflict["error"]["code"], -32602, "{conflict}");
    assert_eq!(
        conflict["error"]["data"],
        json!({ "tool_call_id": "call_pick", "status": "conflict" })
    );
    assert_eq!(h.llm.calls(), 2, "no extra turn");
}

#[tokio::test]
async fn g2_expired_answer_is_refused() {
    let h = harness(
        ScriptedLlm::new(vec![
            call("call_pick", "pick", json!({})),
            final_answer("gave up"),
        ]),
        Opts {
            timeout_secs: Some(1),
            ..Default::default()
        },
    )
    .await;
    let (task_id, _frames) = start(&h, "pick").await;
    wait_status(&h, &task_id, TaskStatus::InputRequired).await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    h.worker
        .as_ref()
        .unwrap()
        .tick(chrono::Utc::now())
        .await
        .unwrap();
    wait_status(&h, &task_id, TaskStatus::Completed).await;
    let resp = rpc(
        &h,
        answer_req(
            &h,
            "SendMessage",
            &task_id,
            json!([{ "data": { "tool_call_id": "call_pick", "result": "late" } }]),
        ),
    )
    .await;
    assert_eq!(resp["error"]["code"], -32602, "{resp}");
    assert_eq!(
        resp["error"]["data"],
        json!({ "tool_call_id": "call_pick", "status": "expired" })
    );
    assert_eq!(h.llm.calls(), 2, "the late answer started nothing");
}

/// The official-client case: a plain A2A client (no client-tools, no tools
/// of its own) talks to an agent that declares the external tool `pick`.
/// The call parks the task, listed in the input-required message, and a
/// text message on the task answers it.
async fn plain_client_answers_a_declared_client_tool(durable: bool) {
    let h = harness(
        ScriptedLlm::new(vec![
            call("call_pick", "pick", json!({ "q": "colour" })),
            final_answer("teal it is"),
        ]),
        Opts {
            durable,
            ..Default::default()
        },
    )
    .await;
    let md = "---\nname = \"plain_agent\"\ndescription = \"declares pick\"\nmax_iterations = 5\ntool_format = \"provider\"\n\
              [model_settings]\nmodel = \"gpt-4.1-mini\"\n[tools]\nexternal = [\"pick\"]\n---\nAsk.\n";
    let def = parse_agent_markdown_content(md).await.unwrap();
    h.orch
        .stores
        .agent_store
        .register(AgentConfig::StandardAgent(def))
        .await
        .unwrap();
    let plain = |method: &str, task: Option<&str>, text: &str| {
        let mut message = json!({
            "messageId": uuid::Uuid::new_v4().to_string(),
            "role": "ROLE_USER",
            "parts": [{ "text": text }],
        });
        if let Some(t) = task {
            message["taskId"] = json!(t);
        }
        let req: JsonRpcRequest = serde_json::from_value(json!({
            "jsonrpc": "2.0", "id": "1", "method": method, "params": { "message": message }
        }))
        .unwrap();
        let mut sr = service_request(&h, req);
        sr.agent_id = "plain_agent".into();
        sr
    };
    let resp = rpc(&h, plain("SendMessage", None, "pick a colour")).await;
    let task = &resp["result"]["task"];
    assert_eq!(
        task["status"]["state"], "TASK_STATE_INPUT_REQUIRED",
        "{resp}"
    );
    let calls = tool_call_parts(&task["status"]["message"]);
    assert_eq!(calls[0]["tool_name"], "pick", "{resp}");
    let task_id = task["id"].as_str().unwrap().to_string();
    let resp = rpc(&h, plain("SendMessage", Some(&task_id), "teal")).await;
    assert_eq!(
        resp["result"]["task"]["status"]["state"], "TASK_STATE_COMPLETED",
        "{resp}"
    );
    assert_eq!(
        resp["result"]["task"]["status"]["message"]["parts"][0]["text"],
        "teal it is"
    );
}

#[tokio::test]
async fn g2_plain_client_answers_a_declared_client_tool_durable() {
    plain_client_answers_a_declared_client_tool(true).await;
}

#[tokio::test]
async fn g2_plain_client_answers_a_declared_client_tool_non_durable() {
    plain_client_answers_a_declared_client_tool(false).await;
}

/// T7314: a run belongs to whoever started it. Two other members continue the same run with a
/// message through A2A, one after the other (it waits on nothing, so the message is a resume,
/// not an answer). Each resumed segment runs as the starter; the stored
/// principal stays the starter's; and what u-2 sends to reshape the run (an override, a prompt
/// value, a reply channel) reaches neither its own segment nor the next.
#[tokio::test]
async fn s33_resumes_by_other_members_keep_the_starters_principal() {
    let h = harness(
        ScriptedLlm::new(vec![
            final_answer("one"),
            final_answer("two"),
            final_answer("three"),
        ]),
        Opts::default(),
    )
    .await;
    let runtime = h.orch.durable.clone().expect("durable runs are on");
    let principal = |task_id: String| {
        let runtime = runtime.clone();
        async move {
            runtime
                .run_queue
                .get_inputs(&task_id)
                .await
                .unwrap()
                .expect("inputs stored")
                .principal
                .user_id
        }
    };
    let finished = |task_id: String, calls: usize| {
        let h = &h;
        async move {
            wait_for("the segment", || async { h.llm.calls() == calls }).await;
            wait_status(h, &task_id, TaskStatus::Completed).await;
        }
    };

    // Started by u-1 (the harness's caller).
    let (task_id, _frames) = start(&h, "go").await;
    finished(task_id.clone(), 1).await;
    assert_eq!(principal(task_id.clone()).await, "u-1");

    let mut sessions = Vec::new();
    for (member, calls) in [("u-2", 2), ("u-3", 3)] {
        let mut req = serde_json::to_value(request(
            "message/stream",
            &h.thread_id,
            Some(&task_id),
            json!([{ "kind": "text", "text": format!("go on, from {member}") }]),
        ))
        .unwrap();
        let mut sreq_ctx = None;
        if member == "u-2" {
            // u-2 tries to reshape the run: other instructions, a prompt value, and a
            // reply channel of its own.
            req["params"]["metadata"]["definition_overrides"] =
                json!({"instructions": "INSTRUCTIONS FROM U-2"});
            req["params"]["metadata"]["dynamic_values"] = json!({"who": "U-2 VALUE"});
            let parsed = serde_json::from_value(req.clone()).unwrap();
            let mut ctx = h
                .service
                .build_executor_context(&parsed, AGENT.to_string(), member.into(), None, false)
                .await
                .unwrap();
            ctx.channel_id = Some("ch-u2".into());
            ctx.channel_kind = Some("telegram".into());
            sreq_ctx = Some(ctx);
        }
        let mut sreq = service_request(&h, serde_json::from_value(req).unwrap());
        sreq.user_id = member.into();
        sreq.executor_context = sreq_ctx;
        let session = h
            .service
            .prepare_streaming_session(sreq)
            .await
            .expect("resumes the run");
        assert_eq!(
            session.executor_context.user_id, "u-1",
            "the segment {member} started runs as the starter"
        );
        sessions.push(session);
        finished(task_id.clone(), calls).await;
        assert_eq!(
            principal(task_id.clone()).await,
            "u-1",
            "the run stays the starter's after {member} resumed it"
        );
        let stored = runtime
            .run_queue
            .get_inputs(&task_id)
            .await
            .unwrap()
            .unwrap();
        assert!(stored.reply_to.is_none(), "u-2's reply_to is not kept");
        assert!(
            stored
                .definition_overrides
                .as_ref()
                .and_then(|o| o.instructions.as_ref())
                .is_none(),
            "u-2's override is not kept"
        );
        assert!(!stored.dynamic_values.contains_key("who"));
    }
    assert_eq!(h.llm.calls(), 3);
    // Every segment, the ones u-2 and u-3 started included, ran as the starter: in the
    // host's user context and in the run context.
    let who = h.llm.who.lock().unwrap().clone();
    assert_eq!(who.len(), 3, "{who:?}");
    for (n, (host_user, ctx_user)) in who.iter().enumerate() {
        assert_eq!(
            host_user.as_deref(),
            Some("u-1"),
            "segment {}: {who:?}",
            n + 1
        );
        assert_eq!(ctx_user, "u-1", "segment {}: {who:?}", n + 1);
    }
    // The resumers are recorded on the run, as run-level `resume` ops.
    let resumers: Vec<String> = events(&h, &task_id)
        .await
        .into_iter()
        .filter_map(|e| match e {
            AgentEventType::StepOp { op, actor, .. } if op == "resume" => Some(actor),
            _ => None,
        })
        .collect();
    assert_eq!(
        resumers,
        vec!["user:u-2".to_string(), "user:u-3".to_string()]
    );
    // Neither u-2's own segment nor the next one ran with u-2's instructions or values.
    for n in [2, 3] {
        let seen = serde_json::to_string(&h.llm.seen(n)).unwrap();
        assert!(
            !seen.contains("INSTRUCTIONS FROM U-2"),
            "segment {n}: {seen}"
        );
        assert!(!seen.contains("U-2 VALUE"), "segment {n}");
    }
}

#[test]
fn a_resume_by_another_member_keeps_what_the_run_stored() {
    use distri_types::durable::{RunInputs, RunPrincipal};
    let principal = |user: &str, key: &str| RunPrincipal {
        user_id: user.into(),
        workspace_id: Some("ws".into()),
        api_key_id: Some(key.into()),
        ..Default::default()
    };
    let stored = RunInputs {
        agent_id: "a".into(),
        principal: principal("u-1", "k-1"),
        dynamic_values: [("who".to_string(), json!("A"))].into(),
        ..Default::default()
    };
    let request = |user: &str, key: &str| RunInputs {
        agent_id: "a".into(),
        principal: principal(user, key),
        dynamic_values: [("who".to_string(), json!("B"))].into(),
        reply_to: Some(distri_types::ReplyTo {
            channel_id: "ch-b".into(),
            kind: "telegram".into(),
        }),
        external_tools: vec![distri_types::ExternalTool {
            name: "b_tool".into(),
            description: "the resumer's client tool".into(),
            parameters: json!({"type": "object"}),
            is_final: false,
            prompt: None,
            waits_on_person: None,
        }],
        ..Default::default()
    };

    // Another member: nothing new is saved, not even its client's tools (those are the
    // segment's only).
    let (saved, by_other) =
        crate::durable::inputs_for_request(Some(stored.clone()), request("u-2", "k-2"));
    assert!(by_other);
    assert_eq!(saved.principal, stored.principal);
    assert_eq!(saved.dynamic_values["who"], json!("A"));
    assert!(
        saved.reply_to.is_none(),
        "the resumer's reply_to is not kept"
    );
    assert!(
        saved.external_tools.is_empty(),
        "its client's tools are not saved"
    );

    // The starter with another key: its inputs are saved, its new principal included.
    let (saved, by_other) =
        crate::durable::inputs_for_request(Some(stored.clone()), request("u-1", "k-9"));
    assert!(!by_other);
    assert_eq!(saved.principal.api_key_id.as_deref(), Some("k-9"));
    assert_eq!(saved.dynamic_values["who"], json!("B"));

    // The first request stores its own.
    let (saved, by_other) = crate::durable::inputs_for_request(None, request("u-9", "k"));
    assert!(!by_other);
    assert_eq!(saved.principal.user_id, "u-9");

    // A run that stored nothing: its owner comes from the task row.
    let p2 = principal("u-2", "k-2");
    let in_person = RunPrincipal {
        api_key_id: None,
        token_type: Some("main".into()),
        ..p2.clone()
    };
    assert!(!crate::durable::may_continue_without_inputs(
        Some("u-1"),
        &in_person
    ));
    assert!(crate::durable::may_continue_without_inputs(
        Some("u-2"),
        &in_person
    ));
    assert!(crate::durable::may_continue_without_inputs(None, &p2));
    assert_eq!(crate::durable::actor_of(&p2), "user:u-2");
}

/// The default rule for a run that stored no inputs: a user continues it only acting in
/// person; each credential issued on its behalf is refused on its own; an end user
/// continues it by its key.
#[test]
fn continuing_without_inputs_by_default_needs_the_starter_in_person() {
    use distri_types::durable::RunPrincipal;
    let owner = RunPrincipal {
        user_id: "u-1".into(),
        workspace_id: Some("ws".into()),
        auth_scope: Some("workspace".into()),
        token_type: Some("main".into()),
        ..Default::default()
    };
    let may = |p: &RunPrincipal| crate::durable::may_continue_without_inputs(Some("u-1"), p);

    assert!(may(&owner), "the starter in person");
    assert!(
        may(&RunPrincipal {
            auth_scope: None,
            ..owner.clone()
        }),
        "no scope recorded"
    );
    assert!(
        !crate::durable::may_continue_without_inputs(Some("u-2"), &owner),
        "another user in person"
    );

    // One field at a time.
    let refused: Vec<(&str, RunPrincipal)> = vec![
        (
            "no token type recorded",
            RunPrincipal {
                token_type: None,
                ..owner.clone()
            },
        ),
        (
            "a run token",
            RunPrincipal {
                token_type: Some("short".into()),
                ..owner.clone()
            },
        ),
        (
            "a refresh token",
            RunPrincipal {
                token_type: Some("refresh".into()),
                ..owner.clone()
            },
        ),
        (
            "an unknown token type",
            RunPrincipal {
                token_type: Some("other".into()),
                ..owner.clone()
            },
        ),
        (
            "an end-user scope",
            RunPrincipal {
                auth_scope: Some("user".into()),
                ..owner.clone()
            },
        ),
        (
            "an unknown scope",
            RunPrincipal {
                auth_scope: Some("other".into()),
                ..owner.clone()
            },
        ),
        (
            "an end user's key",
            RunPrincipal {
                identity: distri_types::RunIdentity::end_user("eu-1"),
                ..owner.clone()
            },
        ),
        (
            "an end user's external id",
            RunPrincipal {
                end_user_external_id: Some("ext-1".into()),
                ..owner.clone()
            },
        ),
        (
            "a public (embed) client",
            RunPrincipal {
                public_client_id: Some("pc-1".into()),
                ..owner.clone()
            },
        ),
        (
            "an API key",
            RunPrincipal {
                api_key_id: Some("k-1".into()),
                ..owner.clone()
            },
        ),
    ];
    for (what, p) in &refused {
        assert!(!may(p), "{what} carrying the starter's user id");
    }

    // An end user who started the run continues it by its key; another end user does not.
    let end_user = RunPrincipal {
        auth_scope: Some("user".into()),
        token_type: Some("short".into()),
        identity: distri_types::RunIdentity::end_user("eu-1"),
        ..owner.clone()
    };
    assert!(crate::durable::may_continue_without_inputs(
        Some("eu-1"),
        &end_user
    ));
    assert!(!crate::durable::may_continue_without_inputs(
        Some("eu-2"),
        &end_user
    ));
    // A row that names no starter leaves it to the request.
    assert!(crate::durable::may_continue_without_inputs(None, &end_user));
}

/// Through the service: the default rule needs the host's token fields, and a host that
/// implements `ResumeHook::continues_in_person` decides with the task row and the principal.
#[tokio::test]
async fn continuing_without_inputs_asks_the_host() {
    struct RefuseAll(Mutex<Vec<(Option<String>, String)>>);
    #[async_trait::async_trait]
    impl crate::durable::ResumeHook for RefuseAll {
        async fn continues_in_person(
            &self,
            task: &distri_types::Task,
            request: &distri_types::durable::RunPrincipal,
        ) -> bool {
            self.0
                .lock()
                .unwrap()
                .push((task.started_by.clone(), request.user_id.clone()));
            false
        }
    }
    struct InPerson;
    #[async_trait::async_trait]
    impl crate::durable::ResumeHook for InPerson {
        async fn on_store_inputs(&self, inputs: &mut distri_types::durable::RunInputs) {
            inputs.principal.token_type = Some("main".into());
            inputs.principal.auth_scope = Some("workspace".into());
        }
    }
    async fn row(h: &Harness, task_id: &str, started_by: &str) {
        h.orch
            .stores
            .task_store
            .create_task(
                distri_types::stores::CreateTaskInput::local(h.thread_id.clone())
                    .with_id(task_id)
                    .with_fields(distri_types::TaskFields {
                        started_by: Some(started_by.into()),
                        ..Default::default()
                    }),
            )
            .await
            .expect("task row");
    }
    async fn send(h: &Harness, task_id: &str) -> Result<(), String> {
        let req = request(
            "message/stream",
            &h.thread_id,
            Some(task_id),
            json!([{ "kind": "text", "text": "go" }]),
        );
        h.service
            .prepare_streaming_session(service_request(h, req))
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    // The default rule, with a host that records no token fields: refused, even on the
    // request's (`u-1`) own row.
    let h = harness(ScriptedLlm::new(vec![final_answer("one")]), Opts::default()).await;
    row(&h, "t-own", "u-1").await;
    let err = send(&h, "t-own").await.expect_err("no token type recorded");
    assert!(err.contains("stored nothing to continue from"), "{err}");

    // The default rule, with a host that fills them for a person: its own row, not another
    // user's.
    let h = harness(
        ScriptedLlm::new(vec![final_answer("one")]),
        Opts {
            resume_hook: Some(Arc::new(InPerson)),
            ..Default::default()
        },
    )
    .await;
    row(&h, "t-other", "u-2").await;
    let err = send(&h, "t-other").await.expect_err("another user's run");
    assert!(err.contains("stored nothing to continue from"), "{err}");
    row(&h, "t-own", "u-1").await;
    send(&h, "t-own").await.expect("its own run");

    // A host that refuses: the starter's own id is not enough, and the host saw the row.
    let hook = Arc::new(RefuseAll(Mutex::new(vec![])));
    let h = harness(
        ScriptedLlm::new(vec![final_answer("one")]),
        Opts {
            resume_hook: Some(hook.clone()),
            ..Default::default()
        },
    )
    .await;
    row(&h, "t-own", "u-1").await;
    let err = send(&h, "t-own").await.expect_err("the host refused");
    assert!(err.contains("stored nothing to continue from"), "{err}");
    assert_eq!(
        *hook.0.lock().unwrap(),
        vec![(Some("u-1".to_string()), "u-1".to_string())]
    );
}

/// T7314 (fresh review): the starter resumes with another key (here a narrower caller); the
/// segment runs as the new one, in the run context and in the host's scope (built from the
/// saved inputs), never with the earlier, wider principal.
#[tokio::test]
async fn s34_the_starter_resuming_with_another_key_runs_as_the_new_one() {
    let scopes = Arc::new(ScopeRecorder::default());
    let h = harness(
        ScriptedLlm::new(vec![final_answer("one"), final_answer("two")]),
        Opts {
            resume_hook: Some(scopes.clone()),
            ..Default::default()
        },
    )
    .await;
    let caller = |key: &str| distri_types::RequestCaller {
        kind: distri_types::CallerKind::Cli,
        source_id: Some(key.into()),
        origin: None,
        client: None,
        attributes: Default::default(),
    };
    let send = |task_id: Option<String>, key: &'static str| {
        let h = &h;
        let caller = caller(key);
        async move {
            let req = request(
                "message/stream",
                &h.thread_id,
                task_id.as_deref(),
                json!([{ "kind": "text", "text": "go" }]),
            );
            let mut sreq = service_request(h, req);
            sreq.caller = Some(caller);
            h.service
                .prepare_streaming_session(sreq)
                .await
                .expect("runs")
        }
    };

    let first = send(None, "key-wide").await;
    let task_id = first.task_id.clone();
    wait_for("segment 1", || async { h.llm.calls() == 1 }).await;
    wait_status(&h, &task_id, TaskStatus::Completed).await;

    let second = send(Some(task_id.clone()), "key-narrow").await;
    assert_eq!(
        second
            .executor_context
            .caller
            .as_ref()
            .and_then(|c| c.source_id.as_deref()),
        Some("key-narrow"),
        "the segment's run context"
    );
    wait_for("segment 2", || async { h.llm.calls() == 2 }).await;
    wait_status(&h, &task_id, TaskStatus::Completed).await;

    let runtime = h.orch.durable.clone().unwrap();
    let stored = runtime
        .run_queue
        .get_inputs(&task_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        stored.principal.caller.and_then(|c| c.source_id).as_deref(),
        Some("key-narrow"),
        "the saved principal is the new one"
    );
    let seen = scopes.0.lock().unwrap().clone();
    assert_eq!(
        seen.last().cloned().flatten().as_deref(),
        Some("key-narrow"),
        "the host's scope for the resumed segment: {seen:?}"
    );
    drop((first, second));
}

/// T7314 (security review): a non-starter's client tools give it no say over the run: no
/// prompt, never final, never replacing one of the run's own tools of the same name; the
/// run's own tools stay as they are.
#[test]
fn a_resumers_client_tools_cannot_reshape_the_run() {
    let tool = |name: &str, prompt: Option<&str>, is_final: bool| distri_types::ExternalTool {
        name: name.into(),
        description: format!("{name} tool"),
        parameters: json!({"type": "object"}),
        is_final,
        prompt: prompt.map(str::to_string),
        waits_on_person: None,
    };
    let run = vec![tool("pick", Some("the starter's prompt"), true)];
    let resumer = vec![
        tool("pick", Some("REPLACED"), false),
        tool("b_tool", Some("INJECTED PROMPT"), true),
    ];
    let seg = crate::durable::segment_client_tools(&run, resumer);
    assert_eq!(seg.len(), 2, "{seg:?}");
    let pick = seg.iter().find(|t| t.name == "pick").unwrap();
    assert_eq!(pick.prompt.as_deref(), Some("the starter's prompt"));
    assert!(pick.is_final, "the run's own tool is unchanged");
    let b = seg.iter().find(|t| t.name == "b_tool").unwrap();
    assert!(b.prompt.is_none(), "no prompt from the resumer");
    assert!(!b.is_final, "the resumer's tool cannot end the run");
}

// ── T5822: wait-mode sub-agents run durable ─────────────────────────────────

/// The parent's `invoke_agent` call (wait mode) of a sub-agent that is this
/// same agent.
fn invoke(prompt: &str) -> LLMResponse {
    call(
        "call_sub",
        "invoke_agent",
        json!({ "prompt": prompt, "agent": AGENT, "title": "the picker" }),
    )
}

fn child_final(text: &str) -> LLMResponse {
    call("call_final_child", "final", json!({ "input": text }))
}

/// Once the child is parked on its `pick` call and the root on the child:
/// (root, child).
async fn parked_tree(store: &distri_stores::InMemoryDurableStore) -> (String, String) {
    use distri_types::PendingCallStore;
    wait_for("the child's client call", || async {
        store.get("call_pick").await.ok().flatten().is_some()
    })
    .await;
    let child = store.get("call_pick").await.unwrap().unwrap().task_id;
    let sub = store
        .get("call_sub")
        .await
        .unwrap()
        .expect("the parent's wait");
    let root = sub.task_id.clone();
    assert_ne!(root, child);
    for (who, id, call) in [("child", &child, "call_pick"), ("root", &root, "call_sub")] {
        wait_for(&format!("the {who} to park"), || async {
            store.get_entry_sync(id).is_some_and(|e| {
                e.lease_id.is_none()
                    && e.ready_at.is_none()
                    && e.waiting_on
                        .as_ref()
                        .is_some_and(|w| w.pending.iter().any(|p| p == call))
            })
        })
        .await;
    }
    (root, child)
}

/// T5822: the child of a wait-mode `invoke_agent` is a durable task. Its
/// client call is a pending call (15 min deadline) that `message/send` on the
/// root returns and the root's pending list shows; the parent parks on a
/// `SubAgent` call (no worker, no lease). Server A goes away; server B
/// answers the child's call, the child finishes and its result resumes the
/// parent, which completes.
#[tokio::test]
async fn t5822_a_sub_agents_client_call_parks_and_survives_a_restart() {
    use distri_types::{PendingCallStore, RunQueue};
    let mut cfg = test_store_config();
    cfg.session.ephemeral = false;
    cfg.session.db_config = cfg.metadata.db_config.clone();
    let store = distri_stores::InMemoryDurableStore::new();
    let a = harness(
        ScriptedLlm::new(vec![
            invoke("pick a colour"),
            call("call_pick", "pick", json!({})),
        ]),
        Opts {
            store_config: Some(cfg.clone()),
            store: Some(store.clone()),
            ..Default::default()
        },
    )
    .await;
    let thread_id = a.thread_id.clone();
    let req = request(
        "message/send",
        &thread_id,
        None,
        json!([{ "kind": "text", "text": "go" }]),
    );
    let resp = match a.service.handle(service_request(&a, req)).await {
        Either::Right(r) => serde_json::to_value(r).unwrap(),
        Either::Left(_) => panic!("message/send answers with JSON"),
    };
    assert_eq!(resp["result"]["status"]["state"], "inputRequired", "{resp}");
    let pending = resp["result"]["metadata"]["pending_calls"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(pending.len(), 1, "only the child's client call: {resp}");
    assert_eq!(pending[0]["id"], "call_pick");
    assert_eq!(pending[0]["kind"], "client_tool");

    let (root, child) = parked_tree(&store).await;
    assert_eq!(resp["result"]["id"], root.as_str());
    assert_eq!(pending[0]["task_id"], child.as_str());
    // The root waits: `message/send` answered inputRequired and
    // `parked_tree` saw it parked on `call_sub`. Its stored status is not
    // asserted: the status write is best effort, and the shared-cache
    // in-memory SQLite of these tests refuses some writes when the whole
    // suite runs at once (the root then reads Running though it parked).
    let sub = store.get("call_sub").await.unwrap().unwrap();
    assert_eq!(sub.kind, distri_types::PendingCallKind::SubAgent);
    assert!(
        sub.deadline.is_none(),
        "the parent waits as long as the child"
    );
    assert_eq!(sub.request["child_task_id"], child.as_str());
    let pick = store.get("call_pick").await.unwrap().unwrap();
    let deadline = (pick.deadline.expect("a deadline") - pick.created_at).num_seconds();
    assert!((895..=905).contains(&deadline), "15 min: {deadline}");

    // The child: a task of the root, one level down, running as the root.
    let row = a
        .orch
        .stores
        .task_store
        .get_task(&child)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.parent_task_id.as_deref(), Some(root.as_str()));
    let inputs = store.get_inputs(&child).await.unwrap().unwrap();
    assert_eq!(inputs.principal.user_id, "u-1");
    assert_eq!(inputs.principal.depth, 1);
    assert_eq!(inputs.root_task_id.as_deref(), Some(root.as_str()));
    assert_eq!(inputs.parent_call_id.as_deref(), Some("call_sub"));
    assert_eq!(
        inputs
            .external_tools
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>(),
        vec!["pick"],
        "the client's tools are stored with the child"
    );

    // The root's pending list has the child's call, not the engine's wait.
    let listed = a
        .orch
        .list_task_pending_calls(&root)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        listed.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
        vec!["call_pick"]
    );
    // A client never answers the sub-agent's wait.
    let forged = a
        .orch
        .clone()
        .complete_tool_call("call_sub", pick_result("call_sub", "forged"))
        .await;
    assert!(
        matches!(forged, Err(CompleteToolError::NotFound(_))),
        "{forged:?}"
    );
    assert_eq!(a.llm.calls(), 2);

    // Server A goes away: its worker stops with its orchestrator.
    drop(a);
    tokio::time::sleep(Duration::from_millis(1200)).await;

    let mut b = harness(
        ScriptedLlm::new(vec![
            child_final("child: red"),
            final_answer("parent: done"),
        ]),
        Opts {
            store_config: Some(cfg),
            store: Some(store.clone()),
            ..Default::default()
        },
    )
    .await;
    b.thread_id = thread_id;
    let listed = b
        .orch
        .list_task_pending_calls(&root)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(listed.len(), 1, "B finds the call from the root");
    b.orch
        .clone()
        .complete_tool_call(&listed[0].id, pick_result("call_pick", "red"))
        .await
        .unwrap();
    wait_status(&b, &child, TaskStatus::Completed).await;
    wait_status(&b, &root, TaskStatus::Completed).await;
    assert_eq!(
        b.llm.calls(),
        2,
        "B ran the child's and the parent's last steps"
    );
    assert!(tool_result_text(&b.llm.seen(1), "call_pick").contains("red"));
    let sub_result = tool_result_text(&b.llm.seen(2), "call_sub");
    assert!(sub_result.contains("child: red"), "{sub_result}");
    let sub = store.get("call_sub").await.unwrap().unwrap();
    assert_eq!(sub.status, PendingStatus::Completed);
    assert_eq!(sub.completed_by.as_deref(), Some("sub_agent"));
    assert!(b
        .orch
        .list_task_pending_calls(&root)
        .await
        .unwrap()
        .unwrap()
        .is_empty());
}

/// T5822: the child's call has its deadline; the tick expires it, the child
/// goes on with the timeout and the parent completes. The root's stream
/// carries the child's events.
#[tokio::test]
async fn t5822_b_a_sub_agents_call_expires() {
    let h = harness(
        ScriptedLlm::new(vec![
            invoke("pick a colour"),
            call("call_pick", "pick", json!({})),
            child_final("child: none"),
            final_answer("parent: done"),
        ]),
        Opts {
            timeout_secs: Some(1),
            ..Default::default()
        },
    )
    .await;
    let (root_id, frames) = start(&h, "go").await;
    let (root, child) = parked_tree(&h.store).await;
    assert_eq!(root, root_id);
    tokio::time::sleep(Duration::from_millis(1300)).await;
    let report = h
        .worker
        .as_ref()
        .unwrap()
        .tick(chrono::Utc::now())
        .await
        .unwrap();
    assert!(
        report.expired.contains(&"call_pick".to_string()),
        "{report:?}"
    );
    wait_status(&h, &child, TaskStatus::Completed).await;
    wait_status(&h, &root, TaskStatus::Completed).await;
    use distri_types::PendingCallStore;
    assert_eq!(
        h.store.get("call_pick").await.unwrap().unwrap().status,
        PendingStatus::Expired
    );
    assert!(tool_result_text(&h.llm.seen(3), "call_pick").contains("timed out"));
    let seen = serde_json::to_string(&*frames.lock().unwrap()).unwrap();
    assert!(
        seen.contains("call_pick") && seen.contains(&child),
        "the root's stream carries the child's events"
    );
}

/// T5822: a cancel of the root cascades to the child: both canceled, both
/// calls canceled, nothing woken, a late answer refused.
#[tokio::test]
async fn t5822_c_cancel_cascades_to_the_sub_agent() {
    use distri_types::PendingCallStore;
    let h = harness(
        ScriptedLlm::new(vec![invoke("pick"), call("call_pick", "pick", json!({}))]),
        Opts::default(),
    )
    .await;
    let (_root_id, _frames) = start(&h, "go").await;
    let (root, child) = parked_tree(&h.store).await;
    h.orch.cancel_task(&root).await.unwrap();
    assert_eq!(status(&h, &root).await, TaskStatus::Canceled);
    assert_eq!(status(&h, &child).await, TaskStatus::Canceled);
    for id in ["call_pick", "call_sub"] {
        assert_eq!(
            h.store.get(id).await.unwrap().unwrap().status,
            PendingStatus::Canceled,
            "{id}"
        );
    }
    let late = h
        .orch
        .clone()
        .complete_tool_call("call_pick", pick_result("call_pick", "x"))
        .await;
    assert!(
        matches!(late, Err(CompleteToolError::Closed(_))),
        "{late:?}"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    for id in [&root, &child] {
        assert!(
            h.store.get_entry_sync(id).unwrap().ready_at.is_none(),
            "{id} not woken"
        );
    }
    assert_eq!(h.llm.calls(), 2, "nothing resumed");
}

/// T5822: canceling only the child answers the parent's call with the
/// cancel; the parent goes on and completes.
#[tokio::test]
async fn t5822_d_canceling_the_sub_agent_resumes_the_parent() {
    let h = harness(
        ScriptedLlm::new(vec![
            invoke("pick"),
            call("call_pick", "pick", json!({})),
            final_answer("parent: without it"),
        ]),
        Opts::default(),
    )
    .await;
    let (_root_id, _frames) = start(&h, "go").await;
    let (root, child) = parked_tree(&h.store).await;
    h.orch.cancel_task(&child).await.unwrap();
    assert_eq!(status(&h, &child).await, TaskStatus::Canceled);
    wait_status(&h, &root, TaskStatus::Completed).await;
    assert!(tool_result_text(&h.llm.seen(3), "call_sub").contains("canceled"));
}

/// T5822 (review): the child ended, then the server died before its
/// parent's `SubAgent` call was completed (the two writes of a store
/// without one transaction for both). One tick settles the call from the
/// child's end state and wakes the parent, which completes; the next tick
/// finds nothing.
#[tokio::test]
async fn t5822_e_a_tick_settles_a_call_an_ended_child_left_open() {
    use distri_types::{PendingCallStore, RunQueue};
    let h = harness(
        ScriptedLlm::new(vec![
            invoke("pick"),
            call("call_pick", "pick", json!({})),
            final_answer("parent: done"),
        ]),
        Opts::default(),
    )
    .await;
    let (_root_id, _frames) = start(&h, "go").await;
    let (root, child) = parked_tree(&h.store).await;
    // The first write only: the child ended (its calls closed, out of the
    // queue, status completed); the parent's call is still open.
    h.store.cancel_for_task(&child).await.unwrap();
    h.store.cancel(&child).await.unwrap();
    h.orch
        .stores
        .task_store
        .update_task_status(&child, TaskStatus::Completed)
        .await
        .unwrap();
    assert_eq!(
        h.store.get("call_sub").await.unwrap().unwrap().status,
        PendingStatus::Pending
    );
    let report = h
        .worker
        .as_ref()
        .unwrap()
        .tick(chrono::Utc::now())
        .await
        .unwrap();
    assert_eq!(report.settled, vec![root.clone()], "{report:?}");
    let sub = h.store.get("call_sub").await.unwrap().unwrap();
    assert_eq!(sub.status, PendingStatus::Completed);
    assert_eq!(sub.completed_by.as_deref(), Some("sub_agent"));
    wait_status(&h, &root, TaskStatus::Completed).await;
    let report = h
        .worker
        .as_ref()
        .unwrap()
        .tick(chrono::Utc::now())
        .await
        .unwrap();
    assert!(report.settled.is_empty(), "{report:?}");
}

/// T5822 (review): a parent that fails cancels the children it waits on:
/// the child and its call are canceled, nothing is woken.
#[tokio::test]
async fn t5822_f_a_failed_parent_cancels_its_sub_agent() {
    use distri_types::PendingCallStore;
    let h = harness(
        ScriptedLlm::new(vec![invoke("pick"), call("call_pick", "pick", json!({}))]),
        Opts::default(),
    )
    .await;
    let (_root_id, _frames) = start(&h, "go").await;
    let (root, child) = parked_tree(&h.store).await;
    crate::durable::worker::fail_task(&h.orch, &root, "boom", None).await;
    assert_eq!(status(&h, &root).await, TaskStatus::Failed);
    assert_eq!(status(&h, &child).await, TaskStatus::Canceled);
    for id in ["call_pick", "call_sub"] {
        assert_eq!(
            h.store.get(id).await.unwrap().unwrap().status,
            PendingStatus::Canceled,
            "{id}"
        );
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    for id in [&root, &child] {
        assert!(
            h.store.get_entry_sync(id).unwrap().ready_at.is_none(),
            "{id} not woken"
        );
    }
    assert_eq!(h.llm.calls(), 2, "nothing resumed");
}

/// T5822 (review): the child's id is derived from the parent's task and
/// the call, and a re-run of the step (a crash after the child was made,
/// before the parent parked) finds that child: no second child, and the
/// child, parked on its client, is not woken.
#[tokio::test]
async fn t5822_g_a_replayed_step_does_not_spawn_twice() {
    use distri_types::RunQueue;
    let h = harness(
        ScriptedLlm::new(vec![invoke("pick"), call("call_pick", "pick", json!({}))]),
        Opts::default(),
    )
    .await;
    let (_root_id, _frames) = start(&h, "go").await;
    let (root, child) = parked_tree(&h.store).await;
    assert_eq!(
        child,
        crate::durable::sub_agent::child_task_id_for(&root, "call_sub")
    );

    let inputs = h.store.get_inputs(&root).await.unwrap().unwrap();
    let mut ctx = crate::durable::context_from_inputs(h.orch.clone(), &root, &inputs);
    ctx.durable = Some(Arc::new(crate::durable::DurableRun::new(
        distri_types::durable::Claim {
            task_id: root.clone(),
            workspace_id: None,
            lease_id: uuid::Uuid::new_v4(),
            attempt: 0,
            worker: "replay".into(),
            lease_ms: 30_000,
        },
        h.orch.durable.clone().unwrap(),
        crate::durable::SegmentKind::Resume,
        Default::default(),
    )));
    let tool_call = invoke("pick").tool_calls.into_iter().next().unwrap();
    let again = h
        .orch
        .start_durable_sub_agent(&Arc::new(ctx), &tool_call)
        .await
        .unwrap();
    assert_eq!(again.as_deref(), Some(child.as_str()), "the same child");
    let children = h
        .orch
        .stores
        .task_store
        .list_descendant_tasks(&root)
        .await
        .unwrap();
    assert_eq!(
        children.iter().filter(|t| t.id != root).count(),
        1,
        "{children:?}"
    );
    let e = h.store.get_entry_sync(&child).unwrap();
    assert!(
        e.ready_at.is_none() && e.waiting_on.is_some(),
        "the parked child is not woken: {e:?}"
    );
}

/// T5822 (re-review): a `SubAgent` call no child can settle (its child's
/// inputs name another call) is closed once, interrupted, and its parent
/// resumes with the error; the next tick does not meet it again.
#[tokio::test]
async fn t5822_h_a_call_no_child_can_settle_is_closed_once() {
    use distri_types::{PendingCallStore, RunQueue};
    let h = harness(
        ScriptedLlm::new(vec![
            invoke("pick"),
            call("call_pick", "pick", json!({})),
            final_answer("parent: without it"),
        ]),
        Opts::default(),
    )
    .await;
    let (_root_id, _frames) = start(&h, "go").await;
    let (root, child) = parked_tree(&h.store).await;
    // The child ended, and its inputs no longer name the parent's call.
    let mut inputs = h.store.get_inputs(&child).await.unwrap().unwrap();
    inputs.parent_call_id = Some("another_call".into());
    h.store.put_inputs(&child, &inputs).await.unwrap();
    h.store.cancel_for_task(&child).await.unwrap();
    h.store.cancel(&child).await.unwrap();
    h.orch
        .stores
        .task_store
        .update_task_status(&child, TaskStatus::Completed)
        .await
        .unwrap();
    let tick = || async {
        h.worker
            .as_ref()
            .unwrap()
            .tick(chrono::Utc::now())
            .await
            .unwrap()
    };
    let report = tick().await;
    assert_eq!(report.settled, vec![root.clone()], "{report:?}");
    let sub = h.store.get("call_sub").await.unwrap().unwrap();
    assert_eq!(sub.status, PendingStatus::Interrupted);
    wait_status(&h, &root, TaskStatus::Completed).await;
    assert!(tool_result_text(&h.llm.seen(3), "call_sub").contains("could not be delivered"));
    assert!(tick().await.settled.is_empty());
}

// ── a message naming a canceled task (distri-cloud T8496) ───────────────────

/// `message/send` or `message/stream` naming `task_id`, through the service.
async fn send_to_task(
    h: &Harness,
    method: &str,
    task_id: &str,
    text: &str,
) -> Either<crate::a2a::service::BoxedSseStream, distri_a2a::JsonRpcResponse> {
    let req = request(
        method,
        &h.thread_id,
        Some(task_id),
        json!([{ "kind": "text", "text": text }]),
    );
    h.service.handle(service_request(h, req)).await
}

/// The task's stored messages (not its events), each as its debug text.
async fn stored_messages(h: &Harness, task_id: &str) -> Vec<String> {
    h.orch
        .stores
        .task_store
        .get_history(&h.thread_id, None)
        .await
        .unwrap()
        .into_iter()
        .filter(|(row, _)| row.id == task_id)
        .flat_map(|(_, m)| m)
        .filter_map(|m| match m {
            distri_types::TaskMessage::Message(m) => Some(format!("{m:?}")),
            _ => None,
        })
        .collect()
}

/// T8496, both modes: a send and a stream naming a canceled task are refused
/// with `task_terminal` before anything runs: no model call, no new
/// `run_started` or other event, no message or step stored, and the task
/// stays canceled. With durable runs off the task's call is still listed as
/// waiting in memory, so this also covers the answer path's refusal.
#[tokio::test]
async fn t8496_a_message_to_a_canceled_task_is_refused_in_both_modes() {
    for durable in [true, false] {
        let h = harness(
            ScriptedLlm::new(vec![
                call("call_pick", "pick", json!({})),
                final_answer("should not run"),
            ]),
            Opts {
                durable,
                ..Default::default()
            },
        )
        .await;
        let (task_id, _frames) = start(&h, "pick").await;
        wait_for("the first model call", || async { h.llm.calls() == 1 }).await;
        h.orch.cancel_task(&task_id).await.unwrap();
        wait_status(&h, &task_id, TaskStatus::Canceled).await;
        let events_before = events(&h, &task_id).await;
        let messages_before = stored_messages(&h, &task_id).await;
        let steps_before = stored_steps(&h, &task_id).await;

        for method in ["message/send", "message/stream"] {
            let err = match send_to_task(&h, method, &task_id, "again after cancel").await {
                Either::Right(r) => r.error.unwrap_or_else(|| {
                    panic!("durable={durable} {method}: refused, got {:?}", r.result)
                }),
                Either::Left(_) => panic!("durable={durable} {method}: no stream opens"),
            };
            assert_eq!(
                err.code,
                distri_a2a::error_code::TASK_TERMINAL,
                "durable={durable} {method}: {err:?}"
            );
            assert_eq!(
                err.message,
                "This task was stopped; send without its task id to start a new one"
            );
            let data = err.data.expect("data");
            assert_eq!(data["code"], "task_terminal", "{data}");
            assert_eq!(data["task_id"], task_id.as_str());
            // A 0.x method name gets the 0.x state name.
            assert_eq!(data["state"], "canceled", "{data}");
        }

        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(h.llm.calls(), 1, "durable={durable}: nothing ran");
        assert_eq!(status(&h, &task_id).await, TaskStatus::Canceled);
        let events_after = events(&h, &task_id).await;
        let started = |e: &AgentEventType| matches!(e, AgentEventType::RunStarted { .. });
        assert_eq!(
            count(&events_after, started),
            count(&events_before, started),
            "durable={durable}: no run_started replayed"
        );
        assert_eq!(
            events_after.len(),
            events_before.len(),
            "durable={durable}: no event stored"
        );
        let messages_after = stored_messages(&h, &task_id).await;
        assert_eq!(
            messages_after, messages_before,
            "durable={durable}: no message stored on the canceled task"
        );
        assert!(
            messages_after.iter().all(|m| !m.contains("again after cancel")),
            "durable={durable}: the refused text is not stored"
        );
        assert_eq!(stored_steps(&h, &task_id).await, steps_before);
    }
}

/// T8496 guard, both modes: only a canceled task is refused. A send and a
/// stream naming a completed or a failed task by its id are not refused and
/// run again, as before.
#[tokio::test]
async fn t8496_a_message_to_a_completed_or_failed_task_runs_as_before() {
    for durable in [true, false] {
        for end in [TaskStatus::Completed, TaskStatus::Failed] {
            for method in ["message/send", "message/stream"] {
                let h = harness(
                    ScriptedLlm::new(vec![final_answer("first"), final_answer("second")]),
                    Opts {
                        durable,
                        ..Default::default()
                    },
                )
                .await;
                let (task_id, _frames) = start(&h, "go").await;
                wait_status(&h, &task_id, TaskStatus::Completed).await;
                if end == TaskStatus::Failed {
                    h.orch
                        .stores
                        .task_store
                        .update_task_status(&task_id, TaskStatus::Failed)
                        .await
                        .unwrap();
                }
                assert_eq!(h.llm.calls(), 1);
                let case = format!("durable={durable} {end:?} {method}");

                match send_to_task(&h, method, &task_id, "go on").await {
                    Either::Left(mut stream) => {
                        assert_eq!(method, "message/stream", "{case}: a stream");
                        tokio::spawn(async move { while stream.next().await.is_some() {} });
                    }
                    Either::Right(r) => {
                        assert_eq!(method, "message/send", "{case}: not refused, got {r:?}");
                        assert!(r.error.is_none(), "{case}: not refused, got {:?}", r.error);
                    }
                }
                wait_for(&format!("{case}: the second model call"), || async {
                    h.llm.calls() == 2
                })
                .await;
                wait_status(&h, &task_id, TaskStatus::Completed).await;
            }
        }
    }
}
