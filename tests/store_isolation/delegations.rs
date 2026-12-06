use super::*;
use axle::store::{DelegationActivity, DelegationDispatch, DelegationQuery};

pg_scope_matrix!(
    scope_isolation_delegations,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        let w = World::new(a, b).await;
        let d =
            w.a.record_delegation(&DelegationDispatch {
                session: w.me.session.id,
                agent: w.me.agent.id,
                project: Some(w.project()),
                call_id: Some("call-1"),
                description: "explore",
                brief: "look around",
                model: None,
                subagent_type: None,
                isolation: None,
                task_hints: &[],
                launch: None,
                now: T0,
            })
            .await
            .unwrap();
        let query = DelegationQuery {
            task: None,
            session: None,
            agent: None,
            newest: None,
        };
        assert!(w.b.list_delegations(&query, T0).await.unwrap().is_empty());
        assert!(w.b.open_delegations(T0).await.unwrap().is_empty());
        assert!(w.b.get_delegation(d.id, T0).await.unwrap().is_none());
        assert!(w.b.release_delegation(d.id, T0).await.unwrap().is_none());
        assert_eq!(
            w.b.mark_delegations_lost(w.me.session.id, T0)
                .await
                .unwrap(),
            0
        );
        assert!(
            w.b.delegation_activity(&DelegationActivity {
                session: w.me.session.id,
                harness_agent_id: "agent-1",
                agent_type: None,
                tool: Some("Read"),
                start: true,
                finish: true,
                reopen: false,
                output_path: None,
                now: T0,
            })
            .await
            .unwrap()
            .is_none()
        );
        assert!(
            w.b.session_tools(&[w.me.session.id])
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(w.a.get_delegation(d.id, T0).await.unwrap(), Some(d));
    }
);
