//! Auto-restack against the scripted GitHub stub: the write client plans from the compare,
//! commit and tree reads, rebuilds each commit with the Git Data API, and moves the branch
//! with `updateRefs` leased on the head it planned from; a refused lease is an error.

use crate::common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::delivery::engine::auto_restack::{RestackAsk, RestackPlan, Restacker};
use axle::delivery::github::client::GithubClient;
use axle::delivery::github::credentials::{PurposeTokens, SecretToken};
use axle::delivery::links::RepoRef;
use common::github_stub::{GithubStub, StubResponse};
use serde_json::json;
use time::macros::datetime;

const OLD: &str = "1111111111111111111111111111111111111111";
const NEW: &str = "2222222222222222222222222222222222222222";
const KID: &str = "3333333333333333333333333333333333333333";

async fn client(stub: &GithubStub) -> (GithubClient, common::TempDb) {
    let (store, db) = common::sqlite_store().await;
    let c = GithubClient::new(
        stub.url.clone(),
        Arc::new(PurposeTokens {
            read: Some(SecretToken::new("ghp_read".into())),
            merge: Some(SecretToken::new("ghp_write".into())),
        }),
        store,
        Arc::new(TestClock::new(datetime!(2026-12-17 9:00 UTC))),
    );
    (c, db)
}

fn tree(entries: &[(&str, &str)]) -> serde_json::Value {
    json!({
        "truncated": false,
        "tree": entries.iter().map(|(p, sha)| json!(
            {"path": p, "mode": "100644", "type": "blob", "sha": sha}
        )).collect::<Vec<_>>(),
    })
}

/// The child's one commit changes `child_path`; the parent's rewrite changed `src/parent.rs`.
fn script(stub: &GithubStub, child_path: &str) {
    stub.get(
        &format!("/repos/acme/web/compare/{OLD}...{KID}"),
        vec![StubResponse::ok(json!({
            "status": "ahead", "ahead_by": 1, "behind_by": 0, "total_commits": 1,
            "commits": [{
                "sha": KID, "parents": [{"sha": OLD}],
                "commit": {"message": "feat: child", "tree": {"sha": "kidtree"},
                           "author": {"name": "Octo", "email": "o@example.com",
                                      "date": "2026-12-17T08:00:00Z"}}
            }]
        }))],
    );
    stub.get(
        &format!("/repos/acme/web/commits/{KID}?per_page=100"),
        vec![StubResponse::ok(
            json!({"files": [{"filename": child_path}]}),
        )],
    );
    stub.get(
        &format!("/repos/acme/web/git/trees/{OLD}?recursive=1"),
        vec![StubResponse::ok(tree(&[
            ("src/parent.rs", "a1"),
            ("README", "r"),
        ]))],
    );
    stub.get(
        &format!("/repos/acme/web/git/trees/{NEW}?recursive=1"),
        vec![StubResponse::ok(tree(&[
            ("src/parent.rs", "a2"),
            ("README", "r"),
        ]))],
    );
}

fn ask(repo: &RepoRef) -> RestackAsk<'_> {
    RestackAsk {
        repo,
        branch: "feat/child",
        old_parent: OLD,
        new_parent: NEW,
        child_head: KID,
        deadline: std::time::Instant::now() + std::time::Duration::from_secs(60),
    }
}

#[tokio::test]
async fn a_clean_child_is_rebuilt_and_pushed_with_a_lease() {
    let stub = GithubStub::start().await;
    script(&stub, "src/child.rs");
    stub.on(
        "POST",
        "/repos/acme/web/git/trees",
        vec![StubResponse::ok(json!({"sha": "newtree"}))],
    );
    stub.on(
        "POST",
        "/repos/acme/web/git/commits",
        vec![StubResponse::ok(
            json!({"sha": "4444444444444444444444444444444444444444"}),
        )],
    );
    stub.on_body(
        "POST",
        "/graphql",
        "repository(owner",
        vec![StubResponse::ok(
            json!({"data": {"repository": {"id": "R_1"}}}),
        )],
    );
    stub.on_body(
        "POST",
        "/graphql",
        "updateRefs",
        vec![StubResponse::ok(
            json!({"data": {"updateRefs": {"clientMutationId": null}}}),
        )],
    );
    let (c, _db) = client(&stub).await;
    let repo = RepoRef::parse("acme/web").unwrap();
    let RestackPlan::Clean { commits, overlay } = c.plan(&ask(&repo)).await.unwrap() else {
        panic!("expected a clean plan");
    };
    assert_eq!(overlay.len(), 1);
    let built = c.build(&ask(&repo), &commits, &overlay).await.unwrap();
    assert_eq!(built, "4444444444444444444444444444444444444444");
    c.push(&ask(&repo), &built).await.unwrap();

    let reqs = stub.requests();
    let body = |path: &str, needle: &str| -> serde_json::Value {
        let r = reqs
            .iter()
            .find(|r| r.path_and_query == path && r.body.contains(needle))
            .unwrap_or_else(|| panic!("no {path} request"));
        serde_json::from_str(&r.body).unwrap()
    };
    let t = body("/repos/acme/web/git/trees", "");
    assert_eq!(t["base_tree"], "kidtree");
    assert_eq!(
        t["tree"],
        json!([{"path": "src/parent.rs", "mode": "100644", "type": "blob", "sha": "a2"}])
    );
    let commit = body("/repos/acme/web/git/commits", "");
    assert_eq!(commit["tree"], "newtree");
    assert_eq!(commit["parents"], json!([NEW]));
    assert_eq!(commit["author"]["email"], "o@example.com");
    let lease = body("/graphql", "updateRefs");
    let update = &lease["variables"]["input"]["refUpdates"][0];
    assert_eq!(update["name"], "refs/heads/feat/child");
    assert_eq!(update["beforeOid"], KID);
    assert_eq!(update["force"], true);
    // Every request went with the write credential, which no request echoes elsewhere.
    assert!(
        reqs.iter()
            .all(|r| r.authorization.as_deref() == Some("Bearer ghp_write"))
    );
    assert!(reqs.iter().all(|r| !r.body.contains("ghp_")));
}

#[tokio::test]
async fn an_overlapping_child_falls_back_without_writing() {
    let stub = GithubStub::start().await;
    script(&stub, "src/parent.rs");
    let (c, _db) = client(&stub).await;
    let repo = RepoRef::parse("acme/web").unwrap();
    let plan = c.plan(&ask(&repo)).await.unwrap();
    assert!(
        matches!(&plan, RestackPlan::Fallback(why) if why.contains("src/parent.rs")),
        "{plan:?}"
    );
    assert!(stub.requests().iter().all(|r| r.method == "GET"));
}

#[tokio::test]
async fn a_refused_lease_is_an_error() {
    let stub = GithubStub::start().await;
    script(&stub, "src/child.rs");
    stub.on(
        "POST",
        "/repos/acme/web/git/trees",
        vec![StubResponse::ok(json!({"sha": "newtree"}))],
    );
    stub.on(
        "POST",
        "/repos/acme/web/git/commits",
        vec![StubResponse::ok(
            json!({"sha": "4444444444444444444444444444444444444444"}),
        )],
    );
    stub.on_body(
        "POST",
        "/graphql",
        "repository(owner",
        vec![StubResponse::ok(
            json!({"data": {"repository": {"id": "R_1"}}}),
        )],
    );
    // GitHub answers a stale `beforeOid` with a GraphQL error.
    stub.on_body(
        "POST",
        "/graphql",
        "updateRefs",
        vec![StubResponse::ok(
            json!({"data": null, "errors": [{"message": "stale"}]}),
        )],
    );
    let (c, _db) = client(&stub).await;
    let repo = RepoRef::parse("acme/web").unwrap();
    let RestackPlan::Clean { commits, overlay } = c.plan(&ask(&repo)).await.unwrap() else {
        panic!("expected a clean plan");
    };
    let built = c.build(&ask(&repo), &commits, &overlay).await.unwrap();
    assert_eq!(
        c.push(&ask(&repo), &built).await,
        Err("refused".to_string())
    );
}

#[tokio::test]
async fn a_passed_deadline_moves_no_ref() {
    let stub = GithubStub::start().await;
    script(&stub, "src/child.rs");
    stub.on(
        "POST",
        "/repos/acme/web/git/trees",
        vec![StubResponse::ok(json!({"sha": "newtree"}))],
    );
    stub.on(
        "POST",
        "/repos/acme/web/git/commits",
        vec![StubResponse::ok(
            json!({"sha": "4444444444444444444444444444444444444444"}),
        )],
    );
    stub.on_body(
        "POST",
        "/graphql",
        "repository(owner",
        vec![StubResponse::ok(
            json!({"data": {"repository": {"id": "R_1"}}}),
        )],
    );
    let (c, _db) = client(&stub).await;
    let repo = RepoRef::parse("acme/web").unwrap();
    let RestackPlan::Clean { commits, overlay } = c.plan(&ask(&repo)).await.unwrap() else {
        panic!("expected a clean plan");
    };
    let mut late = ask(&repo);
    late.deadline = std::time::Instant::now() - std::time::Duration::from_secs(1);
    let built = c.build(&late, &commits, &overlay).await.unwrap();
    assert_eq!(c.push(&late, &built).await, Err("deadline".to_string()));
    assert!(
        stub.requests()
            .iter()
            .all(|r| !r.body.contains("updateRefs"))
    );
}
