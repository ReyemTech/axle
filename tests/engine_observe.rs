//! The engine observer against a scripted `FakeForge`: what it reads, what it writes, and
//! how one repo failing leaves the others alone.

use crate::common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axle::clock::TestClock;
use axle::delivery::engine::forge::{
    Capabilities, ForgeStack, KnownHead, KnownHeads, ReleaseList, RepoObservation, StackList,
};
use axle::delivery::engine::log::LogSink;
use axle::delivery::engine::model::*;
use axle::delivery::engine::observe::Observer;
use axle::delivery::engine::queue::{enqueue_nudge, enqueue_reconcile};
use axle::delivery::engine::{Forge, ObserveError};
use axle::domain::{DeliveryStage, ProjectDelivery, SessionId};
use axle::service::delivery::DeliveryService;
use axle::service::identity::{IdentityInput, IdentityService, Resolved as Identity};
use axle::service::tasks::{Caller, Completion, NewTask, TaskService};
use axle::store::{REPO_WORK, Store, WorkOrigin, WorkReason, WorkState};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-12-09 9:00 UTC);

fn repo(path: &str) -> ForgeRepo {
    forge_repo(path)
}

fn forge_repo(path: &str) -> ForgeRepo {
    ForgeRepo {
        forge: ForgeKind::Github,
        host: "github.com".into(),
        path: path.into(),
    }
}

fn snap(path: &str, n: i64, sha: &str, state: CrState) -> PrSnapshot {
    PrSnapshot {
        fresh: Default::default(),
        stale: Default::default(),
        patches: Vec::new(),
        patched_at: None,
        repo: repo(path),
        change: ChangeRequest {
            updated_at: None,
            number: n,
            state,
            draft: false,
            title: format!("t{n}"),
            body: None,
            author: None,
            source_branch: "feat/x".into(),
            cross_repository: Some(false),
            target_branch: "main".into(),
            default_branch: Some("main".into()),
            head_sha: sha.into(),
            base_sha: "base".into(),
            mergeable: Some(true),
            merge_state: MergeState::Clean,
            commits: vec![],
            commits_complete: true,
            files: vec![],
            files_complete: true,
            files_listed: false,
            hunks: None,
            merge_hunks: None,
            merge_base_hunks: None,
            patch_hash: Some("h".into()),
            patch_failed_at: None,
            merge_commit_sha: None,
            merged_at: None,
            merge_method: None,
            opened_at: None,
            ready_at: None,
        },
        checks: Checks {
            rollup: CheckRollup::None,
            items: vec![],
            complete: true,
        },
        reviews: Reviews {
            items: vec![],
            complete: true,
        },
        threads: Threads {
            items: vec![],
            complete: true,
        },
        conversation: Conversation {
            comments: vec![],
            complete: true,
        },
        taken_at: T0,
        read_started_at: None,
        observed_with: "env:AXL_GITHUB_TOKEN".into(),
        delivery: None,
        landing: None,
        extra: Default::default(),
        extra_errors: Default::default(),
        merge_queue: None,
        main: None,
        stack: None,
    }
}

type Probe = (Arc<dyn Store>, Vec<String>);

#[derive(Default)]
struct FakeForge {
    repos: Mutex<HashMap<String, Result<Vec<PrSnapshot>, ObserveError>>>,
    truncated: Mutex<bool>,
    /// `observe_repo` returns its snapshots stopped part-way on this error.
    stopped: Mutex<Option<ObserveError>>,
    ones: Mutex<HashMap<i64, PrSnapshot>>,
    /// `observe_one` of these numbers fails with the error.
    one_errors: Mutex<HashMap<i64, ObserveError>>,
    known_seen: Mutex<Vec<(String, KnownHeads)>>,
    one_calls: Mutex<Vec<i64>>,
    /// On every `observe_repo`: the states of these queue rows at that moment.
    probe: Mutex<Option<Probe>>,
    probed: Mutex<Vec<Vec<WorkState>>>,
    /// What `releases` lists (`None`: unsupported).
    releases: Mutex<Option<Vec<ReleaseSeen>>>,
    /// `releases` fails with this.
    releases_error: Mutex<Option<ObserveError>>,
    /// What `deployments` lists (`None`: unsupported).
    deployments: Mutex<Option<Vec<DeploymentSeen>>>,
    /// `deployments` fails with this.
    deployments_error: Mutex<Option<ObserveError>>,
    /// `contains` answers by target; the targets it was asked about.
    contains: Mutex<HashMap<String, bool>>,
    compared: Mutex<Vec<String>>,
    /// `contains` with target `main` (a landing check) answers by commit; the commits asked.
    landing: Mutex<HashMap<String, Result<bool, ObserveError>>>,
    landing_asked: Mutex<Vec<String>>,
    /// What `merged_from` lists by branch (absent: none); the branches asked.
    merged_from: Mutex<HashMap<String, Vec<LandedVia>>>,
    merged_from_asked: Mutex<Vec<String>>,
    /// What `stacks` answers (`None`: no stacks); how often it was asked.
    stacks: Mutex<Option<Result<StackList, ObserveError>>>,
    stacks_asked: Mutex<usize>,
    /// How often `rewind` was called.
    rewinds: Mutex<usize>,
}

#[async_trait]
impl Forge for FakeForge {
    fn kind(&self) -> ForgeKind {
        ForgeKind::Github
    }
    fn host(&self) -> &str {
        "github.com"
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            batch_observe: true,
            required_checks: true,
            review_threads: true,
            exact_merge_method: false,
        }
    }
    async fn observe_repo(
        &self,
        repo: &ForgeRepo,
        known: &KnownHeads,
    ) -> Result<RepoObservation, ObserveError> {
        let probe = self.probe.lock().unwrap().clone();
        if let Some((store, paths)) = probe {
            let mut states = vec![];
            for p in &paths {
                if let Some(w) = store.engine_work(&forge_repo(p).key(0)).await.unwrap() {
                    states.push(w.state);
                }
            }
            self.probed.lock().unwrap().push(states);
        }
        self.known_seen
            .lock()
            .unwrap()
            .push((repo.path.clone(), known.clone()));
        let r = self.repos.lock().unwrap().get(&repo.path).cloned();
        match r {
            Some(Ok(snapshots)) => Ok(RepoObservation {
                snapshots,
                truncated: *self.truncated.lock().unwrap(),
                stopped: self.stopped.lock().unwrap().clone(),
            }),
            Some(Err(e)) => Err(e),
            None => Ok(RepoObservation {
                snapshots: vec![],
                truncated: false,
                stopped: None,
            }),
        }
    }
    fn rewind(&self, _repo: &ForgeRepo) {
        *self.rewinds.lock().unwrap() += 1;
    }
    async fn observe_one(
        &self,
        _repo: &ForgeRepo,
        number: i64,
        _known: Option<&KnownHead>,
    ) -> Result<Option<PrSnapshot>, ObserveError> {
        self.one_calls.lock().unwrap().push(number);
        if let Some(e) = self.one_errors.lock().unwrap().get(&number) {
            return Err(e.clone());
        }
        Ok(self.ones.lock().unwrap().get(&number).cloned())
    }
    async fn releases(
        &self,
        _repo: &ForgeRepo,
        _list: ReleaseList,
    ) -> Result<Option<Vec<ReleaseSeen>>, ObserveError> {
        if let Some(e) = self.releases_error.lock().unwrap().clone() {
            return Err(e);
        }
        Ok(self.releases.lock().unwrap().clone())
    }
    async fn deployments(
        &self,
        _repo: &ForgeRepo,
        _environment: Option<&str>,
    ) -> Result<Option<Vec<DeploymentSeen>>, ObserveError> {
        if let Some(e) = self.deployments_error.lock().unwrap().clone() {
            return Err(e);
        }
        Ok(self.deployments.lock().unwrap().clone())
    }
    async fn contains(
        &self,
        _repo: &ForgeRepo,
        commit: &str,
        target: &str,
    ) -> Result<Option<bool>, ObserveError> {
        if target == "main" {
            self.landing_asked.lock().unwrap().push(commit.to_string());
            return match self.landing.lock().unwrap().get(commit) {
                Some(Ok(c)) => Ok(Some(*c)),
                Some(Err(e)) => Err(e.clone()),
                None => Ok(Some(false)),
            };
        }
        assert_eq!(commit, "m9");
        self.compared.lock().unwrap().push(target.to_string());
        Ok(self.contains.lock().unwrap().get(target).copied())
    }
    async fn merged_from(
        &self,
        _repo: &ForgeRepo,
        branch: &str,
        base: &str,
    ) -> Result<Option<Vec<LandedVia>>, ObserveError> {
        assert_eq!(base, "main");
        self.merged_from_asked
            .lock()
            .unwrap()
            .push(branch.to_string());
        Ok(Some(
            self.merged_from
                .lock()
                .unwrap()
                .get(branch)
                .cloned()
                .unwrap_or_default(),
        ))
    }
    async fn stacks(&self, _repo: &ForgeRepo) -> Result<Option<StackList>, ObserveError> {
        *self.stacks_asked.lock().unwrap() += 1;
        self.stacks.lock().unwrap().clone().transpose()
    }
}

struct Fx {
    clock: Arc<TestClock>,
    forge: Arc<FakeForge>,
    obs: Observer,
    logs: Arc<Mutex<Vec<String>>>,
}

fn fx(store: Arc<dyn Store>) -> Fx {
    let clock = Arc::new(TestClock::new(T0));
    let forge = Arc::new(FakeForge::default());
    let logs: Arc<Mutex<Vec<String>>> = Arc::default();
    let sink = logs.clone();
    let log: LogSink = Arc::new(move |l| sink.lock().unwrap().push(l));
    let obs = Observer::new(store.clone(), clock.clone(), forge.clone(), log);
    Fx {
        clock,
        forge,
        obs,
        logs,
    }
}

async fn project(store: &Arc<dyn Store>, repo: &str, stages: bool, github: bool) {
    let p = store
        .upsert_project(&format!("github.com/{repo}"), repo, T0)
        .await
        .unwrap();
    let mut d = ProjectDelivery::defaults(&p, T0);
    if stages {
        d.stages = vec![DeliveryStage::InPr, DeliveryStage::Merged];
    }
    d.github_enabled = github;
    store.set_project_delivery(&d, None, None).await.unwrap();
}

async fn queued(store: &Arc<dyn Store>, path: &str) -> axle::store::EngineWork {
    store
        .engine_work(&repo(path).key(REPO_WORK))
        .await
        .unwrap()
        .expect("work row")
}

/// One complete listing of installation `7`: `repos` (`owner/name`, repository id).
async fn app_lists(store: &Arc<dyn Store>, repos: &[(&str, i64)], at: time::OffsetDateTime) {
    let seen: Vec<axle::store::ForgeRepoSeen> = repos
        .iter()
        .map(|(full, id)| axle::store::ForgeRepoSeen {
            key: format!("github.com/{full}"),
            display_name: (*full).to_string(),
            repo_id: *id,
            full_name: (*full).to_string(),
            archived: false,
        })
        .collect();
    store
        .sync_forge_repos(axle::store::ForgeRepoSync {
            forge: "github",
            host: "github.com",
            account_external_id: "7",
            repos: &seen,
            complete: true,
            run_started: at,
            now: at,
        })
        .await
        .unwrap();
}

// A repository no installation can see any more costs the engine nothing; one still listed,
// and one no installation ever listed (an agent's checkout), are read as before.
store_matrix!(reconcile_skips_repos_no_installation_sees, |store: Arc<
    dyn Store,
>| async move {
    project(&store, "acme/web", true, true).await;
    project(&store, "acme/api", true, true).await;
    project(&store, "acme/cli", true, true).await;
    app_lists(&store, &[("acme/web", 1), ("acme/api", 2)], T0).await;
    app_lists(&store, &[("acme/web", 1)], T0 + Duration::minutes(1)).await;
    let paths: Vec<String> =
        axle::delivery::engine::queue::qualifying_repos(&*store, "github.com", T0)
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.path)
            .collect();
    assert_eq!(paths, vec!["acme/cli".to_string(), "acme/web".to_string()]);
    // Listed again: read again.
    app_lists(
        &store,
        &[("acme/web", 1), ("acme/api", 2)],
        T0 + Duration::minutes(2),
    )
    .await;
    assert_eq!(
        enqueue_reconcile(&*store, "github.com", T0).await.unwrap(),
        3
    );
});

store_matrix!(reconcile_enqueues_qualifying_repos, |store: Arc<
    dyn Store,
>| async move {
    project(&store, "acme/web", true, true).await;
    project(&store, "acme/web", true, true).await;
    project(&store, "acme/api", false, true).await;
    project(&store, "acme/cli", true, false).await;
    assert_eq!(
        enqueue_reconcile(&*store, "github.com", T0).await.unwrap(),
        1
    );
    let w = queued(&store, "acme/web").await;
    assert_eq!(w.reason, WorkReason::Reconcile);
    assert_eq!(w.key.number, 0);
    assert_eq!(
        enqueue_reconcile(&*store, "github.com", T0).await.unwrap(),
        1
    );
    assert!(
        store
            .engine_work(&repo("acme/api").key(0))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .engine_work(&repo("acme/cli").key(0))
            .await
            .unwrap()
            .is_none()
    );
});

store_matrix!(
    observer_writes_open_snapshots,
    |store: Arc<dyn Store>| async move {
        let f = fx(store.clone());
        f.forge.repos.lock().unwrap().insert(
            "acme/web".into(),
            Ok(vec![
                snap("acme/web", 1, "a1", CrState::Open),
                snap("acme/web", 2, "b2", CrState::Open),
            ]),
        );
        enqueue_nudge(&*store, &repo("acme/web"), WorkOrigin::Manual, T0)
            .await
            .unwrap();
        assert_eq!(f.obs.drain(4, Duration::minutes(10)).await, (1, 0));
        assert!(
            store
                .engine_work(&repo("acme/web").key(0))
                .await
                .unwrap()
                .is_none()
        );
        for n in [1, 2] {
            let s = store
                .pr_snapshot(&repo("acme/web").key(n))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(s.state, "open");
        }
    }
);

store_matrix!(
    observer_passes_known_heads,
    |store: Arc<dyn Store>| async move {
        let f = fx(store.clone());
        f.forge.repos.lock().unwrap().insert(
            "acme/web".into(),
            Ok(vec![snap("acme/web", 1, "aaa", CrState::Open)]),
        );
        enqueue_nudge(&*store, &repo("acme/web"), WorkOrigin::Manual, T0)
            .await
            .unwrap();
        f.obs.drain(1, Duration::minutes(10)).await;
        f.clock.advance(Duration::minutes(1));
        enqueue_nudge(
            &*store,
            &repo("acme/web"),
            WorkOrigin::Manual,
            f.clock_now(),
        )
        .await
        .unwrap();
        f.obs.drain(1, Duration::minutes(10)).await;
        let seen = f.forge.known_seen.lock().unwrap();
        let (_, known) = &seen[1];
        assert_eq!(known.len(), 1);
        assert_eq!(known[&1].head_sha, "aaa");
        assert_eq!(known[&1].target_branch.as_deref(), Some("main"));
        assert_eq!(known[&1].patch_hash.as_deref(), Some("h"));
    }
);

store_matrix!(observer_passes_a_failed_patch_read_back, |store: Arc<
    dyn Store,
>| async move {
    let f = fx(store.clone());
    let mut s = snap("acme/web", 1, "aaa", CrState::Open);
    s.change.patch_hash = None;
    s.change.patch_failed_at = Some(T0);
    f.forge
        .repos
        .lock()
        .unwrap()
        .insert("acme/web".into(), Ok(vec![s]));
    enqueue_nudge(&*store, &repo("acme/web"), WorkOrigin::Manual, T0)
        .await
        .unwrap();
    f.obs.drain(1, Duration::minutes(10)).await;
    f.clock.advance(Duration::minutes(1));
    enqueue_nudge(
        &*store,
        &repo("acme/web"),
        WorkOrigin::Manual,
        f.clock_now(),
    )
    .await
    .unwrap();
    f.obs.drain(1, Duration::minutes(10)).await;
    let seen = f.forge.known_seen.lock().unwrap();
    let (_, known) = &seen[1];
    assert_eq!(known[&1].patch_hash, None);
    assert_eq!(known[&1].patch_failed_at, Some(T0));
});

impl Fx {
    fn clock_now(&self) -> OffsetDateTime {
        use axle::clock::Clock;
        self.clock.now()
    }
}

store_matrix_raw!(
    observer_reads_linked_closed_pr,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let clock = Arc::new(TestClock::new(T0));
        let tasks = TaskService::new(
            store.clone(),
            clock.clone(),
            Duration::minutes(15),
            Duration::hours(2),
            Duration::seconds(90),
        );
        let delivery = DeliveryService::new(store.clone(), clock.clone());
        let owner = IdentityService::resolve(
            &*store,
            &*clock,
            IdentityInput {
                project_key: Some("github.com/Acme/Web".into()),
                host: "mac".into(),
                harness: "claude-code".into(),
                session: SessionId::new(),
                token: common::token(&*store).await,
                folder: None,
            },
        )
        .await
        .unwrap();
        let p = owner.project.clone().unwrap();
        delivery
            .set_stages(&p, vec![DeliveryStage::InPr, DeliveryStage::Merged])
            .await
            .unwrap();
        let t = tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id: p.id,
                    title: "t".into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        tasks.claim(&owner, t.id).await.unwrap();
        delivery
            .link_pr(Caller::Human, t.id, "https://github.com/Acme/Web/pull/9")
            .await
            .unwrap();
        // The stored repo differs from the project's only in case.
        raw.execute("UPDATE task_prs SET repo = 'Acme/Web'").await;

        let f = fx(store.clone());
        f.forge
            .ones
            .lock()
            .unwrap()
            .insert(9, snap("acme/web", 9, "z9", CrState::Merged));
        enqueue_nudge(&*store, &repo("acme/web"), WorkOrigin::Manual, T0)
            .await
            .unwrap();
        f.obs.drain(1, Duration::minutes(10)).await;
        assert_eq!(*f.forge.one_calls.lock().unwrap(), vec![9]);
        let s = store
            .pr_snapshot(&repo("acme/web").key(9))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(s.state, "merged");
        enqueue_nudge(&*store, &repo("acme/web"), WorkOrigin::Manual, T0)
            .await
            .unwrap();
        f.obs.drain(1, Duration::minutes(10)).await;
        assert_eq!(*f.forge.one_calls.lock().unwrap(), vec![9]);
    }
);

/// Links PR `numbers` of `Acme/Web` to in-flight tasks, one task each.
async fn link_prs(store: &Arc<dyn Store>, numbers: &[i64]) -> Identity {
    let clock = Arc::new(TestClock::new(T0));
    let tasks = TaskService::new(
        store.clone(),
        clock.clone(),
        Duration::minutes(15),
        Duration::hours(2),
        Duration::seconds(90),
    );
    let delivery = DeliveryService::new(store.clone(), clock.clone());
    let owner = IdentityService::resolve(
        &**store,
        &*clock,
        IdentityInput {
            project_key: Some("github.com/Acme/Web".into()),
            host: "mac".into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token: common::token(&**store).await,
            folder: None,
        },
    )
    .await
    .unwrap();
    let p = owner.project.clone().unwrap();
    delivery
        .set_stages(&p, vec![DeliveryStage::InPr, DeliveryStage::Merged])
        .await
        .unwrap();
    for n in numbers {
        let t = tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id: p.id,
                    title: format!("t{n}"),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        tasks.claim(&owner, t.id).await.unwrap();
        delivery
            .link_pr(
                Caller::Human,
                t.id,
                &format!("https://github.com/Acme/Web/pull/{n}"),
            )
            .await
            .unwrap();
    }
    owner
}

store_matrix!(
    linked_pr_not_found_is_skipped,
    |store: Arc<dyn Store>| async move {
        link_prs(&store, &[9]).await;
        let f = fx(store.clone());
        f.forge.repos.lock().unwrap().insert(
            "acme/web".into(),
            Ok(vec![snap("acme/web", 1, "a1", CrState::Open)]),
        );
        f.forge
            .one_errors
            .lock()
            .unwrap()
            .insert(9, ObserveError::NotFound);
        enqueue_nudge(&*store, &repo("acme/web"), WorkOrigin::Manual, T0)
            .await
            .unwrap();
        assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (1, 0));
        assert_eq!(*f.forge.one_calls.lock().unwrap(), vec![9]);
        assert!(
            store
                .pr_snapshot(&repo("acme/web").key(1))
                .await
                .unwrap()
                .is_some(),
            "the open PR is stored"
        );
        assert!(
            store
                .engine_work(&repo("acme/web").key(0))
                .await
                .unwrap()
                .is_none(),
            "the item completed"
        );
        assert!(
            f.logs
                .lock()
                .unwrap()
                .iter()
                .any(|l| l.contains("#9 not found"))
        );
    }
);

store_matrix!(
    duplicate_merge_ranges_do_not_abort_later_linked_prs,
    |store: Arc<dyn Store>| async move {
        link_prs(&store, &[8, 9]).await;
        let f = fx(store.clone());
        f.forge
            .repos
            .lock()
            .unwrap()
            .insert("acme/web".into(), Ok(vec![]));

        let repeated = axle::store::DeliveryMergeHunkRange {
            path: "src/shared.rs".into(),
            start_line: 12,
            end_line: 14,
        };
        for (number, sha) in [(8, "merge8"), (9, "merge9")] {
            let mut merged = snap(
                "acme/web",
                number,
                &format!("head{number}"),
                CrState::Merged,
            );
            merged.change.merge_commit_sha = Some(sha.into());
            merged.change.merged_at = Some(T0);
            merged.change.files = vec![ChangedFile {
                path: "src/shared.rs".into(),
                additions: 3,
                deletions: 1,
                change: "modified".into(),
                previous_path: None,
            }];
            merged.change.files_listed = true;
            merged.change.merge_hunks = Some(if number == 8 {
                vec![repeated.clone(), repeated.clone()]
            } else {
                vec![repeated.clone()]
            });
            f.forge.ones.lock().unwrap().insert(number, merged);
        }

        enqueue_nudge(&*store, &repo("acme/web"), WorkOrigin::Manual, T0)
            .await
            .unwrap();
        assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (1, 0));
        assert_eq!(*f.forge.one_calls.lock().unwrap(), vec![8, 9]);

        for number in [8, 9] {
            let snapshot = store
                .pr_snapshot(&repo("acme/web").key(number))
                .await
                .unwrap()
                .expect("the merged linked PR snapshot is stored");
            assert_eq!(snapshot.state, "merged");
            let merge = store
                .delivery_merge("acme/web", number)
                .await
                .unwrap()
                .expect("the merge row is stored");
            assert_eq!(
                merge.merge_sha.as_deref(),
                Some(if number == 8 { "merge8" } else { "merge9" })
            );
            let ranges = store
                .delivery_merge_hunks("acme/web", number)
                .await
                .unwrap();
            assert_eq!(ranges, vec![repeated.clone()]);
        }
    }
);

store_matrix!(linked_pr_failure_keeps_what_was_read, |store: Arc<
    dyn Store,
>| async move {
    link_prs(&store, &[8, 9]).await;
    let f = fx(store.clone());
    f.forge.repos.lock().unwrap().insert(
        "acme/web".into(),
        Ok(vec![snap("acme/web", 1, "a1", CrState::Open)]),
    );
    f.forge
        .ones
        .lock()
        .unwrap()
        .insert(8, snap("acme/web", 8, "z8", CrState::Merged));
    f.forge
        .one_errors
        .lock()
        .unwrap()
        .insert(9, ObserveError::Transient("502 Bad Gateway".into()));
    enqueue_nudge(&*store, &repo("acme/web"), WorkOrigin::Manual, T0)
        .await
        .unwrap();
    assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (0, 1));
    assert!(
        store
            .pr_snapshot(&repo("acme/web").key(1))
            .await
            .unwrap()
            .is_some(),
        "the open PR is stored"
    );
    // Every linked PR read before the failing one is stored.
    let calls = f.forge.one_calls.lock().unwrap().clone();
    let failed_at = calls.iter().position(|n| *n == 9).unwrap();
    for n in &calls[..failed_at] {
        assert!(
            store
                .pr_snapshot(&repo("acme/web").key(*n))
                .await
                .unwrap()
                .is_some(),
            "linked PR {n} is stored"
        );
    }
    let w = queued(&store, "acme/web").await;
    assert_eq!(w.state, WorkState::Queued);
    assert_eq!(w.last_error_class.as_deref(), Some("transient"));

    // The retry reads 8 only if it was not stored yet, and 9 again; with 9 back, it completes.
    f.forge.one_errors.lock().unwrap().clear();
    f.forge
        .ones
        .lock()
        .unwrap()
        .insert(9, snap("acme/web", 9, "z9", CrState::Merged));
    f.clock.advance(Duration::hours(1));
    assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (1, 0));
    for n in [8, 9] {
        assert!(
            store
                .pr_snapshot(&repo("acme/web").key(n))
                .await
                .unwrap()
                .is_some()
        );
    }
});

store_matrix!(permission_error_stops_only_that_repo, |store: Arc<
    dyn Store,
>| async move {
    let f = fx(store.clone());
    {
        let mut r = f.forge.repos.lock().unwrap();
        r.insert(
            "acme/a".into(),
            Err(ObserveError::MissingPermission {
                credential: String::new(),
                permission: None,
            }),
        );
        r.insert(
            "acme/b".into(),
            Ok(vec![snap("acme/b", 1, "b1", CrState::Open)]),
        );
    }
    enqueue_nudge(&*store, &repo("acme/a"), WorkOrigin::Manual, T0)
        .await
        .unwrap();
    enqueue_nudge(&*store, &repo("acme/b"), WorkOrigin::Manual, T0)
        .await
        .unwrap();
    assert_eq!(f.obs.drain(4, Duration::minutes(10)).await, (1, 1));
    assert!(
        store
            .pr_snapshot(&repo("acme/b").key(1))
            .await
            .unwrap()
            .is_some()
    );
    let w = queued(&store, "acme/a").await;
    assert_eq!(w.state, WorkState::Queued);
    assert_eq!(w.last_error_class.as_deref(), Some("missing_permission"));
    assert_eq!(w.not_before, T0 + Duration::minutes(15));
    assert!(
        f.logs.lock().unwrap()[0]
            .starts_with("engine: observe github.com/acme/a: missing_permission")
    );
});

store_matrix!(
    observer_writes_nothing_on_error,
    |store: Arc<dyn Store>| async move {
        let f = fx(store.clone());
        f.forge.repos.lock().unwrap().insert(
            "acme/web".into(),
            Err(ObserveError::Query {
                messages: vec!["boom".into()],
            }),
        );
        enqueue_nudge(&*store, &repo("acme/web"), WorkOrigin::Manual, T0)
            .await
            .unwrap();
        f.obs.drain(1, Duration::minutes(10)).await;
        assert!(
            store
                .repo_pr_snapshots("github", "github.com", "acme/web")
                .await
                .unwrap()
                .is_empty()
        );
        let w = queued(&store, "acme/web").await;
        assert!(w.last_error.unwrap().contains("boom"));
    }
);

store_matrix!(observer_stores_a_stopped_pass_then_retries, |store: Arc<
    dyn Store,
>| async move {
    let f = fx(store.clone());
    f.forge.repos.lock().unwrap().insert(
        "acme/web".into(),
        Ok(vec![
            snap("acme/web", 1, "a1", CrState::Open),
            snap("acme/web", 2, "a2", CrState::Open),
        ]),
    );
    let until = T0 + Duration::minutes(30);
    *f.forge.stopped.lock().unwrap() = Some(ObserveError::BudgetCapped { until });
    enqueue_nudge(&*store, &repo("acme/web"), WorkOrigin::Manual, T0)
        .await
        .unwrap();
    assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (0, 1));
    let stored = store
        .repo_pr_snapshots("github", "github.com", "acme/web")
        .await
        .unwrap();
    assert_eq!(
        stored.iter().map(|s| s.key.number).collect::<Vec<_>>(),
        vec![1, 2],
        "the finished PRs are stored"
    );
    let w = queued(&store, "acme/web").await;
    assert_eq!(w.last_error_class.as_deref(), Some("budget_capped"));
    assert_eq!(w.not_before, until);
});

store_matrix_raw!(
    observer_never_writes_task_state,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let f = fx(store.clone());
        f.forge.repos.lock().unwrap().insert(
            "acme/web".into(),
            Ok(vec![snap("acme/web", 1, "a1", CrState::Open)]),
        );
        let tables = ["task_events", "messages", "engine_actions", "engine_marks"];
        let mut before = vec![];
        for t in tables {
            before.push(raw.count(&format!("SELECT count(*) FROM {t}")).await);
        }
        enqueue_nudge(&*store, &repo("acme/web"), WorkOrigin::Manual, T0)
            .await
            .unwrap();
        f.obs.drain(1, Duration::minutes(10)).await;
        for (i, t) in tables.iter().enumerate() {
            assert_eq!(
                raw.count(&format!("SELECT count(*) FROM {t}")).await,
                before[i],
                "{t}"
            );
        }
    }
);

store_matrix!(drain_claims_lazily, |store: Arc<dyn Store>| async move {
    let f = fx(store.clone());
    *f.forge.probe.lock().unwrap() = Some((store.clone(), vec!["acme/a".into(), "acme/b".into()]));
    enqueue_nudge(&*store, &repo("acme/a"), WorkOrigin::Manual, T0)
        .await
        .unwrap();
    enqueue_nudge(
        &*store,
        &repo("acme/b"),
        WorkOrigin::Manual,
        T0 + Duration::seconds(1),
    )
    .await
    .unwrap();
    f.clock.advance(Duration::seconds(2));
    assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (2, 0));
    let probed = f.forge.probed.lock().unwrap();
    // First run: only its own row exists leased; the second is still queued.
    assert_eq!(probed[0], vec![WorkState::Leased, WorkState::Queued]);
    // Second run: the first is gone (done), so only one row is left, leased.
    assert_eq!(probed[1], vec![WorkState::Leased]);
});

store_matrix!(unknown_forge_is_retried_not_dropped, |store: Arc<
    dyn Store,
>| async move {
    let f = fx(store.clone());
    let key = axle::store::PrKey {
        forge: "gitlab".into(),
        host: "gitlab.com".into(),
        repo_path: "acme/web".into(),
        number: 0,
    };
    store
        .enqueue_engine_work(&axle::store::NewEngineWork {
            key: &key,
            reason: WorkReason::Nudge,
            not_before: T0,
            now: T0,
            origin: axle::store::WorkOrigin::Reconcile,
            origin_detail: None,
        })
        .await
        .unwrap();
    assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (0, 1));
    let w = store.engine_work(&key).await.unwrap().expect("kept");
    assert_eq!(w.last_error_class.as_deref(), Some("unknown_forge"));
    assert_eq!(w.not_before, T0 + Duration::minutes(15));
    assert!(
        f.logs.lock().unwrap()[0].starts_with("engine: observe gitlab.com/acme/web: unknown_forge")
    );
});

store_matrix!(
    truncated_observe_is_logged,
    |store: Arc<dyn Store>| async move {
        let f = fx(store.clone());
        *f.forge.truncated.lock().unwrap() = true;
        f.forge.repos.lock().unwrap().insert(
            "acme/web".into(),
            Ok(vec![snap("acme/web", 1, "a1", CrState::Open)]),
        );
        enqueue_nudge(&*store, &repo("acme/web"), WorkOrigin::Manual, T0)
            .await
            .unwrap();
        assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (1, 0));
        assert!(
            f.logs
                .lock()
                .unwrap()
                .contains(&"engine: observe github.com/acme/web: truncated at 1 PRs".to_string())
        );
    }
);

store_matrix!(
    refresh_delivery_compares_a_followers_landing_commit,
    |store: Arc<dyn Store>| async move {
        let clock = Arc::new(TestClock::new(T0));
        let tasks = TaskService::new(
            store.clone(),
            clock.clone(),
            Duration::minutes(15),
            Duration::hours(2),
            Duration::seconds(90),
        );
        let delivery = DeliveryService::new(store.clone(), clock.clone());
        let owner = IdentityService::resolve(
            &*store,
            &*clock,
            IdentityInput {
                project_key: Some("github.com/acme/web".into()),
                host: "mac".into(),
                harness: "claude-code".into(),
                session: SessionId::new(),
                token: common::token(&*store).await,
                folder: None,
            },
        )
        .await
        .unwrap();
        let p = owner.project.clone().unwrap();
        delivery
            .set_stages(
                &p,
                vec![
                    DeliveryStage::InPr,
                    DeliveryStage::Merged,
                    DeliveryStage::Released,
                ],
            )
            .await
            .unwrap();
        let t = tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id: p.id,
                    title: "t".into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        tasks.claim(&owner, t.id).await.unwrap();
        delivery
            .link_pr(Caller::Human, t.id, "https://github.com/acme/web/pull/5")
            .await
            .unwrap();
        delivery
            .link_pr(Caller::Human, t.id, "https://github.com/acme/web/pull/9")
            .await
            .unwrap();

        // #9 merged into #5's branch, then #5 was squash-merged into main as m9: #9's own merge
        // commit c9 is on no release. The fake forge asserts every compare is with m9.
        let f = fx(store.clone());
        let mut parent = snap("acme/web", 5, "z5", CrState::Merged);
        parent.change.source_branch = "feat/parent".into();
        parent.change.merge_commit_sha = Some("m9".into());
        parent.change.merged_at = Some(T0);
        let mut child = snap("acme/web", 9, "z9", CrState::Merged);
        child.change.source_branch = "feat/child".into();
        child.change.target_branch = "feat/parent".into();
        child.change.merge_commit_sha = Some("c9".into());
        child.change.merged_at = Some(T0 - Duration::minutes(10));
        f.forge
            .ones
            .lock()
            .unwrap()
            .extend([(5, parent), (9, child)]);
        *f.forge.releases.lock().unwrap() = Some(vec![ReleaseSeen {
            id: "release:v2".into(),
            tag: "v2".into(),
            draft: false,
            prerelease: false,
            published_at: Some(T0 + Duration::hours(1)),
            contains: None,
        }]);
        f.forge
            .contains
            .lock()
            .unwrap()
            .insert("v2".to_string(), true);
        enqueue_nudge(&*store, &repo("acme/web"), WorkOrigin::Manual, T0)
            .await
            .unwrap();
        assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (1, 0));
        let s = store
            .pr_snapshot(&repo("acme/web").key(9))
            .await
            .unwrap()
            .unwrap();
        let d = PrSnapshot::from_stored(&s).unwrap().delivery.unwrap();
        assert_eq!(d.commit.as_deref(), Some("m9"));
        assert_eq!(d.releases.unwrap()[0].contains, Some(true));
    }
);

store_matrix!(refresh_delivery_records_contained_release, |store: Arc<
    dyn Store,
>| async move {
    let clock = Arc::new(TestClock::new(T0));
    let tasks = TaskService::new(
        store.clone(),
        clock.clone(),
        Duration::minutes(15),
        Duration::hours(2),
        Duration::seconds(90),
    );
    let delivery = DeliveryService::new(store.clone(), clock.clone());
    let owner = IdentityService::resolve(
        &*store,
        &*clock,
        IdentityInput {
            project_key: Some("github.com/acme/web".into()),
            host: "mac".into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token: common::token(&*store).await,
            folder: None,
        },
    )
    .await
    .unwrap();
    let p = owner.project.clone().unwrap();
    delivery
        .set_stages(
            &p,
            vec![
                DeliveryStage::InPr,
                DeliveryStage::Merged,
                DeliveryStage::Released,
            ],
        )
        .await
        .unwrap();
    let t = tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: p.id,
                title: "t".into(),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    tasks.claim(&owner, t.id).await.unwrap();
    delivery
        .link_pr(Caller::Human, t.id, "https://github.com/acme/web/pull/9")
        .await
        .unwrap();

    let f = fx(store.clone());
    let mut merged = snap("acme/web", 9, "z9", CrState::Merged);
    merged.change.merge_commit_sha = Some("m9".into());
    merged.change.merged_at = Some(T0);
    f.forge.ones.lock().unwrap().insert(9, merged);
    let rel = |tag: &str, at: OffsetDateTime| ReleaseSeen {
        id: format!("release:{tag}"),
        tag: tag.into(),
        draft: false,
        prerelease: false,
        published_at: Some(at),
        contains: None,
    };
    *f.forge.releases.lock().unwrap() = Some(vec![
        rel("v1", T0 - Duration::days(1)),
        rel("v2", T0 + Duration::hours(1)),
        rel("v3", T0 + Duration::hours(2)),
        rel("v4", T0 + Duration::hours(3)),
    ]);
    f.forge
        .contains
        .lock()
        .unwrap()
        .extend([("v2".to_string(), false), ("v3".to_string(), true)]);
    enqueue_nudge(&*store, &repo("acme/web"), WorkOrigin::Manual, T0)
        .await
        .unwrap();
    assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (1, 0));
    // Published before the merge: not a candidate; after the first that contains it: not
    // needed.
    assert_eq!(*f.forge.compared.lock().unwrap(), vec!["v2", "v3"]);
    let read = |store: Arc<dyn Store>| async move {
        let s = store
            .pr_snapshot(&repo("acme/web").key(9))
            .await
            .unwrap()
            .unwrap();
        PrSnapshot::from_stored(&s).unwrap()
    };
    let s = read(store.clone()).await;
    let got: Vec<Option<bool>> = s
        .delivery
        .unwrap()
        .releases
        .unwrap()
        .iter()
        .map(|r| r.contains)
        .collect();
    assert_eq!(got, vec![None, Some(false), Some(true), None]);

    // The next item reuses the stored compares and does not read the PR again.
    f.clock.advance(Duration::minutes(5));
    enqueue_nudge(
        &*store,
        &repo("acme/web"),
        WorkOrigin::Manual,
        f.clock_now(),
    )
    .await
    .unwrap();
    assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (1, 0));
    assert_eq!(f.forge.compared.lock().unwrap().len(), 2);
    assert_eq!(*f.forge.one_calls.lock().unwrap(), vec![9]);
    let s = read(store.clone()).await;
    assert_eq!(s.delivery.unwrap().read_at, f.clock_now());
});

store_matrix!(deployments_failure_keeps_the_release_facts, |store: Arc<
    dyn Store,
>| async move {
    use axle::delivery::engine::decide::release_stage::{deploy_rule, release_rule};
    use axle::delivery::engine::decide::{
        Decision, DeliveryContext, RuleContext, TaskLink, no_extensions,
    };
    use axle::delivery::engine::review::Codex;
    use axle::domain::{DeploySource, ReleaseSource, TaskStatus};

    let owner = link_prs(&store, &[9]).await;
    let p = store.list_projects().await.unwrap().remove(0);
    let mut d = store.get_project_delivery(p.id).await.unwrap().unwrap();
    d.stages = vec![
        DeliveryStage::InPr,
        DeliveryStage::Merged,
        DeliveryStage::Released,
        DeliveryStage::Deployed,
    ];
    d.release_source = ReleaseSource::GithubReleases;
    d.tag_pattern = None;
    d.deploy_source = DeploySource::GithubDeployments;
    d.required_environment = "production".into();
    store.set_project_delivery(&d, None, None).await.unwrap();
    let task = store.delivery_in_flight().await.unwrap()[0].task.id;
    let delivery = DeliveryService::new(store.clone(), Arc::new(TestClock::new(T0)));
    let clock = Arc::new(TestClock::new(T0));
    let tasks = TaskService::new(
        store.clone(),
        clock,
        Duration::minutes(15),
        Duration::hours(2),
        Duration::seconds(90),
    );
    tasks
        .complete(&owner, task, Completion::default())
        .await
        .unwrap();
    let mut reached: Vec<_> = store
        .task_stages(task)
        .await
        .unwrap()
        .into_iter()
        .map(|stage| stage.stage)
        .collect();
    for stage in [DeliveryStage::Merged, DeliveryStage::Released] {
        if !reached.contains(&stage) {
            delivery.advance(task).await.unwrap();
            reached.push(stage);
        }
    }

    let f = fx(store.clone());
    let mut merged = snap("acme/web", 9, "z9", CrState::Merged);
    merged.change.merge_commit_sha = Some("m9".into());
    merged.change.merged_at = Some(T0);
    f.forge.ones.lock().unwrap().insert(9, merged);
    *f.forge.releases.lock().unwrap() = Some(vec![ReleaseSeen {
        id: "release:v1".into(),
        tag: "v1".into(),
        draft: false,
        prerelease: false,
        published_at: Some(T0 + Duration::hours(1)),
        contains: None,
    }]);
    f.forge.contains.lock().unwrap().insert("v1".into(), true);
    // A credential without the Deployments permission: GitHub answers 403.
    *f.forge.deployments_error.lock().unwrap() = Some(ObserveError::MissingPermission {
        credential: "env:AXL_GITHUB_TOKEN".into(),
        permission: Some("deployments".into()),
    });
    enqueue_nudge(&*store, &repo("acme/web"), WorkOrigin::Manual, T0)
        .await
        .unwrap();
    assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (1, 0));

    let stored = store
        .pr_snapshot(&repo("acme/web").key(9))
        .await
        .unwrap()
        .unwrap();
    let s = PrSnapshot::from_stored(&stored).unwrap();
    let view = s.delivery.clone().expect("the delivery view is stored");
    assert_eq!(view.releases.as_ref().unwrap()[0].contains, Some(true));
    assert_eq!(view.releases_error, None);
    assert_eq!(view.deployments, None);
    assert_eq!(
        view.deployments_error.as_deref(),
        Some("missing_permission")
    );
    assert!(
        f.logs
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.starts_with("engine: deployments github.com/acme/web: missing_permission"))
    );

    let dc = DeliveryContext::of(&d);
    let ctx = RuleContext {
        task: Some(TaskLink {
            task_id: uuid::Uuid::nil(),
            status: TaskStatus::Delivering,
            stage: Some(DeliveryStage::Merged),
            completed_at: None,
            live_children: 0,
            expected_prs: None,
            specs_pending: None,
        }),
        review_max_rounds: 3,
        review_timeout: Duration::minutes(30),
        first_round_wait: Duration::minutes(15),
        review_blocking_severity: axle::domain::Severity::P2,
        can_write: false,
        reviewer: &Codex,
        auto_complete: true,
        retarget_stacked: true,
        register_stacks: true,
        stack: &[],
        parents: &[],
        unlinked_parents: &[],
        unread_bases: &[],
        siblings: &[],
        unlinked_siblings: &[],
        stack_members: &[],
        delivery: &dc,
        extensions: no_extensions(),
        auto_merge: axle::delivery::engine::decide::auto_merge::off(),
        stack_order: axle::delivery::engine::decide::stack_order::none(),
    };
    assert!(
        matches!(release_rule(&s, &ctx), Decision::Act(_)),
        "release_stage decides from the release facts"
    );
    assert_eq!(
        deploy_rule(&s, &ctx).reason(),
        "deployments unreadable: missing_permission"
    );
});

store_matrix!(
    observer_records_ok_observation,
    |store: Arc<dyn Store>| async move {
        use axle::store::ObserveOutcome;
        let f = fx(store.clone());
        f.forge.repos.lock().unwrap().insert(
            "acme/web".into(),
            Ok(vec![
                snap("acme/web", 1, "a1", CrState::Open),
                snap("acme/web", 2, "b2", CrState::Open),
            ]),
        );
        *f.forge.truncated.lock().unwrap() = true;
        enqueue_reconcile(&*store, "github.com", T0).await.unwrap();
        // No project qualifies, so queue the repo directly.
        enqueue_nudge(&*store, &repo("acme/web"), WorkOrigin::Manual, T0)
            .await
            .unwrap();
        assert_eq!(f.obs.drain(4, Duration::minutes(10)).await, (1, 0));
        let rows = store.latest_engine_observations().await.unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        let o = &rows[0];
        assert_eq!(o.key, repo("acme/web").key(REPO_WORK));
        assert_eq!(o.outcome, ObserveOutcome::Ok);
        assert_eq!((o.prs_read, o.written), (2, 2));
        assert!(o.truncated);
        assert_eq!(o.reason, WorkReason::Nudge);
        assert_eq!(o.attempt, 0);
        assert_eq!(o.error_class, None);
        assert_eq!(o.finished_at, f.clock_now());
        assert!(o.duration_ms >= 0);
    }
);

store_matrix!(observer_records_failed_observation, |store: Arc<
    dyn Store,
>| async move {
    use axle::store::ObserveOutcome;
    let f = fx(store.clone());
    f.forge.repos.lock().unwrap().insert(
        "acme/web".into(),
        Err(ObserveError::MissingPermission {
            credential: String::new(),
            permission: Some("pull_requests=read".into()),
        }),
    );
    enqueue_nudge(&*store, &repo("acme/web"), WorkOrigin::Manual, T0)
        .await
        .unwrap();
    assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (0, 1));
    let rows = store.latest_engine_observations().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].outcome, ObserveOutcome::Failed);
    assert_eq!(rows[0].error_class.as_deref(), Some("missing_permission"));
    assert!(
        rows[0]
            .error
            .as_deref()
            .unwrap()
            .contains("lacks a permission")
    );
    assert_eq!((rows[0].prs_read, rows[0].written), (0, 0));
    assert_eq!(rows[0].attempt, 0);

    // The retry, once due, logs attempt 1; two rows in all, none counted twice.
    let w = queued(&store, "acme/web").await;
    f.clock.advance(w.not_before - T0);
    assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (0, 1));
    let rows = store.latest_engine_observations().await.unwrap();
    assert_eq!(rows[0].attempt, 1);
    let tally = store
        .engine_observation_tally(T0 - Duration::hours(1))
        .await
        .unwrap();
    assert_eq!(tally.len(), 1);
    assert_eq!(tally[0].count, 2);
});

store_matrix!(
    observer_logs_a_stopped_pass_with_its_progress,
    |store: Arc<dyn Store>| async move {
        use axle::store::ObserveOutcome;
        let f = fx(store.clone());
        f.forge.repos.lock().unwrap().insert(
            "acme/web".into(),
            Ok(vec![
                snap("acme/web", 1, "a1", CrState::Open),
                snap("acme/web", 2, "a2", CrState::Open),
            ]),
        );
        *f.forge.stopped.lock().unwrap() = Some(ObserveError::BudgetCapped {
            until: T0 + Duration::minutes(30),
        });
        enqueue_nudge(&*store, &repo("acme/web"), WorkOrigin::Manual, T0)
            .await
            .unwrap();
        assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (0, 1));
        let rows = store.latest_engine_observations().await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].outcome, ObserveOutcome::Failed);
        assert_eq!(rows[0].error_class.as_deref(), Some("budget_capped"));
        assert_eq!((rows[0].prs_read, rows[0].written), (2, 2));
    }
);

store_matrix!(observer_does_not_log_a_lost_lease, |store: Arc<
    dyn Store,
>| async move {
    // A worker whose lease another worker took over finishes nothing and logs nothing; the
    // one holding the lease logs the item once.
    let f = fx(store.clone());
    enqueue_nudge(&*store, &repo("acme/web"), WorkOrigin::Manual, T0)
        .await
        .unwrap();
    let stale = store
        .claim_engine_work(T0, Duration::minutes(5))
        .await
        .unwrap()
        .unwrap();
    f.clock.advance(Duration::minutes(6));
    assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (1, 0));
    assert!(
        !store
            .finish_engine_work(
                stale.id,
                stale.lease_token.unwrap(),
                axle::store::WorkEnd::Done,
                f.clock_now()
            )
            .await
            .unwrap()
    );
    let tally = store
        .engine_observation_tally(T0 - Duration::hours(1))
        .await
        .unwrap();
    assert_eq!(tally.len(), 1);
    assert_eq!(tally[0].count, 1);
});

#[tokio::test]
async fn a_failed_finish_logs_nothing_and_the_retry_logs_once() {
    use axle::store::ObserveOutcome;
    let (inner, _db) = common::sqlite_store().await;
    let paused = common::pausing_store::PausingStore::new(inner);
    let store: Arc<dyn Store> = paused.clone();
    let f = fx(store.clone());
    f.forge.repos.lock().unwrap().insert(
        "acme/web".into(),
        Err(ObserveError::Query {
            messages: vec!["boom".into()],
        }),
    );
    enqueue_nudge(&*store, &repo("acme/web"), WorkOrigin::Manual, T0)
        .await
        .unwrap();
    // The finish and its log row commit together: a failed finish leaves neither.
    paused.fail_once("finish_engine_work_logged");
    assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (0, 1));
    assert!(store.latest_engine_observations().await.unwrap().is_empty());
    let w = queued(&store, "acme/web").await;
    assert_eq!(
        w.state,
        WorkState::Leased,
        "the lease runs out, not finished"
    );
    // Once the lease runs out the item is claimed again and logged once.
    f.clock.advance(Duration::minutes(6));
    assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (0, 1));
    let rows = store.latest_engine_observations().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].outcome, ObserveOutcome::Failed);
    assert_eq!(rows[0].error_class.as_deref(), Some("query"));
    let tally = store
        .engine_observation_tally(T0 - Duration::hours(1))
        .await
        .unwrap();
    assert_eq!(tally[0].count, 1);
}

#[tokio::test]
async fn an_ok_observe_whose_finish_failed_is_not_counted_finished() {
    let (inner, _db) = common::sqlite_store().await;
    let paused = common::pausing_store::PausingStore::new(inner);
    let store: Arc<dyn Store> = paused.clone();
    let f = fx(store.clone());
    f.forge.repos.lock().unwrap().insert(
        "acme/web".into(),
        Ok(vec![snap("acme/web", 1, "a1", CrState::Open)]),
    );
    enqueue_nudge(&*store, &repo("acme/web"), WorkOrigin::Manual, T0)
        .await
        .unwrap();
    paused.fail_once("finish_engine_work_logged");
    // The observe worked, but the item was not finished: it is not reported as done.
    assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (0, 1));
    assert!(store.latest_engine_observations().await.unwrap().is_empty());
    // Retried after the lease runs out, it finishes and counts once.
    f.clock.advance(Duration::minutes(6));
    assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (1, 0));
}

/// A claimed task in acme/web with `stages`, linked to `prs`.
async fn linked_task(store: &Arc<dyn Store>, stages: Vec<DeliveryStage>, prs: &[i64]) {
    let clock = Arc::new(TestClock::new(T0));
    let tasks = TaskService::new(
        store.clone(),
        clock.clone(),
        Duration::minutes(15),
        Duration::hours(2),
        Duration::seconds(90),
    );
    let delivery = DeliveryService::new(store.clone(), clock.clone());
    let owner = IdentityService::resolve(
        &**store,
        &*clock,
        IdentityInput {
            project_key: Some("github.com/acme/web".into()),
            host: "mac".into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token: common::token(&**store).await,
            folder: None,
        },
    )
    .await
    .unwrap();
    let p = owner.project.clone().unwrap();
    delivery.set_stages(&p, stages).await.unwrap();
    let t = tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: p.id,
                title: "t".into(),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    tasks.claim(&owner, t.id).await.unwrap();
    for n in prs {
        delivery
            .link_pr(
                Caller::Human,
                t.id,
                &format!("https://github.com/acme/web/pull/{n}"),
            )
            .await
            .unwrap();
    }
}

/// PR `n` merged from `source` into `target` as `sha` at `at`.
fn merged_into(n: i64, source: &str, target: &str, sha: &str, at: OffsetDateTime) -> PrSnapshot {
    let mut s = snap("acme/web", n, &format!("h{n}"), CrState::Merged);
    s.change.source_branch = source.into();
    s.change.target_branch = target.into();
    s.change.merge_commit_sha = Some(sha.into());
    s.change.merged_at = Some(at);
    s
}

async fn stored_landing(store: &Arc<dyn Store>, n: i64) -> Option<LandingView> {
    let s = store
        .pr_snapshot(&repo("acme/web").key(n))
        .await
        .unwrap()
        .unwrap();
    PrSnapshot::from_stored(&s).unwrap().landing
}

store_matrix!(
    landing_check_finds_an_unobserved_parents_merge_and_compares_releases_with_it,
    |store: Arc<dyn Store>| async move {
        // signudoc#16: merged into pr/artifacthub-fork, the branch of #17, which no task links
        // and the engine never observed; #17 merged it into main with a merge commit.
        linked_task(
            &store,
            vec![
                DeliveryStage::InPr,
                DeliveryStage::Merged,
                DeliveryStage::Released,
            ],
            &[16],
        )
        .await;
        let f = fx(store.clone());
        f.forge.ones.lock().unwrap().insert(
            16,
            merged_into(
                16,
                "pr/field-navigation-fork",
                "pr/artifacthub-fork",
                "m9",
                T0 - Duration::seconds(14),
            ),
        );
        f.forge
            .landing
            .lock()
            .unwrap()
            .insert("m9".into(), Ok(true));
        let seventeen = LandedVia {
            number: 17,
            merge_commit_sha: Some("m17".into()),
            merged_at: Some(T0),
        };
        f.forge.merged_from.lock().unwrap().insert(
            "pr/artifacthub-fork".into(),
            vec![
                // An older merge of the same branch did not take #16 along.
                LandedVia {
                    number: 3,
                    merge_commit_sha: Some("m3".into()),
                    merged_at: Some(T0 - Duration::days(2)),
                },
                seventeen.clone(),
            ],
        );
        *f.forge.releases.lock().unwrap() = Some(vec![ReleaseSeen {
            id: "release:v2".into(),
            tag: "v2".into(),
            draft: false,
            prerelease: false,
            published_at: Some(T0 + Duration::hours(1)),
            contains: None,
        }]);
        f.forge
            .contains
            .lock()
            .unwrap()
            .insert("v2".to_string(), true);
        enqueue_nudge(&*store, &repo("acme/web"), WorkOrigin::Manual, T0)
            .await
            .unwrap();
        assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (1, 0));
        let v = stored_landing(&store, 16).await.expect("a landing view");
        assert_eq!(v.contained, Some(true));
        assert_eq!(v.commit, "m9");
        assert_eq!(v.default_branch, "main");
        assert_eq!(v.via, Some(seventeen));
        assert_eq!(v.error, None);
        // The release read compared the landing commit (the fake asserts m9).
        let s = store
            .pr_snapshot(&repo("acme/web").key(16))
            .await
            .unwrap()
            .unwrap();
        let d = PrSnapshot::from_stored(&s).unwrap().delivery.unwrap();
        assert_eq!(d.commit.as_deref(), Some("m9"));
        assert_eq!(d.releases.unwrap()[0].contains, Some(true));

        // Contained is final: later items never check it again, and keep the view.
        f.clock.advance(Duration::minutes(5));
        enqueue_nudge(
            &*store,
            &repo("acme/web"),
            WorkOrigin::Manual,
            f.clock_now(),
        )
        .await
        .unwrap();
        assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (1, 0));
        assert_eq!(*f.forge.landing_asked.lock().unwrap(), vec!["m9"]);
        assert_eq!(f.forge.merged_from_asked.lock().unwrap().len(), 1);
        assert_eq!(
            stored_landing(&store, 16).await.and_then(|v| v.contained),
            Some(true)
        );

        // A PR item reading #16 again carries the view onto the new snapshot.
        store
            .enqueue_engine_work(&axle::store::NewEngineWork {
                key: &repo("acme/web").key(16),
                reason: WorkReason::Nudge,
                not_before: f.clock_now(),
                now: f.clock_now(),
                origin: axle::store::WorkOrigin::Reconcile,
                origin_detail: None,
            })
            .await
            .unwrap();
        f.clock.advance(Duration::seconds(1));
        f.forge.ones.lock().unwrap().get_mut(&16).unwrap().taken_at = f.clock_now();
        assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (1, 0));
        let s = store
            .pr_snapshot(&repo("acme/web").key(16))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            s.taken_at,
            f.clock_now(),
            "the PR item wrote a new snapshot"
        );
        assert_eq!(
            stored_landing(&store, 16).await.and_then(|v| v.contained),
            Some(true)
        );
    }
);

store_matrix!(
    landing_check_rechecks_while_false_and_a_failure_stays_with_its_pr,
    |store: Arc<dyn Store>| async move {
        linked_task(
            &store,
            vec![DeliveryStage::InPr, DeliveryStage::Merged],
            &[3, 4, 5],
        )
        .await;
        let f = fx(store.clone());
        let at = T0 - Duration::minutes(5);
        f.forge.ones.lock().unwrap().extend([
            (3, merged_into(3, "feat/a", "feat/x-base", "c3", at)),
            (4, merged_into(4, "feat/b", "feat/y-base", "c4", at)),
            // Straight into main: the walk lands it, nothing is read.
            (5, merged_into(5, "feat/c", "main", "c5", at)),
        ]);
        f.forge.landing.lock().unwrap().extend([
            (
                "c3".to_string(),
                Err(ObserveError::Transient("compare reset".into())),
            ),
            ("c4".to_string(), Ok(false)),
        ]);
        enqueue_nudge(&*store, &repo("acme/web"), WorkOrigin::Manual, T0)
            .await
            .unwrap();
        assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (1, 0));
        let three = stored_landing(&store, 3).await.unwrap();
        assert_eq!(three.contained, None);
        assert_eq!(three.error.as_deref(), Some("transient"));
        let four = stored_landing(&store, 4).await.unwrap();
        assert_eq!((four.contained, four.error), (Some(false), None));
        assert_eq!(stored_landing(&store, 5).await, None);
        // A failed compare reads no merged PRs for that PR; the other PR's are read.
        assert_eq!(
            *f.forge.merged_from_asked.lock().unwrap(),
            vec!["feat/y-base"]
        );
        assert!(
            f.logs
                .lock()
                .unwrap()
                .iter()
                .any(|l| l
                    .starts_with("engine: landing of #3 on main github.com/acme/web: transient")),
            "{:?}",
            f.logs.lock().unwrap()
        );

        // Within LANDING_RECHECK nothing is read again.
        f.clock.advance(Duration::seconds(30));
        enqueue_nudge(
            &*store,
            &repo("acme/web"),
            WorkOrigin::Manual,
            f.clock_now(),
        )
        .await
        .unwrap();
        assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (1, 0));
        assert_eq!(f.forge.landing_asked.lock().unwrap().len(), 2);

        // Later: #4's target branch reached main, and #3's compare works now.
        f.forge
            .landing
            .lock()
            .unwrap()
            .extend([("c3".to_string(), Ok(false)), ("c4".to_string(), Ok(true))]);
        f.clock.advance(Duration::minutes(2));
        enqueue_nudge(
            &*store,
            &repo("acme/web"),
            WorkOrigin::Manual,
            f.clock_now(),
        )
        .await
        .unwrap();
        assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (1, 0));
        assert_eq!(
            stored_landing(&store, 4).await.unwrap().contained,
            Some(true)
        );
        let three = stored_landing(&store, 3).await.unwrap();
        assert_eq!((three.contained, three.error), (Some(false), None));

        // #4 is final; #3 is read again after the next interval.
        f.clock.advance(Duration::minutes(2));
        enqueue_nudge(
            &*store,
            &repo("acme/web"),
            WorkOrigin::Manual,
            f.clock_now(),
        )
        .await
        .unwrap();
        assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (1, 0));
        assert_eq!(
            *f.forge.landing_asked.lock().unwrap(),
            vec!["c3", "c4", "c3", "c4", "c3"]
        );
    }
);

store_matrix!(
    landing_checks_go_to_the_least_recently_checked_prs_first,
    |store: Arc<dyn Store>| async move {
        // 15 merged PRs need a landing check, more than the 10 an item may read, and every
        // check keeps failing. The 5 left out of the first pass must be checked on the next.
        let numbers: Vec<i64> = (1..=15).collect();
        linked_task(
            &store,
            vec![DeliveryStage::InPr, DeliveryStage::Merged],
            &numbers,
        )
        .await;
        let f = fx(store.clone());
        let at = T0 - Duration::minutes(5);
        for n in 1..=15 {
            f.forge.ones.lock().unwrap().insert(
                n,
                merged_into(
                    n,
                    &format!("feat/{n}"),
                    &format!("feat/base-{n}"),
                    &format!("c{n}"),
                    at,
                ),
            );
            f.forge.landing.lock().unwrap().insert(
                format!("c{n}"),
                Err(ObserveError::Transient("compare reset".into())),
            );
        }
        let asked = |range: std::ops::Range<usize>| {
            let mut a = f.forge.landing_asked.lock().unwrap()[range].to_vec();
            a.sort();
            a
        };

        enqueue_nudge(&*store, &repo("acme/web"), WorkOrigin::Manual, T0)
            .await
            .unwrap();
        assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (1, 0));
        let first = asked(0..10);
        assert_eq!(first.len(), 10);
        let mut left: Vec<String> = (1..=15)
            .map(|n| format!("c{n}"))
            .filter(|c| !first.contains(c))
            .collect();
        left.sort();
        assert_eq!(left.len(), 5);

        // The next reconcile: every earlier check has expired, yet the 5 never checked go
        // first; the rest of the allowance goes to the failures checked longest ago.
        f.clock.advance(Duration::minutes(10));
        enqueue_nudge(
            &*store,
            &repo("acme/web"),
            WorkOrigin::Manual,
            f.clock_now(),
        )
        .await
        .unwrap();
        assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (1, 0));
        assert_eq!(f.forge.landing_asked.lock().unwrap().len(), 20);
        assert_eq!(asked(10..15), left);
        for c in &left {
            let n: i64 = c[1..].parse().unwrap();
            let v = stored_landing(&store, n).await.expect("checked");
            assert_eq!(v.read_at, f.clock_now());
            assert_eq!(v.error.as_deref(), Some("transient"));
        }

        // And the pass after: the 5 the second pass left out come before the 10 it read.
        let second_rest = asked(15..20);
        f.clock.advance(Duration::minutes(10));
        enqueue_nudge(
            &*store,
            &repo("acme/web"),
            WorkOrigin::Manual,
            f.clock_now(),
        )
        .await
        .unwrap();
        assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (1, 0));
        let mut third_first: Vec<String> = first
            .iter()
            .filter(|c| !second_rest.contains(c))
            .cloned()
            .collect();
        third_first.sort();
        assert_eq!(asked(20..25), third_first);
    }
);

/// The stored stack view of PR `n` in `acme/web`.
async fn stored_stack(store: &Arc<dyn Store>, n: i64) -> Option<StackView> {
    let row = store
        .pr_snapshot(&repo("acme/web").key(n))
        .await
        .unwrap()
        .unwrap();
    PrSnapshot::from_stored(&row).unwrap().stack
}

store_matrix!(repo_pass_reads_stack_membership_once, |store: Arc<
    dyn Store,
>| async move {
    let f = fx(store.clone());
    f.forge.repos.lock().unwrap().insert(
        "acme/web".into(),
        Ok(vec![
            snap("acme/web", 1, "a1", CrState::Open),
            snap("acme/web", 2, "b2", CrState::Open),
            snap("acme/web", 3, "c3", CrState::Open),
        ]),
    );
    *f.forge.stacks.lock().unwrap() = Some(Ok(StackList {
        stacks: vec![
            ForgeStack {
                number: 9,
                open: true,
                members: vec![1, 2],
            },
            // An older closed stack also naming #2: the open one wins.
            ForgeStack {
                number: 4,
                open: false,
                members: vec![7, 2],
            },
        ],
        complete: true,
    }));
    enqueue_nudge(&*store, &repo("acme/web"), WorkOrigin::Manual, T0)
        .await
        .unwrap();
    assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (1, 0));
    assert_eq!(*f.forge.stacks_asked.lock().unwrap(), 1);
    let two = stored_stack(&store, 2).await.expect("read");
    assert_eq!(two.read_at, T0);
    assert_eq!(
        two.membership,
        Some(StackMembership {
            number: 9,
            position: 2,
            size: 2,
            open: true,
            members: vec![1, 2],
        })
    );
    assert_eq!(
        stored_stack(&store, 1)
            .await
            .unwrap()
            .membership
            .unwrap()
            .position,
        1
    );
    // A complete list without #3: read, and in no stack.
    assert_eq!(stored_stack(&store, 3).await.unwrap().membership, None);
});

store_matrix!(stack_read_failure_carries_the_stored_view, |store: Arc<
    dyn Store,
>| async move {
    let f = fx(store.clone());
    f.forge.repos.lock().unwrap().insert(
        "acme/web".into(),
        Ok(vec![
            snap("acme/web", 1, "a1", CrState::Open),
            snap("acme/web", 2, "b2", CrState::Open),
        ]),
    );
    *f.forge.stacks.lock().unwrap() = Some(Ok(StackList {
        stacks: vec![ForgeStack {
            number: 9,
            open: true,
            members: vec![1],
        }],
        complete: true,
    }));
    enqueue_nudge(&*store, &repo("acme/web"), WorkOrigin::Manual, T0)
        .await
        .unwrap();
    f.obs.drain(1, Duration::minutes(10)).await;
    // The next pass fails its stack read: the snapshots still store, with the views read
    // at T0, and the failure is logged.
    f.clock.advance(Duration::minutes(5));
    *f.forge.stacks.lock().unwrap() = Some(Err(ObserveError::Transient("reset".into())));
    enqueue_nudge(
        &*store,
        &repo("acme/web"),
        WorkOrigin::Manual,
        f.clock_now(),
    )
    .await
    .unwrap();
    assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (1, 0));
    let one = stored_stack(&store, 1).await.unwrap();
    assert_eq!(one.read_at, T0);
    assert_eq!(one.membership.unwrap().number, 9);
    assert_eq!(stored_stack(&store, 2).await.unwrap().membership, None);
    assert!(
        f.logs
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.starts_with("engine: stacks github.com/acme/web: transient"))
    );
    // An incomplete list that does not name #1 leaves its stored view too.
    f.clock.advance(Duration::minutes(5));
    *f.forge.stacks.lock().unwrap() = Some(Ok(StackList {
        stacks: vec![],
        complete: false,
    }));
    enqueue_nudge(
        &*store,
        &repo("acme/web"),
        WorkOrigin::Manual,
        f.clock_now(),
    )
    .await
    .unwrap();
    f.obs.drain(1, Duration::minutes(10)).await;
    assert_eq!(stored_stack(&store, 1).await.unwrap().read_at, T0);
});

// A stack view keeps `since`, the first read that showed its membership, while later reads
// show the same; a changed membership starts it again (`stack_register` keys on it).
store_matrix!(stack_view_since_follows_membership_changes, |store: Arc<
    dyn Store,
>| async move {
    let f = fx(store.clone());
    f.forge.repos.lock().unwrap().insert(
        "acme/web".into(),
        Ok(vec![
            snap("acme/web", 1, "a1", CrState::Open),
            snap("acme/web", 2, "b2", CrState::Open),
        ]),
    );
    let list = |members: Vec<i64>| {
        Some(Ok(StackList {
            stacks: vec![ForgeStack {
                number: 9,
                open: true,
                members,
            }],
            complete: true,
        }))
    };
    *f.forge.stacks.lock().unwrap() = list(vec![1, 2]);
    enqueue_nudge(&*store, &repo("acme/web"), WorkOrigin::Manual, T0)
        .await
        .unwrap();
    f.obs.drain(1, Duration::minutes(10)).await;
    let two = stored_stack(&store, 2).await.unwrap();
    assert_eq!((two.read_at, two.since()), (T0, T0));
    // Read again, unchanged: a new read time, the same `since`.
    f.clock.advance(Duration::minutes(5));
    enqueue_nudge(
        &*store,
        &repo("acme/web"),
        WorkOrigin::Manual,
        f.clock_now(),
    )
    .await
    .unwrap();
    f.obs.drain(1, Duration::minutes(10)).await;
    let two = stored_stack(&store, 2).await.unwrap();
    assert_eq!((two.read_at, two.since()), (f.clock_now(), T0));
    // #2 left the stack: a new membership, a new `since`.
    f.clock.advance(Duration::minutes(5));
    *f.forge.stacks.lock().unwrap() = list(vec![1]);
    enqueue_nudge(
        &*store,
        &repo("acme/web"),
        WorkOrigin::Manual,
        f.clock_now(),
    )
    .await
    .unwrap();
    f.obs.drain(1, Duration::minutes(10)).await;
    let two = stored_stack(&store, 2).await.unwrap();
    assert_eq!(two.membership, None);
    assert_eq!(two.since(), f.clock_now());
    assert_eq!(
        stored_stack(&store, 1).await.unwrap().since(),
        f.clock_now()
    );
});

/// A PR item for `n` in `acme/web`, due at `at`.
async fn enqueue_pr(store: &Arc<dyn Store>, n: i64, at: OffsetDateTime) {
    store
        .enqueue_engine_work(&axle::store::NewEngineWork {
            key: &repo("acme/web").key(n),
            reason: WorkReason::Nudge,
            not_before: at,
            now: at,
            origin: axle::store::WorkOrigin::Reconcile,
            origin_detail: None,
        })
        .await
        .unwrap();
}

/// The stored snapshot of PR `n` in `acme/web`.
async fn stored_snap(store: &Arc<dyn Store>, n: i64) -> PrSnapshot {
    let row = store
        .pr_snapshot(&repo("acme/web").key(n))
        .await
        .unwrap()
        .unwrap();
    PrSnapshot::from_stored(&row).unwrap()
}

// A PR item reads no releases, deployments, landing or stack list: a merged PR keeps the
// stored views, as fresh as the read that wrote them. A read with views of its own (a PR
// item or a repository pass) replaces them.
store_matrix!(
    pr_item_keeps_repo_pass_fields,
    |store: Arc<dyn Store>| async move {
        let f = fx(store.clone());
        let mut bare = snap("acme/web", 9, "z9", CrState::Merged);
        bare.change.merge_commit_sha = Some("m9".into());
        bare.change.merged_at = Some(T0);
        let views = |at: OffsetDateTime, s: &PrSnapshot| {
            let mut s = s.clone();
            s.taken_at = at;
            s.delivery = Some(DeliveryView {
                read_at: at,
                releases: Some(vec![]),
                deployments: None,
                releases_error: None,
                deployments_error: None,
                commit: Some("m9".into()),
            });
            s.landing = Some(LandingView {
                read_at: at,
                commit: "m9".into(),
                default_branch: "main".into(),
                contained: Some(true),
                via: None,
                error: None,
            });
            s.stack = Some(StackView {
                read_at: at,
                membership: None,
                since: Some(at),
            });
            s.mark_full_read(at);
            s
        };
        let mut first = views(T0, &bare);
        first.stale = FieldSet::of(&[SnapField::Delivery]);
        f.forge.ones.lock().unwrap().insert(9, first.clone());
        enqueue_pr(&store, 9, T0).await;
        assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (1, 0));

        // A PR item reads #9 without them: the stored ones stay, with their old stamps.
        f.clock.advance(Duration::minutes(5));
        let now = f.clock_now();
        let mut again = bare.clone();
        again.taken_at = now;
        again.mark_full_read(now);
        f.forge.ones.lock().unwrap().insert(9, again);
        enqueue_pr(&store, 9, now).await;
        assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (1, 0));
        let s = stored_snap(&store, 9).await;
        assert_eq!(s.taken_at, now, "the PR item wrote a new snapshot");
        assert_eq!(s.delivery, first.delivery);
        assert_eq!(s.landing, first.landing);
        assert_eq!(s.stack, first.stack);
        for field in [SnapField::Delivery, SnapField::Landing, SnapField::Stack] {
            assert_eq!(s.fresh_at(field), T0, "{field:?}");
        }
        assert_eq!(s.fresh_at(SnapField::Checks), now);
        assert_eq!(s.stale, FieldSet::of(&[SnapField::Delivery]));

        // A PR item with views of its own stores them.
        f.clock.advance(Duration::minutes(5));
        let now = f.clock_now();
        let own = views(now, &bare);
        f.forge.ones.lock().unwrap().insert(9, own.clone());
        enqueue_pr(&store, 9, now).await;
        assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (1, 0));
        let s = stored_snap(&store, 9).await;
        assert_eq!(
            (&s.delivery, &s.landing, &s.stack),
            (&own.delivery, &own.landing, &own.stack)
        );
        assert_eq!(s.fresh_at(SnapField::Delivery), now);

        // A repository pass replaces them with what it read.
        f.clock.advance(Duration::minutes(5));
        let now = f.clock_now();
        let read = views(now, &bare);
        f.forge
            .repos
            .lock()
            .unwrap()
            .insert("acme/web".into(), Ok(vec![read.clone()]));
        *f.forge.stacks.lock().unwrap() = Some(Ok(StackList {
            stacks: vec![],
            complete: true,
        }));
        enqueue_nudge(&*store, &repo("acme/web"), WorkOrigin::Manual, now)
            .await
            .unwrap();
        assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (1, 0));
        let s = stored_snap(&store, 9).await;
        assert_eq!(s.delivery, read.delivery);
        assert_eq!(s.stack.as_ref().unwrap().read_at, now);
        assert_eq!(s.fresh_at(SnapField::Delivery), now);

        // Views compared for another merge commit are not carried.
        f.clock.advance(Duration::minutes(5));
        let now = f.clock_now();
        let mut other = bare.clone();
        other.change.merge_commit_sha = Some("m10".into());
        other.taken_at = now;
        other.mark_full_read(now);
        f.forge.ones.lock().unwrap().insert(9, other);
        enqueue_pr(&store, 9, now).await;
        assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (1, 0));
        let s = stored_snap(&store, 9).await;
        assert_eq!((s.delivery, s.landing), (None, None));
    }
);

// A PR linked from another project's repository (a registered project without stages of
// its own) is read: the reconcile reads its repository, and the repository pass reads the
// linked PR by its stored repo.
store_matrix!(observer_reads_cross_project_linked_pr, |store: Arc<
    dyn Store,
>| async move {
    let clock = Arc::new(TestClock::new(T0));
    let tasks = TaskService::new(
        store.clone(),
        clock.clone(),
        Duration::minutes(15),
        Duration::hours(2),
        Duration::seconds(90),
    );
    let delivery = DeliveryService::new(store.clone(), clock.clone());
    let owner = IdentityService::resolve(
        &*store,
        &*clock,
        IdentityInput {
            project_key: Some("github.com/acme/web".into()),
            host: "mac".into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token: common::token(&*store).await,
            folder: None,
        },
    )
    .await
    .unwrap();
    let p = owner.project.clone().unwrap();
    delivery
        .set_stages(&p, vec![DeliveryStage::InPr, DeliveryStage::Merged])
        .await
        .unwrap();
    store
        .upsert_project("github.com/hivepipe/saas", "saas", T0)
        .await
        .unwrap();
    let t = tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: p.id,
                title: "t".into(),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    tasks.claim(&owner, t.id).await.unwrap();
    delivery
        .link_pr(
            Caller::Human,
            t.id,
            "https://github.com/HivePipe/saas/pull/1",
        )
        .await
        .unwrap();

    let paths: Vec<String> =
        axle::delivery::engine::queue::qualifying_repos(&*store, "github.com", T0)
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.path)
            .collect();
    assert_eq!(
        paths,
        vec!["acme/web".to_string(), "hivepipe/saas".to_string()]
    );

    // A done task's late link in yet another repository is followed while it settles.
    store
        .upsert_project("github.com/hivepipe/site", "site", T0)
        .await
        .unwrap();
    let done = tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: p.id,
                title: "done".into(),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    tasks.claim(&owner, done.id).await.unwrap();
    tasks
        .complete(&owner, done.id, Default::default())
        .await
        .unwrap();
    // Linked after it was done: a late link.
    clock.advance(Duration::minutes(1));
    delivery
        .link_pr(
            Caller::Human,
            done.id,
            "https://github.com/hivepipe/site/pull/2",
        )
        .await
        .unwrap();
    let paths: Vec<String> =
        axle::delivery::engine::queue::qualifying_repos(&*store, "github.com", T0)
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.path)
            .collect();
    assert_eq!(
        paths,
        vec![
            "acme/web".to_string(),
            "hivepipe/saas".to_string(),
            "hivepipe/site".to_string()
        ]
    );
    // Past the settled window the late link is still followed: it stays in flight until it
    // reaches the project's last stage, and the task stays done.
    let paths: Vec<String> = axle::delivery::engine::queue::qualifying_repos(
        &*store,
        "github.com",
        T0 + Duration::hours(2),
    )
    .await
    .unwrap()
    .into_iter()
    .map(|r| r.path)
    .collect();
    assert!(paths.contains(&"hivepipe/site".to_string()), "{paths:?}");
    assert_eq!(
        store.get_task(done.id).await.unwrap().unwrap().status,
        axle::domain::TaskStatus::Delivering
    );

    let f = fx(store.clone());
    f.forge
        .repos
        .lock()
        .unwrap()
        .insert("hivepipe/saas".into(), Ok(vec![]));
    f.forge
        .ones
        .lock()
        .unwrap()
        .insert(1, snap("hivepipe/saas", 1, "s1", CrState::Open));
    enqueue_nudge(&*store, &repo("hivepipe/saas"), WorkOrigin::Manual, T0)
        .await
        .unwrap();
    f.obs.drain(1, Duration::minutes(10)).await;
    assert_eq!(*f.forge.one_calls.lock().unwrap(), vec![1]);
    assert!(
        store
            .pr_snapshot(&repo("hivepipe/saas").key(1))
            .await
            .unwrap()
            .is_some()
    );
});

/// Queues a PR item for `n` of `acme/web` from `origin`.
async fn queue_pr(store: &Arc<dyn Store>, n: i64, origin: WorkOrigin, now: OffsetDateTime) {
    store
        .enqueue_engine_work(&axle::store::NewEngineWork {
            key: &repo("acme/web").key(n),
            reason: WorkReason::Nudge,
            origin,
            origin_detail: None,
            not_before: now,
            now,
        })
        .await
        .unwrap();
}

async fn gone(store: &Arc<dyn Store>) -> Vec<i64> {
    store
        .repo_prs_gone("github", "github.com", "acme/web")
        .await
        .unwrap()
        .into_iter()
        .map(|(n, _)| n)
        .collect()
}

// A linked PR the repository no longer has is marked gone: the reconcile stops reading it
// (repo and PR items alike) until GONE_RECHECK passes, a webhook naming it reads it at once,
// and a read that finds it clears the mark.
store_matrix!(a_gone_linked_pr_is_not_read_again, |store: Arc<
    dyn Store,
>| async move {
    use axle::clock::Clock;
    use axle::delivery::engine::observe::GONE_RECHECK;
    link_prs(&store, &[9]).await;
    let f = fx(store.clone());
    let web = repo("acme/web");
    let reconcile = |at| enqueue_nudge(&*store, &web, WorkOrigin::Reconcile, at);
    reconcile(T0).await.unwrap();
    assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (1, 0));
    assert_eq!(*f.forge.one_calls.lock().unwrap(), vec![9]);
    assert_eq!(gone(&store).await, vec![9]);

    // The next reconciles, and a rule's read of the PR, leave it alone.
    f.clock.advance(Duration::hours(1));
    reconcile(f.clock.now()).await.unwrap();
    queue_pr(&store, 9, WorkOrigin::Reconcile, f.clock.now()).await;
    assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (2, 0));
    assert_eq!(
        *f.forge.one_calls.lock().unwrap(),
        vec![9],
        "not read again"
    );

    // Once the mark is GONE_RECHECK old, the reconcile reads it once more; still gone.
    f.clock.advance(GONE_RECHECK);
    reconcile(f.clock.now()).await.unwrap();
    assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (1, 0));
    assert_eq!(*f.forge.one_calls.lock().unwrap(), vec![9, 9]);
    assert_eq!(gone(&store).await, vec![9]);

    // Readable again: a webhook naming it reads it at once, stores it and clears the mark.
    f.clock.advance(Duration::minutes(1));
    let mut back = snap("acme/web", 9, "z9", CrState::Open);
    back.taken_at = f.clock.now();
    f.forge.ones.lock().unwrap().insert(9, back);
    queue_pr(&store, 9, WorkOrigin::Webhook, f.clock.now()).await;
    assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (1, 0));
    assert_eq!(*f.forge.one_calls.lock().unwrap(), vec![9, 9, 9]);
    assert!(gone(&store).await.is_empty());
    assert!(
        store
            .pr_snapshot(&repo("acme/web").key(9))
            .await
            .unwrap()
            .is_some()
    );
});

// A PR item whose PR the repository no longer has finishes (no retry) with the PR marked gone, and
// a repository pass that lists the PR open again clears the mark.
store_matrix!(a_gone_pr_item_finishes_and_recovers, |store: Arc<
    dyn Store,
>| async move {
    let f = fx(store.clone());
    queue_pr(&store, 5, WorkOrigin::Webhook, T0).await;
    assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (1, 0));
    assert_eq!(gone(&store).await, vec![5], "observe_one answered none");
    assert!(
        store
            .engine_work(&repo("acme/web").key(5))
            .await
            .unwrap()
            .is_none(),
        "the item finished"
    );
    f.forge.repos.lock().unwrap().insert(
        "acme/web".into(),
        Ok(vec![snap("acme/web", 5, "a5", CrState::Open)]),
    );
    enqueue_nudge(&*store, &repo("acme/web"), WorkOrigin::Reconcile, T0)
        .await
        .unwrap();
    assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (1, 0));
    assert!(gone(&store).await.is_empty());
});

// If the observer cannot store a pass's open PRs, the forge's rotation cursor is put back,
// so the pages that pass read are read again instead of skipped.
#[tokio::test]
async fn a_failed_store_write_rewinds_the_rotation() {
    let (inner, _db) = common::sqlite_store().await;
    let paused = common::pausing_store::PausingStore::new(inner);
    let store: Arc<dyn Store> = paused.clone();
    let f = fx(store.clone());
    f.forge.repos.lock().unwrap().insert(
        "acme/web".into(),
        Ok(vec![snap("acme/web", 1, "a1", CrState::Open)]),
    );
    enqueue_nudge(&*store, &repo("acme/web"), WorkOrigin::Manual, T0)
        .await
        .unwrap();
    paused.fail_once("write_pr_snapshot_merge");
    assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (0, 1));
    assert_eq!(*f.forge.rewinds.lock().unwrap(), 1);

    // A pass whose writes succeed leaves the cursor where the forge put it.
    f.clock.advance(Duration::hours(1));
    assert_eq!(f.obs.drain(1, Duration::minutes(10)).await, (1, 0));
    assert_eq!(*f.forge.rewinds.lock().unwrap(), 1);
}
