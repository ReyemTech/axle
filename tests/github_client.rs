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
