use crate::common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::delivery::github::client::GithubClient;
use axle::delivery::github::credentials::{ByPurpose, GithubProviders, SecretToken, StaticToken};
use axle::domain::{Actor, DeliveryStage, PrLinkedBy, ProjectDelivery, SessionId, TaskId};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::review_thread_reply::{ReplyError, ReviewThreadReplyService};
use axle::service::tasks::{Caller, NewTask, TaskService};
use axle::settings::SettingScope;
use axle::store::{LinkPrRequest, NewTaskPr, Store};
use common::github_stub::{GithubStub, StubResponse};
use serde_json::json;
use time::macros::datetime;

const NOW: time::OffsetDateTime = datetime!(2026-12-17 17:00 UTC);
const PROJECT: &str = "github.com/reyemtech/axle";

struct Fixture {
    store: Arc<dyn Store>,
    clock: Arc<TestClock>,
    owner: Resolved,
    other: Resolved,
    task: TaskId,
    _file: common::TempDb,
}

async fn fixture() -> Fixture {
    let (store, file) = common::sqlite_store().await;
    let clock = Arc::new(TestClock::new(NOW));
    let token = common::token(&*store).await;
    let owner = IdentityService::resolve(
        &*store,
        &*clock,
        IdentityInput {
            project_key: Some(PROJECT.into()),
            host: "host-a".into(),
            harness: "codex".into(),
            session: SessionId::new(),
            token,
            folder: None,
        },
    )
    .await
    .unwrap();
    store
        .put_setting(
            SettingScope::Project(owner.project.as_ref().unwrap().id),
            "work.require_plan_default",
            Some(&json!(false)),
            "human",
            NOW,
        )
        .await
        .unwrap();
    let token = common::token(&*store).await;
    let other = IdentityService::resolve(
        &*store,
        &*clock,
        IdentityInput {
            project_key: Some(PROJECT.into()),
            host: "host-b".into(),
            harness: "codex".into(),
            session: SessionId::new(),
            token,
            folder: None,
        },
    )
    .await
    .unwrap();
    let project = owner.project.clone().unwrap();
    let tasks = TaskService::new(
        store.clone(),
        clock.clone(),
        time::Duration::minutes(15),
        time::Duration::hours(2),
        time::Duration::seconds(90),
    );
    let task = tasks
        .create(
            Caller::Agent(&owner),
            NewTask {
                project_id: project.id,
                title: "Reply to review".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    tasks.claim(&owner, task.id).await.unwrap();
    let mut delivery = ProjectDelivery::defaults(&project, NOW);
    delivery.stages = vec![DeliveryStage::InPr, DeliveryStage::Merged];
    store
        .set_project_delivery(&delivery, None, None)
        .await
        .unwrap();
    store
        .link_pr(&LinkPrRequest {
            task: task.id,
            pr: NewTaskPr {
                repo: "acme/web".into(),
                number: Some(7),
                url: "https://github.com/acme/web/pull/7".into(),
                linked_by: PrLinkedBy::Agent,
                project_id: None,
            },
            actor: Actor::Agent(owner.agent.id, owner.session.id),
            token: Some(owner.session.token_id),
            now: NOW,
        })
        .await
        .unwrap();
    Fixture {
        store,
        clock,
        owner,
        other,
        task: task.id,
        _file: file,
    }
}

fn client(stub: &GithubStub, store: Arc<dyn Store>, token: &str) -> Arc<GithubClient> {
    Arc::new(GithubClient::new(
        stub.url.clone(),
        Arc::new(StaticToken(Some(SecretToken::new(token.into())))),
        store,
        Arc::new(TestClock::new(NOW)),
    ))
}

fn thread_pr(number: i64, repo: &str) -> StubResponse {
    StubResponse::ok(
        json!({"data":{"node":{"pullRequest":{"number":number,"repository":{"nameWithOwner":repo}}}}}),
    )
}

#[tokio::test]
async fn rejects_non_owner_before_github_mutation() {
    let f = fixture().await;
    let stub = GithubStub::start().await;
    let service = ReviewThreadReplyService::new(
        f.store.clone(),
        client(&stub, f.store.clone(), "token"),
        f.clock.clone(),
    );
    assert!(matches!(
        service
            .reply(&f.other, f.task, "thread", "fixed", true, None)
            .await,
        Err(ReplyError::NotOwner)
    ));
    assert!(stub.requests().is_empty());
}

#[tokio::test]
async fn rejects_sibling_session_before_github_mutation() {
    let f = fixture().await;
    let sibling = IdentityService::resolve(
        &*f.store,
        &*f.clock,
        IdentityInput {
            project_key: Some(PROJECT.into()),
            host: "host-a".into(),
            harness: "codex".into(),
            session: SessionId::new(),
            token: common::token(&*f.store).await,
            folder: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(sibling.agent.id, f.owner.agent.id);
    assert_ne!(sibling.session.id, f.owner.session.id);

    let stub = GithubStub::start().await;
    let service = ReviewThreadReplyService::new(
        f.store.clone(),
        client(&stub, f.store.clone(), "token"),
        f.clock.clone(),
    );
    assert!(matches!(
        service
            .reply(&sibling, f.task, "thread", "fixed", true, None)
            .await,
        Err(ReplyError::NotOwner)
    ));
    assert!(stub.requests().is_empty());
}

#[tokio::test]
async fn rejects_lapsed_claim_before_github_mutation() {
    let f = fixture().await;
    f.clock.advance(time::Duration::minutes(16));
    let stub = GithubStub::start().await;
    let service = ReviewThreadReplyService::new(
        f.store.clone(),
        client(&stub, f.store.clone(), "token"),
        f.clock.clone(),
    );
    assert!(matches!(
        service
            .reply(&f.owner, f.task, "thread", "fixed", true, None)
            .await,
        Err(ReplyError::NotOwner)
    ));
    assert!(stub.requests().is_empty());
}

#[tokio::test]
async fn rejects_thread_for_another_linked_pull_request() {
    let f = fixture().await;
    let stub = GithubStub::start().await;
    stub.on("POST", "/graphql", vec![thread_pr(8, "acme/web")]);
    let service = ReviewThreadReplyService::new(
        f.store.clone(),
        client(&stub, f.store.clone(), "token"),
        f.clock.clone(),
    );
    assert!(matches!(
        service
            .reply(&f.owner, f.task, "thread", "fixed", true, None)
            .await,
        Err(ReplyError::ThreadMismatch)
    ));
    assert_eq!(stub.requests().len(), 1);
}

async fn link_second_pr(f: &Fixture) {
    f.store
        .link_pr(&LinkPrRequest {
            task: f.task,
            pr: NewTaskPr {
                repo: "acme/web".into(),
                number: Some(8),
                url: "https://github.com/acme/web/pull/8".into(),
                linked_by: PrLinkedBy::Agent,
                project_id: None,
            },
            actor: Actor::Agent(f.owner.agent.id, f.owner.session.id),
            token: Some(f.owner.session.token_id),
            now: NOW,
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn accepts_thread_on_lower_pr_of_stack() {
    let f = fixture().await;
    link_second_pr(&f).await;
    let stub = GithubStub::start().await;
    stub.on(
        "POST",
        "/graphql",
        vec![
            thread_pr(7, "acme/web"),
            StubResponse::ok(
                json!({"data":{"addPullRequestReviewThreadReply":{"comment":{"id":"reply"}}}}),
            ),
        ],
    );
    let service = ReviewThreadReplyService::new(
        f.store.clone(),
        client(&stub, f.store.clone(), "token"),
        f.clock.clone(),
    );
    let result = service
        .reply(&f.owner, f.task, "thread", "fixed", false, None)
        .await
        .unwrap();
    assert!(result.replied);
}

#[tokio::test]
async fn later_repo_matches_after_first_repo_lookup_fails() {
    let f = fixture().await;
    f.store
        .link_pr(&LinkPrRequest {
            task: f.task,
            pr: NewTaskPr {
                repo: "acme/api".into(),
                number: Some(5),
                url: "https://github.com/acme/api/pull/5".into(),
                linked_by: PrLinkedBy::Agent,
                project_id: None,
            },
            actor: Actor::Agent(f.owner.agent.id, f.owner.session.id),
            token: Some(f.owner.session.token_id),
            now: NOW,
        })
        .await
        .unwrap();
    // The thread lives in the repo that is not the task's current PR's: that one is asked
    // first and fails.
    let current = f.store.task_pr(f.task).await.unwrap().unwrap();
    let (n, other) = if current.repo == "acme/api" {
        (7, "acme/web")
    } else {
        (5, "acme/api")
    };
    let stub = GithubStub::start().await;
    stub.on(
        "POST",
        "/graphql",
        vec![
            StubResponse::ok(json!({"errors":[{"message":"Could not resolve to a node"}]})),
            thread_pr(n, other),
            StubResponse::ok(
                json!({"data":{"addPullRequestReviewThreadReply":{"comment":{"id":"reply"}}}}),
            ),
        ],
    );
    let service = ReviewThreadReplyService::new(
        f.store.clone(),
        client(&stub, f.store.clone(), "token"),
        f.clock.clone(),
    );
    let result = service
        .reply(&f.owner, f.task, "thread", "fixed", false, None)
        .await
        .unwrap();
    assert!(result.replied);
    assert_eq!(stub.requests().len(), 3);
}

#[tokio::test]
async fn rejects_thread_outside_stack() {
    let f = fixture().await;
    link_second_pr(&f).await;
    let stub = GithubStub::start().await;
    stub.on("POST", "/graphql", vec![thread_pr(9, "acme/web")]);
    let service = ReviewThreadReplyService::new(
        f.store.clone(),
        client(&stub, f.store.clone(), "token"),
        f.clock.clone(),
    );
    assert!(matches!(
        service
            .reply(&f.owner, f.task, "thread", "fixed", true, None)
            .await,
        Err(ReplyError::ThreadMismatch)
    ));
    assert_eq!(stub.requests().len(), 1);
}

#[tokio::test]
async fn followup_subtask_replies_on_parent_pr() {
    let f = fixture().await;
    let tasks = TaskService::new(
        f.store.clone(),
        f.clock.clone(),
        time::Duration::minutes(15),
        time::Duration::hours(2),
        time::Duration::seconds(90),
    );
    let sub = tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: f.owner.project.as_ref().unwrap().id,
                parent_id: Some(f.task),
                title: "Fix review on PR #7".into(),
                body: "fix it\n\nAxle follow-up round: github.com/acme/web#7 head rule".into(),
                start_now: true,
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    tasks.claim(&f.owner, sub.id).await.unwrap();
    let stub = GithubStub::start().await;
    stub.on(
        "POST",
        "/graphql",
        vec![
            thread_pr(7, "acme/web"),
            StubResponse::ok(
                json!({"data":{"addPullRequestReviewThreadReply":{"comment":{"id":"reply"}}}}),
            ),
        ],
    );
    let service = ReviewThreadReplyService::new(
        f.store.clone(),
        client(&stub, f.store.clone(), "token"),
        f.clock.clone(),
    );
    let result = service
        .reply(&f.owner, sub.id, "thread", "fixed", false, None)
        .await
        .unwrap();
    assert!(result.replied);
}

#[tokio::test]
async fn agent_mode_returns_fallback_without_posting() {
    let f = fixture().await;
    f.store
        .put_setting(
            SettingScope::Project(f.owner.project.as_ref().unwrap().id),
            "review.reply_as",
            Some(&json!("agent")),
            "human",
            NOW,
        )
        .await
        .unwrap();
    let stub = GithubStub::start().await;
    stub.on("POST", "/graphql", vec![thread_pr(7, "acme/web")]);
    let service = ReviewThreadReplyService::new(
        f.store.clone(),
        client(&stub, f.store.clone(), "token"),
        f.clock.clone(),
    );
    let result = service
        .reply(&f.owner, f.task, "thread", "fixed", true, None)
        .await
        .unwrap();
    assert_eq!(result.reply_as, "agent");
    assert!(!result.replied && !result.resolved);
    assert!(result.fallback.is_some());
    assert_eq!(stub.requests().len(), 1);
}

#[tokio::test]
async fn agent_mode_returns_fallback_with_read_only_server_credentials() {
    let f = fixture().await;
    f.store
        .put_setting(
            SettingScope::Project(f.owner.project.as_ref().unwrap().id),
            "review.reply_as",
            Some(&json!("agent")),
            "human",
            NOW,
        )
        .await
        .unwrap();
    let stub = GithubStub::start().await;
    stub.on("POST", "/graphql", vec![thread_pr(7, "acme/web")]);
    let read: Arc<dyn axle::delivery::github::credentials::GithubCredentials> =
        Arc::new(StaticToken(Some(SecretToken::new("read-token".into()))));
    let github = Arc::new(GithubClient::new(
        stub.url.clone(),
        Arc::new(ByPurpose(GithubProviders { read, merge: None })),
        f.store.clone(),
        f.clock.clone(),
    ));
    let service = ReviewThreadReplyService::new(f.store.clone(), github, f.clock.clone());

    let result = service
        .reply(&f.owner, f.task, "thread", "fixed", true, None)
        .await
        .unwrap();

    assert_eq!(result.reply_as, "agent");
    assert!(!result.replied && !result.resolved);
    assert!(result.fallback.is_some());
    assert_eq!(stub.requests().len(), 1);
    assert_eq!(
        stub.requests()[0].authorization.as_deref(),
        Some("Bearer read-token")
    );
}

#[tokio::test]
async fn app_permission_failure_returns_agent_fallback() {
    let f = fixture().await;
    let stub = GithubStub::start().await;
    stub.on("POST", "/graphql", vec![
        thread_pr(7, "acme/web"),
        StubResponse::ok(json!({"errors":[{"type":"FORBIDDEN","message":"Resource not accessible by integration"}]})),
    ]);
    let service = ReviewThreadReplyService::new(
        f.store.clone(),
        client(&stub, f.store.clone(), "app-token"),
        f.clock.clone(),
    );
    let result = service
        .reply(&f.owner, f.task, "thread", "fixed", true, None)
        .await
        .unwrap();
    assert_eq!(result.reply_as, "agent");
    assert!(!result.replied && !result.resolved);
    assert!(
        result
            .fallback
            .as_deref()
            .unwrap()
            .contains("Pull requests: write")
    );
    assert_eq!(stub.requests().len(), 2);
}

#[tokio::test]
async fn app_http_permission_failure_returns_agent_fallback() {
    let f = fixture().await;
    let stub = GithubStub::start().await;
    stub.on(
        "POST",
        "/graphql",
        vec![thread_pr(7, "acme/web"), StubResponse::status(403)],
    );
    let service = ReviewThreadReplyService::new(
        f.store.clone(),
        Arc::new(GithubClient::new(
            stub.url.clone(),
            Arc::new(AppCredentials),
            f.store.clone(),
            f.clock.clone(),
        )),
        f.clock.clone(),
    );
    let result = service
        .reply(&f.owner, f.task, "thread", "fixed", true, None)
        .await
        .unwrap();
    assert_eq!(result.reply_as, "agent");
    assert!(!result.replied && !result.resolved);
    assert!(
        result
            .fallback
            .as_deref()
            .unwrap()
            .contains("Pull requests: write")
    );
}

#[tokio::test]
async fn pat_mode_posts_with_selected_pat_credential() {
    let f = fixture().await;
    f.store
        .put_setting(
            SettingScope::Project(f.owner.project.as_ref().unwrap().id),
            "review.reply_as",
            Some(&json!("pat")),
            "human",
            NOW,
        )
        .await
        .unwrap();
    let stub = GithubStub::start().await;
    stub.on("POST", "/graphql", vec![thread_pr(7, "acme/web")]);
    stub.on_as(
        "POST",
        "/graphql",
        "Bearer owner-pat",
        vec![StubResponse::ok(
            json!({"data":{"addPullRequestReviewThreadReply":{"comment":{"id":"reply"}}}}),
        )],
    );
    let credentials = Arc::new(ReplyCredentials);
    let github = Arc::new(GithubClient::new(
        stub.url.clone(),
        credentials,
        f.store.clone(),
        f.clock.clone(),
    ));
    let service = ReviewThreadReplyService::new(f.store.clone(), github, f.clock.clone());
    let result = service
        .reply(&f.owner, f.task, "thread", "fixed", false, None)
        .await
        .unwrap();
    assert_eq!(result.reply_as, "pat");
    assert!(result.replied);
    assert_eq!(
        stub.requests()
            .iter()
            .map(|r| r.authorization.as_deref())
            .collect::<Vec<_>>(),
        [Some("Bearer read-token"), Some("Bearer owner-pat")]
    );
}

#[derive(Clone)]
struct AppCredentials;

#[async_trait::async_trait]
impl axle::delivery::github::credentials::GithubCredentials for AppCredentials {
    async fn token_for(
        &self,
        _repo: &axle::delivery::links::RepoRef,
        _purpose: axle::delivery::github::credentials::TokenPurpose,
    ) -> Result<Option<SecretToken>, axle::delivery::github::credentials::CredentialError> {
        Ok(Some(SecretToken::new("app-token".into())))
    }

    async fn resolve(
        &self,
        _repo: &axle::delivery::links::RepoRef,
        _purpose: axle::delivery::github::credentials::TokenPurpose,
    ) -> Result<
        Option<axle::delivery::github::credentials::Resolved>,
        axle::delivery::github::credentials::CredentialError,
    > {
        Ok(Some(axle::delivery::github::credentials::Resolved {
            token: SecretToken::new("app-token".into()),
            source: axle::delivery::github::credentials::CredentialSource::App {
                installation_id: 1,
                account: "acme".into(),
            },
        }))
    }
}

#[derive(Clone)]
struct ReplyCredentials;

#[async_trait::async_trait]
impl axle::delivery::github::credentials::GithubCredentials for ReplyCredentials {
    async fn token_for(
        &self,
        _repo: &axle::delivery::links::RepoRef,
        purpose: axle::delivery::github::credentials::TokenPurpose,
    ) -> Result<Option<SecretToken>, axle::delivery::github::credentials::CredentialError> {
        Ok(Some(SecretToken::new(
            if purpose == axle::delivery::github::credentials::TokenPurpose::Read {
                "read-token"
            } else {
                "app-token"
            }
            .into(),
        )))
    }
    async fn resolve_pat(
        &self,
        _repo: &axle::delivery::links::RepoRef,
        _ctx: &axle::delivery::github::credentials::ReviewContext,
    ) -> Result<
        Option<axle::delivery::github::credentials::Resolved>,
        axle::delivery::github::credentials::CredentialError,
    > {
        Ok(Some(axle::delivery::github::credentials::Resolved {
            token: SecretToken::new("owner-pat".into()),
            source: axle::delivery::github::credentials::CredentialSource::Static,
        }))
    }
}
