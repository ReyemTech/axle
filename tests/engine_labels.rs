//! Deterministic PR label classification and the live GitHub reconciliation path.

#[macro_use]
mod common;

use axle::clock::TestClock;
use axle::delivery::engine::decide::{Action, ActionKind, RuleId};
use axle::delivery::engine::labels::{LabelInputs, PullRequestLabelHandler, desired_labels};
use axle::delivery::engine::registry::{ActionHandler, ActionTarget, HandlerOutcome};
use axle::delivery::github::client::{GhError, GithubClient};
use axle::delivery::github::credentials::{ByPurpose, GithubProviders, SecretToken, StaticToken};
use axle::delivery::links::RepoRef;
use axle::store::PrKey;
use common::github_stub::{GithubStub, StubResponse};
use std::sync::Arc;
use time::macros::datetime;

#[test]
fn title_then_snapshot_commits_determine_type_and_metadata_labels() {
    let labels = desired_labels(&LabelInputs {
        title: "PR title without a conventional prefix",
        commits: &["feat(api)!: add endpoint".into()],
        files: &["src/service/auth.rs".into()],
        risk: "high",
        harness: Some("codex"),
        stacked: true,
    });
    assert_eq!(
        labels,
        [
            "agent:codex",
            "axle",
            "breaking",
            "feature",
            "risk:high",
            "security",
            "stacked"
        ]
    );

    let title_wins = desired_labels(&LabelInputs {
        title: "fix: title classification",
        commits: &["feat!: commit classification".into()],
        files: &[],
        risk: "low",
        harness: None,
        stacked: false,
    });
    assert!(title_wins.contains(&"bug".to_string()));
    assert!(!title_wins.contains(&"feature".to_string()));
    assert!(title_wins.contains(&"breaking".to_string()));
}

#[tokio::test]
async fn live_reconciliation_preserves_manual_labels_and_removes_old_axle_labels() {
    let (store, _db) = common::sqlite_store().await;
    let stub = GithubStub::start().await;
    let read: Arc<dyn axle::delivery::github::credentials::GithubCredentials> =
        Arc::new(StaticToken(Some(SecretToken::new("read-token".into()))));
    let merge: Arc<dyn axle::delivery::github::credentials::GithubCredentials> =
        Arc::new(StaticToken(Some(SecretToken::new("merge-token".into()))));
    let client = GithubClient::new(
        stub.url.clone(),
        Arc::new(ByPurpose(GithubProviders {
            read,
            merge: Some(merge),
        })),
        store,
        Arc::new(TestClock::new(datetime!(2026-12-15 10:00 UTC))),
    );
    let repo = RepoRef::parse("acme/web").unwrap();
    stub.get(
        "/repos/acme/web/issues/4/labels?per_page=100&page=1",
        vec![StubResponse::ok(serde_json::json!([
            {"name":"team-owned","description":"Set by a person"}
        ]))
        .header(
            "link",
            "<https://api.github.com/repos/acme/web/issues/4/labels?per_page=100&page=2>; rel=\"next\"",
        )],
    );
    stub.get(
        "/repos/acme/web/issues/4/labels?per_page=100&page=2",
        vec![StubResponse::ok(serde_json::json!([
            {"name":"old","description":"Managed by Axle (delivery engine)."}
        ]))],
    );
    stub.get(
        "/repos/acme/web/labels/bug",
        vec![StubResponse::status(404)],
    );
    stub.on(
        "POST",
        "/repos/acme/web/labels",
        vec![StubResponse::status(201)],
    );
    stub.on(
        "POST",
        "/repos/acme/web/issues/4/labels",
        vec![StubResponse::ok(serde_json::json!([]))],
    );
    stub.on(
        "DELETE",
        "/repos/acme/web/issues/4/labels/old",
        vec![StubResponse::status(200)],
    );

    assert!(
        client
            .reconcile_pr_labels(&repo, 4, &["bug".to_string()])
            .await
            .unwrap()
    );
    let requests = stub.requests();
    let added = requests
        .iter()
        .find(|request| {
            request.method == "POST" && request.path_and_query.ends_with("/issues/4/labels")
        })
        .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&added.body).unwrap(),
        serde_json::json!({"labels":["bug"]})
    );
    assert!(requests.iter().any(
        |request| request.method == "DELETE" && request.path_and_query.ends_with("/labels/old")
    ));
    assert!(requests.iter().any(|request| {
        request.method == "GET"
            && request.path_and_query == "/repos/acme/web/issues/4/labels?per_page=100&page=2"
    }));
    assert!(
        requests
            .iter()
            .filter(|request| request.method == "GET" && request.path_and_query.contains("/labels"))
            .all(|request| request.authorization.as_deref() == Some("Bearer merge-token"))
    );
    assert!(requests.iter().any(|request| request.method == "POST"
        && request.path_and_query.ends_with("/labels")
        && request.body.contains("Managed by Axle")));
    assert!(
        requests
            .iter()
            .all(|request| request.path_and_query != "/repos/acme/web/issues/4/labels/team-owned")
    );
}

#[tokio::test]
async fn no_op_reconciliation_checks_labels_without_writing_to_github() {
    let (store, _db) = common::sqlite_store().await;
    let stub = GithubStub::start().await;
    let client = GithubClient::new(
        stub.url.clone(),
        Arc::new(StaticToken(Some(SecretToken::new("merge-token".into())))),
        store,
        Arc::new(TestClock::new(datetime!(2026-12-15 10:00 UTC))),
    );
    let repo = RepoRef::parse("acme/web").unwrap();
    stub.get(
        "/repos/acme/web/issues/4/labels?per_page=100&page=1",
        vec![StubResponse::ok(serde_json::json!([
            {"name":"bug","description":"Managed by Axle (delivery engine)."}
        ]))],
    );
    stub.get(
        "/repos/acme/web/labels/bug",
        vec![StubResponse::ok(serde_json::json!({
            "name":"bug",
            "description":"Managed by Axle (delivery engine)."
        }))],
    );

    assert!(
        !client
            .reconcile_pr_labels(&repo, 4, &["bug".to_string()])
            .await
            .unwrap(),
        "a new-head check with matching GitHub labels should report no label mutation"
    );
    assert!(
        stub.requests()
            .iter()
            .all(|request| { request.method == "GET" })
    );
}

#[tokio::test]
async fn successful_same_head_reconciliation_replaces_the_persisted_label_mark() {
    let (store, _db) = common::sqlite_store().await;
    let stub = GithubStub::start().await;
    let clock = Arc::new(TestClock::new(datetime!(2026-12-15 10:00 UTC)));
    let client = Arc::new(GithubClient::new(
        stub.url.clone(),
        Arc::new(StaticToken(Some(SecretToken::new("merge-token".into())))),
        store.clone(),
        clock.clone(),
    ));
    let handler = PullRequestLabelHandler::new(client, store.clone(), clock);
    let key = PrKey {
        forge: "github".into(),
        host: "github.com".into(),
        repo_path: "acme/web".into(),
        number: 4,
    };
    let head = "same-head";
    stub.get(
        "/repos/acme/web/issues/4/labels?per_page=100&page=1",
        vec![StubResponse::ok(serde_json::json!([]))],
    );
    for name in ["axle", "bug", "feature"] {
        stub.get(
            &format!("/repos/acme/web/labels/{name}"),
            vec![StubResponse::ok(serde_json::json!({
                "name": name,
                "description": "Managed by Axle (delivery engine)."
            }))],
        );
    }
    stub.on(
        "POST",
        "/repos/acme/web/issues/4/labels",
        vec![StubResponse::ok(serde_json::json!([]))],
    );

    for (action_key, labels) in [
        ("transition-1", vec!["axle", "bug"]),
        ("transition-2", vec!["axle", "feature"]),
        ("transition-3", vec!["axle", "bug"]),
    ] {
        let action = Action {
            rule: RuleId("pr_labels"),
            kind: ActionKind::Custom {
                kind: "axle.pr_labels".into(),
                payload: serde_json::json!({"labels": labels}),
            },
            idempotency_key: action_key.into(),
            reason: "regression test".into(),
        };
        let outcome = handler
            .execute(
                &action,
                &ActionTarget {
                    key: &key,
                    head_sha: head,
                    task_id: None,
                },
            )
            .await;
        assert_eq!(outcome, HandlerOutcome::Done);

        let marks = store.engine_marks(&key).await.unwrap();
        assert_eq!(marks.len(), 1, "same-head writes update one persisted mark");
        assert_eq!(marks[0].head_sha, head);
        assert_eq!(marks[0].detail["labels"], serde_json::json!(labels));
        assert_eq!(marks[0].detail["action_key"], action_key);
    }
}

#[tokio::test]
async fn live_reconciliation_surfaces_a_github_permission_refusal() {
    let (store, _db) = common::sqlite_store().await;
    let stub = GithubStub::start().await;
    let client = GithubClient::new(
        stub.url.clone(),
        Arc::new(StaticToken(Some(SecretToken::new("token".into())))),
        store,
        Arc::new(TestClock::new(datetime!(2026-12-15 10:00 UTC))),
    );
    let repo = RepoRef::parse("acme/web").unwrap();
    stub.get(
        "/repos/acme/web/issues/4/labels?per_page=100&page=1",
        vec![StubResponse::ok(serde_json::json!([]))],
    );
    stub.get(
        "/repos/acme/web/labels/bug",
        vec![StubResponse::status(404)],
    );
    stub.on(
        "POST",
        "/repos/acme/web/labels",
        vec![StubResponse::status(201)],
    );
    stub.on(
        "POST",
        "/repos/acme/web/issues/4/labels",
        vec![StubResponse::json(
            403,
            serde_json::json!({"message": "Resource not accessible by integration"}),
        )],
    );

    assert_eq!(
        client
            .reconcile_pr_labels(&repo, 4, &["bug".to_string()])
            .await,
        Err(GhError::Unexpected(403))
    );
}
