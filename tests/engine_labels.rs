//! Deterministic PR label classification and the live GitHub reconciliation path.

use crate::common;

use axle::clock::TestClock;
use axle::delivery::engine::decide::{
    Decision, DeliveryContext, RuleContext, TaskLink, auto_merge, stack_order,
};
use axle::delivery::engine::labels::{
    LabelInputs, PullRequestLabelHandler, PullRequestLabels, desired_labels,
};
use axle::delivery::engine::model::PrSnapshot;
use axle::delivery::engine::registry::{ActionHandler, ActionTarget, HandlerOutcome, Rule};
use axle::delivery::engine::review::Codex;
use axle::delivery::github::client::{GhError, GithubClient};
use axle::delivery::github::credentials::{ByPurpose, GithubProviders, SecretToken, StaticToken};
use axle::delivery::links::RepoRef;
use axle::store::{EngineMark, PrKey};
use common::github_stub::{GithubStub, StubResponse};
use std::sync::Arc;
use time::macros::datetime;
use uuid::Uuid;

#[test]
fn title_then_snapshot_commits_determine_type_and_metadata_labels() {
    let labels = desired_labels(&LabelInputs {
        title: "PR title without a conventional prefix",
        commits: &["feat(api)!: add endpoint".into()],
        files: &["src/service/auth.rs".into()],
        risk: "high",
        harness: Some("codex"),
        stacked: true,
        auto_merged: false,
        dequeued: false,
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
        auto_merged: false,
        dequeued: false,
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
    let repeated = |body: serde_json::Value| {
        std::iter::repeat_with(|| StubResponse::ok(body.clone()))
            .take(4)
            .collect()
    };
    stub.get(
        "/repos/acme/web/issues/4/labels?per_page=100&page=1",
        repeated(serde_json::json!([])),
    );
    for name in ["axle", "bug", "feature"] {
        stub.get(
            &format!("/repos/acme/web/labels/{name}"),
            repeated(serde_json::json!({
                "name": name,
                "description": "Managed by Axle (delivery engine)."
            })),
        );
    }
    stub.get(
        "/repos/acme/web/labels/risk%3Ahigh",
        repeated(serde_json::json!({
            "name": "risk:high",
            "description": "Managed by Axle (delivery engine)."
        })),
    );
    stub.on(
        "POST",
        "/repos/acme/web/issues/4/labels",
        repeated(serde_json::json!([])),
    );

    let mut snapshot: PrSnapshot = serde_json::from_value(serde_json::json!({
        "repo": {"forge":"github", "host":"github.com", "path":"acme/web"},
        "change": {
            "number":4, "state":"open", "draft":false, "title":"fix: endpoint",
            "author":{"login":"octo","bot":false}, "source_branch":"feature",
            "target_branch":"main", "default_branch":"main", "head_sha":head,
            "base_sha":"base", "mergeable":true, "merge_state":"clean",
            "commits":[], "commits_complete":true, "files":[], "files_complete":true,
            "patch_hash":null, "merge_commit_sha":null, "merged_at":null,
            "merge_method":null
        },
        "checks":{"rollup":"passing","complete":true,"items":[]},
        "reviews":{"items":[],"complete":true},
        "threads":{"items":[],"complete":true},
        "conversation":{"comments":[],"complete":true},
        "taken_at":"2026-12-15T10:00:00Z", "observed_with":"test"
    }))
    .unwrap();
    let delivery = DeliveryContext::default();
    let context = RuleContext {
        task: Some(TaskLink {
            task_id: Uuid::nil(),
            status: axle::domain::TaskStatus::Review,
            stage: None,
            completed_at: None,
            live_children: 0,
            expected_prs: None,
            specs_pending: None,
        }),
        review_max_rounds: 0,
        review_timeout: time::Duration::minutes(30),
        first_round_wait: time::Duration::minutes(15),
        review_blocking_severity: axle::domain::Severity::P2,
        can_write: true,
        reviewer: &Codex,
        auto_complete: false,
        retarget_stacked: false,
        register_stacks: false,
        stack: &[],
        parents: &[],
        unlinked_parents: &[],
        unread_bases: &[],
        siblings: &[],
        unlinked_siblings: &[],
        stack_members: &[],
        delivery: &delivery,
        extensions: &Default::default(),
        auto_merge: auto_merge::off(),
        stack_order: stack_order::none(),
    };

    let mut keys = Vec::new();
    for title in [
        "fix: endpoint",
        "feat: endpoint",
        "fix: endpoint",
        "feat: endpoint",
    ] {
        snapshot.change.title = title.into();
        let marks = store.engine_marks(&key).await.unwrap();
        let action = match PullRequestLabels.decide(
            &snapshot,
            &marks,
            &context,
            datetime!(2026-12-15 10:00 UTC),
        ) {
            Decision::Act(action) => action,
            other => panic!("expected a label transition for {title}, got {other:?}"),
        };
        assert!(
            !keys.contains(&action.idempotency_key),
            "transition key was reused"
        );
        keys.push(action.idempotency_key.clone());
        let labels = action.kind.detail()["labels"].as_array().unwrap().clone();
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
        assert_eq!(outcome, HandlerOutcome::Done, "{:?}", stub.requests());

        let marks = store.engine_marks(&key).await.unwrap();
        assert_eq!(marks.len(), 1, "same-head writes update one persisted mark");
        assert_eq!(marks[0].head_sha, head);
        assert_eq!(marks[0].detail["labels"], serde_json::json!(labels));
        assert_eq!(marks[0].detail["action_key"], action.idempotency_key);
        assert!(
            matches!(
                PullRequestLabels.decide(
                    &snapshot,
                    &marks,
                    &context,
                    datetime!(2026-12-15 10:00 UTC)
                ),
                Decision::Satisfied { .. }
            ),
            "persisted desired labels should satisfy a same-state reconciliation"
        );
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

/// The labels `PullRequestLabels` plans for `snapshot` under `marks` (a linked task in
/// review), and the `dequeued` flag it hands the handler; `None` when it skips.
fn planned(snapshot: &PrSnapshot, marks: &[EngineMark]) -> Option<(Vec<String>, bool)> {
    decided(snapshot, marks).map(|(labels, dequeued, _)| (labels, dequeued))
}

/// [`planned`], and whether the rule acts (not satisfied).
fn decided(snapshot: &PrSnapshot, marks: &[EngineMark]) -> Option<(Vec<String>, bool, bool)> {
    let (action, acts) = match decision(snapshot, marks) {
        Decision::Act(action) => (action, true),
        Decision::Satisfied {
            replay: Some(action),
            ..
        } => (*action, false),
        _ => return None,
    };
    let detail = action.kind.detail();
    let labels = serde_json::from_value(detail["labels"].clone()).unwrap();
    Some((labels, detail["dequeued"] == serde_json::json!(true), acts))
}

/// `PullRequestLabels`' decision for `snapshot` under `marks`, a linked task in review.
fn decision(snapshot: &PrSnapshot, marks: &[EngineMark]) -> Decision {
    let delivery = DeliveryContext::default();
    let context = RuleContext {
        task: Some(TaskLink {
            task_id: Uuid::nil(),
            status: axle::domain::TaskStatus::Review,
            stage: None,
            completed_at: None,
            live_children: 0,
            expected_prs: None,
            specs_pending: None,
        }),
        review_max_rounds: 0,
        review_timeout: time::Duration::minutes(30),
        first_round_wait: time::Duration::minutes(15),
        review_blocking_severity: axle::domain::Severity::P2,
        can_write: true,
        reviewer: &Codex,
        auto_complete: false,
        retarget_stacked: false,
        register_stacks: false,
        stack: &[],
        parents: &[],
        unlinked_parents: &[],
        unread_bases: &[],
        siblings: &[],
        unlinked_siblings: &[],
        stack_members: &[],
        delivery: &delivery,
        extensions: &Default::default(),
        auto_merge: auto_merge::off(),
        stack_order: stack_order::none(),
    };
    PullRequestLabels.decide(snapshot, marks, &context, datetime!(2026-12-15 10:05 UTC))
}

fn queue_snapshot(state: &str, merge_queue: serde_json::Value) -> PrSnapshot {
    serde_json::from_value(serde_json::json!({
        "repo": {"forge":"github", "host":"github.com", "path":"acme/web"},
        "change": {
            "number":4, "state":state, "draft":false, "title":"fix: endpoint",
            "author":{"login":"octo","bot":false}, "source_branch":"feature",
            "target_branch":"main", "default_branch":"main", "head_sha":"head",
            "base_sha":"base", "mergeable":true, "merge_state":"clean",
            "commits":[], "commits_complete":true, "files":[], "files_complete":true,
            "patch_hash":null, "merge_commit_sha":null, "merged_at":null,
            "merge_method":null
        },
        "checks":{"rollup":"passing","complete":true,"items":[]},
        "reviews":{"items":[],"complete":true},
        "threads":{"items":[],"complete":true},
        "conversation":{"comments":[],"complete":true},
        "taken_at":"2026-12-15T10:02:00Z", "observed_with":"test",
        "merge_queue": merge_queue
    }))
    .unwrap()
}

fn mark(rule: &str, detail: serde_json::Value) -> EngineMark {
    EngineMark {
        key: PrKey {
            forge: "github".into(),
            host: "github.com".into(),
            repo_path: "acme/web".into(),
            number: 4,
        },
        head_sha: "head".into(),
        rule: rule.into(),
        detail,
        created_at: datetime!(2026-12-15 10:00 UTC),
    }
}

#[test]
fn auto_merged_follows_auto_merges_queue_entry_and_dequeued_sticks() {
    let requested = mark(
        "auto_merged_label",
        serde_json::json!({"requested_at": "2026-12-15T10:00:00Z"}),
    );
    let queued = serde_json::json!({"entry": {
        "state": "queued", "position": 1, "enqueued_at": "2026-12-15T10:00:03Z"
    }});
    let has = |labels: &[String], name: &str| labels.iter().any(|l| l == name);

    // Auto-merge's request made the entry: labelled.
    let (labels, dequeued) = planned(
        &queue_snapshot("open", queued.clone()),
        std::slice::from_ref(&requested),
    )
    .unwrap();
    assert!(has(&labels, "auto-merged"), "{labels:?}");
    assert!(!has(&labels, "dequeued") && !dequeued);

    // A snapshot read before the request cannot show the entry yet: the label holds.
    let mut early = queue_snapshot("open", serde_json::json!({"entry": null}));
    early.taken_at = datetime!(2026-12-15 9:59 UTC);
    let (labels, _) = planned(&early, std::slice::from_ref(&requested)).unwrap();
    assert!(has(&labels, "auto-merged"), "{labels:?}");

    // Out of the queue without merging: auto-merged comes off, dequeued goes on.
    let removed = serde_json::json!({"entry": null, "removed": {
        "id": "R1", "at": "2026-12-15T10:01:00Z", "reason": "CI failed"
    }});
    let (labels, dequeued) = planned(
        &queue_snapshot("open", removed),
        std::slice::from_ref(&requested),
    )
    .unwrap();
    assert!(!has(&labels, "auto-merged"), "{labels:?}");
    assert!(has(&labels, "dequeued") && dequeued, "{labels:?}");

    // Queued again (by a person, an hour later): dequeued stays once a mark recorded it, and
    // the person's entry is not auto-merge's.
    let recorded = mark(
        "pr_labels",
        serde_json::json!({"labels": ["axle", "bug", "dequeued"], "dequeued": true}),
    );
    let requeued = serde_json::json!({"entry": {
        "state": "queued", "position": 1, "enqueued_at": "2026-12-15T11:00:00Z"
    }});
    let mut later = queue_snapshot("open", requeued);
    later.taken_at = datetime!(2026-12-15 11:01 UTC);
    let (labels, dequeued) = planned(&later, &[requested.clone(), recorded]).unwrap();
    assert!(has(&labels, "dequeued") && dequeued, "{labels:?}");
    assert!(!has(&labels, "auto-merged"), "{labels:?}");
}

#[test]
fn a_failed_auto_merge_request_reconciles_its_label_away() {
    // The last reconciliation predates the request, and auto-merge added its label on
    // GitHub itself; the request failed, so the PR is open and out of the queue.
    let requested = mark(
        "auto_merged_label",
        serde_json::json!({"requested_at": "2026-12-15T10:00:00Z"}),
    );
    let snapshot = queue_snapshot("open", serde_json::json!({"entry": null}));
    let (labels, _, _) = decided(&snapshot, &[]).unwrap();
    let before = mark(
        "pr_labels",
        serde_json::json!({"labels": labels, "action_key": "earlier"}),
    );
    let (_, _, acts) = decided(&snapshot, std::slice::from_ref(&before)).unwrap();
    assert!(!acts, "unchanged without a request");
    let (labels, _, acts) = decided(&snapshot, &[before, requested]).unwrap();
    assert!(acts, "the request's label is reconciled off");
    assert!(!labels.iter().any(|l| l == "auto-merged"), "{labels:?}");
}

#[test]
fn a_pr_queued_or_merged_by_hand_is_never_labelled_auto_merged() {
    let queued = serde_json::json!({"entry": {
        "state": "queued", "position": 1, "enqueued_at": "2026-12-15T10:00:03Z"
    }});
    let (labels, _) = planned(&queue_snapshot("open", queued), &[]).unwrap();
    assert!(!labels.iter().any(|l| l == "auto-merged"), "{labels:?}");
    // A merged PR is not relabelled at all: auto-merge adds its label as it acts.
    assert_eq!(
        planned(
            &queue_snapshot("merged", serde_json::json!({"entry": null})),
            &[]
        ),
        None
    );
}

#[test]
fn an_unconfirmed_auto_merge_request_never_plans_the_label() {
    let has = |labels: &[String]| labels.iter().any(|l| l == "auto-merged");
    // Sent, not yet merged or queued by GitHub (it may refuse): no label, pending or not.
    let unconfirmed = mark(
        "auto_merged_label",
        serde_json::json!({
            "requested_at": "2026-12-15T10:00:00Z", "pending": true, "confirmed": false,
            "head": "head"
        }),
    );
    let snapshot = queue_snapshot("open", serde_json::json!({"entry": null}));
    let (labels, _) = planned(&snapshot, std::slice::from_ref(&unconfirmed)).unwrap();
    assert!(!has(&labels), "{labels:?}");
    let mut early = snapshot.clone();
    early.taken_at = datetime!(2026-12-15 9:59 UTC);
    let (labels, _) = planned(&early, std::slice::from_ref(&unconfirmed)).unwrap();
    assert!(
        !has(&labels),
        "a snapshot older than the request: {labels:?}"
    );

    // GitHub queued it: confirmed, and the entry is the request's.
    let confirmed = mark(
        "auto_merged_label",
        serde_json::json!({
            "requested_at": "2026-12-15T10:00:00Z", "pending": false, "confirmed": true,
            "head": "head"
        }),
    );
    let queued = serde_json::json!({"entry": {
        "state": "queued", "position": 1, "enqueued_at": "2026-12-15T10:00:03Z"
    }});
    let (labels, _) = planned(
        &queue_snapshot("open", queued),
        std::slice::from_ref(&confirmed),
    )
    .unwrap();
    assert!(has(&labels), "{labels:?}");
}

#[test]
fn a_pending_mark_from_before_confirmed_keeps_auto_merged_until_github_answers() {
    // A mark written before `confirmed` existed keeps its older reading: GitHub is still
    // processing the direct merge, open, not queued, the request unanswered. The same mark
    // is on every PR of a stacked run, so a lower PR keeps it too.
    let pending = mark(
        "auto_merged_label",
        serde_json::json!({"requested_at": "2026-12-15T10:00:00Z", "pending": true, "head": "head"}),
    );
    let snapshot = queue_snapshot("open", serde_json::json!({"entry": null}));
    let (labels, _) = planned(&snapshot, std::slice::from_ref(&pending)).unwrap();
    assert!(labels.iter().any(|l| l == "auto-merged"), "{labels:?}");

    // A push since: GitHub cannot merge the requested head any more, so the label comes off.
    let mut pushed = snapshot.clone();
    pushed.change.head_sha = "newer".into();
    let (labels, _) = planned(&pushed, std::slice::from_ref(&pending)).unwrap();
    assert!(!labels.iter().any(|l| l == "auto-merged"), "{labels:?}");

    // A removal from an earlier queue entry does not end it; one since the request does.
    let older =
        serde_json::json!({"entry": null, "removed": {"id": "R0", "at": "2026-12-15T09:00:00Z"}});
    let (labels, _) = planned(
        &queue_snapshot("open", older),
        std::slice::from_ref(&pending),
    )
    .unwrap();
    assert!(labels.iter().any(|l| l == "auto-merged"), "{labels:?}");
    let since =
        serde_json::json!({"entry": null, "removed": {"id": "R1", "at": "2026-12-15T10:01:00Z"}});
    let (labels, _) = planned(
        &queue_snapshot("open", since),
        std::slice::from_ref(&pending),
    )
    .unwrap();
    assert!(!labels.iter().any(|l| l == "auto-merged"), "{labels:?}");

    // A definite refusal settles the request: the label comes off.
    let refused = mark(
        "auto_merged_label",
        serde_json::json!({"requested_at": "2026-12-15T10:00:00Z", "pending": false}),
    );
    let (labels, _) = planned(&snapshot, std::slice::from_ref(&refused)).unwrap();
    assert!(!labels.iter().any(|l| l == "auto-merged"), "{labels:?}");

    // Merged: the label rule leaves the merged PR (and the label auto-merge added) alone.
    let mut merged = queue_snapshot("merged", serde_json::json!({"entry": null}));
    merged.change.merged_at = Some(datetime!(2026-12-15 10:03 UTC));
    assert_eq!(planned(&merged, &[pending]), None);
}

#[tokio::test]
async fn a_label_pass_decided_before_auto_merge_acted_keeps_its_label() {
    let (store, _db) = common::sqlite_store().await;
    let stub = GithubStub::start().await;
    let clock = Arc::new(TestClock::new(datetime!(2026-12-15 10:05 UTC)));
    let client = Arc::new(GithubClient::new(
        stub.url.clone(),
        Arc::new(StaticToken(Some(SecretToken::new("merge-token".into())))),
        store.clone(),
        clock.clone(),
    ));
    let handler = PullRequestLabelHandler::new(client, store.clone(), clock.clone());
    let snapshot = queue_snapshot("open", serde_json::json!({"entry": null}));
    let key = snapshot.key();
    // The label rule decides first (no auto-merge request yet) ...
    let action = match decision(&snapshot, &[]) {
        Decision::Act(action) => action,
        other => panic!("expected a label action, got {other:?}"),
    };
    // ... then auto-merge acts in the same pass: its mark, and its label on GitHub.
    store
        .merge_engine_mark(&axle::store::EngineMarkWrite {
            key: &key,
            head_sha: "any",
            rule: "auto_merged_label",
            detail: &serde_json::json!({"requested_at": "2026-12-15T10:05:00Z"}),
            now: datetime!(2026-12-15 10:05 UTC),
        })
        .await
        .unwrap();
    stub.get(
        "/repos/acme/web/issues/4/labels?per_page=100&page=1",
        vec![StubResponse::ok(serde_json::json!([
            {"name":"auto-merged","description":"Managed by Axle (delivery engine)."}
        ]))],
    );
    for (name, path) in [
        ("axle", "axle"),
        ("bug", "bug"),
        ("risk:high", "risk%3Ahigh"),
        ("auto-merged", "auto-merged"),
    ] {
        stub.get(
            &format!("/repos/acme/web/labels/{path}"),
            vec![StubResponse::ok(serde_json::json!({
                "name": name, "description": "Managed by Axle (delivery engine)."
            }))],
        );
    }
    stub.on(
        "POST",
        "/repos/acme/web/issues/4/labels",
        vec![StubResponse::ok(serde_json::json!([]))],
    );
    let outcome = handler
        .execute(
            &action,
            &ActionTarget {
                key: &key,
                head_sha: "head",
                task_id: None,
            },
        )
        .await;
    assert_eq!(outcome, HandlerOutcome::Done, "{:?}", stub.requests());
    assert!(
        stub.requests().iter().all(|r| r.method != "DELETE"),
        "auto-merge's label is not taken off: {:?}",
        stub.requests()
    );
    let marks = store.engine_marks(&key).await.unwrap();
    let recorded = marks.iter().find(|m| m.rule == "pr_labels").unwrap();
    assert!(
        recorded.detail["labels"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("auto-merged")),
        "{:?}",
        recorded.detail
    );
}
