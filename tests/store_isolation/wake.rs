use super::*;
use axle::domain::{WakeAttempt, WakeKind, WakeOutcome};
use axle::store::{AttemptQuery, ClaimReceiver, ReceiverClaim};

pg_scope_matrix!(
    scope_isolation_wake,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        let w = World::new(a, b).await;
        let until = T0 + Duration::minutes(5);
        let claim = ClaimReceiver {
            session: w.me.session.id,
            receiver: "receiver-a".into(),
            until,
            replace: false,
            now: T0,
        };
        assert!(matches!(
            w.a.claim_receiver(claim.clone()).await.unwrap(),
            ReceiverClaim::Held { .. }
        ));
        let lease = w.a.receiver_lease(w.me.session.id).await.unwrap();
        assert!(lease.is_some());
        assert!(w.b.receiver_lease(w.me.session.id).await.unwrap().is_none());
        assert!(
            !w.b.renew_receiver(w.me.session.id, "receiver-a", until)
                .await
                .unwrap()
        );
        assert!(
            !w.b.release_receiver(w.me.session.id, "receiver-a")
                .await
                .unwrap()
        );
        let _ =
            w.b.claim_receiver(ClaimReceiver {
                receiver: "receiver-b".into(),
                replace: true,
                ..claim
            })
            .await;
        assert_eq!(w.a.receiver_lease(w.me.session.id).await.unwrap(), lease);
        // Another scope's expiry sweep never reaches this scope's lease.
        assert!(
            w.b.expire_receivers(until + Duration::minutes(1))
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(w.a.receiver_lease(w.me.session.id).await.unwrap(), lease);

        let attempts = AttemptQuery {
            kind: WakeKind::Wake,
            outcome: WakeOutcome::Sent,
            session: None,
            task: None,
            from_agent: None,
            triggers: None,
            since: T0 - Duration::days(1),
            per_prompt: false,
        };
        assert!(w.b.wake_attempts(&attempts, 10).await.unwrap().is_empty());
        // Another scope's wake-log prune never deletes this scope's rows.
        let old = WakeAttempt {
            id: uuid::Uuid::now_v7(),
            kind: WakeKind::Wake,
            trigger: axle::domain::WakeTrigger::HumanPost,
            task_id: None,
            session_id: Some(w.me.session.id),
            from_agent_id: None,
            runner_id: None,
            run_id: None,
            outcome: WakeOutcome::Sent,
            detail: None,
            pr_url: None,
            at: T0 - Duration::hours(1),
        };
        w.a.insert_wake_attempt(&old).await.unwrap();
        assert_eq!(
            w.b.prune_wake_attempts(T0 + Duration::days(1), 10)
                .await
                .unwrap(),
            0
        );
        assert_eq!(w.a.count_wake_attempts(&attempts).await.unwrap(), 1);
        assert_eq!(
            w.a.prune_wake_attempts(T0 + Duration::days(1), 10)
                .await
                .unwrap(),
            1
        );
        assert_eq!(w.a.count_wake_attempts(&attempts).await.unwrap(), 0);
        assert!(w.b.last_wake_sent(w.me.session.id).await.unwrap().is_none());
        let settings = w.a.wake_settings(w.project()).await.unwrap();
        assert_eq!(
            w.b.wake_settings(w.project()).await.unwrap().project_id,
            w.project()
        );
        assert_eq!(w.a.wake_settings(w.project()).await.unwrap(), settings);
        let _: Option<WakeAttempt> = None;
    }
);
