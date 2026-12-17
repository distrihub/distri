//! What a workflow run leaves behind for the run page: the run's task ends
//! `Completed` / `Failed` (nothing else settles a workflow run), and every
//! step row in the workflow store keeps the input it ran with (templates
//! resolved, `{env.X}` left as written), its output and timing.

use std::sync::Arc;

use distri_types::configuration::{AgentConfig, WorkflowAgentDefinition};
use distri_types::{MessageRole, Part, TaskStatus};
use distri_workflow::{InMemoryWorkflowStore, WorkflowStore};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::agent::ExecutorContext;
use crate::tests::helpers::test_store_config;
use crate::types::Message;
use crate::{AgentOrchestrator, AgentOrchestratorBuilder};

async fn orchestrator(store: Arc<InMemoryWorkflowStore>) -> Arc<AgentOrchestrator> {
    Arc::new(
        AgentOrchestratorBuilder::default()
            .with_store_config(test_store_config())
            .with_workflow_store(store)
            .build()
            .await
            .unwrap(),
    )
}

async fn register(orch: &Arc<AgentOrchestrator>, name: &str, definition: serde_json::Value) {
    let def = WorkflowAgentDefinition {
        name: name.to_string(),
        description: "test".into(),
        version: "0.1.0".into(),
        definition,
        input_schema: None,
        triggers: vec![],
        channels: None,
        connections: vec![],
        tools: None,
        memory: None,
        task: None,
    };
    orch.stores
        .agent_store
        .register(AgentConfig::WorkflowAgent(def))
        .await
        .unwrap();
}

/// Run once through `execute` (the triggered-run path: no A2A settle);
/// returns the run's task id.
async fn run(orch: &Arc<AgentOrchestrator>, name: &str, input: serde_json::Value) -> String {
    run_with_summary(orch, name, input).await.0
}

/// [`run`], with the run's summary (its final answer) as JSON.
async fn run_with_summary(
    orch: &Arc<AgentOrchestrator>,
    name: &str,
    input: serde_json::Value,
) -> (String, serde_json::Value) {
    let mut ctx = ExecutorContext::default();
    ctx.orchestrator = Some(orch.clone());
    // The orchestrator's own stores, not per-run ephemeral ones, so the
    // run's task row is the one read back below (as in cloud, which is not
    // ephemeral).
    ctx.stores = Some(orch.stores.clone());
    ctx.agent_id = name.to_string();
    ctx.workspace_id = Some("ws-1".into());
    ctx.task_id = uuid::Uuid::new_v4().to_string();
    ctx.thread_id = uuid::Uuid::new_v4().to_string();
    ctx.run_id = uuid::Uuid::new_v4().to_string();
    ctx.env_vars
        .write()
        .await
        .insert("TOKEN".into(), "s3cret".into());
    let task_id = ctx.task_id.clone();
    let msg = Message {
        role: MessageRole::User,
        parts: vec![Part::Text(input.to_string())],
        ..Default::default()
    };
    let out = orch
        .execute(name, msg, Arc::new(ctx), None)
        .await
        .expect("workflow runs");
    let summary = serde_json::from_str(&out.content.unwrap_or_default()).expect("summary JSON");
    (task_id, summary)
}

fn workflow(base: &str) -> serde_json::Value {
    serde_json::json!({
        "id": "probe",
        "steps": [
            {"id": "fetch", "label": "Fetch",
             "kind": {"type": "api_call", "method": "GET",
                      "url": format!("{base}/items/{{input.item}}"),
                      "headers": {"Authorization": "Bearer {env.TOKEN}"}}},
            {"id": "check", "label": "Is it there?", "depends_on": ["fetch"],
             "kind": {"type": "condition", "expression": "{steps.fetch.body.count} > 1",
                      "then": ["remember"]}},
            {"id": "remember", "label": "Remember",
             "kind": {"type": "set_state", "values": {"last": "{steps.fetch.body.count}"}}}
        ]
    })
}

async fn task_status(orch: &Arc<AgentOrchestrator>, task_id: &str) -> TaskStatus {
    orch.stores
        .task_store
        .get_task(task_id)
        .await
        .unwrap()
        .expect("run task exists")
        .status
}

#[tokio::test]
async fn a_finished_run_is_completed_and_its_steps_keep_their_input() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/items/42"))
        .and(header("Authorization", "Bearer s3cret"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"count": 3})))
        .mount(&server)
        .await;
    let store = Arc::new(InMemoryWorkflowStore::new());
    let orch = orchestrator(store.clone()).await;
    register(&orch, "probe", workflow(&server.uri())).await;

    let task_id = run(&orch, "probe", serde_json::json!({"item": 42})).await;

    assert_eq!(task_status(&orch, &task_id).await, TaskStatus::Completed);

    let steps = store.list_steps(&task_id).await.unwrap();
    let step = |id: &str| steps.iter().find(|s| s.step_id == id).unwrap().clone();

    let fetch = step("fetch");
    assert_eq!(fetch.status, TaskStatus::Completed);
    let input = fetch.input.expect("fetch keeps its input");
    assert_eq!(input["type"], "api_call");
    assert_eq!(input["url"], format!("{}/items/42", server.uri()));
    // Connection tokens never reach the store: `{env.X}` stays as written.
    assert_eq!(input["headers"]["Authorization"], "Bearer {env.TOKEN}");
    assert!(!input.to_string().contains("s3cret"));
    assert!(fetch.result.is_some());
    assert!(fetch.started_at.is_some() && fetch.completed_at.is_some());

    let check = step("check");
    assert_eq!(check.input.unwrap()["expression"], "3 > 1");
    assert_eq!(step("remember").status, TaskStatus::Completed);

    // Nor does the run's context: a sync webhook answers with it and the run
    // page reads it, so the resolved `env` namespace is dropped before it is kept.
    let state = store.get_run(&task_id).await.unwrap().expect("run kept");
    assert!(
        state.context.get("env").is_none(),
        "context keeps env: {}",
        state.context
    );
    assert!(!state.context.to_string().contains("s3cret"));
    assert_eq!(state.context["state"]["last"], 3);
}

#[tokio::test]
async fn a_run_whose_step_fails_is_failed() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let store = Arc::new(InMemoryWorkflowStore::new());
    let orch = orchestrator(store.clone()).await;
    register(&orch, "probe", workflow(&server.uri())).await;

    let task_id = run(&orch, "probe", serde_json::json!({"item": 7})).await;

    assert_eq!(task_status(&orch, &task_id).await, TaskStatus::Failed);
    let fetch = store.get_step(&task_id, "fetch").await.unwrap().unwrap();
    assert_eq!(fetch.status, TaskStatus::Failed);
    assert!(fetch.error.is_some());
    assert_eq!(
        fetch.input.unwrap()["url"],
        format!("{}/items/7", server.uri())
    );
    // Steps after the failure never started.
    assert!(store
        .get_step(&task_id, "remember")
        .await
        .unwrap()
        .is_none_or(|s| s.status != TaskStatus::Completed));
}

#[tokio::test]
async fn an_invalid_definition_fails_the_run_task() {
    let store = Arc::new(InMemoryWorkflowStore::new());
    let orch = orchestrator(store).await;
    register(
        &orch,
        "broken",
        serde_json::json!({"id": "broken", "steps": [{"id": "x"}]}),
    )
    .await;
    let mut ctx = ExecutorContext::default();
    ctx.orchestrator = Some(orch.clone());
    // The orchestrator's own stores, not per-run ephemeral ones, so the
    // run's task row is the one read back below (as in cloud, which is not
    // ephemeral).
    ctx.stores = Some(orch.stores.clone());
    ctx.agent_id = "broken".into();
    ctx.task_id = uuid::Uuid::new_v4().to_string();
    ctx.thread_id = uuid::Uuid::new_v4().to_string();
    let task_id = ctx.task_id.clone();
    let msg = Message {
        role: MessageRole::User,
        parts: vec![Part::Text("{}".into())],
        ..Default::default()
    };
    assert!(orch
        .execute("broken", msg, Arc::new(ctx), None)
        .await
        .is_err());
    assert_eq!(task_status(&orch, &task_id).await, TaskStatus::Failed);
}

// ── The run's result (T8668) ────────────────────────────────────────────────

/// [`workflow`] with a `result` template.
fn workflow_with_result(base: &str, result: serde_json::Value) -> serde_json::Value {
    let mut def = workflow(base);
    def["result"] = result;
    def
}

async fn mock_count(server: &MockServer, item: u32, count: u32) {
    Mock::given(method("GET"))
        .and(path(format!("/items/{item}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"count": count})))
        .mount(server)
        .await;
}

async fn kept_context(store: &InMemoryWorkflowStore, task_id: &str) -> serde_json::Value {
    store
        .get_run(task_id)
        .await
        .unwrap()
        .expect("run kept")
        .context
}

/// A completed run evaluates the template once over its input and step outputs, keeps it at
/// `context.result` and returns it in the summary. Even a definition stored without the
/// save check never reads `env` or `state` into it.
#[tokio::test]
async fn t8668_a_completed_run_keeps_its_result_over_input_and_steps() {
    let server = MockServer::start().await;
    mock_count(&server, 42, 3).await;
    let store = Arc::new(InMemoryWorkflowStore::new());
    let orch = orchestrator(store.clone()).await;
    register(
        &orch,
        "probe",
        workflow_with_result(
            &server.uri(),
            serde_json::json!({
                "item": "{input.item}",
                "count": "{steps.fetch.body.count}",
                "line": "item {input.item} has {steps.fetch.body.count}",
                "nested": ["{steps.fetch.body}"],
                // Registered straight into the store (no save check): still never read.
                "token": "{env.TOKEN}",
                "last": "{state.last}"
            }),
        ),
    )
    .await;

    let (task_id, summary) =
        run_with_summary(&orch, "probe", serde_json::json!({"item": 42})).await;

    assert_eq!(task_status(&orch, &task_id).await, TaskStatus::Completed);
    let context = kept_context(&store, &task_id).await;
    let result = &context["result"];
    assert_eq!(result["item"], 42);
    assert_eq!(result["count"], 3);
    assert_eq!(result["line"], "item 42 has 3");
    assert_eq!(result["nested"][0]["count"], 3);
    assert_eq!(result["token"], "{env.TOKEN}");
    assert!(result["last"].is_null(), "state read into result: {result}");
    assert_eq!(context["state"]["last"], 3, "the run did set the state");
    assert!(!context.to_string().contains("s3cret"));
    assert_eq!(summary["status"], "completed");
    assert_eq!(&summary["result"], result);
}

/// A `result` that names `env`, `state` or the legacy `context` is refused when the
/// workflow is saved (`prepare_agent_for_save`, which every host calls before it writes),
/// not first at run time.
#[tokio::test]
async fn t8668_a_result_naming_env_or_state_is_refused_at_registration() {
    let orch = orchestrator(Arc::new(InMemoryWorkflowStore::new())).await;
    let config = |result: Option<serde_json::Value>| {
        let mut def = workflow("http://127.0.0.1:9");
        if let Some(r) = result {
            def["result"] = r;
        }
        AgentConfig::WorkflowAgent(WorkflowAgentDefinition {
            name: "probe".into(),
            description: "test".into(),
            version: "0.1.0".into(),
            definition: def,
            input_schema: None,
            triggers: vec![],
            channels: None,
            connections: vec![],
            tools: None,
            memory: None,
            task: None,
        })
    };
    for (bad, namespace) in [
        (serde_json::json!({"t": "{env.TOKEN}"}), "env"),
        (serde_json::json!("Bearer {env.TOKEN}"), "env"),
        (serde_json::json!({"a": ["{state.last}"]}), "state"),
        (serde_json::json!("{state}"), "state"),
        (serde_json::json!({"t": "{context.TOKEN}"}), "context"),
    ] {
        let err = orch
            .prepare_agent_for_save(&mut config(Some(bad.clone())))
            .await
            .expect_err(&format!("{bad} must be refused"));
        assert!(err.contains(namespace), "{err}");
        assert!(
            !err.contains("TOKEN"),
            "the error repeats the template: {err}"
        );
    }
    for fine in [
        None,
        Some(serde_json::json!({"item": "{input.item}", "n": "{steps.fetch.body.count}"})),
        Some(serde_json::json!("plain text with {braces} and 7")),
    ] {
        orch.prepare_agent_for_save(&mut config(fine.clone()))
            .await
            .unwrap_or_else(|e| panic!("{fine:?} refused: {e}"));
    }
}

/// No template, no result: nothing at `context.result` and `null` in the summary (no
/// "last step" stand-in).
#[tokio::test]
async fn t8668_without_a_template_a_run_has_no_result() {
    let server = MockServer::start().await;
    mock_count(&server, 42, 3).await;
    let store = Arc::new(InMemoryWorkflowStore::new());
    let orch = orchestrator(store.clone()).await;
    register(&orch, "probe", workflow(&server.uri())).await;

    let (task_id, summary) =
        run_with_summary(&orch, "probe", serde_json::json!({"item": 42})).await;

    assert_eq!(task_status(&orch, &task_id).await, TaskStatus::Completed);
    assert!(kept_context(&store, &task_id).await.get("result").is_none());
    assert!(summary["result"].is_null(), "{summary}");
}

/// Two runs of one workflow each keep their own result.
#[tokio::test]
async fn t8668_each_run_keeps_its_own_result() {
    let server = MockServer::start().await;
    mock_count(&server, 1, 10).await;
    mock_count(&server, 2, 20).await;
    let store = Arc::new(InMemoryWorkflowStore::new());
    let orch = orchestrator(store.clone()).await;
    register(
        &orch,
        "probe",
        workflow_with_result(
            &server.uri(),
            serde_json::json!({"item": "{input.item}", "count": "{steps.fetch.body.count}"}),
        ),
    )
    .await;

    let first = run(&orch, "probe", serde_json::json!({"item": 1})).await;
    let second = run(&orch, "probe", serde_json::json!({"item": 2})).await;

    assert_eq!(
        kept_context(&store, &first).await["result"],
        serde_json::json!({"item": 1, "count": 10})
    );
    assert_eq!(
        kept_context(&store, &second).await["result"],
        serde_json::json!({"item": 2, "count": 20})
    );
}

/// A failed run has no result, even with a template.
#[tokio::test]
async fn t8668_a_failed_run_has_no_result() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let store = Arc::new(InMemoryWorkflowStore::new());
    let orch = orchestrator(store.clone()).await;
    register(
        &orch,
        "probe",
        workflow_with_result(&server.uri(), serde_json::json!({"item": "{input.item}"})),
    )
    .await;

    let (task_id, summary) = run_with_summary(&orch, "probe", serde_json::json!({"item": 7})).await;

    assert_eq!(task_status(&orch, &task_id).await, TaskStatus::Failed);
    assert!(kept_context(&store, &task_id).await.get("result").is_none());
    assert!(summary["result"].is_null(), "{summary}");
}

/// A run whose task was canceled has no result, even when its steps go on to finish.
#[tokio::test]
async fn t8668_a_canceled_run_has_no_result() {
    let server = MockServer::start().await;
    mock_count(&server, 42, 3).await;
    let store = Arc::new(InMemoryWorkflowStore::new());
    let orch = orchestrator(store.clone()).await;
    register(
        &orch,
        "probe",
        workflow_with_result(&server.uri(), serde_json::json!({"item": "{input.item}"})),
    )
    .await;

    let thread = orch
        .stores
        .thread_store
        .create_thread(distri_types::CreateThreadRequest {
            agent_id: "probe".to_string(),
            title: Some("canceled".into()),
            thread_id: None,
            attributes: None,
            user_id: None,
            external_id: None,
            channel_id: None,
        })
        .await
        .unwrap();
    let task_id = uuid::Uuid::new_v4().to_string();
    orch.stores
        .task_store
        .create_task(
            distri_types::stores::CreateTaskInput::local(&thread.id)
                .with_id(&task_id)
                .with_status(TaskStatus::Running),
        )
        .await
        .unwrap();
    orch.stores
        .task_store
        .cancel_task_cascade(&task_id)
        .await
        .unwrap();

    let mut ctx = ExecutorContext::default();
    ctx.orchestrator = Some(orch.clone());
    ctx.stores = Some(orch.stores.clone());
    ctx.agent_id = "probe".into();
    ctx.workspace_id = Some("ws-1".into());
    ctx.task_id = task_id.clone();
    ctx.thread_id = thread.id.clone();
    ctx.run_id = uuid::Uuid::new_v4().to_string();
    let msg = Message {
        role: MessageRole::User,
        parts: vec![Part::Text(serde_json::json!({"item": 42}).to_string())],
        ..Default::default()
    };
    let out = orch
        .execute("probe", msg, Arc::new(ctx), None)
        .await
        .expect("the run returns its summary");

    assert_eq!(task_status(&orch, &task_id).await, TaskStatus::Canceled);
    // The run was made and its steps ran to the end: the result path was reached.
    let state = store
        .get_run(&task_id)
        .await
        .unwrap()
        .expect("the run row exists");
    let fetch = store
        .get_step(&task_id, "fetch")
        .await
        .unwrap()
        .expect("fetch ran");
    assert_eq!(fetch.status, TaskStatus::Completed);
    assert_eq!(state.context["steps"]["fetch"]["body"]["count"], 3);
    assert!(
        state.context.get("result").is_none(),
        "canceled run kept a result: {}",
        state.context
    );
    let summary: serde_json::Value =
        serde_json::from_str(&out.content.expect("summary")).expect("summary JSON");
    assert!(summary["result"].is_null(), "{summary}");
}

/// `set_state` writes the workflow's shared state; its output carries the whole document
/// (`state`), which a result never does, through the step or through the bare `{steps}`.
#[tokio::test]
async fn t8668_a_result_never_carries_the_shared_state_document() {
    let server = MockServer::start().await;
    mock_count(&server, 42, 3).await;
    let store = Arc::new(InMemoryWorkflowStore::new());
    let orch = orchestrator(store.clone()).await;
    for template in [
        serde_json::json!({"remember": "{steps.remember}"}),
        serde_json::json!({"tally": "{steps.tally}"}),
        serde_json::json!("{steps}"),
        serde_json::json!({"s": "{steps.remember.state}"}),
    ] {
        let name = format!("probe-{}", uuid::Uuid::new_v4().simple());
        let mut definition = workflow_with_result(&server.uri(), template.clone());
        // A `for_each` set_state as well: its output is one `{set, state}` per item.
        definition["steps"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "id": "tally", "label": "Tally", "for_each": "{input.tags}",
                "kind": {"type": "set_state", "values": {"tag": "{item}"}}
            }));
        register(&orch, &name, definition).await;
        // Another run's entry, already in this workflow's shared document.
        let key = distri_types::WorkflowStateKey::new(Some("ws-1"), &name);
        orch.workflow_state_store
            .merge_state(&key, serde_json::json!({"other_run": "theirs-7731"}))
            .await
            .unwrap();

        let task_id = run(
            &orch,
            &name,
            serde_json::json!({"item": 42, "tags": ["a", "b"]}),
        )
        .await;

        assert_eq!(task_status(&orch, &task_id).await, TaskStatus::Completed);
        let context = kept_context(&store, &task_id).await;
        // The run did read and write the shared document, through both set_state steps.
        assert_eq!(context["state"]["other_run"], "theirs-7731");
        let tally = &context["steps"]["tally"];
        assert_eq!(tally.as_array().map(|a| a.len()), Some(2), "{tally}");
        assert!(tally.to_string().contains("theirs-7731"), "{tally}");
        let result = context.get("result").expect("a result").to_string();
        assert!(
            !result.contains("theirs-7731"),
            "{template}: the shared document reached the result: {result}"
        );
        // The step's own write (`set`) is still there.
        if template != serde_json::json!({"s": "{steps.remember.state}"}) {
            assert!(result.contains("\"set\""), "{template}: {result}");
        }
    }
}

/// A resumed run that errors before it completes loses the result an earlier completion
/// left in its kept context.
#[tokio::test]
async fn t8668_a_resumed_run_that_errors_keeps_no_earlier_result() {
    let store = Arc::new(InMemoryWorkflowStore::new());
    let orch = orchestrator(store.clone()).await;
    // A cycle: the driver refuses it, so the run errors.
    let definition: distri_workflow::WorkflowDefinition =
        serde_json::from_value(serde_json::json!({
            "id": "loop",
            "steps": [
                {"id": "a", "label": "A", "depends_on": ["b"],
                 "kind": {"type": "set_state", "values": {"x": 1}}},
                {"id": "b", "label": "B", "depends_on": ["a"],
                 "kind": {"type": "set_state", "values": {"y": 1}}}
            ],
            "result": {"done": true}
        }))
        .unwrap();
    register(&orch, "loop", serde_json::to_value(&definition).unwrap()).await;
    let task_id = uuid::Uuid::new_v4().to_string();
    let thread_id = uuid::Uuid::new_v4().to_string();
    store
        .create_run(
            distri_workflow::WorkflowExecutionState::new(
                &task_id, "loop", &thread_id, "user", definition,
            )
            .with_context(serde_json::json!({"steps": {}, "result": {"done": "stale"}})),
        )
        .await
        .unwrap();

    let mut ctx = ExecutorContext::default();
    ctx.orchestrator = Some(orch.clone());
    ctx.stores = Some(orch.stores.clone());
    ctx.agent_id = "loop".into();
    ctx.workspace_id = Some("ws-1".into());
    ctx.task_id = task_id.clone();
    ctx.thread_id = thread_id;
    ctx.run_id = uuid::Uuid::new_v4().to_string();
    let msg = Message {
        role: MessageRole::User,
        parts: vec![Part::Text("{}".into())],
        ..Default::default()
    };
    assert!(orch
        .execute("loop", msg, Arc::new(ctx), None)
        .await
        .is_err());
    let context = kept_context(&store, &task_id).await;
    assert!(
        context.get("result").is_none(),
        "an earlier result survived: {context}"
    );
}

/// An `api_call` step's error never repeats its URL (a token in a query string stays out of
/// the run's error, the callback and the run page), and an upstream body is cut after about
/// 1 KB.
#[tokio::test]
async fn t8668_api_call_errors_drop_the_url_and_cap_the_body() {
    // Port 1: nothing listens, so the request fails to connect.
    let refused = serde_json::json!({
        "id": "probe",
        "steps": [{"id": "fetch", "label": "Fetch", "depends_on": ["check"],
                   "kind": {"type": "api_call", "method": "GET",
                            "url": "http://127.0.0.1:1/items?token=tok-55aa-secret"}},
                  {"id": "check", "label": "Check",
                   "kind": {"type": "api_call", "method": "GET", "expect_status": [200],
                            "url": "http://127.0.0.1:1/health?token=tok-55aa-secret"}}]
    });
    let store = Arc::new(InMemoryWorkflowStore::new());
    let orch = orchestrator(store.clone()).await;
    register(&orch, "refused", refused).await;
    let task_id = run(&orch, "refused", serde_json::json!({})).await;
    assert_eq!(task_status(&orch, &task_id).await, TaskStatus::Failed);
    let fetch = store.get_step(&task_id, "fetch").await.unwrap().unwrap();
    let error = fetch.error.expect("fetch failed");
    assert!(error.starts_with("Request failed"), "{error}");
    assert!(
        !error.contains("tok-55aa-secret") && !error.contains("127.0.0.1"),
        "{error}"
    );
    // A probe reports the failure as data, without the URL.
    let check = store.get_step(&task_id, "check").await.unwrap().unwrap();
    let probe = check.result.expect("probe result").to_string();
    assert!(probe.contains("\"ok\":false"), "{probe}");
    assert!(!probe.contains("tok-55aa-secret"), "{probe}");

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(500)
                .set_body_json(serde_json::json!({"detail": "é".repeat(5000)})),
        )
        .mount(&server)
        .await;
    let big = serde_json::json!({
        "id": "big",
        "steps": [{"id": "fetch", "label": "Fetch",
                   "kind": {"type": "api_call", "method": "GET",
                            "url": format!("{}/items", server.uri())}}]
    });
    register(&orch, "big", big).await;
    let task_id = run(&orch, "big", serde_json::json!({})).await;
    let error = store
        .get_step(&task_id, "fetch")
        .await
        .unwrap()
        .unwrap()
        .error
        .expect("fetch failed");
    assert!(error.starts_with("HTTP 500"), "{error}");
    assert!(error.len() < 1200, "{} bytes", error.len());
    assert!(error.ends_with('…'), "{error}");
}
