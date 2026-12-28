//! `HandoffService` (docs/superpowers/specs/2026-12-01-session-handoff-design.md): requests
//! and their refusals, the compose wake, cancel, save and read, the Stop-hook compose, the
//! reset by the human at a safe point, SessionStart consumption with re-keying, PreCompact,
//! expiry and the continue prompt.

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::config::ServerConfig;
use axle::domain::{
    Eligibility, HandoffBy, HandoffOrigin, HandoffState, HandoffTrigger, PaneDriver, ProjectId,
    ResetMode, SessionId, Task, TaskEventKind, TurnState, WakeChannel, WakeKind, WakeOutcome,
    WakeTrigger,
};
use axle::events::Event;
use axle::http::AppState;
use axle::service::handoff::rules::{self, Mode};
use axle::service::handoff::{Locator, RequestError, ResetReport, SaveError, StartReport, text};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, ClaimOutcome, NewTask};
use axle::store::{
    AttemptQuery, DelegationActivity, DelegationDispatch, Handoff, HandoffChange, RuntimeReport,
    Store,
};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};
use tokio::sync::broadcast::Receiver;

const T0: OffsetDateTime = datetime!(2026-12-01 9:00 UTC);
const PROJECT: &str = "github.com/reyemtech/axle";

struct Env {
    state: AppState,
    clock: Arc<TestClock>,
    events: Receiver<Event>,
}

impl Env {
    fn new(store: Arc<dyn Store>) -> Self {
        let clock = Arc::new(TestClock::new(T0));
        let config = ServerConfig::from_lookup(|k| match k {
            "DATABASE_URL" => Some("sqlite::memory:".into()),
            "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
            _ => None,
        })
        .unwrap();
        let state = AppState::new(store, clock.clone(), config);
        let events = state.bus.subscribe();
        Self {
            state,
            clock,
            events,
        }
    }

    fn store(&self) -> &dyn Store {
        &*self.state.store
    }

    fn now(&self) -> OffsetDateTime {
        self.clock.now()
    }

    fn advance(&self, d: Duration) {
        self.clock.advance(d);
    }

    async fn session_as(&self, host: &str, harness: &str) -> Resolved {
        let (token, _) = self.state.auth.create("test").await.unwrap();
        IdentityService::resolve(
            self.store(),
            &*self.clock,
            IdentityInput {
                project_key: Some(PROJECT.into()),
                folder: None,
                host: host.into(),
                harness: harness.into(),
                session: SessionId::new(),
                token,
            },
        )
        .await
        .unwrap()
    }

    async fn session(&self) -> Resolved {
        self.session_as("mac", "claude-code").await
    }

    /// Reports `s` idle with a Claude socket, then lets it settle.
    async fn idle(&self, s: &Resolved) {
        self.state
            .wake
            .on_turn_report(
                s.session.id,
                Some(TurnState::Idle),
                Some(WakeChannel::ClaudeSocket),
                None,
            )
            .await
            .unwrap();
        self.advance(Duration::seconds(10));
        self.beat(s).await;
    }

    /// An idle report, as `/v1/turn` makes it at the end of a turn, with no settle.
    async fn turn_ends(&self, s: &Resolved) {
        self.state
            .wake
            .on_turn_report(
                s.session.id,
                Some(TurnState::Idle),
                Some(WakeChannel::ClaudeSocket),
                None,
            )
            .await
            .unwrap();
        self.state
            .handoff
            .on_turn(s.session.id, Some(TurnState::Idle))
            .await
            .unwrap();
    }

    /// A busy report, as `/v1/turn` makes it: the wake service, then the handoff service.
    async fn busy(&self, s: &Resolved) {
        self.state
            .wake
            .on_turn_report(
                s.session.id,
                Some(TurnState::Busy),
                Some(WakeChannel::ClaudeSocket),
                None,
            )
            .await
            .unwrap();
        self.state
            .handoff
            .on_turn(s.session.id, Some(TurnState::Busy))
            .await
            .unwrap();
    }

    async fn beat(&self, s: &Resolved) {
        self.store()
            .touch_heartbeat(s.session.id, self.now())
            .await
            .unwrap();
    }

    async fn claimed(&self, by: &Resolved) -> Task {
        let t = self
            .state
            .tasks
            .create(
                Caller::Agent(by),
                NewTask {
                    project_id: project_of(by),
                    title: "hand off".into(),
                    eligibility: Eligibility::default(),
                    requires_plan: Some(false),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        match self.state.tasks.claim(by, t.id).await.unwrap() {
            ClaimOutcome::Claimed(t) => t,
            other => panic!("expected Claimed, got {other:?}"),
        }
    }

    async fn human(&self, s: &Resolved) -> Result<Handoff, RequestError> {
        self.state
            .handoff
            .request(s.session.id, HandoffTrigger::Human, HandoffBy::Human, None)
            .await
            .unwrap()
    }

    async fn get(&self, h: &Handoff) -> Handoff {
        self.store().get_handoff(h.id).await.unwrap().unwrap()
    }

    /// The wake prompts published since the last call: `(session, trigger, text)`.
    fn wakes(&mut self) -> Vec<(SessionId, WakeTrigger, String)> {
        let mut out = Vec::new();
        while let Ok(e) = self.events.try_recv() {
            if let Event::WakeRequested {
                session,
                trigger,
                text,
                ..
            } = e
            {
                out.push((session, trigger, text));
            }
        }
        out
    }

    /// The resets published since the last call: `(session, handoff, driver, expect)`.
    fn resets(
        &mut self,
    ) -> Vec<(
        SessionId,
        axle::domain::HandoffId,
        PaneDriver,
        Option<String>,
    )> {
        let mut out = Vec::new();
        while let Ok(e) = self.events.try_recv() {
            if let Event::ResetRequested {
                session,
                handoff,
                driver,
                expect,
                ..
            } = e
            {
                out.push((session, handoff, driver, expect));
            }
        }
        out
    }

    /// Records that `s` runs in a `driver` pane, usable or not, holding Claude session
    /// `0123456789abcdef` (hashed).
    async fn pane(&self, s: &Resolved, driver: PaneDriver, usable: bool) {
        self.store()
            .record_runtime(&RuntimeReport {
                harness_session: Some("0123456789abcdef"),
                driver: Some(Some(driver)),
                driver_usable: Some(usable),
                pane_id: Some(Some("w1:p1")),
                ..RuntimeReport::empty(s.session.id, self.now())
            })
            .await
            .unwrap();
    }

    /// Sets `handoff.driver` in the owner's defaults.
    async fn driver_setting(&self, value: &str) {
        axle::service::settings::set(
            self.store(),
            self.now(),
            axle::settings::SettingScope::User,
            "handoff.driver",
            &serde_json::json!(value),
        )
        .await
        .unwrap();
    }

    /// Sets `key` to `value` in the owner's defaults.
    async fn setting(&self, key: &str, value: serde_json::Value) {
        axle::service::settings::set(
            self.store(),
            self.now(),
            axle::settings::SettingScope::User,
            key,
            &value,
        )
        .await
        .unwrap();
    }

    /// A context reading of `percent`, taken `age` ago.
    fn reading(&self, percent: f64, age: Duration) -> axle::store::ContextReading {
        axle::store::ContextReading {
            percent,
            tokens: Some((percent * 2000.0) as i64),
            window: Some(200_000),
            source: "claude_transcript".into(),
            at: self.now() - age,
        }
    }

    /// A Stop of `s` carrying `percent`: the compose text, if one was asked for.
    async fn stop_at(&self, s: &Resolved, percent: f64) -> Option<String> {
        self.state
            .handoff
            .on_stop(
                s.session.id,
                true,
                Some(self.reading(percent, Duration::ZERO)),
            )
            .await
            .unwrap()
            .map(|(_, text)| text)
    }

    /// The handoff states published since the last call.
    fn changes(&mut self) -> Vec<HandoffState> {
        let mut out = Vec::new();
        while let Ok(e) = self.events.try_recv() {
            if let Event::HandoffChanged { state, .. } = e {
                out.push(state);
            }
        }
        out
    }

    async fn sent(&self, s: &Resolved, trigger: WakeTrigger) -> u32 {
        self.store()
            .count_wake_attempts(&AttemptQuery {
                kind: WakeKind::Wake,
                outcome: WakeOutcome::Sent,
                session: Some(s.session.id),
                task: None,
                from_agent: None,
                triggers: Some(vec![trigger]),
                since: T0 - Duration::days(1),
                per_prompt: false,
            })
            .await
            .unwrap()
    }

    /// A requested handoff of `s` asked at its Stop and saved.
    async fn saved(&self, s: &Resolved) -> Handoff {
        self.human(s).await.unwrap();
        let (h, _) = self
            .state
            .handoff
            .save(s.session.id, "## Goal\nShip it\n## Next steps\nOpen the PR")
            .await
            .unwrap()
            .unwrap();
        h
    }

    async fn dispatch(&self, s: &Resolved) {
        self.store()
            .record_delegation(&DelegationDispatch {
                session: s.session.id,
                agent: s.agent.id,
                project: Some(project_of(s)),
                call_id: Some("c1"),
                description: "sub",
                brief: "brief",
                model: None,
                subagent_type: None,
                isolation: None,
                task_hints: &[],
                launch: None,
                now: self.now(),
            })
            .await
            .unwrap();
    }
}

fn project_of(r: &Resolved) -> ProjectId {
    r.project.as_ref().expect("has a project").id
}

// ---------------------------------------------------------------- Task 9: request, cancel

store_matrix!(request_refuses, |store: Arc<dyn Store>| async move {
    let env = Env::new(store);
    // Unknown and dead sessions.
    let unknown = env
        .state
        .handoff
        .request(
            SessionId::new(),
            HandoffTrigger::Human,
            HandoffBy::Human,
            None,
        )
        .await
        .unwrap();
    assert_eq!(unknown.unwrap_err(), RequestError::NotLive);
    let dead = env.session().await;
    env.advance(Duration::minutes(5));
    assert_eq!(env.human(&dead).await.unwrap_err(), RequestError::NotLive);
    // OpenCode cannot start a fresh session from a handoff yet.
    let oc = env.session_as("mac", "opencode").await;
    assert!(matches!(
        env.human(&oc).await.unwrap_err(),
        RequestError::Unsupported(_)
    ));
    // Automatic triggers need `handoff.enabled`; the button does not.
    let a = env.session().await;
    let auto = env
        .state
        .handoff
        .request(a.session.id, HandoffTrigger::Context, HandoffBy::Axle, None)
        .await
        .unwrap();
    assert_eq!(auto.unwrap_err(), RequestError::Disabled);
    let h = env.human(&a).await.unwrap();
    assert_eq!(h.state, HandoffState::Requested);
    assert_eq!(h.requested_by, HandoffBy::Human);
    // One live handoff per session.
    match env.human(&a).await.unwrap_err() {
        RequestError::AlreadyLive(live) => assert_eq!(live.id, h.id),
        other => panic!("expected AlreadyLive, got {other:?}"),
    }
});

store_matrix!(human_request_on_idle_wakes_compose, |store: Arc<
    dyn Store,
>| async move {
    let mut env = Env::new(store);
    let a = env.session().await;
    env.idle(&a).await;
    env.wakes();
    let h = env.human(&a).await.unwrap();
    assert_eq!(h.state, HandoffState::Composing);
    assert_eq!(h.compose_count, 1);
    assert_eq!(h.composed_at, Some(env.now()));
    let wakes = env.wakes();
    assert_eq!(wakes.len(), 1, "{wakes:?}");
    assert_eq!(wakes[0].0, a.session.id);
    assert_eq!(wakes[0].1, WakeTrigger::HandoffCompose);
    assert_eq!(
        wakes[0].2,
        text::compose_text(HandoffTrigger::Human, None, None, true)
    );
    assert_eq!(env.sent(&a, WakeTrigger::HandoffCompose).await, 1);
});

store_matrix!(
    human_request_on_busy_waits,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        let a = env.session().await;
        env.idle(&a).await;
        env.busy(&a).await;
        env.wakes();
        let h = env.human(&a).await.unwrap();
        assert_eq!(h.state, HandoffState::Requested);
        assert!(env.wakes().is_empty());
        // Idle but settling, or (Codex) with a subagent open: asked later, not now.
        let b = env.session().await;
        env.state
            .wake
            .on_turn_report(
                b.session.id,
                Some(TurnState::Idle),
                Some(WakeChannel::ClaudeSocket),
                None,
            )
            .await
            .unwrap();
        assert_eq!(env.human(&b).await.unwrap().state, HandoffState::Requested);
        let c = env.session_as("mac", "codex").await;
        env.idle(&c).await;
        env.dispatch(&c).await;
        assert_eq!(env.human(&c).await.unwrap().state, HandoffState::Requested);
        // No wake channel: asked at the next Stop.
        let d = env.session().await;
        assert_eq!(env.human(&d).await.unwrap().state, HandoffState::Requested);
        assert!(env.wakes().is_empty());
    }
);

store_matrix!(cancel_live_only, |store: Arc<dyn Store>| async move {
    let env = Env::new(store);
    let a = env.session().await;
    let h = env.human(&a).await.unwrap();
    let c = env
        .state
        .handoff
        .cancel(h.id, "cancelled by the owner")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(c.state, HandoffState::Cancelled);
    assert_eq!(c.detail.as_deref(), Some("cancelled by the owner"));
    assert!(
        env.state
            .handoff
            .cancel(h.id, "again")
            .await
            .unwrap()
            .is_none()
    );
});

store_matrix!(events_emitted, |store: Arc<dyn Store>| async move {
    let mut env = Env::new(store);
    let a = env.session().await;
    env.changes();
    let h = env.human(&a).await.unwrap();
    env.state.handoff.cancel(h.id, "no").await.unwrap();
    assert_eq!(
        env.changes(),
        vec![HandoffState::Requested, HandoffState::Cancelled]
    );
});

// ---------------------------------------------------------------- Task 10: save, read

store_matrix!(
    save_without_request_refused,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session().await;
        let out = env
            .state
            .handoff
            .save(a.session.id, "## Goal")
            .await
            .unwrap();
        assert_eq!(out.unwrap_err(), SaveError::NotRequested);
        assert_eq!(SaveError::NotRequested.message(), text::NOT_REQUESTED);
        assert!(
            env.store()
                .live_handoff(a.session.id)
                .await
                .unwrap()
                .is_none()
        );
    }
);

store_matrix!(
    save_started_by_the_user,
    |store: Arc<dyn Store>| async move {
        // `user` ignores `handoff.enabled` (off by default), like the Hand off button.
        let mut env = Env::new(store);
        let a = env.session().await;
        env.pane(&a, PaneDriver::Herdr, true).await;
        env.idle(&a).await;
        env.changes();
        let (h, mode) = env
            .state
            .handoff
            .save_as(a.session.id, "## Goal", Some(HandoffOrigin::User))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(h.state, HandoffState::Saved);
        assert_eq!(h.origin, Some(HandoffOrigin::User));
        assert_eq!(h.trigger, HandoffTrigger::Human);
        assert_eq!(h.requested_by, HandoffBy::Human);
        assert_eq!(mode, Mode::Driver(PaneDriver::Herdr));
        assert_eq!(env.get(&h).await.origin, Some(HandoffOrigin::User));
        assert_eq!(
            env.changes(),
            vec![HandoffState::Requested, HandoffState::Saved]
        );
        // The agent is not asked to write what it just saved.
        assert_eq!(env.sent(&a, WakeTrigger::HandoffCompose).await, 0);
        // A second save is refused: it is saved already.
        let again = env
            .state
            .handoff
            .save_as(a.session.id, "## Goal 2", Some(HandoffOrigin::User))
            .await
            .unwrap();
        assert_eq!(again.unwrap_err(), SaveError::AlreadySaved);
        // The idle report that ends the saving turn resets at once.
        env.resets();
        env.turn_ends(&a).await;
        assert_eq!(env.get(&h).await.state, HandoffState::Resetting);
        let resets = env.resets();
        assert_eq!(resets.len(), 1, "{resets:?}");
        assert_eq!(resets[0].1, h.id);
    }
);

store_matrix!(
    save_started_for_context,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let save = |s: SessionId| {
            let env = &env;
            async move {
                env.state
                    .handoff
                    .save_as(s, "## Goal", Some(HandoffOrigin::Context))
                    .await
                    .unwrap()
            }
        };
        let a = env.session().await;
        // `handoff.enabled` is off by default.
        assert_eq!(save(a.session.id).await.unwrap_err(), SaveError::Disabled);
        env.setting("handoff.enabled", serde_json::json!(true))
            .await;
        env.setting("handoff.on_context", serde_json::json!(false))
            .await;
        assert_eq!(save(a.session.id).await.unwrap_err(), SaveError::Disabled);
        env.setting("handoff.on_context", serde_json::json!(true))
            .await;
        // Below the floor.
        env.store()
            .record_runtime(&RuntimeReport {
                context: Some(env.reading(30.0, Duration::ZERO)),
                ..RuntimeReport::empty(a.session.id, env.now())
            })
            .await
            .unwrap();
        let low = save(a.session.id).await.unwrap_err();
        assert_eq!(low, SaveError::ContextLow(30.0));
        assert_eq!(
            low.message(),
            "Your context was 30% full at your last stop; keep working."
        );
        assert!(
            env.store()
                .live_handoff(a.session.id)
                .await
                .unwrap()
                .is_none()
        );
        // At 85%: saved, with the reading.
        env.store()
            .record_runtime(&RuntimeReport {
                context: Some(env.reading(85.0, Duration::ZERO)),
                ..RuntimeReport::empty(a.session.id, env.now())
            })
            .await
            .unwrap();
        let (h, _) = save(a.session.id).await.unwrap();
        assert_eq!(h.state, HandoffState::Saved);
        assert_eq!(h.origin, Some(HandoffOrigin::Context));
        assert_eq!(h.context_percent, Some(85.0));
        // The owner cancels it: it was this context episode's handoff, so the Stop that
        // follows does not ask for another.
        env.state.handoff.cancel(h.id, "no").await.unwrap();
        assert_eq!(env.stop_at(&a, 86.0).await, None);
        assert!(
            env.store()
                .live_handoff(a.session.id)
                .await
                .unwrap()
                .is_none()
        );
        // No reading: allowed.
        let b = env.session().await;
        let (h, _) = save(b.session.id).await.unwrap();
        assert_eq!(h.origin, Some(HandoffOrigin::Context));
        assert_eq!(h.context_percent, None);
    }
);

store_matrix!(save_with_reason_goes_into_a_requested_one, |store: Arc<
    dyn Store,
>| async move {
    // Axle asked: the reason is ignored and the save goes into that row.
    let env = Env::new(store);
    let a = env.session().await;
    let asked = env.human(&a).await.unwrap();
    let (h, _) = env
        .state
        .handoff
        .save_as(a.session.id, "## Goal", Some(HandoffOrigin::Context))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(h.id, asked.id);
    assert_eq!(h.origin, None);
});

store_matrix!(save_start_refused_where_unsupported, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let a = env.session_as("mac", "opencode").await;
    let out = env
        .state
        .handoff
        .save_as(a.session.id, "## Goal", Some(HandoffOrigin::User))
        .await
        .unwrap();
    assert!(
        matches!(out, Err(SaveError::Unavailable(ref why)) if why.contains("OpenCode")),
        "{out:?}"
    );
});

store_matrix!(save_from_composing_and_requested, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let a = env.session().await;
    // Requested (asked by nobody yet: the agent saw the button's wake text elsewhere).
    let h = env.human(&a).await.unwrap();
    assert_eq!(h.state, HandoffState::Requested);
    let (saved, mode) = env
        .state
        .handoff
        .save(a.session.id, "  ## Goal\nShip it  \n")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(saved.state, HandoffState::Saved);
    assert_eq!(saved.body.as_deref(), Some("## Goal\nShip it"));
    assert_eq!(mode, Mode::Human);
    // Composing.
    let b = env.session().await;
    env.idle(&b).await;
    assert_eq!(env.human(&b).await.unwrap().state, HandoffState::Composing);
    let (saved, _) = env
        .state
        .handoff
        .save(b.session.id, "## Goal")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(saved.state, HandoffState::Saved);
    // Saved once: a second save is refused.
    let again = env
        .state
        .handoff
        .save(b.session.id, "## Goal 2")
        .await
        .unwrap();
    assert_eq!(again.unwrap_err(), SaveError::AlreadySaved);
});

store_matrix!(
    save_empty_and_long_refused,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session().await;
        env.human(&a).await.unwrap();
        let empty = env.state.handoff.save(a.session.id, " \n ").await.unwrap();
        assert_eq!(empty.unwrap_err(), SaveError::Empty);
        let long = "x".repeat(rules::BODY_MAX + 1);
        let out = env.state.handoff.save(a.session.id, &long).await.unwrap();
        assert_eq!(out.unwrap_err(), SaveError::TooLong);
        let max = "x".repeat(rules::BODY_MAX);
        assert!(
            env.state
                .handoff
                .save(a.session.id, &max)
                .await
                .unwrap()
                .is_ok()
        );
    }
);

store_matrix!(save_answer_by_mode, |store: Arc<dyn Store>| async move {
    // A usable herdr pane on record (and allowed by `handoff.driver`): the driver resets;
    // without one the human does.
    let env = Env::new(store);
    let a = env.session().await;
    env.pane(&a, PaneDriver::Herdr, true).await;
    env.human(&a).await.unwrap();
    let (_, mode) = env
        .state
        .handoff
        .save(a.session.id, "## Goal")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(mode, Mode::Driver(PaneDriver::Herdr));
    let b = env.session().await;
    env.human(&b).await.unwrap();
    let (_, mode) = env
        .state
        .handoff
        .save(b.session.id, "## Goal")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(mode, Mode::Human);
});

store_matrix!(read_after_consume, |store: Arc<dyn Store>| async move {
    let env = Env::new(store);
    let a = env.session().await;
    let h = env.saved(&a).await;
    // Nothing consumed yet: no id reads nothing; the id reads it.
    assert!(env.state.handoff.read(&a, None).await.unwrap().is_none());
    assert_eq!(
        env.state
            .handoff
            .read(&a, Some(h.id))
            .await
            .unwrap()
            .map(|r| r.id),
        Some(h.id)
    );
    env.state
        .handoff
        .on_session_start(
            &a,
            &StartReport {
                source: Some("clear"),
                ..StartReport::default()
            },
        )
        .await
        .unwrap()
        .unwrap();
    let read = env.state.handoff.read(&a, None).await.unwrap().unwrap();
    assert_eq!(read.id, h.id);
    assert_eq!(read.state, HandoffState::Consumed);
    assert!(read.body.unwrap().contains("Ship it"));
});

store_matrix!(
    read_other_project_refused,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session().await;
        let h = env.saved(&a).await;
        let (token, _) = env.state.auth.create("other").await.unwrap();
        let other = IdentityService::resolve(
            env.store(),
            &*env.clock,
            IdentityInput {
                project_key: Some("github.com/acme/other".into()),
                folder: None,
                host: "linux".into(),
                harness: "codex".into(),
                session: SessionId::new(),
                token,
            },
        )
        .await
        .unwrap();
        assert!(
            env.state
                .handoff
                .read(&other, Some(h.id))
                .await
                .unwrap()
                .is_none()
        );
        // Another agent of the same project may read it.
        let peer = env.session_as("linux", "codex").await;
        assert!(
            env.state
                .handoff
                .read(&peer, Some(h.id))
                .await
                .unwrap()
                .is_some()
        );
    }
);

// ---------------------------------------------------------------- Task 11: Stop compose

store_matrix!(
    check_returns_compose_once,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session().await;
        env.busy(&a).await;
        let h = env.human(&a).await.unwrap();
        let (id, compose) = env
            .state
            .handoff
            .on_stop(a.session.id, true, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(id, h.id);
        assert_eq!(
            compose,
            text::compose_text(HandoffTrigger::Human, None, None, true)
        );
        let h = env.get(&h).await;
        assert_eq!(h.state, HandoffState::Composing);
        assert_eq!(h.compose_count, 1);
        assert!(
            env.state
                .handoff
                .on_stop(a.session.id, true, None)
                .await
                .unwrap()
                .is_none()
        );
    }
);

store_matrix!(check_not_deliverable_records_only, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let a = env.session().await;
    let h = env.human(&a).await.unwrap();
    let reading = axle::store::ContextReading {
        percent: 61.0,
        tokens: Some(122_000),
        window: Some(200_000),
        source: "claude_transcript".into(),
        at: env.now(),
    };
    assert!(
        env.state
            .handoff
            .on_stop(a.session.id, false, Some(reading.clone()))
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(env.get(&h).await.state, HandoffState::Requested);
    let rt = env.store().session_runtime(&[a.session.id]).await.unwrap();
    assert_eq!(rt[0].context, Some(reading));
});

store_matrix!(
    check_holds_with_open_subagent,
    |store: Arc<dyn Store>| async move {
        // Codex (and OpenCode) subagents end with the session: the handoff waits for them.
        let env = Env::new(store);
        let a = env.session_as("mac", "codex").await;
        let h = env.human(&a).await.unwrap();
        env.dispatch(&a).await;
        assert!(
            env.state
                .handoff
                .on_stop(a.session.id, true, None)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(env.get(&h).await.state, HandoffState::Requested);
    }
);

store_matrix!(
    claude_code_subagents_do_not_hold_the_handoff,
    |store: Arc<dyn Store>| async move {
        // Claude Code subagents keep running through /clear and hand back to the fresh
        // session: an open one does not hold the compose request, and the prompt asks for
        // them to be listed instead of waited for.
        let mut env = Env::new(store);
        let a = env.session().await;
        let h = env.human(&a).await.unwrap();
        env.dispatch(&a).await;
        let (id, text) = env
            .state
            .handoff
            .on_stop(a.session.id, true, None)
            .await
            .unwrap()
            .expect("asked to compose");
        assert_eq!(id, h.id);
        assert_eq!(
            text,
            text::compose_text(HandoffTrigger::Human, None, None, true)
        );
        assert!(text.contains("In flight (subagents)"), "{text}");
        assert_eq!(env.get(&h).await.state, HandoffState::Composing);
        // Idle with a wake channel: the compose wake goes out despite the open subagent.
        let b = env.session().await;
        env.idle(&b).await;
        env.dispatch(&b).await;
        env.wakes();
        assert_eq!(env.human(&b).await.unwrap().state, HandoffState::Composing);
        let wakes = env.wakes();
        assert_eq!(wakes.len(), 1, "{wakes:?}");
        assert_eq!(
            wakes[0].2,
            text::compose_text(HandoffTrigger::Human, None, None, true)
        );
        // Codex keeps today's wording.
        let c = env.session_as("mac", "codex").await;
        env.idle(&c).await;
        env.wakes();
        assert_eq!(env.human(&c).await.unwrap().state, HandoffState::Composing);
        let wakes = env.wakes();
        assert_eq!(wakes.len(), 1, "{wakes:?}");
        assert_eq!(
            wakes[0].2,
            text::compose_text(HandoffTrigger::Human, None, None, false)
        );
    }
);

// ---------------------------------------------------------------- Task 12: reset by the human

store_matrix!(
    reset_waits_for_safe_point,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        // Busy, a subagent open: the saved handoff stays saved. Idle without the settle:
        // the saving turn has ended, so it resets.
        let busy = env.session().await;
        let h_busy = env.saved(&busy).await;
        env.busy(&busy).await;
        let settling = env.session().await;
        let h_settling = env.saved(&settling).await;
        let sub = env.session_as("mac", "codex").await;
        let h_sub = env.saved(&sub).await;
        env.idle(&sub).await;
        env.dispatch(&sub).await;
        env.state
            .wake
            .on_turn_report(
                settling.session.id,
                Some(TurnState::Idle),
                Some(WakeChannel::ClaudeSocket),
                None,
            )
            .await
            .unwrap();
        for s in [&busy, &settling, &sub] {
            env.beat(s).await;
        }
        env.state.handoff.tick().await.unwrap();
        for h in [&h_busy, &h_sub] {
            assert_eq!(env.get(h).await.state, HandoffState::Saved);
        }
        assert_eq!(
            env.get(&h_settling).await.state,
            HandoffState::AwaitingClear
        );
        // A Claude Code subagent does not hold the reset: it survives the /clear.
        let cc = env.session().await;
        let h_cc = env.saved(&cc).await;
        env.idle(&cc).await;
        env.dispatch(&cc).await;
        env.beat(&cc).await;
        env.state.handoff.tick().await.unwrap();
        assert_eq!(env.get(&h_cc).await.state, HandoffState::AwaitingClear);
    }
);

store_matrix!(
    saved_resets_at_the_idle_report,
    |store: Arc<dyn Store>| async move {
        // The idle report that ends the saving turn resets at once: no settle, no tick.
        let mut env = Env::new(store);
        let a = env.session().await;
        env.pane(&a, PaneDriver::Herdr, true).await;
        let h = env.saved(&a).await;
        env.resets();
        env.turn_ends(&a).await;
        let got = env.get(&h).await;
        assert_eq!(got.state, HandoffState::Resetting);
        assert_eq!(got.reset_at, Some(env.now()));
        let resets = env.resets();
        assert_eq!(resets.len(), 1, "{resets:?}");
        assert_eq!(resets[0].1, h.id);
        // With no driver: the human is asked at once.
        let b = env.session().await;
        let h = env.saved(&b).await;
        env.turn_ends(&b).await;
        assert_eq!(env.get(&h).await.state, HandoffState::AwaitingClear);
    }
);

store_matrix!(
    saved_resets_at_once_with_open_claude_subagents,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session().await;
        let h = env.saved(&a).await;
        env.dispatch(&a).await;
        env.turn_ends(&a).await;
        assert_eq!(env.get(&h).await.state, HandoffState::AwaitingClear);
        // Codex subagents end with the session: it waits for them.
        let c = env.session_as("mac", "codex").await;
        let h = env.saved(&c).await;
        env.dispatch(&c).await;
        env.turn_ends(&c).await;
        assert_eq!(env.get(&h).await.state, HandoffState::Saved);
    }
);

store_matrix!(saved_waits_while_a_wake_is_reserved, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let a = env.session().await;
    let h = env.saved(&a).await;
    env.state
        .wake
        .on_turn_report(
            a.session.id,
            Some(TurnState::Idle),
            Some(WakeChannel::ClaudeSocket),
            None,
        )
        .await
        .unwrap();
    env.beat(&a).await;
    let now = env.now();
    assert!(
        env.store()
            .reserve_session(&axle::store::Reservation {
                session: a.session.id,
                task: None,
                now,
                until: now + Duration::seconds(30),
                live_since: now - Duration::seconds(90),
                idle_before: now,
                new_job: false,
                claim_cap: 1,
                allow_unsanctioned: false,
            })
            .await
            .unwrap()
    );
    env.state
        .handoff
        .on_turn(a.session.id, Some(TurnState::Idle))
        .await
        .unwrap();
    assert_eq!(env.get(&h).await.state, HandoffState::Saved);
});

store_matrix!(
    idle_saved_goes_awaiting_clear,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        let a = env.session().await;
        let h = env.saved(&a).await;
        env.idle(&a).await;
        env.changes();
        env.state
            .handoff
            .on_turn(a.session.id, Some(TurnState::Idle))
            .await
            .unwrap();
        let h = env.get(&h).await;
        assert_eq!(h.state, HandoffState::AwaitingClear);
        assert_eq!(h.reset_mode, Some(ResetMode::Human));
        assert_eq!(h.reset_at, Some(env.now()));
        assert_eq!(env.changes(), vec![HandoffState::AwaitingClear]);
    }
);

store_matrix!(
    idle_requested_gets_compose_wake,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        let a = env.session().await;
        env.busy(&a).await;
        let h = env.human(&a).await.unwrap();
        env.idle(&a).await;
        env.wakes();
        env.state.handoff.tick().await.unwrap();
        assert_eq!(env.get(&h).await.state, HandoffState::Composing);
        let wakes = env.wakes();
        assert_eq!(wakes.len(), 1);
        assert_eq!(wakes[0].1, WakeTrigger::HandoffCompose);
    }
);

// ---------------------------------------------------------------- Task 13: SessionStart

store_matrix!(same_session_consumes_and_records, |store: Arc<
    dyn Store,
>| async move {
    // Claude Code's /clear keeps the bridge: the session that saved it receives it.
    let env = Env::new(store);
    let a = env.session().await;
    let t = env.claimed(&a).await;
    let h = env.saved(&a).await;
    env.idle(&a).await;
    env.state
        .handoff
        .on_turn(a.session.id, Some(TurnState::Idle))
        .await
        .unwrap();
    let got = env
        .state
        .handoff
        .on_session_start(
            &a,
            &StartReport {
                source: Some("clear"),
                harness_session: Some("0123456789abcdef"),
                harness_pid: Some(4242),
                locator: None,
                consume: true,
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.id, h.id);
    assert_eq!(got.state, HandoffState::Consumed);
    assert_eq!(got.to_session_id, Some(a.session.id));
    let events = env.store().task_events(t.id).await.unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|e| e.kind == TaskEventKind::HandedOff)
            .count(),
        1
    );
    let rt = &env.store().session_runtime(&[a.session.id]).await.unwrap()[0];
    assert_eq!(rt.harness_session.as_deref(), Some("0123456789abcdef"));
    assert_eq!(rt.harness_pid, Some(4242));
});

store_matrix!(
    new_session_rekeys_by_pid,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let old = env.session().await;
        let t = env.claimed(&old).await;
        env.store()
            .record_runtime(&RuntimeReport {
                harness_pid: Some(4242),
                ..RuntimeReport::empty(old.session.id, env.now())
            })
            .await
            .unwrap();
        let h = env.saved(&old).await;
        env.idle(&old).await;
        env.state
            .handoff
            .on_turn(old.session.id, Some(TurnState::Idle))
            .await
            .unwrap();
        // A bridge restarted by the clear: a new Axle session, same harness pid.
        let fresh = env.session().await;
        let got = env
            .state
            .handoff
            .on_session_start(
                &fresh,
                &StartReport {
                    source: Some("clear"),
                    harness_pid: Some(4242),
                    ..StartReport::default()
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got.id, h.id);
        assert_eq!(got.to_session_id, Some(fresh.session.id));
        let t = env.store().get_task(t.id).await.unwrap().unwrap();
        assert_eq!(t.owner_session_id, Some(fresh.session.id));
    }
);

store_matrix!(startup_rekeys_by_pane, |store: Arc<dyn Store>| async move {
    let env = Env::new(store);
    let old = env.session().await;
    let pane = Locator {
        driver: PaneDriver::Herdr,
        pane_id: "w1:p3".into(),
    };
    env.state
        .handoff
        .on_session_start(
            &old,
            &StartReport {
                source: Some("startup"),
                harness_pid: Some(100),
                locator: Some(&pane),
                ..StartReport::default()
            },
        )
        .await
        .unwrap();
    let t = env.claimed(&old).await;
    let h = env.saved(&old).await;
    env.idle(&old).await;
    env.state
        .handoff
        .on_turn(old.session.id, Some(TurnState::Idle))
        .await
        .unwrap();
    // The human quit and relaunched in the same pane: another pid, same pane.
    let fresh = env.session().await;
    let got = env
        .state
        .handoff
        .on_session_start(
            &fresh,
            &StartReport {
                source: Some("startup"),
                harness_pid: Some(200),
                locator: Some(&pane),
                ..StartReport::default()
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.id, h.id);
    let t = env.store().get_task(t.id).await.unwrap().unwrap();
    assert_eq!(t.owner_session_id, Some(fresh.session.id));
});

store_matrix!(
    register_rekeys_after_hook,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let old = env.session().await;
        let t = env.claimed(&old).await;
        env.saved(&old).await;
        env.idle(&old).await;
        env.state
            .handoff
            .on_turn(old.session.id, Some(TurnState::Idle))
            .await
            .unwrap();
        // The hook ran while the old session file was still in place: the old session consumed
        // it. Then the new bridge registers from the same harness process.
        env.state
            .handoff
            .on_session_start(
                &old,
                &StartReport {
                    source: Some("clear"),
                    harness_pid: Some(4242),
                    ..StartReport::default()
                },
            )
            .await
            .unwrap()
            .unwrap();
        let fresh = env.session().await;
        env.state
            .handoff
            .on_register(&fresh, Some(4242))
            .await
            .unwrap();
        let t = env.store().get_task(t.id).await.unwrap().unwrap();
        assert_eq!(t.owner_session_id, Some(fresh.session.id));
        // The handoff now names the registering session: its continue goes there, and a
        // further restart moves the work from it.
        let consumed = env
            .store()
            .list_handoffs(&axle::store::HandoffQuery {
                agent: Some(old.agent.id),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(consumed[0].to_session_id, Some(fresh.session.id));
        let again = env.session().await;
        env.state
            .handoff
            .on_register(&again, Some(4242))
            .await
            .unwrap();
        let t2 = env.store().get_task(t.id).await.unwrap().unwrap();
        assert_eq!(t2.owner_session_id, Some(again.session.id));
        // Another pid moves nothing.
        let stranger = env.session().await;
        env.state
            .handoff
            .on_register(&stranger, Some(9))
            .await
            .unwrap();
        let t = env.store().get_task(t.id).await.unwrap().unwrap();
        assert_eq!(t.owner_session_id, Some(again.session.id));
    }
);

store_matrix!(duplicate_session_start_injects_once, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let a = env.session().await;
    env.saved(&a).await;
    let start = StartReport {
        source: Some("clear"),
        ..StartReport::default()
    };
    assert!(
        env.state
            .handoff
            .on_session_start(&a, &start)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        env.state
            .handoff
            .on_session_start(&a, &start)
            .await
            .unwrap()
            .is_none()
    );
});

store_matrix!(continue_wake_sent, |store: Arc<dyn Store>| async move {
    let mut env = Env::new(store);
    let a = env.session().await;
    env.claimed(&a).await;
    env.saved(&a).await;
    env.idle(&a).await;
    env.state
        .handoff
        .on_turn(a.session.id, Some(TurnState::Idle))
        .await
        .unwrap();
    env.state
        .handoff
        .on_session_start(
            &a,
            &StartReport {
                source: Some("clear"),
                ..StartReport::default()
            },
        )
        .await
        .unwrap()
        .unwrap();
    env.advance(Duration::seconds(15));
    env.beat(&a).await;
    env.wakes();
    env.state.handoff.tick().await.unwrap();
    let wakes = env.wakes();
    assert_eq!(wakes.len(), 1, "{wakes:?}");
    assert_eq!(wakes[0].1, WakeTrigger::HandoffContinue);
    assert_eq!(wakes[0].2, text::CONTINUE);
    // Once.
    env.advance(Duration::minutes(2));
    env.beat(&a).await;
    env.state.handoff.tick().await.unwrap();
    assert!(env.wakes().is_empty());
    assert_eq!(env.sent(&a, WakeTrigger::HandoffContinue).await, 1);
});

store_matrix!(continue_skipped_when_the_human_went_first, |store: Arc<
    dyn Store,
>| async move {
    let mut env = Env::new(store);
    let a = env.session().await;
    env.claimed(&a).await;
    env.saved(&a).await;
    env.idle(&a).await;
    env.state
        .handoff
        .on_session_start(
            &a,
            &StartReport {
                source: Some("clear"),
                ..StartReport::default()
            },
        )
        .await
        .unwrap()
        .unwrap();
    // The human typed first: the session went busy after the handoff was consumed.
    env.advance(Duration::seconds(1));
    env.busy(&a).await;
    env.idle(&a).await;
    env.wakes();
    env.state.handoff.tick().await.unwrap();
    assert!(env.wakes().is_empty());
});

store_matrix!(task_done_nothing_held_no_continue, |store: Arc<
    dyn Store,
>| async move {
    let mut env = Env::new(store);
    let a = env.session().await;
    let h = env
        .store()
        .create_handoff(&axle::store::NewHandoff {
            session: a.session.id,
            agent: a.agent.id,
            project: project_of(&a),
            trigger: HandoffTrigger::TaskDone,
            by: HandoffBy::Axle,
            origin: None,
            task: None,
            context_percent: None,
            detail: None,
            now: env.now(),
        })
        .await
        .unwrap()
        .unwrap();
    env.store()
        .transition_handoff(
            h.id,
            &[HandoffState::Requested],
            &HandoffChange {
                body: Some("## Goal"),
                ..HandoffChange::to(HandoffState::Saved, env.now())
            },
        )
        .await
        .unwrap()
        .unwrap();
    env.idle(&a).await;
    env.state
        .handoff
        .on_session_start(
            &a,
            &StartReport {
                source: Some("clear"),
                ..StartReport::default()
            },
        )
        .await
        .unwrap()
        .unwrap();
    env.advance(Duration::seconds(15));
    env.beat(&a).await;
    env.wakes();
    env.state.handoff.tick().await.unwrap();
    assert!(env.wakes().is_empty());
});

// ---------------------------------------------------------------- Task 14: PreCompact, ticker

store_matrix!(pre_compact_cancels, |store: Arc<dyn Store>| async move {
    let env = Env::new(store);
    // Requested, composing and saved are cancelled; resetting (the clear is typed) is not.
    let requested = env.session().await;
    let h_req = env.human(&requested).await.unwrap();
    let composing = env.session().await;
    env.idle(&composing).await;
    let h_comp = env.human(&composing).await.unwrap();
    assert_eq!(h_comp.state, HandoffState::Composing);
    let saved = env.session().await;
    let h_saved = env.saved(&saved).await;
    let resetting = env.session().await;
    let h_reset = env.saved(&resetting).await;
    env.store()
        .transition_handoff(
            h_reset.id,
            &[HandoffState::Saved],
            &HandoffChange::to(HandoffState::Resetting, env.now()),
        )
        .await
        .unwrap()
        .unwrap();
    for s in [&requested, &composing, &saved, &resetting] {
        env.state
            .handoff
            .on_pre_compact(s.session.id)
            .await
            .unwrap();
    }
    for (h, why) in [
        (&h_req, "Compacted before the handoff was saved"),
        (&h_comp, "Compacted before the handoff was saved"),
        (&h_saved, "Compacted before the reset"),
    ] {
        let h = env.get(h).await;
        assert_eq!(h.state, HandoffState::Cancelled);
        assert_eq!(h.detail.as_deref(), Some(why));
    }
    assert_eq!(env.get(&h_reset).await.state, HandoffState::Resetting);
});

store_matrix!(
    compose_expires_after_two,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session().await;
        env.busy(&a).await;
        let h = env.human(&a).await.unwrap();
        env.state
            .handoff
            .on_stop(a.session.id, true, None)
            .await
            .unwrap()
            .unwrap();
        env.advance(rules::COMPOSE_TIMEOUT + Duration::seconds(1));
        env.beat(&a).await;
        env.state.handoff.tick().await.unwrap();
        let back = env.get(&h).await;
        assert_eq!(back.state, HandoffState::Requested);
        // Asked a second time, then never saved: expired.
        env.state
            .handoff
            .on_stop(a.session.id, true, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(env.get(&h).await.compose_count, 2);
        env.advance(rules::COMPOSE_TIMEOUT + Duration::seconds(1));
        env.beat(&a).await;
        env.state.handoff.tick().await.unwrap();
        let done = env.get(&h).await;
        assert_eq!(done.state, HandoffState::Expired);
        assert_eq!(done.detail.as_deref(), Some("Not saved"));
    }
);

store_matrix!(dead_session_cancelled, |store: Arc<dyn Store>| async move {
    let env = Env::new(store);
    let a = env.session().await;
    let h = env.saved(&a).await;
    env.advance(Duration::minutes(10));
    env.state.handoff.tick().await.unwrap();
    let h = env.get(&h).await;
    assert_eq!(h.state, HandoffState::Cancelled);
    assert_eq!(h.detail.as_deref(), Some("Session ended"));
});

store_matrix!(saved_never_forced, |store: Arc<dyn Store>| async move {
    let mut env = Env::new(store);
    let a = env.session().await;
    let h = env.saved(&a).await;
    env.busy(&a).await;
    env.wakes();
    for _ in 0..240 {
        env.advance(Duration::seconds(15));
        env.beat(&a).await;
        env.state.handoff.tick().await.unwrap();
    }
    assert_eq!(env.get(&h).await.state, HandoffState::Saved);
    assert!(env.wakes().is_empty());
});

store_matrix!(
    continue_after_first_idle_report,
    |store: Arc<dyn Store>| async move {
        // A fresh session that consumed the handoff before its first turn report: its
        // unknown → idle report is not "started work", so the continue prompt still goes.
        let mut env = Env::new(store);
        let old = env.session().await;
        env.claimed(&old).await;
        env.store()
            .record_runtime(&RuntimeReport {
                harness_pid: Some(4242),
                ..RuntimeReport::empty(old.session.id, env.now())
            })
            .await
            .unwrap();
        env.saved(&old).await;
        env.idle(&old).await;
        env.state
            .handoff
            .on_turn(old.session.id, Some(TurnState::Idle))
            .await
            .unwrap();
        let fresh = env.session().await;
        env.state
            .handoff
            .on_session_start(
                &fresh,
                &StartReport {
                    source: Some("clear"),
                    harness_pid: Some(4242),
                    ..StartReport::default()
                },
            )
            .await
            .unwrap()
            .unwrap();
        env.advance(Duration::seconds(1));
        env.idle(&fresh).await;
        env.state
            .handoff
            .on_turn(fresh.session.id, Some(TurnState::Idle))
            .await
            .unwrap();
        env.wakes();
        env.state.handoff.tick().await.unwrap();
        let wakes = env.wakes();
        assert_eq!(wakes.len(), 1, "{wakes:?}");
        assert_eq!(wakes[0].0, fresh.session.id);
        assert_eq!(wakes[0].1, WakeTrigger::HandoffContinue);
    }
);

store_matrix!(
    codex_threads_never_rekey_by_pid,
    |store: Arc<dyn Store>| async move {
        // Codex threads under one app-server daemon share a parent pid: neither a register
        // nor a SessionStart of another thread may take a handoff's work by pid.
        let env = Env::new(store);
        let old = env.session_as("mac", "codex").await;
        let t = env.claimed(&old).await;
        env.store()
            .record_runtime(&RuntimeReport {
                harness_pid: Some(4242),
                ..RuntimeReport::empty(old.session.id, env.now())
            })
            .await
            .unwrap();
        env.saved(&old).await;
        env.idle(&old).await;
        env.state
            .handoff
            .on_turn(old.session.id, Some(TurnState::Idle))
            .await
            .unwrap();
        let other = env.session_as("mac", "codex").await;
        let got = env
            .state
            .handoff
            .on_session_start(
                &other,
                &StartReport {
                    source: Some("resume"),
                    harness_pid: Some(4242),
                    ..StartReport::default()
                },
            )
            .await
            .unwrap();
        assert!(got.is_none());
        // The old thread consumes its own; another thread registering under the daemon pid
        // takes nothing.
        env.state
            .handoff
            .on_session_start(
                &old,
                &StartReport {
                    source: Some("clear"),
                    harness_pid: Some(4242),
                    ..StartReport::default()
                },
            )
            .await
            .unwrap()
            .unwrap();
        let third = env.session_as("mac", "codex").await;
        env.state
            .handoff
            .on_register(&third, Some(4242))
            .await
            .unwrap();
        let t = env.store().get_task(t.id).await.unwrap().unwrap();
        assert_eq!(t.owner_session_id, Some(old.session.id));
    }
);

store_matrix!(pre_compact_cancels_awaiting_clear, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let a = env.session().await;
    let h = env.saved(&a).await;
    env.idle(&a).await;
    env.state
        .handoff
        .on_turn(a.session.id, Some(TurnState::Idle))
        .await
        .unwrap();
    assert_eq!(env.get(&h).await.state, HandoffState::AwaitingClear);
    env.state
        .handoff
        .on_pre_compact(a.session.id)
        .await
        .unwrap();
    let h = env.get(&h).await;
    assert_eq!(h.state, HandoffState::Cancelled);
    assert_eq!(h.detail.as_deref(), Some("Compacted before the clear"));
    // A compaction's SessionStart never consumes a handoff, even one PreCompact missed.
    let b = env.session().await;
    let hb = env.saved(&b).await;
    env.idle(&b).await;
    env.state
        .handoff
        .on_turn(b.session.id, Some(TurnState::Idle))
        .await
        .unwrap();
    assert!(
        env.state
            .handoff
            .on_session_start(
                &b,
                &StartReport {
                    source: Some("compact"),
                    ..StartReport::default()
                }
            )
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(env.get(&hb).await.state, HandoffState::AwaitingClear);
});

store_matrix!(stale_busy_report_keeps_the_continue, |store: Arc<
    dyn Store,
>| async move {
    // A heartbeat carrying a busy report older than the idle one is rejected by the wake
    // service; it is not "started work".
    let mut env = Env::new(store);
    let a = env.session().await;
    env.claimed(&a).await;
    env.saved(&a).await;
    // The hook's idle report carries its time, so an older one can be told apart.
    env.state
        .wake
        .on_turn_report(
            a.session.id,
            Some(TurnState::Idle),
            Some(WakeChannel::ClaudeSocket),
            Some(env.now()),
        )
        .await
        .unwrap();
    env.advance(Duration::seconds(10));
    env.beat(&a).await;
    env.state
        .handoff
        .on_turn(a.session.id, Some(TurnState::Idle))
        .await
        .unwrap();
    env.state
        .handoff
        .on_session_start(
            &a,
            &StartReport {
                source: Some("clear"),
                ..StartReport::default()
            },
        )
        .await
        .unwrap()
        .unwrap();
    env.state
        .wake
        .on_turn_report(
            a.session.id,
            Some(TurnState::Busy),
            None,
            Some(T0 - Duration::hours(1)),
        )
        .await
        .unwrap();
    env.state
        .handoff
        .on_turn(a.session.id, Some(TurnState::Busy))
        .await
        .unwrap();
    env.advance(Duration::seconds(15));
    env.beat(&a).await;
    env.wakes();
    env.state.handoff.tick().await.unwrap();
    let wakes = env.wakes();
    assert_eq!(wakes.len(), 1, "{wakes:?}");
    assert_eq!(wakes[0].1, WakeTrigger::HandoffContinue);
});

store_matrix!(retarget_keeps_a_settled_continue, |store: Arc<
    dyn Store,
>| async move {
    // The continue went to the session that consumed the handoff; a bridge that then
    // registers under the same harness pid takes the handoff over but gets no second one.
    let mut env = Env::new(store);
    let old = env.session().await;
    env.claimed(&old).await;
    env.saved(&old).await;
    env.idle(&old).await;
    env.state
        .handoff
        .on_turn(old.session.id, Some(TurnState::Idle))
        .await
        .unwrap();
    env.state
        .handoff
        .on_session_start(
            &old,
            &StartReport {
                source: Some("clear"),
                harness_pid: Some(4242),
                ..StartReport::default()
            },
        )
        .await
        .unwrap()
        .unwrap();
    env.advance(Duration::seconds(15));
    env.beat(&old).await;
    env.wakes();
    env.state.handoff.tick().await.unwrap();
    assert_eq!(env.wakes().len(), 1, "the first continue");
    let fresh = env.session().await;
    env.state
        .handoff
        .on_register(&fresh, Some(4242))
        .await
        .unwrap();
    env.idle(&fresh).await;
    env.advance(Duration::minutes(2));
    env.beat(&fresh).await;
    env.state.handoff.tick().await.unwrap();
    let again: Vec<_> = env
        .wakes()
        .into_iter()
        .filter(|w| w.1 == WakeTrigger::HandoffContinue)
        .collect();
    assert!(again.is_empty(), "{again:?}");
});

store_matrix!(
    session_start_without_consent_consumes_nothing,
    |store: Arc<dyn Store>| async move {
        // A hook that cannot tell which session it runs for (a Codex thread not bound to this
        // bridge) says so; the handoff stays for the session it belongs to.
        let env = Env::new(store);
        let a = env.session().await;
        let h = env.saved(&a).await;
        assert!(
            env.state
                .handoff
                .on_session_start(
                    &a,
                    &StartReport {
                        source: Some("resume"),
                        consume: false,
                        ..StartReport::default()
                    }
                )
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(env.get(&h).await.state, HandoffState::Saved);
        assert!(
            env.state
                .handoff
                .on_session_start(
                    &a,
                    &StartReport {
                        source: Some("clear"),
                        ..StartReport::default()
                    }
                )
                .await
                .unwrap()
                .is_some()
        );
    }
);

// ---------------------------------------------------------------- PR 3: pane drivers

store_matrix!(
    driver_mode_emits_reset,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        let a = env.session().await;
        env.pane(&a, PaneDriver::Herdr, true).await;
        let h = env.saved(&a).await;
        env.idle(&a).await;
        env.resets();
        env.state.handoff.tick().await.unwrap();
        let h = env.get(&h).await;
        assert_eq!(h.state, HandoffState::Resetting);
        assert_eq!(h.reset_mode, Some(ResetMode::Driver));
        assert_eq!(h.driver, Some(PaneDriver::Herdr));
        assert_eq!(
            env.resets(),
            vec![(
                a.session.id,
                h.id,
                PaneDriver::Herdr,
                Some("0123456789abcdef".to_string())
            )]
        );
        // Sent: it stays resetting; the SessionStart of the clear consumes it.
        assert!(
            env.state
                .handoff
                .reset_result(a.session.id, h.id, ResetReport::Sent, None)
                .await
                .unwrap()
        );
        assert_eq!(env.get(&h).await.state, HandoffState::Resetting);
        let got = env
            .state
            .handoff
            .on_session_start(
                &a,
                &StartReport {
                    source: Some("clear"),
                    ..StartReport::default()
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got.state, HandoffState::Consumed);
    }
);

store_matrix!(
    driver_none_setting_forces_c,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        env.driver_setting("none").await;
        let a = env.session().await;
        env.pane(&a, PaneDriver::Herdr, true).await;
        let h = env.saved(&a).await;
        env.idle(&a).await;
        env.resets();
        env.state.handoff.tick().await.unwrap();
        assert_eq!(env.get(&h).await.state, HandoffState::AwaitingClear);
        assert!(env.resets().is_empty());
    }
);

store_matrix!(
    unusable_driver_forces_c,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        // herdr not usable; tmux usable but not allowed by the default `herdr`.
        let a = env.session().await;
        env.pane(&a, PaneDriver::Herdr, false).await;
        let b = env.session().await;
        env.pane(&b, PaneDriver::Tmux, true).await;
        let ha = env.saved(&a).await;
        let hb = env.saved(&b).await;
        env.idle(&a).await;
        env.idle(&b).await;
        env.resets();
        env.state.handoff.tick().await.unwrap();
        assert_eq!(env.get(&ha).await.state, HandoffState::AwaitingClear);
        assert_eq!(env.get(&hb).await.state, HandoffState::AwaitingClear);
        assert!(env.resets().is_empty());
        // With `handoff.driver = tmux`, a usable tmux pane resets.
        env.driver_setting("tmux").await;
        let c = env.session().await;
        env.pane(&c, PaneDriver::Tmux, true).await;
        let hc = env.saved(&c).await;
        env.idle(&c).await;
        env.state.handoff.tick().await.unwrap();
        let hc = env.get(&hc).await;
        assert_eq!(hc.state, HandoffState::Resetting);
        assert_eq!(hc.driver, Some(PaneDriver::Tmux));
    }
);

store_matrix!(
    refused_falls_back_to_c,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session().await;
        env.pane(&a, PaneDriver::Herdr, true).await;
        let h = env.saved(&a).await;
        env.idle(&a).await;
        env.state.handoff.tick().await.unwrap();
        assert!(
            env.state
                .handoff
                .reset_result(
                    a.session.id,
                    h.id,
                    ResetReport::Refused,
                    Some("the herdr pane w1:p1 does not hold this session")
                )
                .await
                .unwrap()
        );
        let h = env.get(&h).await;
        assert_eq!(h.state, HandoffState::AwaitingClear);
        assert_eq!(h.reset_mode, Some(ResetMode::Human));
        assert_eq!(
            h.detail.as_deref(),
            Some("the herdr pane w1:p1 does not hold this session")
        );
    }
);

store_matrix!(refused_after_a_new_turn_asks_again, |store: Arc<
    dyn Store,
>| async move {
    // A queued prompt started before the driver checked the pane: it refuses the busy
    // pane, and the handoff, outdated, is asked again rather than handed to the human.
    let env = Env::new(store);
    let a = env.session().await;
    env.pane(&a, PaneDriver::Herdr, true).await;
    let h = env.saved(&a).await;
    env.turn_ends(&a).await;
    env.advance(Duration::seconds(1));
    env.busy(&a).await;
    env.advance(Duration::seconds(1));
    env.turn_ends(&a).await;
    assert!(
        !env.state
            .handoff
            .reset_result(a.session.id, h.id, ResetReport::Refused, Some("busy"))
            .await
            .unwrap()
    );
    let got = env.get(&h).await;
    assert_eq!(got.state, HandoffState::Cancelled);
    assert_eq!(got.detail.as_deref(), Some(text::OUTDATED));
    let again = live(&env, &a).await.expect("asked again");
    assert_eq!(again.state, HandoffState::Requested);
});

store_matrix!(reset_report_other_session_refused, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let a = env.session().await;
    let other = env.session().await;
    env.pane(&a, PaneDriver::Herdr, true).await;
    let h = env.saved(&a).await;
    env.idle(&a).await;
    env.state.handoff.tick().await.unwrap();
    assert!(
        !env.state
            .handoff
            .reset_result(other.session.id, h.id, ResetReport::Failed, Some("x"))
            .await
            .unwrap()
    );
    assert_eq!(env.get(&h).await.state, HandoffState::Resetting);
});

store_matrix!(
    no_session_start_falls_back_after_two_minutes,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session().await;
        env.pane(&a, PaneDriver::Herdr, true).await;
        let h = env.saved(&a).await;
        env.idle(&a).await;
        env.state.handoff.tick().await.unwrap();
        env.state
            .handoff
            .reset_result(a.session.id, h.id, ResetReport::Sent, None)
            .await
            .unwrap();
        env.advance(rules::RESET_CONFIRM - Duration::seconds(1));
        env.beat(&a).await;
        env.state.handoff.tick().await.unwrap();
        assert_eq!(env.get(&h).await.state, HandoffState::Resetting);
        env.advance(Duration::seconds(2));
        env.beat(&a).await;
        env.state.handoff.tick().await.unwrap();
        let h = env.get(&h).await;
        assert_eq!(h.state, HandoffState::AwaitingClear);
        assert_eq!(h.reset_mode, Some(ResetMode::Human));
    }
);

store_matrix!(
    ready_check_follows_cancellation,
    |store: Arc<dyn Store>| async move {
        // Just before it types, the bridge asks whether the reset is still wanted.
        let env = Env::new(store);
        let a = env.session().await;
        env.pane(&a, PaneDriver::Herdr, true).await;
        let h = env.saved(&a).await;
        env.idle(&a).await;
        env.state.handoff.tick().await.unwrap();
        assert!(
            env.state
                .handoff
                .reset_result(a.session.id, h.id, ResetReport::Ready, None)
                .await
                .unwrap()
        );
        assert_eq!(env.get(&h).await.state, HandoffState::Resetting);
        env.state
            .handoff
            .cancel(h.id, "Cancelled by the owner")
            .await
            .unwrap()
            .unwrap();
        assert!(
            !env.state
                .handoff
                .reset_result(a.session.id, h.id, ResetReport::Ready, None)
                .await
                .unwrap()
        );
    }
);

store_matrix!(
    ready_refuses_after_a_new_turn,
    |store: Arc<dyn Store>| async move {
        // A turn that started after the reset began (a queued prompt) makes the handoff
        // outdated: the driver is refused before it types, and the handoff asked again.
        let env = Env::new(store);
        for idle_again in [false, true] {
            let a = env.session().await;
            env.pane(&a, PaneDriver::Herdr, true).await;
            let h = env.saved(&a).await;
            env.turn_ends(&a).await;
            assert_eq!(env.get(&h).await.state, HandoffState::Resetting);
            env.advance(Duration::seconds(1));
            env.busy(&a).await;
            assert_eq!(env.get(&h).await.state, HandoffState::Resetting);
            if idle_again {
                env.advance(Duration::seconds(1));
                env.turn_ends(&a).await;
            }
            assert!(
                !env.state
                    .handoff
                    .reset_result(a.session.id, h.id, ResetReport::Ready, None)
                    .await
                    .unwrap()
            );
            let got = env.get(&h).await;
            assert_eq!(got.state, HandoffState::Cancelled);
            assert_eq!(got.detail.as_deref(), Some(text::OUTDATED));
            let again = live(&env, &a).await.expect("asked again");
            assert_ne!(again.id, h.id);
            assert_eq!(again.state, HandoffState::Requested);
        }
    }
);

store_matrix!(ready_after_a_subagent_finished_asks_again, |store: Arc<
    dyn Store,
>| async move {
    // A Claude Code subagent outlives the clear, but one that finished after the save
    // handed its result to the session the saved handoff no longer covers: the driver
    // is refused before it types, and the handoff asked again.
    let env = Env::new(store);
    let a = env.session().await;
    env.pane(&a, PaneDriver::Herdr, true).await;
    env.dispatch(&a).await;
    let h = env.saved(&a).await;
    env.turn_ends(&a).await;
    assert_eq!(env.get(&h).await.state, HandoffState::Resetting);
    env.advance(Duration::seconds(1));
    for (start, finish) in [(true, false), (false, true)] {
        env.store()
            .delegation_activity(&DelegationActivity {
                session: a.session.id,
                harness_agent_id: "sub-1",
                agent_type: None,
                tool: None,
                start,
                reopen: false,
                finish,
                output_path: None,
                now: env.now(),
            })
            .await
            .unwrap()
            .expect("attached to the dispatch");
    }
    assert!(
        !env.state
            .handoff
            .reset_result(a.session.id, h.id, ResetReport::Ready, None)
            .await
            .unwrap()
    );
    let got = env.get(&h).await;
    assert_eq!(got.state, HandoffState::Cancelled);
    assert_eq!(got.detail.as_deref(), Some(text::OUTDATED));
    let again = live(&env, &a).await.expect("asked again");
    assert_ne!(again.id, h.id);
    assert_eq!(again.state, HandoffState::Requested);
});

store_matrix!(ready_with_open_subagent_is_still_wanted, |store: Arc<
    dyn Store,
>| async move {
    // A subagent still running (none finished since the save) survives the clear: the
    // reset goes ahead.
    let env = Env::new(store);
    let a = env.session().await;
    env.pane(&a, PaneDriver::Herdr, true).await;
    env.dispatch(&a).await;
    let h = env.saved(&a).await;
    env.turn_ends(&a).await;
    env.advance(Duration::seconds(1));
    assert!(
        env.state
            .handoff
            .reset_result(a.session.id, h.id, ResetReport::Ready, None)
            .await
            .unwrap()
    );
    assert_eq!(env.get(&h).await.state, HandoffState::Resetting);
});

store_matrix!(
    ready_accepts_an_idle_report_landing_during_a_tick,
    |store: Arc<dyn Store>| async move {
        // The ticker took its `now`, then the saving turn's idle report landed (stamped
        // later) before the tick reached the handoff: that idle is not a turn since the reset.
        let paused = crate::common::pausing_store::PausingStore::new(store);
        let env = Env::new(paused.clone());
        let a = env.session().await;
        env.pane(&a, PaneDriver::Herdr, true).await;
        let h = env.saved(&a).await;
        let hold = paused.pause_at("due_handoffs");
        let report = async {
            let mut hold = hold;
            hold.reached().await;
            env.advance(Duration::seconds(1));
            env.state
                .wake
                .on_turn_report(
                    a.session.id,
                    Some(TurnState::Idle),
                    Some(WakeChannel::ClaudeSocket),
                    None,
                )
                .await
                .unwrap();
            hold.resume();
        };
        let (ticked, ()) = tokio::join!(env.state.handoff.tick(), report);
        ticked.unwrap();
        assert_eq!(env.get(&h).await.state, HandoffState::Resetting);
        assert!(
            env.state
                .handoff
                .reset_result(a.session.id, h.id, ResetReport::Ready, None)
                .await
                .unwrap()
        );
        assert_eq!(env.get(&h).await.state, HandoffState::Resetting);
    }
);

// ---------------------------------------------------------------- PR 4: triggers

store_matrix!(context_over_threshold_requests_at_stop, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    env.setting("handoff.enabled", serde_json::json!(true))
        .await;
    let a = env.session().await;
    env.busy(&a).await;
    assert!(env.stop_at(&a, 69.9).await.is_none(), "below the threshold");
    let text = env.stop_at(&a, 72.4).await.expect("asked at once");
    assert_eq!(
        text,
        text::compose_text(HandoffTrigger::Context, Some(72.4), None, true)
    );
    let h = env
        .store()
        .live_handoff(a.session.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(h.trigger, HandoffTrigger::Context);
    assert_eq!(h.requested_by, HandoffBy::Axle);
    assert_eq!(h.state, HandoffState::Composing);
    assert_eq!(h.context_percent, Some(72.4));
});

/// Hands off from 50 % of the context, whatever `handoff.context_percent` says.
struct EarlyHandoff;

impl axle::embed::policy::LifecyclePolicy for EarlyHandoff {
    fn handoff(
        &self,
        _: &axle::embed::policy::PolicyCtx,
        input: &axle::embed::policy::HandoffInput<'_>,
    ) -> bool {
        match input {
            axle::embed::policy::HandoffInput::Context(i) => {
                i.enabled
                    && i.on_context
                    && !i.episode_done
                    && i.reading.is_some_and(|(percent, _)| percent >= 50.0)
            }
            _ => false,
        }
    }
}

store_matrix!(a_policy_hands_off_below_the_setting, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    env.state.lifecycle.set_policy(Arc::new(EarlyHandoff));
    env.setting("handoff.enabled", serde_json::json!(true))
        .await;
    // `handoff.context_percent` stays at its default, 70.
    let a = env.session().await;
    env.busy(&a).await;
    assert!(
        env.stop_at(&a, 45.0).await.is_none(),
        "below the policy's 50"
    );
    let text = env.stop_at(&a, 55.0).await.expect("the policy asked at 55");
    assert_eq!(
        text,
        text::compose_text(HandoffTrigger::Context, Some(55.0), None, true)
    );
});

store_matrix!(
    context_threshold_is_the_setting,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        env.setting("handoff.enabled", serde_json::json!(true))
            .await;
        env.setting("handoff.context_percent", serde_json::json!(50))
            .await;
        let a = env.session().await;
        env.busy(&a).await;
        assert!(env.stop_at(&a, 51.0).await.is_some());
        // `handoff.on_context` off: no context trigger.
        env.setting("handoff.on_context", serde_json::json!(false))
            .await;
        let b = env.session().await;
        env.busy(&b).await;
        assert!(env.stop_at(&b, 95.0).await.is_none());
    }
);

store_matrix!(
    context_stale_reading_ignored,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        env.setting("handoff.enabled", serde_json::json!(true))
            .await;
        let a = env.session().await;
        env.busy(&a).await;
        let stale = env.reading(80.0, Duration::minutes(11));
        assert!(
            env.state
                .handoff
                .on_stop(a.session.id, true, Some(stale))
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            env.store()
                .live_handoff(a.session.id)
                .await
                .unwrap()
                .is_none()
        );
    }
);

store_matrix!(
    context_disabled_project,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session().await;
        env.busy(&a).await;
        assert!(env.stop_at(&a, 85.0).await.is_none());
        assert!(
            env.store()
                .live_handoff(a.session.id)
                .await
                .unwrap()
                .is_none()
        );
    }
);

store_matrix!(
    context_once_per_episode,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        env.setting("handoff.enabled", serde_json::json!(true))
            .await;
        let a = env.session().await;
        env.busy(&a).await;
        assert!(env.stop_at(&a, 72.0).await.is_some());
        // Compaction cancels it; the context keeps growing: not asked again.
        env.state
            .handoff
            .on_pre_compact(a.session.id)
            .await
            .unwrap();
        assert!(env.stop_at(&a, 75.0).await.is_none());
        assert!(env.stop_at(&a, 80.0).await.is_none());
        // Below the threshold (the compaction shrank it), then over it again: a new episode.
        assert!(env.stop_at(&a, 20.0).await.is_none());
        assert!(env.stop_at(&a, 71.0).await.is_some());
    }
);

store_matrix!(
    context_refills_past_the_last_percent_after_compaction,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        env.setting("handoff.enabled", serde_json::json!(true))
            .await;
        let a = env.session().await;
        env.busy(&a).await;
        assert!(env.stop_at(&a, 72.0).await.is_some());
        env.state
            .handoff
            .on_pre_compact(a.session.id)
            .await
            .unwrap();
        // The compaction shrank it below the threshold; it refills past where it was asked.
        assert!(env.stop_at(&a, 20.0).await.is_none());
        assert!(env.stop_at(&a, 75.0).await.is_some());
    }
);

/// A claimed task of `by`, completed by `by`.
async fn finished(env: &Env, by: &Resolved) -> Task {
    let t = env.claimed(by).await;
    env.state
        .tasks
        .complete(
            by,
            t.id,
            axle::service::tasks::Completion {
                summary: "done".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap()
}

/// Every event published since the last call, handed to the handoff service as its
/// subscriber would.
async fn deliver_events(env: &mut Env) {
    while let Ok(e) = env.events.try_recv() {
        env.state.handoff.on_event(&e).await.unwrap();
    }
}

store_matrix!(
    task_done_requests_with_driver,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        env.setting("handoff.enabled", serde_json::json!(true))
            .await;
        env.setting("handoff.on_task_done", serde_json::json!(true))
            .await;
        let a = env.session().await;
        env.pane(&a, PaneDriver::Herdr, true).await;
        env.busy(&a).await;
        deliver_events(&mut env).await;
        let t = finished(&env, &a).await;
        deliver_events(&mut env).await;
        let h = env
            .store()
            .live_handoff(a.session.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(h.trigger, HandoffTrigger::TaskDone);
        assert_eq!(h.task_id, Some(t.id));
        // Its compose names the task.
        let text = env
            .state
            .handoff
            .on_stop(a.session.id, true, None)
            .await
            .unwrap()
            .unwrap()
            .1;
        assert!(text.contains(&axle::domain::short_id(t.id)), "{text}");
    }
);

store_matrix!(task_done_skipped_in_c, |store: Arc<dyn Store>| async move {
    let mut env = Env::new(store);
    env.setting("handoff.enabled", serde_json::json!(true))
        .await;
    env.setting("handoff.on_task_done", serde_json::json!(true))
        .await;
    let a = env.session().await;
    deliver_events(&mut env).await;
    finished(&env, &a).await;
    deliver_events(&mut env).await;
    assert!(
        env.store()
            .live_handoff(a.session.id)
            .await
            .unwrap()
            .is_none()
    );
});

store_matrix!(task_done_skipped_when_holding_another, |store: Arc<
    dyn Store,
>| async move {
    let mut env = Env::new(store);
    env.setting("handoff.enabled", serde_json::json!(true))
        .await;
    env.setting("handoff.on_task_done", serde_json::json!(true))
        .await;
    let a = env.session().await;
    env.pane(&a, PaneDriver::Herdr, true).await;
    env.claimed(&a).await;
    deliver_events(&mut env).await;
    finished(&env, &a).await;
    deliver_events(&mut env).await;
    assert!(
        env.store()
            .live_handoff(a.session.id)
            .await
            .unwrap()
            .is_none()
    );
});

store_matrix!(
    task_done_off_by_default,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        env.setting("handoff.enabled", serde_json::json!(true))
            .await;
        let a = env.session().await;
        env.pane(&a, PaneDriver::Herdr, true).await;
        deliver_events(&mut env).await;
        finished(&env, &a).await;
        deliver_events(&mut env).await;
        assert!(
            env.store()
                .live_handoff(a.session.id)
                .await
                .unwrap()
                .is_none()
        );
    }
);

store_matrix!(
    task_done_not_asked_again_on_ack,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        env.setting("handoff.enabled", serde_json::json!(true))
            .await;
        env.setting("handoff.on_task_done", serde_json::json!(true))
            .await;
        let a = env.session().await;
        env.pane(&a, PaneDriver::Herdr, true).await;
        deliver_events(&mut env).await;
        let t = finished(&env, &a).await;
        deliver_events(&mut env).await;
        let h = env
            .store()
            .live_handoff(a.session.id)
            .await
            .unwrap()
            .unwrap();
        env.state.handoff.cancel(h.id, "test").await.unwrap();
        // The human acknowledges the finished task: nothing just finished.
        env.state.tasks.ack_done(&[t.id]).await.unwrap();
        deliver_events(&mut env).await;
        assert!(
            env.store()
                .live_handoff(a.session.id)
                .await
                .unwrap()
                .is_none()
        );
    }
);

store_matrix!(autonomy_sees_a_handoff_in_progress, |store: Arc<
    dyn Store,
>| async move {
    // What autonomy's hold reads: a session with a live handoff is being handed off.
    let env = Env::new(store);
    let a = env.session().await;
    assert!(!env.state.handoff.in_progress(a.session.id).await.unwrap());
    let h = env.human(&a).await.unwrap();
    assert!(env.state.handoff.in_progress(a.session.id).await.unwrap());
    env.state.handoff.cancel(h.id, "no").await.unwrap();
    assert!(!env.state.handoff.in_progress(a.session.id).await.unwrap());
});

store_matrix!(
    tick_once_runs_every_loop,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        // A due handoff: requested while busy, the session now idle.
        let a = env.session().await;
        env.busy(&a).await;
        let h = env.human(&a).await.unwrap();
        // A reservation that lapses before the pass.
        let b = env.session_as("studio", "claude-code").await;
        env.idle(&b).await;
        env.idle(&a).await;
        let now = env.now();
        assert!(
            env.store()
                .reserve_session(&axle::store::Reservation {
                    session: b.session.id,
                    task: None,
                    now,
                    until: now + Duration::seconds(1),
                    live_since: now - Duration::seconds(90),
                    idle_before: now - Duration::seconds(5),
                    new_job: false,
                    claim_cap: 1,
                    allow_unsanctioned: false,
                })
                .await
                .unwrap()
        );
        env.advance(Duration::seconds(2));
        env.beat(&a).await;
        env.beat(&b).await;
        env.wakes();

        env.state.tick_once().await.unwrap();

        let lapsed = env
            .store()
            .get_session(b.session.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(lapsed.wake_until, None, "the wake pass expired it");
        assert_eq!(env.get(&h).await.state, HandoffState::Composing);
        let body = env
            .state
            .metrics
            .scrape(env.store(), env.now(), env.state.config.presence_stale)
            .await;
        for l in ["wake", "handoff", "autonomy"] {
            let series = format!("axl_tick_seconds_count{{loop=\"{l}\"}} 1");
            assert!(body.lines().any(|x| x == series), "{l}:\n{body}");
        }
    }
);

// ---------------------------------------------------------------- outdated handoffs

/// Logs a sent wake of `trigger` to `s` now (a wake the session received).
async fn woken(env: &Env, s: &Resolved, trigger: WakeTrigger) {
    env.store()
        .insert_wake_attempt(&axle::domain::WakeAttempt {
            id: uuid::Uuid::now_v7(),
            kind: WakeKind::Wake,
            trigger,
            task_id: None,
            session_id: Some(s.session.id),
            from_agent_id: None,
            runner_id: None,
            run_id: None,
            outcome: WakeOutcome::Sent,
            detail: None,
            pr_url: None,
            at: env.now(),
        })
        .await
        .unwrap();
}

/// The session's live handoff, if any.
async fn live(env: &Env, s: &Resolved) -> Option<Handoff> {
    env.store().live_handoff(s.session.id).await.unwrap()
}

/// `s`'s saved handoff moved to awaiting the clear: its save turn ended, the ticker ran.
async fn awaiting(env: &Env, s: &Resolved) -> Handoff {
    env.busy(s).await;
    let h = env.saved(s).await;
    env.idle(s).await;
    env.state.handoff.tick().await.unwrap();
    let h = env.get(&h).await;
    assert_eq!(h.state, HandoffState::AwaitingClear);
    h
}

async fn clear(env: &Env, s: &Resolved) -> Option<Handoff> {
    env.state
        .handoff
        .on_session_start(
            s,
            &StartReport {
                source: Some("clear"),
                ..StartReport::default()
            },
        )
        .await
        .unwrap()
}

store_matrix!(new_turn_after_save_cancels_and_asks_again, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let a = env.session().await;
    env.busy(&a).await;
    let h = env.saved(&a).await;
    // The save turn ends; the session then starts another turn.
    env.idle(&a).await;
    env.advance(Duration::seconds(1));
    env.busy(&a).await;
    let h = env.get(&h).await;
    assert_eq!(h.state, HandoffState::Cancelled);
    assert_eq!(h.detail.as_deref(), Some(text::OUTDATED));
    let again = live(&env, &a).await.expect("asked again");
    assert_ne!(again.id, h.id);
    assert_eq!(again.state, HandoffState::Requested);
    assert_eq!(again.trigger, HandoffTrigger::Human);
    assert_eq!(again.requested_by, HandoffBy::Human);
    assert_eq!(again.detail.as_deref(), Some(text::REASKED));
});

// The re-ask of an outdated context handoff shows no reading from before the cancelled one
// was saved or reset (after a Codex `/clear` it is the old thread's); a newer one is shown.
store_matrix!(
    reask_drops_a_context_reading_from_before_the_save,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        env.setting("handoff.enabled", serde_json::json!(true))
            .await;
        // `cleared`: the save turn's own Stop reading comes before the reset (the clear),
        // so it is the cleared context's and is dropped.
        for (fresh, cleared) in [(false, false), (true, false), (true, true)] {
            let a = env.session().await;
            env.busy(&a).await;
            env.stop_at(&a, 92.0).await.expect("asked");
            // Another reading of the same context before the save: still stale.
            env.advance(Duration::seconds(1));
            env.stop_at(&a, 93.0).await;
            env.advance(Duration::seconds(1));
            let (h, _) = env
                .state
                .handoff
                .save(a.session.id, "## Goal")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(h.context_percent, Some(92.0));
            if fresh {
                env.advance(Duration::seconds(1));
                env.stop_at(&a, 94.0).await;
            }
            if cleared {
                env.advance(Duration::seconds(10));
                env.turn_ends(&a).await;
                let reset = env.get(&h).await;
                assert_eq!(reset.state, HandoffState::AwaitingClear);
                assert!(reset.reset_at.is_some());
            } else {
                env.idle(&a).await;
            }
            env.advance(Duration::seconds(1));
            env.busy(&a).await;
            assert_eq!(env.get(&h).await.state, HandoffState::Cancelled);
            let again = live(&env, &a).await.expect("asked again");
            assert_eq!(again.detail.as_deref(), Some(text::REASKED));
            assert_eq!(
                again.context_percent,
                (fresh && !cleared).then_some(94.0),
                "fresh reading: {fresh}, cleared: {cleared}"
            );
        }
    }
);

store_matrix!(the_save_turn_alone_is_not_outdated, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let a = env.session().await;
    env.busy(&a).await;
    let h = env.saved(&a).await;
    // More busy reports of the same turn (a tool call after the save).
    env.advance(Duration::seconds(1));
    env.busy(&a).await;
    assert_eq!(env.get(&h).await.state, HandoffState::Saved);
    env.idle(&a).await;
    env.state.handoff.tick().await.unwrap();
    assert_eq!(env.get(&h).await.state, HandoffState::AwaitingClear);
    assert_eq!(clear(&env, &a).await.unwrap().id, h.id);
});

store_matrix!(
    a_lost_busy_report_arriving_late_is_not_a_new_turn,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session().await;
        // Idle as far as the store knows: the busy report of the saving turn is lost.
        env.idle(&a).await;
        let h = env.saved(&a).await;
        let s = env
            .store()
            .get_session(a.session.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            s.turn_state,
            TurnState::Busy,
            "the save stamps the turn busy"
        );
        env.advance(Duration::seconds(2));
        env.busy(&a).await;
        assert_eq!(env.get(&h).await.state, HandoffState::Saved);
        env.idle(&a).await;
        env.state.handoff.tick().await.unwrap();
        assert_eq!(env.get(&h).await.state, HandoffState::AwaitingClear);
    }
);

store_matrix!(
    woken_after_save_then_cleared_injects_nothing,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session().await;
        let h = awaiting(&env, &a).await;
        // Autonomy woke it; the turn ran and ended before the human typed /clear.
        env.advance(Duration::seconds(1));
        woken(&env, &a, WakeTrigger::AutonomyResume).await;
        assert!(
            clear(&env, &a).await.is_none(),
            "an outdated body is not injected"
        );
        let h = env.get(&h).await;
        assert_eq!(h.state, HandoffState::Cancelled);
        assert_eq!(h.detail.as_deref(), Some(text::OUTDATED));
        assert!(
            live(&env, &a).await.is_none(),
            "not asked of a cleared session"
        );
    }
);

store_matrix!(handoff_wakes_do_not_make_it_outdated, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let a = env.session().await;
    let h = awaiting(&env, &a).await;
    env.advance(Duration::seconds(1));
    woken(&env, &a, WakeTrigger::HandoffCompose).await;
    woken(&env, &a, WakeTrigger::HandoffContinue).await;
    assert_eq!(clear(&env, &a).await.unwrap().id, h.id);
});

store_matrix!(
    resetting_is_never_judged,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session().await;
        env.pane(&a, PaneDriver::Herdr, true).await;
        env.busy(&a).await;
        let h = env.saved(&a).await;
        env.idle(&a).await;
        env.state.handoff.tick().await.unwrap();
        assert_eq!(env.get(&h).await.state, HandoffState::Resetting);
        env.advance(Duration::seconds(1));
        woken(&env, &a, WakeTrigger::AutonomyResume).await;
        env.busy(&a).await;
        env.state.handoff.tick().await.unwrap();
        assert_eq!(env.get(&h).await.state, HandoffState::Resetting);
        assert_eq!(clear(&env, &a).await.unwrap().id, h.id);
    }
);

store_matrix!(
    a_second_outdated_handoff_is_not_asked_again,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session().await;
        env.busy(&a).await;
        env.saved(&a).await;
        env.idle(&a).await;
        env.advance(Duration::seconds(1));
        env.busy(&a).await;
        assert!(live(&env, &a).await.is_some(), "asked again");
        let (again, _) = env
            .state
            .handoff
            .save(a.session.id, "## Goal\nShip it, again")
            .await
            .unwrap()
            .unwrap();
        env.idle(&a).await;
        env.advance(Duration::seconds(1));
        env.busy(&a).await;
        let again = env.get(&again).await;
        assert_eq!(again.state, HandoffState::Cancelled);
        assert_eq!(again.detail.as_deref(), Some(text::OUTDATED));
        assert!(live(&env, &a).await.is_none(), "only once");
    }
);

store_matrix!(
    context_handoff_asked_again_only_while_still_full,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        env.setting("handoff.enabled", serde_json::json!(true))
            .await;
        // Still full: asked again.
        let a = env.session().await;
        env.busy(&a).await;
        env.stop_at(&a, 80.0).await;
        let h = live(&env, &a).await.expect("context handoff");
        assert_eq!(h.trigger, HandoffTrigger::Context);
        env.state
            .handoff
            .save(a.session.id, "## Goal")
            .await
            .unwrap()
            .unwrap();
        env.idle(&a).await;
        env.advance(Duration::seconds(1));
        env.busy(&a).await;
        assert_eq!(env.get(&h).await.state, HandoffState::Cancelled);
        let again = live(&env, &a).await.expect("asked again");
        assert_eq!(again.trigger, HandoffTrigger::Context);
        // Compacted below the threshold since: not asked again.
        let b = env.session().await;
        env.busy(&b).await;
        env.stop_at(&b, 80.0).await;
        let h = live(&env, &b).await.expect("context handoff");
        env.state
            .handoff
            .save(b.session.id, "## Goal")
            .await
            .unwrap()
            .unwrap();
        env.stop_at(&b, 30.0).await;
        env.idle(&b).await;
        env.advance(Duration::seconds(1));
        env.busy(&b).await;
        assert_eq!(env.get(&h).await.state, HandoffState::Cancelled);
        assert!(live(&env, &b).await.is_none());
    }
);

/// Hands off from 90 % of the context, whatever `handoff.context_percent` says.
struct LateHandoff;

impl axle::embed::policy::LifecyclePolicy for LateHandoff {
    fn handoff(
        &self,
        _: &axle::embed::policy::PolicyCtx,
        input: &axle::embed::policy::HandoffInput<'_>,
    ) -> bool {
        match input {
            axle::embed::policy::HandoffInput::Context(i) => {
                i.enabled
                    && i.on_context
                    && !i.episode_done
                    && i.reading.is_some_and(|(percent, _)| percent >= 90.0)
            }
            _ => false,
        }
    }
}

store_matrix!(
    context_handoff_asked_again_through_the_policy,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        env.state.lifecycle.set_policy(Arc::new(LateHandoff));
        env.setting("handoff.enabled", serde_json::json!(true))
            .await;
        // `handoff.context_percent` stays at its default, 70.
        let a = env.session().await;
        env.busy(&a).await;
        env.stop_at(&a, 95.0).await;
        let h = live(&env, &a).await.expect("the policy asked at 95");
        assert_eq!(h.trigger, HandoffTrigger::Context);
        env.state
            .handoff
            .save(a.session.id, "## Goal")
            .await
            .unwrap()
            .unwrap();
        // Over the setting's 70, under the policy's 90.
        env.stop_at(&a, 80.0).await;
        env.idle(&a).await;
        env.advance(Duration::seconds(1));
        env.busy(&a).await;
        assert_eq!(env.get(&h).await.state, HandoffState::Cancelled);
        assert!(
            live(&env, &a).await.is_none(),
            "the policy does not ask at 80"
        );
    }
);

store_matrix!(
    task_done_handoff_asked_again_only_while_due,
    |store: Arc<dyn Store>| async move {
        let mut env = Env::new(store);
        env.setting("handoff.enabled", serde_json::json!(true))
            .await;
        env.setting("handoff.on_task_done", serde_json::json!(true))
            .await;
        for holds_another in [false, true] {
            let a = env.session().await;
            env.pane(&a, PaneDriver::Herdr, true).await;
            env.busy(&a).await;
            deliver_events(&mut env).await;
            finished(&env, &a).await;
            deliver_events(&mut env).await;
            let h = live(&env, &a).await.expect("task-done handoff");
            assert_eq!(h.trigger, HandoffTrigger::TaskDone);
            env.state
                .handoff
                .save(a.session.id, "## Goal")
                .await
                .unwrap()
                .unwrap();
            if holds_another {
                env.claimed(&a).await;
            }
            deliver_events(&mut env).await;
            env.advance(Duration::seconds(1));
            woken(&env, &a, WakeTrigger::AutonomyChain).await;
            env.busy(&a).await;
            assert_eq!(env.get(&h).await.state, HandoffState::Cancelled);
            let again = live(&env, &a).await;
            assert_eq!(
                again.is_some(),
                !holds_another,
                "holds another: {holds_another}"
            );
            if let Some(again) = again {
                assert_eq!(again.trigger, HandoffTrigger::TaskDone);
                assert_eq!(again.task_id, h.task_id);
            }
        }
    }
);

store_matrix!(the_ticker_cancels_an_outdated_handoff, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let a = env.session().await;
    let h = awaiting(&env, &a).await;
    env.advance(Duration::seconds(1));
    woken(&env, &a, WakeTrigger::DirectMessage).await;
    env.beat(&a).await;
    env.state.handoff.tick().await.unwrap();
    let h = env.get(&h).await;
    assert_eq!(h.state, HandoffState::Cancelled);
    assert_eq!(h.detail.as_deref(), Some(text::OUTDATED));
    let again = live(&env, &a).await.expect("asked again");
    assert_eq!(again.detail.as_deref(), Some(text::REASKED));
});

store_matrix!(cancel_and_consume_have_one_winner, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    // Consumed first: the outdated check finds nothing to cancel.
    let a = env.session().await;
    let h = awaiting(&env, &a).await;
    assert_eq!(clear(&env, &a).await.unwrap().id, h.id);
    env.advance(Duration::seconds(1));
    woken(&env, &a, WakeTrigger::AutonomyResume).await;
    env.busy(&a).await;
    env.state.handoff.tick().await.unwrap();
    assert_eq!(env.get(&h).await.state, HandoffState::Consumed);
    // Cancelled first: the consume finds nothing to take.
    let b = env.session().await;
    let h = awaiting(&env, &b).await;
    env.advance(Duration::seconds(1));
    woken(&env, &b, WakeTrigger::AutonomyResume).await;
    env.beat(&b).await;
    env.state.handoff.tick().await.unwrap();
    assert_eq!(env.get(&h).await.state, HandoffState::Cancelled);
    assert!(
        env.store()
            .consume_handoff(h.id, b.session.id, env.now())
            .await
            .unwrap()
            .is_none()
    );
});

store_matrix!(clear_before_save_cancels_the_request, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let a = env.session().await;
    let requested = env.human(&a).await.unwrap();
    assert_eq!(requested.state, HandoffState::Requested);
    assert!(clear(&env, &a).await.is_none());
    let requested = env.get(&requested).await;
    assert_eq!(requested.state, HandoffState::Cancelled);
    assert_eq!(requested.detail.as_deref(), Some(text::CLEARED_UNSAVED));
    // Composing too, and a startup counts as well; a resume does not.
    let b = env.session().await;
    env.idle(&b).await;
    let composing = env.human(&b).await.unwrap();
    assert_eq!(composing.state, HandoffState::Composing);
    let resume = env
        .state
        .handoff
        .on_session_start(
            &b,
            &StartReport {
                source: Some("resume"),
                ..StartReport::default()
            },
        )
        .await
        .unwrap();
    assert!(resume.is_none());
    assert_eq!(env.get(&composing).await.state, HandoffState::Composing);
    env.state
        .handoff
        .on_session_start(
            &b,
            &StartReport {
                source: Some("startup"),
                ..StartReport::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(env.get(&composing).await.state, HandoffState::Cancelled);
});
