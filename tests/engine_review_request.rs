//! Service-level guards for disabling outbound review requests.

use crate::common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::delivery::github::client::GithubClient;
use axle::delivery::github::credentials::{SecretToken, StaticToken};
use axle::domain::{DeliveryStage, MessageKind, SessionId, Task, TaskId};
use axle::service::delivery::DeliveryService;
use axle::service::identity::{IdentityInput, IdentityService};
use axle::service::tasks::{Caller, NewTask, TaskService};
use axle::settings::SettingScope;
use axle::store::Store;
use time::Duration;
use time::macros::datetime;

const NOW: time::OffsetDateTime = datetime!(2026-12-09 9:00 UTC);
const URL: &str = "https://github.com/acme/web/pull/9";

struct Fx {
    store: Arc<dyn Store>,
    clock: Arc<TestClock>,
    delivery: Arc<DeliveryService>,
    task: TaskId,
}

async fn fx(store: Arc<dyn Store>) -> Fx {
    let clock = Arc::new(TestClock::new(NOW));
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
        .set_stages(&project, vec![DeliveryStage::InPr, DeliveryStage::Merged])
        .await
        .unwrap();
    let task = tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: project.id,
                title: "review request disabled".into(),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    tasks.claim(&owner, task.id).await.unwrap();
    delivery.link_pr(Caller::Human, task.id, URL).await.unwrap();
    store
        .update_pr_snapshot(
            &axle::store::PrSnapshot {
                repo: "acme/web".into(),
                number: 9,
                state: axle::domain::PrState::Open,
                title: task.title.clone(),
                head_ref: "feat/review".into(),
                head_sha: "aaaaaaaa1".into(),
                base_ref: "main".into(),
                default_branch: Some("main".into()),
                merged_at: None,
                merge_commit_sha: None,
                mergeable: Some("clean".into()),
                opened_at: None,
            },
            NOW,
        )
        .await
        .unwrap();
    Fx {
        store,
        clock,
        delivery,
        task: task.id,
    }
}

impl Fx {
    async fn task(&self) -> Task {
        self.store.get_task(self.task).await.unwrap().unwrap()
    }

    async fn pr(&self) -> axle::domain::TaskPr {
        self.store.task_pr(self.task).await.unwrap().unwrap()
    }
}

store_matrix!(
    disabled_review_requests_have_no_post_or_fallback_note,
    |store: Arc<dyn Store>| async move {
        let f = fx(store).await;
        let task = f.task().await;
        let pr = f.pr().await;
        axle::service::settings::set(
            &*f.store,
            f.clock.now(),
            SettingScope::Project(task.project_id),
            "review.request_as",
            &serde_json::json!("none"),
        )
        .await
        .unwrap();

        let client = GithubClient::new(
            "https://api.github.com".into(),
            Arc::new(StaticToken(Some(SecretToken::new("ghp_dummy".into())))),
            f.store.clone(),
            f.clock.clone(),
        );
        let request = f
            .delivery
            .request_round(&client, &task, &pr, "aaaaaaaa1", 2)
            .await
            .unwrap();
        assert_eq!(
            request,
            axle::service::delivery::review_rounds::Requested::Lost
        );
        let rerequest = f
            .delivery
            .rerequest_round(&client, &task, &pr, "aaaaaaaa1", 2)
            .await
            .unwrap();
        assert_eq!(
            rerequest,
            axle::service::delivery::review_rounds::Requested::Lost
        );
        assert!(
            !f.delivery
                .review_round_wanted(&task, &pr, "aaaaaaaa1", 2, 5, None)
                .await
                .unwrap()
        );

        let pr = f.pr().await;
        assert!(pr.review_marks.requested_head.is_none());
        assert!(
            f.store
                .task_thread(f.task)
                .await
                .unwrap()
                .iter()
                .all(|m| m.kind != MessageKind::System
                    || m.subject.as_deref() != Some("Review round needed on PR #9"))
        );
    }
);

store_matrix!(failed_rerequest_keeps_the_unanswered_round, |store: Arc<
    dyn Store,
>| async move {
    use axle::store::{ReviewMark, ReviewMarkWrite, SpanLane};
    let f = fx(store).await;
    let task = f.task().await;
    assert!(
        f.store
            .mark_review(&ReviewMarkWrite {
                at: NOW,
                task: f.task,
                repo: "acme/web".into(),
                number: 9,
                mark: ReviewMark::Request {
                    head: "aaaaaaaa1".into(),
                    rounds: 1,
                },
                note: None,
            })
            .await
            .unwrap()
    );
    f.clock.advance(Duration::minutes(30));
    let pr = f.pr().await;
    // Nothing listens here: the post fails.
    let client = GithubClient::new(
        "http://127.0.0.1:9".into(),
        Arc::new(StaticToken(Some(SecretToken::new("ghp_dummy".into())))),
        f.store.clone(),
        f.clock.clone(),
    );
    let rerequest = f
        .delivery
        .rerequest_round(&client, &task, &pr, "aaaaaaaa1", 2)
        .await
        .unwrap();
    assert!(matches!(
        rerequest,
        axle::service::delivery::review_rounds::Requested::Failed(_)
    ));
    let rounds: Vec<_> = f
        .store
        .task_spans(f.task)
        .await
        .unwrap()
        .into_iter()
        .filter(|s| s.lane == SpanLane::Review)
        .map(|s| (s.started_at, s.ended_at))
        .collect();
    assert_eq!(rounds, [(NOW, None)]);
});

/// Stored `review_rounds` 1 and `review.max_rounds` 5, then the head moves to `bbbbbbbb2`
/// (a changed patch) after Codex's round on `aaaaaaaa1` (clean, or with one resolved P1
/// thread). The `review_round` rule decides on the snapshot and its request is posted to a
/// stub; returns the posted comment and the stored `review_rounds` after it.
async fn request_after_round(f: &Fx, clean: bool) -> (String, i64) {
    use axle::delivery::engine::decide::{
        Action, ActionKind, Decision, DeliveryContext, Extensions, RuleContext, TaskLink,
        auto_merge, review_round, stack_order,
    };
    use axle::delivery::engine::model::PrSnapshot;
    use axle::delivery::engine::review::Codex;
    use axle::service::delivery::review_rounds::RoundAsk;
    use axle::store::{PrKey, ReviewMark, ReviewMarkWrite};
    use common::github_stub::{GithubStub, StubResponse};
    use serde_json::json;

    const COMMENTS: &str = "/repos/acme/web/issues/9/comments";
    let task = f.task().await;
    axle::service::settings::set(
        &*f.store,
        f.clock.now(),
        SettingScope::Project(task.project_id),
        "review.max_rounds",
        &json!(5),
    )
    .await
    .unwrap();
    // Round 1 was Axle's request on `aaaaaaaa1`.
    assert!(
        f.store
            .mark_review(&ReviewMarkWrite {
                at: NOW,
                task: f.task,
                repo: "acme/web".into(),
                number: 9,
                mark: ReviewMark::Request {
                    head: "aaaaaaaa1".into(),
                    rounds: 1,
                },
                note: None,
            })
            .await
            .unwrap()
    );
    f.clock.advance(Duration::hours(1));
    let row = axle::store::PrSnapshot {
        repo: "acme/web".into(),
        number: 9,
        state: axle::domain::PrState::Open,
        title: task.title.clone(),
        head_ref: "feat/review".into(),
        head_sha: "bbbbbbbb2".into(),
        base_ref: "main".into(),
        default_branch: Some("main".into()),
        merged_at: None,
        merge_commit_sha: None,
        mergeable: Some("clean".into()),
        opened_at: None,
    };
    f.store
        .update_pr_snapshot(&row, f.clock.now())
        .await
        .unwrap();
    assert_eq!(f.pr().await.review_rounds, 1);

    let reviewed = "2026-12-09T09:30:00Z";
    let codex = json!({"login": "chatgpt-codex-connector[bot]", "bot": true});
    let threads = if clean {
        json!([])
    } else {
        json!([{
            "resolved": true, "outdated": false, "path": "src/a.rs", "line": 3,
            "first": {"id": "t1", "author": codex, "created_at": reviewed, "url": null,
                      "body": "![P1 Badge](https://img.shields.io/badge/P1-orange) Fix the race"}
        }])
    };
    let snap: PrSnapshot = serde_json::from_value(json!({
        "repo": {"forge": "github", "host": "github.com", "path": "acme/web"},
        "change": {
            "number": 9, "state": "open", "draft": false, "title": "t",
            "author": {"login": "octo", "bot": false},
            "source_branch": "feat/review", "target_branch": "main", "default_branch": "main",
            "head_sha": "bbbbbbbb2", "base_sha": "base", "mergeable": true,
            "merge_state": "clean", "commits": [], "commits_complete": true, "files": [],
            "files_complete": true, "patch_hash": "hash-b", "merge_commit_sha": null,
            "merged_at": null, "merge_method": null
        },
        "checks": {"rollup": "passing", "complete": true, "items": []},
        "reviews": {"items": [{
            "reviewer": codex, "access": "none", "verdict": "commented",
            "head_sha": "aaaaaaaa1", "submitted_at": reviewed,
            "comments": if clean { 0 } else { 1 }
        }]},
        "threads": {"items": threads, "complete": true},
        "conversation": {"comments": [], "complete": true},
        "taken_at": "2026-12-09T10:00:00Z",
        "observed_with": "env:AXL_GITHUB_TOKEN"
    }))
    .unwrap();
    let delivery = DeliveryContext::default();
    let extensions = Extensions::new();
    let ctx = RuleContext {
        task: Some(TaskLink {
            task_id: f.task.as_uuid(),
            status: axle::domain::TaskStatus::Claimed,
            stage: None,
            completed_at: None,
            live_children: 0,
            specs_pending: None,
            expected_prs: None,
        }),
        review_max_rounds: 5,
        review_timeout: Duration::minutes(30),
        first_round_wait: Duration::minutes(15),
        review_blocking_severity: axle::domain::Severity::P2,
        can_write: true,
        reviewer: &Codex,
        auto_complete: false,
        retarget_stacked: false,
        register_stacks: false,
        stack: &[],
        parents: &[],
        unlinked_parents: &[],
        unread_bases: &[],
        siblings: &[],
        unlinked_siblings: &[],
        stack_members: &[],
        delivery: &delivery,
        extensions: &extensions,
        auto_merge: auto_merge::off(),
        stack_order: stack_order::none(),
    };
    let Decision::Act(Action {
        kind: ActionKind::RequestReview { round, counted, .. },
        ..
    }) = review_round::rule(&snap, &[], &ctx, f.clock.now())
    else {
        panic!("expected a review request");
    };

    let stub = GithubStub::start().await;
    stub.on(
        "POST",
        COMMENTS,
        vec![StubResponse::json(201, json!({ "id": 1 }))],
    );
    let client = GithubClient::new(
        stub.url.clone(),
        Arc::new(StaticToken(Some(SecretToken::new("ghp_dummy".into())))),
        f.store.clone(),
        f.clock.clone(),
    );
    let key = PrKey {
        forge: "github".into(),
        host: "github.com".into(),
        repo_path: "acme/web".into(),
        number: 9,
    };
    f.delivery
        .engine_request_review(
            &client,
            &key,
            &[],
            &f.task().await,
            &f.pr().await,
            "bbbbbbbb2",
            RoundAsk { round, counted },
            false,
        )
        .await
        .unwrap();
    let posted = stub
        .requests()
        .into_iter()
        .filter(|r| r.method == "POST" && r.path_and_query == COMMENTS)
        .map(|r| {
            let body: serde_json::Value = serde_json::from_str(&r.body).unwrap();
            body["body"].as_str().unwrap_or_default().to_string()
        })
        .next_back()
        .expect("a posted request");
    (posted, f.pr().await.review_rounds)
}

store_matrix!(
    recheck_after_clean_round_is_not_counted,
    |store: Arc<dyn Store>| async move {
        let f = fx(store).await;
        let (body, rounds) = request_after_round(&f, true).await;
        assert!(
            body.contains("re-check (not counted; 1 of 5 rounds used), head `bbbbbbb`"),
            "{body}"
        );
        assert!(!body.contains("round 2 of 5"), "{body}");
        assert_eq!(rounds, 1);
    }
);

store_matrix!(
    round_after_blocking_findings_is_counted,
    |store: Arc<dyn Store>| async move {
        let f = fx(store).await;
        let (body, rounds) = request_after_round(&f, false).await;
        assert!(body.contains("round 2 of 5, head `bbbbbbb`"), "{body}");
        assert_eq!(rounds, 2);
    }
);
