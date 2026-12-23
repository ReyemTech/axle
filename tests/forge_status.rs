//! `axl github status`'s data: per project repo, which credential reads and writes, what it
//! lacks, its rate limit, webhook health and the last observe, against a stub and SQLite.

use crate::common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::config::ServerConfig;
use axle::delivery::github::credentials::{PurposeTokens, SecretToken, TokenPurpose};
use axle::delivery::github::resolver::{Binding, CredentialResolver, FORGE};
use axle::delivery::seal::SecretKey;
use axle::domain::ProjectDelivery;
use axle::service::forge_credentials::ForgeCredentialService;
use axle::service::forge_status::{GithubStatus, status};
use axle::shared::github_capability::{CredentialKind, Verdict, from_grants, needed};
use axle::store::{
    AccountBinding, AccountStatus, ForgeAccountWrite, PrKey, RepoSelection, SnapshotWrite, Store,
    WebhookOutcome, WebhookRecord,
};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use common::app_key::test_app;
use common::github_stub::{GithubStub, StubResponse};
use secrecy::SecretString;
use serde_json::json;
use time::OffsetDateTime;
use time::macros::datetime;

const T0: OffsetDateTime = datetime!(2026-12-09 9:00 UTC);

struct Fx {
    store: Arc<dyn Store>,
    stub: GithubStub,
    svc: ForgeCredentialService,
    config: ServerConfig,
    _file: common::TempDb,
}

async fn fx(env_read: Option<&str>, app: bool) -> Fx {
    let (store, file) = common::sqlite_store().await;
    let stub = GithubStub::start().await;
    let clock = Arc::new(TestClock::new(T0));
    let key = SecretKey::from_base64(&STANDARD.encode([1u8; 32])).unwrap();
    let resolver = CredentialResolver::new(
        store.clone(),
        clock.clone(),
        stub.url.clone(),
        PurposeTokens {
            read: env_read.map(|t| SecretToken::new(t.into())),
            merge: None,
        },
        app.then(|| test_app("123")),
        None,
        Some(key),
    )
    .with_binding(Binding::Auto);
    let svc = ForgeCredentialService::new(store.clone(), clock, Arc::new(resolver));
    let url = stub.url.clone();
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_GITHUB_API_URL" => Some(url.clone()),
        _ => None,
    })
    .unwrap();
    for repo in ["acme/web", "acme/api"] {
        let p = store
            .upsert_project(&format!("github.com/{repo}"), repo, T0)
            .await
            .unwrap();
        let d = ProjectDelivery::defaults(&p, T0);
        store.set_project_delivery(&d, None, None).await.unwrap();
    }
    Fx {
        store,
        stub,
        svc,
        config,
        _file: file,
    }
}

impl Fx {
    fn host(&self) -> String {
        self.svc.resolver().host().to_string()
    }

    async fn installation(&self, id: &str, repos: &[&str], perms: serde_json::Value) {
        let host = self.host();
        let repos: Vec<String> = repos.iter().map(|s| s.to_string()).collect();
        self.store
            .upsert_forge_account(&ForgeAccountWrite {
                forge: FORGE,
                host: &host,
                external_id: id,
                account_login: "acme",
                account_kind: "organization",
                app_id: "123",
                selection: RepoSelection::Selected,
                repositories: &repos,
                permissions: &perms,
                events: &[],
                status: AccountStatus::Active,
                binding: AccountBinding::Auto,
                now: T0,
            })
            .await
            .unwrap();
    }

    fn rate_limit(&self, auth: &str, remaining: u64) {
        self.stub.on_as(
            "GET",
            "/rate_limit",
            auth,
            vec![StubResponse::ok(json!({ "resources": { "core": {
                "limit": 5000, "remaining": remaining, "reset": 1_796_810_400_i64 } } }))],
        );
    }

    fn mint(&self, id: i64, token: &str) {
        self.stub.on(
            "POST",
            &format!("/app/installations/{id}/access_tokens"),
            vec![StubResponse::json(
                201,
                json!({ "token": token, "expires_at": "2026-12-09T10:00:00Z" }),
            )],
        );
    }

    async fn stored_merge(&self, check: serde_json::Value) {
        self.stub.on(
            "GET",
            "/user",
            vec![StubResponse::ok(json!({ "login": "mario" }))],
        );
        self.svc
            .store_pat(
                TokenPurpose::Merge,
                SecretString::from("ghp_storedMERGE"),
                "owner",
                Some(check),
            )
            .await
            .unwrap();
    }

    async fn stored_read(&self, missing_on_api: &[&str]) {
        self.stub.on(
            "GET",
            "/user",
            vec![StubResponse::ok(json!({ "login": "mario" }))],
        );
        let check = json!({ "checked_at": "2026-12-09T09:00:00Z", "repos": [
            { "repo": "acme/api", "visible": true, "missing": missing_on_api, "error": null }
        ]});
        self.svc
            .store_pat(
                TokenPurpose::Read,
                SecretString::from("ghp_storedREAD"),
                "owner",
                Some(check),
            )
            .await
            .unwrap();
    }

    async fn status(&self) -> GithubStatus {
        status(&self.svc, &self.config, true).await.unwrap()
    }
}

fn repo<'a>(s: &'a GithubStatus, name: &str) -> &'a axle::service::forge_status::RepoStatus {
    s.repos.iter().find(|r| r.repo == name).unwrap()
}

const FULL_APP: &str = r#"{"metadata":"read","contents":"write","pull_requests":"write",
    "checks":"read","statuses":"write","deployments":"read","issues":"write",
    "organization_projects":"read"}"#;

#[tokio::test]
async fn status_names_read_and_write_per_repo() {
    let f = fx(None, true).await;
    f.installation("7", &["acme/web"], serde_json::from_str(FULL_APP).unwrap())
        .await;
    f.stored_read(&[]).await;
    f.mint(7, "ghs_7");
    f.rate_limit("Bearer ghs_7", 4999);
    f.rate_limit("Bearer ghp_storedREAD", 4000);
    let s = f.status().await;
    assert_eq!(s.repos.len(), 2);
    let web = repo(&s, "acme/web");
    assert_eq!(web.read.source.as_deref(), Some("app:installation/7"));
    assert_eq!(web.write.source.as_deref(), Some("app:installation/7"));
    assert_eq!(web.read.missing, Some(vec![]));
    assert_eq!(web.write.missing, Some(vec![]));
    let api = repo(&s, "acme/api");
    assert!(
        api.read
            .source
            .as_deref()
            .unwrap()
            .starts_with("pat:stored/read/"),
        "{:?}",
        api.read
    );
    assert_eq!(
        api.read.credential.as_deref(),
        Some("stored read token …READ")
    );
    assert_eq!(api.write.source, None, "no merge credential for acme/api");
    assert_eq!(s.info.app.as_ref().unwrap().app_id, "123");
    assert_eq!(s.installations.len(), 1);
    assert_eq!(s.credentials.len(), 1);
    assert_eq!(s.credentials[0].kind, "pat");
}

#[tokio::test]
async fn status_app_missing_from_installation_grants() {
    let f = fx(None, true).await;
    f.installation(
        "7",
        &["acme/web", "acme/api"],
        json!({ "contents": "read", "metadata": "read", "pull_requests": "write" }),
    )
    .await;
    f.mint(7, "ghs_7");
    f.rate_limit("Bearer ghs_7", 4999);
    let s = f.status().await;
    let web = repo(&s, "acme/web");
    assert_eq!(
        web.write.missing,
        Some(vec![
            "Contents: write".to_string(),
            "Issues: write".to_string()
        ])
    );
    assert_eq!(
        web.read.missing,
        Some(vec![
            "Issues: read".to_string(),
            "Organization projects: read".to_string(),
            "Checks: read".to_string(),
            "Commit statuses: read".to_string(),
            "Deployments: read".to_string()
        ])
    );
}

#[tokio::test]
async fn status_pat_missing_from_check() {
    let f = fx(None, false).await;
    f.stored_read(&["Deployments: read"]).await;
    f.rate_limit("Bearer ghp_storedREAD", 4000);
    let s = f.status().await;
    let api = repo(&s, "acme/api");
    assert_eq!(
        api.read.missing,
        Some(vec!["Deployments: read".to_string()])
    );
    let web = repo(&s, "acme/web");
    assert_eq!(web.read.missing, None, "never checked on acme/web");
    assert!(
        web.read
            .error
            .as_deref()
            .unwrap()
            .contains("axl github token")
    );
}

#[tokio::test]
async fn status_write_lane_keeps_a_refused_read() {
    let f = fx(None, false).await;
    f.stored_merge(json!({ "checked_at": "2026-12-09T09:00:00Z", "repos": [{
        "repo": "acme/api", "visible": true, "error": null,
        "missing": ["Issues: read", "Deployments: read"],
        "unverified": ["Issues: write"],
        "checked": ["Metadata: read", "Contents: read", "Contents: write",
            "Pull requests: read", "Pull requests: write", "Issues: read", "Issues: write"]
    }]}))
    .await;
    f.rate_limit("Bearer ghp_storedMERGE", 4000);
    let s = f.status().await;
    let api = repo(&s, "acme/api");
    assert_eq!(
        api.write.missing,
        Some(vec![
            "Issues: write".to_string(),
            "Issues: read".to_string(),
            "Deployments: read".to_string()
        ])
    );
    assert!(!api.write.unverified.contains(&"Issues: write".to_string()));
}

#[tokio::test]
async fn status_env_permissions_unknown() {
    let f = fx(Some("ghp_envread"), false).await;
    f.rate_limit("Bearer ghp_envread", 100);
    let s = f.status().await;
    let web = repo(&s, "acme/web");
    assert_eq!(web.read.source.as_deref(), Some("env:AXL_GITHUB_TOKEN"));
    assert_eq!(web.read.missing, None);
    assert_eq!(web.read.error, None);
}

#[tokio::test]
async fn status_rate_limit_per_credential() {
    let f = fx(Some("ghp_envread"), false).await;
    f.rate_limit("Bearer ghp_envread", 100);
    let s = f.status().await;
    assert_eq!(
        repo(&s, "acme/web").rate_limit.as_ref().unwrap().remaining,
        100
    );
    assert_eq!(
        repo(&s, "acme/api").rate_limit.as_ref().unwrap().remaining,
        100
    );
    let calls = f
        .stub
        .requests()
        .iter()
        .filter(|r| r.path_and_query == "/rate_limit")
        .count();
    assert_eq!(calls, 1, "one rate-limit read per credential");
}

#[tokio::test]
async fn status_rate_limit_error_is_reported() {
    let f = fx(Some("ghp_envread"), false).await;
    let s = f.status().await;
    let web = repo(&s, "acme/web");
    assert_eq!(web.rate_limit, None);
    assert!(
        web.rate_limit_error
            .as_deref()
            .unwrap()
            .contains("HTTP 404")
    );
}

#[tokio::test]
async fn status_webhook_not_set_up() {
    let f = fx(Some("ghp_envread"), false).await;
    f.rate_limit("Bearer ghp_envread", 100);
    let s = f.status().await;
    assert!(s.repos.iter().all(|r| r.webhook.is_none()));
}

async fn hook(f: &Fx, source: &str, outcome: WebhookOutcome, at: OffsetDateTime) {
    let host = f.host();
    f.store
        .record_webhook(&WebhookRecord {
            forge: FORGE,
            host: &host,
            source,
            event: Some("pull_request"),
            outcome,
            now: at,
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn status_webhook_health_per_repo() {
    let f = fx(None, true).await;
    f.installation("7", &["acme/web"], serde_json::from_str(FULL_APP).unwrap())
        .await;
    f.stored_read(&[]).await;
    f.mint(7, "ghs_7");
    f.rate_limit("Bearer ghs_7", 4999);
    f.rate_limit("Bearer ghp_storedREAD", 4000);
    // acme/web reads through installation 7, which delivered; acme/api's project hook
    // delivered, then a request failed its signature check; another installation's
    // deliveries count for neither.
    let api = f
        .store
        .list_project_delivery()
        .await
        .unwrap()
        .into_iter()
        .find(|d| d.repo.as_deref() == Some("acme/api"))
        .unwrap()
        .project_id;
    hook(
        &f,
        "7",
        WebhookOutcome::Accepted,
        T0 - time::Duration::hours(1),
    )
    .await;
    hook(&f, "99", WebhookOutcome::BadSignature, T0).await;
    let api_hook = format!("hook:{api}");
    hook(
        &f,
        &api_hook,
        WebhookOutcome::Accepted,
        T0 - time::Duration::hours(2),
    )
    .await;
    hook(
        &f,
        &api_hook,
        WebhookOutcome::BadSignature,
        T0 - time::Duration::hours(1),
    )
    .await;
    let s = f.status().await;
    let web = repo(&s, "acme/web")
        .webhook
        .clone()
        .expect("installation 7 delivered");
    assert_eq!(web["healthy"], true, "{web}");
    assert_eq!(web["counts"]["accepted"], 1, "{web}");
    assert_eq!(web["counts"]["bad_signature"], 0, "{web}");
    assert!(
        web["summary"]
            .as_str()
            .unwrap()
            .starts_with("healthy, last delivery")
    );
    let api = repo(&s, "acme/api")
        .webhook
        .clone()
        .expect("the project hook delivered");
    assert_eq!(api["healthy"], false, "{api}");
    assert_eq!(api["counts"]["bad_signature"], 1, "{api}");
    assert!(
        api["summary"].as_str().unwrap().starts_with("unhealthy"),
        "{api}"
    );
}

#[tokio::test]
async fn status_last_observed_from_snapshots() {
    let f = fx(Some("ghp_envread"), false).await;
    f.rate_limit("Bearer ghp_envread", 100);
    let host = f.host();
    for (n, at) in [(1, T0), (2, datetime!(2026-12-09 9:30 UTC))] {
        let key = PrKey {
            forge: FORGE.into(),
            host: host.clone(),
            repo_path: "acme/web".into(),
            number: n,
        };
        f.store
            .upsert_pr_snapshot(&SnapshotWrite {
                key: &key,
                head_sha: "abc",
                base_sha: "def",
                state: "open",
                draft: false,
                ci: "none",
                merge_state: "clean",
                patch_hash: None,
                snapshot: &json!({}),
                credential: "env:AXL_GITHUB_TOKEN",
                taken_at: at,
            })
            .await
            .unwrap();
    }
    let s = f.status().await;
    assert_eq!(
        repo(&s, "acme/web").last_observed_at,
        Some(datetime!(2026-12-09 9:30 UTC))
    );
    assert_eq!(repo(&s, "acme/api").last_observed_at, None);
}

// The lanes are the one capability check's verdicts (`GithubCredentials::capabilities`).

#[tokio::test]
async fn capability_app_lane_is_its_grants_with_the_fix() {
    let f = fx(None, true).await;
    let grants = json!({ "contents": "read", "metadata": "read", "pull_requests": "write" });
    f.installation("7", &["acme/web"], grants.clone()).await;
    f.mint(7, "ghs_7");
    f.rate_limit("Bearer ghs_7", 4999);
    let s = f.status().await;
    let web = repo(&s, "acme/web");
    let expected: Vec<String> = needed(true, CredentialKind::App)
        .into_iter()
        .filter_map(|c| match from_grants(&grants, c, "acme", "acme/web") {
            Verdict::Missing { what, .. } => Some(what),
            _ => None,
        })
        .collect();
    assert_eq!(web.write.missing, Some(expected));
    assert!(web.write.unverified.is_empty(), "an App is never unknown");
    let fix = web.write.fix.as_deref().unwrap();
    assert!(
        fix.contains("installation on acme") && fix.contains("Settings"),
        "{fix}"
    );
}

#[tokio::test]
async fn capability_stored_token_lane_is_its_check() {
    let f = fx(None, false).await;
    f.stored_read(&["Pull requests: read"]).await;
    f.rate_limit("Bearer ghp_storedREAD", 4000);
    let s = f.status().await;
    let api = repo(&s, "acme/api");
    assert_eq!(
        api.read.missing,
        Some(vec!["Pull requests: read".to_string()])
    );
    // A check from before Axle recorded what it probed did not test Issues or Projects.
    assert_eq!(
        api.read.unverified,
        vec![
            "Issues: read".to_string(),
            "Organization projects: read".to_string()
        ]
    );
    assert!(
        api.read
            .fix
            .as_deref()
            .unwrap()
            .contains("Pull requests: read")
    );
    assert_eq!(api.read.error, None);
}

#[tokio::test]
async fn capability_env_lane_says_how_to_check_it() {
    let f = fx(Some("ghp_envread"), false).await;
    f.rate_limit("Bearer ghp_envread", 100);
    let s = f.status().await;
    let web = repo(&s, "acme/web");
    assert_eq!(web.read.missing, None);
    assert_eq!(web.read.error, None);
    assert!(
        web.read
            .fix
            .as_deref()
            .unwrap()
            .contains("store the token with axl github token")
    );
}

#[tokio::test]
async fn capability_partial_token_check_keeps_its_error() {
    let f = fx(None, false).await;
    f.stub.on(
        "GET",
        "/user",
        vec![StubResponse::ok(json!({ "login": "mario" }))],
    );
    let check = json!({ "checked_at": "2026-12-09T09:00:00Z", "repos": [
        { "repo": "acme/api", "visible": true, "missing": [], "error": "HTTP 502",
          "checked": ["Metadata: read", "Pull requests: read"] }
    ]});
    f.svc
        .store_pat(
            TokenPurpose::Read,
            SecretString::from("ghp_storedREAD"),
            "owner",
            Some(check),
        )
        .await
        .unwrap();
    f.rate_limit("Bearer ghp_storedREAD", 4000);
    let s = f.status().await;
    let api = repo(&s, "acme/api");
    assert_eq!(api.read.missing, Some(vec![]));
    assert_eq!(api.read.error.as_deref(), Some("HTTP 502"));
    assert!(api.read.unverified.contains(&"Contents: read".to_string()));
}
