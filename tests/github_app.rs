//! The GitHub App client against a stub: installation tokens minted with the App's JWT,
//! their failures named, installations and their repositories paged, and a token cache that
//! mints once per installation until shortly before expiry.

use crate::common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axle::delivery::github::app::{AppClient, AppSecrets, InstallationToken, TokenCache};
use axle::delivery::github::credentials::{CredentialError, SecretToken};
use axle::store::RepoSelection;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use common::github_stub::{GithubStub, StubResponse};
use serde_json::json;
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-12-09 9:00 UTC);

fn app() -> AppSecrets {
    common::app_key::test_app("123")
}

fn claims_of(authorization: &str) -> serde_json::Value {
    let jwt = authorization.strip_prefix("Bearer ").expect("bearer");
    let payload = jwt.split('.').nth(1).expect("payload");
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).unwrap()).unwrap()
}

fn token_body(token: &str) -> serde_json::Value {
    json!({ "token": token, "expires_at": "2026-12-09T10:00:00Z", "permissions": {} })
}

#[tokio::test]
async fn mint_reads_token_and_expiry() {
    let stub = GithubStub::start().await;
    stub.on(
        "POST",
        "/app/installations/7/access_tokens",
        vec![StubResponse::json(201, token_body("ghs_x"))],
    );
    let client = AppClient::new(stub.url.clone());
    let minted = client.mint(&app(), 7, "acme", T0).await.unwrap();
    assert_eq!(minted.token, SecretToken::new("ghs_x".into()));
    assert_eq!(minted.expires_at, datetime!(2026-12-09 10:00 UTC));
    let reqs = stub.requests();
    assert_eq!(reqs.len(), 1);
    let claims = claims_of(reqs[0].authorization.as_deref().unwrap());
    assert_eq!(claims["iss"], "123");
    assert_eq!(claims["iat"], (T0 - Duration::seconds(60)).unix_timestamp());
    assert_eq!(claims["exp"], (T0 + Duration::minutes(9)).unix_timestamp());
    // Nothing secret in the debug output of the result.
    assert!(!format!("{minted:?}").contains("ghs_x"));
}

#[tokio::test]
async fn mint_error_classes() {
    let cases = [
        (401, CredentialError::AppAuth),
        (
            403,
            CredentialError::InstallationSuspended {
                installation_id: 7,
                account: "acme".into(),
            },
        ),
        (
            404,
            CredentialError::InstallationMissing {
                installation_id: 7,
                account: "acme".into(),
            },
        ),
        (502, CredentialError::Mint("HTTP 502".into())),
    ];
    for (status, want) in cases {
        let stub = GithubStub::start().await;
        stub.on(
            "POST",
            "/app/installations/7/access_tokens",
            vec![StubResponse::json(status, json!({ "message": "no" }))],
        );
        let err = AppClient::new(stub.url.clone())
            .mint(&app(), 7, "acme", T0)
            .await
            .unwrap_err();
        assert_eq!(err, want, "HTTP {status}");
        assert!(!err.to_string().contains(&stub.url), "{err}");
    }
}

#[tokio::test]
async fn installations_paged() {
    let stub = GithubStub::start().await;
    let next = format!(
        "<{}/app/installations?per_page=100&page=2>; rel=\"next\"",
        stub.url
    );
    stub.on(
        "GET",
        "/app/installations?per_page=100&page=1",
        vec![
            StubResponse::ok(json!([
                { "id": 7, "account": { "login": "acme", "type": "Organization" },
                  "repository_selection": "selected",
                  "permissions": { "pull_requests": "write" },
                  "events": ["pull_request"], "suspended_at": null },
                { "id": 8, "account": { "login": "mario", "type": "User" },
                  "repository_selection": "all", "permissions": {}, "events": [],
                  "suspended_at": "2026-12-01T00:00:00Z" }
            ]))
            .header("link", &next),
        ],
    );
    stub.on(
        "GET",
        "/app/installations?per_page=100&page=2",
        vec![StubResponse::ok(json!([
            { "id": 9, "account": { "login": "other", "type": "Organization" },
              "repository_selection": "all", "permissions": {}, "events": [] }
        ]))],
    );
    let all = AppClient::new(stub.url.clone())
        .installations(&app(), T0)
        .await
        .unwrap();
    assert_eq!(all.iter().map(|i| i.id).collect::<Vec<_>>(), vec![7, 8, 9]);
    assert_eq!(all[0].account_login, "acme");
    assert_eq!(all[0].account_kind, "organization");
    assert_eq!(all[0].selection, RepoSelection::Selected);
    assert_eq!(all[0].permissions, json!({ "pull_requests": "write" }));
    assert_eq!(all[0].events, vec!["pull_request"]);
    assert!(!all[0].suspended);
    assert_eq!(all[1].account_kind, "user");
    assert_eq!(all[1].selection, RepoSelection::All);
    assert!(all[1].suspended);
    assert_eq!(stub.requests().len(), 2);
}

/// A list that does not reach its last page is an error, not the installations read so
/// far (a sync would take the rest as removed).
#[tokio::test]
async fn installations_incomplete_is_an_error() {
    let stub = GithubStub::start().await;
    let again = format!(
        "<{}/app/installations?per_page=100&page=1>; rel=\"next\"",
        stub.url
    );
    stub.on(
        "GET",
        "/app/installations?per_page=100&page=1",
        vec![StubResponse::ok(json!([])).header("link", &again)],
    );
    let err = AppClient::new(stub.url.clone())
        .installations(&app(), T0)
        .await
        .unwrap_err();
    assert_eq!(err.class(), "installation_list_failed", "{err}");
}

#[tokio::test]
async fn installation_lookup() {
    let stub = GithubStub::start().await;
    stub.on(
        "GET",
        "/app/installations/7",
        vec![StubResponse::ok(json!(
            { "id": 7, "account": { "login": "acme", "type": "Organization" },
              "repository_selection": "all", "permissions": {}, "events": [] }
        ))],
    );
    let client = AppClient::new(stub.url.clone());
    let found = client.installation(&app(), 7, T0).await.unwrap().unwrap();
    assert_eq!(found.account_login, "acme");
    assert!(client.installation(&app(), 8, T0).await.unwrap().is_none());
}

#[tokio::test]
async fn installation_repos_lowercased() {
    let stub = GithubStub::start().await;
    stub.on(
        "GET",
        "/installation/repositories?per_page=100&page=1",
        vec![StubResponse::ok(json!({
            "total_count": 2,
            "repositories": [ { "full_name": "Acme/Web" }, { "full_name": "acme/api" } ]
        }))],
    );
    let repos = AppClient::new(stub.url.clone())
        .installation_repos(&SecretToken::new("ghs_x".into()))
        .await
        .unwrap();
    assert_eq!(repos, vec!["acme/web", "acme/api"]);
    assert_eq!(
        stub.requests()[0].authorization.as_deref(),
        Some("Bearer ghs_x")
    );
}

#[tokio::test]
async fn app_slug_reads_the_app() {
    let stub = GithubStub::start().await;
    stub.on(
        "GET",
        "/app",
        vec![StubResponse::ok(json!({ "slug": "axle-bot" }))],
    );
    let client = AppClient::new(stub.url.clone());
    assert_eq!(client.app_slug(&app(), T0).await.unwrap(), "axle-bot");
    let rejected = GithubStub::start().await;
    rejected.on("GET", "/app", vec![StubResponse::status(401)]);
    assert_eq!(
        AppClient::new(rejected.url.clone())
            .app_slug(&app(), T0)
            .await
            .unwrap_err(),
        CredentialError::AppAuth
    );
}

#[tokio::test]
async fn token_cache_reuses_until_margin() {
    let stub = GithubStub::start().await;
    stub.on(
        "POST",
        "/app/installations/7/access_tokens",
        vec![StubResponse::json(201, token_body("ghs_x"))],
    );
    let client = AppClient::new(stub.url.clone());
    let cache = TokenCache::new();
    let app = app();
    for (at, posts) in [
        (T0, 1),
        (T0 + Duration::minutes(54), 1),
        (T0 + Duration::minutes(56), 2),
    ] {
        let token = cache
            .get_or_mint(7, at, || client.mint(&app, 7, "acme", at))
            .await
            .unwrap();
        assert_eq!(token, SecretToken::new("ghs_x".into()));
        assert_eq!(stub.requests().len(), posts, "at {at}");
    }
    // A forgotten token is minted again.
    cache.forget(7);
    cache
        .get_or_mint(7, T0, || client.mint(&app, 7, "acme", T0))
        .await
        .unwrap();
    assert_eq!(stub.requests().len(), 3);
}

#[tokio::test]
async fn token_cache_keeps_nothing_after_a_failed_mint() {
    let cache = TokenCache::new();
    let err = cache
        .get_or_mint(7, T0, || async { Err(CredentialError::AppAuth) })
        .await
        .unwrap_err();
    assert_eq!(err, CredentialError::AppAuth);
    let token = cache
        .get_or_mint(7, T0, || async {
            Ok(InstallationToken {
                token: SecretToken::new("ghs_y".into()),
                expires_at: T0 + Duration::hours(1),
            })
        })
        .await
        .unwrap();
    assert_eq!(token, SecretToken::new("ghs_y".into()));
}

#[tokio::test]
async fn concurrent_get_or_mint_mints_once() {
    let stub = GithubStub::start().await;
    stub.on(
        "POST",
        "/app/installations/7/access_tokens",
        vec![StubResponse::json(201, token_body("ghs_x")).delay(50)],
    );
    let client = Arc::new(AppClient::new(stub.url.clone()));
    let cache = Arc::new(TokenCache::new());
    let app = Arc::new(app());
    let minted = Arc::new(AtomicUsize::new(0));
    let mut tasks = Vec::new();
    for _ in 0..10 {
        let (client, cache, app, minted) =
            (client.clone(), cache.clone(), app.clone(), minted.clone());
        tasks.push(tokio::spawn(async move {
            cache
                .get_or_mint(7, T0, || async {
                    minted.fetch_add(1, Ordering::SeqCst);
                    client.mint(&app, 7, "acme", T0).await
                })
                .await
                .unwrap()
        }));
    }
    for t in tasks {
        assert_eq!(t.await.unwrap(), SecretToken::new("ghs_x".into()));
    }
    assert_eq!(minted.load(Ordering::SeqCst), 1);
    assert_eq!(stub.requests().len(), 1);
}

#[tokio::test]
async fn mint_scoped_narrows_the_token_to_one_repository() {
    let stub = GithubStub::start().await;
    stub.on(
        "POST",
        "/app/installations/7/access_tokens",
        vec![StubResponse::json(201, token_body("ghs_run"))],
    );
    let client = AppClient::new(stub.url.clone());
    let permissions = axle::delivery::github::resolver::run_permissions(&json!({
        "contents": "write", "pull_requests": "write", "metadata": "read",
        "checks": "read", "actions": "write", "statuses": "none"
    }));
    let minted = client
        .mint_scoped(&app(), 7, "acme", "web", &permissions, T0)
        .await
        .unwrap();
    assert_eq!(minted.token, SecretToken::new("ghs_run".into()));
    let body: serde_json::Value = serde_json::from_str(&stub.requests()[0].body).unwrap();
    assert_eq!(
        body,
        json!({
            "repositories": ["web"],
            "permissions": {
                "contents": "write", "pull_requests": "write", "metadata": "read",
                "checks": "read", "actions": "read"
            }
        })
    );
}

#[tokio::test]
async fn revoke_installation_token_treats_gone_as_done() {
    for status in [204, 401] {
        let stub = GithubStub::start().await;
        stub.on(
            "DELETE",
            "/installation/token",
            vec![StubResponse::status(status)],
        );
        AppClient::new(stub.url.clone())
            .revoke_installation_token(&SecretToken::new("ghs_run".into()))
            .await
            .unwrap();
        assert_eq!(
            stub.requests()[0].authorization.as_deref(),
            Some("Bearer ghs_run")
        );
    }
    let stub = GithubStub::start().await;
    stub.on(
        "DELETE",
        "/installation/token",
        vec![StubResponse::status(500)],
    );
    assert!(
        AppClient::new(stub.url.clone())
            .revoke_installation_token(&SecretToken::new("ghs_run".into()))
            .await
            .is_err()
    );
}
