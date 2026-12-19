use super::*;
use axle::domain::{HandoffBy, HandoffState, HandoffTrigger};
use axle::store::{HandoffChange, HandoffQuery, NewHandoff};

pg_scope_matrix!(
    scope_isolation_handoffs,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        let w = World::new(a, b).await;
        let handoff =
            w.a.create_handoff(&NewHandoff {
                session: w.me.session.id,
                agent: w.me.agent.id,
                project: w.project(),
                trigger: HandoffTrigger::Human,
                by: HandoffBy::Human,
                origin: None,
                task: Some(w.task.id),
                context_percent: None,
                detail: None,
                now: T0,
            })
            .await
            .unwrap()
            .expect("A's handoff");
        let query = HandoffQuery {
            agent: None,
            session: None,
            project: None,
            states: vec![],
            limit: 10,
        };
        assert!(w.b.live_handoff(w.me.session.id).await.unwrap().is_none());
        assert!(w.b.get_handoff(handoff.id).await.unwrap().is_none());
        assert!(w.b.list_handoffs(&query).await.unwrap().is_empty());
        let later = T0 + Duration::days(1);
        assert!(w.b.due_handoffs(later, later).await.unwrap().is_empty());
        let moved =
            w.b.transition_handoff(
                handoff.id,
                &[handoff.state],
                &HandoffChange {
                    to: HandoffState::Cancelled,
                    body: None,
                    reset_mode: None,
                    driver: None,
                    detail: Some("from b"),
                    bump_compose: false,
                    now: T0,
                },
            )
            .await
            .unwrap();
        assert!(moved.is_none());
        let mine = w.b_session().await;
        assert!(
            w.b.consume_handoff(handoff.id, mine.session.id, T0)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(w.a.get_handoff(handoff.id).await.unwrap(), Some(handoff));
    }
);
