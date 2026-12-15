//! The CI failure episodes (`RollupDomain::CiEpisodes`) behind the process metrics' flakes:
//! kept by `set_ci` and recomputed by a rebuild, they give the raw flakes query's counts for
//! every window and project, on both backends.

#[macro_use]
mod common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::domain::{CiState, PrState, ProjectId, SessionId, Task};
use axle::service::delivery::DeliveryService;
use axle::service::identity::{IdentityInput, IdentityService};
use axle::service::tasks::{Caller, NewTask, TaskService};
use axle::store::rollup::RollupDomain;
use axle::store::{CiWrite, PrSnapshot, ProcessFlakes, ProcessMetricsFilter, Store};
use time::{Duration, OffsetDateTime, macros::datetime};

const T0: OffsetDateTime = datetime!(2026-12-01 00:00 UTC);

/// One project with `tasks` tasks, each with a linked PR in `repo`.
async fn project(
    store: &Arc<dyn Store>,
    clock: &Arc<TestClock>,
    key: &str,
    repo: &str,
    tasks: usize,
) -> (ProjectId, Vec<(Task, i64)>) {
    let owner = IdentityService::resolve(
        &**store,
        &**clock,
        IdentityInput {
            project_key: Some(key.into()),
            host: "episodes".into(),
            harness: "codex".into(),
            session: SessionId::new(),
            token: common::token(&**store).await,
            folder: None,
        },
    )
    .await
    .unwrap();
    let project = owner.project.as_ref().unwrap().id;
    let service = TaskService::new(
        store.clone(),
        clock.clone(),
        Duration::days(14),
        Duration::days(14),
        Duration::seconds(90),
    );
    let delivery = DeliveryService::new(store.clone(), clock.clone());
    let mut out = Vec::new();
    for n in 0..tasks {
        let task = service
            .create(
                Caller::Human,
                NewTask {
                    project_id: project,
                    title: format!("task {n}"),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        let number = n as i64 + 1;
        delivery
            .link_pr(
                Caller::Human,
                task.id,
                &format!("https://github.com/{repo}/pull/{number}"),
            )
            .await
            .unwrap();
        out.push((task, number));
    }
    (project, out)
}

fn snapshot(repo: &str, number: i64, head: &str) -> PrSnapshot {
    PrSnapshot {
        repo: repo.into(),
        number,
        state: PrState::Open,
        title: String::new(),
        head_ref: "feature".into(),
        head_sha: head.into(),
        base_ref: "main".into(),
        default_branch: Some("main".into()),
        merged_at: None,
        merge_commit_sha: None,
        mergeable: None,
        opened_at: None,
    }
}

/// A deterministic pseudo-random sequence (an LCG), so a failure reproduces.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self, n: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % n
    }
}

/// Writes a CI history for every PR: two or three heads each, a run of states per head at
/// spaced times (some equal), over ten days from `T0`.
async fn histories(store: &Arc<dyn Store>, repo: &str, prs: &[(Task, i64)], rng: &mut Lcg) {
    let mut at = T0;
    for (task, number) in prs {
        for h in 0..2 + rng.next(2) {
            let head = format!("{number}-{h}-{}", rng.next(1000));
            store
                .update_pr_snapshot(&snapshot(repo, *number, &head), at)
                .await
                .unwrap();
            for _ in 0..3 + rng.next(8) {
                let (state, failing) = match rng.next(5) {
                    0 | 1 => (CiState::Failing, vec![format!("check{}", rng.next(3))]),
                    2 | 3 => (CiState::Passing, vec![]),
                    _ => (CiState::Pending, vec![]),
                };
                if rng.next(4) != 0 {
                    at += Duration::minutes(10 + rng.next(600) as i64);
                }
                store
                    .set_ci(&CiWrite {
                        task: task.id,
                        repo: repo.into(),
                        number: *number,
                        head_sha: head.clone(),
                        state,
                        failing,
                        note: None,
                        now: at,
                    })
                    .await
                    .unwrap();
            }
        }
    }
}

fn counts(f: &ProcessFlakes) -> (i64, i64) {
    (f.failure_episodes, f.recovered)
}

/// The episodes' flakes equal the raw query's for several windows, every project and each.
async fn assert_matches_raw(store: &dyn Store, projects: &[ProjectId], label: &str) {
    let mut any = false;
    for (from, to) in [(0, 20), (1, 4), (2, 6), (3, 3), (5, 9), (8, 20)] {
        for project in std::iter::once(None).chain(projects.iter().copied().map(Some)) {
            let f = ProcessMetricsFilter {
                project,
                since: T0 + Duration::days(from),
                now: T0 + Duration::days(to) + Duration::hours(7),
            };
            let page = store.process_metrics(&f).await.unwrap().flakes;
            let raw = store.process_metrics_raw(&f).await.unwrap().flakes;
            assert_eq!(
                counts(&page),
                counts(&raw),
                "{label}: days {from}..{to}, project {project:?}"
            );
            any |= raw.failure_episodes > 0;
        }
    }
    assert!(any, "{label}: the histories have failure episodes");
}

store_matrix!(
    ci_episodes_match_the_raw_flakes,
    |store: Arc<dyn Store>| async move {
        let clock = Arc::new(TestClock::new(T0));
        let (a, a_prs) = project(&store, &clock, "github.com/acme/a", "acme/a", 3).await;
        let (b, b_prs) = project(&store, &clock, "github.com/acme/b", "acme/b", 2).await;
        let mut rng = Lcg(7);
        histories(&store, "acme/a", &a_prs, &mut rng).await;
        histories(&store, "acme/b", &b_prs, &mut rng).await;
        assert_matches_raw(&*store, &[a, b], "kept by set_ci").await;

        // A full rebuild, and one of the heads seen since day 5, give the same rows.
        let now = T0 + Duration::days(30);
        let full = store
            .rebuild_rollup(RollupDomain::CiEpisodes, None, now)
            .await
            .unwrap();
        assert!(full.rows > 0);
        assert_matches_raw(&*store, &[a, b], "after a full rebuild").await;
        store
            .rebuild_rollup(RollupDomain::CiEpisodes, Some(T0 + Duration::days(5)), now)
            .await
            .unwrap();
        assert_matches_raw(&*store, &[a, b], "after a partial rebuild").await;
        let state = store
            .rollup_state(RollupDomain::CiEpisodes)
            .await
            .unwrap()
            .expect("the rebuild records its state");
        assert_eq!(state.version, RollupDomain::CiEpisodes.version());
        assert!(state.cursor.is_some());
    }
);

// A head that fails, recovers and fails again is two episodes; pending in between changes
// nothing, and a failing observation with other checks is the same episode.
store_matrix!(
    ci_episodes_follow_transitions,
    |store: Arc<dyn Store>| async move {
        let clock = Arc::new(TestClock::new(T0));
        let (p, prs) = project(&store, &clock, "github.com/acme/t", "acme/t", 1).await;
        let (task, number) = &prs[0];
        store
            .update_pr_snapshot(&snapshot("acme/t", *number, "h1"), T0)
            .await
            .unwrap();
        let write = |state, failing: &[&str], hours: i64| CiWrite {
            task: task.id,
            repo: "acme/t".into(),
            number: *number,
            head_sha: "h1".into(),
            state,
            failing: failing.iter().map(|s| (*s).into()).collect(),
            note: None,
            now: T0 + Duration::hours(hours),
        };
        for w in [
            write(CiState::Passing, &[], 1),
            write(CiState::Failing, &["lint"], 2),
            write(CiState::Pending, &[], 3),
            write(CiState::Failing, &["lint", "test"], 4),
            write(CiState::Passing, &[], 5),
            write(CiState::Pending, &[], 6),
            write(CiState::Failing, &["test"], 7),
        ] {
            store.set_ci(&w).await.unwrap();
        }
        let f = |since: i64| ProcessMetricsFilter {
            project: Some(p),
            since: T0 + Duration::hours(since),
            now: T0 + Duration::hours(8),
        };
        // From the start: both episodes, one recovered.
        assert_eq!(
            counts(&store.process_metrics(&f(0)).await.unwrap().flakes),
            (2, 1)
        );
        // From hour 3: the first episode recovered in the window still counts.
        assert_eq!(
            counts(&store.process_metrics(&f(3)).await.unwrap().flakes),
            (2, 1)
        );
        // From hour 6: only the second episode.
        assert_eq!(
            counts(&store.process_metrics(&f(6)).await.unwrap().flakes),
            (1, 0)
        );
        assert_matches_raw(&*store, &[p], "transitions").await;
    }
);

// An observation recorded out of time order (two polls committing in the other order)
// lands where the raw query sorts it: the head's episodes are recomputed, not appended to.
store_matrix!(ci_episodes_take_out_of_order_observations, |store: Arc<
    dyn Store,
>| async move {
    let clock = Arc::new(TestClock::new(T0));
    let (p, prs) = project(&store, &clock, "github.com/acme/o", "acme/o", 1).await;
    let (task, number) = &prs[0];
    store
        .update_pr_snapshot(&snapshot("acme/o", *number, "h1"), T0)
        .await
        .unwrap();
    let write = |state, failing: &[&str], hours: i64| CiWrite {
        task: task.id,
        repo: "acme/o".into(),
        number: *number,
        head_sha: "h1".into(),
        state,
        failing: failing.iter().map(|s| (*s).into()).collect(),
        note: None,
        now: T0 + Duration::hours(hours),
    };
    // Failing at 5, then a pass recorded later but observed at 3, then failing at 2.
    for w in [
        write(CiState::Failing, &["lint"], 5),
        write(CiState::Passing, &[], 3),
        write(CiState::Failing, &["test"], 2),
    ] {
        store.set_ci(&w).await.unwrap();
    }
    let every = ProcessMetricsFilter {
        project: None,
        since: T0,
        now: T0 + Duration::hours(8),
    };
    let page = store.process_metrics(&every).await.unwrap().flakes;
    let raw = store.process_metrics_raw(&every).await.unwrap().flakes;
    // In time order: failing 2, passing 3, failing 5: two episodes, one recovered.
    assert_eq!(counts(&raw), (2, 1));
    assert_eq!(counts(&page), counts(&raw));
    assert_matches_raw(&*store, &[p], "out of order").await;
});
