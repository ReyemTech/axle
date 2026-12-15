//! Generic released / deployed signals (`DeliveryService::apply_release` and
//! `apply_deploy`), on both backends: matching by task, merge SHA and version, implied
//! stages, another environment, the source switches and duplicate delivery ids.

#[macro_use]
mod common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::delivery::signal::{DeploySignal, ReleaseSignal, TaskRef};
use axle::domain::{
    Actor, DeliveryStage, DeploySource, PrState, Project, ReleaseSource, SessionId, SignalOutcome,
    SignalSource, Task, TaskEventKind, TaskStatus, short_id,
};
use axle::service::delivery::DeliveryService;
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, Completion, NewTask, TaskService};
use axle::store::{PrSnapshot, StageMove, Store};
use time::macros::datetime;

const T0: time::OffsetDateTime = datetime!(2026-11-28 10:00 UTC);
const T1: time::OffsetDateTime = datetime!(2026-11-28 10:02 UTC);
const SHA: &str = "3f2a9c1e0b1c2d3e4f5a6b7c8d9e0f1a2b3c4d5e";

struct Fx {
    store: Arc<dyn Store>,
    clock: Arc<TestClock>,
    tasks: TaskService,
    delivery: DeliveryService,
    owner: Resolved,
    project: Project,
}

impl Fx {
    async fn new(store: Arc<dyn Store>, key: &str, stages: &[DeliveryStage]) -> Self {
        let clock = Arc::new(TestClock::new(T0));
        let tasks = TaskService::new(
            store.clone(),
            clock.clone(),
            time::Duration::minutes(15),
            time::Duration::hours(2),
            time::Duration::seconds(90),
        );
        let delivery = DeliveryService::new(store.clone(), clock.clone());
        let owner = IdentityService::resolve(
            &*store,
            &*clock,
            IdentityInput {
                project_key: Some(key.into()),
                host: "mac".into(),
                harness: "claude-code".into(),
                session: SessionId::new(),
                token: common::token(&*store).await,
                folder: None,
            },
        )
        .await
        .unwrap();
        let project = owner.project.clone().unwrap();
        delivery
            .set_stages(&project, stages.to_vec())
            .await
            .unwrap();
        Fx {
            store,
            clock,
            tasks,
            delivery,
            owner,
            project,
        }
    }

    fn pr_url(&self, n: i64) -> String {
        match axle::delivery::links::repo_of_key(&self.project.key) {
            Some(repo) if self.project.key.starts_with("github.com/") => {
                format!("https://github.com/{repo}/pull/{n}")
            }
            _ => format!("https://{}/-/merge_requests/{n}", self.project.key),
        }
    }

    /// A task with PR `n`, completed into `delivering` (In PR).
    async fn delivering(&self, n: i64) -> Task {
        let t = self
            .tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id: self.project.id,
                    title: format!("t{n}"),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        self.tasks.claim(&self.owner, t.id).await.unwrap();
        self.delivery
            .link_pr(Caller::Human, t.id, &self.pr_url(n))
            .await
            .unwrap();
        self.tasks
            .complete(
                &self.owner,
                t.id,
                Completion {
                    summary: "done".into(),
                    ..Completion::default()
                },
            )
            .await
            .unwrap();
        let t = self.get(&t).await;
        assert_eq!(t.status, TaskStatus::Delivering);
        t
    }

    /// `delivering(n)`, merged as `sha` (the Merged stage reached).
    async fn merged(&self, n: i64, sha: &str) -> Task {
        let t = self.delivering(n).await;
        let repo = axle::delivery::links::repo_of_key(&self.project.key).unwrap();
        self.store
            .update_pr_snapshot(
                &PrSnapshot {
                    repo: repo.to_string(),
                    number: n,
                    state: PrState::Merged,
                    title: "t".into(),
                    head_ref: "feat/a".into(),
                    head_sha: "aa11".into(),
                    base_ref: "main".into(),
                    default_branch: Some("main".into()),
                    merged_at: Some(T1),
                    merge_commit_sha: Some(sha.into()),
                    mergeable: None,
                    opened_at: None,
                },
                T1,
            )
            .await
            .unwrap();
        self.store
            .advance_stage(&StageMove {
                task: t.id,
                to: DeliveryStage::Merged,
                implied: vec![],
                signal_id: None,
                detail: None,
                actor: Actor::Human,
                token: None,
                now: T1,
                unblock: None,
            })
            .await
            .unwrap()
            .unwrap();
        self.get(&t).await
    }

    async fn get(&self, t: &Task) -> Task {
        self.store.get_task(t.id).await.unwrap().unwrap()
    }

    fn release(&self, version: &str) -> ReleaseSignal {
        ReleaseSignal {
            project: self.project.id,
            version: version.into(),
            sha: None,
            url: Some("https://ci.example.com/runs/7".into()),
            tasks: vec![],
            merge_shas: vec![],
            source: SignalSource::Cli,
            delivery_id: None,
        }
    }

    fn deploy(&self, environment: &str, version: &str) -> DeploySignal {
        DeploySignal {
            project: self.project.id,
            environment: environment.into(),
            version: version.into(),
            sha: None,
            url: Some("https://ci.example.com/deploys/9".into()),
            tasks: vec![],
            source: SignalSource::Webhook,
            delivery_id: None,
        }
    }

    async fn sources(&self, release: ReleaseSource, deploy: DeploySource) {
        self.delivery
            .set_sources(&self.project, release, deploy, None, "production")
            .await
            .unwrap();
    }
}

const ALL: &[DeliveryStage] = &DeliveryStage::ALL;

store_matrix!(release_by_task_ids, |store: Arc<dyn Store>| async move {
    let f = Fx::new(store, "github.com/acme/web", ALL).await;
    let a = f.merged(1, SHA).await;
    let b = f
        .merged(2, "bbbbbbbb00000000000000000000000000000000")
        .await;
    let mut r = f.release("v1.4.2");
    r.tasks = vec![TaskRef::Id(a.id), TaskRef::Short(short_id(b.id))];
    let res = f.delivery.apply_release(r).await.unwrap();
    assert_eq!(res.message, "released v1.4.2: 2 tasks moved to Released");
    assert_eq!(res.matched, 2);
    assert_eq!(res.outcome, SignalOutcome::Applied);
    for t in [&a, &b] {
        let t = f.get(t).await;
        assert_eq!(t.delivery_stage, Some(DeliveryStage::Released));
        assert_eq!(t.status, TaskStatus::Delivering);
        let row = f
            .store
            .task_stages(t.id)
            .await
            .unwrap()
            .into_iter()
            .find(|r| r.stage == DeliveryStage::Released)
            .unwrap();
        assert!(!row.implied);
        let detail = row.detail.unwrap();
        assert_eq!(detail["version"], "v1.4.2");
        assert_eq!(detail["url"], "https://ci.example.com/runs/7");
        assert!(row.signal_id.is_some());
    }
    // The version records its tasks; the log records the signal.
    let v = f
        .store
        .get_version(f.project.id, "v1.4.2")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(v.task_ids.len(), 2);
    let log = f.store.recent_signals(f.project.id, 5).await.unwrap();
    assert_eq!(log[0].outcome, SignalOutcome::Applied);
    assert_eq!(log[0].matched, 2);
    assert_eq!(log[0].source, SignalSource::Cli);
    // Reported again: nothing moves, the tasks still match.
    let mut again = f.release("v1.4.2");
    again.tasks = vec![TaskRef::Id(a.id)];
    let res = f.delivery.apply_release(again).await.unwrap();
    assert_eq!(res.message, "released v1.4.2: 0 tasks moved to Released");
});

store_matrix!(release_by_merge_sha, |store: Arc<dyn Store>| async move {
    let f = Fx::new(store, "github.com/acme/web", ALL).await;
    let a = f.merged(1, SHA).await;
    let other = f
        .merged(2, "bbbbbbbb00000000000000000000000000000000")
        .await;
    let mut r = f.release("v2");
    r.sha = Some("3f2a9c1".into());
    let res = f.delivery.apply_release(r).await.unwrap();
    assert_eq!(res.message, "released v2: 1 tasks moved to Released");
    assert_eq!(
        f.get(&a).await.delivery_stage,
        Some(DeliveryStage::Released)
    );
    assert_eq!(
        f.get(&other).await.delivery_stage,
        Some(DeliveryStage::Merged)
    );
    // Exact merge SHAs (the GitHub releases source) match too.
    let mut r = f.release("v3");
    r.merge_shas = vec!["bbbbbbbb00000000000000000000000000000000".into()];
    f.delivery.apply_release(r).await.unwrap();
    assert_eq!(
        f.get(&other).await.delivery_stage,
        Some(DeliveryStage::Released)
    );
});

store_matrix!(release_implies_merged, |store: Arc<dyn Store>| async move {
    let f = Fx::new(store, "github.com/acme/web", ALL).await;
    let t = f.delivering(1).await;
    assert_eq!(t.delivery_stage, Some(DeliveryStage::InPr));
    let mut r = f.release("v1");
    r.tasks = vec![TaskRef::Id(t.id)];
    f.delivery.apply_release(r).await.unwrap();
    let rows = f.store.task_stages(t.id).await.unwrap();
    let merged = rows
        .iter()
        .find(|r| r.stage == DeliveryStage::Merged)
        .unwrap();
    assert!(merged.implied);
    assert_eq!(
        f.get(&t).await.delivery_stage,
        Some(DeliveryStage::Released)
    );
});

store_matrix!(
    release_at_last_stage_delivers,
    |store: Arc<dyn Store>| async move {
        let stages = [
            DeliveryStage::InPr,
            DeliveryStage::Merged,
            DeliveryStage::Released,
        ];
        let f = Fx::new(store, "github.com/acme/web", &stages).await;
        let t = f.merged(1, SHA).await;
        let mut r = f.release("v1");
        r.tasks = vec![TaskRef::Id(t.id)];
        f.delivery.apply_release(r).await.unwrap();
        let t = f.get(&t).await;
        assert_eq!(t.status, TaskStatus::Done);
        assert!(t.done_at.is_some());
    }
);

store_matrix!(deploy_by_version, |store: Arc<dyn Store>| async move {
    let f = Fx::new(store, "github.com/acme/web", ALL).await;
    let a = f.merged(1, SHA).await;
    let mut r = f.release("v1.4.2");
    r.tasks = vec![TaskRef::Id(a.id)];
    f.delivery.apply_release(r).await.unwrap();
    let res = f
        .delivery
        .apply_deploy(f.deploy("production", "v1.4.2"))
        .await
        .unwrap();
    assert_eq!(
        res.message,
        "deployed production v1.4.2: 1 tasks moved to Deployed"
    );
    let t = f.get(&a).await;
    assert_eq!(t.status, TaskStatus::Done);
    assert_eq!(t.delivery_stage, Some(DeliveryStage::Deployed));
    let row = f
        .store
        .task_stages(a.id)
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.stage == DeliveryStage::Deployed)
        .unwrap();
    let detail = row.detail.unwrap();
    assert_eq!(detail["environment"], "production");
    assert_eq!(detail["version"], "v1.4.2");
    assert_eq!(detail["url"], "https://ci.example.com/deploys/9");
    let log = f.store.recent_signals(f.project.id, 1).await.unwrap();
    assert_eq!(log[0].source, SignalSource::Webhook);
    assert_eq!(log[0].environment.as_deref(), Some("production"));
});

store_matrix!(deploy_resolution, |store: Arc<dyn Store>| async move {
    let f = Fx::new(store, "github.com/acme/web", ALL).await;
    let a = f.merged(1, SHA).await;
    let b = f
        .merged(2, "3f2a9c1fffffffffffffffffffffffffffffffff")
        .await;
    let c = f
        .merged(3, "cccccccc00000000000000000000000000000000")
        .await;
    // A version never released moves nothing.
    let res = f
        .delivery
        .apply_deploy(f.deploy("production", "v9.9.9"))
        .await
        .unwrap();
    assert_eq!(res.outcome, SignalOutcome::Unmatched);
    assert_eq!(
        res.message,
        "deployed production v9.9.9: 0 tasks moved (unmatched)"
    );
    let log = f.store.recent_signals(f.project.id, 1).await.unwrap();
    assert_eq!(log[0].outcome, SignalOutcome::Unmatched);
    // A short SHA prefixing two merge SHAs moves both (the reporter named it).
    let res = f
        .delivery
        .apply_deploy(f.deploy("production", "3F2A9C1"))
        .await
        .unwrap();
    assert_eq!(res.matched, 2);
    for t in [&a, &b] {
        assert_eq!(f.get(t).await.delivery_stage, Some(DeliveryStage::Deployed));
    }
    // Released is implied by the deploy.
    let rows = f.store.task_stages(a.id).await.unwrap();
    assert!(
        rows.iter()
            .find(|r| r.stage == DeliveryStage::Released)
            .unwrap()
            .implied
    );
    assert_eq!(f.get(&c).await.delivery_stage, Some(DeliveryStage::Merged));
});

store_matrix!(
    other_environment_is_a_note,
    |store: Arc<dyn Store>| async move {
        let f = Fx::new(store, "github.com/acme/web", ALL).await;
        let a = f.merged(1, SHA).await;
        let res = f
            .delivery
            .apply_deploy(f.deploy("staging", SHA))
            .await
            .unwrap();
        assert_eq!(res.outcome, SignalOutcome::Applied);
        assert_eq!(
            res.message,
            format!("deployed staging {SHA}: 1 tasks noted")
        );
        let t = f.get(&a).await;
        assert_eq!(t.delivery_stage, Some(DeliveryStage::Merged));
        let events = f.store.task_events(a.id).await.unwrap();
        let note = events
            .iter()
            .find(|e| e.kind == TaskEventKind::EnvironmentDeployed)
            .unwrap();
        let p = note.payload.as_ref().unwrap();
        assert_eq!(p["environment"], "staging");
        assert_eq!(p["version"], SHA);
        // `prod` is not `production`; `PRODUCTION` is.
        f.delivery
            .apply_deploy(f.deploy("prod", SHA))
            .await
            .unwrap();
        assert_eq!(f.get(&a).await.delivery_stage, Some(DeliveryStage::Merged));
        f.delivery
            .apply_deploy(f.deploy("PRODUCTION", SHA))
            .await
            .unwrap();
        assert_eq!(
            f.get(&a).await.delivery_stage,
            Some(DeliveryStage::Deployed)
        );
    }
);

store_matrix!(source_none_refused, |store: Arc<dyn Store>| async move {
    let f = Fx::new(store, "github.com/acme/web", ALL).await;
    let a = f.merged(1, SHA).await;
    f.sources(ReleaseSource::None, DeploySource::None).await;
    let mut r = f.release("v1");
    r.tasks = vec![TaskRef::Id(a.id)];
    let res = f.delivery.apply_release(r).await.unwrap();
    assert_eq!(res.outcome, SignalOutcome::Refused);
    assert_eq!(res.message, "releases are turned off for this project");
    let res = f
        .delivery
        .apply_deploy(f.deploy("production", SHA))
        .await
        .unwrap();
    assert_eq!(res.outcome, SignalOutcome::Refused);
    assert_eq!(res.message, "deploys are turned off for this project");
    assert_eq!(f.get(&a).await.delivery_stage, Some(DeliveryStage::Merged));
    let log = f.store.recent_signals(f.project.id, 5).await.unwrap();
    assert_eq!(log.len(), 2);
    assert!(log.iter().all(|s| s.outcome == SignalOutcome::Refused));
    // A GitHub source on does not refuse a generic signal.
    f.sources(
        ReleaseSource::GithubReleases,
        DeploySource::GithubDeployments,
    )
    .await;
    let mut r = f.release("v1");
    r.tasks = vec![TaskRef::Id(a.id)];
    assert_eq!(
        f.delivery.apply_release(r).await.unwrap().outcome,
        SignalOutcome::Applied
    );
});

store_matrix!(duplicate_delivery_id_moves_nothing, |store: Arc<
    dyn Store,
>| async move {
    let f = Fx::new(store, "github.com/acme/web", ALL).await;
    let a = f.merged(1, SHA).await;
    let mut r = f.release("v1");
    r.tasks = vec![TaskRef::Id(a.id)];
    r.delivery_id = Some("ci-run-1".into());
    f.delivery.apply_release(r.clone()).await.unwrap();
    // Even a deploy reusing the id is the same delivery.
    let mut d = f.deploy("production", "v1");
    d.delivery_id = Some("ci-run-1".into());
    let res = f.delivery.apply_deploy(d).await.unwrap();
    assert_eq!(res.outcome, SignalOutcome::Duplicate);
    assert_eq!(res.matched, 0);
    assert_eq!(
        f.get(&a).await.delivery_stage,
        Some(DeliveryStage::Released)
    );
    let res = f.delivery.apply_release(r).await.unwrap();
    assert_eq!(res.outcome, SignalOutcome::Duplicate);
    let log = f.store.recent_signals(f.project.id, 5).await.unwrap();
    assert_eq!(log[0].outcome, SignalOutcome::Duplicate);
    let _ = &f.clock;
});

store_matrix!(
    generic_project_without_github,
    |store: Arc<dyn Store>| async move {
        let f = Fx::new(store, "gitlab.example.com/a/b", ALL).await;
        let t = f.delivering(1).await;
        let mut r = f.release("v1.0.0");
        r.tasks = vec![TaskRef::Short(short_id(t.id))];
        let res = f.delivery.apply_release(r).await.unwrap();
        assert_eq!(res.message, "released v1.0.0: 1 tasks moved to Released");
        // A task of another project is not this project's to move.
        let g = Fx::new(f.store.clone(), "github.com/acme/web", ALL).await;
        let foreign = g.delivering(2).await;
        let mut r = f.release("v1.0.1");
        r.tasks = vec![TaskRef::Id(foreign.id)];
        let res = f.delivery.apply_release(r).await.unwrap();
        assert_eq!(res.outcome, SignalOutcome::Unmatched);
        assert_eq!(
            g.get(&foreign).await.delivery_stage,
            Some(DeliveryStage::InPr)
        );
    }
);

fn service_with_key(store: &Arc<dyn Store>, key: Option<&str>) -> DeliveryService {
    let key = key.map(str::to_string);
    let cfg = axle::config::ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_PUBLIC_URL" => Some("https://axle.example.com".into()),
        "AXL_SECRET_KEY" => key.clone(),
        _ => None,
    })
    .unwrap();
    DeliveryService::from_config(store.clone(), Arc::new(TestClock::new(T0)), &cfg)
}

const KEY_B64: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";

store_matrix!(rotate_keeps_hook_id, |store: Arc<dyn Store>| async move {
    let f = Fx::new(store.clone(), "github.com/acme/web", ALL).await;
    let svc = service_with_key(&store, Some(KEY_B64));
    let (url, secret) = svc.create_hook(&f.project).await.unwrap();
    let hook_id = url
        .strip_prefix("https://axle.example.com/hooks/delivery/")
        .unwrap()
        .to_string();
    assert_eq!(hook_id.len(), 32);
    assert!(secret.starts_with("axd_"));
    let opened = svc.open_hook(&hook_id).await.unwrap().unwrap();
    assert_eq!(opened.0, f.project.id);
    assert_eq!(opened.1, secret.as_bytes());
    let (url2, secret2) = svc.rotate_hook(&f.project).await.unwrap();
    assert_eq!(url2, url);
    assert_ne!(secret2, secret);
    assert_eq!(
        svc.open_hook(&hook_id).await.unwrap().unwrap().1,
        secret2.as_bytes()
    );
    let status = svc.hook_status(&f.project).await.unwrap().unwrap();
    assert_eq!(status.url, Some(url.clone()));
    assert_eq!(
        status.fingerprint,
        axle::delivery::seal::fingerprint(&secret2)
    );
    assert!(svc.delete_hook(&f.project).await.unwrap());
    assert!(svc.open_hook(&hook_id).await.unwrap().is_none());
    assert!(svc.rotate_hook(&f.project).await.is_err());
});

store_matrix!(
    hooks_refused_without_key,
    |store: Arc<dyn Store>| async move {
        let f = Fx::new(store.clone(), "github.com/acme/web", ALL).await;
        let keyed = service_with_key(&store, Some(KEY_B64));
        let (url, _) = keyed.create_hook(&f.project).await.unwrap();
        let hook_id = url.rsplit('/').next().unwrap().to_string();
        let svc = service_with_key(&store, None);
        for err in [
            svc.create_hook(&f.project).await.unwrap_err(),
            svc.rotate_hook(&f.project).await.unwrap_err(),
        ] {
            assert_eq!(err.to_string(), "webhooks need AXL_SECRET_KEY");
        }
        assert_eq!(
            svc.delete_hook(&f.project).await.unwrap_err().to_string(),
            "webhooks need AXL_SECRET_KEY"
        );
        // Without the key no hook opens, and a key that is not the sealing one opens nothing.
        assert!(svc.open_hook(&hook_id).await.unwrap().is_none());
        let other = service_with_key(&store, Some("AQECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8="));
        assert!(other.open_hook(&hook_id).await.unwrap().is_none());
    }
);

store_matrix!(
    secret_not_stored_plain,
    |store: Arc<dyn Store>| async move {
        let f = Fx::new(store.clone(), "github.com/acme/web", ALL).await;
        let svc = service_with_key(&store, Some(KEY_B64));
        let (_, secret) = svc.create_hook(&f.project).await.unwrap();
        let hook = store.hook_for_project(f.project.id).await.unwrap().unwrap();
        let raw = &hook.secret_sealed;
        let needle = secret.as_bytes();
        assert!(!raw.windows(needle.len()).any(|w| w == needle));
        // Nor the random part alone.
        let tail = &needle[4..];
        assert!(!raw.windows(tail.len()).any(|w| w == tail));
        assert_eq!(
            hook.secret_fingerprint,
            axle::delivery::seal::fingerprint(&secret)
        );
    }
);

store_matrix!(unmatched_release_records_version, |store: Arc<
    dyn Store,
>| async move {
    let f = Fx::new(store, "github.com/acme/web", ALL).await;
    // A release that ships no in-flight task is still a known version: a later deploy of it
    // is resolved (to no tasks), and a poller can tell it has seen it.
    let res = f.delivery.apply_release(f.release("v0.9.0")).await.unwrap();
    assert_eq!(res.outcome, SignalOutcome::Unmatched);
    let v = f
        .store
        .get_version(f.project.id, "v0.9.0")
        .await
        .unwrap()
        .unwrap();
    assert!(v.task_ids.is_empty());
    assert_eq!(v.url.as_deref(), Some("https://ci.example.com/runs/7"));
    // A refused release records nothing.
    f.sources(ReleaseSource::None, DeploySource::Generic).await;
    f.delivery.apply_release(f.release("v0.9.1")).await.unwrap();
    assert!(
        f.store
            .get_version(f.project.id, "v0.9.1")
            .await
            .unwrap()
            .is_none()
    );
});

store_matrix!(concurrent_same_delivery_id_applies_once, |store: Arc<
    dyn Store,
>| async move {
    use common::pausing_store::PausingStore;
    let paused = PausingStore::new(store);
    let store: Arc<dyn Store> = paused.clone();
    let f = Fx::new(store.clone(), "github.com/acme/web", ALL).await;
    let a = f.merged(1, SHA).await;
    let svc = Arc::new(DeliveryService::new(store.clone(), f.clock.clone()));
    let mut d = f.deploy("staging", SHA);
    d.delivery_id = Some("ci-run-9".into());
    // The first report is held at its claim of the delivery id (its first write to the
    // signal log); the second runs whole in that window, then the first goes on.
    let mut hold = paused.pause_at("claim_signal");
    let first = {
        let (svc, d) = (svc.clone(), d.clone());
        tokio::spawn(async move { svc.apply_deploy(d).await.unwrap() })
    };
    hold.reached().await;
    let second = svc.apply_deploy(d).await.unwrap();
    hold.resume();
    let first = first.await.unwrap();
    let mut outcomes = vec![first.outcome, second.outcome];
    outcomes.sort_by_key(|o| o.as_str());
    assert_eq!(outcomes, [SignalOutcome::Applied, SignalOutcome::Duplicate]);
    let duplicate = if first.outcome == SignalOutcome::Duplicate {
        &first
    } else {
        &second
    };
    assert_eq!(duplicate.matched, 0);
    // Exactly one report's side effects happened.
    let notes = f
        .store
        .task_events(a.id)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == TaskEventKind::EnvironmentDeployed)
        .count();
    assert_eq!(notes, 1);
    // The log holds the applied row (with its id) and the replay.
    let log = f.store.recent_signals(f.project.id, 5).await.unwrap();
    let applied: Vec<_> = log
        .iter()
        .filter(|s| s.delivery_id.as_deref() == Some("ci-run-9"))
        .collect();
    assert_eq!(applied.len(), 1);
    assert_eq!(applied[0].outcome, SignalOutcome::Applied);
    assert_eq!(applied[0].matched, 1);
    assert_eq!(
        log.iter()
            .filter(|s| s.outcome == SignalOutcome::Duplicate)
            .count(),
        1
    );
});

store_matrix!(
    failed_claim_is_recoverable,
    |store: Arc<dyn Store>| async move {
        use common::pausing_store::PausingStore;
        let paused = PausingStore::new(store);
        let store: Arc<dyn Store> = paused.clone();
        let f = Fx::new(store.clone(), "github.com/acme/web", ALL).await;
        let a = f.merged(1, SHA).await;
        let mut r = f.release("v1.4.2");
        r.tasks = vec![TaskRef::Id(a.id)];
        r.delivery_id = Some("ci-run-3".into());
        // A store error after the claim: nothing moved, and the claim is given back.
        paused.fail_once("record_version");
        assert!(f.delivery.apply_release(r.clone()).await.is_err());
        assert_eq!(f.get(&a).await.delivery_stage, Some(DeliveryStage::Merged));
        // The retry with the same id applies, at once.
        let res = f.delivery.apply_release(r.clone()).await.unwrap();
        assert_eq!(res.outcome, SignalOutcome::Applied);
        assert_eq!(res.matched, 1);
        assert_eq!(
            f.get(&a).await.delivery_stage,
            Some(DeliveryStage::Released)
        );
        // Settled: a third report is a duplicate.
        let res = f.delivery.apply_release(r).await.unwrap();
        assert_eq!(res.outcome, SignalOutcome::Duplicate);
        let log = f.store.recent_signals(f.project.id, 10).await.unwrap();
        let mine: Vec<_> = log
            .iter()
            .filter(|s| s.delivery_id.as_deref() == Some("ci-run-3"))
            .collect();
        assert_eq!(mine.len(), 1);
        assert_eq!(mine[0].outcome, SignalOutcome::Applied);
        assert_eq!(mine[0].matched, 1);
    }
);

store_matrix!(
    abandoned_claim_is_taken_over,
    |store: Arc<dyn Store>| async move {
        use common::pausing_store::PausingStore;
        let paused = PausingStore::new(store);
        let store: Arc<dyn Store> = paused.clone();
        let f = Fx::new(store.clone(), "github.com/acme/web", ALL).await;
        let a = f.merged(1, SHA).await;
        let svc = Arc::new(DeliveryService::new(store.clone(), f.clock.clone()));
        let mut d = f.deploy("staging", SHA);
        d.delivery_id = Some("ci-run-4".into());
        // The first report dies (a restart) after its effects, before it settles its claim.
        let mut hold = paused.pause_at("settle_signal");
        let first = {
            let (svc, d) = (svc.clone(), d.clone());
            tokio::spawn(async move { svc.apply_deploy(d).await })
        };
        hold.reached().await;
        first.abort();
        let _ = first.await;
        // While its claim is live, a retry is a duplicate and adds nothing.
        let res = svc.apply_deploy(d.clone()).await.unwrap();
        assert_eq!(res.outcome, SignalOutcome::Duplicate);
        // Once the claim's lease has run out, a retry takes it over and settles it, without
        // applying anything twice.
        f.clock.advance(time::Duration::minutes(2));
        let res = svc.apply_deploy(d.clone()).await.unwrap();
        assert_eq!(res.outcome, SignalOutcome::Applied);
        assert_eq!(res.matched, 1);
        assert_eq!(
            res.message,
            format!("deployed staging {SHA}: 1 tasks noted")
        );
        let notes = f
            .store
            .task_events(a.id)
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == TaskEventKind::EnvironmentDeployed)
            .count();
        assert_eq!(notes, 1);
        assert_eq!(
            svc.apply_deploy(d).await.unwrap().outcome,
            SignalOutcome::Duplicate
        );
        // A move is not repeated either: a production deploy dies after moving the task.
        let mut p = f.deploy("production", SHA);
        p.delivery_id = Some("ci-run-5".into());
        let mut hold = paused.pause_at("settle_signal");
        let first = {
            let (svc, p) = (svc.clone(), p.clone());
            tokio::spawn(async move { svc.apply_deploy(p).await })
        };
        hold.reached().await;
        first.abort();
        let _ = first.await;
        assert_eq!(f.get(&a).await.status, TaskStatus::Done);
        f.clock.advance(time::Duration::minutes(2));
        let res = svc.apply_deploy(p).await.unwrap();
        assert_eq!(res.outcome, SignalOutcome::Applied);
        assert_eq!(res.matched, 1);
        let deployed = f
            .store
            .task_stages(a.id)
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.stage == DeliveryStage::Deployed)
            .count();
        assert_eq!(deployed, 1);
    }
);

store_matrix!(taken_over_report_writes_nothing_more, |store: Arc<
    dyn Store,
>| async move {
    use common::pausing_store::PausingStore;
    let paused = PausingStore::new(store);
    let store: Arc<dyn Store> = paused.clone();
    let f = Fx::new(store.clone(), "github.com/acme/web", ALL).await;
    let a = f.merged(1, SHA).await;
    let svc = Arc::new(DeliveryService::new(store.clone(), f.clock.clone()));
    let mut d = f.deploy("staging", SHA);
    d.delivery_id = Some("ci-run-6".into());
    // The first report stalls just before writing its note, past its lease.
    let mut hold = paused.pause_at("append_signal_note");
    let first = {
        let (svc, d) = (svc.clone(), d.clone());
        tokio::spawn(async move { svc.apply_deploy(d).await.unwrap() })
    };
    hold.reached().await;
    f.clock.advance(time::Duration::minutes(2));
    // A retry takes the claim over, notes the task and settles.
    let second = svc.apply_deploy(d).await.unwrap();
    assert_eq!(second.outcome, SignalOutcome::Applied);
    assert_eq!(second.matched, 1);
    // The first resumes: its fenced write finds the claim gone, and it stops.
    hold.resume();
    let first = first.await.unwrap();
    assert_eq!(first.outcome, SignalOutcome::Duplicate);
    assert_eq!(first.matched, 0);
    let notes = f
        .store
        .task_events(a.id)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == TaskEventKind::EnvironmentDeployed)
        .count();
    assert_eq!(notes, 1);
    // The row the retry settled keeps its outcome.
    let log = f.store.recent_signals(f.project.id, 5).await.unwrap();
    let mine: Vec<_> = log
        .iter()
        .filter(|s| s.delivery_id.as_deref() == Some("ci-run-6"))
        .collect();
    assert_eq!(mine.len(), 1);
    assert_eq!(mine[0].outcome, SignalOutcome::Applied);
    assert_eq!(mine[0].matched, 1);
});

store_matrix!(
    a_release_unblocks_a_dependent_waiting_for_it,
    |store: Arc<dyn Store>| async move {
        let f = Fx::new(store, "github.com/acme/web", ALL).await;
        let a = f.merged(1, SHA).await;
        let iac = f
            .store
            .upsert_project("github.com/acme/iac", "iac", T1)
            .await
            .unwrap();
        // Another project, and this one publishes releases: the dependent waits for
        // `released` by default, so the merge already done does not free it.
        let dependent = f
            .tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id: iac.id,
                    title: "use the release".into(),
                    blocked_by: vec![a.id],
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(
            f.store.unsatisfied_blockers(dependent.id).await.unwrap()[0].id,
            a.id
        );
        let mut r = f.release("v3.32.0");
        r.tasks = vec![TaskRef::Id(a.id)];
        f.delivery.apply_release(r).await.unwrap();
        assert!(
            f.store
                .unsatisfied_blockers(dependent.id)
                .await
                .unwrap()
                .is_empty()
        );
        let unblocked: Vec<_> = f
            .store
            .task_events(dependent.id)
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == TaskEventKind::Unblocked)
            .collect();
        assert_eq!(unblocked.len(), 1);
        let note = unblocked[0].note.clone().unwrap();
        assert!(
            note.contains("is released as `v3.32.0` (`https://ci.example.com/runs/7`)"),
            "{note}"
        );
        let payload = unblocked[0].payload.clone().unwrap();
        assert_eq!(payload["version"], "v3.32.0");
        assert_eq!(payload["stage"], "released");
    }
);

// A task with PRs in two repositories moves only on the delivery engine's own evidence (a
// GitHub signal naming it, sent once every repository shipped): a generic report cannot
// tell which repository it shipped, so it leaves the task, and a single-repository task in
// the same report moves as before.
store_matrix!(
    generic_signals_leave_a_cross_repository_task,
    |store: Arc<dyn Store>| async move {
        let f = Fx::new(store, "github.com/acme/web", ALL).await;
        f.store
            .upsert_project("github.com/acme/api", "api", T1)
            .await
            .unwrap();
        let both = f.delivering(1).await;
        f.delivery
            .link_pr(Caller::Human, both.id, "https://github.com/acme/api/pull/9")
            .await
            .unwrap();
        f.store
            .advance_stage(&StageMove {
                task: both.id,
                to: DeliveryStage::Merged,
                implied: vec![],
                signal_id: None,
                detail: None,
                actor: Actor::Human,
                token: None,
                now: T1,
                unblock: None,
            })
            .await
            .unwrap()
            .unwrap();
        let single = f
            .merged(2, "bbbbbbbb00000000000000000000000000000000")
            .await;
        let mut r = f.release("v1");
        r.tasks = vec![TaskRef::Id(both.id), TaskRef::Id(single.id)];
        let res = f.delivery.apply_release(r).await.unwrap();
        assert_eq!(
            res.message,
            "released v1: 1 tasks moved to Released; 1 task with PRs in several \
             repositories left to the delivery engine"
        );
        assert_eq!(
            f.get(&both).await.delivery_stage,
            Some(DeliveryStage::Merged)
        );
        assert_eq!(
            f.get(&single).await.delivery_stage,
            Some(DeliveryStage::Released)
        );
        // Not recorded with the version either, so a deploy naming it leaves the task too.
        let v = f
            .store
            .get_version(f.project.id, "v1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(v.task_ids, vec![single.id]);
        f.store
            .update_pr_snapshot(
                &PrSnapshot {
                    repo: "acme/web".into(),
                    number: 1,
                    state: PrState::Merged,
                    title: "t".into(),
                    head_ref: "feat/a".into(),
                    head_sha: "aa11".into(),
                    base_ref: "main".into(),
                    default_branch: Some("main".into()),
                    merged_at: Some(T1),
                    merge_commit_sha: Some(SHA.into()),
                    mergeable: None,
                    opened_at: None,
                },
                T1,
            )
            .await
            .unwrap();
        // A merge SHA match alone, even from GitHub, does not name the task.
        let mut by_sha = f.release("v1.1");
        by_sha.sha = Some(SHA[..7].into());
        by_sha.source = SignalSource::Github;
        f.delivery.apply_release(by_sha).await.unwrap();
        assert_eq!(
            f.get(&both).await.delivery_stage,
            Some(DeliveryStage::Merged)
        );
        let mut d = f.deploy("production", SHA);
        d.tasks = vec![TaskRef::Id(both.id)];
        f.delivery.apply_deploy(d).await.unwrap();
        assert_eq!(
            f.get(&both).await.delivery_stage,
            Some(DeliveryStage::Merged)
        );
        // The engine's own signal names the task: it moves.
        let mut engine = f.release("v2");
        engine.tasks = vec![TaskRef::Id(both.id)];
        engine.source = SignalSource::Github;
        let res = f.delivery.apply_release(engine).await.unwrap();
        assert_eq!(res.message, "released v2: 1 tasks moved to Released");
        assert_eq!(
            f.get(&both).await.delivery_stage,
            Some(DeliveryStage::Released)
        );
        let mut d = f.deploy("production", "v2");
        d.source = SignalSource::Github;
        d.tasks = vec![TaskRef::Id(both.id)];
        f.delivery.apply_deploy(d).await.unwrap();
        assert_eq!(
            f.get(&both).await.delivery_stage,
            Some(DeliveryStage::Deployed)
        );
    }
);
