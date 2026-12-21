//! The GitHub adapter's merge-queue read against the scripted stub: the PR snapshot carries
//! `mergeQueueEntry` and the latest merge-queue event (recorded payload shapes), and a
//! credential GitHub refuses those fields to reads PRs as before, without the queue view,
//! and is not asked again for an hour.

use crate::common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::delivery::engine::Forge;
use axle::delivery::engine::github::{GithubForge, GithubForgeOptions, QUEUE_RETRY_AFTER};
use axle::delivery::engine::merge_queue::{QueueEntry, QueueRemoval, QueueState};
use axle::delivery::engine::model::{CrState, ForgeKind, ForgeRepo};
use axle::delivery::github::credentials::{PurposeTokens, SecretToken};
use common::github_stub::{GithubStub, StubResponse};
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::macros::datetime;

const T0: OffsetDateTime = datetime!(2026-12-09 12:00 UTC);
/// A request for the PR with the merge-queue fragment.
const MQ: &str = "...Cr ...Mq";

fn forge(stub: &GithubStub, clock: Arc<TestClock>) -> GithubForge {
    GithubForge::new(
        stub.url.clone(),
        Arc::new(PurposeTokens {
            read: Some(SecretToken::new("ghp_t".into())),
            merge: None,
        }),
        clock,
        GithubForgeOptions {
            concurrency: 4,
            budget_percent: None,
        },
    )
}

fn forge_repo(stub: &GithubStub) -> ForgeRepo {
    ForgeRepo {
        forge: ForgeKind::Github,
        host: format!("127.0.0.1:{}", stub.url.rsplit(':').next().unwrap()),
        path: "acme/web".into(),
    }
}

/// PR #7, merged (so no files are read), with `extra` merged into its node.
fn one_pr(extra: Value) -> StubResponse {
    let mut pr = json!({
        "id": "PR_7", "number": 7, "title": "t", "state": "MERGED", "isDraft": false,
        "author": {"__typename": "User", "login": "octo"},
        "headRefName": "feat", "headRefOid": "aaa111", "baseRefName": "main",
        "baseRefOid": "bbb", "mergeable": "MERGEABLE", "mergeStateStatus": "CLEAN",
        "mergedAt": "2026-12-09T11:00:00Z"
    });
    for (k, v) in extra.as_object().unwrap() {
        pr[k] = v.clone();
    }
    StubResponse::ok(json!({"data": {
        "rateLimit": {"cost": 1, "remaining": 4999, "resetAt": "2026-12-09T13:00:00Z"},
        "repository": {"defaultBranchRef": {"name": "main"}, "pullRequest": pr}}}))
}

fn bodies(stub: &GithubStub) -> Vec<String> {
    stub.requests()
        .into_iter()
        .filter(|r| r.method == "POST")
        .map(|r| r.body)
        .collect()
}

#[tokio::test]
async fn a_queued_pr_carries_its_entry() {
    let stub = GithubStub::start().await;
    stub.on_body(
        "POST",
        "/graphql",
        MQ,
        vec![one_pr(json!({
            "mergeQueueEntry": {"state": "AWAITING_CHECKS", "position": 2,
                                "enqueuedAt": "2026-12-09T10:00:00Z"},
            "queueEvents": {"nodes": [{"__typename": "AddedToMergeQueueEvent",
                "id": "AMQE_kwDOA1", "createdAt": "2026-12-09T10:00:00Z"}]}
        }))],
    );
    let f = forge(&stub, Arc::new(TestClock::new(T0)));
    let mut s = f
        .observe_one(&forge_repo(&stub), 7, None)
        .await
        .unwrap()
        .unwrap();
    let view = s.merge_queue.clone().expect("read");
    assert_eq!(
        view.entry,
        Some(QueueEntry {
            state: QueueState::AwaitingChecks,
            position: 2,
            enqueued_at: Some(datetime!(2026-12-09 10:00 UTC)),
        })
    );
    assert_eq!(view.removed, None, "the latest event is an addition");
    s.change.state = CrState::Open;
    assert_eq!(s.queued().map(|e| e.position), Some(2));
    assert_eq!(s.dequeued(), None);
}

/// A removal of PR #7 (head `aaa111`) whose merge group was `ggg222`, with `last_push`
/// as the PR's latest removal, force push or commit.
fn removed_pr(reason: &str, last_push: Value) -> StubResponse {
    one_pr(json!({
        "mergeQueueEntry": null,
        "queueEvents": {"nodes": [{"__typename": "RemovedFromMergeQueueEvent",
            "id": "RFMQE_kwDOA9", "createdAt": "2026-12-09T11:30:00Z",
            "reason": reason, "beforeCommit": {"oid": "ggg222"}}]},
        "lastPush": {"nodes": [last_push]}
    }))
}

fn no_push_since() -> Value {
    json!({"__typename": "RemovedFromMergeQueueEvent", "id": "RFMQE_kwDOA9"})
}

#[tokio::test]
async fn a_removed_pr_carries_its_latest_removal() {
    let stub = GithubStub::start().await;
    stub.on_body(
        "POST",
        "/graphql",
        MQ,
        vec![removed_pr("MERGE_CONFLICT", no_push_since())],
    );
    let f = forge(&stub, Arc::new(TestClock::new(T0)));
    let mut s = f
        .observe_one(&forge_repo(&stub), 7, None)
        .await
        .unwrap()
        .unwrap();
    s.change.state = CrState::Open;
    assert_eq!(s.queued(), None);
    assert_eq!(
        s.dequeued(),
        Some(&QueueRemoval {
            id: "RFMQE_kwDOA9".into(),
            at: datetime!(2026-12-09 11:30 UTC),
            reason: Some("MERGE_CONFLICT".into()),
            head_sha: Some("aaa111".into()),
            group_sha: Some("ggg222".into()),
            failed_jobs: vec![],
            failed_test: None,
            run_url: None,
        })
    );
}

#[tokio::test]
async fn a_failed_checks_removal_keeps_the_pr_head() {
    let stub = GithubStub::start().await;
    stub.on_body(
        "POST",
        "/graphql",
        MQ,
        vec![removed_pr("failed_checks", no_push_since())],
    );
    let f = forge(&stub, Arc::new(TestClock::new(T0)));
    let s = f
        .observe_one(&forge_repo(&stub), 7, None)
        .await
        .unwrap()
        .unwrap();
    let removed = s.merge_queue.unwrap().removed.expect("removed");
    // The PR's head, not the merge-group commit GitHub names in `beforeCommit`.
    assert_eq!(removed.head_sha.as_deref(), Some("aaa111"));
    assert_eq!(removed.group_sha.as_deref(), Some("ggg222"));
}

#[tokio::test]
async fn failed_checks_reads_jobs_from_the_group_commit() {
    let stub = GithubStub::start().await;
    stub.on_body(
        "POST",
        "/graphql",
        MQ,
        vec![removed_pr("failed_checks", no_push_since())],
    );
    let run = "https://github.com/acme/web/actions/runs/50723073657";
    stub.on_body(
        "POST",
        "/graphql",
        "object(oid:$sha)",
        vec![StubResponse::ok(json!({"data": {"repository": {"object": {
            "statusCheckRollup": {"contexts": {"nodes": [
                {"__typename": "CheckRun", "name": "lint", "conclusion": "FAILURE",
                    "checkSuite": {"workflowRun": {"url": run}}},
                {"__typename": "CheckRun", "name": "test", "conclusion": "SUCCESS",
                    "checkSuite": {"workflowRun": {"url": run}}},
                {"__typename": "CheckRun", "name": "msrv", "conclusion": "FAILURE",
                    "checkSuite": {"workflowRun": {"url": run}}}
            ]}}
        }}}}))],
    );
    let f = forge(&stub, Arc::new(TestClock::new(T0)));
    let s = f
        .observe_one(&forge_repo(&stub), 7, None)
        .await
        .unwrap()
        .unwrap();
    let removed = s.merge_queue.unwrap().removed.expect("removed");
    assert_eq!(removed.reason.as_deref(), Some("failed_checks"));
    assert_eq!(removed.failed_jobs, vec!["lint", "msrv"]);
    assert_eq!(removed.run_url.as_deref(), Some(run));
    let checks = bodies(&stub)
        .into_iter()
        .find(|b| b.contains("object(oid:$sha)"))
        .expect("the group commit's checks were read");
    assert!(checks.contains("ggg222"), "{checks}");
}

#[tokio::test]
async fn a_push_after_removal_drops_it() {
    for push in [
        json!({"__typename": "HeadRefForcePushedEvent"}),
        json!({"__typename": "PullRequestCommit"}),
    ] {
        let stub = GithubStub::start().await;
        stub.on_body(
            "POST",
            "/graphql",
            MQ,
            vec![removed_pr("failed_checks", push.clone())],
        );
        let f = forge(&stub, Arc::new(TestClock::new(T0)));
        let mut s = f
            .observe_one(&forge_repo(&stub), 7, None)
            .await
            .unwrap()
            .unwrap();
        s.change.state = CrState::Open;
        assert_eq!(s.merge_queue.as_ref().unwrap().removed, None, "{push}");
        assert_eq!(s.dequeued(), None, "{push}");
        assert!(
            !bodies(&stub).iter().any(|b| b.contains("object(oid:$sha)")),
            "a dropped removal reads no checks"
        );
    }
}

#[tokio::test]
async fn merge_queue_removed_as_merged_still_uses_authoritative_pr_state() {
    let stub = GithubStub::start().await;
    stub.on_body(
        "POST",
        "/graphql",
        MQ,
        vec![one_pr(json!({
            "mergeQueueEntry": null,
            "queueEvents": {"nodes": [{"__typename": "RemovedFromMergeQueueEvent",
                "id": "RFMQE_merged", "createdAt": "2026-12-09T11:30:00Z",
                "reason": "MERGED", "beforeCommit": {"oid": "aaa111"}}]}
        }))],
    );
    let f = forge(&stub, Arc::new(TestClock::new(T0)));
    let s = f
        .observe_one(&forge_repo(&stub), 7, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(s.change.state, CrState::Merged);
    assert_eq!(s.change.merged_at, Some(datetime!(2026-12-09 11:00 UTC)));
    assert_eq!(s.dequeued(), None, "merged PRs are not treated as dequeued");
    assert_eq!(
        s.merge_queue
            .as_ref()
            .and_then(|view| view.removed.as_ref())
            .and_then(|removal| removal.reason.as_deref()),
        Some("MERGED")
    );
}

#[tokio::test]
async fn a_pr_never_queued_reads_an_empty_view() {
    let stub = GithubStub::start().await;
    stub.on_body(
        "POST",
        "/graphql",
        MQ,
        vec![one_pr(
            json!({"mergeQueueEntry": null, "queueEvents": {"nodes": []}}),
        )],
    );
    let f = forge(&stub, Arc::new(TestClock::new(T0)));
    let s = f
        .observe_one(&forge_repo(&stub), 7, None)
        .await
        .unwrap()
        .unwrap();
    let view = s.merge_queue.expect("read, even when not queued");
    assert_eq!((view.entry, view.removed), (None, None));
}

/// GitHub refuses the merge-queue fields (an App without "Merge queues: read"): the PR is
/// read again without them, the snapshot has no queue view, and the next reads within
/// `QUEUE_RETRY_AFTER` skip straight to the plain query; after it, the queue is asked again.
#[tokio::test]
async fn a_refused_queue_read_falls_back_to_the_plain_query() {
    let stub = GithubStub::start().await;
    stub.on_body(
        "POST",
        "/graphql",
        MQ,
        vec![StubResponse::ok(json!({
            "data": null,
            "errors": [{"type": "FORBIDDEN",
                        "message": "Resource not accessible by integration",
                        "path": ["repository", "pullRequest", "mergeQueueEntry"]}]
        }))],
    );
    stub.on("POST", "/graphql", vec![one_pr(json!({}))]);
    let clock = Arc::new(TestClock::new(T0));
    let f = forge(&stub, clock.clone());
    let repo = forge_repo(&stub);
    let s = f.observe_one(&repo, 7, None).await.unwrap().unwrap();
    assert_eq!(s.merge_queue, None);
    assert_eq!(s.change.number, 7);
    let sent = bodies(&stub);
    assert_eq!(sent.len(), 2);
    assert!(sent[0].contains(MQ) && !sent[1].contains("mergeQueueEntry"));

    f.observe_one(&repo, 7, None).await.unwrap().unwrap();
    let sent = bodies(&stub);
    assert_eq!(sent.len(), 3, "no queue read while refused");
    assert!(!sent[2].contains("mergeQueueEntry"));

    clock.advance(QUEUE_RETRY_AFTER);
    f.observe_one(&repo, 7, None).await.unwrap().unwrap();
    let sent = bodies(&stub);
    assert!(sent[3].contains(MQ), "asked again after the retry time");
}

/// A server without merge queues names the field in a query error: the same fallback.
#[tokio::test]
async fn an_unknown_queue_field_falls_back_too() {
    let stub = GithubStub::start().await;
    stub.on_body(
        "POST",
        "/graphql",
        MQ,
        vec![StubResponse::ok(json!({
            "errors": [{"message": "Field 'mergeQueueEntry' doesn't exist on type 'PullRequest'"}]
        }))],
    );
    stub.on("POST", "/graphql", vec![one_pr(json!({}))]);
    let f = forge(&stub, Arc::new(TestClock::new(T0)));
    let s = f
        .observe_one(&forge_repo(&stub), 7, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(s.merge_queue, None);
}

/// Any other error still fails the read: only a refusal of the queue fields falls back.
#[tokio::test]
async fn other_errors_still_fail_the_read() {
    let stub = GithubStub::start().await;
    stub.on_body(
        "POST",
        "/graphql",
        MQ,
        vec![StubResponse::ok(json!({
            "data": null,
            "errors": [{"type": "FORBIDDEN", "message": "no",
                        "path": ["repository", "pullRequest"]}]
        }))],
    );
    stub.on("POST", "/graphql", vec![one_pr(json!({}))]);
    let f = forge(&stub, Arc::new(TestClock::new(T0)));
    assert!(f.observe_one(&forge_repo(&stub), 7, None).await.is_err());
    assert_eq!(bodies(&stub).len(), 1, "no plain retry");
}
