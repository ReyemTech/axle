//! The engine's REST transport asks with `If-None-Match` and takes a 304 as a free answer:
//! the kept body, no share spent, counted per credential.

use crate::common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axle::clock::TestClock;
use axle::delivery::engine::github::transport::Transport;
use axle::delivery::engine::source;
use axle::delivery::github::credentials::{
    CredentialError, CredentialSource, GithubCredentials, Resolved, SecretToken, TokenPurpose,
};
use axle::delivery::links::RepoRef;
use axle::store::{ReadPath, WorkOrigin};
use common::github_stub::{GithubStub, StubResponse};
use serde_json::{Value, json};
use time::macros::datetime;

/// Two env tokens; `second` picks which one answers.
#[derive(Default)]
struct TwoTokens {
    second: AtomicBool,
}

#[async_trait::async_trait]
impl GithubCredentials for TwoTokens {
    async fn token_for(
        &self,
        _repo: &RepoRef,
        _purpose: TokenPurpose,
    ) -> Result<Option<SecretToken>, CredentialError> {
        Ok(Some(SecretToken::new(
            if self.second.load(Ordering::SeqCst) {
                "b"
            } else {
                "a"
            }
            .into(),
        )))
    }

    async fn resolve(
        &self,
        repo: &RepoRef,
        purpose: TokenPurpose,
    ) -> Result<Option<Resolved>, CredentialError> {
        let var = if self.second.load(Ordering::SeqCst) {
            "AXL_GITHUB_MERGE_TOKEN"
        } else {
            "AXL_GITHUB_TOKEN"
        };
        Ok(self.token_for(repo, purpose).await?.map(|token| Resolved {
            token,
            source: CredentialSource::Env { var },
        }))
    }
}

fn transport(url: &str, creds: Arc<dyn GithubCredentials>) -> Transport {
    Transport::new(
        url.to_string(),
        creds,
        Arc::new(TestClock::new(datetime!(2026-12-15 9:00 UTC))),
        4,
        Some(60),
    )
}

fn repo() -> RepoRef {
    RepoRef {
        owner: "acme".into(),
        name: "web".into(),
    }
}

fn inm(stub: &GithubStub) -> Vec<Option<String>> {
    stub.requests()
        .into_iter()
        .map(|r| r.if_none_match)
        .collect()
}

#[tokio::test]
async fn a_304_returns_the_kept_answer_and_costs_no_share() {
    let stub = GithubStub::start().await;
    stub.get(
        "/repos/acme/web/releases?per_page=100",
        vec![
            StubResponse::ok(json!([{ "id": 1 }]))
                .etag("\"e1\"")
                .header(
                    "link",
                    "<http://x/releases?per_page=100&page=2>; rel=\"next\"",
                )
                .conditional(),
        ],
    );
    let t = transport(&stub.url, Arc::new(TwoTokens::default()));
    let r = repo();
    let get = || t.rest_get::<Value>(&r, "/repos/acme/web/releases?per_page=100");
    let (first, src) = source::run(WorkOrigin::Webhook, None, get()).await;
    assert_eq!(first.unwrap(), (json!([{ "id": 1 }]), Some(2)));
    assert_eq!(src.reads, vec![ReadPath::Rest]);
    let (second, src) = source::run(WorkOrigin::Webhook, None, get()).await;
    assert_eq!(
        second.unwrap(),
        (json!([{ "id": 1 }]), Some(2)),
        "the kept body and its next page"
    );
    assert_eq!(src.reads, vec![ReadPath::Rest304]);
    assert_eq!(inm(&stub), [None, Some("\"e1\"".to_string())]);
    let b = &t.budgets()[0];
    let rest = b.shares.iter().find(|s| s.api == "rest").unwrap();
    assert_eq!(rest.spent, 1, "the 304 is free");
    assert_eq!((b.conditional, b.free_answers), (1, 1));
}

#[tokio::test]
async fn a_304_cache_hit_still_obeys_the_current_body_limit() {
    let stub = GithubStub::start().await;
    let path = "/repos/acme/web/releases";
    let body = json!([{ "id": 1 }]);
    let size = serde_json::to_vec(&body).unwrap().len();
    stub.get(
        path,
        vec![StubResponse::ok(body).etag("\"e1\"").conditional()],
    );
    let t = transport(&stub.url, Arc::new(TwoTokens::default()));
    let r = repo();
    let (first, _) = t
        .rest_get_public_bounded::<Value>(&r, path, size)
        .await
        .unwrap();
    assert_eq!(first, json!([{ "id": 1 }]));

    let cached = t.rest_get_public_bounded::<Value>(&r, path, size - 1).await;
    assert!(matches!(
        cached,
        Err(axle::delivery::engine::github::transport::ObserveError::Decode)
    ));
    assert_eq!(inm(&stub), [None, Some("\"e1\"".to_string())]);
    let budget = &t.budgets()[0];
    assert_eq!(
        budget.free_answers, 1,
        "a rejected cached 304 is still free"
    );
}

/// A `Link` a 304 brings is kept: a later 304 without one still sees the next page.
#[tokio::test]
async fn a_304s_link_is_kept_for_the_next_one() {
    let stub = GithubStub::start().await;
    let link = "<http://x/pulls?state=closed&page=2>; rel=\"next\"";
    stub.get(
        "/repos/acme/web/pulls?state=closed",
        vec![
            StubResponse::ok(json!([{ "number": 1 }])).etag("\"p1\""),
            StubResponse::not_modified().header("link", link),
            StubResponse::not_modified(),
        ],
    );
    let t = transport(&stub.url, Arc::new(TwoTokens::default()));
    let r = repo();
    let mut nexts = Vec::new();
    for _ in 0..3 {
        let (body, next) = t
            .rest_get::<Value>(&r, "/repos/acme/web/pulls?state=closed")
            .await
            .unwrap();
        assert_eq!(body, json!([{ "number": 1 }]));
        nexts.push(next);
    }
    assert_eq!(nexts, [None, Some(2), Some(2)]);
    assert_eq!(t.budgets()[0].free_answers, 2);
}

/// GitHub varies ETags on `Authorization`: one credential's ETag is never sent with another.
#[tokio::test]
async fn the_cache_is_per_credential() {
    let stub = GithubStub::start().await;
    stub.get(
        "/repos/acme/web/pulls/7",
        vec![
            StubResponse::ok(json!({ "number": 7 }))
                .etag("\"e7\"")
                .conditional(),
        ],
    );
    let creds = Arc::new(TwoTokens::default());
    let t = transport(&stub.url, creds.clone());
    let r = repo();
    let get = || t.rest_get::<Value>(&r, "/repos/acme/web/pulls/7");
    get().await.unwrap();
    creds.second.store(true, Ordering::SeqCst);
    get().await.unwrap();
    creds.second.store(false, Ordering::SeqCst);
    get().await.unwrap();
    assert_eq!(inm(&stub), [None, None, Some("\"e7\"".to_string())]);
    let counts: Vec<_> = t
        .budgets()
        .iter()
        .map(|b| (b.credential.clone(), b.conditional, b.free_answers))
        .collect();
    assert_eq!(
        counts,
        [
            ("env:AXL_GITHUB_MERGE_TOKEN".to_string(), 0, 0),
            ("env:AXL_GITHUB_TOKEN".to_string(), 1, 1),
        ]
    );
}

/// Past the byte cap the least recently used answer goes, and is asked for afresh.
#[tokio::test]
async fn the_cache_evicts_at_its_cap() {
    let stub = GithubStub::start().await;
    let body = json!({ "pad": "x".repeat(200) });
    for (path, etag) in [("/a", "\"ea\""), ("/b", "\"eb\"")] {
        stub.get(
            path,
            vec![StubResponse::ok(body.clone()).etag(etag).conditional()],
        );
    }
    // One answer (about 260 bytes with its key) fits; two do not.
    let t = transport(&stub.url, Arc::new(TwoTokens::default())).with_etag_cap(400);
    for path in ["/a", "/a", "/b", "/a"] {
        let (got, _) = t.rest_get::<Value>(&repo(), path).await.unwrap();
        assert_eq!(got, body);
    }
    assert_eq!(
        inm(&stub),
        [None, Some("\"ea\"".to_string()), None, None],
        "/b evicted /a"
    );
}

/// `rest304` is stored explicitly, and a word a later release adds is skipped, not an error.
#[test]
fn stored_read_paths_stay_readable_across_releases() {
    use axle::store::Source;
    let mut s = Source::new(WorkOrigin::Webhook, None);
    s.reads = vec![ReadPath::Graphql, ReadPath::Rest304, ReadPath::Rest];
    assert_eq!(s.reads_text(), "graphql,rest304,rest");
    assert_eq!(s.to_json()["reads"], json!(["graphql", "rest304", "rest"]));
    let read = Source::from_columns(Some("rule"), None, Some("rest,teleport,patch"))
        .unwrap()
        .unwrap();
    assert_eq!(read.reads, vec![ReadPath::Rest, ReadPath::Patch]);
    let v = json!({ "origin": "rule", "detail": null, "reads": ["teleport", "graphql"] });
    assert_eq!(
        Source::from_json(&v).unwrap().reads,
        vec![ReadPath::Graphql]
    );
}
