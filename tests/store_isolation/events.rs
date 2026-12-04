use super::*;

pg_scope_matrix!(
    scope_isolation_events,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        let w = World::new(a, b).await;
        w.a.insert_outbox(
            "TaskChanged",
            Some(w.project()),
            &serde_json::json!({"a": 1}),
            T0,
        )
        .await
        .unwrap();
        // B sees none of A's history, so nothing A did reaches B's readers.
        assert!(w.b.task_events(w.task.id).await.unwrap().is_empty());
        assert!(
            w.b.task_events_page(w.task.id, None, None, 10)
                .await
                .unwrap()
                .is_empty()
        );
        // Outbox rows are per scope: B's own insert is B's, and A's rows stay A's.
        w.b.insert_outbox("TaskChanged", None, &serde_json::json!({"b": 1}), T0)
            .await
            .unwrap();
        assert!(w.b.task_events(w.task.id).await.unwrap().is_empty());
        assert_eq!(w.a.task_events(w.task.id).await.unwrap().len(), 2);
    }
);
