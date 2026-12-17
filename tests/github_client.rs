//! The GitHub client against the scripted stub: conditional requests, rate headers, error
//! words and where the token goes.

#[macro_use]
mod common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::delivery::github::client::{
    AsyncMergeResult, Fetched, GhError, GithubClient, MergeMethod, Poster,
};
use axle::delivery::github::credentials::{SecretToken, StaticToken};
use axle::delivery::links::RepoRef;
use axle::store::Store;
use common::github_stub::{GithubStub, StubResponse};
use time::macros::datetime;

const T0: time::OffsetDateTime = datetime!(2026-11-28 10:00 UTC);

#[tokio::test]
async fn review_thread_reply_then_resolve_uses_graphql_mutations() {
    let (store, _db) = common::sqlite_store().await;
    let stub = GithubStub::start().await;
    stub.on("POST", "/graphql", vec![
        StubResponse::ok(serde_json::json!({"data":{"node":{"pullRequest":{"number":7,"repository":{"nameWithOwner":"acme/web"}}}}})),
        StubResponse::ok(serde_json::json!({"data":{"addPullRequestReviewThreadReply":{"comment":{"id":"reply"}}}})),
        StubResponse::ok(serde_json::json!({"data":{"resolveReviewThread":{"thread":{"isResolved":true}}}})),
    ]);
    let c = client(&stub.url, store, Some("token"));
    assert_eq!(c.review_thread_pr(&repo(), "thread").await.unwrap(), 7);
    assert!(
        c.reply_review_thread(&repo(), "thread", "fixed", true, Poster::Write)
            .await
            .unwrap()
    );
    assert_eq!(stub.requests().len(), 3);
    assert!(
        stub.requests()
            .iter()
            .all(|r| r.authorization.as_deref() == Some("Bearer token"))
    );
}

#[tokio::test]
async fn review_thread_resolve_failure_reports_posted_reply() {
    let (store, _db) = common::sqlite_store().await;
    let stub = GithubStub::start().await;
    stub.on("POST", "/graphql", vec![
        StubResponse::ok(serde_json::json!({"data":{"addPullRequestReviewThreadReply":{"comment":{"id":"reply"}}}})),
        StubResponse::ok(serde_json::json!({"errors":[{"type":"FORBIDDEN","message":"forbidden"}]})),
    ]);
    let c = client(&stub.url, store, Some("token"));
    assert_eq!(
        c.reply_review_thread(&repo(), "thread", "fixed", true, Poster::Write)
            .await,
        Err(GhError::ReplyPostedResolveFailed)
    );
}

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
async fn async_merge_sends_guarded_default_request_and_decodes_200() {
    let (store, _db) = common::sqlite_store().await;
    let stub = GithubStub::start().await;
    stub.on(
        "PUT",
        "/repos/acme/web/pulls/12/merge-async",
        vec![StubResponse::ok(serde_json::json!({
            "status": "merged", "details": { "sha": "merge-123" }
        }))],
    );
    let c = client(&stub.url, store, Some("write-token"));
    assert_eq!(
        c.merge_async(&repo(), 12, "head-123", MergeMethod::Squash)
            .await
            .unwrap(),
        AsyncMergeResult::Merged {
            sha: Some("merge-123".into())
        }
    );
    let requests = stub.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "PUT");
    assert_eq!(
        requests[0].path_and_query,
        "/repos/acme/web/pulls/12/merge-async"
    );
    assert_eq!(
        requests[0].authorization.as_deref(),
        Some("Bearer write-token")
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&requests[0].body).unwrap(),
        serde_json::json!({
            "sha": "head-123", "merge_method": "squash", "merge_action": "default"
        })
    );
}

#[tokio::test]
async fn async_merge_retries_only_a_structured_merge_method_rejection() {
    let (store, _db) = common::sqlite_store().await;
    let stub = GithubStub::start().await;
    let start = "/repos/acme/web/pulls/12/merge-async";
    stub.on(
        "PUT",
        start,
        vec![
            StubResponse::json(422, serde_json::json!({
                "message": "Validation Failed",
                "errors": [{"resource": "PullRequest", "field": "merge_method", "code": "invalid"}]
            })),
            StubResponse::json(422, serde_json::json!({
                "message": "Validation Failed",
                "errors": [{"resource": "PullRequest", "field": "base", "code": "invalid"}]
            })),
            StubResponse::json(405, serde_json::json!({
                "message": "The pull request is not mergeable"
            })),
        ],
    );
    let c = client(&stub.url, store, Some("write-token"));
    assert!(matches!(
        c.merge_async(&repo(), 12, "head-123", MergeMethod::Merge)
            .await,
        Err(axle::delivery::github::client::MergeRefused::MethodNotAllowed)
    ));
    assert!(matches!(
        c.merge_async(&repo(), 12, "head-123", MergeMethod::Merge)
            .await,
        Err(axle::delivery::github::client::MergeRefused::Invalid)
    ));
    assert!(matches!(
        c.merge_async(&repo(), 12, "head-123", MergeMethod::Merge)
            .await,
        Err(axle::delivery::github::client::MergeRefused::NotMergeable)
    ));
}

#[tokio::test]
async fn merge_queue_state_cache_expires_and_caches_successful_absence() {
    let (store, _db) = common::sqlite_store().await;
    let stub = GithubStub::start().await;
    let clock = Arc::new(TestClock::new(T0));
    let c = GithubClient::new(
        stub.url.clone(),
        Arc::new(StaticToken(Some(SecretToken::new("t0k".into())))),
        store,
        clock.clone(),
    );
    stub.on(
        "POST",
        "/graphql",
        vec![
            StubResponse::ok(serde_json::json!({
                "data": {"repository": {"pullRequest": {"mergeQueueEntry": null}}}
            })),
            StubResponse::ok(serde_json::json!({
                "data": {"repository": {"pullRequest": {
                    "mergeQueueEntry": {"state": "QUEUED"}
                }}}
            })),
        ],
    );
    assert_eq!(c.pr_merge_queue_state(&repo(), 12).await.unwrap(), None);
    assert_eq!(c.pr_merge_queue_state(&repo(), 12).await.unwrap(), None);
    assert_eq!(stub.requests().len(), 1, "successful null is cached");
    clock.advance(time::Duration::seconds(31));
    assert_eq!(
        c.pr_merge_queue_state(&repo(), 12)
            .await
            .unwrap()
            .as_deref(),
        Some("QUEUED")
    );
    assert_eq!(stub.requests().len(), 2, "expired value is fetched again");
    assert_eq!(
        c.pr_merge_queue_state(&repo(), 12)
            .await
            .unwrap()
            .as_deref(),
        Some("QUEUED")
    );
    assert_eq!(stub.requests().len(), 2, "fresh value is cached");
}

#[tokio::test]
async fn merge_queue_state_cache_does_not_cache_errors() {
    let (store, _db) = common::sqlite_store().await;
    let stub = GithubStub::start().await;
    let c = client(&stub.url, store, Some("t0k"));
    stub.on(
        "POST",
        "/graphql",
        vec![
            StubResponse::json(500, serde_json::json!({"message": "temporary failure"})),
            StubResponse::ok(serde_json::json!({
                "data": {"repository": {"pullRequest": {
                    "mergeQueueEntry": {"state": "QUEUED"}
                }}}
            })),
        ],
    );
    assert!(c.pr_merge_queue_state(&repo(), 12).await.is_err());
    assert_eq!(
        c.pr_merge_queue_state(&repo(), 12)
            .await
            .unwrap()
            .as_deref(),
        Some("QUEUED")
    );
    assert_eq!(stub.requests().len(), 2, "an error is fetched again");
}

#[tokio::test]
async fn merge_queue_state_graphql_failures_are_retried() {
    let (store, _db) = common::sqlite_store().await;
    let stub = GithubStub::start().await;
    let c = client(&stub.url, store, Some("t0k"));
    stub.on(
        "POST",
        "/graphql",
        vec![
            StubResponse::ok(serde_json::json!({
                "data": null,
                "errors": [{"message": "temporary GraphQL execution error"}]
            })),
            StubResponse::ok(serde_json::json!({"data": null})),
            StubResponse::ok(serde_json::json!({
                "data": {"repository": {"pullRequest": {
                    "mergeQueueEntry": {"state": "QUEUED"}
                }}}
            })),
        ],
    );
    assert!(c.pr_merge_queue_state(&repo(), 12).await.is_err());
    assert!(c.pr_merge_queue_state(&repo(), 12).await.is_err());
    assert_eq!(
        c.pr_merge_queue_state(&repo(), 12)
            .await
            .unwrap()
            .as_deref(),
        Some("QUEUED")
    );
    assert_eq!(
        stub.requests().len(),
        3,
        "GraphQL failures are not cached as absence"
    );
}

#[tokio::test]
async fn async_merge_returns_the_uuid_for_accepted_and_existing_requests() {
    let (store, _db) = common::sqlite_store().await;
    let stub = GithubStub::start().await;
    let start = "/repos/acme/web/pulls/12/merge-async";
    let uuid = "00000000-0000-4000-8000-000000000123";
    let result = format!("{start}/{uuid}");
    stub.on(
        "PUT",
        start,
        vec![
            StubResponse::json(202, serde_json::json!({"uuid":uuid})),
            StubResponse::json(
                409,
                serde_json::json!({
                    "uuid": uuid,
                    "details": {
                        "merge_method": "squash",
                        "expected_head_sha": "b".repeat(40),
                    }
                }),
            ),
        ],
    );
    stub.get(
        &result,
        vec![
            StubResponse::ok(serde_json::json!({
                "status": "pending",
                "details": {
                    "merge_method": "merge",
                    "expected_head_sha": "d".repeat(40),
                }
            })),
            StubResponse::ok(serde_json::json!({ "status": "enqueued", "details": {} })),
        ],
    );
    let c = client(&stub.url, store, Some("write-token"));
    assert_eq!(
        c.merge_async(&repo(), 12, "head-123", MergeMethod::Merge)
            .await
            .unwrap(),
        AsyncMergeResult::Pending {
            uuid: uuid.into(),
            merge_method: Some(MergeMethod::Merge),
            expected_head_sha: Some("head-123".into()),
        }
    );
    assert_eq!(
        c.async_merge_result(&repo(), 12, uuid).await.unwrap(),
        AsyncMergeResult::Pending {
            uuid: uuid.into(),
            merge_method: Some(MergeMethod::Merge),
            expected_head_sha: Some("d".repeat(40)),
        }
    );
    assert_eq!(
        c.merge_async(&repo(), 12, "head-123", MergeMethod::Merge)
            .await
            .unwrap(),
        AsyncMergeResult::Pending {
            uuid: uuid.into(),
            merge_method: Some(MergeMethod::Squash),
            expected_head_sha: Some("b".repeat(40)),
        }
    );
    assert_eq!(
        c.async_merge_result(&repo(), 12, uuid).await.unwrap(),
        AsyncMergeResult::Enqueued {
            state: None,
            position: None
        }
    );
    assert_eq!(
        stub.paths(),
        [start, result.as_str(), start, result.as_str()]
    );
}

#[tokio::test]
async fn async_merge_409_without_uuid_is_a_decode_error() {
    let (store, _db) = common::sqlite_store().await;
    let stub = GithubStub::start().await;
    let start = "/repos/acme/web/pulls/12/merge-async";
    let c = client(&stub.url, store, Some("write-token"));
    stub.on(
        "PUT",
        start,
        vec![StubResponse::json(
            409,
            serde_json::json!({
                "message": "conflict without an async request UUID"
            }),
        )],
    );
    assert!(matches!(
        c.merge_async(&repo(), 12, "head-123", MergeMethod::Merge)
            .await,
        Err(axle::delivery::github::client::MergeRefused::Gh(
            GhError::Decode
        ))
    ));
    assert_eq!(stub.paths(), [start]);
}

#[tokio::test]
async fn async_merge_409_requires_existing_request_options() {
    let (store, _db) = common::sqlite_store().await;
    let stub = GithubStub::start().await;
    let start = "/repos/acme/web/pulls/12/merge-async";
    let uuid = "00000000-0000-4000-8000-000000000124";
    stub.on(
        "PUT",
        start,
        vec![
            StubResponse::json(409, serde_json::json!({ "uuid": uuid })),
            StubResponse::json(
                409,
                serde_json::json!({
                    "uuid": uuid,
                    "details": {
                        "merge_method": "fast",
                        "expected_head_sha": "b".repeat(40),
                    }
                }),
            ),
            StubResponse::json(
                409,
                serde_json::json!({
                    "uuid": uuid,
                    "details": {
                        "merge_method": "squash",
                        "expected_head_sha": "not-a-sha",
                    }
                }),
            ),
        ],
    );
    let c = client(&stub.url, store, Some("write-token"));
    for _ in 0..3 {
        assert!(matches!(
            c.merge_async(&repo(), 12, "head-123", MergeMethod::Merge)
                .await,
            Err(axle::delivery::github::client::MergeRefused::Gh(
                GhError::Decode
            ))
        ));
    }
}

#[tokio::test]
async fn async_merge_202_uses_returned_options_when_present() {
    let (store, _db) = common::sqlite_store().await;
    let stub = GithubStub::start().await;
    let start = "/repos/acme/web/pulls/12/merge-async";
    let uuid = "00000000-0000-4000-8000-000000000125";
    let accepted_head = "c".repeat(40);
    stub.on(
        "PUT",
        start,
        vec![StubResponse::json(
            202,
            serde_json::json!({
                "uuid": uuid,
                "details": {
                    "merge_method": "rebase",
                    "expected_head_sha": accepted_head,
                }
            }),
        )],
    );
    let c = client(&stub.url, store, Some("write-token"));
    assert_eq!(
        c.merge_async(&repo(), 12, "head-123", MergeMethod::Merge)
            .await
            .unwrap(),
        AsyncMergeResult::Pending {
            uuid: uuid.into(),
            merge_method: Some(MergeMethod::Rebase),
            expected_head_sha: Some(accepted_head),
        }
    );
}

#[tokio::test]
async fn async_merge_decodes_failed_result_and_does_not_fallback_on_http_errors() {
    let (store, _db) = common::sqlite_store().await;
    let stub = GithubStub::start().await;
    let start = "/repos/acme/web/pulls/12/merge-async";
    let uuid = "00000000-0000-4000-8000-000000000456";
    let result = format!("{start}/{uuid}");
    stub.on(
        "PUT",
        start,
        vec![
            StubResponse::json(202, serde_json::json!({"uuid":uuid})),
            StubResponse::status(403),
            StubResponse::status(404),
            StubResponse::status(405),
            StubResponse::status(401),
        ],
    );
    stub.get(
        &result,
        vec![StubResponse::ok(serde_json::json!({
            "status": "failed", "details": { "message": "merge checks failed" }
        }))],
    );
    let c = client(&stub.url, store, Some("write-token"));
    assert_eq!(
        c.merge_async(&repo(), 12, "head-123", MergeMethod::Merge)
            .await
            .unwrap(),
        AsyncMergeResult::Pending {
            uuid: uuid.into(),
            merge_method: Some(MergeMethod::Merge),
            expected_head_sha: Some("head-123".into()),
        }
    );
    assert_eq!(
        c.async_merge_result(&repo(), 12, uuid).await.unwrap(),
        AsyncMergeResult::Failed {
            message: "merge checks failed".into()
        }
    );
    assert!(matches!(
        c.merge_async(&repo(), 12, "head-123", MergeMethod::Merge)
            .await,
        Err(axle::delivery::github::client::MergeRefused::Forbidden)
    ));
    assert!(matches!(
        c.merge_async(&repo(), 12, "head-123", MergeMethod::Merge)
            .await,
        Err(axle::delivery::github::client::MergeRefused::NoAccess)
    ));
    assert!(matches!(
        c.merge_async(&repo(), 12, "head-123", MergeMethod::Merge)
            .await,
        Err(axle::delivery::github::client::MergeRefused::NotMergeable)
    ));
    assert!(matches!(
        c.merge_async(&repo(), 12, "head-123", MergeMethod::Merge)
            .await,
        Err(axle::delivery::github::client::MergeRefused::Gh(
            GhError::Unauthorized
        ))
    ));
    assert_eq!(
        stub.paths(),
        [start, result.as_str(), start, start, start, start]
    );
}

#[tokio::test]
async fn gh_enterprise_server_uses_sync_endpoint_only_for_its_configured_api_base() {
    let (store, _db) = common::sqlite_store().await;
    let stub = GithubStub::start().await;
    stub.on(
        "PUT",
        "/api/v3/repos/acme/web/pulls/12/merge",
        vec![
            StubResponse::ok(serde_json::json!({
                "merged": true, "sha": "merge-123"
            })),
            StubResponse::json(
                405,
                serde_json::json!({
                    "message": "Pull Request is not mergeable"
                }),
            ),
            StubResponse::json(
                405,
                serde_json::json!({
                    "message": "Changes must be made through the merge queue"
                }),
            ),
        ],
    );
    let c = client(&format!("{}/api/v3", stub.url), store, Some("write-token"));
    assert_eq!(
        c.merge_async(&repo(), 12, "head-123", MergeMethod::Merge)
            .await
            .unwrap(),
        AsyncMergeResult::Merged {
            sha: Some("merge-123".into())
        }
    );
    assert!(matches!(
        c.merge_async(&repo(), 12, "head-123", MergeMethod::Merge)
            .await,
        Err(axle::delivery::github::client::MergeRefused::NotMergeable)
    ));
    assert!(matches!(
        c.merge_async(&repo(), 12, "head-123", MergeMethod::Merge)
            .await,
        Err(axle::delivery::github::client::MergeRefused::QueueRequired)
    ));
    let requests = stub.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests[0].path_and_query,
        "/api/v3/repos/acme/web/pulls/12/merge"
    );
}

#[tokio::test]
async fn ghes_merge_queue_lookup_and_enqueue_use_expected_head_oid() {
    let (store, _db) = common::sqlite_store().await;
    let stub = GithubStub::start().await;
    let c = client(&format!("{}/api/v3", stub.url), store, Some("write-token"));
    stub.on_as(
        "POST",
        "/api/graphql",
        "Bearer write-token",
        vec![
            StubResponse::ok(serde_json::json!({
                "data": { "repository": { "mergeQueue": { "id": "MQ_main" } } }
            })),
            StubResponse::ok(serde_json::json!({
                "data": { "enqueuePullRequest": { "mergeQueueEntry": {
                    "id": "MQE_1", "position": 1, "state": "QUEUED"
                } } }
            })),
        ],
    );
    assert!(c.has_merge_queue(&repo(), "main").await.unwrap());
    let entry = c
        .enqueue(&repo(), "PR_kwDOacme12", "a".repeat(40).as_str())
        .await
        .unwrap();
    assert_eq!(entry.position, Some(1));
    let requests = stub.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].path_and_query, "/api/graphql");
    let body: serde_json::Value = serde_json::from_str(&requests[1].body).unwrap();
    assert!(body["query"].as_str().unwrap().contains("expectedHeadOid"));
    assert_eq!(
        body["variables"],
        serde_json::json!({"id": "PR_kwDOacme12", "head": "a".repeat(40)})
    );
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
async fn merge_queue_entry_state_is_read_from_the_pr() {
    let (store, _db) = common::sqlite_store().await;
    let stub = GithubStub::start().await;
    let c = client(&stub.url, store, Some("t0k"));
    stub.on(
        "POST",
        "/graphql",
        vec![StubResponse::ok(serde_json::json!({
            "data": { "repository": { "pullRequest": {
                "mergeQueueEntry": { "state": "AWAITING_CHECKS" }
            } } }
        }))],
    );
    assert_eq!(
        c.pr_merge_queue_state(&repo(), 12)
            .await
            .unwrap()
            .as_deref(),
        Some("AWAITING_CHECKS")
    );
}
