//! Session handoffs (docs/superpowers/specs/2026-12-01-session-handoff-design.md): one live
//! handoff per session, guarded transitions with their timestamps, lists and the ticker's
//! read, the per-session runtime, the re-key match, re-keying a session's work and
//! consuming a handoff once.

use crate::common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::domain::{
    Actor, Address, Adoption, Eligibility, HandoffBy, HandoffId, HandoffOrigin, HandoffState,
    HandoffTrigger, Importance, Message, MessageId, MessageKind, PaneDriver, ProjectId, ResetMode,
    SessionId, Task, TaskEventKind, TaskStatus, TurnState, WakeChannel, WakeTrigger,
};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, ClaimOutcome, Completion, NewTask, TaskService};
use axle::store::{
    ContextReading, DelegationDispatch, DelegationQuery, DelegationStatus, Handoff, HandoffChange,
    HandoffQuery, NewHandoff, PendingWake, Recipient, RekeyMatch, Reservation, RuntimeReport,
    Store, WorkspaceWrite,
};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-12-01 9:00 UTC);
const PROJECT: &str = "github.com/reyemtech/axle";

struct Env {
    store: Arc<dyn Store>,
    clock: Arc<TestClock>,
    svc: Arc<TaskService>,
}

impl Env {
    fn new(store: Arc<dyn Store>) -> Self {
        let clock = Arc::new(TestClock::new(T0));
        let svc = Arc::new(TaskService::new(
            store.clone(),
            clock.clone(),
            Duration::minutes(15),
            Duration::hours(2),
            Duration::seconds(90),
        ));
        Self { store, clock, svc }
    }

    fn now(&self) -> OffsetDateTime {
        self.clock.now()
    }

    async fn session_in(&self, key: &str, host: &str, harness: &str) -> Resolved {
        IdentityService::resolve(
            &*self.store,
            &*self.clock,
            IdentityInput {
                project_key: Some(key.into()),
                folder: None,
                host: host.into(),
                harness: harness.into(),
                session: SessionId::new(),
                token: common::token(&*self.store).await,
            },
        )
        .await
        .unwrap()
    }

    /// A new session of the `claude-code` agent on `host` in the project.
    async fn session(&self, host: &str) -> Resolved {
        self.session_in(PROJECT, host, "claude-code").await
    }

    async fn task(&self, by: &Resolved, plan: bool) -> Task {
        self.svc
            .create(
                Caller::Agent(by),
                NewTask {
                    project_id: project_of(by),
                    title: "hand off".into(),
                    eligibility: Eligibility::default(),
                    requires_plan: Some(plan),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap()
    }

    async fn claimed(&self, by: &Resolved) -> Task {
        let t = self.task(by, false).await;
        self.claim(by, &t).await
    }

    async fn claim(&self, by: &Resolved, t: &Task) -> Task {
        match self.svc.claim(by, t.id).await.unwrap() {
            ClaimOutcome::Claimed(t) => t,
            other => panic!("expected Claimed, got {other:?}"),
        }
    }

    async fn request(&self, by: &Resolved, trigger: HandoffTrigger) -> Option<Handoff> {
        self.store
            .create_handoff(&NewHandoff {
                session: by.session.id,
                agent: by.agent.id,
                project: project_of(by),
                trigger,
                by: HandoffBy::Axle,
                origin: None,
                task: None,
                context_percent: Some(72.0),
                detail: None,
                now: self.now(),
            })
            .await
            .unwrap()
    }

    async fn go(&self, h: &Handoff, from: &[HandoffState], to: HandoffState) -> Option<Handoff> {
        self.store
            .transition_handoff(h.id, from, &HandoffChange::to(to, self.now()))
            .await
            .unwrap()
    }

    /// A handoff of `by` taken to `awaiting_clear` (saved with a body).
    async fn awaiting(&self, by: &Resolved) -> Handoff {
        let h = self.request(by, HandoffTrigger::Human).await.unwrap();
        self.save(&h).await;
        self.go(&h, &[HandoffState::Saved], HandoffState::AwaitingClear)
            .await
            .unwrap()
    }

    async fn save(&self, h: &Handoff) -> Handoff {
        self.store
            .transition_handoff(
                h.id,
                &[HandoffState::Requested, HandoffState::Composing],
                &HandoffChange {
                    body: Some("## Goal\nShip it"),
                    ..HandoffChange::to(HandoffState::Saved, self.now())
                },
            )
            .await
            .unwrap()
            .unwrap()
    }

    async fn runtime(&self, by: &Resolved, pid: Option<u32>, pane: Option<&str>) {
        self.store
            .record_runtime(&RuntimeReport {
                harness_pid: pid,
                pane_id: pane.map(Some),
                driver: pane.map(|_| Some(PaneDriver::Herdr)),
                ..RuntimeReport::empty(by.session.id, self.now())
            })
            .await
            .unwrap();
    }

    fn advance(&self, d: Duration) {
        self.clock.advance(d);
    }
}

fn project_of(r: &Resolved) -> ProjectId {
    r.project.as_ref().expect("has a project").id
}

fn reading(percent: f64, at: OffsetDateTime) -> ContextReading {
    ContextReading {
        percent,
        tokens: Some((percent * 2000.0) as i64),
        window: Some(200_000),
        source: "claude_transcript".into(),
        at,
    }
}

store_matrix!(
    create_one_live_per_session,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session("mac").await;
        let b = env.session("mac").await;
        let h = env.request(&a, HandoffTrigger::Context).await.unwrap();
        assert_eq!(h.state, HandoffState::Requested);
        assert_eq!(h.session_id, a.session.id);
        assert_eq!(h.agent_id, a.agent.id);
        assert_eq!(h.trigger, HandoffTrigger::Context);
        assert_eq!(h.requested_by, HandoffBy::Axle);
        assert_eq!(h.context_percent, Some(72.0));
        assert_eq!(h.compose_count, 0);
        assert_eq!(h.created_at, T0);
        // A second live one for the same session is refused; another session is free.
        assert!(env.request(&a, HandoffTrigger::Human).await.is_none());
        assert!(env.request(&b, HandoffTrigger::Human).await.is_some());
        assert_eq!(
            env.store.live_handoff(a.session.id).await.unwrap(),
            Some(h.clone())
        );
        assert_eq!(env.store.get_handoff(h.id).await.unwrap(), Some(h.clone()));
        assert!(
            env.store
                .get_handoff(HandoffId::new())
                .await
                .unwrap()
                .is_none()
        );
        // Once it ends, the session may hold a new one.
        env.go(&h, &[HandoffState::Requested], HandoffState::Cancelled)
            .await
            .unwrap();
        assert!(
            env.store
                .live_handoff(a.session.id)
                .await
                .unwrap()
                .is_none()
        );
        assert!(env.request(&a, HandoffTrigger::Human).await.is_some());
    }
);

store_matrix!(origin_round_trips, |store: Arc<dyn Store>| async move {
    let env = Env::new(store);
    for origin in [
        None,
        Some(HandoffOrigin::User),
        Some(HandoffOrigin::Context),
    ] {
        let a = env.session("mac").await;
        let h = env
            .store
            .create_handoff(&NewHandoff {
                session: a.session.id,
                agent: a.agent.id,
                project: project_of(&a),
                trigger: HandoffTrigger::Human,
                by: HandoffBy::Human,
                origin,
                task: None,
                context_percent: None,
                detail: None,
                now: env.now(),
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(h.origin, origin);
        let saved = env.save(&h).await;
        assert_eq!(saved.origin, origin);
        let read = env.store.get_handoff(h.id).await.unwrap().unwrap();
        assert_eq!(read.origin, origin);
    }
});

store_matrix!(
    session_handoffs_live_index,
    |store: Arc<dyn Store>| async move {
        // A consumed handoff and a live one coexist for one session; two live ones never.
        let env = Env::new(store);
        let a = env.session("mac").await;
        let h = env.awaiting(&a).await;
        env.store
            .consume_handoff(h.id, a.session.id, env.now())
            .await
            .unwrap()
            .unwrap();
        let live = env.request(&a, HandoffTrigger::Context).await.unwrap();
        assert!(env.request(&a, HandoffTrigger::Human).await.is_none());
        let all = env
            .store
            .list_handoffs(&HandoffQuery {
                session: Some(a.session.id),
                ..HandoffQuery::default()
            })
            .await
            .unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].id, live.id);
    }
);

store_matrix!(transition_guarded, |store: Arc<dyn Store>| async move {
    use HandoffState::*;
    let env = Env::new(store);
    let a = env.session("mac").await;
    // Every legal edge of the flow passes.
    let legal: &[&[HandoffState]] = &[
        &[
            Requested,
            Composing,
            Requested,
            Composing,
            Saved,
            Resetting,
            AwaitingClear,
            Cancelled,
        ],
        &[Requested, Saved, AwaitingClear],
        &[Requested, Composing, Expired],
        &[Requested, Expired],
        &[Requested, Saved, Resetting, Cancelled],
        &[Requested, Composing, Cancelled],
        &[Requested, Saved, Cancelled],
    ];
    for path in legal {
        let mut h = env.request(&a, HandoffTrigger::Human).await.unwrap();
        for pair in path.windows(2) {
            h = env
                .go(&h, &[pair[0]], pair[1])
                .await
                .unwrap_or_else(|| panic!("{} -> {} refused", pair[0], pair[1]));
            assert_eq!(h.state, pair[1]);
        }
        if h.state.is_live() {
            env.go(&h, &[h.state], Cancelled).await.unwrap();
        }
    }
    // Illegal edges are refused even when the caller names the current state.
    let h = env.awaiting(&a).await;
    let consumed = env
        .store
        .consume_handoff(h.id, a.session.id, env.now())
        .await
        .unwrap()
        .unwrap();
    assert!(env.go(&consumed, &[Consumed], Saved).await.is_none());
    let h = env.request(&a, HandoffTrigger::Human).await.unwrap();
    assert!(env.go(&h, &[Requested], Consumed).await.is_none());
    assert!(env.go(&h, &[Requested], Resetting).await.is_none());
    let cancelled = env.go(&h, &[Requested], Cancelled).await.unwrap();
    assert!(env.go(&cancelled, &[Cancelled], Composing).await.is_none());
    // A state other than the one named is refused (the guard is the row's state).
    let h = env.request(&a, HandoffTrigger::Human).await.unwrap();
    assert!(env.go(&h, &[Composing], Saved).await.is_none());
    assert_eq!(
        env.store.get_handoff(h.id).await.unwrap().unwrap().state,
        Requested
    );
});

store_matrix!(
    transition_stamps_times,
    |store: Arc<dyn Store>| async move {
        use HandoffState::*;
        let env = Env::new(store);
        let a = env.session("mac").await;
        let h = env.request(&a, HandoffTrigger::Context).await.unwrap();
        env.advance(Duration::minutes(1));
        let c = env
            .store
            .transition_handoff(
                h.id,
                &[Requested],
                &HandoffChange {
                    bump_compose: true,
                    ..HandoffChange::to(Composing, env.now())
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(c.composed_at, Some(T0 + Duration::minutes(1)));
        assert_eq!(c.compose_count, 1);
        assert_eq!(c.updated_at, T0 + Duration::minutes(1));
        env.advance(Duration::minutes(1));
        let s = env.save(&c).await;
        assert_eq!(s.saved_at, Some(T0 + Duration::minutes(2)));
        assert_eq!(s.body.as_deref(), Some("## Goal\nShip it"));
        assert_eq!(s.composed_at, c.composed_at);
        env.advance(Duration::minutes(1));
        let r = env
            .store
            .transition_handoff(
                h.id,
                &[Saved],
                &HandoffChange {
                    reset_mode: Some(ResetMode::Driver),
                    driver: Some(PaneDriver::Herdr),
                    ..HandoffChange::to(Resetting, env.now())
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(r.reset_at, Some(T0 + Duration::minutes(3)));
        assert_eq!(r.reset_mode, Some(ResetMode::Driver));
        assert_eq!(r.driver, Some(PaneDriver::Herdr));
        // A driver that failed falls back to the human: the first reset time stays.
        env.advance(Duration::minutes(1));
        let w = env
            .store
            .transition_handoff(
                h.id,
                &[Resetting],
                &HandoffChange {
                    reset_mode: Some(ResetMode::Human),
                    detail: Some("herdr pane did not hold this session"),
                    ..HandoffChange::to(AwaitingClear, env.now())
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(w.reset_at, Some(T0 + Duration::minutes(3)));
        assert_eq!(w.reset_mode, Some(ResetMode::Human));
        assert_eq!(w.driver, Some(PaneDriver::Herdr));
        assert_eq!(
            w.detail.as_deref(),
            Some("herdr pane did not hold this session")
        );
        assert_eq!(w.body.as_deref(), Some("## Goal\nShip it"));
        assert_eq!(w.updated_at, T0 + Duration::minutes(4));
    }
);

store_matrix!(
    list_filters_and_orders,
    |store: Arc<dyn Store>| async move {
        use HandoffState::*;
        let env = Env::new(store);
        let a = env.session("mac").await;
        let b = env.session("linux").await;
        let other = env
            .session_in("github.com/acme/other", "mac", "claude-code")
            .await;
        let a1 = env.request(&a, HandoffTrigger::Context).await.unwrap();
        env.go(&a1, &[Requested], Cancelled).await.unwrap();
        env.advance(Duration::seconds(1));
        let a2 = env.request(&a, HandoffTrigger::Human).await.unwrap();
        env.advance(Duration::seconds(1));
        let b1 = env.request(&b, HandoffTrigger::Human).await.unwrap();
        env.advance(Duration::seconds(1));
        let o1 = env.request(&other, HandoffTrigger::Human).await.unwrap();
        let ids = |hs: Vec<Handoff>| hs.into_iter().map(|h| h.id).collect::<Vec<_>>();
        let all = env
            .store
            .list_handoffs(&HandoffQuery::default())
            .await
            .unwrap();
        assert_eq!(ids(all), vec![o1.id, b1.id, a2.id, a1.id]);
        let of_a = env
            .store
            .list_handoffs(&HandoffQuery {
                agent: Some(a.agent.id),
                ..HandoffQuery::default()
            })
            .await
            .unwrap();
        assert_eq!(ids(of_a), vec![a2.id, a1.id]);
        let live_project = env
            .store
            .list_handoffs(&HandoffQuery {
                project: Some(project_of(&a)),
                states: HandoffState::LIVE.to_vec(),
                ..HandoffQuery::default()
            })
            .await
            .unwrap();
        assert_eq!(ids(live_project), vec![b1.id, a2.id]);
        let newest = env
            .store
            .list_handoffs(&HandoffQuery {
                limit: 1,
                ..HandoffQuery::default()
            })
            .await
            .unwrap();
        assert_eq!(ids(newest), vec![o1.id]);
        let cancelled = env
            .store
            .list_handoffs(&HandoffQuery {
                session: Some(a.session.id),
                states: vec![Cancelled],
                ..HandoffQuery::default()
            })
            .await
            .unwrap();
        assert_eq!(ids(cancelled), vec![a1.id]);
    }
);

store_matrix!(due_handoffs_by_age, |store: Arc<dyn Store>| async move {
    use HandoffState::*;
    let env = Env::new(store);
    let a = env.session("mac").await;
    let b = env.session("mac").await;
    let c = env.session("mac").await;
    let composing = env.request(&a, HandoffTrigger::Context).await.unwrap();
    env.go(&composing, &[Requested], Composing).await.unwrap();
    let resetting = env.request(&b, HandoffTrigger::Human).await.unwrap();
    env.save(&resetting).await;
    env.go(&resetting, &[Saved], Resetting).await.unwrap();
    // Saved and requested handoffs are never due: no timeout forces a reset.
    let saved = env.request(&c, HandoffTrigger::Human).await.unwrap();
    env.save(&saved).await;
    let none = env.store.due_handoffs(env.now(), env.now()).await.unwrap();
    assert!(none.is_empty(), "{none:?}");
    env.advance(Duration::minutes(5));
    let due = env
        .store
        .due_handoffs(
            env.now() - Duration::minutes(20),
            env.now() - Duration::minutes(2),
        )
        .await
        .unwrap();
    assert_eq!(
        due.iter().map(|h| h.id).collect::<Vec<_>>(),
        vec![resetting.id]
    );
    env.advance(Duration::minutes(20));
    let due = env
        .store
        .due_handoffs(
            env.now() - Duration::minutes(20),
            env.now() - Duration::minutes(2),
        )
        .await
        .unwrap();
    assert_eq!(
        due.iter().map(|h| h.id).collect::<Vec<_>>(),
        vec![composing.id, resetting.id]
    );
});

store_matrix!(
    folded_project_reads_survivor,
    |store: Arc<dyn Store>| async move {
        // A local project's handoffs follow it, and its agent's, when it adopts its git
        // remote's project.
        const FOLDER: &str = "0123456789abcdef";
        let env = Env::new(store);
        let in_folder = |key: &'static str| {
            let env = &env;
            async move {
                IdentityService::resolve(
                    &*env.store,
                    &*env.clock,
                    IdentityInput {
                        project_key: Some(key.into()),
                        folder: Some(FOLDER.into()),
                        host: "mac".into(),
                        harness: "claude-code".into(),
                        session: SessionId::new(),
                        token: common::token(&*env.store).await,
                    },
                )
                .await
                .unwrap()
            }
        };
        let local = in_folder("local/mac/axl-saas").await;
        let local_project = project_of(&local);
        let h = env.request(&local, HandoffTrigger::Human).await.unwrap();
        assert_eq!(h.project_id, local_project);
        let survivor = env
            .session_in("github.com/acme/axle-saas", "mac", "claude-code")
            .await;
        in_folder("github.com/acme/axle-saas").await;
        let out = IdentityService::adopt(&*env.store, &*env.clock, local_project)
            .await
            .unwrap();
        assert!(matches!(out, Adoption::Merged(_)), "{out:?}");
        let after = env.store.get_handoff(h.id).await.unwrap().unwrap();
        assert_eq!(after.project_id, project_of(&survivor));
        assert_eq!(after.agent_id, survivor.agent.id);
        // Reads by the folded ids resolve to the survivor.
        for q in [
            HandoffQuery {
                project: Some(local_project),
                ..HandoffQuery::default()
            },
            HandoffQuery {
                agent: Some(local.agent.id),
                ..HandoffQuery::default()
            },
        ] {
            let listed = env.store.list_handoffs(&q).await.unwrap();
            assert_eq!(listed.iter().map(|h| h.id).collect::<Vec<_>>(), vec![h.id]);
        }
        // A request through the folded identity is stored as the survivor's.
        env.go(&h, &[HandoffState::Requested], HandoffState::Cancelled)
            .await
            .unwrap();
        let again = env.request(&local, HandoffTrigger::Human).await.unwrap();
        assert_eq!(again.agent_id, survivor.agent.id);
        assert_eq!(again.project_id, project_of(&survivor));
    }
);

store_matrix!(runtime_upsert_partial, |store: Arc<dyn Store>| async move {
    let env = Env::new(store);
    let a = env.session("mac").await;
    env.store
        .record_runtime(&RuntimeReport {
            harness_session: Some("0123456789abcdef"),
            harness_pid: Some(4242),
            driver: Some(Some(PaneDriver::Herdr)),
            driver_usable: Some(true),
            pane_id: Some(Some("w1:p1")),
            ..RuntimeReport::empty(a.session.id, env.now())
        })
        .await
        .unwrap();
    env.advance(Duration::seconds(30));
    // A context-only report keeps the locator.
    env.store
        .record_runtime(&RuntimeReport {
            context: Some(reading(41.5, env.now())),
            ..RuntimeReport::empty(a.session.id, env.now())
        })
        .await
        .unwrap();
    let rt = env.store.session_runtime(&[a.session.id]).await.unwrap();
    assert_eq!(rt.len(), 1);
    let rt = &rt[0];
    assert_eq!(rt.harness_session.as_deref(), Some("0123456789abcdef"));
    assert_eq!(rt.harness_pid, Some(4242));
    assert_eq!(rt.driver, Some(PaneDriver::Herdr));
    assert!(rt.driver_usable);
    assert_eq!(rt.pane_id.as_deref(), Some("w1:p1"));
    assert_eq!(rt.context, Some(reading(41.5, T0 + Duration::seconds(30))));
    assert_eq!(rt.updated_at, T0 + Duration::seconds(30));
    // A locator-only report keeps the context; `Some(None)` clears.
    env.store
        .record_runtime(&RuntimeReport {
            driver: Some(None),
            driver_usable: Some(false),
            pane_id: Some(None),
            ..RuntimeReport::empty(a.session.id, env.now())
        })
        .await
        .unwrap();
    let rt = &env.store.session_runtime(&[a.session.id]).await.unwrap()[0];
    assert_eq!(rt.driver, None);
    assert!(!rt.driver_usable);
    assert_eq!(rt.pane_id, None);
    assert_eq!(rt.harness_pid, Some(4242));
    assert_eq!(rt.context.as_ref().map(|c| c.percent), Some(41.5));
});

store_matrix!(runtime_context_moves_forward_only, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let a = env.session("mac").await;
    let at = |s: i64| T0 + Duration::seconds(s);
    for (pct, when) in [
        (50.0, at(60)),
        (40.0, at(30)),
        (55.0, at(60)),
        (60.0, at(90)),
    ] {
        env.store
            .record_runtime(&RuntimeReport {
                context: Some(reading(pct, when)),
                ..RuntimeReport::empty(a.session.id, at(100))
            })
            .await
            .unwrap();
        let rt = &env.store.session_runtime(&[a.session.id]).await.unwrap()[0];
        let expect = match pct {
            40.0 => 50.0,
            p => p,
        };
        assert_eq!(rt.context.as_ref().unwrap().percent, expect, "{pct}");
    }
    let rt = &env.store.session_runtime(&[a.session.id]).await.unwrap()[0];
    assert_eq!(rt.context, Some(reading(60.0, at(90))));
});

store_matrix!(runtime_context_low_keeps_the_latest, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let a = env.session("mac").await;
    let at = |s: i64| T0 + Duration::seconds(s);
    for (low, expect) in [(Some(60), 60), (Some(30), 60), (None, 60), (Some(90), 90)] {
        env.store
            .record_runtime(&RuntimeReport {
                context_low_at: low.map(at),
                ..RuntimeReport::empty(a.session.id, at(100))
            })
            .await
            .unwrap();
        let rt = &env.store.session_runtime(&[a.session.id]).await.unwrap()[0];
        assert_eq!(rt.context_low_at, Some(at(expect)), "{low:?}");
    }
});

store_matrix!(runtime_reads_many, |store: Arc<dyn Store>| async move {
    let env = Env::new(store);
    let a = env.session("mac").await;
    let b = env.session("mac").await;
    let c = env.session("mac").await;
    env.runtime(&a, Some(1), None).await;
    env.runtime(&b, Some(2), Some("w1:p2")).await;
    let mut rows = env
        .store
        .session_runtime(&[a.session.id, b.session.id, c.session.id])
        .await
        .unwrap();
    rows.sort_by_key(|r| r.harness_pid);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].session_id, a.session.id);
    assert_eq!(rows[1].session_id, b.session.id);
    assert_eq!(rows[1].pane_id.as_deref(), Some("w1:p2"));
    assert!(env.store.session_runtime(&[]).await.unwrap().is_empty());
});

store_matrix!(rekey_match_rules, |store: Arc<dyn Store>| async move {
    let env = Env::new(store);
    let old = env.session("mac").await;
    env.runtime(&old, Some(4242), Some("w1:p1")).await;
    let h = env.awaiting(&old).await;
    let fresh = env.session("mac").await;
    let m = |pid: Option<u32>, pane: Option<&'static str>| RekeyMatch {
        to: fresh.session.id,
        agent: fresh.agent.id,
        host: "mac",
        harness_pid: pid,
        pane_id: pane,
        since: T0 - Duration::minutes(30),
    };
    // The same harness pid; the same pane when no pid is given.
    let found = env.store.rekey_match(&m(Some(4242), None)).await.unwrap();
    assert_eq!(found.map(|f| f.id), Some(h.id));
    let found = env
        .store
        .rekey_match(&m(None, Some("w1:p1")))
        .await
        .unwrap();
    assert_eq!(found.map(|f| f.id), Some(h.id));
    // A pid wins over the pane: another pid in the same pane is not a match.
    assert!(
        env.store
            .rekey_match(&m(Some(1), Some("w1:p1")))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        env.store
            .rekey_match(&m(None, Some("w1:p9")))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        env.store
            .rekey_match(&m(None, None))
            .await
            .unwrap()
            .is_none()
    );
    // Another host, another agent, the handoff's own session, outside the window: none.
    let mut other_host = m(Some(4242), None);
    other_host.host = "linux";
    assert!(env.store.rekey_match(&other_host).await.unwrap().is_none());
    let codex = env.session_in(PROJECT, "mac", "codex").await;
    let mut other_agent = m(Some(4242), None);
    other_agent.agent = codex.agent.id;
    assert!(env.store.rekey_match(&other_agent).await.unwrap().is_none());
    let mut own = m(Some(4242), None);
    own.to = old.session.id;
    assert!(env.store.rekey_match(&own).await.unwrap().is_none());
    let mut late = m(Some(4242), None);
    late.since = T0 + Duration::seconds(1);
    assert!(env.store.rekey_match(&late).await.unwrap().is_none());
    // Consumed: no longer a match.
    env.store
        .consume_handoff(h.id, fresh.session.id, env.now())
        .await
        .unwrap()
        .unwrap();
    assert!(
        env.store
            .rekey_match(&m(Some(4242), None))
            .await
            .unwrap()
            .is_none()
    );
    // A saved handoff whose reset has not started is not a match either.
    let saved = env.request(&old, HandoffTrigger::Human).await.unwrap();
    env.save(&saved).await;
    assert!(
        env.store
            .rekey_match(&m(Some(4242), None))
            .await
            .unwrap()
            .is_none()
    );
});

store_matrix!(consume_once, |store: Arc<dyn Store>| async move {
    let env = Env::new(store);
    let a = env.session("mac").await;
    let b = env.session("mac").await;
    // Not before it is saved.
    let h = env.request(&a, HandoffTrigger::Human).await.unwrap();
    assert!(
        env.store
            .consume_handoff(h.id, b.session.id, env.now())
            .await
            .unwrap()
            .is_none()
    );
    let h = env.save(&h).await;
    env.advance(Duration::minutes(1));
    let c = env
        .store
        .consume_handoff(h.id, b.session.id, env.now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(c.state, HandoffState::Consumed);
    assert_eq!(c.to_session_id, Some(b.session.id));
    assert_eq!(c.consumed_at, Some(T0 + Duration::minutes(1)));
    assert_eq!(c.body.as_deref(), Some("## Goal\nShip it"));
    // A second SessionStart gets nothing; the body stays readable.
    assert!(
        env.store
            .consume_handoff(h.id, a.session.id, env.now())
            .await
            .unwrap()
            .is_none()
    );
    let read = env.store.get_handoff(h.id).await.unwrap().unwrap();
    assert_eq!(read.to_session_id, Some(b.session.id));
    assert_eq!(read.body.as_deref(), Some("## Goal\nShip it"));
});

/// Session-addressed mail from `from` to `to`.
fn session_mail(from: &Resolved, to: &Resolved, at: OffsetDateTime) -> Message {
    Message {
        id: MessageId::new(),
        project_id: from.project.as_ref().map(|p| p.id),
        from: Actor::Agent(from.agent.id, from.session.id),
        to: Address::Session(to.session.id),
        subject: None,
        body: "ping".into(),
        importance: Importance::Normal,
        task_id: None,
        reply_to: None,
        created_at: at,
        kind: MessageKind::Message,
        options: vec![],
    }
}

store_matrix!(rekey_moves_exactly, |store: Arc<dyn Store>| async move {
    let env = Env::new(store);
    let old = env.session("mac").await;
    let peer = env.session("linux").await;
    // Held tasks in each held status, and two that are not held.
    let claimed = env.claimed(&old).await;
    let blocked = env.claimed(&old).await;
    env.svc.block(&old, blocked.id, "waiting").await.unwrap();
    let review = env.claimed(&old).await;
    env.svc.to_review(&old, review.id, None).await.unwrap();
    let planning = env.task(&old, true).await;
    let planning = env.claim(&old, &planning).await;
    assert_eq!(planning.status, TaskStatus::Planning);
    let done = env.claimed(&old).await;
    env.svc
        .complete(&old, done.id, Completion::default())
        .await
        .unwrap();
    let open = env.task(&old, false).await;
    // A pinned workspace.
    env.store
        .record_workspace(&WorkspaceWrite {
            session: old.session.id,
            actor: Actor::Agent(old.agent.id, old.session.id),
            host: "mac",
            path: "/work/axle",
            branch: Some("feat/x"),
            now: env.now(),
            token: None,
            explicit: Some((claimed.id, old.agent.id)),
        })
        .await
        .unwrap();
    // An active and a done delegation.
    let dispatch = |call: &'static str| DelegationDispatch {
        session: old.session.id,
        agent: old.agent.id,
        project: Some(project_of(&old)),
        call_id: Some(call),
        description: "sub",
        brief: "brief",
        model: None,
        subagent_type: None,
        isolation: None,
        task_hints: &[],
        launch: None,
        now: env.now(),
    };
    let active = env.store.record_delegation(&dispatch("c1")).await.unwrap();
    let finished = env.store.record_delegation(&dispatch("c2")).await.unwrap();
    env.store
        .record_delegation(&DelegationDispatch {
            launch: Some(axle::store::DelegationLaunch {
                harness_agent_id: Some("sub2"),
                output_path: None,
                completed: true,
            }),
            ..dispatch("c2")
        })
        .await
        .unwrap();
    // Pending wakes.
    env.store
        .defer_wake(&PendingWake {
            session: old.session.id,
            task: Some(claimed.id),
            trigger: WakeTrigger::PeerPost,
            from: None,
            at: env.now(),
        })
        .await
        .unwrap();
    // Session mail: one unacked, one acked; agent-addressed mail stays.
    let unacked = env
        .store
        .insert_message(&session_mail(&peer, &old, env.now()), None)
        .await
        .unwrap();
    let acked = env
        .store
        .insert_message(&session_mail(&peer, &old, env.now()), None)
        .await
        .unwrap();
    let to_old = Recipient::Agent {
        agent: old.agent.id,
        session: old.session.id,
    };
    env.store
        .ack_messages(to_old, &[acked.id], env.now())
        .await
        .unwrap();
    let mut agent_mail = session_mail(&peer, &old, env.now());
    agent_mail.to = Address::Agent(old.agent.id);
    env.store.insert_message(&agent_mail, None).await.unwrap();
    // A wake reservation (the session must be idle and live to take one).
    env.store
        .report_turn(
            old.session.id,
            Some(TurnState::Idle),
            Some(WakeChannel::ClaudeSocket),
            env.now(),
        )
        .await
        .unwrap();
    env.advance(Duration::seconds(10));
    assert!(
        env.store
            .reserve_session(&Reservation {
                session: old.session.id,
                task: Some(claimed.id),
                now: env.now(),
                until: env.now() + Duration::minutes(2),
                live_since: env.now() - Duration::minutes(5),
                idle_before: env.now(),
                new_job: false,
                claim_cap: 1,
                allow_unsanctioned: false,
            })
            .await
            .unwrap()
    );
    let leases_before: Vec<_> =
        futures_leases(&env, &[claimed.id, blocked.id, review.id, planning.id]).await;

    // The fresh session of the same agent continues.
    let fresh = env.session("mac").await;
    assert_eq!(fresh.agent.id, old.agent.id);
    let h = env.awaiting(&old).await;
    env.advance(Duration::seconds(5));
    let out = env
        .store
        .rekey_session(
            old.session.id,
            fresh.session.id,
            h.id,
            HandoffTrigger::Human,
            env.now(),
        )
        .await
        .unwrap()
        .unwrap();
    let mut held = vec![claimed.id, blocked.id, review.id, planning.id];
    held.sort();
    let mut moved = out.tasks.clone();
    moved.sort();
    assert_eq!(moved, held);
    assert_eq!(out.delegations, 1);
    assert_eq!(out.wakes, 1);
    assert_eq!(out.mail, 1);
    assert!(out.reservation);

    for id in &held {
        let t = env.store.get_task(*id).await.unwrap().unwrap();
        assert_eq!(t.owner_session_id, Some(fresh.session.id), "{id}");
        let events = env.store.task_events(*id).await.unwrap();
        let last = events.last().unwrap();
        assert_eq!(last.kind, TaskEventKind::HandedOff);
        let p = last.payload.as_ref().unwrap();
        assert_eq!(p["from_session"], old.session.id.to_string());
        assert_eq!(p["to_session"], fresh.session.id.to_string());
        assert_eq!(p["handoff"], h.id.to_string());
        assert_eq!(p["trigger"], "human");
    }
    assert_eq!(
        futures_leases(&env, &[claimed.id, blocked.id, review.id, planning.id]).await,
        leases_before
    );
    for id in [done.id, open.id] {
        let events = env.store.task_events(id).await.unwrap();
        assert!(events.iter().all(|e| e.kind != TaskEventKind::HandedOff));
    }
    let done = env.store.get_task(done.id).await.unwrap().unwrap();
    assert_ne!(done.owner_session_id, Some(fresh.session.id));
    // Delegations: the active one moved, the done one stayed.
    let of = |s: SessionId| DelegationQuery {
        session: Some(s),
        ..DelegationQuery::default()
    };
    let fresh_delegations = env
        .store
        .list_delegations(&of(fresh.session.id), env.now())
        .await
        .unwrap();
    assert_eq!(
        fresh_delegations.iter().map(|d| d.id).collect::<Vec<_>>(),
        vec![active.id]
    );
    let old_delegations = env
        .store
        .list_delegations(&of(old.session.id), env.now())
        .await
        .unwrap();
    assert_eq!(
        old_delegations
            .iter()
            .map(|d| (d.id, d.status))
            .collect::<Vec<_>>(),
        vec![(finished.id, DelegationStatus::Done)]
    );
    // Pending wakes.
    assert!(
        env.store
            .pending_wakes(Some(old.session.id))
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        env.store
            .pending_wakes(Some(fresh.session.id))
            .await
            .unwrap()
            .len(),
        1
    );
    // Mail: the unacked session row moved; the fresh session sees it, the agent row stays.
    let to_fresh = Recipient::Agent {
        agent: fresh.agent.id,
        session: fresh.session.id,
    };
    let inbox = env
        .store
        .inbox(to_fresh, &Default::default(), env.now())
        .await
        .unwrap();
    let ids: Vec<_> = inbox.iter().map(|i| i.message.id).collect();
    assert!(ids.contains(&unacked.id), "{ids:?}");
    assert!(!ids.contains(&acked.id), "{ids:?}");
    assert!(ids.contains(&agent_mail.id), "{ids:?}");
    // The reservation moved.
    let s_old = env
        .store
        .get_session(old.session.id)
        .await
        .unwrap()
        .unwrap();
    let s_new = env
        .store
        .get_session(fresh.session.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(s_old.wake_task_id, None);
    assert_eq!(s_old.wake_until, None);
    assert_eq!(s_new.wake_task_id, Some(claimed.id));
    assert!(s_new.wake_until.is_some());
    // The workspace pin moved: automatic capture from the fresh session is still pinned.
    let ws = env.store.task_workspace(claimed.id).await.unwrap().unwrap();
    assert_eq!(ws.path, "/work/axle");
    env.store
        .record_workspace(&WorkspaceWrite {
            session: fresh.session.id,
            actor: Actor::Agent(fresh.agent.id, fresh.session.id),
            host: "mac",
            path: "/elsewhere",
            branch: None,
            now: env.now(),
            token: None,
            explicit: None,
        })
        .await
        .unwrap();
    let ws = env.store.task_workspace(claimed.id).await.unwrap().unwrap();
    assert_eq!(ws.path, "/work/axle");
});

/// `(lease_expires_at, lease_epoch)` of each task.
async fn futures_leases(
    env: &Env,
    ids: &[axle::domain::TaskId],
) -> Vec<(Option<OffsetDateTime>, i64)> {
    let mut out = Vec::new();
    for id in ids {
        let t = env.store.get_task(*id).await.unwrap().unwrap();
        out.push((t.lease_expires_at, t.lease_epoch));
    }
    out
}

store_matrix!(
    lease_untouched_by_rekey,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let old = env.session("mac").await;
        let t = env.claimed(&old).await;
        let before = env.store.get_task(t.id).await.unwrap().unwrap();
        let fresh = env.session("mac").await;
        let h = env.awaiting(&old).await;
        env.advance(Duration::minutes(1));
        env.store
            .rekey_session(
                old.session.id,
                fresh.session.id,
                h.id,
                HandoffTrigger::Context,
                env.now(),
            )
            .await
            .unwrap()
            .unwrap();
        let after = env.store.get_task(t.id).await.unwrap().unwrap();
        assert_eq!(after.lease_expires_at, before.lease_expires_at);
        assert_eq!(after.lease_epoch, before.lease_epoch);
        assert_eq!(after.owner_agent_id, before.owner_agent_id);
        assert_eq!(after.status, TaskStatus::Claimed);
        // The fresh session holds it: it can renew it.
        env.svc.renew(&fresh, t.id).await.unwrap();
    }
);

store_matrix!(
    rekey_refuses_other_agent,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let old = env.session("mac").await;
        let t = env.claimed(&old).await;
        let h = env.awaiting(&old).await;
        let codex = env.session_in(PROJECT, "mac", "codex").await;
        let other_host = env.session("linux").await;
        for to in [&codex, &other_host] {
            assert!(
                env.store
                    .rekey_session(
                        old.session.id,
                        to.session.id,
                        h.id,
                        HandoffTrigger::Human,
                        env.now()
                    )
                    .await
                    .unwrap()
                    .is_none()
            );
        }
        assert!(
            env.store
                .rekey_session(
                    old.session.id,
                    SessionId::new(),
                    h.id,
                    HandoffTrigger::Human,
                    env.now()
                )
                .await
                .unwrap()
                .is_none()
        );
        let t = env.store.get_task(t.id).await.unwrap().unwrap();
        assert_eq!(t.owner_session_id, Some(old.session.id));
        let events = env.store.task_events(t.id).await.unwrap();
        assert!(events.iter().all(|e| e.kind != TaskEventKind::HandedOff));
    }
);

store_matrix!(
    rekey_same_session_noop,
    |store: Arc<dyn Store>| async move {
        // Claude Code's /clear keeps the bridge: the session is the same, nothing moves, and
        // each held task records the handoff.
        let env = Env::new(store);
        let a = env.session("mac").await;
        let t = env.claimed(&a).await;
        let done = env.claimed(&a).await;
        env.svc
            .complete(&a, done.id, Completion::default())
            .await
            .unwrap();
        let h = env.awaiting(&a).await;
        let out = env
            .store
            .rekey_session(
                a.session.id,
                a.session.id,
                h.id,
                HandoffTrigger::Context,
                env.now(),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(out.tasks, vec![t.id]);
        assert_eq!((out.delegations, out.wakes, out.mail), (0, 0, 0));
        assert!(!out.reservation);
        let after = env.store.get_task(t.id).await.unwrap().unwrap();
        assert_eq!(after.owner_session_id, Some(a.session.id));
        let events = env.store.task_events(t.id).await.unwrap();
        let handed: Vec<_> = events
            .iter()
            .filter(|e| e.kind == TaskEventKind::HandedOff)
            .collect();
        assert_eq!(handed.len(), 1);
        assert_eq!(handed[0].payload.as_ref().unwrap()["trigger"], "context");
        assert!(
            env.store
                .task_events(done.id)
                .await
                .unwrap()
                .iter()
                .all(|e| e.kind != TaskEventKind::HandedOff)
        );
    }
);

store_matrix!(
    rekey_delegation_call_clash,
    |store: Arc<dyn Store>| async move {
        // The fresh session already has a delegation with the same call id: the old one stays.
        let env = Env::new(store);
        let old = env.session("mac").await;
        let fresh = env.session("mac").await;
        let dispatch = |s: &Resolved, call: &'static str| DelegationDispatch {
            session: s.session.id,
            agent: s.agent.id,
            project: Some(project_of(s)),
            call_id: Some(call),
            description: "sub",
            brief: "brief",
            model: None,
            subagent_type: None,
            isolation: None,
            task_hints: &[],
            launch: None,
            now: env.now(),
        };
        let clash = env
            .store
            .record_delegation(&dispatch(&old, "c1"))
            .await
            .unwrap();
        let moves = env
            .store
            .record_delegation(&dispatch(&old, "c2"))
            .await
            .unwrap();
        let theirs = env
            .store
            .record_delegation(&dispatch(&fresh, "c1"))
            .await
            .unwrap();
        let h = env.awaiting(&old).await;
        let out = env
            .store
            .rekey_session(
                old.session.id,
                fresh.session.id,
                h.id,
                HandoffTrigger::Human,
                env.now(),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(out.delegations, 1);
        let of = |s: SessionId| DelegationQuery {
            session: Some(s),
            ..DelegationQuery::default()
        };
        let mut fresh_ids: Vec<_> = env
            .store
            .list_delegations(&of(fresh.session.id), env.now())
            .await
            .unwrap()
            .into_iter()
            .map(|d| d.id)
            .collect();
        fresh_ids.sort();
        let mut want = vec![moves.id, theirs.id];
        want.sort();
        assert_eq!(fresh_ids, want);
        let old_ids: Vec<_> = env
            .store
            .list_delegations(&of(old.session.id), env.now())
            .await
            .unwrap()
            .into_iter()
            .map(|d| d.id)
            .collect();
        assert_eq!(old_ids, vec![clash.id]);
    }
);

store_matrix!(rekey_pending_wake_clash_keeps_new, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let old = env.session("mac").await;
    let fresh = env.session("mac").await;
    let t = env.claimed(&old).await;
    let wake = |s: &Resolved, trigger: WakeTrigger, at: OffsetDateTime| PendingWake {
        session: s.session.id,
        task: Some(t.id),
        trigger,
        from: None,
        at,
    };
    env.store
        .defer_wake(&wake(&old, WakeTrigger::PeerPost, env.now()))
        .await
        .unwrap();
    env.store
        .defer_wake(&wake(&fresh, WakeTrigger::HumanPost, env.now()))
        .await
        .unwrap();
    let h = env.awaiting(&old).await;
    let out = env
        .store
        .rekey_session(
            old.session.id,
            fresh.session.id,
            h.id,
            HandoffTrigger::Human,
            env.now(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(out.wakes, 0);
    assert!(
        env.store
            .pending_wakes(Some(old.session.id))
            .await
            .unwrap()
            .is_empty()
    );
    let kept = env
        .store
        .pending_wakes(Some(fresh.session.id))
        .await
        .unwrap();
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].trigger, WakeTrigger::HumanPost);
});

store_matrix!(
    handoff_triggers_round_trip,
    |store: Arc<dyn Store>| async move {
        // The new wake triggers store and read back on a deferred wake.
        let env = Env::new(store);
        let a = env.session("mac").await;
        let t = env.claimed(&a).await;
        for trigger in [WakeTrigger::HandoffCompose, WakeTrigger::HandoffContinue] {
            env.store
                .defer_wake(&PendingWake {
                    session: a.session.id,
                    task: Some(t.id),
                    trigger,
                    from: None,
                    at: env.now(),
                })
                .await
                .unwrap();
            let read = env.store.pending_wakes(Some(a.session.id)).await.unwrap();
            assert_eq!(read[0].trigger, trigger);
        }
    }
);

store_matrix!(rekey_moves_taskless_pending_wakes, |store: Arc<
    dyn Store,
>| async move {
    // A taskless inbox wake deferred for the old session moves; when the fresh session has
    // its own taskless wake already, that one is kept and the old one dropped.
    let env = Env::new(store);
    let old = env.session("mac").await;
    let fresh = env.session("mac").await;
    let inbox = |s: &Resolved, trigger: WakeTrigger| PendingWake {
        session: s.session.id,
        task: None,
        trigger,
        from: None,
        at: env.now(),
    };
    env.store
        .defer_wake(&inbox(&old, WakeTrigger::HumanReply))
        .await
        .unwrap();
    let h = env.awaiting(&old).await;
    let out = env
        .store
        .rekey_session(
            old.session.id,
            fresh.session.id,
            h.id,
            HandoffTrigger::Human,
            env.now(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(out.wakes, 1);
    let moved = env
        .store
        .pending_wakes(Some(fresh.session.id))
        .await
        .unwrap();
    assert_eq!(moved.len(), 1);
    assert_eq!(moved[0].task, None);
    assert_eq!(moved[0].trigger, WakeTrigger::HumanReply);

    let third = env.session("mac").await;
    env.store
        .defer_wake(&inbox(&third, WakeTrigger::HumanPost))
        .await
        .unwrap();
    let h2 = env.awaiting(&fresh).await;
    let out = env
        .store
        .rekey_session(
            fresh.session.id,
            third.session.id,
            h2.id,
            HandoffTrigger::Human,
            env.now(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(out.wakes, 0);
    assert!(
        env.store
            .pending_wakes(Some(fresh.session.id))
            .await
            .unwrap()
            .is_empty()
    );
    let kept = env
        .store
        .pending_wakes(Some(third.session.id))
        .await
        .unwrap();
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].trigger, WakeTrigger::HumanPost);

    // A task's wake still moves when the fresh session holds a taskless one.
    let t = env.claimed(&third).await;
    let fourth = env.session("mac").await;
    env.store
        .defer_wake(&inbox(&fourth, WakeTrigger::HumanPost))
        .await
        .unwrap();
    env.store
        .defer_wake(&PendingWake {
            task: Some(t.id),
            ..inbox(&third, WakeTrigger::PeerPost)
        })
        .await
        .unwrap();
    let h3 = env.awaiting(&third).await;
    let out = env
        .store
        .rekey_session(
            third.session.id,
            fourth.session.id,
            h3.id,
            HandoffTrigger::Human,
            env.now(),
        )
        .await
        .unwrap()
        .unwrap();
    // The task row moves; the taskless one clashes with fourth's and is dropped.
    assert_eq!(out.wakes, 1);
    let mut tasks: Vec<_> = env
        .store
        .pending_wakes(Some(fourth.session.id))
        .await
        .unwrap()
        .into_iter()
        .map(|w| w.task)
        .collect();
    tasks.sort();
    assert_eq!(tasks, vec![None, Some(t.id)]);
});

store_matrix!(retarget_consumed_only, |store: Arc<dyn Store>| async move {
    // A bridge that registers after the hook consumed the handoff takes it over: the
    // destination moves once, guarded on the destination it had.
    let env = Env::new(store);
    let a = env.session("mac").await;
    let b = env.session("mac").await;
    let c = env.session("mac").await;
    let h = env.awaiting(&a).await;
    assert!(
        env.store
            .retarget_handoff(h.id, a.session.id, b.session.id, env.now())
            .await
            .unwrap()
            .is_none(),
        "not consumed yet"
    );
    env.store
        .consume_handoff(h.id, a.session.id, env.now())
        .await
        .unwrap()
        .unwrap();
    env.advance(Duration::seconds(5));
    let moved = env
        .store
        .retarget_handoff(h.id, a.session.id, b.session.id, env.now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(moved.to_session_id, Some(b.session.id));
    assert_eq!(moved.state, HandoffState::Consumed);
    assert_eq!(moved.updated_at, env.now());
    // A stale `from` changes nothing.
    assert!(
        env.store
            .retarget_handoff(h.id, a.session.id, c.session.id, env.now())
            .await
            .unwrap()
            .is_none()
    );
    let read = env.store.get_handoff(h.id).await.unwrap().unwrap();
    assert_eq!(read.to_session_id, Some(b.session.id));
});

store_matrix!(
    create_keeps_its_detail,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session("mac").await;
        let h = env
            .store
            .create_handoff(&NewHandoff {
                session: a.session.id,
                agent: a.agent.id,
                project: project_of(&a),
                trigger: HandoffTrigger::Human,
                by: HandoffBy::Human,
                origin: None,
                task: None,
                context_percent: None,
                detail: Some("Asked again: the last handoff was outdated".into()),
                now: env.now(),
            })
            .await
            .unwrap()
            .unwrap();
        let want = Some("Asked again: the last handoff was outdated");
        assert_eq!(h.detail.as_deref(), want);
        let read = env.store.get_handoff(h.id).await.unwrap().unwrap();
        assert_eq!(read.detail.as_deref(), want);
        // A move that sets no detail keeps it.
        let saved = env.save(&h).await;
        assert_eq!(saved.detail.as_deref(), want);
        // Without one, none is stored.
        let b = env.session("mac").await;
        assert_eq!(
            env.request(&b, HandoffTrigger::Human).await.unwrap().detail,
            None
        );
    }
);

// `handoff_tick_due`: a handoff in any live state, or one consumed at or after the cut-off.
store_matrix!(
    handoff_tick_due_live_or_recent,
    |store: Arc<dyn Store>| async move {
        use HandoffState::*;
        let env = Env::new(store);
        let since = |env: &Env| env.now() - Duration::minutes(10);
        assert!(
            !env.store.handoff_tick_due(since(&env)).await.unwrap(),
            "none"
        );
        let a = env.session("mac").await;
        let h = env.request(&a, HandoffTrigger::Human).await.unwrap();
        // Every live state counts.
        let mut at = Requested;
        for to in [Composing, Saved, Resetting, AwaitingClear] {
            assert!(
                env.store.handoff_tick_due(since(&env)).await.unwrap(),
                "{at:?}"
            );
            if to == Saved {
                env.save(&h).await;
            } else {
                env.go(&h, &[at], to).await.unwrap();
            }
            at = to;
        }
        assert_eq!(
            HandoffState::LIVE,
            [Requested, Composing, Saved, Resetting, AwaitingClear]
        );
        assert!(
            env.store.handoff_tick_due(since(&env)).await.unwrap(),
            "{at:?}"
        );
        // Consumed: due inside the window, not after it.
        env.store
            .consume_handoff(h.id, a.session.id, env.now())
            .await
            .unwrap()
            .unwrap();
        assert!(env.store.handoff_tick_due(since(&env)).await.unwrap());
        assert!(
            env.store.handoff_tick_due(env.now()).await.unwrap(),
            "at the cut-off"
        );
        env.advance(Duration::minutes(10) + Duration::seconds(1));
        assert!(!env.store.handoff_tick_due(since(&env)).await.unwrap());
        // Cancelled is not live.
        let b = env.session("mac").await;
        let c = env.request(&b, HandoffTrigger::Human).await.unwrap();
        assert!(env.store.handoff_tick_due(since(&env)).await.unwrap());
        env.go(&c, &[Requested], Cancelled).await.unwrap();
        assert!(!env.store.handoff_tick_due(since(&env)).await.unwrap());
    }
);
