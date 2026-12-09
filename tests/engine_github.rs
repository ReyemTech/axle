//! The GitHub engine transport against the scripted stub: GraphQL errors fail the observe,
//! a secondary limit backs the credential off, concurrency is bounded, and no token text
//! reaches an error.

#[allow(unused_macros)]
mod common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::delivery::engine::ObserveError;
use axle::delivery::engine::github::{GithubForge, GithubForgeOptions};
use axle::delivery::github::credentials::{SecretToken, StaticToken};
use axle::delivery::links::RepoRef;
use common::github_stub::{GithubStub, StubResponse};
use serde_json::{Value, json};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-12-09 9:00 UTC);

fn repo(name: &str) -> RepoRef {
    RepoRef {
        owner: "acme".into(),
        name: name.into(),
    }
}

fn forge(stub: &GithubStub, token: Option<&str>, concurrency: usize) -> GithubForge {
    GithubForge::new(
        stub.url.clone(),
        Arc::new(StaticToken(token.map(|t| SecretToken::new(t.into())))),
        Arc::new(TestClock::new(T0)),
        GithubForgeOptions {
            concurrency,
            budget_percent: None,
            credential_label: "env:AXL_GITHUB_TOKEN".into(),
        },
    )
}

async fn query(f: &GithubForge, name: &str) -> Result<Value, ObserveError> {
    f.transport()
        .graphql::<Value>(&repo(name), "query { viewer { login } }", json!({}))
        .await
}

#[tokio::test]
async fn graphql_errors_fail_the_observe() {
    let stub = GithubStub::start().await;
    stub.on(
        "POST",
        "/graphql",
        vec![StubResponse::ok(
            json!({ "data": { "x": 1 }, "errors": [{ "message": "boom" }] }),
        )],
    );
    let err = query(&forge(&stub, Some("ghp_t"), 4), "web")
        .await
        .unwrap_err();
    assert_eq!(
        err,
        ObserveError::Query {
            messages: vec!["boom".into()]
        }
    );
}

#[tokio::test]
async fn graphql_forbidden_is_missing_permission() {
    let stub = GithubStub::start().await;
    stub.on(
        "POST",
        "/graphql",
        vec![StubResponse::ok(json!({
            "data": null,
            "errors": [{ "type": "FORBIDDEN", "message": "no",
                         "path": ["repository", "pullRequests"] }]
        }))],
    );
    let err = query(&forge(&stub, Some("ghp_t"), 4), "web")
        .await
        .unwrap_err();
    match err {
        ObserveError::MissingPermission {
            permission: Some(p),
        } => assert!(p.contains("repository.pullRequests"), "{p}"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn secondary_limit_backs_off_the_credential() {
    let stub = GithubStub::start().await;
    stub.on(
        "POST",
        "/graphql",
        vec![StubResponse::json(403, json!({ "message": "slow" })).header("retry-after", "120")],
    );
    let f = forge(&stub, Some("ghp_t"), 4);
    let until = T0 + Duration::seconds(120);
    assert_eq!(
        query(&f, "web").await.unwrap_err(),
        ObserveError::SecondaryLimit { until }
    );
    assert_eq!(
        query(&f, "api").await.unwrap_err(),
        ObserveError::SecondaryLimit { until }
    );
    assert_eq!(stub.requests().len(), 1, "the backoff sends nothing");
}

#[tokio::test]
async fn concurrency_is_bounded() {
    let stub = GithubStub::start().await;
    stub.on(
        "POST",
        "/graphql",
        vec![StubResponse::ok(json!({ "data": { "x": 1 } })).delay(150)],
    );
    let f = Arc::new(forge(&stub, Some("ghp_t"), 2));
    let mut set = tokio::task::JoinSet::new();
    for i in 0..5 {
        let f = f.clone();
        set.spawn(async move { query(&f, &format!("r{i}")).await });
    }
    while let Some(r) = set.join_next().await {
        r.unwrap().unwrap();
    }
    assert_eq!(stub.requests().len(), 5);
    assert_eq!(stub.max_in_flight(), 2);
}

#[tokio::test]
async fn no_token_sends_nothing() {
    let stub = GithubStub::start().await;
    let f = forge(&stub, None, 4);
    assert_eq!(
        query(&f, "web").await.unwrap_err(),
        ObserveError::NoCredential
    );
    assert_eq!(stub.requests().len(), 0);
}

#[tokio::test]
async fn rest_get_reads_the_next_page() {
    let stub = GithubStub::start().await;
    stub.get(
        "/repos/acme/web/pulls?page=1",
        vec![StubResponse::ok(json!([1, 2])).header(
            "link",
            "<http://x/repos/acme/web/pulls?page=2>; rel=\"next\"",
        )],
    );
    let f = forge(&stub, Some("ghp_t"), 4);
    let (body, next) = f
        .transport()
        .rest_get::<Vec<i32>>(&repo("web"), "/repos/acme/web/pulls?page=1")
        .await
        .unwrap();
    assert_eq!((body, next), (vec![1, 2], Some(2)));
    let sent = &stub.requests()[0];
    assert_eq!(sent.authorization.as_deref(), Some("Bearer ghp_t"));
}

#[tokio::test]
async fn budget_caps_the_share() {
    let stub = GithubStub::start().await;
    let reset = (T0 + Duration::hours(1)).unix_timestamp().to_string();
    stub.get(
        "/x",
        vec![
            StubResponse::ok(json!([]))
                .header("x-ratelimit-remaining", "10")
                .header("x-ratelimit-reset", &reset),
        ],
    );
    let f = GithubForge::new(
        stub.url.clone(),
        Arc::new(StaticToken(Some(SecretToken::new("ghp_t".into())))),
        Arc::new(TestClock::new(T0)),
        GithubForgeOptions {
            concurrency: 4,
            budget_percent: Some(20),
            credential_label: "l".into(),
        },
    );
    // The first answer opens the window at remaining 10 (share 2); two more requests spend
    // the share, the next is capped.
    for _ in 0..3 {
        f.transport()
            .rest_get::<Value>(&repo("web"), "/x")
            .await
            .unwrap();
    }
    let err = f
        .transport()
        .rest_get::<Value>(&repo("web"), "/x")
        .await
        .unwrap_err();
    assert_eq!(err.class(), "budget_capped");
    assert_eq!(stub.requests().len(), 3);
}

#[tokio::test]
async fn failed_answers_are_charged_to_the_budget() {
    let stub = GithubStub::start().await;
    let reset = (T0 + Duration::hours(1)).unix_timestamp().to_string();
    stub.get(
        "/gone",
        vec![
            StubResponse::json(404, json!({ "message": "Not Found" }))
                .header("x-ratelimit-remaining", "10")
                .header("x-ratelimit-reset", &reset),
        ],
    );
    let f = GithubForge::new(
        stub.url.clone(),
        Arc::new(StaticToken(Some(SecretToken::new("ghp_t".into())))),
        Arc::new(TestClock::new(T0)),
        GithubForgeOptions {
            concurrency: 4,
            budget_percent: Some(20),
            credential_label: "l".into(),
        },
    );
    // The first 404 opens the window (share 2); two more spend it; then it is capped.
    for _ in 0..3 {
        let err = f.transport().rest_get::<Value>(&repo("web"), "/gone").await;
        assert_eq!(err.unwrap_err(), ObserveError::NotFound);
    }
    let err = f.transport().rest_get::<Value>(&repo("web"), "/gone").await;
    assert_eq!(err.unwrap_err().class(), "budget_capped");
    assert_eq!(stub.requests().len(), 3);
}

#[tokio::test]
async fn token_never_in_error_text() {
    let stub = GithubStub::start().await;
    let mut errors = Vec::new();
    for (status, retry) in [
        (401, None),
        (403, None),
        (404, None),
        (500, None),
        (403, Some("5")),
    ] {
        let mut r = StubResponse::json(status, json!({ "message": "ghp_SECRETX" }));
        if let Some(secs) = retry {
            r = r.header("retry-after", secs);
        }
        stub.on("POST", "/graphql", vec![r]);
        // A fresh forge each time: a limit would back the first one off.
        let f = forge(&stub, Some("ghp_SECRETX"), 4);
        errors.push(query(&f, "web").await.unwrap_err());
    }
    stub.on(
        "POST",
        "/graphql",
        vec![StubResponse::ok(
            json!({ "data": null, "errors": [{ "message": "m" }] }),
        )],
    );
    let f = forge(&stub, Some("ghp_SECRETX"), 4);
    errors.push(query(&f, "web").await.unwrap_err());
    assert_eq!(errors.len(), 6);
    for e in errors {
        assert!(!format!("{e}").contains("SECRETX"));
        assert!(!format!("{e:?}").contains("SECRETX"));
    }
}
