//! Automatic dispatch (fleets 5/7): autonomy's pick up queues a fleet run for a sitting task
//! no idle session can take, under autonomy's own gates, and never alongside a session.

use crate::common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::config::ServerConfig;
use axle::domain::{
    Billing, Eligibility, EnrollmentId, EnrollmentKind, EnrollmentPurpose, SessionId, Task, TaskId,
    TokenId, TurnState, WakeChannel,
};
use axle::events::EventBus;
use axle::service::autonomy::AutonomyService;
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, NewTask, TaskService};
use axle::service::wake::WakeService;
use axle::settings::SettingScope;
use axle::store::{
    AccountKey, FleetNode, FleetRun, HarnessOffer, HeartbeatReport, LimitReport, LimitSource,
    LimitWindow, NewEnrollment, NewToken, NewUsage, Priced, Pricer, RunFilter, RunStatus, Store,
    UsageBatch, UsageCounts,
};
use serde_json::{Value, json};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-12-01 9:00 UTC);
const PA: &str = "github.com/acme/a";
/// An `AXL_SECRET_KEY` (32 bytes of 7).
const TEST_KEY: &str = "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=";

struct NoPrice;

impl Pricer for NoPrice {
    fn price(&self, _: &str, _: Option<&str>, _: &UsageCounts) -> Option<Priced> {
        None
    }
}

struct Env {
    store: Arc<dyn Store>,
    clock: Arc<TestClock>,
    tasks: Arc<TaskService>,
    autonomy: Arc<AutonomyService>,
}

impl Env {
    fn new(store: Arc<dyn Store>) -> Self {
        Self::with_key(store, true)
    }

    /// `new`, with an `AXL_SECRET_KEY` (which vault API keys need) only when `key`.
    fn with_key(store: Arc<dyn Store>, key: bool) -> Self {
        let clock = Arc::new(TestClock::new(T0 - Duration::hours(1)));
        let bus = EventBus::new(store.clone(), clock.clone());
        let cfg = ServerConfig::from_lookup(|k| match k {
            "DATABASE_URL" => Some("sqlite::memory:".into()),
            "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
            "AXL_SECRET_KEY" if key => Some(TEST_KEY.into()),
            _ => None,
        })
        .unwrap();
        let wake =
            Arc::new(WakeService::new(store.clone(), clock.clone(), &cfg).with_events(bus.clone()));
        let tasks = Arc::new(
            TaskService::from_config(store.clone(), clock.clone(), &cfg)
                .with_events(bus)
                .with_wake(wake.clone()),
        );
        let autonomy = Arc::new(
            AutonomyService::new(store.clone(), clock.clone(), &cfg)
                .with_wake(wake)
                .with_tasks(tasks.clone()),
        );
        Self {
            store,
            clock,
            tasks,
            autonomy,
        }
    }

    fn now(&self) -> OffsetDateTime {
        self.clock.now()
    }

    async fn session(&self, host: &str) -> Resolved {
        IdentityService::resolve(
            &*self.store,
            &*self.clock,
            IdentityInput {
                project_key: Some(PA.into()),
                host: host.into(),
                harness: "claude-code".into(),
                session: SessionId::new(),
                token: common::token(&*self.store).await,
                folder: None,
            },
        )
        .await
        .unwrap()
    }

    async fn usage(&self, s: &Resolved, billing: Billing) {
        let records = [NewUsage {
            key: format!("u-{}-{billing:?}", s.session.id),
            model: "m".into(),
            counts: UsageCounts {
                input: 1,
                ..UsageCounts::default()
            },
            speed: None,
            billing,
            occurred_at: self.now(),
            task: None,
        }];
        self.store
            .insert_usage(
                &UsageBatch {
                    session: s.session.id,
                    agent: &s.agent,
                    token: s.session.token_id,
                    parser: "test/1",
                    harness_session_id: None,
                    records: &records,
                    now: self.now(),
                },
                &NoPrice,
            )
            .await
            .unwrap();
    }

    async fn set(&self, s: &Resolved, key: &str, value: Value) {
        axle::service::settings::set(
            &*self.store,
            self.now(),
            SettingScope::Project(s.agent.project_id.unwrap()),
            key,
            &value,
        )
        .await
        .unwrap();
    }

    /// `s` is live and idle since `minutes` ago.
    async fn idle(&self, s: &Resolved, minutes: i64) {
        self.usage(s, Billing::Subscription).await;
        self.store
            .report_turn(
                s.session.id,
                Some(TurnState::Idle),
                Some(WakeChannel::ClaudeSocket),
                self.now() - Duration::minutes(minutes),
            )
            .await
            .unwrap();
        self.store
            .touch_heartbeat(s.session.id, self.now())
            .await
            .unwrap();
        // A fresh reading under the limit, so the subscription gate keeps the session.
        let now = self.now();
        self.store
            .record_account_limits(&LimitReport {
                account_name: None,
                key: AccountKey {
                    host: s.agent.host.clone(),
                    harness: s.agent.harness.clone(),
                    account_ref: format!("acct-{}", s.agent.host),
                },
                source: LimitSource::ClaudeStatusline,
                plan: None,
                session: s.session.id,
                observed_at: now,
                received_at: now,
                windows: [300, 10080]
                    .into_iter()
                    .map(|minutes| LimitWindow {
                        minutes,
                        used_percent: 10.0,
                        resets_at: Some(now + Duration::hours(4)),
                    })
                    .collect(),
            })
            .await
            .unwrap();
    }

    async fn open(&self, by: &Resolved, title: &str) -> Task {
        self.open_pinned(by, title, Eligibility::default()).await
    }

    async fn open_pinned(&self, by: &Resolved, title: &str, eligibility: Eligibility) -> Task {
        self.tasks
            .create(
                Caller::Agent(by),
                NewTask {
                    project_id: by.agent.project_id.unwrap(),
                    title: title.into(),
                    requires_plan: Some(false),
                    eligibility,
                    ..NewTask::default()
                },
            )
            .await
            .unwrap()
    }

    /// A reading of `used` percent for `harness` reported under `host`.
    async fn reading(&self, by: &Resolved, host: &str, harness: &str, used: f64) {
        self.reading_ref(by, host, harness, &format!("acct-{host}"), used)
            .await;
    }

    async fn reading_ref(
        &self,
        by: &Resolved,
        host: &str,
        harness: &str,
        account_ref: &str,
        used: f64,
    ) {
        let now = self.now();
        self.store
            .record_account_limits(&LimitReport {
                account_name: None,
                key: AccountKey {
                    host: host.into(),
                    harness: harness.into(),
                    account_ref: account_ref.into(),
                },
                source: LimitSource::ClaudeStatusline,
                plan: None,
                session: by.session.id,
                observed_at: now,
                received_at: now,
                windows: vec![LimitWindow {
                    minutes: 300,
                    used_percent: used,
                    resets_at: Some(now + Duration::hours(4)),
                }],
            })
            .await
            .unwrap();
    }

    /// Enrolls a node by a node code and reports it online with both harnesses signed in.
    async fn node(&self, name: &str) -> FleetNode {
        let secret = format!("secret-{name}-{}", uuid::Uuid::now_v7());
        let now = self.now();
        self.store
            .insert_enrollment(&NewEnrollment {
                id: EnrollmentId::new(),
                kind: EnrollmentKind::Code,
                purpose: EnrollmentPurpose::Node,
                secret_hash: &secret,
                user_code_hash: None,
                label: "node",
                host: "",
                requester_ip: None,
                now,
                expires_at: now + Duration::minutes(15),
            })
            .await
            .unwrap();
        let token = TokenId::new();
        let hash = format!("node-hash-{token}");
        self.store
            .consume_code(
                &secret,
                name,
                now,
                &NewToken {
                    id: token,
                    hash: &hash,
                    purpose: EnrollmentPurpose::Node,
                },
            )
            .await
            .unwrap()
            .expect("the node code redeems");
        let node = self
            .store
            .fleet_node_by_token(token)
            .await
            .unwrap()
            .expect("the node row");
        self.beat(&node).await;
        node
    }

    async fn beat(&self, node: &FleetNode) {
        self.beat_with(node, &["claude-code", "codex"]).await;
    }

    async fn beat_with(&self, node: &FleetNode, harnesses: &[&str]) {
        self.beat_login(node, harnesses, "ok").await;
    }

    async fn beat_login(&self, node: &FleetNode, harnesses: &[&str], login: &str) {
        self.beat_offers(node, harnesses, login, None).await;
    }

    async fn beat_offers(
        &self,
        node: &FleetNode,
        harnesses: &[&str],
        login: &str,
        account_ref: Option<&str>,
    ) {
        self.store
            .fleet_heartbeat(
                node.id,
                &HeartbeatReport {
                    harnesses: harnesses
                        .iter()
                        .map(|h| HarnessOffer {
                            name: (*h).into(),
                            version: "9.9.9".into(),
                            login: login.into(),
                            account_ref: account_ref.map(str::to_owned),
                        })
                        .collect(),
                    capacity: 2,
                    labels: Vec::new(),
                    active: Vec::new(),
                    version: "0.3.0".into(),
                    os: "macos".into(),
                    arch: "aarch64".into(),
                    permission_profile: "sandboxed".into(),
                    drain: None,
                    now: self.now(),
                },
            )
            .await
            .unwrap()
            .expect("a live node");
    }

    async fn runs(&self, task: TaskId) -> Vec<FleetRun> {
        self.store
            .fleet_runs(&RunFilter {
                task: Some(task),
                live_only: false,
                unsettled: false,
                ended_only: false,
                limit: 50,
            })
            .await
            .unwrap()
    }

    async fn reserved_task(&self, s: &Resolved) -> Option<TaskId> {
        let session = self.store.get_session(s.session.id).await.unwrap().unwrap();
        session
            .wake_until
            .filter(|u| *u > self.now())
            .and(session.wake_task_id)
    }
}

store_matrix!(queues_one_run_when_no_session_is_idle, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let author = env.session("author").await;
    let t = env.open(&author, "loose").await;
    env.clock.advance(Duration::hours(1));
    let node = env.node("macmini").await;
    env.set(&author, "work.autonomy", json!("pickup")).await;
    env.set(&author, "fleet.auto_dispatch", json!(true)).await;
    assert_eq!(env.autonomy.tick().await.unwrap().routed, 1);
    let runs = env.runs(t.id).await;
    assert_eq!(runs.len(), 1, "one run queued");
    assert_eq!(runs[0].reason, "autonomy");
    assert_eq!(runs[0].requested_by, "axle");
    assert_eq!(runs[0].harness, "claude-code");

    // The next ticks queue no second run, and a session that turns idle is not offered
    // the task the run reserves.
    env.clock.advance(Duration::hours(2));
    env.beat(&node).await;
    let worker = env.session("worker").await;
    env.idle(&worker, 30).await;
    env.autonomy.tick().await.unwrap();
    assert_eq!(env.runs(t.id).await.len(), 1, "no second run");
    assert_eq!(env.reserved_task(&worker).await, None);
});

store_matrix!(
    an_idle_session_takes_the_task_and_no_run_is_queued,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let author = env.session("author").await;
        let t = env.open(&author, "loose").await;
        env.clock.advance(Duration::hours(1));
        env.node("macmini").await;
        let worker = env.session("worker").await;
        env.idle(&worker, 20).await;
        env.set(&author, "work.autonomy", json!("pickup")).await;
        env.set(&author, "fleet.auto_dispatch", json!(true)).await;
        assert_eq!(env.autonomy.tick().await.unwrap().routed, 1);
        assert_eq!(env.reserved_task(&worker).await, Some(t.id));
        assert!(env.runs(t.id).await.is_empty(), "no run for a routed task");
        env.autonomy.tick().await.unwrap();
        assert!(env.runs(t.id).await.is_empty(), "nor on the next tick");
    }
);

store_matrix!(nothing_is_queued_when_autonomy_holds, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let author = env.session("author").await;
    let t = env.open(&author, "loose").await;
    env.clock.advance(Duration::hours(1));
    let node = env.node("macmini").await;
    env.set(&author, "fleet.auto_dispatch", json!(true)).await;

    // Autonomy off, then resume only (no pick up).
    env.autonomy.tick().await.unwrap();
    env.set(&author, "work.autonomy", json!("resume")).await;
    env.autonomy.tick().await.unwrap();
    assert!(
        env.runs(t.id).await.is_empty(),
        "autonomy off or resume only"
    );

    // Pick up, but automatic dispatch off.
    env.set(&author, "work.autonomy", json!("pickup")).await;
    env.set(&author, "fleet.auto_dispatch", json!(false)).await;
    env.autonomy.tick().await.unwrap();
    assert!(env.runs(t.id).await.is_empty(), "fleet.auto_dispatch off");

    // Quiet hours (T0 is 09:00).
    env.set(&author, "fleet.auto_dispatch", json!(true)).await;
    env.set(
        &author,
        "work.quiet_hours",
        json!({"ranges": [{"start": "08:00", "end": "10:00"}], "human_mail_only": true}),
    )
    .await;
    env.autonomy.tick().await.unwrap();
    assert!(env.runs(t.id).await.is_empty(), "quiet hours");

    // After quiet hours, an API budget hold (unpriced API usage today).
    env.clock.advance(Duration::minutes(90));
    env.beat(&node).await;
    env.usage(&author, Billing::Api).await;
    env.autonomy.tick().await.unwrap();
    assert!(env.runs(t.id).await.is_empty(), "an API hold");
});

store_matrix!(
    a_node_slot_reading_over_the_limit_stops_dispatch,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let author = env.session("author").await;
        let t = env.open(&author, "loose").await;
        env.clock.advance(Duration::hours(1));
        env.node("macmini").await;
        // A run on slot 1 reports under `macmini.f1` (`node::exec::run_env`).
        env.reading(&author, "macmini.f1", "claude-code", 100.0)
            .await;
        env.set(&author, "work.autonomy", json!("pickup")).await;
        env.set(&author, "fleet.auto_dispatch", json!(true)).await;
        env.autonomy.tick().await.unwrap();
        assert!(
            env.runs(t.id).await.is_empty(),
            "the node's account is spent"
        );
    }
);

/// Queues an autonomy run on `macmini`, then records a spent claude-code reading under
/// `host` and has the node claim with claude-code signed in (no vault key).
async fn claim_after_slot_reading(
    store: Arc<dyn Store>,
    host: &str,
) -> (
    TaskId,
    Option<axle::shared::fleet::ClaimedRun>,
    Vec<FleetRun>,
) {
    let env = Env::new(store);
    let author = env.session("author").await;
    let t = env.open(&author, "loose").await;
    env.clock.advance(Duration::hours(1));
    let node = env.node("macmini").await;
    env.beat_with(&node, &["claude-code"]).await;
    env.set(&author, "work.autonomy", json!("pickup")).await;
    env.set(&author, "fleet.auto_dispatch", json!(true)).await;
    env.autonomy.tick().await.unwrap();
    assert_eq!(env.runs(t.id).await.len(), 1, "queued before the reading");

    env.reading(&author, host, "claude-code", 100.0).await;
    let fleet = axle::service::fleet::FleetService::new(
        env.store.clone(),
        env.clock.clone(),
        EventBus::new(env.store.clone(), env.clock.clone()),
        env.tasks.clone(),
        None,
        None,
    );
    let req = axle::shared::fleet::ClaimRequest {
        free: 1,
        harnesses: vec![HarnessOffer {
            name: "claude-code".into(),
            version: "9.9.9".into(),
            login: "ok".into(),
            account_ref: None,
        }],
    };
    let claimed = fleet.claim(&node, &req).await.unwrap();
    (t.id, claimed, env.runs(t.id).await)
}

store_matrix!(
    a_node_slot_reading_over_the_limit_refuses_the_claim,
    |store: Arc<dyn Store>| async move {
        let (_, claimed, runs) = claim_after_slot_reading(store, "macmini.f1").await;
        assert!(claimed.is_none(), "the node's slot account is spent");
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].status, RunStatus::Queued, "the run stays queued");
    }
);

store_matrix!(
    another_nodes_slot_reading_does_not_refuse_the_claim,
    |store: Arc<dyn Store>| async move {
        let (task, claimed, _) = claim_after_slot_reading(store, "macminix.f1").await;
        let claimed = claimed.expect("another node's slot does not hold this node");
        assert_eq!(claimed.task, task.as_uuid());
    }
);

/// A reading for the account gate: `(host, account_ref, used percent, minutes the clock
/// moves on after it)`.
type Reading<'a> = (&'a str, &'a str, f64, i64);

/// Queues one autonomy run on `macmini` before any reading, records `readings` in order,
/// then has the node beat and claim offering claude-code on `selected` (signed out on a
/// vault key when `vault`). Returns whether dispatch queues a second task and whether the
/// claim takes a run: the two gates must agree.
async fn account_gate(
    store: Arc<dyn Store>,
    selected: Option<&str>,
    vault: bool,
    readings: &[Reading<'_>],
) -> (bool, bool) {
    let env = Env::new(store);
    let author = env.session("author").await;
    let first = env.open(&author, "first").await;
    env.clock.advance(Duration::hours(1));
    let node = env.node("macmini").await;
    let login = if vault { "needs_login" } else { "ok" };
    if vault {
        common::bind_vault_key(&*env.store, None, env.now()).await;
    }
    env.beat_offers(&node, &["claude-code"], login, selected)
        .await;
    env.set(&author, "work.autonomy", json!("pickup")).await;
    env.set(&author, "fleet.auto_dispatch", json!(true)).await;
    env.set(&author, "work.autonomy_idle_minutes", json!(5))
        .await;
    env.autonomy.tick().await.unwrap();
    assert_eq!(
        env.runs(first.id).await.len(),
        1,
        "queued before the readings"
    );

    for (host, account, used, then) in readings {
        env.reading_ref(&author, host, "claude-code", account, *used)
            .await;
        env.clock.advance(Duration::minutes(*then));
    }
    // The second task sits its 5 minutes, well inside a reading's 15 fresh ones.
    let second = env.open(&author, "second").await;
    env.clock.advance(Duration::minutes(6));
    env.beat_offers(&node, &["claude-code"], login, selected)
        .await;
    env.autonomy.tick().await.unwrap();
    let dispatched = !env.runs(second.id).await.is_empty();

    let fleet = axle::service::fleet::FleetService::new(
        env.store.clone(),
        env.clock.clone(),
        EventBus::new(env.store.clone(), env.clock.clone()),
        env.tasks.clone(),
        None,
        Some(axle::delivery::seal::SecretKey::from_base64(TEST_KEY).unwrap()),
    );
    let req = axle::shared::fleet::ClaimRequest {
        free: 1,
        harnesses: vec![HarnessOffer {
            name: "claude-code".into(),
            version: "9.9.9".into(),
            login: login.into(),
            account_ref: selected.map(str::to_owned),
        }],
    };
    let claimed = fleet.claim(&node, &req).await.unwrap().is_some();
    (dispatched, claimed)
}

store_matrix!(
    a_newer_healthy_reading_of_another_account_does_not_release_the_selected_one,
    |store: Arc<dyn Store>| async move {
        let readings = [
            ("macmini", "selected", 100.0, 1),
            ("macmini", "other", 10.0, 0),
            ("macmini.f1", "other", 10.0, 0),
        ];
        let got = account_gate(store, Some("selected"), false, &readings).await;
        assert_eq!(got, (false, false), "the selected account is spent");
    }
);

store_matrix!(
    a_newer_spent_reading_of_another_account_does_not_hold_the_selected_one,
    |store: Arc<dyn Store>| async move {
        let readings = [
            ("macmini", "selected", 10.0, 1),
            ("macmini", "other", 100.0, 0),
            ("macmini.f1", "other", 100.0, 0),
        ];
        let got = account_gate(store, Some("selected"), false, &readings).await;
        assert_eq!(got, (true, true), "the selected account has room");
    }
);

store_matrix!(
    a_selected_account_spent_on_a_slot_holds_the_node,
    |store: Arc<dyn Store>| async move {
        let readings = [("macmini.f1", "selected", 100.0, 0)];
        let got = account_gate(store, Some("selected"), false, &readings).await;
        assert_eq!(got, (false, false));
    }
);

store_matrix!(
    a_selected_account_without_a_reading_fails_open,
    |store: Arc<dyn Store>| async move {
        let readings = [("macmini", "other", 100.0, 0)];
        let got = account_gate(store, Some("selected"), false, &readings).await;
        assert_eq!(got, (true, true), "no reading for the selected account");
    }
);

store_matrix!(a_stale_selected_reading_fails_open, |store: Arc<
    dyn Store,
>| async move {
    let readings = [("macmini", "selected", 100.0, 20)];
    let got = account_gate(store, Some("selected"), false, &readings).await;
    assert_eq!(got, (true, true), "the selected reading is stale");
});

store_matrix!(
    a_legacy_offer_with_one_account_is_still_gated,
    |store: Arc<dyn Store>| async move {
        let readings = [("macmini", "native", 100.0, 0)];
        let got = account_gate(store, None, false, &readings).await;
        assert_eq!(got, (false, false));
    }
);

store_matrix!(
    a_recipe_targets_default_reading_holds_its_account_less_offer,
    |store: Arc<dyn Store>| async move {
        // A recipe node names no account (its target picks one); the target, without
        // named accounts, reports under `default`, and that reading gates the node.
        let readings = [("macmini.f1", "default", 100.0, 0)];
        let got = account_gate(store, None, false, &readings).await;
        assert_eq!(got, (false, false));
    }
);

store_matrix!(
    a_legacy_offer_with_several_accounts_fails_open,
    |store: Arc<dyn Store>| async move {
        let readings = [("macmini", "one", 100.0, 1), ("macmini.f1", "two", 10.0, 0)];
        let got = account_gate(store, None, false, &readings).await;
        assert_eq!(
            got,
            (true, true),
            "ambiguous: which account runs is unknown"
        );
    }
);

store_matrix!(
    a_vault_keyed_offer_skips_the_selected_account_gate,
    |store: Arc<dyn Store>| async move {
        let readings = [("macmini", "selected", 100.0, 0)];
        let got = account_gate(store, Some("selected"), true, &readings).await;
        assert_eq!(got, (true, true), "the vault key spends no subscription");
    }
);

store_matrix!(
    a_harness_pinned_task_runs_only_on_that_harness,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let author = env.session("author").await;
        let codex = Eligibility {
            harness: Some("codex".into()),
            host: None,
        };
        let t = env.open_pinned(&author, "codex only", codex).await;
        env.clock.advance(Duration::hours(1));
        let node = env.node("macmini").await;
        env.beat_with(&node, &["claude-code"]).await;
        env.set(&author, "work.autonomy", json!("pickup")).await;
        env.set(&author, "fleet.auto_dispatch", json!(true)).await;
        env.autonomy.tick().await.unwrap();
        assert!(env.runs(t.id).await.is_empty(), "no node offers Codex");

        env.clock.advance(Duration::hours(2));
        env.beat(&node).await;
        env.autonomy.tick().await.unwrap();
        let runs = env.runs(t.id).await;
        assert_eq!(runs.len(), 1, "queued once a node offers Codex");
        assert_eq!(runs[0].harness, "codex");
    }
);

store_matrix!(a_host_pinned_task_runs_only_on_that_node, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let author = env.session("author").await;
    let pinned = Eligibility {
        harness: None,
        host: Some("studio".into()),
    };
    let t = env.open_pinned(&author, "studio only", pinned).await;
    env.clock.advance(Duration::hours(1));
    env.node("macmini").await;
    env.set(&author, "work.autonomy", json!("pickup")).await;
    env.set(&author, "fleet.auto_dispatch", json!(true)).await;
    env.autonomy.tick().await.unwrap();
    assert!(env.runs(t.id).await.is_empty(), "no node named studio");

    env.clock.advance(Duration::hours(2));
    env.node("studio").await;
    env.autonomy.tick().await.unwrap();
    let runs = env.runs(t.id).await;
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].require_node.as_deref(), Some("studio"));
});

store_matrix!(
    a_signed_out_node_takes_autonomy_runs_on_a_vault_key,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let author = env.session("author").await;
        let t = env.open(&author, "loose").await;
        env.clock.advance(Duration::hours(1));
        let node = env.node("macmini").await;
        env.beat_login(&node, &["claude-code"], "needs_login").await;
        env.set(&author, "work.autonomy", json!("pickup")).await;
        env.set(&author, "fleet.auto_dispatch", json!(true)).await;
        env.autonomy.tick().await.unwrap();
        assert!(env.runs(t.id).await.is_empty(), "signed out, no vault key");

        // A key bound to any node makes its harness ready without a sign-in.
        common::bind_vault_key(&*env.store, None, env.now()).await;
        env.autonomy.tick().await.unwrap();
        let runs = env.runs(t.id).await;
        assert_eq!(runs.len(), 1, "queued on the vault key");
        assert_eq!(runs[0].harness, "claude-code");
    }
);

store_matrix!(no_secret_key_leaves_a_vault_key_unused, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::with_key(store, false);
    let author = env.session("author").await;
    let t = env.open(&author, "loose").await;
    env.clock.advance(Duration::hours(1));
    let node = env.node("macmini").await;
    env.beat_login(&node, &["claude-code"], "needs_login").await;
    common::bind_vault_key(&*env.store, None, env.now()).await;
    env.set(&author, "work.autonomy", json!("pickup")).await;
    env.set(&author, "fleet.auto_dispatch", json!(true)).await;
    env.autonomy.tick().await.unwrap();
    assert!(
        env.runs(t.id).await.is_empty(),
        "the server could not open the key"
    );
});

store_matrix!(
    a_vault_keyed_harness_skips_the_subscription_gate,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let author = env.session("author").await;
        let t = env.open(&author, "loose").await;
        env.clock.advance(Duration::hours(1));
        let node = env.node("macmini").await;
        common::bind_vault_key(&*env.store, None, env.now()).await;
        env.reading(&author, "macmini.f1", "claude-code", 100.0)
            .await;
        env.set(&author, "work.autonomy", json!("pickup")).await;
        env.set(&author, "fleet.auto_dispatch", json!(true)).await;
        // Signed in, it runs on the subscription: the spent account holds it, key or not.
        env.beat_with(&node, &["claude-code"]).await;
        env.autonomy.tick().await.unwrap();
        assert!(env.runs(t.id).await.is_empty(), "signed in and spent");

        // Signed out, it runs on the vault key, which the subscription does not govern.
        env.beat_login(&node, &["claude-code"], "needs_login").await;
        env.autonomy.tick().await.unwrap();
        assert_eq!(env.runs(t.id).await.len(), 1, "queued on the vault key");

        // The claim's own gate agrees: signed in, the spent account holds the autonomous
        // run; signed out on the key, the node takes it.
        let fleet = axle::service::fleet::FleetService::new(
            env.store.clone(),
            env.clock.clone(),
            EventBus::new(env.store.clone(), env.clock.clone()),
            env.tasks.clone(),
            None,
            Some(axle::delivery::seal::SecretKey::from_base64(TEST_KEY).unwrap()),
        );
        let offer = |login: &str| axle::shared::fleet::ClaimRequest {
            free: 1,
            harnesses: vec![HarnessOffer {
                name: "claude-code".into(),
                version: "9.9.9".into(),
                login: login.into(),
                account_ref: None,
            }],
        };
        assert!(fleet.claim(&node, &offer("ok")).await.unwrap().is_none());
        assert!(
            fleet
                .claim(&node, &offer("needs_login"))
                .await
                .unwrap()
                .is_some()
        );
    }
);
