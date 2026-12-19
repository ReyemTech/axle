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
