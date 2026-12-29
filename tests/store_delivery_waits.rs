//! Delivery waits (`store::delivery_waits`): ready-to-merge stretches (opened by Ready,
//! broken by a push or red CI, ended by the merge, auto-merges left out, stale readings
//! ignored), plan approvals and blocks on the human followed from task events, the samples
//! the metrics read, and the migration's backfill, on both backends.

use crate::common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::domain::{
    Actor, DeliveryStage, ProjectId, SessionId, TaskEvent, TaskEventKind, TaskId, TaskStatus,
    WaitingOn,
};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{BlockInput, Caller, Completion, NewTask, TaskService};
use axle::store::{
    DeliveryWait, DeliveryWaitFilter, LeaseUpdate, ReadySeen, ReadyWaitWrite, Store,
    TransitionRequest, WaitKind, WaitOutcome,
};
use time::{Duration, OffsetDateTime, macros::datetime};

const T0: OffsetDateTime = datetime!(2026-11-01 12:00 UTC);

fn min(m: i64) -> OffsetDateTime {
    T0 + Duration::minutes(m)
}

struct Fixture {
    store: Arc<dyn Store>,
    clock: Arc<TestClock>,
    service: TaskService,
    owner: Resolved,
    project: ProjectId,
}

async fn fixture(store: &Arc<dyn Store>) -> Fixture {
    let clock = Arc::new(TestClock::new(T0));
    let owner = IdentityService::resolve(
        &**store,
        &*clock,
        IdentityInput {
            project_key: Some("github.com/o/r".into()),
            host: "waits".into(),
            harness: "codex".into(),
            session: SessionId::new(),
            token: common::token(&**store).await,
            folder: None,
        },
    )
    .await
    .unwrap();
    let project = owner.project.as_ref().unwrap().id;
    axle::service::delivery::DeliveryService::new(store.clone(), clock.clone())
        .set_stages(
            owner.project.as_ref().unwrap(),
            vec![DeliveryStage::InPr, DeliveryStage::Merged],
        )
        .await
        .unwrap();
    let service = TaskService::new(
        store.clone(),
        clock.clone(),
        Duration::days(14),
        Duration::days(14),
        Duration::seconds(90),
    );
    Fixture {
        store: store.clone(),
        clock,
        service,
        owner,
        project,
    }
}

impl Fixture {
    async fn task(&self, plan: bool) -> TaskId {
        self.service
            .create(
                Caller::Human,
                NewTask {
                    project_id: self.project,
                    title: "wait".into(),
                    requires_plan: Some(plan),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap()
            .id
    }

    /// A `delivering` task holding `o/r` PR `number`: claimed, linked and completed.
    async fn task_with_pr(&self, number: i64) -> TaskId {
        let task = self.task(false).await;
        axle::service::delivery::DeliveryService::new(self.store.clone(), self.clock.clone())
            .link_pr(
                Caller::Human,
                task,
                &format!("https://github.com/o/r/pull/{number}"),
            )
            .await
            .unwrap();
        self.claim(task).await;
        let done = self
            .service
            .complete(
                &self.owner,
                task,
                Completion {
                    summary: "done".into(),
                    ..Completion::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(done.status, TaskStatus::Delivering);
        task
    }

    async fn claim(&self, task: TaskId) {
        match self.service.claim(&self.owner, task).await.unwrap() {
            axle::service::tasks::ClaimOutcome::Claimed(_) => {}
            other => panic!("{other:?}"),
        }
    }

    async fn waits(&self, task: TaskId) -> Vec<DeliveryWait> {
        self.store.task_delivery_waits(task).await.unwrap()
    }

    async fn ready(&self, task: TaskId, at: OffsetDateTime, seen: ReadySeen<'_>) -> bool {
        self.store
            .record_ready_wait(&ReadyWaitWrite {
                task: Some(task),
                at,
                seen,
            })
            .await
            .unwrap()
    }

    async fn samples(&self, project: Option<ProjectId>) -> Vec<(WaitKind, i64)> {
        self.store
            .delivery_wait_samples(&DeliveryWaitFilter {
                project,
                since: T0 - Duration::days(1),
                until: T0 + Duration::days(30),
            })
            .await
            .unwrap()
            .iter()
            .map(|s| (s.kind, s.seconds()))
            .collect()
    }
}

fn shape(
    w: &DeliveryWait,
) -> (
    WaitKind,
    OffsetDateTime,
    Option<OffsetDateTime>,
    Option<WaitOutcome>,
) {
    (w.kind, w.started_at, w.ended_at, w.outcome)
}

const MERGED: ReadySeen<'static> = ReadySeen::Merged {
    repo: "o/r",
    number: 7,
};
const CLOSED: ReadySeen<'static> = ReadySeen::Closed {
    repo: "o/r",
    number: 7,
};

store_matrix!(ready_counts_the_last_unbroken_stretch, |store: Arc<
    dyn Store,
>| async move {
    let f = fixture(&store).await;
    let task = f.task_with_pr(7).await;
    assert!(f.ready(task, min(0), ReadySeen::Ready).await);
    // Still Ready: the reading is noted, and a Not ready from before it is stale.
    assert!(f.ready(task, min(5), ReadySeen::Ready).await);
    assert!(
        !f.ready(task, min(5), ReadySeen::Ready).await,
        "nothing newer"
    );
    assert!(!f.ready(task, min(3), ReadySeen::NotReady).await, "stale");
    // A push: review pending, the stretch breaks with no sample.
    assert!(f.ready(task, min(10), ReadySeen::NotReady).await);
    assert!(
        !f.ready(task, min(12), ReadySeen::NotReady).await,
        "nothing open"
    );
    assert!(f.ready(task, min(30), ReadySeen::Ready).await);
    // A stale Ready from before the break changes nothing.
    assert!(!f.ready(task, min(8), ReadySeen::Ready).await);
    // Merged an hour and a half after the last Ready stretch began.
    assert!(f.ready(task, min(120), MERGED).await);
    let waits = f.waits(task).await;
    assert_eq!(
        waits.iter().map(shape).collect::<Vec<_>>(),
        [
            (
                WaitKind::ReadyToMerge,
                min(0),
                Some(min(10)),
                Some(WaitOutcome::Broken)
            ),
            (
                WaitKind::ReadyToMerge,
                min(30),
                Some(min(120)),
                Some(WaitOutcome::Answered)
            ),
        ]
    );
    assert_eq!(waits[1].repo.as_deref(), Some("o/r"));
    assert_eq!(waits[1].number, Some(7));
    assert_eq!(f.samples(None).await, [(WaitKind::ReadyToMerge, 90 * 60)]);
    assert_eq!(f.samples(Some(f.project)).await.len(), 1);
    assert!(
        f.samples(Some(ProjectId::new())).await.is_empty(),
        "another project's waits are not read"
    );
});

store_matrix!(
    ready_stale_and_late_readings,
    |store: Arc<dyn Store>| async move {
        let f = fixture(&store).await;
        let task = f.task_with_pr(7).await;
        assert!(f.ready(task, min(10), ReadySeen::Ready).await);
        // A Not ready read before the stretch began is stale.
        assert!(!f.ready(task, min(5), ReadySeen::NotReady).await);
        // A merge read late ends it at the merge's own time, never before it began.
        assert!(f.ready(task, min(2), MERGED).await);
        let waits = f.waits(task).await;
        assert_eq!(waits.len(), 1);
        assert_eq!(waits[0].ended_at, Some(min(10)));
        assert_eq!(waits[0].outcome, Some(WaitOutcome::Answered));
        // A merge with nothing open writes nothing; a closed PR drops an open stretch.
        assert!(!f.ready(task, min(26), MERGED).await);
        assert!(f.ready(task, min(30), ReadySeen::Ready).await);
        assert!(f.ready(task, min(40), CLOSED).await);
        let waits = f.waits(task).await;
        assert_eq!(waits[1].outcome, Some(WaitOutcome::Dropped));
        assert_eq!(f.samples(None).await, [(WaitKind::ReadyToMerge, 0)]);
    }
);

store_matrix!(
    auto_merged_ready_is_no_sample,
    |store: Arc<dyn Store>| async move {
        let f = fixture(&store).await;
        let task = f.task_with_pr(7).await;
        assert!(f.ready(task, min(0), ReadySeen::Ready).await);
        store
            .append_task_event(&TaskEvent {
                id: uuid::Uuid::now_v7(),
                task_id: task,
                at: min(5),
                actor: Actor::Human,
                kind: TaskEventKind::AutoMerged,
                note: None,
                payload: Some(serde_json::json!({ "numbers": [7] })),
            })
            .await
            .unwrap();
        assert!(f.ready(task, min(6), MERGED).await);
        let waits = f.waits(task).await;
        assert_eq!(waits[0].outcome, Some(WaitOutcome::AutoMerged));
        assert!(f.samples(None).await.is_empty());
    }
);

store_matrix!(plan_approval_follows_the_plan_gate, |store: Arc<
    dyn Store,
>| async move {
    let f = fixture(&store).await;
    let task = f.task(true).await;
    f.claim(task).await;
    let (_, plan) = f
        .service
        .propose_plan(&f.owner, task, "The plan".into(), None)
        .await
        .unwrap();
    let open = f.waits(task).await;
    assert_eq!(
        open.iter().map(shape).collect::<Vec<_>>(),
        [(WaitKind::PlanApproval, T0, None, None)]
    );
    f.clock.advance(Duration::minutes(40));
    f.service
        .request_plan_changes(task, plan.id, "Smaller, please")
        .await
        .unwrap();
    f.clock.advance(Duration::minutes(20));
    let (_, plan) = f
        .service
        .propose_plan(&f.owner, task, "A smaller plan".into(), None)
        .await
        .unwrap();
    f.clock.advance(Duration::minutes(15));
    f.service.approve_plan(task, plan.id).await.unwrap();
    let waits = f.waits(task).await;
    assert_eq!(
        waits.iter().map(shape).collect::<Vec<_>>(),
        [
            (
                WaitKind::PlanApproval,
                T0,
                Some(min(40)),
                Some(WaitOutcome::Answered)
            ),
            (
                WaitKind::PlanApproval,
                min(60),
                Some(min(75)),
                Some(WaitOutcome::Answered)
            ),
        ]
    );
    assert_eq!(
        f.samples(None).await,
        [
            (WaitKind::PlanApproval, 40 * 60),
            (WaitKind::PlanApproval, 15 * 60)
        ]
    );
});

store_matrix!(plan_cancelled_unanswered_is_dropped, |store: Arc<
    dyn Store,
>| async move {
    let f = fixture(&store).await;
    let task = f.task(true).await;
    f.claim(task).await;
    f.service
        .propose_plan(&f.owner, task, "The plan".into(), None)
        .await
        .unwrap();
    f.clock.advance(Duration::minutes(10));
    f.service.cancel(Caller::Human, task).await.unwrap();
    let waits = f.waits(task).await;
    assert_eq!(waits.len(), 1);
    assert_eq!(waits[0].outcome, Some(WaitOutcome::Dropped));
    assert!(f.samples(None).await.is_empty());
});

store_matrix!(blocked_on_you_until_unblocked_or_moved, |store: Arc<
    dyn Store,
>| async move {
    let f = fixture(&store).await;
    let block = |waiting_on: Option<WaitingOn>, reason: Option<&str>| BlockInput {
        ask: None,
        options: None,
        reason: reason.map(str::to_string),
        waiting_on,
        ..BlockInput::default()
    };
    // Blocked on the human, then resumed by its owner.
    let a = f.task(false).await;
    f.claim(a).await;
    f.service
        .block_with(
            &f.owner,
            a,
            block(Some(WaitingOn::Human), Some("Which colour?")),
        )
        .await
        .unwrap();
    // An update that keeps the wait keeps the episode.
    f.clock.advance(Duration::minutes(5));
    f.service
        .block_with(&f.owner, a, block(None, Some("Which colour, red or blue?")))
        .await
        .unwrap();
    f.clock.advance(Duration::minutes(25));
    f.claim(a).await;
    // Blocked on something else: no episode. Then the wait moves to the human, then away.
    let b = f.task(false).await;
    f.claim(b).await;
    f.service
        .block_with(
            &f.owner,
            b,
            block(Some(WaitingOn::External("vendor".into())), Some("Vendor")),
        )
        .await
        .unwrap();
    assert!(f.waits(b).await.is_empty());
    f.clock.advance(Duration::minutes(10));
    f.service
        .block_with(&f.owner, b, block(Some(WaitingOn::Human), None))
        .await
        .unwrap();
    f.clock.advance(Duration::minutes(10));
    f.service
        .block_with(
            &f.owner,
            b,
            block(Some(WaitingOn::External("vendor".into())), None),
        )
        .await
        .unwrap();
    assert_eq!(
        f.waits(a).await.iter().map(shape).collect::<Vec<_>>(),
        [(
            WaitKind::BlockedOnYou,
            T0,
            Some(min(30)),
            Some(WaitOutcome::Answered)
        )]
    );
    assert_eq!(
        f.waits(b).await.iter().map(shape).collect::<Vec<_>>(),
        [(
            WaitKind::BlockedOnYou,
            min(40),
            Some(min(50)),
            Some(WaitOutcome::Answered)
        )]
    );
    let mut samples = f.samples(None).await;
    samples.sort();
    assert_eq!(
        samples,
        [
            (WaitKind::BlockedOnYou, 10 * 60),
            (WaitKind::BlockedOnYou, 30 * 60)
        ]
    );
});

/// The migration's backfill: plan submissions answered by the next plan event, blocks on
/// the human ended by the next event that leaves them, and the ones still standing open.
/// The database is migrated to just before the delivery waits, seeded, then migrated the
/// rest of the way.
mod backfill {
    use super::*;
    use common::RawDb;
    use common::bench::{Seeder, Sizes, id_of};

    const BEFORE: i64 = 202612142057;

    struct MigrationsUpTo(std::path::PathBuf);

    impl MigrationsUpTo {
        fn new(backend: &str, last: i64) -> Self {
            let dir = std::env::temp_dir().join(format!("axl-mig-{}", uuid::Uuid::now_v7()));
            std::fs::create_dir_all(&dir).unwrap();
            let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("migrations")
                .join(backend);
            for entry in std::fs::read_dir(&src).unwrap() {
                let name = entry.unwrap().file_name().into_string().unwrap();
                let version: i64 = name.split('_').next().unwrap().parse().unwrap();
                if version <= last {
                    std::fs::copy(src.join(&name), dir.join(&name)).unwrap();
                }
            }
            Self(dir)
        }
    }

    impl Drop for MigrationsUpTo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Events far after the seeder's, so only these follow each start.
    fn at(minute: u32) -> String {
        format!(
            "2027-06-01T{:02}:{:02}:00.000000Z",
            10 + minute / 60,
            minute % 60
        )
    }

    fn task(n: i64) -> uuid::Uuid {
        id_of(20, n)
    }

    async fn seed(raw: RawDb) {
        let token = axle::domain::TokenId::new();
        raw.execute_raw(&format!(
            "INSERT INTO tokens (id, label, hash, created_at)
             VALUES ('{token}', 'bench', 'hash-{token}', '2026-01-01T00:00:00.000000Z')"
        ))
        .await
        .unwrap();
        let s = Seeder::new(raw.clone(), token, Sizes::at(0.004)).await;
        s.base().await;
        s.tasks().await;
        let (scope, json) = if raw.is_sqlite() {
            let id = raw
                .text("SELECT id FROM scopes WHERE name = 'default'")
                .await;
            (format!("'{id}'"), "")
        } else {
            ("axl_current_scope()".to_string(), "::jsonb")
        };
        let human = r#"{"waiting_on": {"human": true}}"#;
        let external = r#"{"waiting_on": {"external": "vendor"}}"#;
        let reason_only = r#"{"unblock": "an answer"}"#;
        // (task, kind, minute, payload)
        let events: &[(i64, &str, u32, Option<&str>)] = &[
            // 0: submitted, changes requested after 60 min; resubmitted, approved after 30.
            (0, "plan_submitted", 0, None),
            (0, "plan_changes_requested", 60, None),
            (0, "plan_submitted", 120, None),
            (0, "plan_approved", 150, None),
            // 1: blocked on you, an update keeping the wait, unblocked after 120 min; then
            //    blocked on a vendor (no episode).
            (1, "blocked", 0, Some(human)),
            (1, "block_updated", 30, Some(reason_only)),
            (1, "unblocked", 120, None),
            (1, "blocked", 180, Some(external)),
            // 2: blocked on you, still blocked.
            (2, "blocked", 0, Some(human)),
            // 3: submitted, then cancelled: no sample.
            (3, "plan_submitted", 0, None),
            (3, "cancelled", 60, None),
            // 4: submitted, still waiting.
            (4, "plan_submitted", 0, None),
            // 5: blocked on you, the wait moved to a vendor after 45 min.
            (5, "blocked", 0, Some(human)),
            (5, "block_updated", 45, Some(external)),
        ];
        for (n, kind, minute, payload) in events {
            let payload = payload.map_or("NULL".to_string(), |p| format!("'{p}'{json}"));
            raw.execute_raw(&format!(
                "INSERT INTO task_events (scope_id, id, task_id, kind, payload, created_at)
                 VALUES ({scope}, '{}', '{}', '{kind}', {payload}, '{}')",
                uuid::Uuid::now_v7(),
                task(*n),
                at(*minute)
            ))
            .await
            .unwrap();
        }
        for (n, status, plan, waiting) in [
            (2, "blocked", "none", "'human'"),
            (4, "claimed", "submitted", "NULL"),
        ] {
            raw.execute_raw(&format!(
                "UPDATE tasks SET status = '{status}', plan_state = '{plan}',
                        waiting_kind = {waiting}
                  WHERE id = '{}'",
                task(n)
            ))
            .await
            .unwrap();
        }
    }

    fn ts(minute: u32) -> OffsetDateTime {
        OffsetDateTime::parse(&at(minute), &time::format_description::well_known::Rfc3339).unwrap()
    }

    async fn check(store: Arc<dyn Store>) {
        let waits = |n: i64| {
            let store = store.clone();
            async move {
                store
                    .task_delivery_waits(TaskId::from(task(n)))
                    .await
                    .unwrap()
                    .iter()
                    .map(shape)
                    .collect::<Vec<_>>()
            }
        };
        let done = |k, a, b| (k, ts(a), Some(ts(b)), Some(WaitOutcome::Answered));
        assert_eq!(
            waits(0).await,
            [
                done(WaitKind::PlanApproval, 0, 60),
                done(WaitKind::PlanApproval, 120, 150)
            ]
        );
        assert_eq!(waits(1).await, [done(WaitKind::BlockedOnYou, 0, 120)]);
        assert_eq!(
            waits(2).await,
            [(WaitKind::BlockedOnYou, ts(0), None, None)]
        );
        assert!(waits(3).await.is_empty());
        assert_eq!(
            waits(4).await,
            [(WaitKind::PlanApproval, ts(0), None, None)]
        );
        assert_eq!(waits(5).await, [done(WaitKind::BlockedOnYou, 0, 45)]);
        // The writer follows the backfilled open episode: an event on the task (the row
        // left as it was) neither opens a second one nor ends it.
        store
            .append_task_event(&TaskEvent {
                id: uuid::Uuid::now_v7(),
                task_id: TaskId::from(task(4)),
                at: ts(30),
                actor: Actor::Human,
                kind: TaskEventKind::Cancelled,
                note: None,
                payload: None,
            })
            .await
            .unwrap();
        assert_eq!(
            waits(4).await,
            [(WaitKind::PlanApproval, ts(0), None, None)]
        );
    }

    #[tokio::test]
    async fn sqlite() {
        let dir = MigrationsUpTo::new("sqlite", BEFORE);
        let file = common::sqlite_file();
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(file.path())
                    .create_if_missing(true)
                    .foreign_keys(true),
            )
            .await
            .unwrap();
        sqlx::migrate::Migrator::new(dir.0.as_path())
            .await
            .unwrap()
            .run(&pool)
            .await
            .unwrap();
        let raw = RawDb::Sqlite(pool.clone());
        seed(raw.clone()).await;
        let store: Arc<dyn Store> = Arc::new(
            axle::store::sqlite::SqliteStore::from_pool(pool.clone())
                .await
                .unwrap(),
        );
        check(store).await;
        raw.close().await;
    }

    #[cfg(feature = "pg-tests")]
    #[tokio::test]
    async fn postgres() {
        let schema = common::pg_bare_schema().await;
        let dir = MigrationsUpTo::new("postgres", BEFORE);
        let path = dir.0.clone();
        let outcome = common::catch_body({
            let options = schema.options();
            async move {
                let pool = sqlx::postgres::PgPoolOptions::new()
                    .max_connections(1)
                    .connect_with(options.clone())
                    .await
                    .unwrap();
                sqlx::migrate::Migrator::new(path.as_path())
                    .await
                    .unwrap()
                    .run(&pool)
                    .await
                    .unwrap();
                sqlx::query(
                    "SELECT set_config('axl.scope_id',
                        (SELECT id::text FROM scopes WHERE name = 'default'), false)",
                )
                .execute(&pool)
                .await
                .unwrap();
                let raw = RawDb::Postgres(pool.clone());
                seed(raw.clone()).await;
                let store: Arc<dyn Store> = Arc::new(
                    axle::store::postgres::PostgresStore::from_pool(pool.clone())
                        .await
                        .unwrap(),
                );
                check(store).await;
                pool.close().await;
            }
        })
        .await;
        drop(dir);
        schema.drop().await;
        common::resume(outcome);
    }
}

store_matrix!(unlinking_a_pr_drops_the_ready_stretch, |store: Arc<
    dyn Store,
>| async move {
    let f = fixture(&store).await;
    let task = f.task_with_pr(7).await;
    assert!(f.ready(task, min(0), ReadySeen::Ready).await);
    // The store refuses an unlink on a delivering task (a stretch is open only while it
    // delivers), so the unlink's event is written alone: the event is what drops it.
    store
        .append_task_event(&TaskEvent {
            id: uuid::Uuid::now_v7(),
            task_id: task,
            at: min(15),
            actor: Actor::Human,
            kind: TaskEventKind::PrUnlinked,
            note: None,
            payload: Some(serde_json::json!({ "number": 7 })),
        })
        .await
        .unwrap();
    assert_eq!(
        f.waits(task).await.iter().map(shape).collect::<Vec<_>>(),
        [(
            WaitKind::ReadyToMerge,
            T0,
            Some(min(15)),
            Some(WaitOutcome::Dropped)
        )]
    );
    assert!(f.samples(None).await.is_empty());
});

store_matrix!(cancelling_a_ready_task_breaks_its_stretch, |store: Arc<
    dyn Store,
>| async move {
    let f = fixture(&store).await;
    let task = f.task_with_pr(7).await;
    assert!(f.ready(task, min(0), ReadySeen::Ready).await);
    f.clock.advance(Duration::minutes(20));
    f.service.cancel(Caller::Human, task).await.unwrap();
    // The cancel ends the stretch with no sample, so a merge read later answers nothing.
    assert!(!f.ready(task, min(30), MERGED).await);
    assert!(
        !f.ready(task, min(31), ReadySeen::Ready).await,
        "not delivering"
    );
    assert_eq!(
        f.waits(task).await.iter().map(shape).collect::<Vec<_>>(),
        [(
            WaitKind::ReadyToMerge,
            T0,
            Some(min(20)),
            Some(WaitOutcome::Broken)
        )]
    );
    assert!(f.samples(None).await.is_empty());
});

store_matrix!(reopening_a_ready_task_breaks_its_stretch, |store: Arc<
    dyn Store,
>| async move {
    let f = fixture(&store).await;
    let task = f.task_with_pr(7).await;
    assert!(f.ready(task, min(0), ReadySeen::Ready).await);
    // The engine sends the task back to claimed (new review findings).
    let t = store.get_task(task).await.unwrap().unwrap();
    let back = store
        .transition_task(&TransitionRequest {
            end_live_run: false,
            task,
            from: vec![TaskStatus::Delivering],
            to: Some(TaskStatus::Claimed),
            owner: t.owner_session_id,
            lease: LeaseUpdate::Set(min(25)),
            clear_owner: false,
            now: min(10),
            token: None,
            event: TaskEvent {
                id: uuid::Uuid::now_v7(),
                task_id: task,
                at: min(10),
                actor: Actor::Human,
                kind: TaskEventKind::Reopened,
                note: None,
                payload: None,
            },
            plan_from: None,
            plan_to: None,
            message: None,
            latest_plan: None,
            archive_plans: false,
            block: None,
            unblock: None,
            lease_epoch: None,
            version: Some(t.version),
            sanctioned: None,
            plan_only: None,
        })
        .await
        .unwrap();
    assert!(back.is_some(), "reopened");
    assert!(
        !f.ready(task, min(12), ReadySeen::Ready).await,
        "not delivering"
    );
    // Merged while claimed: no sample.
    assert!(!f.ready(task, min(30), MERGED).await);
    assert_eq!(
        f.waits(task).await.iter().map(shape).collect::<Vec<_>>(),
        [(
            WaitKind::ReadyToMerge,
            T0,
            Some(min(10)),
            Some(WaitOutcome::Broken)
        )]
    );
    assert!(f.samples(None).await.is_empty());
});

store_matrix!(
    a_merge_on_a_task_not_delivering_is_no_sample,
    |store: Arc<dyn Store>| async move {
        // A Ready reading of a task that is not delivering opens nothing, so its merge answers
        // nothing either.
        let f = fixture(&store).await;
        let task = f.task(false).await;
        axle::service::delivery::DeliveryService::new(store.clone(), f.clock.clone())
            .link_pr(Caller::Human, task, "https://github.com/o/r/pull/7")
            .await
            .unwrap();
        assert!(
            !f.ready(task, min(0), ReadySeen::Ready).await,
            "not delivering"
        );
        assert!(!f.ready(task, min(5), MERGED).await);
        assert!(f.waits(task).await.is_empty());
    }
);

store_matrix!(
    a_merge_read_again_is_one_sample,
    |store: Arc<dyn Store>| async move {
        // The terminal write ran, then the PR row update failed, so the row is still open: a
        // reading opens a stretch again, and the merge is read and written a second time.
        let f = fixture(&store).await;
        let task = f.task_with_pr(7).await;
        assert!(f.ready(task, min(0), ReadySeen::Ready).await);
        assert!(f.ready(task, min(10), MERGED).await);
        assert!(f.ready(task, min(20), ReadySeen::Ready).await);
        assert!(f.ready(task, min(10), MERGED).await, "ends the new stretch");
        assert!(!f.ready(task, min(10), MERGED).await, "nothing left open");
        assert_eq!(
            f.waits(task).await.iter().map(shape).collect::<Vec<_>>(),
            [
                (
                    WaitKind::ReadyToMerge,
                    T0,
                    Some(min(10)),
                    Some(WaitOutcome::Answered)
                ),
                (
                    WaitKind::ReadyToMerge,
                    min(20),
                    Some(min(20)),
                    Some(WaitOutcome::Broken)
                ),
            ]
        );
        assert_eq!(f.samples(None).await, [(WaitKind::ReadyToMerge, 10 * 60)]);
    }
);

store_matrix!(linking_a_pr_drops_the_ready_stretch, |store: Arc<
    dyn Store,
>| async move {
    // A PR joins a delivering stack that read Ready: the new PR is not judged yet, so the
    // stretch ends, and a merge of the older PR before the next reading answers nothing.
    let f = fixture(&store).await;
    let task = f.task_with_pr(7).await;
    assert!(f.ready(task, min(0), ReadySeen::Ready).await);
    f.clock.advance(Duration::minutes(15));
    axle::service::delivery::DeliveryService::new(store.clone(), f.clock.clone())
        .link_pr(Caller::Human, task, "https://github.com/o/r/pull/8")
        .await
        .unwrap();
    assert!(!f.ready(task, min(20), MERGED).await);
    assert_eq!(
        f.waits(task).await.iter().map(shape).collect::<Vec<_>>(),
        [(
            WaitKind::ReadyToMerge,
            T0,
            Some(min(15)),
            Some(WaitOutcome::Dropped)
        )]
    );
    assert!(f.samples(None).await.is_empty());
});
