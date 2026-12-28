use super::*;
use axle::domain::WakeTrigger;
use axle::store::{PendingWake, Reservation};

pg_scope_matrix!(
    scope_isolation_wake_queue,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        let w = World::new(a, b).await;
        let pending = PendingWake {
            session: w.me.session.id,
            task: Some(w.task.id),
            trigger: WakeTrigger::HumanPost,
            from: None,
            at: T0,
        };
        assert!(w.a.defer_wake(&pending).await.unwrap());
        let queued = w.a.pending_wakes(None).await.unwrap();
        assert_eq!(queued.len(), 1);
        assert!(w.b.pending_wakes(None).await.unwrap().is_empty());
        assert!(
            w.b.pending_wakes(Some(w.me.session.id))
                .await
                .unwrap()
                .is_empty()
        );
        assert!(w.b.list_queued(T0).await.unwrap().is_empty());
        assert!(
            w.b.wake_candidates(T0 - Duration::hours(1), T0, T0)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            !w.b.drop_pending_wake(w.me.session.id, Some(w.task.id))
                .await
                .unwrap()
        );
        assert_eq!(
            w.b.drop_task_pending_wakes(w.task.id, WakeTrigger::HumanPost)
                .await
                .unwrap(),
            0
        );
        assert!(
            !w.b.reserve_session(&Reservation {
                session: w.me.session.id,
                task: Some(w.task.id),
                now: T0,
                until: T0 + Duration::minutes(5),
                live_since: T0 - Duration::hours(1),
                idle_before: T0 + Duration::hours(1),
                new_job: false,
                claim_cap: 1,
                allow_unsanctioned: true,
            })
            .await
            .unwrap()
        );
        assert!(
            w.b.clear_task_reservations(w.task.id)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            w.b.expire_reservations(T0 + Duration::days(1))
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(w.a.pending_wakes(None).await.unwrap(), queued);
    }
);

pg_scope_matrix!(scope_isolation_session_steer_reservation, |a: Arc<
    dyn Store,
>,
                                                             b: Arc<
    dyn Store,
>| async move {
    let w = World::new(a, b).await;
    let session = w.me.session.id;
    w.a.report_turn(
        session,
        Some(axle::domain::TurnState::Busy),
        Some(axle::domain::WakeChannel::CodexAppServer),
        T0,
    )
    .await
    .unwrap();
    w.a.touch_heartbeat(session, T0).await.unwrap();
    let live_since = T0 - time::Duration::seconds(90);
    let until = T0 + time::Duration::minutes(2);

    assert!(
        w.a.reserve_session_steer(session, T0, live_since, until)
            .await
            .unwrap()
    );
    assert!(
        !w.b.reserve_session_steer(session, T0, live_since, until)
            .await
            .unwrap()
    );
    assert!(!w.b.clear_session_steer(session).await.unwrap());
    assert!(w.a.clear_session_steer(session).await.unwrap());
});
