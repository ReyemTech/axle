//! GitHub's stacks API against the scripted stub: the write client's `stack_for_pr`,
//! `create_stack`, `add_to_stack` and `unstack` (which credential each uses, the request
//! bodies, the error classes), and the engine adapter's one list read per repository.

#[allow(unused_macros)]
mod common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::delivery::engine::Forge;
use axle::delivery::engine::forge::{ForgeStack, ObserveError};
use axle::delivery::engine::github::stacks::STACK_PAGES;
use axle::delivery::engine::github::{GithubForge, GithubForgeOptions};
use axle::delivery::engine::model::{ForgeKind, ForgeRepo};
use axle::delivery::github::client::{GhError, GithubClient, StackError};
use axle::delivery::github::credentials::{PurposeTokens, SecretToken};
use axle::delivery::github::stacks::Unstacked;
use axle::delivery::links::RepoRef;
use common::github_stub::fixtures::{stack, stacks};
use common::github_stub::{GithubStub, StubResponse};
use serde_json::json;
use time::OffsetDateTime;
use time::macros::datetime;

const T0: OffsetDateTime = datetime!(2026-12-13 3:00 UTC);

fn repo() -> RepoRef {
    RepoRef::parse("acme/web").unwrap()
}

fn tokens(read: Option<&str>, merge: Option<&str>) -> Arc<PurposeTokens> {
    Arc::new(PurposeTokens {
        read: read.map(|t| SecretToken::new(t.into())),
        merge: merge.map(|t| SecretToken::new(t.into())),
    })
}

/// The client, and its store's temporary database (kept alive with it).
async fn client(
    stub: &GithubStub,
    read: Option<&str>,
    merge: Option<&str>,
) -> (GithubClient, common::TempDb) {
    let (store, db) = common::sqlite_store().await;
    let c = GithubClient::new(
        stub.url.clone(),
        tokens(read, merge),
        store,
        Arc::new(TestClock::new(T0)),
    );
    (c, db)
}

fn forge(stub: &GithubStub) -> GithubForge {
    GithubForge::new(
        stub.url.clone(),
        tokens(Some("ghp_read"), None),
        Arc::new(TestClock::new(T0)),
        GithubForgeOptions {
            concurrency: 2,
            budget_percent: None,
        },
    )
}

fn forge_repo() -> ForgeRepo {
    ForgeRepo {
        forge: ForgeKind::Github,
        host: "github.com".into(),
        path: "acme/web".into(),
    }
}

#[tokio::test]
async fn stack_for_pr_reads_with_the_read_token() {
    let stub = GithubStub::start().await;
    stub.get(
        &stacks::for_pr(343),
        vec![StubResponse::ok(json!([stack(
            347,
            true,
            &[(339, true), (343, false)]
        )]))],
    );
    stub.get(&stacks::for_pr(5), vec![StubResponse::ok(json!([]))]);
    let (c, _db) = client(&stub, Some("ghp_read"), Some("ghp_merge")).await;
    let s = c
        .stack_for_pr(&repo(), 343)
        .await
        .unwrap()
        .expect("stacked");
    assert_eq!((s.number, s.open), (347, true));
    assert_eq!(s.members(), vec![339, 343]);
    assert_eq!(s.base.unwrap().name, "main");
    assert!(s.pull_requests[0].merged_at.is_some());
    assert_eq!(c.stack_for_pr(&repo(), 5).await.unwrap(), None);
    let reqs = stub.requests();
    assert!(
        reqs.iter()
            .all(|r| r.method == "GET" && r.authorization.as_deref() == Some("Bearer ghp_read"))
    );
}

#[tokio::test]
async fn create_stack_posts_bottom_to_top_with_the_write_credential() {
    let stub = GithubStub::start().await;
    stub.on(
        "POST",
        stacks::CREATE,
        vec![StubResponse::json(
            201,
            stack(12, true, &[(5, false), (6, false)]),
        )],
    );
    let (c, _db) = client(&stub, Some("ghp_read"), Some("ghp_merge")).await;
    let s = c.create_stack(&repo(), &[5, 6]).await.unwrap();
    assert_eq!((s.number, s.members()), (12, vec![5, 6]));
    let r = &stub.requests()[0];
    assert_eq!(r.method, "POST");
    assert_eq!(r.authorization.as_deref(), Some("Bearer ghp_merge"));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&r.body).unwrap(),
        json!({ "pull_requests": [5, 6] })
    );
}

#[tokio::test]
async fn add_to_stack_posts_only_the_new_prs() {
    let stub = GithubStub::start().await;
    stub.on(
        "POST",
        &stacks::add(12),
        vec![StubResponse::ok(stack(
            12,
            true,
            &[(5, false), (6, false), (7, false)],
        ))],
    );
    let (c, _db) = client(&stub, None, Some("ghp_merge")).await;
    let s = c.add_to_stack(&repo(), 12, &[7]).await.unwrap();
    assert_eq!(s.members(), vec![5, 6, 7]);
    let r = &stub.requests()[0];
    assert_eq!(r.path_and_query, stacks::add(12));
    assert_eq!(r.authorization.as_deref(), Some("Bearer ghp_merge"));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&r.body).unwrap(),
        json!({ "pull_requests": [7] })
    );
}

#[tokio::test]
async fn unstack_dissolved_or_remaining() {
    let stub = GithubStub::start().await;
    stub.on(
        "POST",
        &stacks::unstack(12),
        vec![StubResponse::status(204)],
    );
    stub.on(
        "POST",
        &stacks::unstack(13),
        vec![StubResponse::ok(stack(13, true, &[(8, true)]))],
    );
    let (c, _db) = client(&stub, None, Some("ghp_merge")).await;
    assert_eq!(c.unstack(&repo(), 12).await.unwrap(), Unstacked::Dissolved);
    match c.unstack(&repo(), 13).await.unwrap() {
        Unstacked::Remaining(s) => assert_eq!(s.members(), vec![8]),
        other => panic!("{other:?}"),
    }
    let r = &stub.requests()[0];
    assert_eq!(r.method, "POST");
    assert!(r.body.is_empty(), "unstack sends no body: {}", r.body);
    assert_eq!(r.authorization.as_deref(), Some("Bearer ghp_merge"));
}

#[tokio::test]
async fn stack_error_classes() {
    let stub = GithubStub::start().await;
    // Unscripted: the stub's 404, as GitHub answers a repository without stacks.
    stub.on(
        "POST",
        &stacks::add(12),
        vec![StubResponse::json(
            422,
            json!({ "message": "Validation Failed" }),
        )],
    );
    stub.on(
        "POST",
        &stacks::unstack(12),
        vec![StubResponse::json(
            403,
            json!({ "message": "Resource not accessible by integration" }),
        )],
    );
    stub.on(
        "POST",
        &stacks::unstack(13),
        vec![StubResponse::rate_limited(T0.unix_timestamp() + 600)],
    );
    let (c, _db) = client(&stub, Some("ghp_read"), Some("ghp_merge")).await;
    let missing = c.create_stack(&repo(), &[5, 6]).await.unwrap_err();
    assert_eq!(missing, StackError::Unavailable);
    assert_eq!(missing.class(), "stacks_unavailable");
    assert_eq!(
        c.stack_for_pr(&repo(), 5).await.unwrap_err(),
        StackError::Unavailable
    );
    let invalid = c.add_to_stack(&repo(), 12, &[7]).await.unwrap_err();
    assert_eq!(invalid, StackError::Invalid);
    assert_eq!(invalid.class(), "stack_invalid");
    let forbidden = c.unstack(&repo(), 12).await.unwrap_err();
    assert_eq!(
        forbidden,
        StackError::Forbidden {
            credential: "AXL_GITHUB_MERGE_TOKEN".into()
        }
    );
    assert_eq!(forbidden.class(), "forbidden");
    let limited = c.unstack(&repo(), 13).await.unwrap_err();
    assert!(
        matches!(limited, StackError::Gh(GhError::RateLimited { .. })),
        "{limited:?}"
    );
    assert_eq!(limited.class(), "rate_limited");
    // Nothing GitHub said, and no token, reaches the words.
    for e in [missing, invalid, forbidden, limited] {
        let text = e.to_string();
        assert!(!text.contains("ghp_"), "{text}");
        assert!(!text.contains("Validation Failed"), "{text}");
    }
}

#[tokio::test]
async fn writes_without_a_write_credential_send_nothing() {
    let stub = GithubStub::start().await;
    let (c, _db) = client(&stub, Some("ghp_read"), None).await;
    assert_eq!(
        c.create_stack(&repo(), &[5, 6]).await.unwrap_err(),
        StackError::Gh(GhError::NoToken)
    );
    assert_eq!(
        c.unstack(&repo(), 1).await.unwrap_err(),
        StackError::Gh(GhError::NoToken)
    );
    // Nonsense arguments are refused before anything is sent.
    assert_eq!(
        c.create_stack(&repo(), &[]).await.unwrap_err(),
        StackError::Invalid
    );
    assert_eq!(
        c.add_to_stack(&repo(), 0, &[7]).await.unwrap_err(),
        StackError::Invalid
    );
    assert!(stub.requests().is_empty());
}

#[tokio::test]
async fn forge_lists_stacks_once_per_repository() {
    let stub = GithubStub::start().await;
    stub.get(
        &stacks::list(1),
        vec![StubResponse::ok(json!([
            stack(347, true, &[(339, false), (343, false)]),
            stack(346, false, &[(338, true), (340, true)]),
        ]))],
    );
    let list = forge(&stub)
        .stacks(&forge_repo())
        .await
        .unwrap()
        .expect("supported");
    assert!(list.complete);
    assert_eq!(
        list.stacks,
        vec![
            ForgeStack {
                number: 347,
                open: true,
                members: vec![339, 343],
            },
            ForgeStack {
                number: 346,
                open: false,
                members: vec![338, 340],
            },
        ]
    );
    let reqs = stub.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].authorization.as_deref(), Some("Bearer ghp_read"));
}

#[tokio::test]
async fn forge_follows_pages_up_to_the_cap() {
    let stub = GithubStub::start().await;
    for page in 1..=STACK_PAGES + 1 {
        let link = format!(
            "<https://api.github.com/repositories/1/stacks?per_page=100&page={}>; rel=\"next\"",
            page + 1
        );
        stub.get(
            &stacks::list(page),
            vec![
                StubResponse::ok(json!([stack(100 - i64::from(page), false, &[(1, true)])]))
                    .header("link", &link),
            ],
        );
    }
    let list = forge(&stub).stacks(&forge_repo()).await.unwrap().unwrap();
    assert!(!list.complete, "cut at the page cap");
    assert_eq!(list.stacks.len(), STACK_PAGES as usize);
    assert_eq!(stub.requests().len(), STACK_PAGES as usize);
}

#[tokio::test]
async fn forge_without_stacks_is_unsupported_and_errors_pass_through() {
    let stub = GithubStub::start().await;
    // Unscripted: 404, a repository with stacks off.
    assert_eq!(forge(&stub).stacks(&forge_repo()).await.unwrap(), None);
    stub.get(
        &stacks::list(1),
        vec![StubResponse::rate_limited(T0.unix_timestamp() + 600)],
    );
    let e = forge(&stub).stacks(&forge_repo()).await.unwrap_err();
    assert!(matches!(e, ObserveError::RateLimited { .. }), "{e:?}");
}
