//! The engine's release and deploy effects go through the signal service, as the old
//! poller's did: versions record their tasks, every task of one release moves, a released
//! task joins later versions, and a deploy to another environment is only noted.

use crate::common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::delivery::engine::decide::{Action, ActionKind, RuleId};
use axle::delivery::engine::model::{
    DeliveryView, DeployState, DeploymentSeen, PrSnapshot, ReleaseSeen,
};
use axle::delivery::engine::perform::{PerformTarget, Performed, Performer, ServicePerformer};
use axle::delivery::engine::registry::ActionHandlers;
use axle::domain::{
    DeliveryStage, DeploySource, ReleaseSource, SessionId, TaskEventKind, TaskId, TaskStatus,
};
use axle::service::delivery::DeliveryService;
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, Completion, NewTask, TaskService};
use axle::store::{PrKey, Store};
use time::Duration;
use time::OffsetDateTime;
use time::macros::datetime;

const T0: OffsetDateTime = datetime!(2026-12-09 9:00 UTC);

struct Fx {
    store: Arc<dyn Store>,
    delivery: Arc<DeliveryService>,
    project: axle::domain::Project,
    tasks: Vec<TaskId>,
    svc: TaskService,
    owner: Resolved,
    clock: Arc<TestClock>,
}

async fn fx(store: Arc<dyn Store>) -> Fx {
    let clock = Arc::new(TestClock::new(T0));
    let tasks = TaskService::new(
        store.clone(),
        clock.clone(),
        Duration::minutes(15),
        Duration::hours(2),
        Duration::seconds(90),
    );
    let delivery = Arc::new(DeliveryService::new(store.clone(), clock.clone()));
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
    let project = owner.project.clone().unwrap();
    delivery
        .set_stages(
            &project,
            vec![
                DeliveryStage::InPr,
                DeliveryStage::Merged,
                DeliveryStage::Released,
                DeliveryStage::Deployed,
            ],
        )
        .await
        .unwrap();
    delivery
        .set_sources(
            &project,
            ReleaseSource::GithubReleases,
            DeploySource::GithubDeployments,
            None,
            "production",
        )
        .await
        .unwrap();
    let mut ids = Vec::new();
    for n in [9, 10] {
        let t = tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id: project.id,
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
                &format!("https://github.com/acme/web/pull/{n}"),
            )
            .await
            .unwrap();
        ids.push(t.id);
    }
    Fx {
        store,
        delivery,
        project,
        tasks: ids,
        svc: tasks,
        owner,
        clock,
    }
}

fn snapshot(n: i64, delivery: DeliveryView) -> PrSnapshot {
    let mut s: PrSnapshot = serde_json::from_value(serde_json::json!({
        "repo": {"forge": "github", "host": "github.com", "path": "acme/web"},
        "change": {
            "number": n, "state": "merged", "draft": false, "title": "t",
            "author": {"login": "octo", "bot": false},
            "source_branch": format!("feat/{n}"), "target_branch": "main",
            "default_branch": "main", "head_sha": format!("head{n}"), "base_sha": "base",
            "mergeable": null, "merge_state": "unknown", "commits": [],
            "commits_complete": true, "files": [], "files_complete": true,
            "patch_hash": null, "merge_commit_sha": format!("merge{n}"),
            "merged_at": "2026-12-09T08:00:00Z", "merge_method": null
        },
        "checks": {"rollup": "none", "items": [], "complete": true},
        "reviews": {"items": []},
        "threads": {"items": [], "complete": true},
        "conversation": {"comments": [], "complete": true},
        "taken_at": "2026-12-09T09:00:00Z",
        "observed_with": "env:AXL_GITHUB_TOKEN"
    }))
    .unwrap();
    s.delivery = Some(delivery);
    s
}

fn release(id: &str, tag: &str, contains: Option<bool>) -> ReleaseSeen {
    ReleaseSeen {
        id: id.into(),
        tag: tag.into(),
        draft: false,
        prerelease: false,
        published_at: Some(T0),
        contains,
    }
}

fn deployment(id: &str, env: &str, sha: &str) -> DeploymentSeen {
    DeploymentSeen {
        id: id.into(),
        environment: env.into(),
        sha: sha.into(),
        created_at: T0,
        state: DeployState::Success,
        url: None,
        contains: Some(true),
    }
}

impl Fx {
    async fn perform(&self, i: usize, kind: ActionKind, snap: &PrSnapshot) -> Performed {
        let task = self.store.get_task(self.tasks[i]).await.unwrap().unwrap();
        let pr = self.store.task_pr(task.id).await.unwrap().unwrap();
        let key = PrKey {
            forge: "github".into(),
            host: "github.com".into(),
            repo_path: "acme/web".into(),
            number: snap.change.number,
        };
        let p = ServicePerformer::new(self.delivery.clone(), None, Arc::new(ActionHandlers::new()));
        let rule = match kind {
            ActionKind::AdvanceMerged { .. } => RuleId::STAGE_MERGED,
            ActionKind::AdvanceReleased { .. } => RuleId::RELEASE_STAGE,
            _ => RuleId::DEPLOY_STAGE,
        };
        p.perform(
            &Action {
                rule,
                kind,
                idempotency_key: "k".into(),
                reason: "test".into(),
            },
            &PerformTarget {
                key: &key,
                head_sha: &snap.change.head_sha,
                task: &task,
                pr: &pr,
                snapshot: snap,
                review_max_rounds: 5,
                resumed_from: None,
            },
        )
        .await
    }

    async fn stage(&self, i: usize) -> Option<DeliveryStage> {
        self.store
            .get_task(self.tasks[i])
            .await
            .unwrap()
            .unwrap()
            .delivery_stage
    }

    async fn merge_both(&self) {
        for (i, n) in [(0, 9), (1, 10)] {
            let s = snapshot(n, view(vec![], vec![]));
            let got = self
                .perform(
                    i,
                    ActionKind::AdvanceMerged {
                        sha: Some(format!("merge{n}")),
                    },
                    &s,
                )
                .await;
            assert!(matches!(got, Performed::Sent(_)), "{got:?}");
        }
    }
}

fn view(releases: Vec<ReleaseSeen>, deployments: Vec<DeploymentSeen>) -> DeliveryView {
    DeliveryView {
        read_at: T0,
        releases: Some(releases),
        deployments: Some(deployments),
        releases_error: None,
        deployments_error: None,
        commit: None,
    }
}

fn released(r: ReleaseSeen) -> ActionKind {
    ActionKind::AdvanceReleased {
        version: r.tag,
        release: r.id,
    }
}

store_matrix!(two_tasks_in_one_release_both_move, |store| async move {
    let f = fx(store).await;
    f.merge_both().await;
    let r1 = release("release:1", "v1", Some(true));
    for (i, n) in [(0, 9), (1, 10)] {
        let s = snapshot(n, view(vec![r1.clone()], vec![]));
        let got = f.perform(i, released(r1.clone()), &s).await;
        assert!(matches!(got, Performed::Sent(_)), "{got:?}");
        assert_eq!(f.stage(i).await, Some(DeliveryStage::Released));
        // The release page, built from the repo and tag, rides on the stage's detail.
        let rows = f.store.task_stages(f.tasks[i]).await.unwrap();
        let row = rows
            .iter()
            .find(|r| r.stage == DeliveryStage::Released)
            .unwrap();
        assert_eq!(
            row.detail.as_ref().and_then(|d| d["url"].as_str()),
            Some("https://github.com/acme/web/releases/tag/v1")
        );
    }
    let v = f
        .store
        .get_version(f.project.id, "v1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(v.task_ids.len(), 2);
    // Again: a duplicate that moves nothing.
    let s = snapshot(9, view(vec![r1.clone()], vec![]));
    let got = f.perform(0, released(r1), &s).await;
    assert!(matches!(got, Performed::Skipped(_)), "{got:?}");
});

store_matrix!(
    released_task_carried_into_a_later_version,
    |store| async move {
        let f = fx(store).await;
        f.merge_both().await;
        let r1 = release("release:1", "v1", Some(true));
        let r2 = release("release:2", "v2", Some(true));
        let r3 = release("release:3", "v3-hotfix", Some(false));
        let s = snapshot(9, view(vec![r1.clone()], vec![]));
        f.perform(0, released(r1.clone()), &s).await;
        let s = snapshot(9, view(vec![r1, r3, r2.clone()], vec![]));
        let got = f.perform(0, released(r2), &s).await;
        assert!(matches!(got, Performed::Sent(_)), "{got:?}");
        assert_eq!(f.stage(0).await, Some(DeliveryStage::Released));
        let v2 = f
            .store
            .get_version(f.project.id, "v2")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(v2.task_ids, vec![f.tasks[0]]);
        assert!(
            f.store
                .get_version(f.project.id, "v3-hotfix")
                .await
                .unwrap()
                .is_none()
        );
    }
);

store_matrix!(
    deploy_moves_and_another_environment_is_noted,
    |store| async move {
        let f = fx(store).await;
        f.merge_both().await;
        let r1 = release("release:1", "v1", Some(true));
        let s = snapshot(9, view(vec![r1.clone()], vec![]));
        f.perform(0, released(r1.clone()), &s).await;
        let staging = deployment("deployment:7", "staging", "merge9");
        let prod = deployment("deployment:8", "production", "aaaa");
        let s = snapshot(9, view(vec![r1], vec![staging, prod]));
        let got = f
            .perform(
                0,
                ActionKind::AdvanceDeployed {
                    environment: "staging".into(),
                    deployment: "deployment:7".into(),
                },
                &s,
            )
            .await;
        assert!(matches!(got, Performed::Sent(_)), "{got:?}");
        assert_eq!(f.stage(0).await, Some(DeliveryStage::Released));
        let noted = f
            .store
            .task_events(f.tasks[0])
            .await
            .unwrap()
            .iter()
            .filter(|e| e.kind == TaskEventKind::EnvironmentDeployed)
            .count();
        assert_eq!(noted, 1);
        let got = f
            .perform(
                0,
                ActionKind::AdvanceDeployed {
                    environment: "production".into(),
                    deployment: "deployment:8".into(),
                },
                &s,
            )
            .await;
        assert!(matches!(got, Performed::Sent(_)), "{got:?}");
        assert_eq!(f.stage(0).await, Some(DeliveryStage::Deployed));
    }
);

// A done task's late-linked PR is delivered as usual: its merge, release and deploy move the
// task's stage, and the task stays done.
store_matrix!(
    done_task_late_link_moves_through_stages,
    |store| async move {
        let mut f = fx(store).await;
        let t = f
            .svc
            .create(
                Caller::Human,
                NewTask {
                    project_id: f.project.id,
                    title: "done first".into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        f.svc.claim(&f.owner, t.id).await.unwrap();
        let done = f
            .svc
            .complete(&f.owner, t.id, Completion::default())
            .await
            .unwrap();
        assert_eq!(done.status, TaskStatus::Done);
        // Linked after it was done: a late link.
        f.clock.advance(Duration::minutes(1));
        f.delivery
            .link_pr(Caller::Human, t.id, "https://github.com/acme/web/pull/11")
            .await
            .unwrap();
        f.tasks.push(t.id);
        let status = |f: &Fx| {
            let store = f.store.clone();
            async move { store.get_task(t.id).await.unwrap().unwrap().status }
        };
        assert_eq!(f.stage(2).await, Some(DeliveryStage::InPr));

        let s = snapshot(11, view(vec![], vec![]));
        let got = f
            .perform(
                2,
                ActionKind::AdvanceMerged {
                    sha: Some("merge11".into()),
                },
                &s,
            )
            .await;
        assert!(matches!(got, Performed::Sent(_)), "{got:?}");
        assert_eq!(f.stage(2).await, Some(DeliveryStage::Merged));
        assert_eq!(status(&f).await, TaskStatus::Delivering);

        let r1 = release("release:1", "v1", Some(true));
        let s = snapshot(11, view(vec![r1.clone()], vec![]));
        let got = f.perform(2, released(r1.clone()), &s).await;
        assert!(matches!(got, Performed::Sent(_)), "{got:?}");
        assert_eq!(f.stage(2).await, Some(DeliveryStage::Released));
        assert_eq!(status(&f).await, TaskStatus::Delivering);

        let prod = deployment("deployment:9", "production", "merge11");
        let s = snapshot(11, view(vec![r1], vec![prod]));
        let got = f
            .perform(
                2,
                ActionKind::AdvanceDeployed {
                    environment: "production".into(),
                    deployment: "deployment:9".into(),
                },
                &s,
            )
            .await;
        assert!(matches!(got, Performed::Sent(_)), "{got:?}");
        assert_eq!(f.stage(2).await, Some(DeliveryStage::Deployed));
        assert_eq!(status(&f).await, TaskStatus::Done);
        let delivered = f
            .store
            .task_events(t.id)
            .await
            .unwrap()
            .iter()
            .filter(|e| e.kind == TaskEventKind::Delivered)
            .count();
        assert_eq!(delivered, 1, "the late link completes a new delivery cycle");
    }
);

#[test]
fn release_url_encodes_the_tag() {
    use axle::delivery::engine::model::{ForgeKind, ForgeRepo};
    use axle::delivery::engine::perform::release_url;
    let repo = ForgeRepo {
        forge: ForgeKind::Github,
        host: "ghe.example.com".into(),
        path: "acme/web".into(),
    };
    assert_eq!(
        release_url(&repo, "web/v1.0#rc?1").as_deref(),
        Some("https://ghe.example.com/acme/web/releases/tag/web%2Fv1.0%23rc%3F1")
    );
}

/// An open task in `project` whose PR `n` merged and whose own stage reached Merged, but
/// whose status never moved: what a skipped state change leaves behind.
async fn stranded(f: &Fx, project: axle::domain::ProjectId, n: i64) -> TaskId {
    use axle::domain::{Actor, PrLinkedBy, PrState};
    use axle::store::{LinkPrRequest, NewTaskPr, PrSnapshot as StoredPr, StageMove};
    let t = f
        .svc
        .create(
            Caller::Human,
            NewTask {
                project_id: project,
                title: format!("s{n}"),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    f.store
        .link_pr(&LinkPrRequest {
            task: t.id,
            pr: NewTaskPr {
                repo: "acme/web".into(),
                number: Some(n),
                url: format!("https://github.com/acme/web/pull/{n}"),
                linked_by: PrLinkedBy::Agent,
                project_id: None,
            },
            actor: Actor::Human,
            token: None,
            now: T0,
        })
        .await
        .unwrap();
    f.store
        .update_pr_snapshot(
            &StoredPr {
                repo: "acme/web".into(),
                number: n,
                state: PrState::Merged,
                title: "t".into(),
                head_ref: format!("feat/{n}"),
                head_sha: format!("head{n}"),
                base_ref: "main".into(),
                default_branch: Some("main".into()),
                merged_at: Some(T0),
                merge_commit_sha: None,
                mergeable: None,
                opened_at: None,
            },
            T0,
        )
        .await
        .unwrap();
    f.store
        .advance_stage(&StageMove {
            task: t.id,
            to: DeliveryStage::Merged,
            implied: Vec::new(),
            signal_id: None,
            detail: None,
            actor: Actor::Human,
            token: None,
            now: T0,
            unblock: None,
        })
        .await
        .unwrap()
        .expect("the stage moves");
    t.id
}

store_matrix!(complete_released_is_bounded_and_gated, |store| async move {
    let f = fx(store).await;
    let stages = vec![DeliveryStage::InPr, DeliveryStage::Merged];
    f.delivery
        .set_stages(&f.project, stages.clone())
        .await
        .unwrap();
    // A second project with `delivery.auto_complete` off.
    let off = IdentityService::resolve(
        &*f.store,
        &*f.clock,
        IdentityInput {
            project_key: Some("github.com/acme/api".into()),
            host: "mac".into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token: common::token(&*f.store).await,
            folder: None,
        },
    )
    .await
    .unwrap()
    .project
    .unwrap();
    f.delivery.set_stages(&off, stages).await.unwrap();
    f.store
        .put_setting(
            axle::settings::SettingScope::Project(off.id),
            "delivery.auto_complete",
            Some(&serde_json::json!(false)),
            "human",
            T0,
        )
        .await
        .unwrap();
    let gated = stranded(&f, off.id, 100).await;
    let mut ids = Vec::new();
    for n in 101..160 {
        ids.push(stranded(&f, f.project.id, n).await);
    }

    assert_eq!(f.delivery.complete_released().await.unwrap(), 50);
    assert_eq!(f.delivery.complete_released().await.unwrap(), 9);
    assert_eq!(f.delivery.complete_released().await.unwrap(), 0);
    for id in ids {
        let t = f.store.get_task(id).await.unwrap().unwrap();
        assert_eq!(t.status, TaskStatus::Done);
    }
    let t = f.store.get_task(gated).await.unwrap().unwrap();
    assert_eq!(t.status, TaskStatus::Open);
});

store_matrix!(
    expected_prs_holds_release_that_skips_merged,
    |store| async move {
        let f = fx(store).await;
        f.delivery
            .set_stages(
                &f.project,
                vec![DeliveryStage::InPr, DeliveryStage::Released],
            )
            .await
            .unwrap();
        let id = f.tasks[0];
        f.svc
            .edit_with_options(&f.owner, id, None, None, None, false, Some(Some(3)))
            .await
            .unwrap();
        let r = release("release:1", "v1", Some(true));
        let s = snapshot(9, view(vec![r.clone()], vec![]));
        f.perform(0, released(r), &s).await;
        assert_eq!(f.stage(0).await, Some(DeliveryStage::InPr));
        assert_eq!(f.delivery.complete_released().await.unwrap(), 0);
        assert!(
            f.store
                .task_stages(id)
                .await
                .unwrap()
                .iter()
                .all(|row| row.stage == DeliveryStage::InPr)
        );
    }
);
