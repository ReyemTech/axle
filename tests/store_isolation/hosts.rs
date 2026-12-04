use super::*;

pg_scope_matrix!(
    scope_isolation_hosts,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        let w = World::new(a, b).await;
        let since = T0 - Duration::days(1);
        let uses = w.a.host_uses(since).await.unwrap();
        assert!(!uses.is_empty());
        assert!(w.b.host_uses(since).await.unwrap().is_empty());
        assert_eq!(w.b.host_alias(w.token, HOST).await.unwrap(), None);
        // Renaming or releasing A's host from B touches none of A's rows.
        if let Ok(renamed) = w.b.rename_host(w.token, "renamed", T0).await {
            assert!(renamed.agents.is_empty(), "{renamed:?}");
        }
        if let Ok(released) = w.b.release_host(w.token, HOST, T0).await {
            assert!(released.agents.is_empty(), "{released:?}");
        }
        assert_eq!(w.a.host_uses(since).await.unwrap(), uses);
        assert_eq!(w.a.host_alias(w.token, HOST).await.unwrap(), None);
        assert_eq!(
            w.a.get_agent(w.me.agent.id).await.unwrap().unwrap().host,
            HOST
        );
    }
);
