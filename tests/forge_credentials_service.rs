//! Storing, revoking and syncing forge credentials: refused without `AXL_SECRET_KEY`,
//! checked with GitHub before they are sealed, and installations bound automatically only
//! in auto mode.

#[macro_use]
mod common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::delivery::github::credentials::{GithubCredentials, PurposeTokens, TokenPurpose};
use axle::delivery::github::resolver::{Binding, CredentialResolver, FORGE};
use axle::delivery::links::RepoRef;
use axle::delivery::seal::SecretKey;
use axle::service::forge_credentials::{ForgeCredentialError, ForgeCredentialService};
use axle::store::{
    AccountBinding, AccountStatus, ForgeAccountWrite, ForgeCredentialKind, RepoSelection, Store,
};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use common::app_key::{test_app, test_pem};
use common::github_stub::{GithubStub, StubResponse};
use secrecy::SecretString;
use serde_json::json;
use time::OffsetDateTime;
use time::macros::datetime;

const T0: OffsetDateTime = datetime!(2026-12-09 9:00 UTC);

fn key() -> SecretKey {
    SecretKey::from_base64(&STANDARD.encode([1u8; 32])).unwrap()
}

struct Fx {
    store: Arc<dyn Store>,
    stub: GithubStub,
    svc: ForgeCredentialService,
    _file: common::TempDb,
}

async fn fx(with_key: bool, app: bool, binding: Binding) -> Fx {
    let (store, file) = common::sqlite_store().await;
    let stub = GithubStub::start().await;
    let clock = Arc::new(TestClock::new(T0));
    let resolver = CredentialResolver::new(
        store.clone(),
        clock.clone(),
        stub.url.clone(),
        PurposeTokens {
            read: None,
            merge: None,
        },
        app.then(|| test_app("123")),
        None,
        with_key.then(key),
    )
    .with_binding(binding);
    let svc = ForgeCredentialService::new(store.clone(), clock, Arc::new(resolver));
    Fx {
        store,
        stub,
        svc,
        _file: file,
    }
}

impl Fx {
    fn host(&self) -> String {
        self.svc.resolver().host().to_string()
    }

    fn installations(&self, body: serde_json::Value) {
        self.stub.on(
            "GET",
            "/app/installations?per_page=100&page=1",
            vec![StubResponse::ok(body)],
        );
    }

    fn selected_repos(&self, id: i64, repos: &[&str]) {
        self.stub.on(
            "POST",
            &format!("/app/installations/{id}/access_tokens"),
            vec![StubResponse::json(
                201,
                json!({ "token": format!("ghs_{id}"), "expires_at": "2026-12-09T10:00:00Z" }),
            )],
        );
        let list: Vec<_> = repos.iter().map(|r| json!({ "full_name": r })).collect();
        self.stub.on_as(
            "GET",
            "/installation/repositories?per_page=100&page=1",
            &format!("Bearer ghs_{id}"),
            vec![StubResponse::ok(json!({ "repositories": list }))],
        );
    }

    async fn bound(&self, id: &str, binding: AccountBinding) {
        let host = self.host();
        self.store
            .upsert_forge_account(&ForgeAccountWrite {
                forge: FORGE,
                host: &host,
                external_id: id,
                account_login: "acme",
                account_kind: "organization",
                app_id: "123",
                selection: RepoSelection::Selected,
                repositories: &[],
                permissions: &json!({}),
                events: &[],
                status: AccountStatus::Active,
                binding,
                now: T0,
            })
            .await
            .unwrap();
    }
}

fn inst(id: i64, selection: &str) -> serde_json::Value {
    json!({ "id": id, "account": { "login": "acme", "type": "Organization" },
            "repository_selection": selection, "permissions": { "contents": "read" },
            "events": ["push"] })
}

#[tokio::test]
async fn store_pat_refused_without_key() {
    let f = fx(false, false, Binding::Auto).await;
    let err = f
        .svc
        .store_pat(
            TokenPurpose::Read,
            SecretString::from("ghp_abcd"),
            "owner",
            None,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ForgeCredentialError::NoSecretKey), "{err}");
    assert!(f.stub.requests().is_empty());
    assert!(f.svc.list().await.unwrap().is_empty());
}

#[tokio::test]
async fn store_pat_verifies_and_seals() {
    let f = fx(true, false, Binding::Auto).await;
    f.stub.on(
        "GET",
        "/user",
        vec![StubResponse::ok(json!({ "login": "mario" })).header(
            "github-authentication-token-expiration",
            "2027-01-31 00:00:00 UTC",
        )],
    );
    let info = f
        .svc
        .store_pat(
            TokenPurpose::Read,
            SecretString::from("ghp_SECRETwxyz"),
            "owner",
            None,
        )
        .await
        .unwrap();
    assert_eq!(info.kind, ForgeCredentialKind::Pat);
    assert_eq!(info.last4.as_deref(), Some("wxyz"));
    assert_eq!(info.account_login.as_deref(), Some("mario"));
    assert_eq!(info.expires_at, Some(datetime!(2027-01-31 0:00 UTC)));
    assert_eq!(info.key_id, key().key_id());
    assert_eq!(
        f.stub.requests()[0].authorization.as_deref(),
        Some("Bearer ghp_SECRETwxyz")
    );
    let sealed = f
        .store
        .forge_credential_sealed(
            FORGE,
            &f.host(),
            ForgeCredentialKind::Pat,
            axle::store::CredentialPurpose::Read,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(!sealed.sealed.contains("SECRET"));
    let got = f
        .svc
        .resolver()
        .resolve(&RepoRef::parse("acme/web").unwrap(), TokenPurpose::Read)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.source.label().split('/').nth(1), Some("read"));
    assert_eq!(
        got.token,
        axle::delivery::github::credentials::SecretToken::new("ghp_SECRETwxyz".into())
    );
}

#[tokio::test]
async fn store_pat_rejected_token() {
    let f = fx(true, false, Binding::Auto).await;
    f.stub.on("GET", "/user", vec![StubResponse::status(401)]);
    let err = f
        .svc
        .store_pat(
            TokenPurpose::Merge,
            SecretString::from("ghp_bad1"),
            "owner",
            None,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ForgeCredentialError::Rejected), "{err}");
    assert!(f.svc.list().await.unwrap().is_empty());
}

#[tokio::test]
async fn store_app_verifies_with_jwt() {
    let f = fx(true, false, Binding::Auto).await;
    f.stub.on(
        "GET",
        "/app",
        vec![StubResponse::ok(json!({ "slug": "axle-bot" }))],
    );
    let info = f
        .svc
        .store_app("123".into(), &test_pem(), Some("whsec".into()), "owner")
        .await
        .unwrap();
    assert_eq!(info.kind, ForgeCredentialKind::App);
    assert_eq!(info.account_login.as_deref(), Some("axle-bot"));
    assert_eq!(f.svc.resolver().app().await.unwrap().unwrap().app_id, "123");
    let n = f.stub.requests().len();
    let err = f
        .svc
        .store_app("123".into(), "not a key", None, "owner")
        .await
        .unwrap_err();
    assert!(matches!(err, ForgeCredentialError::AppKey(_)), "{err}");
    assert_eq!(f.stub.requests().len(), n);
}

#[tokio::test]
async fn revoke_credential() {
    let f = fx(true, false, Binding::Auto).await;
    f.stub.on(
        "GET",
        "/user",
        vec![StubResponse::ok(json!({ "login": "mario" }))],
    );
    let info = f
        .svc
        .store_pat(
            TokenPurpose::Read,
            SecretString::from("ghp_abcd"),
            "owner",
            None,
        )
        .await
        .unwrap();
    assert!(f.svc.revoke(info.id).await.unwrap());
    assert!(!f.svc.revoke(info.id).await.unwrap());
    assert!(f.svc.list().await.unwrap().is_empty());
    assert!(
        f.svc
            .resolver()
            .resolve(&RepoRef::parse("acme/web").unwrap(), TokenPurpose::Read)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn sync_auto_binds_all() {
    let f = fx(true, true, Binding::Auto).await;
    f.installations(json!([inst(7, "selected"), inst(8, "all")]));
    f.selected_repos(7, &["Acme/Web"]);
    let report = f.svc.sync_installations().await.unwrap();
    assert_eq!(report.bound, 2);
    assert!(report.unbound.is_empty());
    let accounts = f.store.list_forge_accounts(FORGE, &f.host()).await.unwrap();
    assert_eq!(accounts.len(), 2);
    assert_eq!(accounts[0].external_id, "7");
    assert_eq!(accounts[0].binding, AccountBinding::Auto);
    assert_eq!(accounts[0].repositories, vec!["acme/web"]);
    assert_eq!(accounts[0].permissions, json!({ "contents": "read" }));
    assert_eq!(accounts[1].selection, RepoSelection::All);
}

#[tokio::test]
async fn sync_never_auto_binds_in_signed_state_mode() {
    let f = fx(true, true, Binding::SignedState).await;
    f.installations(json!([inst(7, "selected"), inst(8, "all")]));
    let report = f.svc.sync_installations().await.unwrap();
    assert_eq!(report.unbound, vec![7, 8]);
    assert_eq!(report.bound, 0);
    assert!(
        f.store
            .list_forge_accounts(FORGE, &f.host())
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn sync_refreshes_bound_accounts_in_signed_mode() {
    let f = fx(true, true, Binding::SignedState).await;
    f.bound("7", AccountBinding::State).await;
    f.installations(json!([inst(7, "selected"), inst(8, "all")]));
    f.selected_repos(7, &["acme/api"]);
    let report = f.svc.sync_installations().await.unwrap();
    assert_eq!(report.refreshed, 1);
    assert_eq!(report.unbound, vec![8]);
    let accounts = f.store.list_forge_accounts(FORGE, &f.host()).await.unwrap();
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].repositories, vec!["acme/api"]);
    assert_eq!(accounts[0].binding, AccountBinding::State);
}

#[tokio::test]
async fn sync_marks_removed_and_suspended() {
    let f = fx(true, true, Binding::Auto).await;
    f.bound("9", AccountBinding::Auto).await;
    let mut suspended = inst(7, "all");
    suspended["suspended_at"] = json!("2026-12-01T00:00:00Z");
    f.installations(json!([suspended]));
    let report = f.svc.sync_installations().await.unwrap();
    assert_eq!(report.removed, 1);
    let accounts = f.store.list_forge_accounts(FORGE, &f.host()).await.unwrap();
    let by = |id: &str| {
        accounts
            .iter()
            .find(|a| a.external_id == id)
            .unwrap()
            .status
    };
    assert_eq!(by("7"), AccountStatus::Suspended);
    assert_eq!(by("9"), AccountStatus::Removed);
}

/// A listing whose second page fails marks nothing removed: the installations it did not
/// reach are not gone, and the error comes back.
#[tokio::test]
async fn sync_failed_page_changes_nothing() {
    let f = fx(true, true, Binding::Auto).await;
    f.bound("7", AccountBinding::Auto).await;
    f.bound("9", AccountBinding::Auto).await;
    let next = format!(
        "<{}/app/installations?per_page=100&page=2>; rel=\"next\"",
        f.stub.url
    );
    f.stub.on(
        "GET",
        "/app/installations?per_page=100&page=1",
        vec![StubResponse::ok(json!([inst(7, "all")])).header("link", &next)],
    );
    f.stub.on(
        "GET",
        "/app/installations?per_page=100&page=2",
        vec![StubResponse::json(502, json!({ "message": "bad gateway" }))],
    );
    let err = f.svc.sync_installations().await.unwrap_err();
    match &err {
        ForgeCredentialError::Credential(e) => {
            assert_eq!(e.class(), "installation_list_failed", "{e}");
        }
        other => panic!("{other:?}"),
    }
    let accounts = f.store.list_forge_accounts(FORGE, &f.host()).await.unwrap();
    assert_eq!(accounts.len(), 2);
    assert!(
        accounts.iter().all(|a| a.status == AccountStatus::Active),
        "{accounts:?}"
    );
}

#[tokio::test]
async fn sync_without_app_is_no_app() {
    let f = fx(true, false, Binding::Auto).await;
    assert!(matches!(
        f.svc.sync_installations().await.unwrap_err(),
        ForgeCredentialError::NoApp
    ));
}

#[tokio::test]
async fn bind_installation_binds_with_state() {
    let f = fx(true, true, Binding::SignedState).await;
    f.stub.on(
        "GET",
        "/app/installations/7",
        vec![StubResponse::ok(inst(7, "all"))],
    );
    let account = f.svc.bind_installation(7).await.unwrap();
    assert_eq!(account.binding, AccountBinding::State);
    assert_eq!(account.external_id, "7");
}

#[tokio::test]
async fn bind_unknown_installation_refused() {
    let f = fx(true, true, Binding::SignedState).await;
    let err = f.svc.bind_installation(7).await.unwrap_err();
    assert!(
        matches!(err, ForgeCredentialError::NoInstallation(7)),
        "{err}"
    );
    assert!(
        f.store
            .list_forge_accounts(FORGE, &f.host())
            .await
            .unwrap()
            .is_empty()
    );
}

/// `acme/web` answers every read probe; `acme/api` refuses Checks.
fn probes(stub: &GithubStub) {
    stub.on(
        "GET",
        "/user",
        vec![StubResponse::ok(json!({ "login": "mario" }))],
    );
    for repo in ["acme/web", "acme/api"] {
        stub.get(
            &format!("/repos/{repo}"),
            vec![StubResponse::ok(json!({ "default_branch": "main" }))],
        );
        for p in [
            "pulls?per_page=1",
            "commits?per_page=1",
            "deployments?per_page=1",
            "commits/main/check-runs?per_page=1",
            "commits/main/status",
        ] {
            stub.get(
                &format!("/repos/{repo}/{p}"),
                vec![StubResponse::ok(json!([]))],
            );
        }
    }
    stub.get(
        "/repos/acme/api/commits/main/check-runs?per_page=1",
        vec![
            StubResponse::json(403, json!({}))
                .header("x-accepted-github-permissions", "checks=read"),
        ],
    );
}

#[tokio::test]
async fn check_pat_reports_each_repo() {
    let f = fx(true, false, Binding::Auto).await;
    probes(&f.stub);
    let check = f
        .svc
        .check_pat(
            TokenPurpose::Read,
            &SecretString::from("ghp_abcd"),
            &["acme/web".to_string(), "acme/api".to_string()],
        )
        .await
        .unwrap();
    assert_eq!(check.login, "mario");
    assert_eq!(check.repos.len(), 2);
    assert!(check.repos[0].missing.is_empty());
    assert_eq!(check.repos[1].missing, vec!["Checks: read".to_string()]);
    assert!(
        f.svc.list().await.unwrap().is_empty(),
        "checking stores nothing"
    );
}

#[tokio::test]
async fn check_pat_needs_no_key() {
    let f = fx(false, false, Binding::Auto).await;
    probes(&f.stub);
    let check = f
        .svc
        .check_pat(
            TokenPurpose::Read,
            &SecretString::from("ghp_abcd"),
            &["acme/web".into()],
        )
        .await
        .unwrap();
    assert_eq!(check.repos.len(), 1);
}

#[tokio::test]
async fn store_pat_keeps_verified_permissions() {
    let f = fx(true, false, Binding::Auto).await;
    probes(&f.stub);
    let token = SecretString::from("ghp_abcd");
    let check = f
        .svc
        .check_pat(TokenPurpose::Read, &token, &["acme/api".into()])
        .await
        .unwrap();
    let info = f
        .svc
        .store_pat(
            TokenPurpose::Read,
            token,
            "owner",
            Some(check.stored_json(T0)),
        )
        .await
        .unwrap();
    let perms = info.permissions.unwrap();
    assert_eq!(perms["repos"][0]["repo"], "acme/api");
    assert_eq!(perms["repos"][0]["missing"][0], "Checks: read");
    assert_eq!(perms["checked_at"], "2026-12-09T09:00:00Z");
}
