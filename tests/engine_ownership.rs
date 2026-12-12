//! End to end, the engine owns the rules the old poller had: the rule pass decides from the
//! stored snapshots and the real performer acts once, through the delivery service and (for
//! forge writes) a `GithubClient` against the scripted GitHub stub: a stacked retarget, the
//! Released and Deployed stages, and the `@codex review` comment.

#[macro_use]
mod common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::delivery::engine::log::LogSink;
use axle::delivery::engine::model::PrSnapshot;
use axle::delivery::engine::perform::ServicePerformer;
use axle::delivery::engine::registry::ActionHandlers;
use axle::delivery::engine::review::Codex;
use axle::delivery::engine::rules::RulePass;
use axle::delivery::github::client::GithubClient;
use axle::delivery::github::credentials::{
    ByPurpose, GithubCredentials, GithubProviders, SecretToken, StaticToken,
};
use axle::domain::{
    DeliveryStage, DeploySource, MessageKind, ReleaseSource, SessionId, TaskId, TaskStatus,
};
use axle::service::delivery::DeliveryService;
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, NewTask, TaskService};
use axle::store::{SnapshotWrite, Store};
use common::github_stub::{GithubStub, StubResponse};
use serde_json::json;
use time::Duration;
use time::OffsetDateTime;
use time::macros::datetime;

const T0: OffsetDateTime = datetime!(2026-12-09 9:00 UTC);
const CODEX: &str = "chatgpt-codex-connector[bot]";

struct Fx {
    store: Arc<dyn Store>,
    clock: Arc<TestClock>,
    delivery: Arc<DeliveryService>,
    tasks: TaskService,
    owner: Resolved,
    project: axle::domain::Project,
    stub: GithubStub,
}

async fn fx(store: Arc<dyn Store>, stages: Vec<DeliveryStage>) -> Fx {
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
    delivery.set_stages(&project, stages).await.unwrap();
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
    Fx {
        store,
        clock,
        delivery,
        tasks,
        owner,
        project,
        stub: GithubStub::start().await,
    }
}

impl Fx {
    async fn task_with_pr(&self, n: i64) -> TaskId {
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
            .link_pr(
                Caller::Human,
                t.id,
                &format!("https://github.com/acme/web/pull/{n}"),
            )
            .await
            .unwrap();
        t.id
    }

    /// Stores `s` as the engine's snapshot and writes its PR row (as an observation does).
    async fn observed(&self, s: &PrSnapshot) {
        let key = s.key();
        let json = s.to_json();
        self.store
            .upsert_pr_snapshot(&SnapshotWrite {
                key: &key,
                head_sha: &s.change.head_sha,
                base_sha: &s.change.base_sha,
                state: s.change.state.as_str(),
                draft: s.change.draft,
                ci: s.checks.rollup.as_str(),
                merge_state: s.change.merge_state.as_str(),
                patch_hash: s.change.patch_hash.as_deref(),
                snapshot: &json,
                credential: "env:AXL_GITHUB_TOKEN",
                taken_at: s.taken_at,
            })
            .await
            .unwrap();
        self.delivery
            .apply_change(&axle::delivery::engine::project::row_snapshot(s))
            .await
            .unwrap();
    }

    /// The engine's live rule pass with a write credential and a writer on the stub.
    fn pass(&self) -> RulePass {
        let token: Arc<dyn GithubCredentials> =
            Arc::new(StaticToken(Some(SecretToken::new("ghp_w".into()))));
        let write: Arc<dyn GithubCredentials> = Arc::new(ByPurpose(GithubProviders {
            read: token.clone(),
            merge: Some(token),
        }));
        let writer = Arc::new(GithubClient::new(
            self.stub.url.clone(),
            write.clone(),
            self.store.clone(),
            self.clock.clone(),
        ));
        let performer = Arc::new(ServicePerformer::new(
            self.delivery.clone(),
            Some(writer),
            Arc::new(ActionHandlers::new()),
        ));
        let log: LogSink = Arc::new(|_| {});
        RulePass::new(
            self.store.clone(),
            self.clock.clone(),
            "github.com".into(),
            Some(write),
            Arc::new(Codex),
            log,
        )
        .with_live(performer)
    }

    async fn notes(&self, task: TaskId, prefix: &str) -> Vec<String> {
        self.store
            .task_thread(task)
            .await
            .unwrap()
            .into_iter()
            .filter(|m| m.kind == MessageKind::System)
            .filter(|m| m.subject.as_deref().is_some_and(|s| s.starts_with(prefix)))
            .map(|m| m.body)
            .collect()
    }

    async fn stage(&self, task: TaskId) -> Option<DeliveryStage> {
        self.store
            .get_task(task)
            .await
            .unwrap()
            .unwrap()
            .delivery_stage
    }
}

fn snap(n: i64, head: &str, extra: serde_json::Value) -> PrSnapshot {
    let mut v = json!({
        "repo": {"forge": "github", "host": "github.com", "path": "acme/web"},
        "change": {
            "number": n, "state": "open", "draft": false, "title": format!("t{n}"),
            "author": {"login": "octo", "bot": false},
            "source_branch": format!("feat/{n}"), "target_branch": "main",
            "default_branch": "main", "head_sha": head, "base_sha": "base",
            "mergeable": true, "merge_state": "clean", "commits": [],
            "commits_complete": true, "files": [], "files_complete": true,
            "patch_hash": null, "merge_commit_sha": null, "merged_at": null,
            "merge_method": null
        },
        "checks": {"rollup": "passing", "items": [], "complete": true},
        "reviews": {"items": []},
        "threads": {"items": [], "complete": true},
        "conversation": {"comments": [], "complete": true},
        "taken_at": "2026-12-09T09:00:00Z",
        "observed_with": "env:AXL_GITHUB_TOKEN"
    });
    merge(&mut v, extra);
    serde_json::from_value(v).unwrap()
}

fn merge(a: &mut serde_json::Value, b: serde_json::Value) {
    match (a, b) {
        (serde_json::Value::Object(a), serde_json::Value::Object(b)) => {
            for (k, v) in b {
                merge(a.entry(k).or_insert(serde_json::Value::Null), v);
            }
        }
        (a, b) => *a = b,
    }
}

fn merged(n: i64, source: &str, target: &str, sha: &str) -> PrSnapshot {
    snap(
        n,
        &format!("head{n}"),
        json!({"change": {
            "state": "merged", "source_branch": source, "target_branch": target,
            "merge_commit_sha": sha, "merged_at": "2026-12-09T08:00:00Z",
            "merge_method": "merge_commit", "mergeable": null, "merge_state": "unknown"
        }}),
    )
}

store_matrix!(
    stack_retarget_is_sent_once_by_the_engine,
    |store| async move {
        let f = fx(store, vec![DeliveryStage::InPr, DeliveryStage::Merged]).await;
        let parent = f.task_with_pr(8).await;
        let child = f.task_with_pr(9).await;
        f.stub.on(
            "PATCH",
            "/repos/acme/web/pulls/9",
            vec![StubResponse::ok(json!({}))],
        );
        f.observed(&merged(8, "feat/8", "main", "m8")).await;
        let kid = snap(
            9,
            "kkkk1111",
            json!({"change": {"target_branch": "feat/8"}}),
        );
        f.observed(&kid).await;
        let pass = f.pass();
        pass.run().await;
        f.clock.advance(Duration::minutes(1));
        pass.run().await;
        let patches: Vec<_> = f
            .stub
            .requests()
            .into_iter()
            .filter(|r| r.method == "PATCH")
            .collect();
        assert_eq!(patches.len(), 1, "{patches:?}");
        assert!(
            patches[0].body.contains("\"base\":\"main\""),
            "{}",
            patches[0].body
        );
        let notes = f
            .notes(child, "Stacked PR #9 retargeted after parent PR #8 merged")
            .await;
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].contains("no rebase is needed"), "{}", notes[0]);
        let _ = parent;
    }
);

store_matrix!(release_stage_moves_by_the_engine, |store| async move {
    let f = fx(
        store,
        vec![
            DeliveryStage::InPr,
            DeliveryStage::Merged,
            DeliveryStage::Released,
            DeliveryStage::Deployed,
        ],
    )
    .await;
    let a = f.task_with_pr(9).await;
    let b = f.task_with_pr(10).await;
    for (n, t) in [(9, a), (10, b)] {
        let mut s = merged(n, &format!("feat/{n}"), "main", &format!("m{n}"));
        s.delivery = Some(
            serde_json::from_value(json!({
                "read_at": "2026-12-09T09:00:00Z",
                "releases": [{"id": "release:1", "tag": "v1.0.0", "draft": false,
                              "prerelease": false, "published_at": "2026-12-09T08:30:00Z",
                              "contains": true}],
                "deployments": []
            }))
            .unwrap(),
        );
        f.observed(&s).await;
        let _ = t;
    }
    let pass = f.pass();
    // First pass: Merged (and the merge completes the claimed tasks); next: Released.
    pass.run().await;
    f.clock.advance(Duration::minutes(1));
    pass.run().await;
    for t in [a, b] {
        assert_eq!(f.stage(t).await, Some(DeliveryStage::Released), "{t}");
    }
    let v = f
        .store
        .get_version(f.project.id, "v1.0.0")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(v.task_ids.len(), 2);
    let t = f.store.get_task(a).await.unwrap().unwrap();
    assert_eq!(t.status, TaskStatus::Delivering);
});

store_matrix!(deploy_stage_moves_by_the_engine, |store| async move {
    let f = fx(
        store,
        vec![
            DeliveryStage::InPr,
            DeliveryStage::Merged,
            DeliveryStage::Deployed,
        ],
    )
    .await;
    let a = f.task_with_pr(9).await;
    let mut s = merged(9, "feat/9", "main", "m9");
    s.delivery = Some(
        serde_json::from_value(json!({
            "read_at": "2026-12-09T09:00:00Z",
            "releases": [],
            "deployments": [{"id": "deployment:5", "environment": "production",
                             "sha": "d5", "created_at": "2026-12-09T08:40:00Z",
                             "state": "success", "url": null, "contains": true}]
        }))
        .unwrap(),
    );
    f.observed(&s).await;
    let pass = f.pass();
    pass.run().await;
    f.clock.advance(Duration::minutes(1));
    pass.run().await;
    assert_eq!(f.stage(a).await, Some(DeliveryStage::Deployed));
    let t = f.store.get_task(a).await.unwrap().unwrap();
    assert_eq!(t.status, TaskStatus::Done, "Deployed is the last stage");
});

store_matrix!(
    codex_review_comment_is_posted_to_github,
    |store| async move {
        let f = fx(store, vec![DeliveryStage::InPr, DeliveryStage::Merged]).await;
        let t = f.task_with_pr(9).await;
        f.stub.on(
            "POST",
            "/repos/acme/web/issues/9/comments",
            vec![StubResponse::json(201, json!({"id": 1}))],
        );
        // Codex's last round (on an older commit) had findings, every thread is resolved, CI
        // passes and the head moved: round 2 is due.
        let s = snap(
            9,
            "bbbb2222",
            json!({
                "reviews": {"items": [{
                    "reviewer": {"login": CODEX, "bot": true}, "access": "none",
                    "verdict": "commented", "head_sha": "aaaa1111",
                    "submitted_at": "2026-12-09T08:00:00Z", "comments": 2
                }]},
                "threads": {"items": [{
                    "resolved": true, "outdated": false, "path": "src/a.rs", "line": 3,
                    "first": {"id": "n1", "author": {"login": CODEX, "bot": true},
                              "body": "fix", "created_at": "2026-12-09T08:00:00Z", "url": null}
                }], "complete": true}
            }),
        );
        f.observed(&s).await;
        let pass = f.pass();
        pass.run().await;
        f.clock.advance(Duration::minutes(1));
        pass.run().await;
        let posts: Vec<_> = f
            .stub
            .requests()
            .into_iter()
            .filter(|r| r.method == "POST")
            .collect();
        assert_eq!(posts.len(), 1, "{posts:?}");
        assert!(posts[0].body.contains("@codex review"), "{}", posts[0].body);
        assert_eq!(posts[0].authorization.as_deref(), Some("Bearer ghp_w"));
        let pr = f.store.task_pr(t).await.unwrap().unwrap();
        assert_eq!(pr.review_marks.requested_head.as_deref(), Some("bbbb2222"));
    }
);
