//! Task fields (title, kind, agent, tags, started_by, via, n) on the sqlite
//! store, and `TaskStore::list_tasks_filtered` running `GET /v1/tasks`'s
//! filters in SQL.

#[cfg(test)]
#[cfg(feature = "sqlite")]
mod tests {
    use crate::diesel_store::DieselStoreBuilder;
    use distri_types::stores::{CreateTaskInput, TaskListFilter, TaskStore, ThreadStore};
    use distri_types::{CreateThreadRequest, Task, TaskFields, TaskStatus};
    use serde_json::json;

    type Store = DieselStoreBuilder<crate::diesel_store::SqliteConnectionWrapper>;

    async fn test_store() -> Store {
        let db_name = uuid::Uuid::new_v4();
        let db_url = format!("file:{}?mode=memory&cache=shared", db_name);
        DieselStoreBuilder::sqlite(&db_url, 1)
            .await
            .expect("Failed to create test store")
    }

    async fn thread(store: &Store) -> String {
        store
            .thread_store()
            .create_thread(CreateThreadRequest {
                agent_id: "lessons".to_string(),
                title: Some("t".to_string()),
                thread_id: None,
                attributes: None,
                user_id: None,
                external_id: None,
                channel_id: None,
            })
            .await
            .expect("create thread")
            .id
    }

    fn fields(kind: &str, tags: &[&str]) -> TaskFields {
        TaskFields {
            title: Some(format!("{kind} task")),
            kind: Some(kind.to_string()),
            agent_id: Some(format!("{kind}_agent")),
            tags: tags.iter().map(|t| t.to_string()).collect(),
            started_by: Some("user:api:t1".into()),
            via: Some("api".into()),
        }
    }

    async fn list(store: &Store, filter: TaskListFilter) -> Vec<String> {
        let mut ids: Vec<String> = store
            .task_store()
            .list_tasks_filtered(&TaskListFilter {
                limit: if filter.limit == 0 { 50 } else { filter.limit },
                ..filter
            })
            .await
            .expect("list")
            .into_iter()
            .map(|(t, _)| t.id)
            .collect();
        ids.sort();
        ids
    }

    fn sorted(tasks: &[&Task]) -> Vec<String> {
        let mut ids: Vec<String> = tasks.iter().map(|t| t.id.clone()).collect();
        ids.sort();
        ids
    }

    #[tokio::test]
    async fn fields_round_trip_and_numbers_rise() {
        let store = test_store().await;
        let tasks = store.task_store();
        let th = thread(&store).await;
        let a = tasks
            .create_task(CreateTaskInput::local(&th).with_fields(fields("lessons", &["unit:3"])))
            .await
            .unwrap();
        let b = tasks.create_task(CreateTaskInput::local(&th)).await.unwrap();
        assert_eq!((a.n, b.n), (Some(1), Some(2)));

        let read = tasks.get_task(&a.id).await.unwrap().unwrap();
        assert_eq!(read.title.as_deref(), Some("lessons task"));
        assert_eq!(read.kind.as_deref(), Some("lessons"));
        assert_eq!(read.agent_id.as_deref(), Some("lessons_agent"));
        assert_eq!(read.tags, vec!["unit:3"]);
        assert_eq!(read.started_by.as_deref(), Some("user:api:t1"));
        assert_eq!(read.via.as_deref(), Some("api"));
        assert_eq!(read.n, Some(1));
        assert_eq!(
            distri_types::RunState::from(&read.status),
            distri_types::RunState::Queued
        );
    }

    #[tokio::test]
    async fn filters_run_in_sql() {
        let store = test_store().await;
        let tasks = store.task_store();
        let th = thread(&store).await;
        let l1 = tasks
            .create_task(
                CreateTaskInput::local(&th).with_fields(fields("lessons", &["unit:3", "class:1A"])),
            )
            .await
            .unwrap();
        let l2 = tasks
            .create_task(
                CreateTaskInput::local(&th)
                    .with_fields(fields("lessons", &["unit:4", "class:1%"])),
            )
            .await
            .unwrap();
        let r1 = tasks
            .create_task(
                CreateTaskInput::local(&th)
                    .with_fields(TaskFields {
                        started_by: Some("user:api:t2".into()),
                        ..fields("report", &["class:1A"])
                    })
                    .with_invocation(json!({"metadata": {"to": "hub"}})),
            )
            .await
            .unwrap();
        tasks
            .update_task_status(&r1.id, TaskStatus::Completed)
            .await
            .unwrap();
        // A thread's message carrier is never listed.
        tasks
            .create_task(
                CreateTaskInput::local(&th).with_invocation(json!({"thread_messages": true})),
            )
            .await
            .unwrap();

        let kind = list(&store, TaskListFilter { kind: Some("lessons".into()), ..Default::default() }).await;
        assert_eq!(kind, sorted(&[&l1, &l2]));

        let tags = list(
            &store,
            TaskListFilter { tags: vec!["class:1A".into(), "unit:3".into()], ..Default::default() },
        )
        .await;
        assert_eq!(tags, sorted(&[&l1]));

        // LIKE wildcards in a tag are matched literally.
        let literal = list(&store, TaskListFilter { tags: vec!["class:1%".into()], ..Default::default() }).await;
        assert_eq!(literal, sorted(&[&l2]));
        let partial = list(&store, TaskListFilter { tags: vec!["class:1".into()], ..Default::default() }).await;
        assert!(partial.is_empty(), "a tag matches whole, never a prefix");

        let agent = list(&store, TaskListFilter { agent_id: Some("report_agent".into()), ..Default::default() }).await;
        assert_eq!(agent, sorted(&[&r1]));

        // The carrier aside, a plain run (no kind, no starter) is left out by started_only.
        let plain = tasks.create_task(CreateTaskInput::local(&th)).await.unwrap();
        let started = list(&store, TaskListFilter { started_only: true, ..Default::default() }).await;
        assert_eq!(started, sorted(&[&l1, &l2, &r1]));
        let all = list(&store, TaskListFilter::default()).await;
        assert!(all.contains(&plain.id));

        let mine = list(&store, TaskListFilter { started_by: Some("user:api:t1".into()), ..Default::default() }).await;
        assert_eq!(mine, sorted(&[&l1, &l2]));
        let theirs = list(&store, TaskListFilter { started_by: Some("user:api:t2".into()), ..Default::default() }).await;
        assert_eq!(theirs, sorted(&[&r1]));

        let to = list(&store, TaskListFilter { to: Some("hub".into()), ..Default::default() }).await;
        assert_eq!(to, sorted(&[&r1]));

        let queued = list(
            &store,
            TaskListFilter { statuses: Some(vec![TaskStatus::Pending]), ..Default::default() },
        )
        .await;
        assert_eq!(queued, sorted(&[&l1, &l2, &plain]));

        let all = list(&store, TaskListFilter::default()).await;
        assert_eq!(all.len(), 4, "the carrier is left out");

        // Newest first, cut in SQL.
        let first = tasks
            .list_tasks_filtered(&TaskListFilter { limit: 1, started_only: true, ..Default::default() })
            .await
            .unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].0.id, r1.id);
        let rest = tasks
            .list_tasks_filtered(&TaskListFilter { limit: 10, offset: 1, started_only: true, ..Default::default() })
            .await
            .unwrap();
        assert_eq!(rest.len(), 2);
    }

    #[tokio::test]
    async fn outputs_are_kept_and_merged() {
        use distri_types::TaskOutput;
        let store = test_store().await;
        let tasks = store.task_store();
        let th = thread(&store).await;
        let t = tasks.create_task(CreateTaskInput::local(&th)).await.unwrap();
        let out = |id: &str, title: &str| TaskOutput {
            kind: "lesson".into(),
            id: id.into(),
            title: Some(title.into()),
            url: None,
        };
        tasks.append_task_outputs(&t.id, &[out("1", "a")]).await.unwrap();
        tasks
            .append_task_outputs(&t.id, &[out("1", "a2"), out("2", "b")])
            .await
            .unwrap();
        let read = tasks.get_task(&t.id).await.unwrap().unwrap();
        assert_eq!(read.outputs, vec![out("1", "a2"), out("2", "b")]);
    }

    #[tokio::test]
    async fn roots_only_and_case_exact_tags() {
        let store = test_store().await;
        let tasks = store.task_store();
        let th = thread(&store).await;
        let root = tasks
            .create_task(CreateTaskInput::local(&th).with_fields(fields("k", &["Unit:3"])))
            .await
            .unwrap();
        let child = tasks
            .create_task(
                CreateTaskInput::local(&th)
                    .with_parent(&root.id)
                    .with_fields(fields("k", &["unit:3"])),
            )
            .await
            .unwrap();
        assert_ne!(root.n, child.n, "numbers never repeat");
        let roots = list(&store, TaskListFilter { roots_only: true, ..Default::default() }).await;
        assert_eq!(roots, sorted(&[&root]));
        let lower = list(&store, TaskListFilter { tags: vec!["unit:3".into()], ..Default::default() }).await;
        assert_eq!(lower, sorted(&[&child]), "tags match case-exact, as in Postgres");
    }
}
