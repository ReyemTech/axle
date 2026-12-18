//! Store behaviour of generic delivery signals, on both backends: released versions, the
//! merge-SHA and short-id lookups, the signal log and the webhook hooks.

use crate::common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::domain::{
    DeliverySignal, DeliveryStage, DeliveryVersion, PrState, Project, SessionId, SignalKind,
    SignalOutcome, SignalSource, Task, TaskId, TaskStatus, short_id,
};
use axle::service::delivery::DeliveryService;
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, NewTask, TaskService};
use axle::store::{DeliveryHook, PrSnapshot, Store};
use time::macros::datetime;
use uuid::Uuid;

const T0: time::OffsetDateTime = datetime!(2026-11-28 10:00 UTC);
const T1: time::OffsetDateTime = datetime!(2026-11-28 10:02 UTC);
const T2: time::OffsetDateTime = datetime!(2026-11-28 10:05 UTC);

#[allow(dead_code)] // Part of the fixture's shape even where no test reads it.
pub struct Sx {
    pub store: Arc<dyn Store>,
    pub tasks: TaskService,
    pub delivery: DeliveryService,
    pub owner: Resolved,
    pub project: Project,
}

impl Sx {
    pub async fn new(store: Arc<dyn Store>, key: &str) -> Self {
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
            .set_stages(&project, DeliveryStage::ALL.to_vec())
            .await
            .unwrap();
        Sx {
            store,
            tasks,
            delivery,
            owner,
            project,
        }
    }

    pub async fn task_in(&self, project: &Project, title: &str) -> Task {
        self.tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id: project.id,
                    title: title.into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap()
    }

    /// A task of `project` (a github.com key) linked to PR `n`, merged as `sha`.
    pub async fn merged_in(&self, project: &Project, n: i64, sha: &str) -> Task {
        let t = self.task_in(project, &format!("t{n}")).await;
        let repo = axle::delivery::links::repo_of_key(&project.key).unwrap();
        self.delivery
            .link_pr(
                Caller::Human,
                t.id,
                &format!("https://github.com/{repo}/pull/{n}"),
            )
            .await
            .unwrap();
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
        t
    }
}

fn version(
    project: &Project,
    v: &str,
    at: time::OffsetDateTime,
    tasks: &[TaskId],
) -> DeliveryVersion {
    DeliveryVersion {
        project_id: project.id,
        version: v.into(),
        commit_sha: None,
        url: Some(format!("https://ci.example.com/{v}")),
        released_at: at,
        task_ids: tasks.to_vec(),
    }
}

store_matrix!(
    version_record_and_merge_ids,
    |store: Arc<dyn Store>| async move {
        let s = Sx::new(store, "github.com/acme/web").await;
        let (a, b, c) = (TaskId::new(), TaskId::new(), TaskId::new());
        assert!(
            s.store
                .record_version(&version(&s.project, "v1.4.2", T0, &[a, b]))
                .await
                .unwrap()
        );
        // A repeat keeps its row (url, time) and gains the new task ids.
        let mut again = version(&s.project, "v1.4.2", T2, &[b, c]);
        again.url = Some("https://other.example.com".into());
        assert!(!s.store.record_version(&again).await.unwrap());
        let read = s
            .store
            .get_version(s.project.id, "v1.4.2")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(read.released_at, T0);
        assert_eq!(read.url.as_deref(), Some("https://ci.example.com/v1.4.2"));
        assert_eq!(read.task_ids, vec![a, b, c]);
        assert!(
            s.store
                .get_version(s.project.id, "v9")
                .await
                .unwrap()
                .is_none()
        );
        // Versions are per project.
        let other = s
            .store
            .upsert_project("github.com/acme/api", "api", T0)
            .await
            .unwrap();
        assert!(
            s.store
                .get_version(other.id, "v1.4.2")
                .await
                .unwrap()
                .is_none()
        );
    }
);

store_matrix!(latest_versions_order, |store: Arc<dyn Store>| async move {
    let s = Sx::new(store, "github.com/acme/web").await;
    for (v, at) in [("v1", T0), ("v3", T2), ("v2", T1)] {
        s.store
            .record_version(&version(&s.project, v, at, &[]))
            .await
            .unwrap();
    }
    let latest = s.store.latest_versions(s.project.id, 2).await.unwrap();
    let names: Vec<&str> = latest.iter().map(|v| v.version.as_str()).collect();
    assert_eq!(names, ["v3", "v2"]);
});

store_matrix!(merge_sha_prefix, |store: Arc<dyn Store>| async move {
    let s = Sx::new(store, "github.com/acme/web").await;
    let full = "3f2a9c1e0b1c2d3e4f5a6b7c8d9e0f1a2b3c4d5e";
    let hit = s.merged_in(&s.project, 1, full).await;
    let twin = s
        .merged_in(&s.project, 2, "3f2a9c1fffffffffffffffffffffffffffffffff")
        .await;
    let _miss = s
        .merged_in(&s.project, 3, "aaaaaaa000000000000000000000000000000000")
        .await;
    let closed = s
        .merged_in(&s.project, 4, "3f2a9c1e99999999999999999999999999999999")
        .await;
    s.tasks.cancel(Caller::Human, closed.id).await.unwrap();
    let other = s
        .store
        .upsert_project("github.com/acme/api", "api", T0)
        .await
        .unwrap();
    let _elsewhere = s.merged_in(&other, 5, full).await;

    let found = s
        .store
        .tasks_by_merge_sha(s.project.id, "3f2a9c1e")
        .await
        .unwrap();
    assert_eq!(found, vec![hit.id]);
    let mut both = s
        .store
        .tasks_by_merge_sha(s.project.id, "3f2a9c1")
        .await
        .unwrap();
    both.sort();
    let mut want = vec![hit.id, twin.id];
    want.sort();
    assert_eq!(both, want);
    assert_eq!(
        s.store
            .tasks_by_merge_sha(s.project.id, full)
            .await
            .unwrap(),
        vec![hit.id]
    );
    assert!(
        s.store
            .tasks_by_merge_sha(s.project.id, "bbbbbbb")
            .await
            .unwrap()
            .is_empty()
    );
});

store_matrix!(short_id_lookup, |store: Arc<dyn Store>| async move {
    let s = Sx::new(store, "github.com/acme/web").await;
    let t = s.task_in(&s.project, "a").await;
    let short = short_id(t.id);
    assert_eq!(
        s.store
            .task_by_short_id(s.project.id, &short)
            .await
            .unwrap(),
        Some(t.id)
    );
    let other = s
        .store
        .upsert_project("github.com/acme/api", "api", T0)
        .await
        .unwrap();
    assert_eq!(
        s.store.task_by_short_id(other.id, &short).await.unwrap(),
        None
    );
    assert_eq!(
        s.store
            .task_by_short_id(s.project.id, "axl-00000000")
            .await
            .unwrap(),
        None
    );
});

fn signal(project: &Project, at: time::OffsetDateTime, version: &str) -> DeliverySignal {
    DeliverySignal {
        id: Uuid::now_v7(),
        project_id: project.id,
        kind: SignalKind::Released,
        source: SignalSource::Cli,
        version: Some(version.into()),
        sha: None,
        environment: None,
        url: None,
        delivery_id: None,
        outcome: SignalOutcome::Unmatched,
        matched: 0,
        received_at: at,
    }
}

store_matrix!(recent_signals_order, |store: Arc<dyn Store>| async move {
    let s = Sx::new(store, "github.com/acme/web").await;
    for (at, v) in [(T0, "v1"), (T2, "v3"), (T1, "v2")] {
        s.store
            .insert_signal(&signal(&s.project, at, v))
            .await
            .unwrap();
    }
    let other = s
        .store
        .upsert_project("github.com/acme/api", "api", T0)
        .await
        .unwrap();
    s.store
        .insert_signal(&signal(&other, T2, "x"))
        .await
        .unwrap();
    let recent = s.store.recent_signals(s.project.id, 2).await.unwrap();
    let names: Vec<_> = recent.iter().map(|r| r.version.clone().unwrap()).collect();
    assert_eq!(names, ["v3", "v2"]);
    assert_eq!(recent[0].outcome, SignalOutcome::Unmatched);
    // A delivery id already logged is found.
    let mut d = signal(&s.project, T2, "v4");
    d.delivery_id = Some("ci-1".into());
    s.store.insert_signal(&d).await.unwrap();
    assert!(s.store.signal_seen(s.project.id, "ci-1").await.unwrap());
    assert!(!s.store.signal_seen(s.project.id, "ci-2").await.unwrap());
    assert!(!s.store.signal_seen(other.id, "ci-1").await.unwrap());
    let _ = TaskStatus::Done;
});

store_matrix!(hook_store_round_trip, |store: Arc<dyn Store>| async move {
    let s = Sx::new(store, "github.com/acme/web").await;
    assert!(
        s.store
            .hook_for_project(s.project.id)
            .await
            .unwrap()
            .is_none()
    );
    let hook = DeliveryHook {
        project_id: s.project.id,
        hook_id: "0123456789abcdef0123456789abcdef".into(),
        secret_sealed: vec![1, 2, 3, 0, 255],
        secret_fingerprint: "ba7816bf".into(),
        created_at: T0,
        rotated_at: None,
    };
    s.store.put_hook(&hook).await.unwrap();
    assert_eq!(
        s.store.hook_for_project(s.project.id).await.unwrap(),
        Some(hook.clone())
    );
    assert_eq!(
        s.store.hook_by_id(&hook.hook_id).await.unwrap(),
        Some(hook.clone())
    );
    assert!(s.store.hook_by_id("ffff").await.unwrap().is_none());
    // A replacement keeps `created_at`.
    let rotated = DeliveryHook {
        secret_sealed: vec![9; 40],
        secret_fingerprint: "00000000".into(),
        created_at: T2,
        rotated_at: Some(T2),
        ..hook.clone()
    };
    s.store.put_hook(&rotated).await.unwrap();
    let read = s.store.hook_by_id(&hook.hook_id).await.unwrap().unwrap();
    assert_eq!(read.created_at, T0);
    assert_eq!(read.rotated_at, Some(T2));
    assert_eq!(read.secret_sealed, vec![9; 40]);
    assert!(s.store.delete_hook(s.project.id).await.unwrap());
    assert!(!s.store.delete_hook(s.project.id).await.unwrap());
    assert!(s.store.hook_by_id(&hook.hook_id).await.unwrap().is_none());
});
