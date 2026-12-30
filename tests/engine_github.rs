//! The GitHub engine transport against the scripted stub: GraphQL errors fail the observe,
//! a secondary limit backs the credential off, concurrency is bounded, and no token text
//! reaches an error.

use crate::common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::delivery::engine::forge::{KnownHead, KnownHeads, ListedFiles};
use axle::delivery::engine::github::{GithubForge, GithubForgeOptions};
use axle::delivery::engine::merges;
use axle::delivery::engine::model::{ChangedFile, CrState, ForgeKind, ForgeRepo, MergeMethod};
use axle::delivery::engine::{Forge, ObserveError};
use axle::delivery::followups::{FollowUp, FollowupKind};
use axle::delivery::github::credentials::{
    CredentialError, CredentialSource, GithubCredentials, PurposeTokens, Resolved, SecretToken,
    StaticToken, TokenPurpose,
};
use axle::delivery::hunks::HunkSet;
use axle::delivery::links::RepoRef;
use axle::delivery::patch::{FilePatch, file_digest, patch_hash};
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
        Arc::new(PurposeTokens {
            read: token.map(|t| SecretToken::new(t.into())),
            merge: None,
        }),
        Arc::new(TestClock::new(T0)),
        GithubForgeOptions {
            concurrency,
            budget_percent: None,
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
            credential,
            permission: Some(p),
        } => {
            assert!(p.contains("repository.pullRequests"), "{p}");
            assert_eq!(credential, "AXL_GITHUB_TOKEN");
        }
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
async fn concurrent_requests_reserve_the_budget() {
    let stub = GithubStub::start().await;
    let reset = (T0 + Duration::hours(1)).unix_timestamp().to_string();
    stub.get(
        "/x",
        vec![
            StubResponse::ok(json!([]))
                .header("x-ratelimit-remaining", "5")
                .header("x-ratelimit-reset", &reset)
                .delay(150),
        ],
    );
    let f = Arc::new(GithubForge::new(
        stub.url.clone(),
        Arc::new(StaticToken(Some(SecretToken::new("ghp_t".into())))),
        Arc::new(TestClock::new(T0)),
        GithubForgeOptions {
            concurrency: 4,
            budget_percent: Some(20),
        },
    ));
    // The first answer opens the window at remaining 5 (share 1, nothing spent in it yet):
    // of four concurrent requests only one may be sent, not every one the permits admit.
    f.transport()
        .rest_get::<Value>(&repo("web"), "/x")
        .await
        .unwrap();
    let mut set = tokio::task::JoinSet::new();
    for _ in 0..4 {
        let f = f.clone();
        set.spawn(async move {
            f.transport()
                .rest_get::<Value>(&repo("web"), "/x")
                .await
                .map(|_| ())
        });
    }
    let (mut sent, mut capped) = (0, 0);
    while let Some(r) = set.join_next().await {
        match r.unwrap() {
            Ok(()) => sent += 1,
            Err(e) => {
                assert_eq!(e.class(), "budget_capped");
                capped += 1;
            }
        }
    }
    assert_eq!((sent, capped), (1, 3));
    assert_eq!(stub.requests().len(), 2);
    // The share is spent once the answer is charged: the reservation became the cost.
    let err = f.transport().rest_get::<Value>(&repo("web"), "/x").await;
    assert_eq!(err.unwrap_err().class(), "budget_capped");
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

// ---- observe ----

fn forge_repo(stub: &GithubStub) -> ForgeRepo {
    ForgeRepo {
        forge: ForgeKind::Github,
        host: format!("127.0.0.1:{}", stub.url.rsplit(':').next().unwrap()),
        path: "acme/web".into(),
    }
}

fn gql_pr(number: i64, head: &str) -> Value {
    json!({
        "id": format!("PR_{number}"), "number": number, "title": "t", "state": "OPEN",
        "isDraft": false, "author": {"__typename": "User", "login": "octo"},
        "headRefName": "feat", "headRefOid": head, "baseRefName": "main", "baseRefOid": "bbb",
        "mergeable": "MERGEABLE", "mergeStateStatus": "CLEAN"
    })
}

fn page(prs: Vec<Value>, next: bool) -> StubResponse {
    StubResponse::ok(json!({"data": {
        "rateLimit": {"cost": 1, "remaining": 4999, "resetAt": "2026-12-09T10:00:00Z"},
        "repository": {"defaultBranchRef": {"name": "main"},
            "pullRequests": {"pageInfo": {"hasNextPage": next, "endCursor": "c"}, "nodes": prs}}}}))
}

fn files_path(n: i64, page: u32) -> String {
    format!("/repos/acme/web/pulls/{n}/files?per_page=100&page={page}")
}

/// Scripts `GET /pulls/{n}` (the head check after a files read) to report `sha` on `main`.
fn pr_head(stub: &GithubStub, n: i64, sha: &str) {
    pr_head_on(stub, n, sha, "main");
}

/// `pr_head` with the target branch `base`.
fn pr_head_on(stub: &GithubStub, n: i64, sha: &str, base: &str) {
    stub.get(
        &format!("/repos/acme/web/pulls/{n}"),
        vec![StubResponse::ok(
            json!({"number": n, "head": {"sha": sha}, "base": {"ref": base}}),
        )],
    );
}

/// A changed file counting one added line (a list of only 0/0 files is read again).
fn file(name: &str, patch: Option<&str>) -> Value {
    let mut v = json!({"filename": name, "status": "modified", "additions": 1, "deletions": 0});
    if let Some(p) = patch {
        v["patch"] = json!(p);
    }
    v
}

fn posts(stub: &GithubStub) -> usize {
    stub.requests()
        .iter()
        .filter(|r| r.method == "POST")
        .count()
}

fn file_gets(stub: &GithubStub) -> usize {
    stub.paths()
        .iter()
        .filter(|p| p.contains("/files?"))
        .count()
}

#[tokio::test]
async fn observe_repo_pages_and_maps() {
    let stub = GithubStub::start().await;
    stub.on(
        "POST",
        "/graphql",
        vec![
            page(vec![gql_pr(1, "a1")], true),
            page(vec![gql_pr(2, "a2")], false),
        ],
    );
    stub.get(
        &files_path(1, 1),
        vec![StubResponse::ok(json!([file("a", Some("+x"))]))],
    );
    stub.get(
        &files_path(2, 1),
        vec![StubResponse::ok(json!([file("b", Some("+y"))]))],
    );
    pr_head(&stub, 1, "a1");
    pr_head(&stub, 2, "a2");
    let f = forge(&stub, Some("ghp_t"), 4);
    let repo = forge_repo(&stub);
    let obs = f.observe_repo(&repo, &KnownHeads::new()).await.unwrap();
    assert_eq!(obs.snapshots.len(), 2);
    assert!(!obs.truncated);
    assert_eq!(obs.snapshots[0].repo.host, repo.host);
    assert_eq!(obs.snapshots[1].change.number, 2);
    assert_eq!(obs.snapshots[0].observed_with, "env:AXL_GITHUB_TOKEN");
    assert_eq!(
        obs.snapshots[0].change.default_branch.as_deref(),
        Some("main")
    );
    assert!(obs.snapshots[0].change.patch_hash.is_some());
    assert_eq!(posts(&stub), 2);
    assert_eq!(file_gets(&stub), 2);
    assert!(
        stub.requests()
            .iter()
            .filter(|r| r.method == "POST")
            .all(|r| r.body.contains("rateLimit { cost remaining resetAt }"))
    );
}

/// axl-02087c0b: a page of PRs is fetched once, then made into snapshots one PR at a time
/// (each may read its files first). A PR made later than the fetch carries a later
/// `taken_at` than its data; `read_started_at` (and `read_from`) say when the read began,
/// so a thread resolved and a task completed meanwhile is not judged on this read.
#[tokio::test]
async fn observe_repo_records_when_the_read_started() {
    let stub = GithubStub::start().await;
    stub.on(
        "POST",
        "/graphql",
        vec![page(vec![gql_pr(1, "a1"), gql_pr(2, "a2")], false)],
    );
    stub.get(
        &files_path(1, 1),
        vec![StubResponse::ok(json!([file("a", Some("+x"))])).delay(300)],
    );
    stub.get(
        &files_path(2, 1),
        vec![StubResponse::ok(json!([file("b", Some("+y"))]))],
    );
    pr_head(&stub, 1, "a1");
    pr_head(&stub, 2, "a2");
    let clock = Arc::new(TestClock::new(T0));
    let f = GithubForge::new(
        stub.url.clone(),
        Arc::new(PurposeTokens {
            read: Some(SecretToken::new("ghp_t".into())),
            merge: None,
        }),
        clock.clone(),
        GithubForgeOptions {
            concurrency: 4,
            budget_percent: None,
        },
    );
    // Five minutes pass while PR #1's files are read, after the page was fetched.
    let watcher = {
        let (stub_paths, clock) = (stub.clone(), clock.clone());
        tokio::spawn(async move {
            let want = files_path(1, 1);
            while !stub_paths.paths().iter().any(|p| p == &want) {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            clock.advance(Duration::minutes(5));
        })
    };
    let obs = f
        .observe_repo(&forge_repo(&stub), &KnownHeads::new())
        .await
        .unwrap();
    watcher.await.unwrap();
    let second = &obs.snapshots[1];
    assert_eq!(second.change.number, 2);
    assert_eq!(second.taken_at, T0 + Duration::minutes(5), "made later");
    assert_eq!(second.read_started_at, Some(T0), "from the page read at T0");
    assert_eq!(second.read_from(), T0);
    assert_eq!(obs.snapshots[0].read_started_at, Some(T0));
}

#[tokio::test]
async fn observe_repo_stops_at_page_cap() {
    let stub = GithubStub::start().await;
    stub.on("POST", "/graphql", vec![page(vec![], true)]);
    let f = forge(&stub, Some("ghp_t"), 4);
    let obs = f
        .observe_repo(&forge_repo(&stub), &KnownHeads::new())
        .await
        .unwrap();
    assert_eq!(posts(&stub), 5);
    assert!(obs.truncated);
}

/// A page of open PRs `first..first + count` whose end cursor is `end`.
fn rotation_page(first: i64, count: i64, next: bool, end: &str) -> StubResponse {
    let prs: Vec<Value> = (first..first + count).map(|n| gql_pr(n, "h")).collect();
    StubResponse::ok(json!({"data": {
        "rateLimit": {"cost": 1, "remaining": 4999, "resetAt": "2026-12-09T10:00:00Z"},
        "repository": {"defaultBranchRef": {"name": "main"},
            "pullRequests": {"pageInfo": {"hasNextPage": next, "endCursor": end}, "nodes": prs}}}}))
}

/// 120 open PRs in six pages of 20, keyed by the request's `after`: page `k` follows
/// cursor `c{k}`, the first follows `null`. Known heads match, so no files are read.
fn script_rotation(stub: &GithubStub) -> KnownHeads {
    for k in 0..6i64 {
        let after = if k == 0 {
            "\"after\":null".to_string()
        } else {
            format!("\"after\":\"c{k}\"")
        };
        stub.on_body(
            "POST",
            "/graphql",
            &after,
            vec![rotation_page(k * 20 + 1, 20, k < 5, &format!("c{}", k + 1))],
        );
    }
    (1..=120)
        .map(|n| {
            (
                n,
                KnownHead {
                    head_sha: "h".into(),
                    target_branch: Some("main".into()),
                    patch_hash: Some("p".into()),
                    patch_failed_at: None,
                    files: Some(ListedFiles {
                        files: vec![],
                        complete: true,
                        hunks: Some(HunkSet::default()),
                    }),
                },
            )
        })
        .collect()
}

fn numbers(obs: &axle::delivery::engine::forge::RepoObservation) -> Vec<i64> {
    obs.snapshots.iter().map(|s| s.change.number).collect()
}

fn post_bodies(stub: &GithubStub) -> Vec<String> {
    stub.requests()
        .into_iter()
        .filter(|r| r.method == "POST")
        .map(|r| r.body)
        .collect()
}

#[tokio::test]
async fn observe_repo_rotates_past_the_page_cap() {
    let stub = GithubStub::start().await;
    let known = script_rotation(&stub);
    let f = forge(&stub, Some("ghp_t"), 4);
    let repo = forge_repo(&stub);

    let first = f.observe_repo(&repo, &known).await.unwrap();
    assert!(first.truncated);
    assert_eq!(numbers(&first), (1..=100).collect::<Vec<_>>());

    stub.clear();
    let second = f.observe_repo(&repo, &known).await.unwrap();
    // It reached the last page, but from the kept cursor: it did not list #1-#100.
    assert!(second.truncated, "the pass went on from a kept cursor");
    assert_eq!(numbers(&second), (101..=120).collect::<Vec<_>>());
    let bodies = post_bodies(&stub);
    assert_eq!(bodies.len(), 1);
    assert!(bodies[0].contains("\"after\":\"c5\""), "{}", bodies[0]);

    // The last page cleared the cursor: the next pass starts at the top again.
    stub.clear();
    let third = f.observe_repo(&repo, &known).await.unwrap();
    assert!(third.truncated);
    assert_eq!(numbers(&third), (1..=100).collect::<Vec<_>>());
    assert!(post_bodies(&stub)[0].contains("\"after\":null"));
}

#[tokio::test]
async fn rewind_puts_the_rotation_cursor_back() {
    let stub = GithubStub::start().await;
    let known = script_rotation(&stub);
    let f = forge(&stub, Some("ghp_t"), 4);
    let repo = forge_repo(&stub);
    assert!(f.observe_repo(&repo, &known).await.unwrap().truncated);
    // The engine could not store that pass: the next one reads its pages again.
    f.rewind(&repo);
    stub.clear();
    let again = f.observe_repo(&repo, &known).await.unwrap();
    assert_eq!(numbers(&again), (1..=100).collect::<Vec<_>>());
    assert!(post_bodies(&stub)[0].contains("\"after\":null"));
    // Rewinding that pass puts back its start (the top); a second rewind changes nothing.
    stub.clear();
    f.rewind(&repo);
    f.rewind(&repo);
    let top = f.observe_repo(&repo, &known).await.unwrap();
    assert_eq!(numbers(&top), (1..=100).collect::<Vec<_>>());
    // Without a rewind the rotation goes on past the cap.
    stub.clear();
    let next = f.observe_repo(&repo, &known).await.unwrap();
    assert_eq!(numbers(&next), (101..=120).collect::<Vec<_>>());
    assert!(post_bodies(&stub)[0].contains("\"after\":\"c5\""));
}

#[tokio::test]
async fn observe_repo_drops_a_rejected_cursor() {
    let stub = GithubStub::start().await;
    let known = script_rotation(&stub);
    let f = forge(&stub, Some("ghp_t"), 4);
    let repo = forge_repo(&stub);
    assert!(f.observe_repo(&repo, &known).await.unwrap().truncated);

    // GitHub no longer accepts the kept cursor.
    stub.on_body(
        "POST",
        "/graphql",
        "\"after\":\"c5\"",
        vec![StubResponse::ok(json!({"data": null,
            "errors": [{"message": "`c5` does not appear to be a valid cursor."}]}))],
    );
    stub.clear();
    let obs = f.observe_repo(&repo, &known).await.unwrap();
    assert_eq!(numbers(&obs), (1..=100).collect::<Vec<_>>());
    let bodies = post_bodies(&stub);
    assert_eq!(
        bodies.len(),
        6,
        "the rejected read, then five pages from the top"
    );
    assert!(bodies[1].contains("\"after\":null"));
}

#[tokio::test]
async fn observe_repo_keeps_finished_pages_when_a_page_fails() {
    let stub = GithubStub::start().await;
    let known = script_rotation(&stub);
    stub.on_body(
        "POST",
        "/graphql",
        "\"after\":\"c2\"",
        vec![StubResponse::json(502, json!({}))],
    );
    let f = forge(&stub, Some("ghp_t"), 4);
    let repo = forge_repo(&stub);
    let first = f.observe_repo(&repo, &known).await.unwrap();
    assert_eq!(numbers(&first), (1..=40).collect::<Vec<_>>());
    assert_eq!(first.stopped.map(|e| e.class()), Some("transient"));
    assert!(!first.truncated);

    // The next pass goes on from the first unfinished page and reaches the end.
    stub.on_body(
        "POST",
        "/graphql",
        "\"after\":\"c2\"",
        vec![rotation_page(41, 20, true, "c3")],
    );
    stub.clear();
    let second = f.observe_repo(&repo, &known).await.unwrap();
    assert_eq!(numbers(&second), (41..=120).collect::<Vec<_>>());
    assert_eq!(second.stopped, None);
    assert!(second.truncated, "it did not list #1-#40");
    assert!(post_bodies(&stub)[0].contains("\"after\":\"c2\""));
}

/// One page of `count` open PRs (heads `h{n}`), each with one file, every REST answer
/// carrying a rate window of `remaining` that resets at `reset`.
fn script_cold(stub: &GithubStub, count: i64, remaining: u32, reset: OffsetDateTime) {
    let prs: Vec<Value> = (1..=count).map(|n| gql_pr(n, &format!("h{n}"))).collect();
    stub.on("POST", "/graphql", vec![page(prs, false)]);
    let rate = |r: StubResponse| {
        r.header("x-ratelimit-remaining", &remaining.to_string())
            .header("x-ratelimit-reset", &reset.unix_timestamp().to_string())
    };
    for n in 1..=count {
        stub.get(
            &files_path(n, 1),
            vec![rate(StubResponse::ok(json!([file(
                &format!("f{n}"),
                Some("+x")
            )])))],
        );
        stub.get(
            &format!("/repos/acme/web/pulls/{n}"),
            vec![rate(StubResponse::ok(json!({
                "number": n, "head": {"sha": format!("h{n}")}, "base": {"ref": "main"}
            })))],
        );
    }
}

fn files_read_for(stub: &GithubStub) -> Vec<i64> {
    stub.paths()
        .iter()
        .filter(|p| p.contains("/files?"))
        .map(|p| {
            p.trim_start_matches("/repos/acme/web/pulls/")
                .split('/')
                .next()
                .unwrap()
                .parse()
                .unwrap()
        })
        .collect()
}

/// A cold repository that needs about 2.5 windows of the budget share is read across
/// passes: each pass keeps what it finished, and no stored PR's files are read again.
#[tokio::test]
async fn cold_repo_completes_across_budget_windows() {
    let stub = GithubStub::start().await;
    let clock = Arc::new(TestClock::new(T0));
    let f = GithubForge::new(
        stub.url.clone(),
        Arc::new(StaticToken(Some(SecretToken::new("ghp_t".into())))),
        clock.clone(),
        GithubForgeOptions {
            concurrency: 1,
            budget_percent: Some(20),
        },
    );
    let repo = forge_repo(&stub);
    // 13 cold PRs cost 26 REST requests; a window of 50 gives a share of 10 (plus the
    // request that opens it).
    let mut known = KnownHeads::new();
    let mut passes = 0;
    loop {
        passes += 1;
        assert!(passes <= 5, "the repo never completed");
        script_cold(&stub, 13, 50, T0 + Duration::hours(passes));
        stub.clear();
        let obs = f.observe_repo(&repo, &known).await.unwrap();
        for n in files_read_for(&stub) {
            assert!(!known.contains_key(&n), "PR {n}'s files read again");
        }
        for s in &obs.snapshots {
            known.insert(
                s.change.number,
                KnownHead {
                    head_sha: s.change.head_sha.clone(),
                    target_branch: Some(s.change.target_branch.clone()),
                    patch_hash: s.change.patch_hash.clone(),
                    patch_failed_at: None,
                    files: listed(s),
                },
            );
        }
        match obs.stopped {
            None => break,
            Some(e) => assert_eq!(e.class(), "budget_capped"),
        }
        clock.advance(Duration::hours(1));
    }
    assert_eq!(passes, 3);
    assert_eq!(known.len(), 13);
    assert!(known.values().all(|k| k.patch_hash.is_some()));
}

#[tokio::test]
async fn a_failing_files_read_leaves_only_that_hash_unknown() {
    let stub = GithubStub::start().await;
    script_cold(&stub, 3, 5000, T0 + Duration::hours(1));
    stub.get(
        &files_path(2, 1),
        vec![StubResponse::json(500, json!({"message": "boom"}))],
    );
    let f = forge(&stub, Some("ghp_t"), 4);
    let obs = f
        .observe_repo(&forge_repo(&stub), &KnownHeads::new())
        .await
        .unwrap();
    assert_eq!(obs.stopped, None);
    let hashes: Vec<bool> = obs
        .snapshots
        .iter()
        .map(|s| s.change.patch_hash.is_some())
        .collect();
    assert_eq!(hashes, vec![true, false, true]);
}

#[tokio::test]
async fn patch_hash_only_when_head_moved() {
    let stub = GithubStub::start().await;
    stub.on(
        "POST",
        "/graphql",
        vec![page(vec![gql_pr(7, "aaa")], false)],
    );
    let f = forge(&stub, Some("ghp_t"), 4);
    let repo = forge_repo(&stub);
    let mut known = KnownHeads::new();
    known.insert(
        7,
        KnownHead {
            head_sha: "aaa".into(),
            target_branch: Some("main".into()),
            patch_hash: Some("h".into()),
            patch_failed_at: None,
            files: Some(ListedFiles {
                files: vec![],
                complete: true,
                hunks: Some(HunkSet::default()),
            }),
        },
    );
    let obs = f.observe_repo(&repo, &known).await.unwrap();
    assert_eq!(file_gets(&stub), 0);
    assert_eq!(obs.snapshots[0].change.patch_hash.as_deref(), Some("h"));

    let stub = GithubStub::start().await;
    stub.on(
        "POST",
        "/graphql",
        vec![page(vec![gql_pr(7, "bbb")], false)],
    );
    stub.get(
        &files_path(7, 1),
        vec![StubResponse::ok(json!([file("a", Some("+x"))])).header(
            "link",
            "<http://x/repos/acme/web/pulls/7/files?per_page=100&page=2>; rel=\"next\"",
        )],
    );
    stub.get(
        &files_path(7, 2),
        vec![StubResponse::ok(json!([file("b", Some("+y"))]))],
    );
    pr_head(&stub, 7, "bbb");
    let f = forge(&stub, Some("ghp_t"), 4);
    let repo = forge_repo(&stub);
    let obs = f.observe_repo(&repo, &known).await.unwrap();
    assert_eq!(file_gets(&stub), 2);
    let digest = |n: &str, p: &str| {
        file_digest(&FilePatch {
            filename: n,
            previous_filename: None,
            status: Some("modified"),
            patch: Some(p),
        })
    };
    assert_eq!(
        obs.snapshots[0].change.patch_hash,
        patch_hash(&[digest("a", "+x"), digest("b", "+y")])
    );
}

#[tokio::test]
async fn patch_hash_none_when_head_moves_during_the_files_read() {
    let stub = GithubStub::start().await;
    stub.on(
        "POST",
        "/graphql",
        vec![page(vec![gql_pr(7, "aaa")], false)],
    );
    stub.get(
        &files_path(7, 1),
        vec![StubResponse::ok(json!([file("a", Some("+x"))]))],
    );
    // A push landed after the GraphQL read: the files listed are the new head's.
    pr_head(&stub, 7, "ccc");
    let f = forge(&stub, Some("ghp_t"), 4);
    let obs = f
        .observe_repo(&forge_repo(&stub), &KnownHeads::new())
        .await
        .unwrap();
    let s = &obs.snapshots[0];
    assert_eq!(s.change.head_sha, "aaa");
    assert_eq!(
        s.change.patch_hash, None,
        "no hash for a head we did not read"
    );
    assert_eq!(file_gets(&stub), 1, "no retry loop");
    assert!(
        stub.paths()
            .contains(&"/repos/acme/web/pulls/7".to_string())
    );
}

#[tokio::test]
async fn patch_hash_none_when_a_patch_is_missing() {
    let stub = GithubStub::start().await;
    stub.on(
        "POST",
        "/graphql",
        vec![page(vec![gql_pr(7, "aaa")], false)],
    );
    stub.get(
        &files_path(7, 1),
        vec![StubResponse::ok(json!([file("bin", None)]))],
    );
    let f = forge(&stub, Some("ghp_t"), 4);
    let obs = f
        .observe_repo(&forge_repo(&stub), &KnownHeads::new())
        .await
        .unwrap();
    assert_eq!(obs.snapshots[0].change.patch_hash, None);
}

#[tokio::test]
async fn observe_one_absent_pr_is_none() {
    let stub = GithubStub::start().await;
    stub.on(
        "POST",
        "/graphql",
        vec![StubResponse::ok(
            json!({"data": {"repository": {"pullRequest": null}}}),
        )],
    );
    let f = forge(&stub, Some("ghp_t"), 4);
    assert_eq!(
        f.observe_one(&forge_repo(&stub), 9, None).await.unwrap(),
        None
    );
}

// GitHub answers a missing PR number with `NOT_FOUND` beside null data: that is no PR,
// while a repository the credential cannot see stays `NotFound`.
#[tokio::test]
async fn observe_one_not_found_pr_is_none_but_a_missing_repo_is_an_error() {
    let stub = GithubStub::start().await;
    stub.on(
        "POST",
        "/graphql",
        vec![StubResponse::ok(json!({
            "data": {"repository": {"pullRequest": null}},
            "errors": [{"type": "NOT_FOUND", "path": ["repository", "pullRequest"],
                "message": "Could not resolve to a PullRequest with the number of 9."}]
        }))],
    );
    let f = forge(&stub, Some("ghp_t"), 4);
    assert_eq!(
        f.observe_one(&forge_repo(&stub), 9, None).await.unwrap(),
        None
    );
    stub.on(
        "POST",
        "/graphql",
        vec![StubResponse::ok(json!({
            "data": {"repository": null},
            "errors": [{"type": "NOT_FOUND", "path": ["repository"],
                "message": "Could not resolve to a Repository with the name 'acme/web'."}]
        }))],
    );
    assert_eq!(
        f.observe_one(&forge_repo(&stub), 9, None)
            .await
            .unwrap_err(),
        ObserveError::NotFound
    );
    // A NOT_FOUND on any other field is an error, never a missing PR.
    stub.on(
        "POST",
        "/graphql",
        vec![StubResponse::ok(json!({
            "data": {"repository": {"pullRequest": null}},
            "errors": [{"type": "NOT_FOUND", "path": ["repository", "pullRequest", "author"],
                "message": "Could not resolve to a User."}]
        }))],
    );
    assert!(f.observe_one(&forge_repo(&stub), 9, None).await.is_err());
}

#[tokio::test]
async fn observe_merged_pr() {
    let stub = GithubStub::start().await;
    let mut pr = gql_pr(7, "aaa");
    pr["state"] = json!("MERGED");
    pr["mergedAt"] = json!("2026-12-09T11:00:00Z");
    pr["mergeCommit"] = json!({"oid": "ccc", "parents": {"totalCount": 2}});
    stub.on(
        "POST",
        "/graphql",
        vec![StubResponse::ok(json!({"data": {"repository": {
            "defaultBranchRef": {"name": "main"}, "pullRequest": pr}}}))],
    );
    let f = forge(&stub, Some("ghp_t"), 4);
    let known = KnownHead {
        head_sha: "aaa".into(),
        target_branch: Some("main".into()),
        patch_hash: Some("h".into()),
        patch_failed_at: None,
        files: None,
    };
    let s = f
        .observe_one(&forge_repo(&stub), 7, Some(&known))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(s.change.state, CrState::Merged);
    assert_eq!(s.change.merge_method, Some(MergeMethod::MergeCommit));
    assert_eq!(s.change.patch_hash.as_deref(), Some("h"));
    assert_eq!(file_gets(&stub), 0);
    assert!(!f.capabilities().exact_merge_method);
}

/// A merge first seen merged whose files run past the query's first page lists them over
/// REST once (its merge record links fix-forwards on every file); the patch hash stays
/// unread.
#[tokio::test]
async fn merged_pr_past_the_first_file_page_lists_its_files() {
    let stub = GithubStub::start().await;
    let mut pr = gql_pr(7, "aaa");
    pr["state"] = json!("MERGED");
    pr["mergedAt"] = json!("2026-12-09T11:00:00Z");
    pr["files"] = json!({"totalCount": 2, "nodes": [
        {"path": "a", "additions": 1, "deletions": 0, "changeType": "MODIFIED"}]});
    stub.on(
        "POST",
        "/graphql",
        vec![StubResponse::ok(json!({"data": {"repository": {
            "defaultBranchRef": {"name": "main"}, "pullRequest": pr}}}))],
    );
    stub.get(
        &files_path(7, 1),
        vec![StubResponse::ok(json!([
            file("a", Some("+x")),
            file("b", Some("+y"))
        ]))],
    );
    pr_head(&stub, 7, "aaa");
    let f = forge(&stub, Some("ghp_t"), 4);
    let s = f
        .observe_one(&forge_repo(&stub), 7, None)
        .await
        .unwrap()
        .unwrap();
    let paths: Vec<&str> = s.change.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, ["a", "b"]);
    assert!(s.change.files_complete && s.change.files_listed);
    assert_eq!(s.change.patch_hash, None);
    assert_eq!(file_gets(&stub), 1);
    // Recorded open at this head without a list (its read failed): listed now, the
    // recorded hash kept.
    let known = KnownHead {
        head_sha: "aaa".into(),
        target_branch: Some("main".into()),
        patch_hash: Some("h".into()),
        patch_failed_at: None,
        files: None,
    };
    let s = f
        .observe_one(&forge_repo(&stub), 7, Some(&known))
        .await
        .unwrap()
        .unwrap();
    assert!(s.change.files_complete && s.change.files_listed);
    assert_eq!(s.change.patch_hash.as_deref(), Some("h"));
    assert_eq!(file_gets(&stub), 2);
}

/// A merged PR within the query's first file page that renames a file lists its files
/// over REST (the query names only the new path), so its merge record keeps the old path:
/// a fix renaming `src/a.rs` to `src/b.rs` follows up an earlier merge touching `src/a.rs`.
#[tokio::test]
async fn merged_rename_lists_its_files_and_links_the_old_path() {
    let stub = GithubStub::start().await;
    let mut earlier = gql_pr(1, "a1");
    earlier["state"] = json!("MERGED");
    earlier["title"] = json!("feat: a");
    earlier["mergedAt"] = json!("2026-12-08T11:00:00Z");
    earlier["files"] = json!({"totalCount": 1, "nodes": [
        {"path": "src/a.rs", "additions": 1, "deletions": 0, "changeType": "MODIFIED"}]});
    let mut fix = gql_pr(2, "b2");
    fix["state"] = json!("MERGED");
    fix["title"] = json!("fix: a");
    fix["mergedAt"] = json!("2026-12-09T11:00:00Z");
    fix["files"] = json!({"totalCount": 1, "nodes": [
        {"path": "src/b.rs", "additions": 0, "deletions": 0, "changeType": "RENAMED"}]});
    let one = |pr: Value| {
        StubResponse::ok(json!({"data": {"repository": {
            "defaultBranchRef": {"name": "main"}, "pullRequest": pr}}}))
    };
    stub.on("POST", "/graphql", vec![one(earlier), one(fix)]);
    stub.get(
        &files_path(2, 1),
        vec![StubResponse::ok(json!([
            {"filename": "src/b.rs", "previous_filename": "src/a.rs", "status": "renamed"}
        ]))],
    );
    pr_head(&stub, 2, "b2");
    let f = forge(&stub, Some("ghp_t"), 4);
    let (store, _db) = common::sqlite_store().await;
    let first = f
        .observe_one(&forge_repo(&stub), 1, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        file_gets(&stub),
        0,
        "a complete page without renames is not listed"
    );
    let second = f
        .observe_one(&forge_repo(&stub), 2, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(file_gets(&stub), 1);
    assert!(second.change.files_listed && second.change.files_complete);
    assert_eq!(
        second.change.files[0].previous_path.as_deref(),
        Some("src/a.rs")
    );
    for s in [&first, &second] {
        assert!(merges::record(&*store, s).await.unwrap());
    }
    let row = store.delivery_merge("acme/web", 2).await.unwrap().unwrap();
    assert_eq!(
        row.followup,
        Some(FollowUp {
            of: 1,
            kind: FollowupKind::FixForward,
            link: None,
        })
    );
}

/// A merged PR whose file list read fails transiently fails the observation instead of
/// returning the query's first page as final, so the retry lists every file.
#[tokio::test]
async fn merged_file_list_read_failure_is_retried() {
    let stub = GithubStub::start().await;
    let mut pr = gql_pr(7, "aaa");
    pr["state"] = json!("MERGED");
    pr["mergedAt"] = json!("2026-12-09T11:00:00Z");
    pr["files"] = json!({"totalCount": 2, "nodes": [
        {"path": "a", "additions": 1, "deletions": 0, "changeType": "MODIFIED"}]});
    stub.on(
        "POST",
        "/graphql",
        vec![StubResponse::ok(json!({"data": {"repository": {
            "defaultBranchRef": {"name": "main"}, "pullRequest": pr}}}))],
    );
    stub.get(
        &files_path(7, 1),
        vec![
            StubResponse::status(502),
            StubResponse::ok(json!([file("a", Some("+x")), file("b", Some("+y"))])),
        ],
    );
    pr_head(&stub, 7, "aaa");
    let f = forge(&stub, Some("ghp_t"), 4);
    let err = f
        .observe_one(&forge_repo(&stub), 7, None)
        .await
        .unwrap_err();
    assert!(matches!(err, ObserveError::Transient(_)), "{err:?}");
    let s = f
        .observe_one(&forge_repo(&stub), 7, None)
        .await
        .unwrap()
        .unwrap();
    let paths: Vec<&str> = s.change.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, ["a", "b"]);
    assert!(s.change.files_complete && s.change.files_listed);
}

/// A closed PR carries the recorded patch hash only when its head is the recorded head:
/// a push before the close makes the recorded hash another head's.
#[tokio::test]
async fn closed_pr_carries_hash_only_for_the_recorded_head() {
    let stub = GithubStub::start().await;
    let mut pr = gql_pr(7, "bbb");
    pr["state"] = json!("CLOSED");
    stub.on(
        "POST",
        "/graphql",
        vec![StubResponse::ok(json!({"data": {"repository": {
            "defaultBranchRef": {"name": "main"}, "pullRequest": pr}}}))],
    );
    let f = forge(&stub, Some("ghp_t"), 4);
    let known = |head: &str| KnownHead {
        head_sha: head.into(),
        target_branch: Some("main".into()),
        patch_hash: Some("h".into()),
        patch_failed_at: None,
        files: None,
    };
    let moved = f
        .observe_one(&forge_repo(&stub), 7, Some(&known("aaa")))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(moved.change.state, CrState::Closed);
    assert_eq!(moved.change.patch_hash, None, "aaa's hash is not bbb's");
    let same = f
        .observe_one(&forge_repo(&stub), 7, Some(&known("bbb")))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(same.change.patch_hash.as_deref(), Some("h"));
    assert_eq!(file_gets(&stub), 0, "a closed PR reads no files");
}

/// A retarget without a push changes the patch: the recorded hash is not carried, the files
/// are read again, and a retarget during that read leaves the hash unknown.
#[tokio::test]
async fn retargeted_pr_rereads_its_files() {
    let retargeted = || {
        let mut pr = gql_pr(7, "aaa");
        pr["baseRefName"] = json!("release");
        pr
    };
    let known = || {
        let mut k = KnownHeads::new();
        k.insert(
            7,
            KnownHead {
                head_sha: "aaa".into(),
                target_branch: Some("main".into()),
                patch_hash: Some("h".into()),
                patch_failed_at: None,
                files: None,
            },
        );
        k
    };
    let stub = GithubStub::start().await;
    stub.on("POST", "/graphql", vec![page(vec![retargeted()], false)]);
    stub.get(
        &files_path(7, 1),
        vec![StubResponse::ok(json!([file("a", Some("+x"))]))],
    );
    pr_head_on(&stub, 7, "aaa", "release");
    let f = forge(&stub, Some("ghp_t"), 4);
    let obs = f.observe_repo(&forge_repo(&stub), &known()).await.unwrap();
    assert_eq!(
        file_gets(&stub),
        1,
        "same head, new base: the files are read"
    );
    let hash = obs.snapshots[0].change.patch_hash.clone();
    assert!(hash.is_some());
    assert_ne!(
        hash.as_deref(),
        Some("h"),
        "the old base's hash is not carried"
    );

    // Retargeted back while the files were read: the hash is unknown.
    let stub = GithubStub::start().await;
    stub.on("POST", "/graphql", vec![page(vec![retargeted()], false)]);
    stub.get(
        &files_path(7, 1),
        vec![StubResponse::ok(json!([file("a", Some("+x"))]))],
    );
    pr_head_on(&stub, 7, "aaa", "main");
    let f = forge(&stub, Some("ghp_t"), 4);
    let obs = f.observe_repo(&forge_repo(&stub), &known()).await.unwrap();
    assert_eq!(obs.snapshots[0].change.patch_hash, None);
}

/// The engine's known head for `s`, as the observer reads it back from storage.
/// The file list `s` carries forward, as the observer reads it back from storage.
fn listed(s: &axle::delivery::engine::model::PrSnapshot) -> Option<ListedFiles> {
    s.change.files_listed.then(|| ListedFiles {
        files: s.change.files.clone(),
        complete: s.change.files_complete,
        hunks: s.change.hunks.clone(),
    })
}

fn known_from(s: &axle::delivery::engine::model::PrSnapshot) -> KnownHeads {
    let mut k = KnownHeads::new();
    k.insert(
        s.change.number,
        KnownHead {
            head_sha: s.change.head_sha.clone(),
            target_branch: Some(s.change.target_branch.clone()),
            patch_hash: s.change.patch_hash.clone(),
            patch_failed_at: s.change.patch_failed_at,
            files: listed(s),
        },
    );
    k
}

/// A transient files-read failure leaves the hash unknown and records when; the head is
/// unchanged, so the failed hash is carried until `PATCH_RETRY_AFTER`, then the files are
/// read again and the hash comes back.
#[tokio::test]
async fn failed_patch_read_is_retried_for_an_unchanged_head() {
    use axle::delivery::engine::github::PATCH_RETRY_AFTER;
    let stub = GithubStub::start().await;
    stub.on(
        "POST",
        "/graphql",
        vec![page(vec![gql_pr(7, "aaa")], false)],
    );
    stub.get(
        &files_path(7, 1),
        vec![
            StubResponse::json(502, json!({"message": "bad gateway"})),
            StubResponse::ok(json!([file("a", Some("+x"))])),
        ],
    );
    pr_head(&stub, 7, "aaa");
    let clock = Arc::new(TestClock::new(T0));
    let f = GithubForge::new(
        stub.url.clone(),
        Arc::new(StaticToken(Some(SecretToken::new("ghp_t".into())))),
        clock.clone(),
        GithubForgeOptions {
            concurrency: 1,
            budget_percent: None,
        },
    );
    let repo = forge_repo(&stub);
    let first = f.observe_repo(&repo, &KnownHeads::new()).await.unwrap();
    let s = &first.snapshots[0];
    assert_eq!(s.change.patch_hash, None);
    assert_eq!(s.change.patch_failed_at, Some(T0));
    assert_eq!(file_gets(&stub), 1);

    // Within the backoff: carried, no read.
    clock.advance(PATCH_RETRY_AFTER - Duration::seconds(1));
    stub.clear();
    let second = f.observe_repo(&repo, &known_from(s)).await.unwrap();
    assert_eq!(file_gets(&stub), 0, "no re-read inside the backoff");
    assert_eq!(second.snapshots[0].change.patch_hash, None);
    assert_eq!(
        second.snapshots[0].change.patch_failed_at,
        Some(T0),
        "the first failure time is kept"
    );

    // Past the backoff: read again, and GitHub has recovered.
    clock.advance(Duration::seconds(1));
    stub.clear();
    let third = f
        .observe_repo(&repo, &known_from(&second.snapshots[0]))
        .await
        .unwrap();
    assert_eq!(file_gets(&stub), 1, "the failed hash is read again");
    assert!(third.snapshots[0].change.patch_hash.is_some());
    assert_eq!(third.snapshots[0].change.patch_failed_at, None);

    // The failure survives a round trip through the stored snapshot JSON.
    let json = s.to_json();
    assert!(json.pointer("/change/patch_failed_at").is_some());
    assert!(
        third.snapshots[0]
            .to_json()
            .pointer("/change/patch_failed_at")
            .is_none()
    );
}

/// A hash unknown by nature (a file without a patch) records no failure and is carried for
/// the unchanged head with no re-read, however long ago it was read.
#[tokio::test]
async fn hash_unknown_by_nature_is_carried_without_a_reread() {
    let stub = GithubStub::start().await;
    stub.on(
        "POST",
        "/graphql",
        vec![page(vec![gql_pr(7, "aaa")], false)],
    );
    stub.get(
        &files_path(7, 1),
        vec![StubResponse::ok(json!([file("bin", None)]))],
    );
    // The files are carried, so they are checked against the head even with no hash.
    pr_head(&stub, 7, "aaa");
    let clock = Arc::new(TestClock::new(T0));
    let f = GithubForge::new(
        stub.url.clone(),
        Arc::new(StaticToken(Some(SecretToken::new("ghp_t".into())))),
        clock.clone(),
        GithubForgeOptions {
            concurrency: 1,
            budget_percent: None,
        },
    );
    let repo = forge_repo(&stub);
    let first = f.observe_repo(&repo, &KnownHeads::new()).await.unwrap();
    let s = &first.snapshots[0];
    assert_eq!(s.change.patch_hash, None);
    assert_eq!(s.change.patch_failed_at, None);
    clock.advance(Duration::days(1));
    stub.clear();
    let second = f.observe_repo(&repo, &known_from(s)).await.unwrap();
    assert_eq!(file_gets(&stub), 0);
    assert_eq!(second.snapshots[0].change.patch_hash, None);
    assert_eq!(second.snapshots[0].change.patch_failed_at, None);
}

/// Guard: the stub does not validate GraphQL, so this posts both query texts to real GitHub.
/// Runs with `cargo test --test delivery engine_github:: -- --ignored` and `AXL_LIVE_GITHUB_TOKEN` set.
#[tokio::test]
#[ignore]
async fn live_queries_validate_against_github() {
    let Ok(token) = std::env::var("AXL_LIVE_GITHUB_TOKEN") else {
        return;
    };
    let client = reqwest::Client::new();
    let cases = [
        (
            axle::delivery::engine::github::OPEN_PRS_QUERY,
            json!({"owner": "ReyemTech", "name": "axle", "first": 20, "after": null}),
        ),
        (
            axle::delivery::engine::github::ONE_PR_QUERY,
            json!({"owner": "ReyemTech", "name": "axle", "n": 257}),
        ),
    ];
    for (query, variables) in cases {
        let resp: Value = client
            .post("https://api.github.com/graphql")
            .header("authorization", format!("Bearer {token}"))
            .header("user-agent", "axle-live-query-check")
            .json(&json!({"query": query, "variables": variables}))
            .send()
            .await
            .expect("GitHub answers")
            .json()
            .await
            .expect("GitHub answers JSON");
        assert!(resp.get("errors").is_none(), "errors: {}", resp["errors"]);
    }
}

// ---------------------------------------------------------------- lanes per credential

/// Answers per repository name: an App installation for `acme/a`, the env token for
/// `acme/b`, a key mismatch for `acme/bad`. Records each `report_unauthorized`.
#[derive(Default)]
struct FakeCreds {
    reports: std::sync::Mutex<Vec<CredentialSource>>,
}

#[async_trait::async_trait]
impl GithubCredentials for FakeCreds {
    async fn token_for(
        &self,
        repo: &RepoRef,
        purpose: TokenPurpose,
    ) -> Result<Option<SecretToken>, CredentialError> {
        Ok(self.resolve(repo, purpose).await?.map(|r| r.token))
    }

    async fn resolve(
        &self,
        repo: &RepoRef,
        _purpose: TokenPurpose,
    ) -> Result<Option<Resolved>, CredentialError> {
        match repo.name.as_str() {
            "a" => Ok(Some(Resolved {
                token: SecretToken::new("ghs_app".into()),
                source: CredentialSource::App {
                    installation_id: 7,
                    account: "acme".into(),
                },
            })),
            // Two stored tokens whose UUIDv7 ids share their first 8 hex digits (made
            // within the same ~65 s).
            n @ ("p1" | "p2") => Ok(Some(Resolved {
                token: SecretToken::new(format!("ghp_{n}")),
                source: CredentialSource::StoredPat {
                    id: uuid::Uuid::parse_str(if n == "p1" {
                        "01900000-0000-7000-8000-000000000001"
                    } else {
                        "01900000-0000-7000-8000-000000000002"
                    })
                    .unwrap(),
                    purpose: TokenPurpose::Read,
                    last4: n.into(),
                },
            })),
            "bad" => Err(CredentialError::KeyMismatch {
                what: "stored read token …abcd".into(),
                key_id: "1a2b3c4d".into(),
            }),
            _ => Ok(Some(Resolved {
                token: SecretToken::new("ghp_env".into()),
                source: CredentialSource::Env {
                    var: "AXL_GITHUB_TOKEN",
                },
            })),
        }
    }

    async fn report_unauthorized(&self, source: &CredentialSource) {
        self.reports.lock().unwrap().push(source.clone());
    }
}

fn lane_forge(
    stub: &GithubStub,
    creds: Arc<FakeCreds>,
    concurrency: usize,
    budget: Option<u8>,
) -> GithubForge {
    GithubForge::new(
        stub.url.clone(),
        creds,
        Arc::new(TestClock::new(T0)),
        GithubForgeOptions {
            concurrency,
            budget_percent: budget,
        },
    )
}

#[tokio::test]
async fn lanes_per_credential() {
    let stub = GithubStub::start().await;
    stub.on_as(
        "POST",
        "/graphql",
        "Bearer ghs_app",
        vec![StubResponse::json(403, json!({ "message": "slow" })).header("retry-after", "120")],
    );
    stub.on(
        "POST",
        "/graphql",
        vec![StubResponse::ok(json!({ "data": { "ok": true } }))],
    );
    let f = lane_forge(&stub, Arc::default(), 4, None);
    assert!(matches!(
        query(&f, "a").await,
        Err(ObserveError::SecondaryLimit { .. })
    ));
    // The App's lane is backed off: nothing is sent for it.
    assert!(matches!(
        query(&f, "a").await,
        Err(ObserveError::SecondaryLimit { .. })
    ));
    // The env token's lane is not.
    assert!(query(&f, "b").await.is_ok());
    assert_eq!(stub.requests().len(), 2);
}

/// Stored tokens whose ids share the first 8 hex digits (and so their short label) still
/// get separate lanes: a backoff on one does not hold the other, and snapshots name each.
#[tokio::test]
async fn stored_tokens_with_one_label_get_separate_lanes() {
    let stub = GithubStub::start().await;
    stub.on_as(
        "POST",
        "/graphql",
        "Bearer ghp_p1",
        vec![StubResponse::json(403, json!({ "message": "slow" })).header("retry-after", "120")],
    );
    stub.on(
        "POST",
        "/graphql",
        vec![StubResponse::ok(json!({ "data": { "ok": true } }))],
    );
    let f = lane_forge(&stub, Arc::default(), 4, None);
    assert!(matches!(
        query(&f, "p1").await,
        Err(ObserveError::SecondaryLimit { .. })
    ));
    assert!(query(&f, "p2").await.is_ok(), "p2 has its own lane");
    assert_eq!(stub.requests().len(), 2);
    let p1 = f.transport().served_by(&repo("p1"));
    let p2 = f.transport().served_by(&repo("p2"));
    assert_ne!(p1, p2);
    assert_eq!(p1, "pat:stored/read/01900000000070008000000000000001");
}

#[tokio::test]
async fn budget_per_credential() {
    let stub = GithubStub::start().await;
    let reset = "2026-12-09T10:00:00Z";
    stub.on_as(
        "POST",
        "/graphql",
        "Bearer ghs_app",
        vec![StubResponse::ok(json!({ "data": {
            "rateLimit": { "cost": 1, "remaining": 5, "resetAt": reset } } }))],
    );
    stub.on(
        "POST",
        "/graphql",
        vec![StubResponse::ok(json!({ "data": {
            "rateLimit": { "cost": 1, "remaining": 5000, "resetAt": reset } } }))],
    );
    let f = lane_forge(&stub, Arc::default(), 4, Some(20));
    // remaining 5 at 20 % is a share of 1: the App's lane caps within a few requests.
    let mut capped = false;
    for _ in 0..5 {
        if matches!(query(&f, "a").await, Err(ObserveError::BudgetCapped { .. })) {
            capped = true;
            break;
        }
    }
    assert!(capped, "the App's share runs out");
    let sent = stub.requests().len();
    // The env token's lane has its own budget.
    assert!(query(&f, "b").await.is_ok());
    assert!(query(&f, "b").await.is_ok());
    assert_eq!(stub.requests().len(), sent + 2);
}

#[tokio::test]
async fn credential_error_is_named_class() {
    let stub = GithubStub::start().await;
    let f = lane_forge(&stub, Arc::default(), 4, None);
    let err = query(&f, "bad").await.unwrap_err();
    assert_eq!(err.class(), "key_mismatch");
    assert!(err.to_string().contains("1a2b3c4d"), "{err}");
    assert!(stub.requests().is_empty());
}

#[tokio::test]
async fn unauthorized_reports_to_credentials() {
    let stub = GithubStub::start().await;
    stub.on("POST", "/graphql", vec![StubResponse::status(401)]);
    let creds = Arc::new(FakeCreds::default());
    let f = lane_forge(&stub, creds.clone(), 4, None);
    let err = query(&f, "a").await.unwrap_err();
    assert_eq!(
        err,
        ObserveError::InvalidCredential {
            credential: "App".into()
        }
    );
    assert_eq!(
        *creds.reports.lock().unwrap(),
        vec![CredentialSource::App {
            installation_id: 7,
            account: "acme".into()
        }]
    );
}

#[tokio::test]
async fn missing_permission_names_the_credential() {
    let stub = GithubStub::start().await;
    stub.on(
        "POST",
        "/graphql",
        vec![
            StubResponse::json(403, json!({ "message": "no" }))
                .header("x-accepted-github-permissions", "pull_requests=read"),
        ],
    );
    let f = lane_forge(&stub, Arc::default(), 4, None);
    let err = query(&f, "a").await.unwrap_err();
    assert_eq!(err.to_string(), "App missing Pull requests: read");
}

#[tokio::test]
async fn concurrency_is_bounded_per_lane() {
    let stub = GithubStub::start().await;
    stub.on(
        "POST",
        "/graphql",
        vec![StubResponse::ok(json!({ "data": { "ok": true } })).delay(60)],
    );
    let f = Arc::new(lane_forge(&stub, Arc::default(), 2, None));
    let mut tasks = Vec::new();
    for name in ["a", "a", "a", "a", "a", "b", "b", "b", "b", "b"] {
        let f = f.clone();
        tasks.push(tokio::spawn(async move { query(&f, name).await.is_ok() }));
    }
    for t in tasks {
        assert!(t.await.unwrap());
    }
    // Two lanes of two permits each.
    assert!(stub.max_in_flight() <= 4, "{}", stub.max_in_flight());
    assert!(stub.max_in_flight() > 2, "{}", stub.max_in_flight());
}

#[tokio::test]
async fn observed_with_is_resolved_label() {
    let stub = GithubStub::start().await;
    stub.on(
        "POST",
        "/graphql",
        vec![StubResponse::ok(json!({ "data": { "repository": {
            "defaultBranchRef": { "name": "main" },
            "pullRequests": { "pageInfo": { "hasNextPage": false, "endCursor": null },
                              "nodes": [] } } } }))],
    );
    let f = lane_forge(&stub, Arc::default(), 4, None);
    let repo = ForgeRepo {
        forge: ForgeKind::Github,
        host: f.host().to_string(),
        path: "acme/a".into(),
    };
    f.observe_repo(&repo, &KnownHeads::new()).await.unwrap();
    assert_eq!(
        f.transport().served_by(&repo_ref("acme/a")),
        "app:installation/7"
    );
}

fn repo_ref(path: &str) -> RepoRef {
    RepoRef::parse(path).unwrap()
}

#[tokio::test]
async fn releases_tags_deployments_and_compare() {
    use axle::delivery::engine::forge::ReleaseList;
    use axle::delivery::engine::model::DeployState;
    let stub = GithubStub::start().await;
    stub.on(
        "GET",
        "/repos/acme/web/releases?per_page=20",
        vec![StubResponse::ok(json!([
            { "id": 2, "tag_name": "v1.1.0", "draft": false, "prerelease": false,
              "published_at": "2026-12-09T12:00:00Z" },
            { "id": 1, "tag_name": "v1.0.0", "draft": true, "prerelease": false,
              "published_at": null }
        ]))],
    );
    stub.on(
        "GET",
        "/repos/acme/web/tags?per_page=50",
        vec![StubResponse::ok(
            json!([{ "name": "v2" }, { "name": "v1" }]),
        )],
    );
    stub.on(
        "GET",
        "/repos/acme/web/deployments?per_page=30",
        vec![StubResponse::ok(json!([
            { "id": 11, "sha": "d2", "environment": "production",
              "created_at": "2026-12-09T13:00:00Z" },
            { "id": 10, "sha": "d1", "environment": "staging",
              "created_at": "2026-12-09T12:30:00Z" }
        ]))],
    );
    stub.on(
        "GET",
        "/repos/acme/web/deployments/11/statuses?per_page=1",
        vec![StubResponse::ok(json!([
            { "state": "success", "environment_url": "https://web.example", "target_url": null }
        ]))],
    );
    stub.on(
        "GET",
        "/repos/acme/web/compare/m1...v1.1.0?per_page=1",
        vec![StubResponse::ok(json!({ "status": "ahead" }))],
    );
    stub.on(
        "GET",
        "/repos/acme/web/compare/m1...v0?per_page=1",
        vec![StubResponse::ok(json!({ "status": "behind" }))],
    );
    stub.on(
        "GET",
        "/repos/acme/web/compare/m1...gone?per_page=1",
        vec![StubResponse::status(404)],
    );
    let f = forge(&stub, Some("ghp_t"), 4);
    let r = ForgeRepo {
        forge: ForgeKind::Github,
        host: "github.com".into(),
        path: "acme/web".into(),
    };
    let rel = f
        .releases(&r, ReleaseList::Releases)
        .await
        .unwrap()
        .unwrap();
    // Oldest first, words as the engine keeps them.
    assert_eq!(
        rel.iter().map(|x| x.id.as_str()).collect::<Vec<_>>(),
        ["release:1", "release:2"]
    );
    assert!(rel[0].draft && rel[0].published_at.is_none());
    assert_eq!(rel[1].tag, "v1.1.0");
    let tags = f.releases(&r, ReleaseList::Tags).await.unwrap().unwrap();
    assert_eq!(
        tags.iter().map(|x| x.id.as_str()).collect::<Vec<_>>(),
        ["tag:v1", "tag:v2"]
    );
    let deps = f
        .deployments(&r, Some("Production"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(deps.len(), 1, "only the required environment: {deps:?}");
    assert_eq!(deps[0].id, "deployment:11");
    assert_eq!(deps[0].state, DeployState::Success);
    assert_eq!(deps[0].url.as_deref(), Some("https://web.example"));
    assert_eq!(f.contains(&r, "m1", "v1.1.0").await.unwrap(), Some(true));
    assert_eq!(f.contains(&r, "m1", "v0").await.unwrap(), Some(false));
    assert_eq!(f.contains(&r, "m1", "gone").await.unwrap(), Some(false));
    assert_eq!(f.contains(&r, "m1", "../x").await.unwrap(), None);
}

#[tokio::test]
async fn deployment_statuses_rotate_past_the_cap_to_an_older_success() {
    use axle::delivery::engine::model::DeployState;
    // Seven production deployments, newest first: the five newest stay in progress, the
    // oldest succeeded. Five statuses are read per read; the next read goes on after the
    // last one read, so the old success is reached, and a settled status is not read again.
    let stub = GithubStub::start().await;
    let list: Vec<_> = (1..=7)
        .rev()
        .map(|id| {
            json!({ "id": id, "sha": format!("d{id}"), "environment": "production",
                    "created_at": format!("2026-12-09T1{id}:00:00Z") })
        })
        .collect();
    stub.on(
        "GET",
        "/repos/acme/web/deployments?per_page=30",
        vec![StubResponse::ok(json!(list))],
    );
    for id in 2..=7 {
        stub.on(
            "GET",
            &format!("/repos/acme/web/deployments/{id}/statuses?per_page=1"),
            vec![StubResponse::ok(json!([{ "state": "in_progress" }]))],
        );
    }
    stub.on(
        "GET",
        "/repos/acme/web/deployments/1/statuses?per_page=1",
        vec![StubResponse::ok(json!([
            { "state": "success", "environment_url": "https://web.example", "target_url": null }
        ]))],
    );
    let f = forge(&stub, Some("ghp_t"), 4);
    let r = ForgeRepo {
        forge: ForgeKind::Github,
        host: "github.com".into(),
        path: "acme/web".into(),
    };
    let status_reads = |stub: &GithubStub| {
        stub.paths()
            .into_iter()
            .filter(|p| p.contains("/statuses"))
            .collect::<Vec<_>>()
    };
    let first = f.deployments(&r, None).await.unwrap().unwrap();
    assert_eq!(first.len(), 7);
    assert!(first.iter().all(|d| d.state == DeployState::Pending));
    assert_eq!(status_reads(&stub).len(), 5);
    let second = f.deployments(&r, None).await.unwrap().unwrap();
    let old = second.iter().find(|d| d.id == "deployment:1").unwrap();
    assert_eq!(old.state, DeployState::Success);
    assert_eq!(old.url.as_deref(), Some("https://web.example"));
    assert_eq!(status_reads(&stub).len(), 10);
    // Settled: the success is not read again.
    let _ = f.deployments(&r, None).await.unwrap().unwrap();
    let reads = status_reads(&stub);
    assert_eq!(
        reads
            .iter()
            .filter(|p| p.contains("/deployments/1/"))
            .count(),
        1,
        "{reads:?}"
    );
    let third = f.deployments(&r, None).await.unwrap().unwrap();
    assert_eq!(
        third
            .iter()
            .find(|d| d.id == "deployment:1")
            .map(|d| d.state),
        Some(DeployState::Success)
    );
}

#[tokio::test]
async fn deployment_cursors_are_kept_per_environment() {
    use axle::delivery::engine::model::DeployState;
    // Two environments in one repository, read in turn (two projects tracking different
    // environments): seven deployments each, the five newest in progress, the oldest a
    // success. Each environment's rotation keeps its own cursor, so both reach the old
    // success on their second read instead of restarting at the newest five every time.
    let stub = GithubStub::start().await;
    let mut list = Vec::new();
    for id in (1..=7).rev() {
        list.push(
            json!({ "id": id, "sha": format!("p{id}"), "environment": "production",
                          "created_at": format!("2026-12-09T1{id}:30:00Z") }),
        );
        list.push(
            json!({ "id": id + 10, "sha": format!("s{id}"), "environment": "staging",
                          "created_at": format!("2026-12-09T1{id}:00:00Z") }),
        );
    }
    stub.on(
        "GET",
        "/repos/acme/web/deployments?per_page=30",
        vec![StubResponse::ok(json!(list))],
    );
    for id in (2..=7).chain(12..=17) {
        stub.on(
            "GET",
            &format!("/repos/acme/web/deployments/{id}/statuses?per_page=1"),
            vec![StubResponse::ok(json!([{ "state": "in_progress" }]))],
        );
    }
    for id in [1, 11] {
        stub.on(
            "GET",
            &format!("/repos/acme/web/deployments/{id}/statuses?per_page=1"),
            vec![StubResponse::ok(json!([{ "state": "success" }]))],
        );
    }
    let f = forge(&stub, Some("ghp_t"), 4);
    let r = ForgeRepo {
        forge: ForgeKind::Github,
        host: "github.com".into(),
        path: "acme/web".into(),
    };
    let state = |deps: &[axle::delivery::engine::model::DeploymentSeen], id: &str| {
        deps.iter().find(|d| d.id == id).map(|d| d.state)
    };
    let p1 = f
        .deployments(&r, Some("production"))
        .await
        .unwrap()
        .unwrap();
    let s1 = f.deployments(&r, Some("staging")).await.unwrap().unwrap();
    assert_eq!(state(&p1, "deployment:1"), Some(DeployState::Pending));
    assert_eq!(state(&s1, "deployment:11"), Some(DeployState::Pending));
    let p2 = f
        .deployments(&r, Some("production"))
        .await
        .unwrap()
        .unwrap();
    let s2 = f.deployments(&r, Some("staging")).await.unwrap().unwrap();
    assert_eq!(state(&p2, "deployment:1"), Some(DeployState::Success));
    assert_eq!(state(&s2, "deployment:11"), Some(DeployState::Success));
}

#[tokio::test]
async fn token_expiry_follows_the_latest_answer() {
    let stub = GithubStub::start().await;
    stub.on(
        "POST",
        "/graphql",
        vec![
            StubResponse::ok(json!({ "data": { "x": 1 } })).header(
                "github-authentication-token-expiration",
                "2026-12-31 00:00:00 UTC",
            ),
            // The token was replaced by one that does not expire.
            StubResponse::ok(json!({ "data": { "x": 1 } })),
        ],
    );
    let f = forge(&stub, Some("ghp_t"), 4);
    query(&f, "web").await.unwrap();
    assert_eq!(
        f.transport().token_expires(),
        Some(Some((
            datetime!(2026-12-31 0:00 UTC),
            "AXL_GITHUB_TOKEN".into()
        )))
    );
    query(&f, "web").await.unwrap();
    assert_eq!(f.transport().token_expires(), Some(None));
}

#[tokio::test]
async fn token_expiry_is_the_soonest_of_the_credentials_in_use() {
    let stub = GithubStub::start().await;
    let expiring = |at: &str| {
        StubResponse::ok(json!({ "data": { "x": 1 } }))
            .header("github-authentication-token-expiration", at)
    };
    stub.on(
        "POST",
        "/graphql",
        vec![
            expiring("2027-01-10 00:00:00 UTC"),
            expiring("2027-01-31 00:00:00 UTC"),
            // The env token does not expire.
            StubResponse::ok(json!({ "data": { "x": 1 } })),
        ],
    );
    let clock = Arc::new(TestClock::new(T0));
    let f = GithubForge::new(
        stub.url.clone(),
        Arc::new(FakeCreds::default()),
        clock.clone(),
        GithubForgeOptions {
            concurrency: 4,
            budget_percent: None,
        },
    );
    let t = |q: &GithubForge| q.transport().token_expires();
    query(&f, "p2").await.unwrap();
    query(&f, "p1").await.unwrap();
    query(&f, "web").await.unwrap();
    // Not the last answer's (no expiry): the soonest, named.
    assert_eq!(
        t(&f),
        Some(Some((
            datetime!(2027-01-10 0:00 UTC),
            "stored read token …p2".into()
        )))
    );
    // A credential that stopped answering (its repository no longer delivered) stops
    // counting after a day.
    clock.advance(time::Duration::days(2));
    stub.on(
        "POST",
        "/graphql",
        vec![StubResponse::ok(json!({ "data": { "x": 1 } }))],
    );
    query(&f, "web").await.unwrap();
    assert_eq!(t(&f), Some(None));
    // All aged out: still `Some(None)`, so the stored expiry is cleared, not kept.
    clock.advance(time::Duration::days(2));
    assert_eq!(t(&f), Some(None));
}

/// A PR touching more files than `MAX_PR_FILES` keeps the leading files naming at most
/// `MAX_PR_FILES` paths, marked incomplete, as the removed poller reserved them; not the
/// query's first page. A rename's two paths are kept together, and an unchanged head
/// carries the cut list without reading it again.
#[tokio::test]
async fn oversized_pr_keeps_the_capped_file_list() {
    let stub = GithubStub::start().await;
    stub.on(
        "POST",
        "/graphql",
        vec![page(vec![gql_pr(7, "aaa")], false)],
    );
    for p in 1..=4u32 {
        let mut names: Vec<Value> = (0..if p < 4 { 100 } else { 50 })
            .map(|i| file(&format!("f{p}_{i}"), Some("+x")))
            .collect();
        if p == 3 {
            // The 300th file is a rename: its two paths do not fit in the one slot left.
            names[99]["status"] = json!("renamed");
            names[99]["previous_filename"] = json!("old/f3_99");
        }
        let mut res = StubResponse::ok(json!(names));
        if p < 4 {
            res = res.header(
                "link",
                &format!(
                    "<http://x/repos/acme/web/pulls/7/files?per_page=100&page={}>; rel=\"next\"",
                    p + 1
                ),
            );
        }
        stub.get(&files_path(7, p), vec![res]);
    }
    pr_head(&stub, 7, "aaa");
    let f = forge(&stub, Some("ghp_t"), 4);
    let obs = f
        .observe_repo(&forge_repo(&stub), &KnownHeads::new())
        .await
        .unwrap();
    let s = obs.snapshots[0].clone();
    let c = &s.change;
    assert_eq!(c.files.len(), axle::store::MAX_PR_FILES - 1);
    assert_eq!(c.files[0].path, "f1_0");
    assert_eq!(c.files[298].path, "f3_98", "the rename's pair is not split");
    assert!(!c.files_complete, "the cut list is marked incomplete");
    assert!(c.files_listed);
    let (names, truncated) = axle::delivery::engine::project::files_of(&s);
    assert_eq!(names.len(), axle::store::MAX_PR_FILES - 1);
    assert!(truncated);

    // The same head again: the cut list is carried, not read again.
    stub.clear();
    let again = f
        .observe_repo(&forge_repo(&stub), &known_from(&s))
        .await
        .unwrap();
    assert_eq!(
        file_gets(&stub),
        0,
        "an unchanged oversized PR reads no files"
    );
    assert_eq!(again.snapshots[0].change.files, s.change.files);
    assert!(!again.snapshots[0].change.files_complete);

    // Projection never splits a rename at the cap either.
    let mut full = s.clone();
    full.change
        .files
        .push(axle::delivery::engine::model::ChangedFile {
            path: "new.rs".into(),
            additions: 0,
            deletions: 0,
            change: "renamed".into(),
            previous_path: Some("old.rs".into()),
        });
    full.change.files_complete = true;
    let (names, truncated) = axle::delivery::engine::project::files_of(&full);
    assert_eq!(names.len(), axle::store::MAX_PR_FILES - 1);
    assert!(!names.contains(&"new.rs".to_string()));
    assert!(truncated);
}

/// An open PR observed again at the same head and target carries the file list it read
/// (renames with their old path) instead of falling back to the query's first page, and a
/// list read for another head is never carried.
#[tokio::test]
async fn listed_files_are_carried_for_the_same_head_only() {
    let stub = GithubStub::start().await;
    stub.on(
        "POST",
        "/graphql",
        vec![page(vec![gql_pr(7, "aaa")], false)],
    );
    let mut renamed = file("src/new.rs", Some("+x"));
    renamed["status"] = json!("renamed");
    renamed["previous_filename"] = json!("src/old.rs");
    stub.get(&files_path(7, 1), vec![StubResponse::ok(json!([renamed]))]);
    pr_head(&stub, 7, "aaa");
    let f = forge(&stub, Some("ghp_t"), 4);
    let repo = forge_repo(&stub);
    let first = f.observe_repo(&repo, &KnownHeads::new()).await.unwrap();
    let s = first.snapshots[0].clone();
    assert!(s.change.files_listed);
    assert_eq!(
        s.change.files[0].previous_path.as_deref(),
        Some("src/old.rs")
    );

    stub.clear();
    let second = f.observe_repo(&repo, &known_from(&s)).await.unwrap();
    assert_eq!(file_gets(&stub), 0, "the same head reads no files");
    let c = &second.snapshots[0].change;
    assert!(c.files_listed);
    assert_eq!(c.files, s.change.files);
    assert!(c.files_complete);
    let (names, _) = axle::delivery::engine::project::files_of(&second.snapshots[0]);
    assert_eq!(names, vec!["src/new.rs", "src/old.rs"]);

    // A new head reads its own files; the old head's list is not carried.
    let stub = GithubStub::start().await;
    stub.on(
        "POST",
        "/graphql",
        vec![page(vec![gql_pr(7, "bbb")], false)],
    );
    stub.get(
        &files_path(7, 1),
        vec![StubResponse::ok(json!([file("src/other.rs", Some("+y"))]))],
    );
    pr_head(&stub, 7, "bbb");
    let f = forge(&stub, Some("ghp_t"), 4);
    let third = f
        .observe_repo(&forge_repo(&stub), &known_from(&s))
        .await
        .unwrap();
    assert_eq!(file_gets(&stub), 1);
    let paths: Vec<&str> = third.snapshots[0]
        .change
        .files
        .iter()
        .map(|f| f.path.as_str())
        .collect();
    assert_eq!(paths, vec!["src/other.rs"]);
}

/// Renames name two paths each: 151 of them pass `MAX_PR_FILES` paths, so the list keeps
/// 150 and is marked incomplete.
#[tokio::test]
async fn rename_heavy_pr_is_cut_by_paths() {
    let stub = GithubStub::start().await;
    stub.on(
        "POST",
        "/graphql",
        vec![page(vec![gql_pr(7, "aaa")], false)],
    );
    let renames: Vec<Value> = (0..151)
        .map(|i| {
            let mut f = file(&format!("new{i}"), Some("+x"));
            f["status"] = json!("renamed");
            f["previous_filename"] = json!(format!("old{i}"));
            f
        })
        .collect();
    stub.get(&files_path(7, 1), vec![StubResponse::ok(json!(renames))]);
    pr_head(&stub, 7, "aaa");
    let f = forge(&stub, Some("ghp_t"), 4);
    let obs = f
        .observe_repo(&forge_repo(&stub), &KnownHeads::new())
        .await
        .unwrap();
    let c = &obs.snapshots[0].change;
    assert_eq!(c.files.len(), 150);
    assert!(!c.files_complete);
    let (names, truncated) = axle::delivery::engine::project::files_of(&obs.snapshots[0]);
    assert_eq!(names.len(), axle::store::MAX_PR_FILES);
    assert!(truncated);
}

#[tokio::test]
async fn landing_reads_compare_with_the_default_branch_and_merged_prs_from_a_branch() {
    let stub = GithubStub::start().await;
    // Production case signudoc#16: its merge commit is in main through #17's merge.
    stub.on(
        "GET",
        "/repos/acme/web/compare/m16...main?per_page=1",
        vec![StubResponse::ok(json!({ "status": "ahead" }))],
    );
    stub.on(
        "GET",
        "/repos/acme/web/pulls?state=closed&head=acme%3Apr%2Fartifacthub-fork&base=main&per_page=100&page=1",
        vec![StubResponse::ok(json!([
            { "number": 17, "merged_at": "2026-12-08T13:50:37Z", "merge_commit_sha": "m17" },
            // Closed without merging: not a landing.
            { "number": 12, "merged_at": null, "merge_commit_sha": "x12" }
        ]))],
    );
    let f = forge(&stub, Some("ghp_t"), 4);
    let r = ForgeRepo {
        forge: ForgeKind::Github,
        host: "github.com".into(),
        path: "acme/web".into(),
    };
    assert_eq!(f.contains(&r, "m16", "main").await.unwrap(), Some(true));
    let via = f
        .merged_from(&r, "pr/artifacthub-fork", "main")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        via,
        vec![axle::delivery::engine::model::LandedVia {
            number: 17,
            merge_commit_sha: Some("m17".into()),
            merged_at: Some(time::macros::datetime!(2026-12-08 13:50:37 UTC)),
        }]
    );
    // A branch name that is not a plain ref is never put in a request.
    assert_eq!(
        f.merged_from(&r, "a/../b", "main").await.unwrap(),
        Some(vec![])
    );
}

// ---- review threads past the first page ----

/// Review threads `first..first + count` as GitHub lists them, each with one comment.
fn gql_threads(first: i64, count: i64, total: i64, next: bool, end: &str) -> Value {
    let nodes: Vec<Value> = (first..first + count)
        .map(|n| {
            json!({"isResolved": false, "isOutdated": false, "path": "src/a.rs", "line": n,
                "comments": {"nodes": [{"id": format!("C_{n}"), "databaseId": n,
                    "author": {"__typename": "Bot", "login": "codex"}, "body": format!("finding {n}"),
                    "createdAt": "2026-12-09T09:00:00Z", "url": "u"}]}})
        })
        .collect();
    json!({"totalCount": total, "pageInfo": {"hasNextPage": next, "endCursor": end},
        "nodes": nodes})
}

/// A merged PR (so no files are read) whose query answer holds `threads` as its first page.
fn merged_with_threads(stub: &GithubStub, threads: Value) {
    let mut pr = gql_pr(7, "aaa");
    pr["state"] = json!("MERGED");
    pr["mergedAt"] = json!("2026-12-09T11:00:00Z");
    pr["reviewThreads"] = threads;
    stub.on(
        "POST",
        "/graphql",
        vec![StubResponse::ok(json!({"data": {"repository": {
            "defaultBranchRef": {"name": "main"}, "pullRequest": pr}}}))],
    );
}

fn thread_page(threads: Value) -> StubResponse {
    StubResponse::ok(json!({"data": {
        "rateLimit": {"cost": 1, "remaining": 4999, "resetAt": "2026-12-09T10:00:00Z"},
        "repository": {"pullRequest": {"reviewThreads": threads}}}}))
}

const THREADS_NEEDLE: &str = "reviewThreads(first: 50, after: $after)";

/// A PR with more than 50 review threads follows the threads cursor, so its threads are all
/// read and marked complete.
#[tokio::test]
async fn review_threads_past_the_first_page_are_read() {
    let stub = GithubStub::start().await;
    merged_with_threads(&stub, gql_threads(1, 50, 120, true, "t1"));
    stub.on_body(
        "POST",
        "/graphql",
        "\"after\":\"t1\"",
        vec![thread_page(gql_threads(51, 50, 120, true, "t2"))],
    );
    stub.on_body(
        "POST",
        "/graphql",
        "\"after\":\"t2\"",
        vec![thread_page(gql_threads(101, 20, 120, false, "t3"))],
    );
    let f = forge(&stub, Some("ghp_t"), 4);
    let s = f
        .observe_one(&forge_repo(&stub), 7, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(s.threads.items.len(), 120);
    assert!(s.threads.complete);
    assert_eq!(s.threads.items[119].number, Some(120));
    let bodies: Vec<String> = stub
        .requests()
        .into_iter()
        .filter(|r| r.method == "POST")
        .map(|r| r.body)
        .collect();
    assert_eq!(bodies.len(), 3);
    assert!(bodies[1..].iter().all(|b| b.contains(THREADS_NEEDLE)));
    assert!(bodies[1].contains("\"n\":7"));
}

/// The threads read stops at `MAX_THREAD_PAGES` pages, leaving the threads incomplete.
#[tokio::test]
async fn review_threads_stop_at_the_page_cap() {
    let stub = GithubStub::start().await;
    merged_with_threads(&stub, gql_threads(1, 50, 10_000, true, "t"));
    stub.on_body(
        "POST",
        "/graphql",
        THREADS_NEEDLE,
        vec![thread_page(gql_threads(1, 50, 10_000, true, "t"))],
    );
    let f = forge(&stub, Some("ghp_t"), 4);
    let s = f
        .observe_one(&forge_repo(&stub), 7, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(posts(&stub), 10, "the first page and nine more");
    assert_eq!(s.threads.items.len(), 500);
    assert!(!s.threads.complete);
}

/// A later threads page that fails leaves the threads incomplete; the snapshot is still
/// taken.
#[tokio::test]
async fn a_failed_threads_page_leaves_them_incomplete() {
    let stub = GithubStub::start().await;
    merged_with_threads(&stub, gql_threads(1, 50, 60, true, "t1"));
    stub.on_body(
        "POST",
        "/graphql",
        THREADS_NEEDLE,
        vec![StubResponse::json(502, json!({}))],
    );
    let f = forge(&stub, Some("ghp_t"), 4);
    let s = f
        .observe_one(&forge_repo(&stub), 7, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(s.threads.items.len(), 50);
    assert!(!s.threads.complete);
}

/// Scripts an open PR 7 whose files list counts its lines, and observes it.
async fn listed_pr(stub: &GithubStub) -> axle::delivery::engine::model::PrSnapshot {
    listed_pr_with(stub, KnownHeads::new()).await
}

/// `listed_pr` with the heads already `known`.
async fn listed_pr_with(
    stub: &GithubStub,
    known: KnownHeads,
) -> axle::delivery::engine::model::PrSnapshot {
    stub.on(
        "POST",
        "/graphql",
        vec![page(vec![gql_pr(7, "aaa")], false)],
    );
    let counted = |name: &str, add: i64, del: i64| {
        let mut v = file(name, Some("+x"));
        v["additions"] = json!(add);
        v["deletions"] = json!(del);
        v
    };
    stub.get(
        &files_path(7, 1),
        vec![StubResponse::ok(json!([
            counted("src/a.rs", 12, 3),
            counted("Cargo.lock", 40, 9)
        ]))],
    );
    pr_head(stub, 7, "aaa");
    let f = forge(stub, Some("ghp_t"), 4);
    let mut obs = f.observe_repo(&forge_repo(stub), &known).await.unwrap();
    obs.snapshots.remove(0)
}

#[tokio::test]
async fn listed_files_keep_their_line_counts() {
    let stub = GithubStub::start().await;
    let snap = listed_pr(&stub).await;
    let a = &snap.change.files[0];
    assert_eq!(a.path, "src/a.rs");
    assert_eq!((a.additions, a.deletions), (12, 3));
}

/// The REST list an open PR was read with carries to its merge, whose record counts its
/// lines (lockfiles left out).
#[tokio::test]
async fn merged_listed_pr_records_its_size() {
    let stub = GithubStub::start().await;
    let open = listed_pr(&stub).await;
    let known = KnownHead {
        head_sha: "aaa".into(),
        target_branch: Some("main".into()),
        patch_hash: open.change.patch_hash.clone(),
        patch_failed_at: None,
        files: Some(ListedFiles {
            files: open.change.files.clone(),
            complete: open.change.files_complete,
            hunks: open.change.hunks.clone(),
        }),
    };
    let mut pr = gql_pr(7, "aaa");
    pr["state"] = json!("MERGED");
    pr["mergedAt"] = json!("2026-12-09T11:00:00Z");
    pr["mergeCommit"] = json!({"oid": "ccc", "parents": {"totalCount": 2}});
    stub.on(
        "POST",
        "/graphql",
        vec![StubResponse::ok(json!({"data": {"repository": {
            "defaultBranchRef": {"name": "main"}, "pullRequest": pr}}}))],
    );
    let f = forge(&stub, Some("ghp_t"), 4);
    let snap = f
        .observe_one(&forge_repo(&stub), 7, Some(&known))
        .await
        .unwrap()
        .unwrap();
    let m = merges::MergeRecord::of(&snap).expect("a merge into main");
    let w = m.write(&snap);
    assert_eq!(w.additions, Some(12));
    assert_eq!(w.deletions, Some(3));
}

/// A stored list from before line counts were kept (every file 0/0) is read again for the
/// same head and target; one with real counts is carried without a read.
#[tokio::test]
async fn zero_count_lists_are_read_again() {
    let stub = GithubStub::start().await;
    let open = listed_pr(&stub).await;
    let known = |files: Vec<ChangedFile>| KnownHead {
        head_sha: "aaa".into(),
        target_branch: Some("main".into()),
        patch_hash: open.change.patch_hash.clone(),
        patch_failed_at: None,
        files: Some(ListedFiles {
            files,
            complete: true,
            hunks: open.change.hunks.clone(),
        }),
    };
    let zeroed = open
        .change
        .files
        .iter()
        .cloned()
        .map(|f| ChangedFile {
            additions: 0,
            deletions: 0,
            ..f
        })
        .collect();
    let stub = GithubStub::start().await;
    let refetched = listed_pr_with(&stub, KnownHeads::from([(7, known(zeroed))])).await;
    assert_eq!(file_gets(&stub), 1);
    let a = &refetched.change.files[0];
    assert_eq!((a.additions, a.deletions), (12, 3));

    let stub = GithubStub::start().await;
    let carried = listed_pr_with(
        &stub,
        KnownHeads::from([(7, known(open.change.files.clone()))]),
    )
    .await;
    assert_eq!(file_gets(&stub), 0);
    assert_eq!(carried.change.files, open.change.files);
}
