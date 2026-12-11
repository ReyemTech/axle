use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn outbox_insert_notifies_only_its_scope_with_the_committed_sequence() {
    use std::time::Duration;

    use axle::store::Storage;
    use sqlx::postgres::PgListener;

    let (storage, scope_a, scope_b, schema) = crate::common::pg_two_scopes_storage().await;
    let a = storage.scope(scope_a.id).await.unwrap().unwrap();
    let b = storage.scope(scope_b.id).await.unwrap().unwrap();
    let pool_a = schema.pool_in(scope_a.id).await;
    let mut listener = PgListener::connect_with(&pool_a).await.unwrap();
    let channel_a = format!("axl_events_{}", scope_a.id.to_string().replace('-', ""));
    listener.listen(&channel_a).await.unwrap();

    a.insert_outbox(
        "EngineActivity",
        None,
        &serde_json::json!({"scope": "a"}),
        T0,
    )
    .await
    .unwrap();
    let notification = tokio::time::timeout(Duration::from_secs(1), listener.recv())
        .await
        .expect("scope A should be notified after its outbox insert")
        .unwrap();
    assert_eq!(notification.channel(), channel_a);
    let notified_seq: i64 = notification.payload().parse().unwrap();
    let stored_seq: i64 =
        sqlx::query_scalar("SELECT seq FROM outbox WHERE scope_id = $1 ORDER BY seq DESC LIMIT 1")
            .bind(scope_a.id.as_uuid())
            .fetch_one(&pool_a)
            .await
            .unwrap();
    assert_eq!(notified_seq, stored_seq);

    b.insert_outbox(
        "EngineActivity",
        None,
        &serde_json::json!({"scope": "b"}),
        T0,
    )
    .await
    .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(100), listener.recv())
            .await
            .is_err(),
        "scope B must use a different notification channel"
    );

    schema.drop().await;
}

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
