//! Checking a token's permissions per repository, and reading its rate limit, against a
//! stubbed GitHub. Nothing here writes: merge checks probe PR #0, which never exists.

use crate::common;

use axle::delivery::github::credentials::{SecretToken, TokenPurpose};
use axle::delivery::github::verify::TokenVerifier;
use common::github_stub::{GithubStub, StubResponse};
use serde_json::json;

fn token() -> SecretToken {
    SecretToken::new("ghp_test1234".into())
}

/// Every read probe of `acme/web` answers 200.
fn readable(stub: &GithubStub) {
    stub.get(
        "/repos/acme/web",
        vec![StubResponse::ok(
            json!({ "full_name": "acme/web", "default_branch": "main" }),
        )],
    );
    for p in [
        "/repos/acme/web/issues?per_page=1",
        "/repos/acme/web/pulls?per_page=1",
        "/repos/acme/web/commits?per_page=1",
        "/repos/acme/web/deployments?per_page=1",
        "/repos/acme/web/commits/main/status",
    ] {
        stub.get(p, vec![StubResponse::ok(json!([]))]);
    }
}

#[tokio::test]
async fn read_token_all_permissions() {
    let stub = GithubStub::start().await;
    readable(&stub);
    let check = TokenVerifier::new(stub.url.clone())
        .check(&token(), "acme/web", TokenPurpose::Read)
        .await;
    assert!(check.visible);
    assert!(check.missing.is_empty(), "{check:?}");
    assert_eq!(check.error, None);
    assert_eq!(check.repo, "acme/web");
    // Reads only: no write probe for a read token.
    assert!(stub.requests().iter().all(|r| r.method == "GET"));
}

#[tokio::test]
async fn refused_probe_names_permission() {
    let stub = GithubStub::start().await;
    readable(&stub);
    stub.get(
        "/repos/acme/web/pulls?per_page=1",
        vec![
            StubResponse::json(
                403,
                json!({ "message": "Resource not accessible by personal access token" }),
            )
            .header("x-accepted-github-permissions", "pull_requests=read"),
        ],
    );
    let check = TokenVerifier::new(stub.url.clone())
        .check(&token(), "acme/web", TokenPurpose::Read)
        .await;
    assert_eq!(check.missing, vec!["Pull requests: read".to_string()]);
    assert!(check.visible);
}

#[tokio::test]
async fn invisible_repo_is_not_a_missing_permission() {
    let stub = GithubStub::start().await;
    let check = TokenVerifier::new(stub.url.clone())
        .check(&token(), "acme/secret", TokenPurpose::Read)
        .await;
    assert!(!check.visible);
    assert!(check.missing.is_empty());
    assert_eq!(check.error.as_deref(), Some("not visible to this token"));
    assert_eq!(stub.requests().len(), 1, "stops after the repo read");
}

#[tokio::test]
async fn merge_write_probes() {
    let stub = GithubStub::start().await;
    readable(&stub);
    stub.on(
        "PUT",
        "/repos/acme/web/pulls/0/merge",
        vec![
            StubResponse::json(403, json!({ "message": "Resource not accessible" }))
                .header("x-accepted-github-permissions", "contents=write"),
        ],
    );
    // PATCH /pulls/0 is unscripted: the stub's 404 is GitHub accepting the permission.
    let check = TokenVerifier::new(stub.url.clone())
        .check(&token(), "acme/web", TokenPurpose::Merge)
        .await;
    assert_eq!(check.missing, vec!["Contents: write".to_string()]);
    // A 404 on PR #0 (and issue #0) proves nothing: unverified, not granted.
    assert_eq!(
        check.unverified,
        vec![
            "Pull requests: write".to_string(),
            "Issues: write".to_string()
        ]
    );
    let methods: Vec<String> = stub
        .requests()
        .iter()
        .map(|r| format!("{} {}", r.method, r.path_and_query))
        .collect();
    assert!(methods.contains(&"PUT /repos/acme/web/pulls/0/merge".to_string()));
    assert!(methods.contains(&"PATCH /repos/acme/web/pulls/0".to_string()));
    assert!(methods.contains(&"PATCH /repos/acme/web/issues/0".to_string()));
}

// A 403 that names another permission refuses the probed one too: not confirmed.
#[tokio::test]
async fn refusal_naming_another_permission_leaves_the_probed_one_unconfirmed() {
    let stub = GithubStub::start().await;
    readable(&stub);
    stub.on(
        "PATCH",
        "/repos/acme/web/issues/0",
        vec![
            StubResponse::json(403, json!({ "message": "Resource not accessible" })).header(
                "x-accepted-github-permissions",
                "issues=write; pull_requests=write",
            ),
        ],
    );
    let check = TokenVerifier::new(stub.url.clone())
        .check(&token(), "acme/web", TokenPurpose::Merge)
        .await;
    assert!(
        check.unverified.contains(&"Issues: write".to_string()),
        "{check:?}"
    );
}

// The probes follow `needed`, so the check cannot drift from what status asks for; what
// it probed is recorded, and Projects (no per-repository probe) is not among it.
#[tokio::test]
async fn probes_follow_needed_and_record_what_they_checked() {
    use axle::shared::github_capability::{Capability, CredentialKind, needed};
    for purpose in [TokenPurpose::Read, TokenPurpose::Merge] {
        let stub = GithubStub::start().await;
        readable(&stub);
        let check = TokenVerifier::new(stub.url.clone())
            .check(&token(), "acme/web", purpose)
            .await;
        for cap in needed(purpose == TokenPurpose::Merge, CredentialKind::Classic) {
            let probed = check.checked.contains(&cap.words());
            assert_eq!(probed, cap != Capability::ProjectsRead, "{cap:?} {check:?}");
        }
    }
}

#[tokio::test]
async fn refused_without_header_is_named_generically() {
    let stub = GithubStub::start().await;
    readable(&stub);
    stub.get(
        "/repos/acme/web/deployments?per_page=1",
        vec![StubResponse::json(403, json!({ "message": "nope" }))],
    );
    let check = TokenVerifier::new(stub.url.clone())
        .check(&token(), "acme/web", TokenPurpose::Read)
        .await;
    assert_eq!(check.missing, vec!["Deployments: read".to_string()]);
}

#[tokio::test]
async fn rate_limit_reads_core() {
    let stub = GithubStub::start().await;
    stub.get(
        "/rate_limit",
        vec![StubResponse::ok(json!({ "resources": { "core": {
            "limit": 5000, "remaining": 4999, "reset": 1_796_810_400_i64 } } }))],
    );
    let rl = TokenVerifier::new(stub.url.clone())
        .rate_limit(&token())
        .await
        .unwrap();
    assert_eq!((rl.limit, rl.remaining), (5000, 4999));
    assert_eq!(rl.reset_at.unix_timestamp(), 1_796_810_400);
    assert_eq!(
        stub.requests()[0].authorization.as_deref(),
        Some("Bearer ghp_test1234")
    );
}

#[tokio::test]
async fn reserved_characters_stay_in_the_repo_segment() {
    let stub = GithubStub::start().await;
    let _ = TokenVerifier::new(stub.url.clone())
        .check(&token(), "acme/we b#1", TokenPurpose::Read)
        .await;
    assert_eq!(stub.requests()[0].path_and_query, "/repos/acme/we%20b%231");
}

#[tokio::test]
async fn rate_limited_probe_is_an_incomplete_check_not_a_missing_permission() {
    // A probe answered with the primary limit spent, a retry-after, or a secondary limit in
    // the body: the check could not finish; nothing is reported missing.
    for limited in [
        StubResponse::json(403, json!({ "message": "API rate limit exceeded" }))
            .header("x-ratelimit-remaining", "0")
            .header("x-ratelimit-reset", "4102444800"),
        StubResponse::json(403, json!({ "message": "slow down" })).header("retry-after", "60"),
        StubResponse::json(
            403,
            json!({ "message": "You have exceeded a secondary rate limit." }),
        ),
        StubResponse::json(429, json!({ "message": "Too many requests" })),
    ] {
        let stub = GithubStub::start().await;
        readable(&stub);
        stub.get("/repos/acme/web/pulls?per_page=1", vec![limited]);
        let check = TokenVerifier::new(stub.url.clone())
            .check(&token(), "acme/web", TokenPurpose::Read)
            .await;
        assert!(check.missing.is_empty(), "{check:?}");
        assert!(
            check
                .error
                .as_deref()
                .is_some_and(|e| e.contains("rate limit")),
            "{check:?}"
        );
    }
}

#[tokio::test]
async fn rate_limited_repo_read_is_not_a_missing_metadata_permission() {
    let stub = GithubStub::start().await;
    stub.get(
        "/repos/acme/web",
        vec![
            StubResponse::json(403, json!({ "message": "API rate limit exceeded" }))
                .header("x-ratelimit-remaining", "0")
                .header("x-ratelimit-reset", "4102444800"),
        ],
    );
    let check = TokenVerifier::new(stub.url.clone())
        .check(&token(), "acme/web", TokenPurpose::Read)
        .await;
    assert!(check.missing.is_empty(), "{check:?}");
    assert!(
        check
            .error
            .as_deref()
            .is_some_and(|e| e.contains("rate limit")),
        "{check:?}"
    );
    assert_eq!(stub.requests().len(), 1, "stops after the repo read");
    // A plain 403 still names Metadata.
    let stub = GithubStub::start().await;
    stub.get(
        "/repos/acme/web",
        vec![StubResponse::json(
            403,
            json!({ "message": "Resource not accessible by personal access token" }),
        )],
    );
    let check = TokenVerifier::new(stub.url.clone())
        .check(&token(), "acme/web", TokenPurpose::Read)
        .await;
    assert_eq!(check.missing.len(), 1, "{check:?}");
}

#[tokio::test]
async fn read_probe_404_on_a_visible_repo_is_never_granted() {
    // The repository is visible, but the pulls list answers 404 (GitHub's answer to a
    // fine-grained token without Pull requests: read on a private repo) and the deployments
    // list 422: neither permission counts as granted.
    let stub = GithubStub::start().await;
    readable(&stub);
    stub.get(
        "/repos/acme/web/pulls?per_page=1",
        vec![StubResponse::json(404, json!({ "message": "Not Found" }))],
    );
    stub.get(
        "/repos/acme/web/deployments?per_page=1",
        vec![StubResponse::json(
            422,
            json!({ "message": "Unprocessable" }),
        )],
    );
    let check = TokenVerifier::new(stub.url.clone())
        .check(&token(), "acme/web", TokenPurpose::Read)
        .await;
    assert!(check.visible);
    assert!(check.missing.is_empty(), "{check:?}");
    assert_eq!(
        check.unverified,
        vec![
            "Pull requests: read".to_string(),
            "Deployments: read".to_string()
        ]
    );
    assert_eq!(check.error, None);
}

#[tokio::test]
async fn only_a_success_answer_grants_a_read() {
    // 401 and 5xx end the check as incomplete; none of them grants the permission.
    for (status, want) in [(401, "GitHub rejected the token"), (502, "HTTP 502")] {
        let stub = GithubStub::start().await;
        readable(&stub);
        stub.get(
            "/repos/acme/web/commits?per_page=1",
            vec![StubResponse::json(status, json!({ "message": "x" }))],
        );
        let check = TokenVerifier::new(stub.url.clone())
            .check(&token(), "acme/web", TokenPurpose::Read)
            .await;
        assert_eq!(check.error.as_deref(), Some(want), "{check:?}");
        assert!(check.missing.is_empty() && check.unverified.is_empty());
    }
}
