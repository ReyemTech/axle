use super::*;

pg_scope_matrix!(
    scope_isolation_metrics,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        let w = World::new(a, b).await;
        let live = T0 - Duration::hours(1);
        let in_b = w.b.metrics_counts(T0, live).await.unwrap();
        assert!(in_b.tasks.iter().all(|(_, n)| *n == 0), "{in_b:?}");
        assert_eq!(in_b.live_sessions, 0);
        let in_a = w.a.metrics_counts(T0, live).await.unwrap();
        assert!(in_a.tasks.iter().any(|(_, n)| *n > 0), "{in_a:?}");
        assert!(in_a.live_sessions > 0);
    }
);
