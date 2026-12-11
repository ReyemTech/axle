use super::*;

pg_scope_matrix!(
    scope_isolation_agents,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        let w = World::new(a, b).await;
        let session = w.a.get_session(w.me.session.id).await.unwrap().unwrap();
        assert!(w.b.get_agent(w.me.agent.id).await.unwrap().is_none());
        assert!(w.b.list_agents(100).await.unwrap().is_empty());
        let search = axle::store::OptionSearch {
            limit: 50,
            ..Default::default()
        };
        assert!(w.b.agent_options(&search).await.unwrap().is_empty());
        assert_eq!(w.a.agent_options(&search).await.unwrap().len(), 2);
        assert!(w.b.get_session(w.me.session.id).await.unwrap().is_none());
        assert!(w.b.list_sessions(None).await.unwrap().is_empty());
        // Touching A's session from B reaches nothing.
        let later = T0 + Duration::hours(1);
        let _ = w.b.touch_heartbeat(w.me.session.id, later).await;
        let _ = w.b.touch_tool_call(w.me.session.id, later).await;

        // The same identity in B is B's own agent.
        let in_a = w.a.upsert_agent(None, HOST, HARNESS, T0).await.unwrap();
        let in_b = w.b.upsert_agent(None, HOST, HARNESS, T0).await.unwrap();
        assert_ne!(in_a.id, in_b.id);
        assert_eq!(w.b.list_agents(100).await.unwrap(), vec![in_b]);
        assert_eq!(w.a.list_agents(100).await.unwrap().len(), 3);
        assert_eq!(
            w.a.get_session(w.me.session.id).await.unwrap().unwrap(),
            session
        );
    }
);
