use super::*;

pg_scope_matrix!(
    scope_isolation_done_ack,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        let w = World::new(a, b).await;
        w.a.transition_task(&w.finish())
            .await
            .unwrap()
            .expect("done in A");
        let done = w.task_in_a().await;
        assert!(
            w.b.ack_done_tasks(&[w.task.id], T0)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(w.task_in_a().await, done);
        assert_eq!(
            w.a.ack_done_tasks(&[w.task.id], T0).await.unwrap(),
            vec![w.task.id]
        );
    }
);
