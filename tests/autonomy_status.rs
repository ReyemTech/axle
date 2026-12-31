//! `AutonomyService::status`: the mode, the project gates and the API budget, read-only.

use crate::common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::config::ServerConfig;
use axle::domain::{
    Actor, Address, Billing, Eligibility, Importance, Message, MessageId, MessageKind, PlanState,
    ServerSettings, SessionId, Task, TaskEvent, TaskEventKind, TaskId, TaskStatus, WakeAttempt,
    WakeKind, WakeOutcome, WakeTrigger,
};
use axle::service::autonomy::{AutonomyService, Hold, Mode};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::settings;
use axle::settings::SettingScope;
use axle::store::{NewUsage, Priced, Pricer, Store, TaskInsert, UsageBatch, UsageCounts};
use serde_json::{Value, json};
use time::macros::{datetime, offset, time};
use time::{Duration, OffsetDateTime};

/// Noon UTC.
const T0: OffsetDateTime = datetime!(2026-12-01 12:00 UTC);
const PA: &str = "github.com/acme/a";
const PB: &str = "github.com/acme/b";

fn config() -> ServerConfig {
    ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        _ => None,
    })
    .unwrap()
}

struct Env {
    store: Arc<dyn Store>,
    clock: Arc<TestClock>,
    autonomy: AutonomyService,
}

impl Env {
    fn new(store: Arc<dyn Store>) -> Self {
        let clock = Arc::new(TestClock::new(T0));
        let autonomy = AutonomyService::new(store.clone(), clock.clone(), &config());
        Self {
            store,
            clock,
            autonomy,
        }
    }

    async fn agent(&self, project: &str) -> Resolved {
        IdentityService::resolve(
            &*self.store,
            &*self.clock,
            IdentityInput {
                project_key: Some(project.into()),
                host: "mbp".into(),
                harness: "claude-code".into(),
                session: SessionId::new(),
                token: common::token(&*self.store).await,
                folder: None,
            },
        )
        .await
        .unwrap()
    }

    async fn set(&self, scope: SettingScope, key: &str, value: Value) {
        settings::set(&*self.store, self.clock.now(), scope, key, &value)
            .await
            .unwrap();
    }

    /// One usage record of `a` at `at`, priced at `cost` micro-dollars (`None`: no price).
    async fn usage(
        &self,
        a: &Resolved,
        key: &str,
        model: &str,
        billing: Billing,
        cost: Option<i64>,
        at: OffsetDateTime,
    ) {
        let records = [NewUsage {
            key: key.into(),
            model: model.into(),
            counts: UsageCounts {
                input: 1,
                ..UsageCounts::default()
            },
            speed: None,
            billing,
            occurred_at: at,
            task: None,
        }];
        self.store
            .insert_usage(
                &UsageBatch {
                    session: a.session.id,
                    agent: &a.agent,
                    token: common::token(&*self.store).await,
                    parser: "test/1",
                    harness_session_id: None,
                    records: &records,
                    now: at,
                },
                &Flat(cost),
            )
            .await
            .unwrap();
    }
}

struct Flat(Option<i64>);

impl Pricer for Flat {
    fn price(&self, _model: &str, _speed: Option<&str>, _counts: &UsageCounts) -> Option<Priced> {
        self.0.map(|cost_micros| Priced {
            cost_micros,
            price_ref: "test".into(),
        })
    }
}

fn project_of(a: &Resolved) -> axle::domain::ProjectId {
    a.project.as_ref().unwrap().id
}

const USD: i64 = 1_000_000;

store_matrix!(off_is_off, |store: Arc<dyn Store>| async move {
    let env = Env::new(store);
    let a = env.agent(PA).await;
    let s = env.autonomy.status(project_of(&a)).await.unwrap();
    assert_eq!(s.mode, Mode::Off);
    assert_eq!(s.holds, vec![Hold::Off]);
    assert!(s.api_holds.is_empty());
    assert_eq!(s.api_budget.limit_micros, 20.0 * USD as f64);
    assert_eq!(s.api_budget_all, None);
    assert!(s.nudging.is_empty() && s.not_offered.is_empty());
    // On, with nothing holding.
    env.set(
        SettingScope::Project(project_of(&a)),
        "work.autonomy",
        json!("pickup"),
    )
    .await;
    let s = env.autonomy.status(project_of(&a)).await.unwrap();
    assert_eq!(s.mode, Mode::Pickup);
    assert!(s.holds.is_empty(), "{:?}", s.holds);
    // Every project is listed.
    let b = env.agent(PB).await;
    let all = env.autonomy.status_all().await.unwrap();
    let modes: Vec<_> = all.iter().map(|s| (s.project, s.mode)).collect();
    assert!(modes.contains(&(project_of(&a), Mode::Pickup)));
    assert!(modes.contains(&(project_of(&b), Mode::Off)));
});

store_matrix!(paused_holds, |store: Arc<dyn Store>| async move {
    let env = Env::new(store);
    let a = env.agent(PA).await;
    env.set(SettingScope::User, "work.autonomy", json!("resume"))
        .await;
    env.store
        .put_server_settings(
            &ServerSettings {
                wake_paused: true,
                headless_paused: false,
            },
            T0,
        )
        .await
        .unwrap();
    let s = env.autonomy.status(project_of(&a)).await.unwrap();
    assert_eq!(s.mode, Mode::Resume);
    assert_eq!(s.holds, vec![Hold::WakePaused]);
    assert_eq!(s.holds[0].text(), "Wake-ups are paused for every project");
});

store_matrix!(quiet_hours_hold_even_with_human_mail_only, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let a = env.agent(PA).await;
    let p = SettingScope::Project(project_of(&a));
    env.set(p, "work.autonomy", json!("resume")).await;
    // Noon local is inside 11:30-14:00; the human's own mail would still wake agents, but
    // autonomous wakes are never the human's.
    env.set(
        p,
        "work.quiet_hours",
        json!({"ranges": [{"start": "11:30", "end": "14:00"}], "human_mail_only": true}),
    )
    .await;
    let s = env.autonomy.status(project_of(&a)).await.unwrap();
    assert_eq!(
        s.holds,
        vec![Hold::QuietHours {
            until: Some(time!(14:00))
        }]
    );
    assert_eq!(s.holds[0].text(), "Quiet hours until 14:00");
    // In the server's local time: at UTC+3 it is 15:00, outside the range.
    env.clock.set_local_offset(offset!(+3));
    assert!(
        env.autonomy
            .status(project_of(&a))
            .await
            .unwrap()
            .holds
            .is_empty()
    );
});

store_matrix!(
    budget_counts_today_only,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.agent(PA).await;
        let p = project_of(&a);
        env.usage(
            &a,
            "y",
            "m",
            Billing::Api,
            Some(5 * USD),
            datetime!(2026-11-30 23:59 UTC),
        )
        .await;
        env.usage(
            &a,
            "t0",
            "m",
            Billing::Api,
            Some(3 * USD),
            datetime!(2026-12-01 0:00 UTC),
        )
        .await;
        env.usage(
            &a,
            "t6",
            "m",
            Billing::Api,
            Some(2 * USD),
            datetime!(2026-12-01 6:00 UTC),
        )
        .await;
        let s = env.autonomy.status(p).await.unwrap();
        assert_eq!(s.api_budget.spent_micros, (5 * USD) as f64);
        // At UTC−5 it is 07:00 local, so today began at 05:00 UTC: only the 06:00 record counts.
        env.clock.set_local_offset(offset!(-5));
        let s = env.autonomy.status(p).await.unwrap();
        assert_eq!(s.api_budget.spent_micros, (2 * USD) as f64);
    }
);

store_matrix!(api_budget_counts_api_billing_only, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let a = env.agent(PA).await;
    let p = project_of(&a);
    env.usage(&a, "s", "m", Billing::Subscription, Some(50 * USD), T0)
        .await;
    env.usage(&a, "u", "m", Billing::Unknown, Some(50 * USD), T0)
        .await;
    env.usage(&a, "a", "m", Billing::Api, Some(4 * USD), T0)
        .await;
    // Unpriced subscription usage holds nothing either.
    env.usage(&a, "s2", "x", Billing::Subscription, None, T0)
        .await;
    let s = env.autonomy.status(p).await.unwrap();
    assert_eq!(s.api_budget.spent_micros, (4 * USD) as f64);
    assert_eq!(s.api_budget.unpriced, 0);
    assert!(s.api_holds.is_empty(), "{:?}", s.api_holds);
});

store_matrix!(
    budget_and_unpriced_holds,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.agent(PA).await;
        let p = project_of(&a);
        env.set(
            SettingScope::Project(p),
            "work.autonomy_daily_budget",
            json!(1),
        )
        .await;
        env.usage(&a, "a", "m", Billing::Api, Some(USD / 2), T0)
            .await;
        assert!(env.autonomy.status(p).await.unwrap().api_holds.is_empty());
        env.usage(&a, "b", "m", Billing::Api, Some(USD / 2), T0)
            .await;
        let s = env.autonomy.status(p).await.unwrap();
        assert_eq!(
            s.api_holds,
            vec![Hold::ApiBudget {
                spent: USD as f64,
                limit: USD as f64,
            }]
        );
        assert_eq!(
            s.api_holds[0].text(),
            "API budget reached: $1.00 of $1.00 (API-key sessions)"
        );
        env.usage(&a, "c", "mystery-model", Billing::Api, None, T0)
            .await;
        let s = env.autonomy.status(p).await.unwrap();
        assert_eq!(s.api_budget.unpriced, 1);
        assert_eq!(
            s.api_holds.last(),
            Some(&Hold::ApiUnpriced {
                count: 1,
                model: Some("mystery-model".into()),
            })
        );
    }
);

store_matrix!(owner_wide_api_budget, |store: Arc<dyn Store>| async move {
    let env = Env::new(store);
    let a = env.agent(PA).await;
    let b = env.agent(PB).await;
    // Set per project it is refused; in the owner's defaults it counts every project.
    assert!(
        settings::set(
            &*env.store,
            T0,
            SettingScope::Project(project_of(&a)),
            "work.autonomy_daily_budget_all",
            &json!(2),
        )
        .await
        .is_err()
    );
    env.set(
        SettingScope::User,
        "work.autonomy_daily_budget_all",
        json!(2),
    )
    .await;
    env.usage(&b, "b", "m", Billing::Api, Some(5 * USD / 2), T0)
        .await;
    let s = env.autonomy.status(project_of(&a)).await.unwrap();
    assert_eq!(s.api_budget.spent_micros, 0.0);
    let all = s.api_budget_all.clone().unwrap();
    assert_eq!(all.spent_micros, (5 * USD / 2) as f64);
    assert_eq!(all.limit_micros, (2 * USD) as f64);
    assert_eq!(
        s.api_holds,
        vec![Hold::ApiBudgetAll {
            spent: (5 * USD / 2) as f64,
            limit: (2 * USD) as f64,
        }]
    );
});

// ---------------------------------------------------------------- nudging

fn task_in(a: &Resolved, status: TaskStatus) -> Task {
    Task {
        id: TaskId::new(),
        project_id: project_of(a),
        parent_id: None,
        title: "held".into(),
        body: String::new(),
        status,
        owner_session_id: Some(a.session.id),
        owner_agent_id: Some(a.agent.id),
        lease_expires_at: Some(T0 + Duration::hours(1)),
        lease_epoch: 1,
        lease_ttl: None,
        eligibility: Eligibility::default(),
        created_by: Actor::Human,
        created_at: T0 - Duration::hours(2),
        updated_at: T0 - Duration::hours(2),
        done_at: None,
        acked_at: None,
        version: 1,
        expected_prs: None,
        requires_plan: false,
        plan_state: PlanState::None,
        sanctioned: false,
        request_depth: 0,
        origin_task_id: None,
        request_chain: Vec::new(),
        request_dedupe_key: None,
        rank: None,
        plan_only: false,
        docs: Vec::new(),
        priority: axle::domain::Priority::Normal,
        size: axle::store::TaskSize::default(),
        requirements: axle::store::TaskRequirements::default(),
        delivery_stage: None,
        block: None,
    }
}

async fn insert(store: &Arc<dyn Store>, task: &Task) {
    let event = TaskEvent {
        id: uuid::Uuid::now_v7(),
        task_id: task.id,
        at: task.created_at,
        actor: task.created_by,
        kind: TaskEventKind::Created,
        note: None,
        payload: None,
    };
    let first = Message {
        id: MessageId::new(),
        project_id: Some(task.project_id),
        from: Actor::Human,
        to: Address::Task(task.id),
        subject: Some(task.title.clone()),
        body: String::new(),
        importance: Importance::Normal,
        task_id: Some(task.id),
        reply_to: None,
        created_at: task.created_at,
        kind: MessageKind::Message,
        options: Vec::new(),
    };
    assert!(matches!(
        store
            .insert_task(task, &[], None, None, &event, &first, &[])
            .await
            .unwrap(),
        TaskInsert::Inserted { .. }
    ));
}

async fn nudge(store: &Arc<dyn Store>, a: &Resolved, task: TaskId, at: OffsetDateTime) {
    store
        .insert_wake_attempt(&WakeAttempt {
            id: uuid::Uuid::now_v7(),
            kind: WakeKind::Wake,
            trigger: WakeTrigger::AutonomyResume,
            task_id: Some(task),
            session_id: Some(a.session.id),
            from_agent_id: None,
            runner_id: None,
            run_id: None,
            outcome: WakeOutcome::Sent,
            detail: None,
            pr_url: None,
            at,
        })
        .await
        .unwrap();
}

store_matrix!(status_lists_nudging_since_the_rearm_point, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let a = env.agent(PA).await;
    let p = project_of(&a);
    let task = task_in(&a, TaskStatus::Claimed);
    insert(&env.store, &task).await;
    let claimed = T0 - Duration::minutes(90);
    env.store
        .append_task_event(&TaskEvent {
            id: uuid::Uuid::now_v7(),
            task_id: task.id,
            at: claimed,
            actor: Actor::Agent(a.agent.id, a.session.id),
            kind: TaskEventKind::Claimed,
            note: None,
            payload: None,
        })
        .await
        .unwrap();
    // A nudge before the claim does not count; two after it do.
    nudge(&env.store, &a, task.id, claimed - Duration::minutes(5)).await;
    nudge(&env.store, &a, task.id, T0 - Duration::minutes(45)).await;
    nudge(&env.store, &a, task.id, T0 - Duration::minutes(30)).await;

    // Off: nothing is listed.
    assert!(env.autonomy.status(p).await.unwrap().nudging.is_empty());
    env.set(SettingScope::Project(p), "work.autonomy", json!("resume"))
        .await;
    let s = env.autonomy.status(p).await.unwrap();
    assert_eq!(s.nudging.len(), 1);
    let n = &s.nudging[0];
    assert_eq!((n.task.id, n.nudge, n.of), (task.id, 2, 3));
    // After nudge 2 the next waits gap(2) = 15 minutes.
    assert_eq!(n.next_at, Some(T0 - Duration::minutes(15)));
});

// ---------------------------------------------------------------- the subscription gate

use axle::service::autonomy::limits::GateVerdict;
use axle::store::{AccountKey, LimitReport, LimitSource, LimitWindow};

impl Env {
    /// Keeps `a`'s session live at the clock's time.
    async fn beat(&self, a: &Resolved) {
        self.store
            .touch_heartbeat(a.session.id, self.clock.now())
            .await
            .unwrap();
    }

    /// `a` reports `account`'s windows `(minutes, used %)`, resetting in 3 h and 3 days.
    async fn reading(&self, a: &Resolved, account: &str, windows: &[(i64, f64)]) {
        let now = self.clock.now();
        self.store
            .record_account_limits(&LimitReport {
                account_name: None,
                key: AccountKey {
                    host: a.agent.host.clone(),
                    harness: a.agent.harness.clone(),
                    account_ref: account.into(),
                },
                source: LimitSource::ClaudeStatusline,
                plan: None,
                session: a.session.id,
                observed_at: now,
                received_at: now,
                windows: windows
                    .iter()
                    .map(|(minutes, used)| LimitWindow {
                        minutes: *minutes,
                        used_percent: *used,
                        resets_at: Some(
                            now + if *minutes == 300 {
                                Duration::hours(3)
                            } else {
                                Duration::days(3)
                            },
                        ),
                    })
                    .collect(),
            })
            .await
            .unwrap();
    }

    async fn verdict(&self, a: &Resolved) -> GateVerdict {
        let s = self.autonomy.status(project_of(a)).await.unwrap();
        s.sessions
            .into_iter()
            .find(|g| g.session == a.session.id)
            .unwrap_or_else(|| panic!("session {} not in the status", a.session.id))
            .verdict
    }
}

async fn subscription(env: &Env, a: &Resolved) {
    env.usage(
        a,
        &format!("u-{}", a.session.id),
        "m",
        Billing::Subscription,
        None,
        T0,
    )
    .await;
}

store_matrix!(
    status_shows_account_lines,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.agent(PA).await;
        subscription(&env, &a).await;
        env.reading(&a, "default", &[(300, 62.0), (10080, 81.0)])
            .await;
        let s = env.autonomy.status(project_of(&a)).await.unwrap();
        assert_eq!(s.accounts.len(), 1);
        let acct = &s.accounts[0];
        assert_eq!(acct.label, "Claude (mbp)");
        // Tuesday 12:00 UTC + 3 days is Friday 12:00.
        assert_eq!(
            acct.line,
            "Claude (mbp) 5h: 62% · week: 81% (resets Fri 12:00) — holding"
        );
        assert!(acct.verdict.holds());
        assert_eq!(acct.sessions, vec![a.session.id]);
        assert!(matches!(
            env.verdict(&a).await,
            GateVerdict::Hold(Hold::Limit { .. })
        ));
        // Under the limit: ok.
        env.clock.advance(Duration::minutes(1));
        env.beat(&a).await;
        env.reading(&a, "default", &[(300, 62.0), (10080, 40.0)])
            .await;
        let s = env.autonomy.status(project_of(&a)).await.unwrap();
        assert_eq!(s.accounts[0].line, "Claude (mbp) 5h: 62% · week: 40% — ok");
        assert_eq!(env.verdict(&a).await, GateVerdict::Ok);
    }
);

store_matrix!(
    one_account_holds_two_projects,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.agent(PA).await;
        let b = env.agent(PB).await;
        subscription(&env, &a).await;
        subscription(&env, &b).await;
        // Only A's session reported; B's resolves to the one account seen on its host.
        env.reading(&a, "default", &[(300, 10.0), (10080, 85.0)])
            .await;
        for s in [&a, &b] {
            assert!(
                matches!(env.verdict(s).await, GateVerdict::Hold(Hold::Limit { .. })),
                "{}",
                s.session.id
            );
        }
    }
);

store_matrix!(
    per_project_limit_percent,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.agent(PA).await;
        let b = env.agent(PB).await;
        subscription(&env, &a).await;
        subscription(&env, &b).await;
        env.set(
            SettingScope::Project(project_of(&b)),
            "work.autonomy_limit_percent",
            json!(90),
        )
        .await;
        env.reading(&a, "default", &[(300, 85.0), (10080, 20.0)])
            .await;
        assert!(env.verdict(&a).await.holds());
        assert_eq!(env.verdict(&b).await, GateVerdict::Ok);
    }
);

store_matrix!(stale_reading_holds_after_15_minutes, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let a = env.agent(PA).await;
    subscription(&env, &a).await;
    env.reading(&a, "default", &[(300, 10.0), (10080, 10.0)])
        .await;
    env.clock.advance(Duration::minutes(15));
    env.beat(&a).await;
    assert_eq!(env.verdict(&a).await, GateVerdict::Ok);
    env.clock.advance(Duration::minutes(1));
    env.beat(&a).await;
    let v = env.verdict(&a).await;
    assert_eq!(
        v,
        GateVerdict::Hold(Hold::NoReading {
            label: "Claude (mbp)".into(),
            age: Some(Duration::minutes(16)),
        })
    );
    let GateVerdict::Hold(h) = v else {
        unreachable!()
    };
    assert_eq!(
        h.text(),
        "Claude (mbp): no limit reading for 16 minutes — holding"
    );
});

store_matrix!(
    unknown_billing_without_reading_is_not_a_target,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.agent(PA).await;
        assert_eq!(
            env.verdict(&a).await,
            GateVerdict::Hold(Hold::UnknownBilling {
                agent: format!("{PA}/mbp/claude-code"),
            })
        );
        // A subscription session with no reading holds on "no limit reading".
        subscription(&env, &a).await;
        assert_eq!(
            env.verdict(&a).await,
            GateVerdict::Hold(Hold::NoReading {
                label: "Claude (mbp)".into(),
                age: None,
            })
        );
        // Unknown billing with a usable reading is gated like a subscription.
        let b = env.agent(PB).await;
        env.usage(&b, "unk", "m", Billing::Unknown, None, T0).await;
        env.reading(&b, "default", &[(300, 5.0), (10080, 5.0)])
            .await;
        assert_eq!(env.verdict(&b).await, GateVerdict::Ok);
    }
);

store_matrix!(
    api_session_uses_api_budget_only,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.agent(PA).await;
        env.usage(&a, "api-1", "m", Billing::Api, Some(USD / 2), T0)
            .await;
        // Its account is over the limit, but an API-key session is not on a subscription.
        env.reading(&a, "default", &[(300, 95.0), (10080, 95.0)])
            .await;
        assert_eq!(env.verdict(&a).await, GateVerdict::Ok);
        env.set(
            SettingScope::Project(project_of(&a)),
            "work.autonomy_daily_budget",
            json!(1),
        )
        .await;
        env.usage(&a, "api-2", "m", Billing::Api, Some(USD / 2), T0)
            .await;
        assert_eq!(
            env.verdict(&a).await,
            GateVerdict::Hold(Hold::ApiBudget {
                spent: USD as f64,
                limit: USD as f64,
            })
        );
    }
);

store_matrix!(
    ambiguous_account_holds,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let one = env.agent(PB).await;
        let two = env.agent(PB).await;
        env.reading(&one, "aaaaaaaaaaaaaaaa", &[(300, 1.0), (10080, 1.0)])
            .await;
        env.reading(&two, "bbbbbbbbbbbbbbbb", &[(300, 1.0), (10080, 1.0)])
            .await;
        let a = env.agent(PA).await;
        subscription(&env, &a).await;
        assert_eq!(
            env.verdict(&a).await,
            GateVerdict::Hold(Hold::AmbiguousAccount {
                harness: "Claude".into(),
                host: "mbp".into(),
                count: 2,
            })
        );
        // Once it reports its own (a newer reading), that one is used.
        env.clock.advance(Duration::minutes(1));
        env.beat(&a).await;
        env.reading(&a, "bbbbbbbbbbbbbbbb", &[(300, 1.0), (10080, 1.0)])
            .await;
        assert_eq!(env.verdict(&a).await, GateVerdict::Ok);
    }
);

store_matrix!(shared_account_keeps_each_session_bound, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let a = env.agent(PA).await;
    let b = env.agent(PA).await;
    let other = env.agent(PB).await;
    subscription(&env, &a).await;
    subscription(&env, &b).await;
    // Another account is seen on the same machine, so "the only account here" cannot help.
    env.reading(&other, "cccccccccccccccc", &[(300, 1.0), (10080, 1.0)])
        .await;
    env.reading(&a, "aaaaaaaaaaaaaaaa", &[(300, 1.0), (10080, 1.0)])
        .await;
    // B refreshes the same account a minute later.
    env.clock.advance(Duration::minutes(1));
    env.beat(&a).await;
    env.beat(&b).await;
    env.reading(&b, "aaaaaaaaaaaaaaaa", &[(300, 2.0), (10080, 2.0)])
        .await;
    assert_eq!(env.verdict(&a).await, GateVerdict::Ok);
    assert_eq!(env.verdict(&b).await, GateVerdict::Ok);
});

store_matrix!(
    rollout_and_app_server_readings_are_one_account,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let rollout = env.agent(PA).await;
        let app = env.agent(PA).await;
        subscription(&env, &rollout).await;
        subscription(&env, &app).await;
        // The rollout-only session read its login under the limit, as `default`.
        env.reading(&rollout, "default", &[(300, 10.0), (10080, 10.0)])
            .await;
        // A minute later the app-server poll of another session names the same login, over it.
        env.clock.advance(Duration::minutes(1));
        env.beat(&rollout).await;
        env.beat(&app).await;
        env.reading(&app, "3f9a3f9a3f9a3f9a", &[(300, 10.0), (10080, 85.0)])
            .await;
        for s in [&rollout, &app] {
            assert!(
                matches!(env.verdict(s).await, GateVerdict::Hold(Hold::Limit { .. })),
                "{}",
                s.session.id
            );
        }
        let s = env.autonomy.status(project_of(&rollout)).await.unwrap();
        assert_eq!(s.accounts.len(), 1, "{:?}", s.accounts);
    }
);

// ---------------------------------------------------------------- the target check

use axle::domain::{TurnState, WakeChannel};
use axle::store::DelegationDispatch;

impl Env {
    async fn agent_on(&self, project: &str, host: &str) -> Resolved {
        IdentityService::resolve(
            &*self.store,
            &*self.clock,
            IdentityInput {
                project_key: Some(project.into()),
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

    async fn turn(&self, a: &Resolved, state: TurnState) {
        self.store
            .report_turn(
                a.session.id,
                Some(state),
                Some(WakeChannel::ClaudeSocket),
                self.clock.now(),
            )
            .await
            .unwrap();
    }

    async fn target(&self, a: &Resolved) -> GateVerdict {
        let s = self.autonomy.status(project_of(a)).await.unwrap();
        s.sessions
            .into_iter()
            .find(|g| g.session == a.session.id)
            .unwrap()
            .target
    }
}

store_matrix!(busy_by_host_counts_live_busy_only, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let busy = env.agent_on(PA, "mbp").await;
    let also = env.agent_on(PB, "mbp").await;
    let idle = env.agent_on(PA, "mbp").await;
    let gone = env.agent_on(PA, "mbp").await;
    let elsewhere = env.agent_on(PA, "studio").await;
    for a in [&busy, &also, &gone, &elsewhere] {
        env.turn(a, TurnState::Busy).await;
    }
    env.turn(&idle, TurnState::Idle).await;
    // `gone` stopped heartbeating.
    env.clock.advance(Duration::minutes(5));
    for a in [&busy, &also, &idle, &elsewhere] {
        env.beat(a).await;
    }
    let counts = env.autonomy.busy_by_host(env.clock.now()).await.unwrap();
    assert_eq!(counts.get("mbp"), Some(&2));
    assert_eq!(counts.get("studio"), Some(&1));
});

store_matrix!(targetable_checks_host_then_spend_gate, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let me = env.agent_on(PA, "mbp").await;
    subscription(&env, &me).await;
    env.reading(&me, "default", &[(300, 10.0), (10080, 10.0)])
        .await;
    env.turn(&me, TurnState::Idle).await;
    assert_eq!(env.target(&me).await, GateVerdict::Ok);
    // Three sessions busy on the same machine, in any project: at the limit (3).
    let mut others = Vec::new();
    for p in [PA, PB, PB] {
        let o = env.agent_on(p, "mbp").await;
        env.turn(&o, TurnState::Busy).await;
        others.push(o);
    }
    assert_eq!(
        env.target(&me).await,
        GateVerdict::Hold(Hold::HostBusy {
            host: "mbp".into(),
            busy: 3,
            limit: 3,
        })
    );
    // The spend gate alone still reads ok.
    assert_eq!(env.verdict(&me).await, GateVerdict::Ok);
    // A higher limit lets it through, until the spend gate holds.
    env.set(
        SettingScope::Project(project_of(&me)),
        "work.max_parallel_builds",
        json!(4),
    )
    .await;
    assert_eq!(env.target(&me).await, GateVerdict::Ok);
    env.reading(&me, "default", &[(300, 95.0), (10080, 10.0)])
        .await;
    env.clock.advance(Duration::seconds(1));
    env.beat(&me).await;
    for o in &others {
        env.beat(o).await;
    }
    env.reading(&me, "default", &[(300, 95.0), (10080, 10.0)])
        .await;
    assert!(matches!(
        env.target(&me).await,
        GateVerdict::Hold(Hold::Limit { .. })
    ));
});

store_matrix!(
    open_subagent_holds_the_session,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let me = env.agent_on(PA, "mbp").await;
        subscription(&env, &me).await;
        env.reading(&me, "default", &[(300, 10.0), (10080, 10.0)])
            .await;
        env.turn(&me, TurnState::Idle).await;
        // At a build cap of 1, the one open subagent fills it.
        env.set(
            SettingScope::Project(project_of(&me)),
            "work.max_parallel_builds",
            json!(1),
        )
        .await;
        env.store
            .record_delegation(&DelegationDispatch {
                session: me.session.id,
                agent: me.agent.id,
                project: Some(project_of(&me)),
                call_id: Some("call-1"),
                description: "run the tests",
                brief: "…",
                model: None,
                subagent_type: Some("general-purpose"),
                isolation: None,
                task_hints: &[],
                launch: None,
                now: env.clock.now(),
            })
            .await
            .unwrap();
        assert_eq!(
            env.target(&me).await,
            GateVerdict::Hold(Hold::SubagentWorking)
        );
    }
);
