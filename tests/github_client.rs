//! The GitHub client against the scripted stub: conditional requests, rate headers, error
//! words and where the token goes.

#[macro_use]
mod common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::delivery::github::client::{Fetched, GhError, GithubClient};
use axle::delivery::github::credentials::{SecretToken, StaticToken};
use axle::delivery::links::RepoRef;
use axle::store::Store;
use common::github_stub::{GithubStub, StubResponse};
use time::macros::datetime;

const T0: time::OffsetDateTime = datetime!(2026-11-28 10:00 UTC);

fn repo() -> RepoRef {
    RepoRef::parse("acme/web").unwrap()
}

fn client(url: &str, store: Arc<dyn Store>, token: Option<&str>) -> GithubClient {
    GithubClient::new(
        url.to_string(),
        Arc::new(StaticToken(token.map(|t| SecretToken::new(t.into())))),
        store,
        Arc::new(TestClock::new(T0)),
    )
}

store_matrix!(etag_round_trip, |store: Arc<dyn Store>| async move {
    assert_eq!(store.get_etag("GET /repos/a/b/pulls").await.unwrap(), None);
    store
        .put_etag("GET /repos/a/b/pulls", "\"e1\"", T0)
        .await
        .unwrap();
    store
        .put_etag("GET /repos/a/b/pulls", "\"e2\"", T0)
        .await
        .unwrap();
    assert_eq!(
        store
            .get_etag("GET /repos/a/b/pulls")
            .await
            .unwrap()
            .as_deref(),
        Some("\"e2\"")
    );
});

#[tokio::test]
async fn sends_if_none_match() {
    let (store, _db) = common::sqlite_store().await;
    let stub = GithubStub::start().await;
    stub.get(
        "/repos/acme/web/pulls/1",
        vec![
            StubResponse::ok(serde_json::json!({"n": 1})).etag("\"e1\""),
            StubResponse::not_modified(),
        ],
    );
    let c = client(&stub.url, store, Some("t0k"));
    let Fetched::Fresh { etag, key, .. } = c
        .get::<serde_json::Value>(&repo(), "/pulls/1")
        .await
        .unwrap()
    else {
        panic!("expected a fresh body");
    };
    assert_eq!(key, "GET /repos/acme/web/pulls/1");
    c.commit_etag(&key, &etag.unwrap()).await.unwrap();
    let second = c
        .get::<serde_json::Value>(&repo(), "/pulls/1")
        .await
        .unwrap();
    assert!(matches!(second, Fetched::NotModified));
    let reqs = stub.requests();
    assert_eq!(reqs[0].if_none_match, None);
    assert_eq!(reqs[1].if_none_match.as_deref(), Some("\"e1\""));
}

#[tokio::test]
async fn uncommitted_etag_not_sent() {
    let (store, _db) = common::sqlite_store().await;
    let stub = GithubStub::start().await;
    stub.get(
        "/repos/acme/web/pulls/1",
        vec![StubResponse::ok(serde_json::json!({})).etag("\"e1\"")],
    );
    let c = client(&stub.url, store, Some("t0k"));
    c.get::<serde_json::Value>(&repo(), "/pulls/1")
        .await
        .unwrap();
    c.get::<serde_json::Value>(&repo(), "/pulls/1")
        .await
        .unwrap();
    assert!(stub.requests().iter().all(|r| r.if_none_match.is_none()));
}

#[tokio::test]
async fn rate_headers_read() {
    let (store, _db) = common::sqlite_store().await;
    let stub = GithubStub::start().await;
    stub.get(
        "/repos/acme/web/pulls",
        vec![
            StubResponse::ok(serde_json::json!([]))
                .header("x-ratelimit-remaining", "420")
                .header("x-ratelimit-reset", "1796205600")
                .header(
                    "github-authentication-token-expiration",
                    "2026-12-01 00:00:00 UTC",
                ),
        ],
    );
    let c = client(&stub.url, store, Some("t0k"));
    assert_eq!(c.rate().remaining, None);
    c.get::<serde_json::Value>(&repo(), "/pulls").await.unwrap();
    let rate = c.rate();
    assert_eq!(rate.remaining, Some(420));
    assert!(rate.reset.is_some());
    assert_eq!(rate.token_expires, Some(datetime!(2026-12-01 0:00 UTC)));
}

#[tokio::test]
async fn errors_classified() {
    let (store, _db) = common::sqlite_store().await;
    let stub = GithubStub::start().await;
    let reset = (T0 + time::Duration::minutes(40)).unix_timestamp();
    stub.get("/repos/acme/web/a", vec![StubResponse::status(401)]);
    stub.get("/repos/acme/web/b", vec![StubResponse::rate_limited(reset)]);
    stub.get("/repos/acme/web/c", vec![StubResponse::retry_after(30)]);
    stub.get("/repos/acme/web/d", vec![StubResponse::status(403)]);
    stub.get("/repos/acme/web/e", vec![StubResponse::status(502)]);
    stub.get(
        "/repos/acme/web/f",
        vec![StubResponse::ok(serde_json::json!("not a list"))],
    );
    let c = client(&stub.url, store.clone(), Some("t0k"));
    let err = |p: &'static str| {
        let c = &c;
        async move { c.get::<Vec<u32>>(&repo(), p).await.unwrap_err() }
    };
    assert_eq!(err("/a").await, GhError::Unauthorized);
    assert_eq!(
        err("/b").await,
        GhError::RateLimited {
            until: T0 + time::Duration::minutes(40)
        }
    );
    assert_eq!(
        err("/c").await,
        GhError::RateLimited {
            until: T0 + time::Duration::seconds(30)
        }
    );
    assert_eq!(err("/d").await, GhError::Secondary);
    assert_eq!(err("/e").await, GhError::Server(502));
    assert_eq!(err("/f").await, GhError::Decode);
    assert_eq!(err("/unscripted").await, GhError::NotFound);

    // A closed port.
    let closed = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", l.local_addr().unwrap())
    };
    let c = client(&closed, store, Some("t0k"));
    assert_eq!(
        c.get::<Vec<u32>>(&repo(), "/pulls").await.unwrap_err(),
        GhError::Unreachable
    );
}

#[tokio::test]
async fn token_only_to_stub() {
    let (store, _db) = common::sqlite_store().await;
    let stub = GithubStub::start().await;
    stub.get(
        "/repos/acme/web/pulls",
        vec![StubResponse::ok(serde_json::json!([]))],
    );
    let c = client(&stub.url, store, Some("t0k"));
    c.get::<serde_json::Value>(&repo(), "/pulls").await.unwrap();
    // A repo whose name could escape the path is never requested.
    let odd = RepoRef {
        owner: "..".into(),
        name: "x".into(),
    };
    assert_eq!(
        c.get::<serde_json::Value>(&odd, "/pulls")
            .await
            .unwrap_err(),
        GhError::NotFound
    );
    let reqs = stub.requests();
    assert_eq!(reqs.len(), 1);
    assert!(
        reqs.iter()
            .all(|r| r.authorization.as_deref() == Some("Bearer t0k"))
    );
}

#[tokio::test]
async fn no_token_no_request() {
    let (store, _db) = common::sqlite_store().await;
    let stub = GithubStub::start().await;
    let c = client(&stub.url, store, None);
    assert_eq!(
        c.get::<serde_json::Value>(&repo(), "/pulls")
            .await
            .unwrap_err(),
        GhError::NoToken
    );
    assert!(stub.requests().is_empty());
}

#[tokio::test]
async fn decode_release_tag_compare_deployment() {
    use axle::delivery::github::api::{
        Commit, Compare, Deployment, DeploymentStatus, Release, Tag, parse_time,
    };
    use common::github_stub::fixtures;
    let (store, _db) = common::sqlite_store().await;
    let stub = GithubStub::start().await;
    stub.get(
        "/repos/acme/web/releases?per_page=20",
        vec![StubResponse::ok(serde_json::json!([
            fixtures::release(7, "v1.2.0", false, false),
            fixtures::release(8, "v1.3.0-rc1", true, true),
        ]))],
    );
    stub.get(
        "/repos/acme/web/tags?per_page=50",
        vec![StubResponse::ok(serde_json::json!([fixtures::tag(
            "v1.2.0", "aa11"
        )]))],
    );
    stub.get(
        "/repos/acme/web/commits/v1.2.0",
        vec![StubResponse::ok(fixtures::commit(
            "aa11",
            "2026-11-28T10:30:00Z",
        ))],
    );
    stub.get(
        "/repos/acme/web/compare/bb22...aa11",
        vec![StubResponse::ok(fixtures::compare(
            "ahead",
            &["bb22", "cc33"],
            2,
        ))],
    );
    stub.get(
        "/repos/acme/web/deployments?per_page=30",
        vec![StubResponse::ok(serde_json::json!([fixtures::deployment(
            5,
            "aa11",
            "v1.2.0",
            "production"
        )]))],
    );
    stub.get(
        "/repos/acme/web/deployments/5/statuses?per_page=1",
        vec![StubResponse::ok(fixtures::deployment_status("success"))],
    );
    let c = client(&stub.url, store, Some("t0k"));
    async fn body<T: serde::de::DeserializeOwned>(c: &GithubClient, path: &str) -> T {
        match c.get::<T>(&repo(), path).await.unwrap() {
            Fetched::Fresh { body, .. } => body,
            Fetched::NotModified => panic!("expected a body for {path}"),
        }
    }
    let releases: Vec<Release> = body(&c, "/releases?per_page=20").await;
    assert_eq!(releases.len(), 2);
    assert_eq!(releases[0].id, 7);
    assert_eq!(releases[0].tag_name, "v1.2.0");
    assert!(!releases[0].draft && !releases[0].prerelease);
    assert!(releases[0].published().is_some());
    assert!(releases[1].draft && releases[1].prerelease);
    assert!(releases[1].published().is_none());
    let tags: Vec<Tag> = body(&c, "/tags?per_page=50").await;
    assert_eq!(tags[0].name, "v1.2.0");
    assert_eq!(tags[0].commit.sha, "aa11");
    let commit: Commit = body(&c, "/commits/v1.2.0").await;
    assert_eq!(commit.sha, "aa11");
    assert_eq!(commit.date(), parse_time(Some("2026-11-28T10:30:00Z")));
    let cmp: Compare = body(&c, "/compare/bb22...aa11").await;
    assert_eq!(cmp.status, "ahead");
    assert_eq!(cmp.total_commits, 2);
    assert_eq!(
        cmp.commits
            .iter()
            .map(|c| c.sha.as_str())
            .collect::<Vec<_>>(),
        ["bb22", "cc33"]
    );
    let deps: Vec<Deployment> = body(&c, "/deployments?per_page=30").await;
    assert_eq!(deps[0].id, 5);
    assert_eq!(deps[0].ref_, "v1.2.0");
    assert_eq!(deps[0].environment, "production");
    assert!(deps[0].created().is_some());
    let statuses: Vec<DeploymentStatus> = body(&c, "/deployments/5/statuses?per_page=1").await;
    assert_eq!(statuses[0].state, "success");
    assert_eq!(statuses[0].url(), Some("https://web.example.com"));
}

#[tokio::test]
async fn merge_queue_lookup_and_enqueue() {
    use axle::delivery::github::client::MergeRefused;
    let (store, _db) = common::sqlite_store().await;
    let stub = GithubStub::start().await;
    let c = client(&stub.url, store, Some("t0k"));
    // The 405 that names the merge queue is its own refusal.
    stub.on(
        "PUT",
        "/repos/acme/web/pulls/1/merge",
        vec![StubResponse::json(
            405,
            serde_json::json!({ "message": "Changes must be made through the merge queue" }),
        )],
    );
    assert_eq!(
        c.merge(
            &repo(),
            1,
            "aa1",
            axle::delivery::github::client::MergeMethod::Merge
        )
        .await
        .unwrap_err(),
        MergeRefused::QueueRequired
    );

    // The lookup is read once and kept.
    stub.on(
        "POST",
        "/graphql",
        vec![
            StubResponse::ok(serde_json::json!({
                "data": { "repository": { "mergeQueue": { "id": "MQ_1" } } }
            })),
            StubResponse::ok(serde_json::json!({
                "data": { "repository": { "mergeQueue": null } }
            })),
        ],
    );
    assert!(c.has_merge_queue(&repo(), "main").await.unwrap());
    assert!(c.has_merge_queue(&repo(), "main").await.unwrap(), "kept");
    assert!(!c.has_merge_queue(&repo(), "dev").await.unwrap());
    let posts = stub
        .requests()
        .into_iter()
        .filter(|r| r.method == "POST")
        .count();
    assert_eq!(posts, 2);

    // Enqueue refusals in our own words.
    for (errors, want) in [
        (
            serde_json::json!([{ "type": "FORBIDDEN", "message": "no" }]),
            MergeRefused::Forbidden,
        ),
        (
            serde_json::json!([{ "type": "NOT_FOUND", "message": "no" }]),
            MergeRefused::NoAccess,
        ),
        (
            serde_json::json!([{ "message": "Expected head OID did not match" }]),
            MergeRefused::HeadMoved,
        ),
        (
            serde_json::json!([{ "type": "UNPROCESSABLE", "message": "nope" }]),
            MergeRefused::QueueRefused,
        ),
    ] {
        stub.on(
            "POST",
            "/graphql",
            vec![StubResponse::ok(serde_json::json!({ "errors": errors }))],
        );
        assert_eq!(c.enqueue(&repo(), "PR_1", "aa1").await.unwrap_err(), want);
    }
    stub.on(
        "POST",
        "/graphql",
        vec![StubResponse::ok(serde_json::json!({
            "data": { "enqueuePullRequest": { "mergeQueueEntry": {
                "id": "MQE_1", "position": 3, "state": "AWAITING_CHECKS"
            } } }
        }))],
    );
    let e = c.enqueue(&repo(), "PR_1", "aa1").await.unwrap();
    assert_eq!(e.position, Some(3));
    assert_eq!(e.state.as_deref(), Some("AWAITING_CHECKS"));
}
