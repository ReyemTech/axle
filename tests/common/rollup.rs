//! The rollup equivalence harness: `rollup_matches_raw!(store, filters)` checks that every
//! `UsageGroup` under every filter reads the same through the rollup (`usage_summary`) as from
//! the raw rows (`usage_summary_raw`): counts exactly, sums to 1e-6 (relative, or absolute
//! near zero). [`Scenario`] seeds a varied usage history through the store's own writers.
#![allow(dead_code)]

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::domain::{Billing, Eligibility, SessionId, Task, TokenId};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, ClaimOutcome, Completion, NewTask, TaskService};
use axle::store::{
    NewUsage, Priced, Pricer, Store, TaskScope, UsageBatch, UsageCounts, UsageFilter, UsageGroup,
    UsageRow, UsageWritten,
};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

/// The scenario's first hour.
pub const T0: OffsetDateTime = datetime!(2026-11-27 9:00 UTC);
pub const PROJECT: &str = "github.com/reyemtech/axle";
pub const OTHER: &str = "github.com/reyemtech/other";

pub const GROUPS: [UsageGroup; 10] = [
    UsageGroup::Total,
    UsageGroup::Project,
    UsageGroup::Task,
    UsageGroup::Agent,
    UsageGroup::Harness,
    UsageGroup::Host,
    UsageGroup::Account,
    UsageGroup::Model,
    UsageGroup::Day,
    UsageGroup::Hour,
];

#[allow(unused_macros)]
macro_rules! rollup_matches_raw {
    ($store:expr, $filters:expr) => {
        $crate::common::rollup::assert_rollup_matches_raw(&*$store, &$filters, "").await
    };
    ($store:expr, $filters:expr, $ctx:expr) => {
        $crate::common::rollup::assert_rollup_matches_raw(&*$store, &$filters, $ctx).await
    };
}

fn close(a: f64, b: f64) -> bool {
    let d = (a - b).abs();
    d <= 1e-6 || d <= 1e-6 * a.abs().max(b.abs())
}

/// `got` and `want` hold the same keys with equal counts and close sums.
pub fn assert_rows_match(mut got: Vec<UsageRow>, mut want: Vec<UsageRow>, ctx: &str) {
    got.sort_by(|a, b| a.key.cmp(&b.key));
    want.sort_by(|a, b| a.key.cmp(&b.key));
    let keys = |rows: &[UsageRow]| rows.iter().map(|r| r.key.clone()).collect::<Vec<_>>();
    assert_eq!(keys(&got), keys(&want), "{ctx}: the keys differ");
    for (g, w) in got.iter().zip(&want) {
        let same = g.requests == w.requests
            && g.sessions == w.sessions
            && g.unpriced == w.unpriced
            && g.estimated == w.estimated
            && close(g.input, w.input)
            && close(g.output, w.output)
            && close(g.cache_write, w.cache_write)
            && close(g.cache_read, w.cache_read)
            && close(g.cost_micros, w.cost_micros)
            && close(g.estimated_cost_micros, w.estimated_cost_micros);
        assert!(same, "{ctx}: key {:?}\n rollup {g:?}\n raw    {w:?}", g.key);
    }
}

/// Every group under every filter: the rollup read equals the raw read.
pub async fn assert_rollup_matches_raw(store: &dyn Store, filters: &[UsageFilter], ctx: &str) {
    for (i, f) in filters.iter().enumerate() {
        for g in GROUPS {
            let got = store.usage_summary(f, g).await.unwrap();
            let want = store.usage_summary_raw(f, g).await.unwrap();
            assert_rows_match(got, want, &format!("{ctx} filter #{i} {f:?} group {g:?}"));
        }
    }
}

/// Prices every model but `free-*` (left unpriced), from the counts.
pub struct TestPricer;

impl Pricer for TestPricer {
    fn price(&self, model: &str, _: Option<&str>, c: &UsageCounts) -> Option<Priced> {
        (!model.starts_with("free")).then(|| Priced {
            cost_micros: c.input * 3 + c.output * 15 + c.cache_read / 10 + c.cache_write_5m,
            price_ref: format!("test#{model}"),
        })
    }
}

/// A tiny deterministic generator, so a failure replays.
pub struct Lcg(pub u64);

impl Lcg {
    pub fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }

    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// A usage history: sessions of four agents (one without a project), a session holding two
/// tasks (its records split) until one is done, one holding one, and one holding none.
pub struct Scenario {
    pub store: Arc<dyn Store>,
    pub clock: Arc<TestClock>,
    pub svc: Arc<TaskService>,
    /// Holds `child` and `loose` (split in two) until `loose` is done at T0 + 15h.
    pub a: Resolved,
    /// The same agent as `a`, holding nothing.
    pub a2: Resolved,
    /// Another project and harness, holding `b_task`.
    pub b: Resolved,
    /// No project.
    pub c: Resolved,
    pub parent: Task,
    pub child: Task,
    pub loose: Task,
    pub b_task: Task,
    /// Every record reported so far: (session index into `sessions()`, record).
    pub reported: Vec<(usize, NewUsage)>,
}

pub const MODELS: [&str; 4] = ["claude-opus-5-5", "claude-sonnet-5", "gpt-6", "free-local"];

impl Scenario {
    pub async fn new(store: Arc<dyn Store>) -> Self {
        let clock = Arc::new(TestClock::new(T0 - Duration::hours(1)));
        let svc = Arc::new(TaskService::new(
            store.clone(),
            clock.clone(),
            // Long enough that the claims outlive the scenario's clock jumps.
            Duration::days(3),
            Duration::days(3),
            Duration::seconds(90),
        ));
        let token = crate::common::token(&*store).await;
        let session = |project: Option<&str>, host: &str, harness: &str| {
            let (store, clock) = (store.clone(), clock.clone());
            let (project, host, harness) = (
                project.map(str::to_string),
                host.to_string(),
                harness.to_string(),
            );
            async move {
                IdentityService::resolve(
                    &*store,
                    &*clock,
                    IdentityInput {
                        project_key: project,
                        folder: None,
                        host,
                        harness,
                        session: SessionId::new(),
                        token,
                    },
                )
                .await
                .unwrap()
            }
        };
        let a = session(Some(PROJECT), "mac", "claude-code").await;
        let a2 = session(Some(PROJECT), "mac", "claude-code").await;
        let b = session(Some(OTHER), "linux", "codex").await;
        let c = session(None, "ci", "opencode").await;
        let task = |by: &Resolved, parent: Option<&Task>, title: &str| {
            let svc = svc.clone();
            let new = NewTask {
                project_id: parent
                    .map(|p| p.project_id)
                    .unwrap_or_else(|| by.project.as_ref().expect("a project").id),
                parent_id: parent.map(|p| p.id),
                title: title.into(),
                eligibility: Eligibility::default(),
                ..NewTask::default()
            };
            let by = by.clone();
            async move { svc.create(Caller::Agent(&by), new).await.unwrap() }
        };
        let parent = task(&a, None, "parent").await;
        let child = task(&a, Some(&parent), "child").await;
        let loose = task(&a, None, "loose").await;
        let b_task = task(&b, None, "b task").await;
        for (who, t) in [(&a, &child), (&a, &loose), (&b, &b_task)] {
            match svc.claim(who, t.id).await.unwrap() {
                ClaimOutcome::Claimed(_) => {}
                other => panic!("expected Claimed, got {other:?}"),
            }
        }
        clock.advance(T0 + Duration::hours(15) - clock.now());
        svc.complete(&a, loose.id, Completion::default())
            .await
            .unwrap();
        clock.advance(T0 + Duration::hours(40) - clock.now());
        Scenario {
            store,
            clock,
            svc,
            a,
            a2,
            b,
            c,
            parent,
            child,
            loose,
            b_task,
            reported: Vec::new(),
        }
    }

    pub fn sessions(&self) -> [&Resolved; 4] {
        [&self.a, &self.a2, &self.b, &self.c]
    }

    pub fn token(&self) -> TokenId {
        self.a.session.token_id
    }

    /// Reports `records` as session `who` (an index into `sessions()`).
    pub async fn report(&mut self, who: usize, records: &[NewUsage]) -> UsageWritten {
        let r = self.sessions()[who].clone();
        let batch = UsageBatch {
            session: r.session.id,
            agent: &r.agent,
            token: r.session.token_id,
            parser: "test/1",
            harness_session_id: None,
            records,
            now: self.clock.now(),
        };
        let w = self.store.insert_usage(&batch, &TestPricer).await.unwrap();
        self.reported
            .extend(records.iter().cloned().map(|rec| (who, rec)));
        w
    }

    /// `n` random records over the scenario's 30 hours, reported in small batches by random
    /// sessions: every model (one unpriced), every billing, varied counts.
    pub async fn random(&mut self, rng: &mut Lcg, n: usize, prefix: &str) {
        let mut i = 0;
        while i < n {
            let who = rng.below(4) as usize;
            let len = (1 + rng.below(4) as usize).min(n - i);
            let records: Vec<NewUsage> = (0..len)
                .map(|j| random_record(rng, &format!("{prefix}-{}", i + j)))
                .collect();
            self.report(who, &records).await;
            i += len;
        }
    }

    /// The filters to compare under: open and closed ranges, aligned and not, and every
    /// filter on its own and combined.
    pub fn filters(&self) -> Vec<UsageFilter> {
        let at = |m: i64| Some(T0 + Duration::minutes(m));
        let pa = self.a.project.as_ref().map(|p| p.id);
        let ranges = [
            (None, None),
            (at(90), at(20 * 60 + 15)),
            (at(60), at(25 * 60)),
            (at(61), None),
            (None, at(14 * 60 + 59)),
            (at(130), at(170)),
            (at(300), at(300)),
        ];
        let mut out: Vec<UsageFilter> = ranges
            .iter()
            .map(|(from, to)| UsageFilter {
                from: *from,
                to: *to,
                ..UsageFilter::default()
            })
            .collect();
        let (from, to) = (at(95), at(26 * 60 + 40));
        let base = UsageFilter {
            from,
            to,
            ..UsageFilter::default()
        };
        out.extend([
            UsageFilter {
                project: pa,
                ..base.clone()
            },
            UsageFilter {
                agents: vec![self.a.agent.id, self.c.agent.id],
                ..base.clone()
            },
            UsageFilter {
                harnesses: vec!["codex".into(), "opencode".into()],
                ..base.clone()
            },
            UsageFilter {
                hosts: vec!["mac".into()],
                ..base.clone()
            },
            UsageFilter {
                model: Some("free-local".into()),
                ..base.clone()
            },
            UsageFilter {
                billing: Some(Billing::Api),
                ..base.clone()
            },
            UsageFilter {
                task: Some(TaskScope::NoTask),
                ..base.clone()
            },
            UsageFilter {
                task: Some(TaskScope::Task {
                    id: self.loose.id,
                    subtasks: false,
                }),
                ..base.clone()
            },
            UsageFilter {
                task: Some(TaskScope::Task {
                    id: self.parent.id,
                    subtasks: true,
                }),
                ..base.clone()
            },
            UsageFilter {
                project: pa,
                billing: Some(Billing::Subscription),
                model: Some("claude-opus-5-5".into()),
                hosts: vec!["mac".into()],
                ..UsageFilter::default()
            },
            UsageFilter {
                agents: vec![self.a.agent.id],
                task: Some(TaskScope::Task {
                    id: self.child.id,
                    subtasks: false,
                }),
                from: at(30),
                ..UsageFilter::default()
            },
        ]);
        out
    }
}

/// A record at a random minute of the scenario's 30 hours.
pub fn random_record(rng: &mut Lcg, key: &str) -> NewUsage {
    let billing = [Billing::Subscription, Billing::Api, Billing::Unknown][rng.below(3) as usize];
    NewUsage {
        key: key.into(),
        model: MODELS[rng.below(MODELS.len() as u64) as usize].into(),
        counts: UsageCounts {
            input: 1 + rng.below(5_000) as i64,
            output: rng.below(2_000) as i64,
            cache_write_5m: rng.below(3) as i64 * 100,
            cache_write_1h: rng.below(2) as i64 * 50,
            cache_read: rng.below(20_000) as i64,
            reasoning: rng.below(100) as i64,
        },
        speed: None,
        billing,
        occurred_at: T0 + Duration::seconds(rng.below(30 * 3600) as i64),
        task: None,
    }
}
