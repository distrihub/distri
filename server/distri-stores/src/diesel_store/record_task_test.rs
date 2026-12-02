//! The record API's reads of a task's stored invocation:
//! `TaskStore::task_invocation` and `TaskStore::list_tasks_with_invocation`.

#[cfg(test)]
#[cfg(feature = "sqlite")]
mod tests {
    use crate::diesel_store::DieselStoreBuilder;
    use distri_shared::stores::{CreateTaskInput, TaskStore, ThreadStore};
    use distri_shared::{CreateThreadRequest, TaskStatus};
    use serde_json::json;

    async fn test_store() -> DieselStoreBuilder<crate::diesel_store::SqliteConnectionWrapper> {
        let db_name = uuid::Uuid::new_v4();
        let db_url = format!("file:{}?mode=memory&cache=shared", db_name);
        DieselStoreBuilder::sqlite(&db_url, 1)
            .await
            .expect("Failed to create test store")
    }

    async fn thread(
        store: &DieselStoreBuilder<crate::diesel_store::SqliteConnectionWrapper>,
    ) -> String {
        store
            .thread_store()
            .create_thread(CreateThreadRequest {
                agent_id: "recorder".to_string(),
                title: Some("Record".to_string()),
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

    #[tokio::test]
    async fn task_invocation_round_trips_the_stored_blob() {
        let store = test_store().await;
        let task_store = store.task_store();
        let thread_id = thread(&store).await;

        let blob = json!({"targets": [], "metadata": {"to": "hub", "n": 1}});
        let task = task_store
            .create_task(
                CreateTaskInput::local(&thread_id)
                    .with_status(TaskStatus::Running)
                    .with_invocation(blob.clone()),
            )
            .await
            .expect("create task");

        assert_eq!(
            task_store.task_invocation(&task.id).await.unwrap(),
            Some(blob)
        );
        assert_eq!(
            task_store.task_invocation("no-such-task").await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn list_tasks_with_invocation_pairs_each_task_with_its_blob() {
        let store = test_store().await;
        let task_store = store.task_store();
        let thread_id = thread(&store).await;
        let other_thread = thread(&store).await;

        let a = task_store
            .create_task(
                CreateTaskInput::local(&thread_id)
                    .with_id("task-a")
                    .with_invocation(json!({"metadata": {"to": "a"}})),
            )
            .await
            .unwrap();
        // An agent-created task keeps the default `{}` invocation.
        let b = task_store
            .create_task(CreateTaskInput::local(&thread_id).with_id("task-b"))
            .await
            .unwrap();
        task_store
            .create_task(CreateTaskInput::local(&other_thread).with_id("task-elsewhere"))
            .await
            .unwrap();

        let listed = task_store
            .list_tasks_with_invocation(Some(&thread_id))
            .await
            .unwrap();
        let ids: Vec<&str> = listed.iter().map(|(t, _)| t.id.as_str()).collect();
        assert_eq!(ids, vec![a.id.as_str(), b.id.as_str()]);
        assert_eq!(listed[0].1, json!({"metadata": {"to": "a"}}));
        assert_eq!(listed[1].1, json!({}));

        let all = task_store.list_tasks_with_invocation(None).await.unwrap();
        assert_eq!(all.len(), 3);
    }
}
