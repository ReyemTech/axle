use crate::common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::domain::{AgentId, ProjectId, SessionId, TaskEventKind, TaskId, TaskStatus, TokenId};
use axle::events::{Event, EventBus};
use axle::service::auth::{AuthError, AuthService};
use axle::store::{Store, StoreError};
use time::Duration;
use time::macros::datetime;

store_matrix!(token_lifecycle, |store: Arc<dyn Store>| async move {
    let clock = Arc::new(TestClock::new(datetime!(2026-11-27 9:00 UTC)));
    let auth = AuthService::new(store.clone(), clock.clone());

    let (id, plaintext) = auth.create("mac-claude").await.unwrap();
    assert!(plaintext.starts_with("axl_"));
    let (other, other_plain) = auth.create("ci").await.unwrap();
    assert_ne!(plaintext, other_plain);

    let listed = auth.list().await.unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].id, id);
    assert_eq!(listed[0].label, "mac-claude");
    assert_eq!(listed[0].created_at, datetime!(2026-11-27 9:00 UTC));
    assert_eq!(listed[0].last_used_at, None);
    assert_eq!(listed[0].revoked_at, None);

    let used_at = datetime!(2026-11-27 9:30 UTC);
    assert_eq!(auth.verify(&plaintext, used_at).await.unwrap(), Some(id));
    assert_eq!(
        auth.verify(&other_plain, used_at).await.unwrap(),
        Some(other)
    );
    assert_eq!(auth.verify("axl_wrong", used_at).await.unwrap(), None);
    assert_eq!(auth.verify("", used_at).await.unwrap(), None);
    let no_prefix = plaintext.trim_start_matches("axl_");
    assert_eq!(auth.verify(no_prefix, used_at).await.unwrap(), None);
    assert_eq!(auth.list().await.unwrap()[0].last_used_at, Some(used_at));

    clock.advance(Duration::hours(1));
    auth.revoke(id).await.unwrap();
    auth.revoke(id).await.unwrap(); // idempotent
    assert_eq!(auth.verify(&plaintext, clock.now()).await.unwrap(), None);
    assert_eq!(
        auth.verify(&other_plain, clock.now()).await.unwrap(),
        Some(other)
    );
    assert_eq!(
        auth.list().await.unwrap()[0].revoked_at,
        Some(datetime!(2026-11-27 10:00 UTC))
    );

    assert!(matches!(
        auth.revoke(TokenId::new()).await,
        Err(AuthError::Store(StoreError::NotFound("token")))
    ));
    assert!(matches!(
        auth.create("  ").await,
        Err(AuthError::EmptyLabel)
    ));
});

store_matrix!(
    sessions_reference_real_tokens,
    |store: Arc<dyn Store>| async move {
        let now = datetime!(2026-11-27 9:00 UTC);
        let agent = store.upsert_agent(None, "mac", "codex", now).await.unwrap();
        assert!(
            store
                .create_session(SessionId::new(), agent.id, TokenId::new(), now)
                .await
                .is_err(),
            "a session's token must exist"
        );
        let token = common::token(&*store).await;
        store
            .create_session(SessionId::new(), agent.id, token, now)
            .await
            .unwrap();
    }
);

store_matrix!(ping_and_outbox, |store: Arc<dyn Store>| async move {
    let clock = Arc::new(TestClock::new(datetime!(2026-11-27 9:00 UTC)));
    store.ping().await.unwrap();

    let project = store
        .upsert_project("h/o/r", "o/r", clock.now())
        .await
        .unwrap();
    let bus = EventBus::new(store.clone(), clock.clone());
    let mut rx = bus.subscribe();
    let event = Event::TaskChanged {
        id: TaskId::new(),
        project_id: project.id,
        status: TaskStatus::Open,
        kind: TaskEventKind::Created,
        audience: None,
    };
    bus.publish(event.clone()).await.unwrap();
    assert_eq!(rx.recv().await.unwrap(), event);

    // Publishing with no subscribers is not an error.
    drop(rx);
    bus.publish(Event::MessageCreated {
        id: axle::domain::MessageId::new(),
        to: axle::domain::Address::Agent(AgentId::new()),
        project_id: None,
    })
    .await
    .unwrap();

    // An outbox row needs a real project.
    assert!(
        bus.publish(Event::TaskChanged {
            id: TaskId::new(),
            project_id: ProjectId::new(),
            status: TaskStatus::Open,
            kind: TaskEventKind::Created,
            audience: None,
        })
        .await
        .is_err()
    );
});

store_matrix!(check_token_reads_and_stamp_moves_forward, |store: Arc<
    dyn Store,
>| async move {
    let t0 = datetime!(2026-11-27 9:00 UTC);
    let id = TokenId::new();
    store.insert_token(id, "mac", "hash-mac", t0).await.unwrap();
    let last_used = || {
        let store = store.clone();
        async move {
            store
                .list_tokens()
                .await
                .unwrap()
                .into_iter()
                .find(|t| t.id == id)
                .unwrap()
                .last_used_at
        }
    };
    assert_eq!(
        store
            .check_token("hash-mac", time::OffsetDateTime::now_utc())
            .await
            .unwrap(),
        Some(id)
    );
    assert_eq!(
        store
            .check_token("hash-other", time::OffsetDateTime::now_utc())
            .await
            .unwrap(),
        None
    );
    assert_eq!(last_used().await, None, "checking writes nothing");

    let t1 = t0 + Duration::minutes(10);
    store.stamp_token_used(id, t1).await.unwrap();
    assert_eq!(last_used().await, Some(t1));
    // A stamp from a slower request never moves it back.
    store.stamp_token_used(id, t0).await.unwrap();
    assert_eq!(last_used().await, Some(t1));
    // Stamping an unknown token is a no-op.
    store.stamp_token_used(TokenId::new(), t1).await.unwrap();

    store.revoke_token(id, t1).await.unwrap();
    assert_eq!(
        store
            .check_token("hash-mac", time::OffsetDateTime::now_utc())
            .await
            .unwrap(),
        None
    );
    store
        .stamp_token_used(id, t1 + Duration::minutes(1))
        .await
        .unwrap();
    assert_eq!(
        last_used().await,
        Some(t1),
        "a revoked token is not stamped"
    );
});

store_matrix!(
    verify_stamps_at_most_every_five_minutes_and_revocation_is_immediate,
    |store: Arc<dyn Store>| async move {
        let clock = Arc::new(TestClock::new(datetime!(2026-11-27 9:00 UTC)));
        let auth = AuthService::new(store.clone(), clock.clone());
        let (id, plaintext) = auth.create("mac").await.unwrap();
        let last_used = || {
            let auth = &auth;
            async move {
                auth.list()
                    .await
                    .unwrap()
                    .into_iter()
                    .find(|t| t.id == id)
                    .unwrap()
                    .last_used_at
            }
        };
        let first = clock.now();
        assert_eq!(auth.verify(&plaintext, first).await.unwrap(), Some(id));
        assert_eq!(last_used().await, Some(first), "the first use is stamped");
        clock.advance(Duration::minutes(4));
        assert_eq!(
            auth.verify(&plaintext, clock.now()).await.unwrap(),
            Some(id)
        );
        assert_eq!(last_used().await, Some(first), "inside the interval");
        clock.advance(Duration::minutes(1));
        assert_eq!(
            auth.verify(&plaintext, clock.now()).await.unwrap(),
            Some(id)
        );
        assert_eq!(last_used().await, Some(clock.now()));

        // Another service on the same store (another process) revokes it: the very next
        // check refuses, though this one stamped it a moment ago.
        let elsewhere = AuthService::new(store.clone(), clock.clone());
        elsewhere.revoke(id).await.unwrap();
        assert_eq!(auth.verify(&plaintext, clock.now()).await.unwrap(), None);
    }
);

store_matrix_raw!(
    outbox_pruning_deletes_only_rows_older_than_cutoff_in_batches,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let cutoff = datetime!(2026-11-27 8:00 UTC);
        for (index, at) in [
            cutoff - Duration::days(2),
            cutoff - Duration::days(1),
            cutoff - Duration::seconds(1),
            cutoff,
            cutoff + Duration::seconds(1),
            cutoff + Duration::days(1),
        ]
        .into_iter()
        .enumerate()
        {
            store
                .insert_outbox(
                    "TaskChanged",
                    None,
                    &serde_json::json!({"index": index}),
                    at,
                )
                .await
                .unwrap();
        }

        assert_eq!(store.prune_outbox(cutoff, 2).await.unwrap(), 3);
        assert_eq!(store.prune_outbox(cutoff, 2).await.unwrap(), 0);
        assert_eq!(raw.count("SELECT COUNT(*) FROM outbox").await, 3);
    }
);

store_matrix!(
    outbox_since_reads_back_one_sessions_kinds_oldest_first,
    |store: Arc<dyn Store>| async move {
        let at = datetime!(2026-12-11 8:00 UTC);
        let (me, other) = (SessionId::new(), SessionId::new());
        for (kind, n, s, when) in [
            ("WakeRequested", 0, me, at - Duration::seconds(10)),
            ("WakeRequested", 1, me, at),
            ("WakeRequested", 2, other, at),
            ("TaskChanged", 3, me, at + Duration::seconds(1)),
            ("ResetRequested", 4, me, at + Duration::seconds(2)),
            ("WakeCancelled", 5, me, at + Duration::seconds(3)),
        ] {
            store
                .insert_outbox(kind, None, &serde_json::json!({"n": n, "session": s}), when)
                .await
                .unwrap();
        }
        let kinds = ["WakeRequested", "ResetRequested", "WakeCancelled"];
        let got = store.outbox_since(me, &kinds, at, 0, 100).await.unwrap();
        let seen: Vec<(String, i64)> = got
            .iter()
            .map(|e| (e.kind.clone(), e.payload["n"].as_i64().unwrap()))
            .collect();
        assert_eq!(
            seen,
            [
                ("WakeRequested".to_string(), 1),
                ("ResetRequested".to_string(), 4),
                ("WakeCancelled".to_string(), 5)
            ]
        );
        assert_eq!(got[0].created_at, at);
        // The limit keeps the oldest.
        let first = store.outbox_since(me, &kinds, at, 0, 1).await.unwrap();
        assert_eq!(first[0].payload["n"], 1);
        // The next page starts after the last one's `seq`.
        let next = store
            .outbox_since(me, &kinds, at, first[0].seq, 1)
            .await
            .unwrap();
        assert_eq!(next[0].payload["n"], 4);
        assert!(next[0].seq > first[0].seq);
        assert!(
            store
                .outbox_since(me, &[], at, 0, 10)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .outbox_since(me, &kinds, at + Duration::minutes(1), 0, 10)
                .await
                .unwrap()
                .is_empty()
        );
    }
);

// Other sessions' events never crowd one session out of its replay: the session filter
// comes before the limit.
store_matrix!(
    outbox_since_filters_the_session_before_the_limit,
    |store: Arc<dyn Store>| async move {
        let at = datetime!(2026-12-11 8:00 UTC);
        let (me, other) = (SessionId::new(), SessionId::new());
        for n in 0..1100 {
            store
                .insert_outbox(
                    "WakeRequested",
                    None,
                    &serde_json::json!({"n": n, "session": other}),
                    at,
                )
                .await
                .unwrap();
        }
        store
            .insert_outbox(
                "WakeRequested",
                None,
                &serde_json::json!({"n": "mine", "session": me}),
                at + Duration::seconds(1),
            )
            .await
            .unwrap();
        let got = store
            .outbox_since(me, &["WakeRequested"], at, 0, 1000)
            .await
            .unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].payload["n"], "mine");
        assert_eq!(
            store
                .outbox_since(other, &["WakeRequested"], at, 0, 1000)
                .await
                .unwrap()
                .len(),
            1000
        );
    }
);

store_matrix!(revoked_operator_token_is_refused, |store: Arc<
    dyn Store,
>| async move {
    use axle::domain::{EnrollmentPurpose, OperatorRole, TokenKind};
    use axle::service::enroll::EnrollService;
    let clock = Arc::new(TestClock::new(datetime!(2026-12-23 9:00 UTC)));
    let auth = AuthService::new(store.clone(), clock.clone());
    let bus = EventBus::new(store.clone(), clock.clone());
    let enroll = EnrollService::new(store.clone(), clock.clone(), bus);

    // A paired phone: an operator code redeemed once mints one `device` token.
    let issued = enroll
        .issue_code_for("my phone", EnrollmentPurpose::Operator)
        .await
        .unwrap();
    let (plaintext, _) = enroll
        .exchange_for(&issued.code, "pixel", None, EnrollmentPurpose::Operator)
        .await
        .unwrap()
        .expect("a token");
    let verified = auth
        .verify_scoped(&plaintext, clock.now())
        .await
        .unwrap()
        .expect("live");
    assert_eq!(verified.kind, TokenKind::Operator);
    assert_eq!(verified.role, Some(OperatorRole::Device));
    assert_eq!(verified.label, "my phone (pixel)");
    assert_eq!(verified.scopes.len(), 1);
    let devices = auth.operator_tokens().await.unwrap();
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].info.id, verified.id);
    assert_eq!(devices[0].role, Some(OperatorRole::Device));
    assert!(auth.list().await.unwrap().is_empty(), "not a machine token");

    // Revoked: refused on the very next verify, and gone from the device list.
    auth.revoke(verified.id).await.unwrap();
    assert_eq!(
        auth.verify_scoped(&plaintext, clock.now()).await.unwrap(),
        None
    );
    assert!(auth.operator_tokens().await.unwrap().is_empty());
});

store_matrix!(an_operator_login_keeps_the_approved_role, |store: Arc<
    dyn Store,
>| async move {
    use axle::domain::{EnrollmentPurpose, OperatorRole, TokenKind};
    use axle::service::enroll::{EnrollService, PollReply};
    let clock = Arc::new(TestClock::new(datetime!(2026-12-23 9:00 UTC)));
    let auth = AuthService::new(store.clone(), clock.clone());
    let bus = EventBus::new(store.clone(), clock.clone());
    let enroll = EnrollService::new(store.clone(), clock.clone(), bus);

    let start = enroll
        .start_device_for("desk", None, EnrollmentPurpose::Operator)
        .await
        .unwrap();
    let found = enroll
        .lookup_user_code(&start.user_code)
        .await
        .unwrap()
        .expect("pending");
    assert!(
        enroll
            .decide_as(found.id, true, Some(OperatorRole::Owner))
            .await
            .unwrap()
    );
    let PollReply::Token { token, .. } = enroll
        .poll_for(&start.device_code, EnrollmentPurpose::Operator)
        .await
        .unwrap()
    else {
        panic!("expected a token");
    };
    let verified = auth
        .verify_scoped(&token, clock.now())
        .await
        .unwrap()
        .expect("live");
    assert_eq!(verified.kind, TokenKind::Operator);
    assert_eq!(verified.role, Some(OperatorRole::Owner));

    // An agent login ignores a role: its token is an agent's, with none.
    let start = enroll.start_device("mac", None).await.unwrap();
    let found = enroll
        .lookup_user_code(&start.user_code)
        .await
        .unwrap()
        .expect("pending");
    assert!(
        enroll
            .decide_as(found.id, true, Some(OperatorRole::Owner))
            .await
            .unwrap()
    );
    let PollReply::Token { token, .. } = enroll.poll(&start.device_code).await.unwrap() else {
        panic!("expected a token");
    };
    let verified = auth
        .verify_scoped(&token, clock.now())
        .await
        .unwrap()
        .expect("live");
    assert_eq!(verified.kind, TokenKind::Agent);
    assert_eq!(verified.role, None);
});

store_matrix!(
    human_writes_through_a_device_record_its_token,
    |store: Arc<dyn Store>| async move {
        use axle::domain::EnrollmentPurpose;
        use axle::service::enroll::EnrollService;
        use axle::service::identity::{IdentityInput, IdentityService};
        use axle::service::tasks::{Caller, NewTask, TaskService};
        use axle::store::HUMAN_VIA;
        let clock = Arc::new(TestClock::new(datetime!(2026-12-23 9:00 UTC)));
        let auth = AuthService::new(store.clone(), clock.clone());
        let enroll = EnrollService::new(
            store.clone(),
            clock.clone(),
            EventBus::new(store.clone(), clock.clone()),
        );
        let issued = enroll
            .issue_code_for("my phone", EnrollmentPurpose::Operator)
            .await
            .unwrap();
        let (plaintext, _) = enroll
            .exchange_for(&issued.code, "pixel", None, EnrollmentPurpose::Operator)
            .await
            .unwrap()
            .unwrap();
        let device = auth
            .verify_scoped(&plaintext, clock.now())
            .await
            .unwrap()
            .unwrap()
            .id;
        let (agent_token, _) = auth.create("mac").await.unwrap();
        let agent = IdentityService::resolve(
            &*store,
            &*clock,
            IdentityInput {
                project_key: Some("github.com/acme/infra".into()),
                folder: None,
                host: "mac".into(),
                harness: "claude-code".into(),
                session: SessionId::new(),
                token: agent_token,
            },
        )
        .await
        .unwrap();
        let svc = TaskService::new(
            store.clone(),
            clock.clone(),
            Duration::minutes(15),
            Duration::hours(2),
            Duration::seconds(90),
        );
        let new = || NewTask {
            project_id: agent.agent.project_id.unwrap(),
            title: "rotate the keys".into(),
            body: "all of them".into(),
            ..NewTask::default()
        };

        // The UI's write: no device.
        let plain = svc.create(Caller::Human, new()).await.unwrap();
        assert!(
            store
                .human_event_devices(plain.id)
                .await
                .unwrap()
                .is_empty()
        );
        // Through the device: every event the human wrote names it.
        let via = HUMAN_VIA
            .scope(device, svc.create(Caller::Human, new()))
            .await
            .unwrap();
        let devices = store.human_event_devices(via.id).await.unwrap();
        let events = svc.get(via.id).await.unwrap().events;
        assert_eq!(devices.len(), events.len());
        assert!(devices.iter().all(|(id, label)| {
            label == "my phone (pixel)" && events.iter().any(|e| e.id == *id)
        }));
        // An agent's write keeps its own token, even inside the scope.
        let agents = HUMAN_VIA
            .scope(device, svc.create(Caller::Agent(&agent), new()))
            .await
            .unwrap();
        assert!(
            store
                .human_event_devices(agents.id)
                .await
                .unwrap()
                .is_empty()
        );
    }
);
