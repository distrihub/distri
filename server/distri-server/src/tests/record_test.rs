//! The record API (`routes::record`): an external runtime writes threads,
//! tasks and messages without an agent run, and follows a thread live.
//!
//! Each test builds the sqlite-backed orchestrator the other route tests use
//! and drives the routes through the actix test harness.

#[cfg(test)]
mod tests {
    use crate::routes::record::{thread_events_sse, ThreadEvent, THREAD_EVENTS};
    use actix_web::body::MessageBody;
    use actix_web::{test, web, App};
    use distri_core::initialize_stores;
    use distri_core::AgentOrchestratorBuilder;
    use distri_shared::configuration::{
        DbConnectionConfig, MetadataStoreConfig, ServerConfig, StoreConfig,
    };
    use distri_shared::{Message, TaskStatus};
    use futures_util::StreamExt as _;
    use serde_json::{json, Value};
    use std::sync::Arc;
    use std::time::Duration;

    fn test_store_config() -> StoreConfig {
        let db_name = uuid::Uuid::new_v4();
        let db_url = format!("file:{}?mode=memory&cache=shared", db_name);
        StoreConfig {
            metadata: MetadataStoreConfig {
                db_config: Some(DbConnectionConfig {
                    database_url: db_url,
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    async fn make_orchestrator() -> Arc<distri_core::agent::AgentOrchestrator> {
        let config = test_store_config();
        let stores = initialize_stores(&config).await.expect("stores");
        Arc::new(
            AgentOrchestratorBuilder::default()
                .with_store_config(config)
                .with_stores(stores)
                .build()
                .await
                .expect("orchestrator"),
        )
    }

    async fn app(
        orchestrator: Arc<distri_core::agent::AgentOrchestrator>,
    ) -> impl actix_web::dev::Service<
        actix_http::Request,
        Response = actix_web::dev::ServiceResponse,
        Error = actix_web::Error,
    > {
        test::init_service(
            App::new()
                .app_data(web::Data::new(ServerConfig::default()))
                .configure(|cfg| {
                    cfg.app_data(web::Data::new(orchestrator))
                        .service(web::scope("/v1").configure(crate::routes::distri));
                }),
        )
        .await
    }

    async fn post<S>(app: &S, uri: &str, body: Value) -> (u16, Value)
    where
        S: actix_web::dev::Service<
            actix_http::Request,
            Response = actix_web::dev::ServiceResponse,
            Error = actix_web::Error,
        >,
    {
        let req = test::TestRequest::post()
            .uri(uri)
            .set_json(body)
            .to_request();
        let resp = test::call_service(app, req).await;
        let status = resp.status().as_u16();
        (status, test::read_body_json(resp).await)
    }

    async fn get<S>(app: &S, uri: &str) -> (u16, Value)
    where
        S: actix_web::dev::Service<
            actix_http::Request,
            Response = actix_web::dev::ServiceResponse,
            Error = actix_web::Error,
        >,
    {
        let req = test::TestRequest::get().uri(uri).to_request();
        let resp = test::call_service(app, req).await;
        let status = resp.status().as_u16();
        (status, test::read_body_json(resp).await)
    }

    async fn patch<S>(app: &S, uri: &str, body: Value) -> (u16, Value)
    where
        S: actix_web::dev::Service<
            actix_http::Request,
            Response = actix_web::dev::ServiceResponse,
            Error = actix_web::Error,
        >,
    {
        let req = test::TestRequest::patch()
            .uri(uri)
            .set_json(body)
            .to_request();
        let resp = test::call_service(app, req).await;
        let status = resp.status().as_u16();
        (status, test::read_body_json(resp).await)
    }

    /// A thread and a working task on it, the way the hub starts a session.
    async fn thread_and_task<S>(app: &S) -> (String, String)
    where
        S: actix_web::dev::Service<
            actix_http::Request,
            Response = actix_web::dev::ServiceResponse,
            Error = actix_web::Error,
        >,
    {
        let external_id = format!("session-{}", uuid::Uuid::new_v4());
        let (status, thread) = post(
            app,
            "/v1/threads",
            json!({
                "external_id": external_id,
                "title": "Recorded session",
                "agent_id": "claude-code",
                "metadata": {"node": "azbuild1"}
            }),
        )
        .await;
        assert_eq!(status, 201, "{thread}");
        let thread_id = thread["id"].as_str().unwrap().to_string();
        let (status, task) = post(
            app,
            &format!("/v1/threads/{thread_id}/tasks"),
            json!({"agent_id": "claude-code", "name": "turn 1", "metadata": {"to": "hub"}}),
        )
        .await;
        assert_eq!(status, 201, "{task}");
        (thread_id, task["id"].as_str().unwrap().to_string())
    }

    // ── POST /v1/threads ────────────────────────────────────────────────

    #[actix_web::test]
    async fn create_thread_is_idempotent_on_external_id_and_listable_by_it() {
        let app = app(make_orchestrator().await).await;
        let external_id = format!("session-{}", uuid::Uuid::new_v4());
        let body = json!({
            "external_id": external_id,
            "title": "Recorded session",
            "agent_id": "claude-code",
            "metadata": {"node": "azbuild1", "n": 1}
        });

        let (status, created) = post(&app, "/v1/threads", body.clone()).await;
        assert_eq!(status, 201, "{created}");
        assert_eq!(created["external_id"], external_id);
        assert_eq!(created["title"], "Recorded session");
        assert_eq!(created["agent_id"], "claude-code");
        assert_eq!(created["metadata"]["node"], "azbuild1");

        let (status, again) = post(&app, "/v1/threads", body).await;
        assert_eq!(status, 200, "{again}");
        assert_eq!(again["id"], created["id"], "the same thread comes back");

        let (status, listed) = get(&app, &format!("/v1/threads?external_id={external_id}")).await;
        assert_eq!(status, 200, "{listed}");
        assert_eq!(listed["total"], 1, "{listed}");
        assert_eq!(listed["threads"][0]["id"], created["id"]);
        assert_eq!(listed["threads"][0]["external_id"], external_id);

        // Without an external_id every create is a new thread.
        let (s1, a) = post(&app, "/v1/threads", json!({"agent_id": "claude-code"})).await;
        let (s2, b) = post(&app, "/v1/threads", json!({"agent_id": "claude-code"})).await;
        assert_eq!((s1, s2), (201, 201));
        assert_ne!(a["id"], b["id"]);
    }

    // ── POST /v1/threads/{thread_id}/tasks ──────────────────────────────

    #[actix_web::test]
    async fn create_task_is_working_idempotent_on_id_and_scoped_to_its_thread() {
        let app = app(make_orchestrator().await).await;
        let (thread_id, _) = thread_and_task(&app).await;
        let task_id = format!("task-{}", uuid::Uuid::new_v4());
        let body = json!({
            "id": task_id,
            "agent_id": "claude-code",
            "name": "Fix the build",
            "metadata": {"to": "hub", "turn": 2}
        });

        let (status, task) = post(
            &app,
            &format!("/v1/threads/{thread_id}/tasks"),
            body.clone(),
        )
        .await;
        assert_eq!(status, 201, "{task}");
        assert_eq!(task["id"], task_id);
        assert_eq!(task["thread_id"], thread_id);
        assert_eq!(task["status"], "working");
        assert_eq!(task["agent_id"], "claude-code");
        assert_eq!(task["name"], "Fix the build");
        assert_eq!(task["metadata"]["turn"], 2);
        assert!(task["created_at"].is_i64());

        let (status, again) = post(
            &app,
            &format!("/v1/threads/{thread_id}/tasks"),
            body.clone(),
        )
        .await;
        assert_eq!(status, 200, "{again}");
        assert_eq!(again["id"], task_id);
        assert_eq!(
            again["metadata"]["to"], "hub",
            "read back from the store: {again}"
        );

        // The task row is what the existing task route sees too.
        let (status, existing) = get(&app, &format!("/v1/tasks/{task_id}")).await;
        assert_eq!(status, 200, "{existing}");
        assert_eq!(existing["status"], "running");

        let (status, missing) = post(&app, "/v1/threads/no-such-thread/tasks", body.clone()).await;
        assert_eq!(status, 404, "{missing}");

        let (_, other) = post(&app, "/v1/threads", json!({"agent_id": "claude-code"})).await;
        let (status, conflict) = post(
            &app,
            &format!("/v1/threads/{}/tasks", other["id"].as_str().unwrap()),
            body,
        )
        .await;
        assert_eq!(status, 409, "{conflict}");

        // agent_id defaults to the thread's; metadata to `{}`.
        let (status, bare) = post(&app, &format!("/v1/threads/{thread_id}/tasks"), json!({})).await;
        assert_eq!(status, 201, "{bare}");
        assert_eq!(bare["agent_id"], "claude-code");
        assert_eq!(bare["metadata"], json!({}));

        let (status, bad) = post(
            &app,
            &format!("/v1/threads/{thread_id}/tasks"),
            json!({"metadata": "not an object"}),
        )
        .await;
        assert_eq!(status, 400, "{bad}");
    }

    // ── POST /v1/tasks/{task_id}/messages ───────────────────────────────

    #[actix_web::test]
    async fn append_message_stores_it_and_publishes_it_on_the_task() {
        let orchestrator = make_orchestrator().await;
        let app = app(orchestrator.clone()).await;
        let (thread_id, task_id) = thread_and_task(&app).await;

        let (status, stored) = post(
            &app,
            &format!("/v1/tasks/{task_id}/messages"),
            json!({"message": {"role": "user", "parts": [{"part_type": "text", "data": "Fix the build"}]}}),
        )
        .await;
        assert_eq!(status, 201, "{stored}");
        let message_id = stored["id"].as_str().expect("id filled in").to_string();
        assert!(stored["created_at"].is_i64(), "{stored}");
        assert_eq!(stored["role"], "user");

        let tool = json!({"message": {
            "id": "m-tool",
            "role": "assistant",
            "parts": [
                {"part_type": "tool_call", "data": {"tool_call_id": "c1", "tool_name": "Bash", "input": {"command": "ls"}}},
                {"part_type": "data", "data": {"k": 1}}
            ]
        }});
        let (status, stored_tool) =
            post(&app, &format!("/v1/tasks/{task_id}/messages"), tool).await;
        assert_eq!(status, 201, "{stored_tool}");
        assert_eq!(stored_tool["id"], "m-tool");

        let (status, result) = post(
            &app,
            &format!("/v1/tasks/{task_id}/messages"),
            json!({"message": {"role": "tool", "parts": [
                {"part_type": "tool_result", "data": {"tool_call_id": "c1", "tool_name": "Bash", "parts": [{"part_type": "text", "data": "a b"}]}}
            ]}}),
        )
        .await;
        assert_eq!(status, 201, "{result}");

        // Stored on the task: the thread's message history has all three.
        let (status, history) = get(&app, &format!("/v1/threads/{thread_id}/messages")).await;
        assert_eq!(status, 200, "{history}");
        let text = history.to_string();
        assert!(text.contains(&message_id), "{history}");
        assert!(text.contains("m-tool"), "{history}");

        // Published on the task's broadcaster: a subscriber replays the
        // in-process log and sees each as one `message_recorded` event.
        let mut events = orchestrator
            .broadcaster()
            .subscribe(&task_id)
            .await
            .unwrap();
        let mut recorded = Vec::new();
        while let Ok(Some(ev)) =
            tokio::time::timeout(Duration::from_millis(200), events.next()).await
        {
            if let distri_shared::AgentEventType::MessageRecorded { message } = ev.event {
                assert_eq!(ev.task_id, task_id);
                assert_eq!(ev.thread_id, thread_id);
                recorded.push(message.id);
            }
        }
        assert_eq!(recorded.len(), 3, "{recorded:?}");
        assert_eq!(recorded[0], message_id);
        assert_eq!(recorded[1], "m-tool");

        // The short part form is accepted and comes back in the wire form.
        let (status, short) = post(
            &app,
            &format!("/v1/tasks/{task_id}/messages"),
            json!({"message": {"id": "m-short", "role": "assistant", "parts": [
                {"Text": "short"},
                {"ToolResult": {"tool_call_id": "c1", "result": {"ok": true}}}
            ]}}),
        )
        .await;
        assert_eq!(status, 201, "{short}");
        assert_eq!(
            short["parts"][0],
            json!({"part_type": "text", "data": "short"})
        );
        assert_eq!(short["parts"][1]["part_type"], "tool_result");
        assert_eq!(short["parts"][1]["data"]["parts"][0]["data"]["ok"], true);

        let (status, empty) = post(
            &app,
            &format!("/v1/tasks/{task_id}/messages"),
            json!({"message": {"role": "user", "parts": []}}),
        )
        .await;
        assert_eq!(status, 400, "{empty}");

        let (status, bad) = post(
            &app,
            &format!("/v1/tasks/{task_id}/messages"),
            json!({"message": {"role": "narrator", "parts": [{"Text": "x"}]}}),
        )
        .await;
        assert_eq!(status, 400, "{bad}");

        let (status, missing) = post(
            &app,
            "/v1/tasks/no-such-task/messages",
            json!({"message": {"role": "user", "parts": [{"part_type": "text", "data": "x"}]}}),
        )
        .await;
        assert_eq!(status, 404, "{missing}");
    }

    // ── PATCH /v1/tasks/{task_id} ───────────────────────────────────────

    #[actix_web::test]
    async fn set_status_updates_the_task_and_ends_its_event_stream_on_terminal() {
        let orchestrator = make_orchestrator().await;
        let app = app(orchestrator.clone()).await;
        let (_, task_id) = thread_and_task(&app).await;

        let (status, task) = patch(
            &app,
            &format!("/v1/tasks/{task_id}"),
            json!({"status": "input-required", "reason": "asked the person"}),
        )
        .await;
        assert_eq!(status, 200, "{task}");
        assert_eq!(task["status"], "input-required");
        assert_eq!(
            orchestrator
                .stores
                .task_store
                .get_task(&task_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            TaskStatus::InputRequired
        );

        // The schema spelling is accepted too.
        let (status, task) = patch(
            &app,
            &format!("/v1/tasks/{task_id}"),
            json!({"status": "running"}),
        )
        .await;
        assert_eq!(status, 200, "{task}");
        assert_eq!(task["status"], "working");

        let (status, bad) = patch(
            &app,
            &format!("/v1/tasks/{task_id}"),
            json!({"status": "done"}),
        )
        .await;
        assert_eq!(status, 400, "{bad}");

        let (status, missing) = patch(
            &app,
            "/v1/tasks/no-such-task",
            json!({"status": "completed"}),
        )
        .await;
        assert_eq!(status, 404, "{missing}");

        let (status, task) = patch(
            &app,
            &format!("/v1/tasks/{task_id}"),
            json!({"status": "completed", "reason": "turn done"}),
        )
        .await;
        assert_eq!(status, 200, "{task}");
        assert_eq!(task["status"], "completed");

        // The task's own stream closes on the terminal status, as after a run.
        let events = orchestrator
            .broadcaster()
            .follow_stream(&task_id)
            .await
            .unwrap();
        let events: Vec<_> = tokio::time::timeout(Duration::from_secs(2), events.collect())
            .await
            .expect("the stream ends");
        let kinds: Vec<&str> = events.iter().map(|e| e.event.wire_type()).collect();
        assert!(kinds.contains(&"task_status_changed"), "{kinds:?}");
        assert_eq!(kinds.last(), Some(&"run_finished"), "{kinds:?}");
    }

    // ── GET /v1/tasks ───────────────────────────────────────────────────

    #[actix_web::test]
    async fn list_tasks_filters_by_thread_status_and_to() {
        let app = app(make_orchestrator().await).await;
        let (thread_id, task_id) = thread_and_task(&app).await;
        let (_, other_task) = post(
            &app,
            &format!("/v1/threads/{thread_id}/tasks"),
            json!({"name": "for someone else", "metadata": {"to": "someone-else"}}),
        )
        .await;
        let other_task = other_task["id"].as_str().unwrap().to_string();

        let (status, hub) = get(&app, &format!("/v1/tasks?thread_id={thread_id}&to=hub")).await;
        assert_eq!(status, 200, "{hub}");
        let hub = hub.as_array().unwrap();
        assert_eq!(hub.len(), 1, "{hub:?}");
        assert_eq!(hub[0]["id"], task_id);
        assert_eq!(hub[0]["agent_id"], "claude-code");
        assert_eq!(hub[0]["title"], "turn 1");
        assert_eq!(hub[0]["metadata"]["to"], "hub");

        for spelling in ["working", "running"] {
            let (status, working) = get(
                &app,
                &format!("/v1/tasks?thread_id={thread_id}&status={spelling}"),
            )
            .await;
            assert_eq!(status, 200, "{working}");
            assert_eq!(
                working.as_array().unwrap().len(),
                2,
                "{spelling}: {working}"
            );
        }

        patch(
            &app,
            &format!("/v1/tasks/{other_task}"),
            json!({"status": "completed"}),
        )
        .await;
        let (_, completed) = get(
            &app,
            &format!("/v1/tasks?thread_id={thread_id}&status=completed"),
        )
        .await;
        let completed = completed.as_array().unwrap();
        assert_eq!(completed.len(), 1, "{completed:?}");
        assert_eq!(completed[0]["id"], other_task);

        let (_, none) = get(&app, &format!("/v1/tasks?thread_id={thread_id}&to=nobody")).await;
        assert_eq!(none.as_array().unwrap().len(), 0);

        // from= matches the task's agent.
        post(
            &app,
            &format!("/v1/threads/{thread_id}/tasks"),
            json!({"agent_id": "hub", "name": "from the hub", "metadata": {"to": "claude-code"}}),
        )
        .await;
        let (_, from_hub) = get(&app, &format!("/v1/tasks?thread_id={thread_id}&from=hub")).await;
        let from_hub = from_hub.as_array().unwrap();
        assert_eq!(from_hub.len(), 1, "{from_hub:?}");
        assert_eq!(from_hub[0]["title"], "from the hub");
        let (_, from_cc) = get(
            &app,
            &format!("/v1/tasks?thread_id={thread_id}&from=claude-code"),
        )
        .await;
        assert_eq!(from_cc.as_array().unwrap().len(), 2, "{from_cc}");
        let (_, both) = get(
            &app,
            &format!("/v1/tasks?thread_id={thread_id}&from=hub&to=claude-code"),
        )
        .await;
        assert_eq!(both.as_array().unwrap().len(), 1, "{both}");
        let (_, nobody) = get(
            &app,
            &format!("/v1/tasks?thread_id={thread_id}&from=nobody"),
        )
        .await;
        assert_eq!(nobody.as_array().unwrap().len(), 0);
    }

    // ── POST /v1/threads/{thread_id}/messages ───────────────────────────

    #[actix_web::test]
    async fn thread_message_without_a_task_is_stored_shown_and_streamed() {
        let orchestrator = make_orchestrator().await;
        let app = app(orchestrator.clone()).await;
        let (thread_id, task_id) = thread_and_task(&app).await;

        let (status, note) = post(
            &app,
            &format!("/v1/threads/{thread_id}/messages"),
            json!({"message": {"id": "note-1", "role": "user", "parts": [{"Text": "a note on the thread"}]}}),
        )
        .await;
        assert_eq!(status, 201, "{note}");
        assert_eq!(note["id"], "note-1");
        assert_eq!(
            note["parts"][0],
            json!({"part_type": "text", "data": "a note on the thread"})
        );

        // In the thread's messages, and not as a task of the thread.
        let (status, history) = get(&app, &format!("/v1/threads/{thread_id}/messages")).await;
        assert_eq!(status, 200, "{history}");
        assert!(history.to_string().contains("note-1"), "{history}");
        let (_, tasks) = get(&app, &format!("/v1/tasks?thread_id={thread_id}")).await;
        let ids: Vec<&str> = tasks
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec![task_id.as_str()], "{tasks}");
        // The thread stays not-live because of it.
        let (_, thread) = get(&app, &format!("/v1/threads/{thread_id}")).await;
        assert_eq!(thread["active_task_id"], task_id, "{thread}");

        // On the thread's events with no task id, replayed and live.
        let req = test::TestRequest::get()
            .uri(&format!("/v1/threads/{thread_id}/events"))
            .to_request();
        let resp = test::call_service(&app, req).await;
        let body = resp.into_body();
        post(
            &app,
            &format!("/v1/threads/{thread_id}/messages"),
            json!({"message": {"id": "note-2", "role": "assistant", "parts": [{"Text": "live note"}]}}),
        )
        .await;
        let text = read_sse_until(body, "id: note-2", Duration::from_secs(2)).await;
        let got = frames(&text);
        let note1 = got
            .iter()
            .find(|(_, id, _)| id == "note-1")
            .expect("replayed");
        assert_eq!(note1.0, "message");
        assert!(note1.2["task_id"].is_null(), "{}", note1.2);
        assert_eq!(note1.2["thread_id"], thread_id);
        let note2 = got.iter().find(|(_, id, _)| id == "note-2").expect("live");
        assert!(note2.2["task_id"].is_null(), "{}", note2.2);

        let (status, missing) = post(
            &app,
            "/v1/threads/no-such-thread/messages",
            json!({"message": {"role": "user", "parts": [{"Text": "x"}]}}),
        )
        .await;
        assert_eq!(status, 404, "{missing}");
        let (status, empty) = post(
            &app,
            &format!("/v1/threads/{thread_id}/messages"),
            json!({"message": {"role": "user", "parts": []}}),
        )
        .await;
        assert_eq!(status, 400, "{empty}");
    }

    // ── GET /v1/tasks/{task_id} ─────────────────────────────────────────

    #[actix_web::test]
    async fn get_task_carries_the_recorded_fields() {
        let app = app(make_orchestrator().await).await;
        let (thread_id, task_id) = thread_and_task(&app).await;
        let (status, task) = get(&app, &format!("/v1/tasks/{task_id}")).await;
        assert_eq!(status, 200, "{task}");
        assert_eq!(task["thread_id"], thread_id);
        assert_eq!(task["status"], "running");
        assert_eq!(task["agent_id"], "claude-code");
        assert_eq!(task["title"], "turn 1");
        assert_eq!(task["metadata"]["to"], "hub");
        let (status, _) = get(&app, "/v1/tasks/no-such-task").await;
        assert_eq!(status, 404);
    }

    // ── GET /v1/threads/{thread_id}/events ──────────────────────────────

    /// Reads SSE frames off a live body until the text so far contains
    /// `needle` or the timeout passes.
    async fn read_sse_until<B>(body: B, needle: &str, timeout: Duration) -> String
    where
        B: MessageBody + Unpin,
    {
        let mut body = body;
        let mut text = String::new();
        let deadline = tokio::time::Instant::now() + timeout;
        while !text.contains(needle) {
            let next =
                futures_util::future::poll_fn(|cx| std::pin::Pin::new(&mut body).poll_next(cx));
            match tokio::time::timeout_at(deadline, next).await {
                Ok(Some(Ok(chunk))) => text.push_str(&String::from_utf8_lossy(&chunk)),
                Ok(Some(Err(_))) | Ok(None) => break,
                Err(_) => break,
            }
        }
        text
    }

    /// Splits an SSE body into `(event, id, data)` frames.
    fn frames(text: &str) -> Vec<(String, String, Value)> {
        text.split("\n\n")
            .filter(|frame| frame.contains("data:"))
            .map(|frame| {
                let mut event = String::new();
                let mut id = String::new();
                let mut data = String::new();
                for line in frame.lines() {
                    if let Some(v) = line.strip_prefix("event: ") {
                        event = v.to_string();
                    } else if let Some(v) = line.strip_prefix("id: ") {
                        id = v.to_string();
                    } else if let Some(v) = line.strip_prefix("data: ") {
                        data.push_str(v);
                    }
                }
                (
                    event,
                    id,
                    serde_json::from_str(&data).unwrap_or(Value::Null),
                )
            })
            .collect()
    }

    #[actix_web::test]
    async fn thread_events_replay_after_an_id_then_follow_live() {
        let app = app(make_orchestrator().await).await;
        let (thread_id, task_id) = thread_and_task(&app).await;
        let mut ids = Vec::new();
        for n in 1..=3 {
            let (_, m) = post(
                &app,
                &format!("/v1/tasks/{task_id}/messages"),
                json!({"message": {"id": format!("m{n}"), "role": "user", "parts": [{"part_type": "text", "data": format!("message {n}")}]}}),
            )
            .await;
            ids.push(m["id"].as_str().unwrap().to_string());
        }

        // Full replay: the task's creation status, then the three messages.
        let req = test::TestRequest::get()
            .uri(&format!("/v1/threads/{thread_id}/events"))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200);
        assert_eq!(
            resp.headers()
                .get("content-type")
                .unwrap()
                .to_str()
                .unwrap(),
            "text/event-stream"
        );
        let text = read_sse_until(resp.into_body(), "id: m3", Duration::from_secs(2)).await;
        let got = frames(&text);
        assert_eq!(got.len(), 4, "{text}");
        assert_eq!(got[0].0, "status");
        assert_eq!(got[0].2["status"], "working");
        assert_eq!(got[0].2["task_id"], task_id);
        assert_eq!(
            got[1],
            ("message".to_string(), "m1".to_string(), got[1].2.clone())
        );
        assert_eq!(got[1].2["message"]["id"], "m1");
        assert_eq!(got[1].2["thread_id"], thread_id);
        assert_eq!(got[3].1, "m3");

        // Resume after m1: m2, m3, then what arrives live on any task.
        let req = test::TestRequest::get()
            .uri(&format!("/v1/threads/{thread_id}/events?after=m1"))
            .to_request();
        let resp = test::call_service(&app, req).await;
        let body = resp.into_body();
        let (_, second) = post(
            &app,
            &format!("/v1/threads/{thread_id}/tasks"),
            json!({"name": "turn 2", "metadata": {"to": "hub"}}),
        )
        .await;
        let second_task = second["id"].as_str().unwrap().to_string();
        post(
            &app,
            &format!("/v1/tasks/{second_task}/messages"),
            json!({"message": {"id": "m4", "role": "assistant", "parts": [{"part_type": "text", "data": "live"}]}}),
        )
        .await;
        patch(
            &app,
            &format!("/v1/tasks/{second_task}"),
            json!({"status": "completed"}),
        )
        .await;
        let text = read_sse_until(body, "\"completed\"", Duration::from_secs(2)).await;
        let got = frames(&text);
        let summary: Vec<(String, String)> = got
            .iter()
            .map(|(e, id, _)| (e.clone(), id.clone()))
            .collect();
        assert_eq!(
            summary[0],
            ("message".to_string(), "m2".to_string()),
            "{text}"
        );
        assert_eq!(
            summary[1],
            ("message".to_string(), "m3".to_string()),
            "{text}"
        );
        assert_eq!(summary[2].0, "status", "{text}");
        assert_eq!(got[2].2["task_id"], second_task);
        assert_eq!(got[2].2["status"], "working");
        assert_eq!(
            summary[3],
            ("message".to_string(), "m4".to_string()),
            "{text}"
        );
        assert_eq!(got[4].2["status"], "completed", "{text}");
        assert_eq!(got.len(), 5, "{text}");

        // An unknown `after` replays everything; an unknown thread is 404.
        let req = test::TestRequest::get()
            .uri(&format!("/v1/threads/{thread_id}/events?after=never-seen"))
            .to_request();
        let resp = test::call_service(&app, req).await;
        let text = read_sse_until(resp.into_body(), "id: m1", Duration::from_secs(2)).await;
        assert!(text.contains("id: m1"), "{text}");

        let req = test::TestRequest::get()
            .uri("/v1/threads/no-such-thread/events")
            .to_request();
        assert_eq!(test::call_service(&app, req).await.status(), 404);
    }

    #[actix_web::test]
    async fn thread_events_send_a_heartbeat_comment_when_idle() {
        use actix_web::Responder as _;
        let (_tx, rx) = tokio::sync::broadcast::channel::<ThreadEvent>(4);
        let sse = thread_events_sse(Vec::new(), rx, Duration::from_millis(50));
        let req = test::TestRequest::get().to_http_request();
        let resp = sse.respond_to(&req).map_into_boxed_body();
        let text = read_sse_until(resp.into_body(), ":", Duration::from_secs(2)).await;
        assert!(
            text.trim_start().starts_with(':'),
            "a comment line: {text:?}"
        );
    }

    #[actix_web::test]
    async fn thread_events_live_skip_what_the_replay_carried() {
        let thread_id = format!("th-{}", uuid::Uuid::new_v4());
        let rx = THREAD_EVENTS.subscribe(&thread_id);
        let message = Message::user("once".into(), None);
        let event = ThreadEvent::Message {
            thread_id: thread_id.clone(),
            task_id: Some("t".into()),
            message: message.clone(),
        };
        // Published between subscribe and the history read: in both.
        THREAD_EVENTS.publish(event.clone());
        THREAD_EVENTS.publish(ThreadEvent::Status {
            id: "s-live".into(),
            thread_id: thread_id.clone(),
            task_id: "t".into(),
            status: "completed".into(),
            reason: None,
            at: 1,
        });
        use actix_web::Responder as _;
        let sse = thread_events_sse(vec![event], rx, Duration::from_secs(10));
        let req = test::TestRequest::get().to_http_request();
        let resp = sse.respond_to(&req).map_into_boxed_body();
        let text = read_sse_until(resp.into_body(), "s-live", Duration::from_secs(2)).await;
        let ids: Vec<String> = frames(&text).into_iter().map(|(_, id, _)| id).collect();
        assert_eq!(
            ids,
            vec![message.id.clone(), "s-live".to_string()],
            "{text}"
        );
    }
}
