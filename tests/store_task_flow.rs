//! The task-flow rollup (`RollupDomain::TaskFlow`): the process metrics' stage durations read
//! through it equal the raw read (`process_metrics_raw`) after the task writers (create,
//! claim, PR links, stage moves, done, cancel, reopen, force release, a project merge),
//! after full and partial rebuilds, after the migration's backfill, and under concurrent
//! writers and rebuilds.

#[macro_use]
mod common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::domain::{
    Actor, DeliveryStage, ProjectId, SessionId, TaskEvent, TaskEventKind, TaskStatus,
};
use axle::service::delivery::DeliveryService;
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, Completion, NewTask, TaskService};
use axle::store::rollup::RollupDomain;
use axle::store::{LeaseUpdate, ProcessMetricsFilter, Store, TaskFilter, TransitionRequest};
use common::RawDb;
use common::rollup::Lcg;
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

/// The scenario's start: a few minutes past an hour, so the stage ends spread over hours.
const T0: OffsetDateTime = datetime!(2026-11-27 9:07:13 UTC);
const GIT: &str = "github.com/acme/flow";
const LOCAL: &str = "local/mac/flow";
const FOLDER: &str = "0123456789abcdef";

/// Every stage of every filter reads the same through the rollup as from the raw rows.
async fn assert_flow_matches_raw(store: &dyn Store, filters: &[ProcessMetricsFilter], ctx: &str) {
    for f in filters {
        let got = store.process_metrics(f).await.unwrap().stages;
        let want = store.process_metrics_raw(f).await.unwrap().stages;
        assert_eq!(
            serde_json::to_value(&got).unwrap(),
            serde_json::to_value(&want).unwrap(),
            "{ctx}: {f:?}"
        );
    }
}

/// The rollup's non-zero cells as `cell_key n micros`, sorted.
async fn cells(raw: &RawDb) -> Vec<String> {
    raw.texts(
        "SELECT cell_key || ' ' || CAST(completed_n AS TEXT) || ' '
                || CAST(completed_micros AS TEXT)
           FROM task_flow_rollup WHERE completed_n <> 0 OR completed_micros <> 0
          ORDER BY cell_key",
    )
    .await
}

/// The fact rows, sorted.
async fn facts(raw: &RawDb) -> Vec<String> {
    raw.texts(
        "SELECT CAST(task_id AS TEXT) || ' ' || CAST(project_id AS TEXT) || ' '
                || CAST(created_at AS TEXT) || ' ' || COALESCE(CAST(claimed_at AS TEXT), '-')
                || ' ' || COALESCE(CAST(in_pr_at AS TEXT), '-') || ' '
                || COALESCE(CAST(merged_at AS TEXT), '-') || ' '
                || COALESCE(CAST(released_at AS TEXT), '-') || ' '
                || COALESCE(CAST(done_at AS TEXT), '-') || ' '
                || COALESCE(CAST(first_push_at AS TEXT), '-') || ' '
                || COALESCE(CAST(deployed_at AS TEXT), '-')
           FROM task_flow ORDER BY 1",
    )
    .await
}

struct Flow {
    store: Arc<dyn Store>,
    clock: Arc<TestClock>,
    tasks: TaskService,
    delivery: DeliveryService,
    /// An agent in the git project, and one in a local project (merged into it later).
    a: Resolved,
    b: Resolved,
}

impl Flow {
    async fn new(store: Arc<dyn Store>) -> Self {
        let clock = Arc::new(TestClock::new(T0));
        let token = common::token(&*store).await;
        let resolve = |key: &'static str, folder: Option<&'static str>| {
            let (store, clock) = (store.clone(), clock.clone());
            async move {
                IdentityService::resolve(
                    &*store,
                    &*clock,
                    IdentityInput {
                        project_key: Some(key.into()),
                        host: "flow".into(),
                        harness: "codex".into(),
                        session: SessionId::new(),
                        token,
                        folder: folder.map(str::to_string),
                    },
                )
                .await
                .unwrap()
            }
        };
        let a = resolve(GIT, None).await;
        let b = resolve(LOCAL, Some(FOLDER)).await;
        let tasks = TaskService::new(
            store.clone(),
            clock.clone(),
            Duration::days(14),
            Duration::days(14),
            Duration::seconds(90),
        );
        let delivery = DeliveryService::new(store.clone(), clock.clone());
        delivery
            .set_stages(
                a.project.as_ref().unwrap(),
                vec![
                    DeliveryStage::InPr,
                    DeliveryStage::Merged,
                    DeliveryStage::Released,
                ],
            )
            .await
            .unwrap();
        Flow {
            store,
            clock,
            tasks,
            delivery,
            a,
            b,
        }
    }

    fn pa(&self) -> ProjectId {
        self.a.project.as_ref().unwrap().id
    }

    fn pb(&self) -> ProjectId {
        self.b.project.as_ref().unwrap().id
    }

    fn tick(&self, rng: &mut Lcg) {
        self.clock
            .advance(Duration::seconds(60 + rng.below(3 * 3600) as i64));
    }

    /// `n` tasks, each through a random part of its flow: claimed, PR linked, completed
    /// (done, or delivering with a PR), moved through the delivery stages, cancelled.
    async fn random(&self, rng: &mut Lcg, n: usize) {
        for i in 0..n {
            let owner = if rng.below(3) == 0 { &self.b } else { &self.a };
            let project = owner.project.as_ref().unwrap().id;
            let task = self
                .tasks
                .create(
                    Caller::Human,
                    NewTask {
                        project_id: project,
                        title: format!("flow {i}"),
                        ..NewTask::default()
                    },
                )
                .await
                .unwrap();
            self.tick(rng);
            if rng.below(10) < 2 {
                if rng.below(2) == 0 {
                    self.tasks.cancel(Caller::Human, task.id).await.unwrap();
                }
                continue;
            }
            self.tasks.claim(owner, task.id).await.unwrap();
            self.tick(rng);
            // A local project has no repository to link a PR from.
            if rng.below(10) < 6 && project == self.pa() {
                self.delivery
                    .link_pr(
                        Caller::Human,
                        task.id,
                        &format!("https://github.com/acme/flow/pull/{}", 100 + i),
                    )
                    .await
                    .unwrap();
                self.tick(rng);
            }
            match rng.below(10) {
                0 => {
                    self.tasks.force_release(task.id).await.unwrap();
                    continue;
                }
                1 | 2 => continue,
                _ => {}
            }
            let done = self
                .tasks
                .complete(
                    owner,
                    task.id,
                    Completion {
                        summary: "done".into(),
                        ..Completion::default()
                    },
                )
                .await
                .unwrap();
            self.tick(rng);
            if done.status == TaskStatus::Delivering {
                for _ in 0..rng.below(3) {
                    if self.delivery.advance(task.id).await.is_err() {
                        break;
                    }
                    self.tick(rng);
                }
            }
        }
    }

    /// Reopens a `done` task (back to `claimed`, `done_at` cleared), as a review after
    /// completion does.
    async fn reopen(&self, task: axle::domain::TaskId) -> bool {
        let now = self.clock.now();
        self.store
            .transition_task(&TransitionRequest {
                task,
                from: vec![TaskStatus::Done],
                to: Some(TaskStatus::Claimed),
                owner: None,
                lease: LeaseUpdate::Keep,
                clear_owner: false,
                now,
                token: None,
                event: TaskEvent {
                    id: uuid::Uuid::now_v7(),
                    task_id: task,
                    at: now,
                    actor: Actor::Human,
                    kind: TaskEventKind::Reopened,
                    note: Some("back to claimed".into()),
                    payload: None,
                },
                plan_from: None,
                plan_to: None,
                message: None,
                latest_plan: None,
                archive_plans: false,
                block: None,
                unblock: None,
                version: None,
                sanctioned: None,
            })
            .await
            .unwrap()
            .is_some()
    }

    /// The tasks with `status`.
    async fn with_status(&self, status: TaskStatus) -> Vec<axle::domain::Task> {
        self.store
            .list_tasks(&TaskFilter {
                status: Some(status),
                ..TaskFilter::default()
            })
            .await
            .unwrap()
    }

    /// Ranges (aligned and not, inside one hour, all of history) for every project, each
    /// project and one with no task; every `now` is at or after the last write.
    fn filters(&self) -> Vec<ProcessMetricsFilter> {
        let now = self.clock.now();
        let hour =
            |t: OffsetDateTime| t.replace_time(time::Time::from_hms(t.hour(), 0, 0).unwrap());
        let ranges = [
            (T0 - Duration::days(1), now),
            (
                T0 + Duration::minutes(97) + Duration::seconds(13),
                now + Duration::minutes(41),
            ),
            (
                hour(T0 + Duration::hours(3)),
                hour(now) + Duration::hours(1),
            ),
            (now - Duration::hours(5), now),
            (now - Duration::minutes(20), now),
            (now, now + Duration::days(30)),
        ];
        let mut out = Vec::new();
        for (since, at) in ranges {
            for project in [
                None,
                Some(self.pa()),
                Some(self.pb()),
                Some(ProjectId::new()),
            ] {
                out.push(ProcessMetricsFilter {
                    project,
                    since,
                    now: at,
                });
            }
        }
        out
    }
}

store_matrix_raw!(
    task_writes_keep_the_flow_rollup_equal_to_raw,
    |store: Arc<dyn Store>, raw: RawDb| async move {
        let f = Flow::new(store.clone()).await;
        let mut rng = Lcg(17);
        f.random(&mut rng, 40).await;
        assert_flow_matches_raw(&*store, &f.filters(), "after the writers").await;
        // The scenario reaches every stage, done and in progress.
        let m = store.process_metrics(&f.filters()[0]).await.unwrap();
        for s in &m.stages {
            assert!(
                s.completed.samples > 0,
                "{} has no completed sample",
                s.stage
            );
        }
        assert!(m.stages.iter().any(|s| s.in_progress.samples > 0));

        // A full rebuild computes the same facts and cells, keys included, as the writers
        // (`flow_cell_key` in Rust, the SQL concatenation in the rebuild); a partial one too.
        let (before, before_facts) = (cells(&raw).await, facts(&raw).await);
        let now = f.clock.now();
        let done = store
            .rebuild_rollup(RollupDomain::TaskFlow, None, now)
            .await
            .unwrap();
        assert_eq!(done.buckets, None);
        assert_eq!(cells(&raw).await, before, "a full rebuild changes nothing");
        assert_eq!(facts(&raw).await, before_facts);
        let done = store
            .rebuild_rollup(RollupDomain::TaskFlow, Some(T0), now)
            .await
            .unwrap();
        assert!(done.buckets.unwrap() > 0);
        assert_eq!(
            cells(&raw).await,
            before,
            "a partial rebuild changes nothing"
        );
        let state = store
            .rollup_state(RollupDomain::TaskFlow)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(state.version, RollupDomain::TaskFlow.version());
        assert_eq!(state.rebuilt_at, now);
        assert!(state.cursor.is_some());
    }
);

// A reopen clears `done_at`: the cycle-time span leaves the rollup, and a second completion
// adds the new one. A stage regression (a PR unlinked) only moves in-progress samples.
store_matrix!(reopen_and_regression_subtract_the_old_span, |store: Arc<
    dyn Store,
>| async move {
    let f = Flow::new(store.clone()).await;
    f.random(&mut Lcg(23), 25).await;
    let done = f.with_status(TaskStatus::Done).await;
    assert!(done.len() >= 3, "the scenario finishes some tasks");
    let since = T0 - Duration::days(1);
    let all = ProcessMetricsFilter {
        project: None,
        since,
        now: f.clock.now(),
    };
    let cycle = |m: &axle::store::ProcessMetrics| {
        m.stages
            .iter()
            .find(|s| s.stage == "cycle_time")
            .unwrap()
            .completed
            .samples
    };
    let before = cycle(&store.process_metrics(&all).await.unwrap());
    for t in done.iter().take(3) {
        f.clock.advance(Duration::minutes(7));
        assert!(f.reopen(t.id).await);
    }
    let now = f.clock.now();
    let all = ProcessMetricsFilter { now, ..all };
    assert_eq!(
        cycle(&store.process_metrics(&all).await.unwrap()),
        before - 3
    );
    assert_flow_matches_raw(&*store, &f.filters(), "after reopens").await;

    // Completed again, an hour on: the new span counts once.
    f.clock.advance(Duration::hours(1));
    let t = &done[0];
    let owner = if t.project_id == f.pa() { &f.a } else { &f.b };
    f.tasks
        .complete(
            owner,
            t.id,
            Completion {
                summary: "again".into(),
                ..Completion::default()
            },
        )
        .await
        .unwrap();
    let all = ProcessMetricsFilter {
        now: f.clock.now(),
        ..all
    };
    assert_eq!(
        cycle(&store.process_metrics(&all).await.unwrap()),
        before - 2
    );
    assert_flow_matches_raw(&*store, &f.filters(), "after a second completion").await;

    // Unlinking a PR of a task still in progress moves it back a stage.
    let linked = f
        .with_status(TaskStatus::Claimed)
        .await
        .into_iter()
        .find(|t| t.delivery_stage.is_some());
    if let Some(t) = linked {
        let prs = f.store.task_prs(&[t.id]).await.unwrap();
        for pr in prs {
            let _ = f
                .store
                .unlink_pr(t.id, &pr.url, Actor::Human, None, f.clock.now())
                .await;
        }
    }
    assert_flow_matches_raw(&*store, &f.filters(), "after an unlink").await;
});

/// The first-push-to-deployed samples of every project over all of the scenario.
async fn deploy_samples(f: &Flow) -> Vec<i64> {
    f.store
        .push_to_deploy_samples(&axle::store::DeliveryWaitFilter {
            project: None,
            since: T0 - Duration::days(1),
            until: f.clock.now() + Duration::seconds(1),
        })
        .await
        .unwrap()
        .iter()
        .map(|s| s.seconds())
        .collect()
}

/// One task of the git project claimed, its PR `number` linked and the task finished, then
/// moved through `steps` stages; the time its PR was linked.
async fn shipped(f: &Flow, number: i64, steps: usize) -> (axle::domain::TaskId, OffsetDateTime) {
    let task = f
        .tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: f.pa(),
                title: format!("ship {number}"),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    f.tasks.claim(&f.a, task.id).await.unwrap();
    f.clock.advance(Duration::minutes(10));
    let linked = f.clock.now();
    f.delivery
        .link_pr(
            Caller::Human,
            task.id,
            &format!("https://github.com/acme/flow/pull/{number}"),
        )
        .await
        .unwrap();
    f.clock.advance(Duration::minutes(20));
    f.tasks
        .complete(
            &f.a,
            task.id,
            Completion {
                summary: "done".into(),
                ..Completion::default()
            },
        )
        .await
        .unwrap();
    for _ in 0..steps {
        f.clock.advance(Duration::hours(1));
        f.delivery.advance(task.id).await.unwrap();
    }
    (task.id, linked)
}

// First push to deployed: the first push is the earlier of the PR's opening (GitHub's
// `createdAt`) and its link; a task is deployed at its Deployed stage, or at Released while
// that is the project's last stage, and a stage change re-reads the released tasks.
store_matrix!(
    first_push_to_deployed_follows_prs_and_stages,
    |store: Arc<dyn Store>| async move {
        let f = Flow::new(store.clone()).await;
        // In PR, then merged and released: the last stage.
        let (task, linked) = shipped(&f, 1, 0).await;
        let opened = linked - Duration::hours(2);
        let snap = |opened_at| axle::store::PrSnapshot {
            repo: "acme/flow".into(),
            number: 1,
            state: axle::domain::PrState::Open,
            title: "ship".into(),
            head_ref: "feat/x".into(),
            head_sha: "abc".into(),
            base_ref: "main".into(),
            default_branch: Some("main".into()),
            merged_at: None,
            merge_commit_sha: None,
            mergeable: None,
            opened_at,
        };
        assert!(
            store
                .update_pr_snapshot(&snap(Some(opened)), f.clock.now())
                .await
                .unwrap()
                .is_some()
        );
        for _ in 0..2 {
            f.clock.advance(Duration::hours(1));
            f.delivery.advance(task).await.unwrap();
        }
        let released = f.clock.now();
        assert_eq!(
            deploy_samples(&f).await,
            [(released - opened).whole_seconds()]
        );
        // An opening time after the link leaves the first push at the link.
        store
            .update_pr_snapshot(&snap(Some(linked + Duration::minutes(5))), f.clock.now())
            .await
            .unwrap();
        assert_eq!(
            deploy_samples(&f).await,
            [(released - linked).whole_seconds()]
        );
        // No opening time keeps the stored one.
        store
            .update_pr_snapshot(&snap(None), f.clock.now())
            .await
            .unwrap();
        assert_eq!(
            deploy_samples(&f).await,
            [(released - linked).whole_seconds()]
        );
        assert_flow_matches_raw(&*store, &f.filters(), "released is the last stage").await;

        // Deployed enabled: a released task is not deployed yet.
        let project = f.a.project.as_ref().unwrap();
        let all = vec![
            DeliveryStage::InPr,
            DeliveryStage::Merged,
            DeliveryStage::Released,
            DeliveryStage::Deployed,
        ];
        f.delivery.set_stages(project, all.clone()).await.unwrap();
        assert!(deploy_samples(&f).await.is_empty());
        assert_flow_matches_raw(&*store, &f.filters(), "deployed enabled").await;
        // A task deployed: from its link to its Deployed stage, three stages on.
        let (_, linked2) = shipped(&f, 2, 3).await;
        let deployed = f.clock.now();
        assert_eq!(
            deploy_samples(&f).await,
            [(deployed - linked2).whole_seconds()]
        );
        // One still in progress counts as such.
        shipped(&f, 3, 1).await;
        let m = store.process_metrics(&f.filters()[0]).await.unwrap();
        let stage = m
            .stages
            .iter()
            .find(|s| s.stage == "push_to_deployed")
            .unwrap();
        assert_eq!((stage.completed.samples, stage.in_progress.samples), (1, 1));
        assert_flow_matches_raw(&*store, &f.filters(), "deployed").await;

        // Deployed turned off again: the released task counts once more.
        f.delivery
            .set_stages(project, all[..3].to_vec())
            .await
            .unwrap();
        assert_eq!(deploy_samples(&f).await.len(), 2);
        assert_flow_matches_raw(&*store, &f.filters(), "deployed turned off").await;
    }
);

store_matrix_raw!(
    a_damaged_flow_rollup_is_repaired_by_a_rebuild,
    |store: Arc<dyn Store>, raw: RawDb| async move {
        let f = Flow::new(store.clone()).await;
        f.random(&mut Lcg(5), 25).await;
        let (before, before_facts) = (cells(&raw).await, facts(&raw).await);
        raw.execute_raw("UPDATE task_flow_rollup SET completed_micros = completed_micros + 5")
            .await
            .unwrap();
        raw.execute_raw("DELETE FROM task_flow_rollup WHERE stage = 'cycle_time'")
            .await
            .unwrap();
        raw.execute_raw("UPDATE task_flow SET done_at = NULL")
            .await
            .unwrap();
        assert_ne!(cells(&raw).await, before);
        // The reconcile from the cursor covers every task changed since.
        let since = axle::service::stats::reconcile_since(&*store, RollupDomain::TaskFlow)
            .await
            .unwrap();
        assert!(since.is_some(), "the migration stored a state");
        store
            .rebuild_rollup(
                RollupDomain::TaskFlow,
                Some(T0 - Duration::days(1)),
                f.clock.now(),
            )
            .await
            .unwrap();
        assert_eq!(facts(&raw).await, before_facts);
        assert_eq!(cells(&raw).await, before);
        assert_flow_matches_raw(&*store, &f.filters(), "repaired").await;
    }
);

// A local project moved into the git project: its tasks' facts and cells follow, as the
// raw query (which reads `tasks.project_id`) sees them.
store_matrix!(a_project_merge_moves_the_flow_cells, |store: Arc<
    dyn Store,
>| async move {
    let f = Flow::new(store.clone()).await;
    f.random(&mut Lcg(31), 30).await;
    assert_flow_matches_raw(&*store, &f.filters(), "before the move").await;
    let (pa, pb) = (f.pa(), f.pb());
    store.move_project(pb, pa, f.clock.now()).await.unwrap();
    assert_flow_matches_raw(&*store, &f.filters(), "after the move").await;
    let moved = store
        .process_metrics(&ProcessMetricsFilter {
            project: Some(pb),
            since: T0 - Duration::days(1),
            now: f.clock.now(),
        })
        .await
        .unwrap();
    assert!(moved.stages.iter().all(|s| s.completed.samples == 0));
});

store_matrix_raw!(
    concurrent_task_writers_and_rebuilds_agree_with_raw,
    |store: Arc<dyn Store>, raw: RawDb| async move {
        let f = Arc::new(Flow::new(store.clone()).await);
        let mut jobs = tokio::task::JoinSet::new();
        for w in 0..8u64 {
            let f = f.clone();
            jobs.spawn(async move {
                let owner = if w % 3 == 0 { &f.b } else { &f.a };
                for i in 0..8 {
                    let task = f
                        .tasks
                        .create(
                            Caller::Human,
                            NewTask {
                                project_id: owner.project.as_ref().unwrap().id,
                                title: format!("w{w} {i}"),
                                ..NewTask::default()
                            },
                        )
                        .await
                        .unwrap();
                    f.clock.advance(Duration::minutes(3));
                    f.tasks.claim(owner, task.id).await.unwrap();
                    f.clock.advance(Duration::minutes(11));
                    f.tasks
                        .complete(
                            owner,
                            task.id,
                            Completion {
                                summary: "done".into(),
                                ..Completion::default()
                            },
                        )
                        .await
                        .unwrap();
                    if i % 3 == 0 {
                        f.reopen(task.id).await;
                    }
                }
            });
        }
        for _ in 0..3 {
            let f = f.clone();
            jobs.spawn(async move {
                for since in [None, Some(T0 - Duration::hours(1)), None] {
                    f.store
                        .rebuild_rollup(RollupDomain::TaskFlow, since, f.clock.now())
                        .await
                        .unwrap();
                }
            });
        }
        while let Some(done) = jobs.join_next().await {
            done.unwrap();
        }
        assert_flow_matches_raw(&*store, &f.filters(), "after concurrent writes").await;
        let before = cells(&raw).await;
        store
            .rebuild_rollup(RollupDomain::TaskFlow, None, f.clock.now())
            .await
            .unwrap();
        assert_eq!(
            cells(&raw).await,
            before,
            "the writers' cells equal a rebuild"
        );
    }
);

/// The migration's backfill computes the facts and cells the store's rebuild computes, and
/// the reads through them equal the raw reads. The database is migrated to just before the
/// task-flow rollup, seeded with raw task rows, then migrated the rest of the way.
mod backfill {
    use super::*;
    use common::bench::{Seeder, Sizes};

    const BEFORE: i64 = 202612121620;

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

    async fn check(store: Arc<dyn Store>, raw: RawDb, now: OffsetDateTime) {
        let state = store
            .rollup_state(RollupDomain::TaskFlow)
            .await
            .unwrap()
            .expect("the backfill stores a state");
        assert_eq!(state.version, 1);
        assert!(state.cursor.is_some());
        let (backfilled, backfilled_facts) = (cells(&raw).await, facts(&raw).await);
        assert!(!backfilled.is_empty());
        assert!(
            backfilled.iter().any(|c| c.contains("|push_to_deployed ")),
            "the backfill adds first push to deployed"
        );
        // The PR's opening time, read from its stored snapshot, is its task's first push.
        let opened = raw
            .texts(
                "SELECT CAST(f.first_push_at AS TEXT) FROM task_flow f
                   JOIN task_prs p ON p.scope_id = f.scope_id AND p.task_id = f.task_id
                  WHERE p.number = 7",
            )
            .await;
        assert_eq!(opened.len(), 1);
        assert!(opened[0].starts_with("2020-01-02"), "{opened:?}");
        let mut filters = Vec::new();
        for project in [None, Some(common::bench::id_of(1, 2).into())] {
            for (since, at) in [
                (now - Duration::days(30), now),
                (now - Duration::days(401), now),
                (
                    now - Duration::days(200) + Duration::minutes(17),
                    now + Duration::minutes(41),
                ),
            ] {
                filters.push(ProcessMetricsFilter {
                    project,
                    since,
                    now: at,
                });
            }
        }
        assert_flow_matches_raw(&*store, &filters, "backfilled").await;
        store
            .rebuild_rollup(RollupDomain::TaskFlow, None, now)
            .await
            .unwrap();
        assert_eq!(cells(&raw).await, backfilled, "rebuild equals backfill");
        assert_eq!(facts(&raw).await, backfilled_facts);
    }

    async fn seed(raw: RawDb) -> OffsetDateTime {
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
        // First push to deployed: every project's stages end at `released`, each merged task
        // is released when it merged, and each task in a PR has its PR linked then. One PR
        // has a stored snapshot that says it was opened long before.
        let stages = if raw.is_sqlite() {
            "'[\"in_pr\",\"merged\",\"released\"]'"
        } else {
            "CAST('[\"in_pr\",\"merged\",\"released\"]' AS jsonb)"
        };
        for sql in [
            format!(
                "INSERT INTO project_delivery (scope_id, project_id, stages, updated_at)
                 SELECT scope_id, id, {stages}, created_at FROM projects"
            ),
            "INSERT INTO task_stages (scope_id, task_id, stage, reached_at, implied)
             SELECT scope_id, task_id, 'released', reached_at, FALSE FROM task_stages
              WHERE stage = 'merged'"
                .to_string(),
            "INSERT INTO task_prs (scope_id, task_id, project_id, repo, number, url, linked_by,
                                   linked_at)
             SELECT s.scope_id, s.task_id, t.project_id, 'acme/flow', NULL,
                    'https://example.com/' || CAST(s.task_id AS TEXT), 'agent', s.reached_at
               FROM task_stages s JOIN tasks t ON t.scope_id = s.scope_id AND t.id = s.task_id
              WHERE s.stage = 'in_pr'"
                .to_string(),
            "UPDATE task_prs SET number = 7 WHERE url = (SELECT MIN(url) FROM task_prs)"
                .to_string(),
            "INSERT INTO pr_snapshots (scope_id, forge, host, repo_path, number, head_sha,
                                       base_sha, state, draft, ci, merge_state, snapshot,
                                       credential, taken_at)
             VALUES ((SELECT scope_id FROM tasks LIMIT 1), 'github', 'github.com', 'Acme/Flow',
                     7, 'h', 'b', 'open', FALSE, 'none', 'clean',
                     '{\"change\": {\"opened_at\": \"2020-01-02T03:04:05Z\"}}', 'c',
                     '2026-01-01T00:00:00.000000Z')"
                .to_string(),
        ] {
            raw.execute_raw(&sql).await.unwrap();
        }
        s.now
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
        let now = seed(raw.clone()).await;
        let store: Arc<dyn Store> = Arc::new(
            axle::store::sqlite::SqliteStore::from_pool(pool.clone())
                .await
                .unwrap(),
        );
        check(store, raw.clone(), now).await;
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
                // The seeder's rows default to the bound scope.
                sqlx::query(
                    "SELECT set_config('axl.scope_id',
                        (SELECT id::text FROM scopes WHERE name = 'default'), false)",
                )
                .execute(&pool)
                .await
                .unwrap();
                let raw = RawDb::Postgres(pool.clone());
                let now = seed(raw.clone()).await;
                let store: Arc<dyn Store> = Arc::new(
                    axle::store::postgres::PostgresStore::from_pool(pool.clone())
                        .await
                        .unwrap(),
                );
                check(store, raw.clone(), now).await;
                pool.close().await;
            }
        })
        .await;
        drop(dir);
        schema.drop().await;
        common::resume(outcome);
    }
}
