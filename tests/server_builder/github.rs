//! An embedder's `GithubCredentials` (`ServerBuilder::with_github`): a review request is
//! posted with the token and named after the login it gives for the task
//! (`ReviewContext`), and `None` falls back to the GitHub App.

use super::*;
use crate::common::github_stub::{GithubStub, StubResponse};
use axle::clock::{Clock, TestClock};
use axle::delivery::github::client::GithubClient;
use axle::delivery::github::credentials::{
    ByPurpose, CredentialError, CredentialSource, GithubCredentials, GithubProviders, Resolved,
    ReviewContext, SecretToken, TokenPurpose,
};
use axle::delivery::links::RepoRef;
use axle::domain::TaskId;
use axle::service::delivery::review_rounds::Requested;
use axle::service::tasks::Caller;
use serde_json::json;

use super::policy::{Env, T0};

/// The App for every write; for `user_task`, that user's own token and login.
struct PerUser {
    user_task: std::sync::OnceLock<TaskId>,
}

impl PerUser {
    fn knows(&self, ctx: &ReviewContext) -> bool {
        self.user_task.get() == Some(&ctx.task)
    }
}

#[async_trait::async_trait]
impl GithubCredentials for PerUser {
    async fn token_for(
        &self,
        repo: &RepoRef,
        purpose: TokenPurpose,
    ) -> Result<Option<SecretToken>, CredentialError> {
        Ok(self.resolve(repo, purpose).await?.map(|r| r.token))
    }

    async fn resolve(
        &self,
        _repo: &RepoRef,
        _purpose: TokenPurpose,
    ) -> Result<Option<Resolved>, CredentialError> {
        Ok(Some(Resolved {
            token: SecretToken::new("app-tok".into()),
            source: CredentialSource::App {
                installation_id: 1,
                account: "acme".into(),
            },
        }))
    }

    async fn resolve_pat(
        &self,
        _repo: &RepoRef,
        ctx: &ReviewContext,
    ) -> Result<Option<Resolved>, CredentialError> {
        Ok(self.knows(ctx).then(|| Resolved {
            token: SecretToken::new("alice-tok".into()),
            source: CredentialSource::Static,
        }))
    }

    async fn pat_login(&self, ctx: &ReviewContext) -> Option<String> {
        self.knows(ctx).then(|| "alice".to_string())
    }
}

#[tokio::test]
async fn an_embedder_picks_the_review_token_and_login_by_task() {
    let clock = Arc::new(TestClock::new(T0));
    let per_user = Arc::new(PerUser {
        user_task: std::sync::OnceLock::new(),
    });
    let provider: Arc<dyn GithubCredentials> = per_user.clone();
    let env = Env {
        scope: builder()
            .await
            .with_clock(clock.clone())
            .with_github(provider.clone(), Some(provider.clone()))
            .build()
            .unwrap()
            .context()
            .scopes()[0]
            .clone(),
        clock: clock.clone(),
    };
    let a = env.agent().await;
    let mine = env.claimed(&a).await;
    let other = env.claimed(&a).await;
    per_user.user_task.set(mine.id).unwrap();
    let store = env.scope.store().clone();
    axle::service::settings::set(
        &*store,
        clock.now(),
        axle::settings::SettingScope::Project(mine.project_id),
        "review.request_as",
        &json!("pat"),
    )
    .await
    .unwrap();
    for (t, n) in [(&mine, 9), (&other, 10)] {
        env.scope
            .delivery()
            .link_pr(
                Caller::Agent(&a),
                t.id,
                &format!("https://github.com/acme/a/pull/{n}"),
            )
            .await
            .unwrap();
        // The open head a request is for.
        store
            .update_pr_snapshot(
                &axle::store::PrSnapshot {
                    repo: "acme/a".into(),
                    number: n,
                    state: axle::domain::PrState::Open,
                    title: "work".into(),
                    head_ref: "feat".into(),
                    head_sha: "aaaaaaaa1".into(),
                    base_ref: "main".into(),
                    default_branch: Some("main".into()),
                    merged_at: None,
                    merge_commit_sha: None,
                    mergeable: Some("clean".into()),
                    opened_at: None,
                },
                T0,
            )
            .await
            .unwrap();
    }

    let stub = GithubStub::start().await;
    let created = || StubResponse::json(201, json!({ "id": 1 }));
    stub.on("POST", "/repos/acme/a/issues/9/comments", vec![created()]);
    stub.on("POST", "/repos/acme/a/issues/10/comments", vec![created()]);
    // The client the server's engine writes with: `ByPurpose` over what `with_github` got.
    let client = GithubClient::new(
        stub.url.clone(),
        Arc::new(ByPurpose(GithubProviders {
            read: provider.clone(),
            merge: Some(provider),
        })),
        store.clone(),
        env.clock.clone(),
    );
    let request = |t: axle::domain::Task| {
        let store = store.clone();
        let delivery = env.scope.delivery().clone();
        let client = &client;
        async move {
            let pr = store.task_pr(t.id).await.unwrap().unwrap();
            delivery
                .request_round(client, &t, &pr, "aaaaaaaa1", 1)
                .await
                .unwrap()
        }
    };
    let posted = |path: &str| {
        let req = stub
            .requests()
            .into_iter()
            .find(|r| r.path_and_query == path)
            .unwrap();
        let body: serde_json::Value = serde_json::from_str(&req.body).unwrap();
        (
            req.authorization.unwrap_or_default(),
            body["body"].as_str().unwrap().to_string(),
        )
    };

    // The task the embedder maps to a user: that user's token, named by login.
    assert_eq!(request(mine.clone()).await, Requested::Posted);
    let (auth, body) = posted("/repos/acme/a/issues/9/comments");
    assert_eq!(auth, "Bearer alice-tok");
    assert!(body.contains("on behalf of alice,"), "{body}");

    // `None` for a task: the App posts, as with no token of the owner's.
    assert!(matches!(
        request(other.clone()).await,
        Requested::PostedWithApp(_)
    ));
    let (auth, body) = posted("/repos/acme/a/issues/10/comments");
    assert_eq!(auth, "Bearer app-tok");
    assert!(body.contains("on behalf of acme,"), "{body}");
    assert!(body.contains("Posted with the GitHub App"), "{body}");
}
