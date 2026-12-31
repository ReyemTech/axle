//! `/v1/review-jobs`: a worker claims a queued job, renews or releases it, and posts a
//! receipt only while it holds the lease and the PR's head is still the job's.

use crate::common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::config::ServerConfig;
use axle::domain::{Actor, PrLinkedBy, PrState, Task};
use axle::http::{AppState, router};
use axle::service::tasks::{Caller, NewTask};
use axle::store::{
    LinkPrRequest, NewReviewJob, NewTaskPr, PrSnapshot, ReviewJobState, ReviewerKind, Store,
};
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::macros::datetime;
use tower::ServiceExt;
use uuid::Uuid;

const T0: OffsetDateTime = datetime!(2026-12-29 9:00 UTC);
const REPO: &str = "acme/web";
const HEAD: &str = "aaaaaaaa1";

struct App {
    state: AppState,
    clock: Arc<TestClock>,
    store: Arc<dyn Store>,
    _db: common::TempDb,
}

async fn app() -> App {
    let (store, db) = common::sqlite_store().await;
    let clock = Arc::new(TestClock::new(T0));
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        _ => None,
    })
    .unwrap();
    let state = AppState::new(store.clone(), clock.clone(), config);
    App {
        state,
        clock,
        store,
        _db: db,
    }
}

impl App {
    async fn post(&self, token: &str, path: &str, body: Value) -> (StatusCode, Value) {
        let res = router(self.state.clone())
            .oneshot(
                Request::post(path)
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// A task with PR #7 at `HEAD`, open, and a queued Codex job for it.
    async fn queued(&self) -> (Task, Uuid) {
        let project = self
            .store
            .upsert_project("github.com/acme/web", "web", T0)
            .await
            .unwrap();
        let task = self
            .state
            .tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id: project.id,
                    title: "review me".into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        self.store
            .link_pr(&LinkPrRequest {
                task: task.id,
                pr: NewTaskPr {
                    repo: REPO.into(),
                    number: Some(7),
                    url: format!("https://github.com/{REPO}/pull/7"),
                    linked_by: PrLinkedBy::Agent,
                    project_id: None,
                },
                actor: Actor::Human,
                token: None,
                now: T0,
            })
            .await
            .unwrap();
        self.head(HEAD).await;
        let job = self
            .store
            .enqueue_review_job(&NewReviewJob {
                id: Uuid::now_v7(),
                task_id: task.id,
                repo: REPO,
                number: 7,
                head_sha: HEAD,
                base_sha: "base",
                base_ref: "main",
                reviewer: ReviewerKind::Codex,
                exclude_agent: None,
                now: T0,
            })
            .await
            .unwrap();
        (task, job.id)
    }

    async fn head(&self, head: &str) {
        self.store
            .update_pr_snapshot(
                &PrSnapshot {
                    repo: REPO.into(),
                    number: 7,
                    state: PrState::Open,
                    title: "PR 7".into(),
                    head_ref: "feat/x".into(),
                    head_sha: head.into(),
                    base_ref: "main".into(),
                    default_branch: Some("main".into()),
                    merged_at: None,
                    merge_commit_sha: None,
                    mergeable: None,
                    opened_at: None,
                },
                T0,
            )
            .await
            .unwrap()
            .expect("the PR is linked");
    }
}

fn receipt(lease: &Value, findings: Value) -> Value {
    json!({
        "lease_token": lease,
        "reviewer_version": "codex-cli 1.0",
        "host": "reviewer-mac",
        "findings": findings,
    })
}

#[tokio::test]
async fn a_worker_claims_renews_and_posts_a_receipt() {
    let app = app().await;
    let (_, id) = app.queued().await;
    let (_, worker) = app.state.auth.create("reviewer").await.unwrap();
    let (_, other) = app.state.auth.create("other").await.unwrap();

    let (status, body) = app.post(&worker, "/v1/review-jobs/claim", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let job = &body["job"];
    assert_eq!(job["id"], json!(id));
    assert_eq!(job["head_sha"], HEAD);
    assert_eq!(job["base_sha"], "base");
    assert_eq!(job["reviewer"], "codex");
    let lease = job["lease_token"].clone();
    // Nothing else is queued.
    let (_, none) = app.post(&other, "/v1/review-jobs/claim", json!({})).await;
    assert_eq!(none["job"], Value::Null);

    let renew = format!("/v1/review-jobs/{id}/renew");
    let (status, body) = app
        .post(&worker, &renew, json!({ "lease_token": lease }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["lease_until"].is_string());
    // Another token, or a wrong lease token, does not hold it.
    let (status, _) = app
        .post(&other, &renew, json!({ "lease_token": lease }))
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = app
        .post(&worker, &renew, json!({ "lease_token": Uuid::nil() }))
        .await;
    assert_eq!(status, StatusCode::CONFLICT);

    let path = format!("/v1/review-jobs/{id}/receipt");
    // A path outside the repository is refused.
    let (status, _) = app
        .post(
            &worker,
            &path,
            receipt(
                &lease,
                json!([{"severity": "P1", "title": "x", "path": "../x"}]),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // A P3 finding does not block at the default P2 cutoff.
    let (status, body) = app
        .post(
            &worker,
            &path,
            receipt(
                &lease,
                json!([{"severity": "P3", "title": "Nit", "path": "src/a.rs", "line": 3}]),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["clean"], true);
    assert_eq!(body["max_severity"], "P3");
    assert_eq!(body["blocking"], 0);
    assert_eq!(body["status_posted"], false);
    assert!(body["github_error"].is_string(), "{body}");
    let stored = app
        .store
        .list_review_receipts(REPO, 7, Some(HEAD))
        .await
        .unwrap();
    assert_eq!(stored.len(), 1);
    assert!(stored[0].clean);
    assert_eq!(stored[0].host, "reviewer-mac");
    let job = app.store.review_job(id).await.unwrap().unwrap();
    assert_eq!(job.state, ReviewJobState::Done);
    // The lease ended with the receipt: a second one is refused.
    let (status, _) = app.post(&worker, &path, receipt(&lease, json!([]))).await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn claim_filters_by_reviewer_and_skip_and_takes_no_body() {
    let app = app().await;
    let (task, codex_id) = app.queued().await;
    let claude_id = app
        .store
        .enqueue_review_job(&NewReviewJob {
            id: Uuid::now_v7(),
            task_id: task.id,
            repo: REPO,
            number: 8,
            head_sha: HEAD,
            base_sha: "base",
            base_ref: "main",
            reviewer: ReviewerKind::Claude,
            exclude_agent: None,
            now: T0,
        })
        .await
        .unwrap();
    let (_, worker) = app.state.auth.create("reviewer").await.unwrap();
    let claim = "/v1/review-jobs/claim";

    let (status, body) = app.post(&worker, claim, json!({"reviewer":"bard"})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, body) = app.post(&worker, claim, json!({"reviewer":"claude"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["job"]["id"], json!(claude_id.id));
    // A skipped job is not handed out.
    let (status, body) = app
        .post(&worker, claim, json!({"reviewer":null,"skip":[codex_id]}))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["job"], Value::Null);
    // No body at all, as an older worker sends: any job.
    let res = router(app.state.clone())
        .oneshot(
            Request::post(claim)
                .header(header::AUTHORIZATION, format!("Bearer {worker}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let omitted: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(omitted["job"]["id"], json!(codex_id));
}

#[tokio::test]
async fn release_requires_live_holder_and_returns_job_to_queue() {
    let app = app().await;
    let (_, id) = app.queued().await;
    let (_, worker) = app.state.auth.create("reviewer").await.unwrap();
    let (_, other) = app.state.auth.create("other").await.unwrap();
    let (_, claim) = app.post(&worker, "/v1/review-jobs/claim", json!({})).await;
    let lease = claim["job"]["lease_token"].clone();
    let path = format!("/v1/review-jobs/{id}/release");

    let (status, _) = app.post(&other, &path, json!({"lease_token":lease})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = app
        .post(&worker, &path, json!({"lease_token":Uuid::nil()}))
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = app.post(&worker, &path, json!({"lease_token":lease})).await;
    assert_eq!(status, StatusCode::OK);
    let (status, reclaimed) = app.post(&other, "/v1/review-jobs/claim", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{reclaimed}");
    assert_eq!(reclaimed["job"]["id"], json!(id));

    app.clock.advance(time::Duration::minutes(11));
    let (status, _) = app
        .post(
            &other,
            &path,
            json!({"lease_token": reclaimed["job"]["lease_token"]}),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "expired lease is stale");
}

#[tokio::test]
async fn a_receipt_for_a_head_that_moved_is_refused_and_cancels_the_job() {
    let app = app().await;
    let (_, id) = app.queued().await;
    let (_, worker) = app.state.auth.create("reviewer").await.unwrap();
    let (_, body) = app.post(&worker, "/v1/review-jobs/claim", json!({})).await;
    let lease = body["job"]["lease_token"].clone();
    app.head("bbbbbbbb2").await;
    let (status, body) = app
        .post(
            &worker,
            &format!("/v1/review-jobs/{id}/receipt"),
            receipt(&lease, json!([])),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body["error"].as_str().unwrap().contains("moved"), "{body}");
    assert!(
        app.store
            .list_review_receipts(REPO, 7, None)
            .await
            .unwrap()
            .is_empty()
    );
    let job = app.store.review_job(id).await.unwrap().unwrap();
    assert_eq!(job.state, ReviewJobState::Cancelled);
}

#[tokio::test]
async fn a_lapsed_lease_cannot_renew_or_post() {
    let app = app().await;
    let (_, id) = app.queued().await;
    let (_, worker) = app.state.auth.create("reviewer").await.unwrap();
    let (_, body) = app.post(&worker, "/v1/review-jobs/claim", json!({})).await;
    let lease = body["job"]["lease_token"].clone();
    app.clock.advance(time::Duration::minutes(11));
    let (status, _) = app
        .post(
            &worker,
            &format!("/v1/review-jobs/{id}/renew"),
            json!({ "lease_token": lease }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = app
        .post(
            &worker,
            &format!("/v1/review-jobs/{id}/receipt"),
            receipt(&lease, json!([])),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        app.store
            .list_review_receipts(REPO, 7, None)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn an_unknown_job_is_not_found() {
    let app = app().await;
    let (_, worker) = app.state.auth.create("reviewer").await.unwrap();
    let (status, _) = app
        .post(
            &worker,
            &format!("/v1/review-jobs/{}/renew", Uuid::now_v7()),
            json!({ "lease_token": Uuid::nil() }),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
