//! Per-repo credential resolution against a stub and a SQLite store: the App where an
//! installation covers the repo, else a stored token, else env; a chosen credential that
//! fails is returned by name and nothing else is tried.

use crate::common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::delivery::github::app::AppSecrets;
use axle::delivery::github::credentials::{
    CredentialError, CredentialSource, GithubCredentials, PurposeTokens, ReviewContext,
    SecretToken, TokenPurpose,
};
use axle::delivery::github::resolver::{CredentialResolver, FORGE, WriteCredential};
use axle::delivery::links::RepoRef;
use axle::delivery::seal::{self, SecretKey};
use axle::domain::{DeliveryStage, ProjectDelivery};
use axle::settings::SettingScope;
use axle::shared::github_capability::{Capability, CredentialKind, Verdict, needed};
use axle::store::{
    AccountBinding, AccountStatus, CredentialPurpose, ForgeAccountWrite, ForgeCredentialInfo,
    ForgeCredentialKind, ForgeCredentialStatus, NewForgeCredential, RepoSelection, Store,
};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use common::app_key::test_app;
use common::github_stub::{GithubStub, StubResponse};
use serde_json::json;
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-12-09 9:00 UTC);

fn key(byte: u8) -> SecretKey {
    SecretKey::from_base64(&STANDARD.encode([byte; 32])).unwrap()
}

fn tok(s: &str) -> SecretToken {
    SecretToken::new(s.into())
}

fn env(read: Option<&str>, merge: Option<&str>) -> PurposeTokens {
    PurposeTokens {
        read: read.map(tok),
        merge: merge.map(tok),
    }
}

fn ctx() -> ReviewContext {
    ReviewContext {
        task: axle::domain::TaskId::new(),
        project: axle::domain::ProjectId::new(),
        task_owner: None,
    }
}

fn web() -> RepoRef {
    RepoRef::parse("acme/web").unwrap()
}

struct Fx {
    store: Arc<dyn Store>,
    clock: Arc<TestClock>,
    stub: GithubStub,
    _file: common::TempDb,
}

impl Fx {
    async fn new() -> Self {
        let (store, file) = common::sqlite_store().await;
        Self {
            store,
            clock: Arc::new(TestClock::new(T0)),
            stub: GithubStub::start().await,
            _file: file,
        }
    }

    fn resolver(
        &self,
        env: PurposeTokens,
        app: Option<AppSecrets>,
        key: Option<SecretKey>,
    ) -> CredentialResolver {
        CredentialResolver::new(
            self.store.clone(),
            self.clock.clone(),
            self.stub.url.clone(),
            env,
            app,
            None,
            key,
        )
    }

    fn host(&self) -> String {
        axle::delivery::engine::github::github_host(&self.stub.url)
    }

    async fn put_pat(
        &self,
        key: &SecretKey,
        purpose: CredentialPurpose,
        token: &str,
    ) -> ForgeCredentialInfo {
        let host = self.host();
        let aad = seal::credential_aad(FORGE, &host, ForgeCredentialKind::Pat, purpose);
        let sealed = seal::seal_credential(key, &aad, token);
        self.store
            .put_forge_credential(&NewForgeCredential {
                forge: FORGE,
                host: &host,
                kind: ForgeCredentialKind::Pat,
                purpose,
                sealed: &sealed.sealed,
                key_id: &sealed.key_id,
                last4: Some(&token[token.len() - 4..]),
                account_login: Some("mario"),
                permissions: None,
                expires_at: None,
                created_by: "owner",
                now: self.clock_now(),
            })
            .await
            .unwrap()
    }

    async fn put_app(&self, key: &SecretKey, app: &AppSecrets) {
        let host = self.host();
        let aad = seal::credential_aad(
            FORGE,
            &host,
            ForgeCredentialKind::App,
            CredentialPurpose::Any,
        );
        use secrecy::ExposeSecret;
        let sealed = seal::seal_credential(key, &aad, app.to_stored_json().expose_secret());
        self.store
            .put_forge_credential(&NewForgeCredential {
                forge: FORGE,
                host: &host,
                kind: ForgeCredentialKind::App,
                purpose: CredentialPurpose::Any,
                sealed: &sealed.sealed,
                key_id: &sealed.key_id,
                last4: None,
                account_login: Some("axle-bot"),
                permissions: None,
                expires_at: None,
                created_by: "owner",
                now: self.clock_now(),
            })
            .await
            .unwrap();
    }

    async fn account(&self, id: &str, app_id: &str, repos: &[&str], status: AccountStatus) {
        let host = self.host();
        let repos: Vec<String> = repos.iter().map(|r| r.to_string()).collect();
        self.store
            .upsert_forge_account(&ForgeAccountWrite {
                forge: FORGE,
                host: &host,
                external_id: id,
                account_login: "acme",
                account_kind: "organization",
                app_id,
                selection: RepoSelection::Selected,
                repositories: &repos,
                permissions: &json!({}),
                events: &[],
                status,
                binding: AccountBinding::Auto,
                now: self.clock_now(),
            })
            .await
            .unwrap();
    }

    /// An installation on `login` granting all of that account's repositories.
    async fn account_all(&self, id: &str, app_id: &str, login: &str, status: AccountStatus) {
        let host = self.host();
        self.store
            .upsert_forge_account(&ForgeAccountWrite {
                forge: FORGE,
                host: &host,
                external_id: id,
                account_login: login,
                account_kind: "organization",
                app_id,
                selection: RepoSelection::All,
                repositories: &[],
                permissions: &json!({}),
                events: &[],
                status,
                binding: AccountBinding::Auto,
                now: self.clock_now(),
            })
            .await
            .unwrap();
    }

    fn clock_now(&self) -> OffsetDateTime {
        use axle::clock::Clock;
        self.clock.now()
    }

    fn mint_ok(&self, id: i64, token: &str) {
        self.stub.on(
            "POST",
            &format!("/app/installations/{id}/access_tokens"),
            vec![StubResponse::json(
                201,
                json!({ "token": token, "expires_at": "2026-12-09T10:00:00Z" }),
            )],
        );
    }

    fn posts(&self) -> usize {
        self.stub
            .requests()
            .iter()
            .filter(|r| r.method == "POST")
            .count()
    }
}

fn label(r: &Option<axle::delivery::github::credentials::Resolved>) -> String {
    r.as_ref().map(|r| r.source.label()).unwrap_or_default()
}

#[tokio::test]
async fn env_only_resolution_unchanged() {
    let fx = Fx::new().await;
    let r = fx.resolver(env(Some("ghp_read"), Some("ghp_merge")), None, None);
    let read = r
        .resolve(&web(), TokenPurpose::Read)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(read.token, tok("ghp_read"));
    assert_eq!(
        read.source,
        CredentialSource::Env {
            var: "AXL_GITHUB_TOKEN"
        }
    );
    let merge = r
        .resolve(&web(), TokenPurpose::Merge)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(merge.token, tok("ghp_merge"));
    assert_eq!(merge.source.label(), "env:AXL_GITHUB_MERGE_TOKEN");
    let read_only = fx.resolver(env(Some("ghp_read"), None), None, Some(key(1)));
    assert!(
        read_only
            .resolve(&web(), TokenPurpose::Merge)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        read_only
            .token_for(&web(), TokenPurpose::Read)
            .await
            .unwrap(),
        Some(tok("ghp_read"))
    );
    assert!(fx.stub.requests().is_empty());
}

#[tokio::test]
async fn app_covers_repo_wins() {
    let fx = Fx::new().await;
    fx.account("7", "123", &["acme/web"], AccountStatus::Active)
        .await;
    fx.mint_ok(7, "ghs_x");
    let r = fx.resolver(env(Some("ghp_read"), None), Some(test_app("123")), None);
    let got = r
        .resolve(&web(), TokenPurpose::Read)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.token, tok("ghs_x"));
    assert_eq!(
        got.source,
        CredentialSource::App {
            installation_id: 7,
            account: "acme".into()
        }
    );
    // The App writes too.
    let merge = r.resolve(&web(), TokenPurpose::Merge).await.unwrap();
    assert_eq!(label(&merge), "app:installation/7");
    let other = r
        .resolve(&RepoRef::parse("acme/other").unwrap(), TokenPurpose::Read)
        .await
        .unwrap();
    assert_eq!(label(&other), "env:AXL_GITHUB_TOKEN");
    // An installation of another App is not this App's to mint for.
    fx.account("8", "999", &["acme/api"], AccountStatus::Active)
        .await;
    r.invalidate();
    let api = r
        .resolve(&RepoRef::parse("acme/api").unwrap(), TokenPurpose::Read)
        .await
        .unwrap();
    assert_eq!(label(&api), "env:AXL_GITHUB_TOKEN");
    assert_eq!(fx.posts(), 1, "one mint, cached");
}

#[tokio::test]
async fn all_installation_does_not_cover_another_account() {
    let fx = Fx::new().await;
    fx.account_all("7", "123", "acme", AccountStatus::Active)
        .await;
    fx.mint_ok(7, "ghs_acme");
    let r = fx.resolver(env(Some("ghp_read"), None), Some(test_app("123")), None);
    let other = r
        .resolve(&RepoRef::parse("other/web").unwrap(), TokenPurpose::Read)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(other.token, tok("ghp_read"));
    assert_eq!(other.source.label(), "env:AXL_GITHUB_TOKEN");
    let own = r
        .resolve(&RepoRef::parse("ACME/Web").unwrap(), TokenPurpose::Read)
        .await
        .unwrap();
    assert_eq!(label(&own), "app:installation/7");
    // A suspended installation on another account does not block that account's repos.
    fx.account_all("9", "123", "acme-suspended", AccountStatus::Suspended)
        .await;
    r.invalidate();
    let still = r
        .resolve(&RepoRef::parse("other/web").unwrap(), TokenPurpose::Read)
        .await
        .unwrap();
    assert_eq!(label(&still), "env:AXL_GITHUB_TOKEN");
}

#[tokio::test]
async fn all_installations_pick_the_repo_owner() {
    let fx = Fx::new().await;
    fx.account_all("7", "123", "acme", AccountStatus::Active)
        .await;
    fx.account_all("8", "123", "other", AccountStatus::Active)
        .await;
    fx.mint_ok(7, "ghs_acme");
    fx.mint_ok(8, "ghs_other");
    let r = fx.resolver(env(None, None), Some(test_app("123")), None);
    let acme = r
        .resolve(&web(), TokenPurpose::Read)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(acme.token, tok("ghs_acme"));
    assert_eq!(
        acme.source,
        CredentialSource::App {
            installation_id: 7,
            account: "acme".into()
        }
    );
    let other = r
        .resolve(&RepoRef::parse("Other/Web").unwrap(), TokenPurpose::Read)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(other.token, tok("ghs_other"));
    assert_eq!(
        other.source,
        CredentialSource::App {
            installation_id: 8,
            account: "other".into()
        }
    );
}

#[tokio::test]
async fn stored_pat_beats_env() {
    let fx = Fx::new().await;
    let k = key(1);
    let info = fx
        .put_pat(&k, CredentialPurpose::Read, "ghp_storedREAD")
        .await;
    let r = fx.resolver(env(Some("ghp_read"), Some("ghp_merge")), None, Some(k));
    let read = r
        .resolve(&web(), TokenPurpose::Read)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(read.token, tok("ghp_storedREAD"));
    assert_eq!(
        read.source,
        CredentialSource::StoredPat {
            id: info.id,
            purpose: TokenPurpose::Read,
            last4: "READ".into()
        }
    );
    let merge = r.resolve(&web(), TokenPurpose::Merge).await.unwrap();
    assert_eq!(label(&merge), "env:AXL_GITHUB_MERGE_TOKEN");
}

#[tokio::test]
async fn failed_app_mint_does_not_fall_back() {
    let fx = Fx::new().await;
    fx.account("7", "123", &["acme/web"], AccountStatus::Active)
        .await;
    fx.stub.on(
        "POST",
        "/app/installations/7/access_tokens",
        vec![StubResponse::json(403, json!({ "message": "suspended" }))],
    );
    let k = key(1);
    fx.put_pat(&k, CredentialPurpose::Read, "ghp_storedREAD")
        .await;
    let r = fx.resolver(env(Some("ghp_read"), None), Some(test_app("123")), Some(k));
    let err = r.resolve(&web(), TokenPurpose::Read).await.unwrap_err();
    assert_eq!(
        err,
        CredentialError::InstallationSuspended {
            installation_id: 7,
            account: "acme".into()
        }
    );
    assert_eq!(fx.stub.requests().len(), 1);
    assert!(r.token_for(&web(), TokenPurpose::Read).await.is_err());
}

#[tokio::test]
async fn invalid_stored_pat_does_not_fall_back_to_env() {
    let fx = Fx::new().await;
    let k = key(1);
    let info = fx
        .put_pat(&k, CredentialPurpose::Read, "ghp_storedREAD")
        .await;
    fx.store
        .set_forge_credential_status(
            info.id,
            ForgeCredentialStatus::Invalid,
            Some("GitHub answered 401"),
            T0,
        )
        .await
        .unwrap();
    let r = fx.resolver(env(Some("ghp_read"), None), None, Some(k));
    let err = r.resolve(&web(), TokenPurpose::Read).await.unwrap_err();
    assert_eq!(
        err,
        CredentialError::Invalid {
            what: "stored read token …READ".into(),
            reason: Some("GitHub answered 401".into())
        }
    );
    assert!(r.source_for(&web(), TokenPurpose::Read).await.is_err());
}

#[tokio::test]
async fn stored_pat_without_key_is_named() {
    let fx = Fx::new().await;
    fx.put_pat(&key(1), CredentialPurpose::Read, "ghp_storedREAD")
        .await;
    let r = fx.resolver(env(Some("ghp_read"), None), None, None);
    let err = r.resolve(&web(), TokenPurpose::Read).await.unwrap_err();
    match err {
        CredentialError::NoSecretKey { what } => assert!(what.contains("stored read token")),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn key_mismatch_is_named() {
    let fx = Fx::new().await;
    let (k1, k2) = (key(1), key(2));
    fx.put_pat(&k1, CredentialPurpose::Read, "ghp_storedREAD")
        .await;
    let r = fx.resolver(env(Some("ghp_read"), None), None, Some(k2));
    let err = r.resolve(&web(), TokenPurpose::Read).await.unwrap_err();
    assert_eq!(
        err,
        CredentialError::KeyMismatch {
            what: "stored read token …READ".into(),
            key_id: k1.key_id()
        }
    );
}

#[tokio::test]
async fn write_credential_pat_skips_app_for_merge() {
    let fx = Fx::new().await;
    let p = fx
        .store
        .upsert_project("github.com/acme/web", "acme/web", T0)
        .await
        .unwrap();
    let mut d = ProjectDelivery::defaults(&p, T0);
    d.stages = vec![DeliveryStage::InPr];
    fx.store.set_project_delivery(&d, None, None).await.unwrap();
    axle::service::settings::set(
        &*fx.store,
        T0,
        SettingScope::Project(p.id),
        "delivery.write_credential",
        &json!("pat"),
    )
    .await
    .unwrap();
    fx.account("7", "123", &["acme/web"], AccountStatus::Active)
        .await;
    fx.mint_ok(7, "ghs_x");
    let r = fx.resolver(
        env(Some("ghp_read"), Some("ghp_merge")),
        Some(test_app("123")),
        None,
    );
    assert_eq!(r.write_credential(&web()).await, WriteCredential::Pat);
    let merge = r.resolve(&web(), TokenPurpose::Merge).await.unwrap();
    assert_eq!(label(&merge), "env:AXL_GITHUB_MERGE_TOKEN");
    let read = r.resolve(&web(), TokenPurpose::Read).await.unwrap();
    assert_eq!(label(&read), "app:installation/7");
    assert_eq!(
        r.write_credential(&RepoRef::parse("acme/api").unwrap())
            .await,
        WriteCredential::App
    );
}

#[tokio::test]
async fn resolve_pat_skips_the_app_for_review_requests() {
    let fx = Fx::new().await;
    fx.account("7", "123", &["acme/web"], AccountStatus::Active)
        .await;
    fx.mint_ok(7, "ghs_x");
    let k = key(1);
    // No token of the owner's: nothing, though the App writes.
    let r = fx.resolver(
        env(Some("ghp_read"), None),
        Some(test_app("123")),
        Some(k.clone()),
    );
    assert_eq!(
        label(&r.resolve(&web(), TokenPurpose::Merge).await.unwrap()),
        "app:installation/7"
    );
    assert!(r.resolve_pat(&web(), &ctx()).await.unwrap().is_none());
    assert_eq!(r.pat_login(&ctx()).await, None);
    // The env merge token.
    let r = fx.resolver(
        env(Some("ghp_read"), Some("ghp_merge")),
        Some(test_app("123")),
        Some(k.clone()),
    );
    assert_eq!(
        label(&r.resolve_pat(&web(), &ctx()).await.unwrap()),
        "env:AXL_GITHUB_MERGE_TOKEN"
    );
    // A stored merge token wins over it, and names the owner.
    fx.put_pat(&k, CredentialPurpose::Merge, "ghp_storedMERGE")
        .await;
    r.invalidate();
    let pat = r.resolve_pat(&web(), &ctx()).await.unwrap().unwrap();
    assert_eq!(pat.token, tok("ghp_storedMERGE"));
    assert_eq!(r.pat_login(&ctx()).await.as_deref(), Some("mario"));
    // The App still writes everything else.
    assert_eq!(
        label(&r.resolve(&web(), TokenPurpose::Merge).await.unwrap()),
        "app:installation/7"
    );
}

#[tokio::test]
async fn env_merge_token_login_comes_from_github_once() {
    let fx = Fx::new().await;
    fx.stub
        .get("/user", vec![StubResponse::ok(json!({ "login": "mario" }))]);
    let r = fx.resolver(env(None, Some("ghp_merge")), None, None);
    assert_eq!(r.pat_login(&ctx()).await.as_deref(), Some("mario"));
    // Asked once per process: the second request is answered from memory.
    assert_eq!(r.pat_login(&ctx()).await.as_deref(), Some("mario"));
    let asked = fx
        .stub
        .requests()
        .iter()
        .filter(|q| q.path_and_query == "/user")
        .count();
    assert_eq!(asked, 1);
}

#[tokio::test]
async fn env_merge_token_login_unknown_when_github_fails() {
    let fx = Fx::new().await;
    fx.stub.get("/user", vec![StubResponse::status(500)]);
    let r = fx.resolver(env(None, Some("ghp_merge")), None, None);
    assert_eq!(r.pat_login(&ctx()).await, None);
    // A failure is not kept: the next request asks again.
    assert_eq!(r.pat_login(&ctx()).await, None);
    let asked = fx
        .stub
        .requests()
        .iter()
        .filter(|q| q.path_and_query == "/user")
        .count();
    assert_eq!(asked, 2);
    // Without an env merge token nothing is asked.
    let fx = Fx::new().await;
    let r = fx.resolver(env(Some("ghp_read"), None), None, None);
    assert_eq!(r.pat_login(&ctx()).await, None);
    assert!(fx.stub.requests().is_empty());
}

#[tokio::test]
async fn suspended_account_errors() {
    let fx = Fx::new().await;
    fx.account("7", "123", &["acme/web"], AccountStatus::Suspended)
        .await;
    let r = fx.resolver(env(Some("ghp_read"), None), Some(test_app("123")), None);
    let err = r.resolve(&web(), TokenPurpose::Read).await.unwrap_err();
    assert_eq!(err.class(), "installation_suspended");
    assert!(fx.stub.requests().is_empty());
}

#[tokio::test]
async fn missing_installation_marks_removed() {
    let fx = Fx::new().await;
    fx.account("7", "123", &["acme/web"], AccountStatus::Active)
        .await;
    fx.stub.on(
        "POST",
        "/app/installations/7/access_tokens",
        vec![StubResponse::status(404)],
    );
    let r = fx.resolver(env(Some("ghp_read"), None), Some(test_app("123")), None);
    let err = r.resolve(&web(), TokenPurpose::Read).await.unwrap_err();
    assert_eq!(err.class(), "installation_missing");
    let accounts = fx
        .store
        .list_forge_accounts(FORGE, &fx.host())
        .await
        .unwrap();
    assert_eq!(accounts[0].status, AccountStatus::Removed);
    let next = r.resolve(&web(), TokenPurpose::Read).await.unwrap();
    assert_eq!(label(&next), "env:AXL_GITHUB_TOKEN");
}

#[tokio::test]
async fn report_unauthorized_by_source() {
    let fx = Fx::new().await;
    let k = key(1);
    let info = fx
        .put_pat(&k, CredentialPurpose::Merge, "ghp_storedMRGE")
        .await;
    fx.account("7", "123", &["acme/web"], AccountStatus::Active)
        .await;
    fx.mint_ok(7, "ghs_x");
    let r = fx.resolver(env(Some("ghp_read"), None), Some(test_app("123")), Some(k));
    // App: the cached token is dropped; the next resolve mints again.
    let app = r
        .resolve(&web(), TokenPurpose::Read)
        .await
        .unwrap()
        .unwrap();
    r.report_unauthorized(&app.source).await;
    r.resolve(&web(), TokenPurpose::Read).await.unwrap();
    assert_eq!(fx.posts(), 2);
    // Stored token: marked invalid.
    let other = RepoRef::parse("acme/other").unwrap();
    let pat = r
        .resolve(&other, TokenPurpose::Merge)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        pat.source.label(),
        format!("pat:stored/merge/{}", &info.id.simple().to_string()[..8])
    );
    r.report_unauthorized(&pat.source).await;
    let rows = fx.store.list_forge_credentials().await.unwrap();
    assert_eq!(rows[0].status, ForgeCredentialStatus::Invalid);
    assert_eq!(
        rows[0].status_reason.as_deref(),
        Some("GitHub answered 401")
    );
    assert_eq!(
        r.resolve(&other, TokenPurpose::Merge)
            .await
            .unwrap_err()
            .class(),
        "invalid_credential"
    );
    // Env: nothing is written.
    r.report_unauthorized(&CredentialSource::Env {
        var: "AXL_GITHUB_TOKEN",
    })
    .await;
    assert_eq!(fx.store.list_forge_credentials().await.unwrap().len(), 1);
}

#[tokio::test]
async fn env_app_overrides_stored_app() {
    let fx = Fx::new().await;
    let k = key(1);
    fx.put_app(&k, &test_app("999")).await;
    fx.account("7", "123", &["acme/web"], AccountStatus::Active)
        .await;
    fx.mint_ok(7, "ghs_x");
    let r = fx.resolver(env(None, None), Some(test_app("123")), Some(k));
    assert_eq!(r.app().await.unwrap().unwrap().app_id, "123");
    r.resolve(&web(), TokenPurpose::Read)
        .await
        .unwrap()
        .unwrap();
    let auth = fx.stub.requests()[0].authorization.clone().unwrap();
    let payload = auth
        .strip_prefix("Bearer ")
        .unwrap()
        .split('.')
        .nth(1)
        .unwrap()
        .to_string();
    let claims: serde_json::Value =
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).unwrap()).unwrap();
    assert_eq!(claims["iss"], "123");
}

#[tokio::test]
async fn stored_app_reloads_after_invalidate() {
    let fx = Fx::new().await;
    let k = key(1);
    let r = fx.resolver(env(None, None), None, Some(k.clone()));
    assert!(r.app().await.unwrap().is_none());
    fx.put_app(&k, &test_app("555")).await;
    // Cached until invalidated (or the TTL passes).
    assert!(r.app().await.unwrap().is_none());
    r.invalidate();
    assert_eq!(r.app().await.unwrap().unwrap().app_id, "555");
    assert!(r.has_any_source().await);
    assert!(r.may_merge().await);
    // A stored App without the key is named, not skipped.
    let keyless = fx.resolver(env(None, None), None, None);
    assert_eq!(keyless.app().await.unwrap_err().class(), "no_secret_key");
}

#[tokio::test]
async fn source_for_never_mints() {
    let fx = Fx::new().await;
    fx.account("7", "123", &["acme/web"], AccountStatus::Active)
        .await;
    let r = fx.resolver(env(None, None), Some(test_app("123")), None);
    let s = r.source_for(&web(), TokenPurpose::Merge).await.unwrap();
    assert_eq!(s.unwrap().label(), "app:installation/7");
    assert!(fx.stub.requests().is_empty());
}

#[tokio::test]
async fn last_used_touched_at_most_every_10_min() {
    let fx = Fx::new().await;
    let k = key(1);
    fx.put_pat(&k, CredentialPurpose::Read, "ghp_storedREAD")
        .await;
    let r = fx.resolver(env(None, None), None, Some(k));
    let last_used = || async { fx.store.list_forge_credentials().await.unwrap()[0].last_used_at };
    r.resolve(&web(), TokenPurpose::Read).await.unwrap();
    assert_eq!(last_used().await, Some(T0));
    fx.clock.advance(Duration::minutes(5));
    r.resolve(&web(), TokenPurpose::Read).await.unwrap();
    assert_eq!(last_used().await, Some(T0));
    fx.clock.advance(Duration::minutes(6));
    r.resolve(&web(), TokenPurpose::Read).await.unwrap();
    assert_eq!(last_used().await, Some(T0 + Duration::minutes(11)));
}

#[tokio::test]
async fn identity_from_app_and_pat() {
    let fx = Fx::new().await;
    fx.account("7", "123", &["acme/web"], AccountStatus::Active)
        .await;
    fx.stub.on(
        "GET",
        "/app",
        vec![StubResponse::ok(json!({ "slug": "axle-bot" }))],
    );
    let k = key(1);
    fx.put_pat(&k, CredentialPurpose::Read, "ghp_storedREAD")
        .await;
    let r = fx.resolver(env(None, None), Some(test_app("123")), Some(k));
    assert_eq!(
        r.identity(&web(), TokenPurpose::Read)
            .await
            .unwrap()
            .as_deref(),
        Some("axle-bot[bot]")
    );
    let other = RepoRef::parse("acme/other").unwrap();
    assert_eq!(
        r.identity(&other, TokenPurpose::Read)
            .await
            .unwrap()
            .as_deref(),
        Some("mario")
    );
    assert_eq!(r.identity(&other, TokenPurpose::Merge).await.unwrap(), None);
}

#[tokio::test]
async fn webhook_secret_env_over_stored() {
    let fx = Fx::new().await;
    let k = key(1);
    let stored = AppSecrets::new(
        "555".into(),
        &common::app_key::test_pem(),
        Some("whsec_stored".into()),
    )
    .unwrap();
    fx.put_app(&k, &stored).await;
    let r = fx.resolver(env(None, None), None, Some(k.clone()));
    use secrecy::ExposeSecret;
    assert_eq!(
        r.webhook_secret().await.unwrap().unwrap().expose_secret(),
        "whsec_stored"
    );
    let with_env = CredentialResolver::new(
        fx.store.clone(),
        fx.clock.clone(),
        fx.stub.url.clone(),
        env(None, None),
        None,
        Some(tok("whsec_env")),
        Some(k),
    );
    assert_eq!(
        with_env
            .webhook_secret()
            .await
            .unwrap()
            .unwrap()
            .expose_secret(),
        "whsec_env"
    );
}

#[tokio::test]
async fn app_grants_returns_the_covering_installations_permissions() {
    let fx = Fx::new().await;
    let host = fx.host();
    fx.store
        .upsert_forge_account(&ForgeAccountWrite {
            forge: FORGE,
            host: &host,
            external_id: "7",
            account_login: "acme",
            account_kind: "organization",
            app_id: "123",
            selection: RepoSelection::Selected,
            repositories: &["acme/web".to_string()],
            permissions: &json!({"issues": "write"}),
            events: &[],
            status: AccountStatus::Active,
            binding: AccountBinding::Auto,
            now: T0,
        })
        .await
        .unwrap();
    let r = fx.resolver(
        env(Some("ghp_read"), Some("ghp_merge")),
        Some(test_app("123")),
        None,
    );
    assert_eq!(
        r.app_grants(&web(), TokenPurpose::Merge).await.unwrap(),
        Some(("acme".to_string(), json!({"issues": "write"})))
    );
    let other = RepoRef::parse("acme/other").unwrap();
    assert_eq!(
        r.app_grants(&other, TokenPurpose::Merge).await.unwrap(),
        None
    );
    assert!(fx.stub.requests().is_empty(), "stored grants only");

    // `delivery.write_credential = pat`: a token writes, so no App grant decides.
    let p = fx
        .store
        .upsert_project("github.com/acme/web", "acme/web", T0)
        .await
        .unwrap();
    let mut d = ProjectDelivery::defaults(&p, T0);
    d.stages = vec![DeliveryStage::InPr];
    fx.store.set_project_delivery(&d, None, None).await.unwrap();
    axle::service::settings::set(
        &*fx.store,
        T0,
        SettingScope::Project(p.id),
        "delivery.write_credential",
        &json!("pat"),
    )
    .await
    .unwrap();
    let r = fx.resolver(
        env(Some("ghp_read"), Some("ghp_merge")),
        Some(test_app("123")),
        None,
    );
    assert_eq!(
        r.app_grants(&web(), TokenPurpose::Merge).await.unwrap(),
        None
    );
    assert!(
        r.app_grants(&web(), TokenPurpose::Read)
            .await
            .unwrap()
            .is_some()
    );
}

fn verdicts(j: &axle::delivery::github::capability::Judged) -> Vec<(Capability, Verdict)> {
    j.verdicts.clone()
}

#[tokio::test]
async fn capability_app_answers_from_stored_grants_with_no_github_call() {
    let fx = Fx::new().await;
    let host = fx.host();
    fx.store
        .upsert_forge_account(&ForgeAccountWrite {
            forge: FORGE,
            host: &host,
            external_id: "7",
            account_login: "acme",
            account_kind: "organization",
            app_id: "123",
            selection: RepoSelection::Selected,
            repositories: &["acme/web".to_string()],
            permissions: &json!({"metadata": "read", "contents": "write", "pull_requests": "write", "issues": "read"}),
            events: &[],
            status: AccountStatus::Active,
            binding: AccountBinding::Auto,
            now: T0,
        })
        .await
        .unwrap();
    let r = fx.resolver(env(None, None), Some(test_app("123")), None);
    let j = r
        .capabilities(&web(), TokenPurpose::Merge, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(j.kind, CredentialKind::App);
    let v = verdicts(&j);
    assert_eq!(
        v.iter().map(|(c, _)| *c).collect::<Vec<_>>(),
        needed(true, CredentialKind::App)
    );
    assert_eq!(j.verdict(Capability::ContentsWrite), Verdict::Allowed);
    let Verdict::Missing { what, cause, fix } = j.verdict(Capability::IssuesWrite) else {
        panic!("{v:?}");
    };
    assert_eq!(what, "Issues: write");
    assert!(cause.contains("installation on acme"), "{cause}");
    assert!(fix.contains("installation on acme"), "{fix}");
    assert!(
        v.iter().all(|(_, v)| !matches!(v, Verdict::Unknown { .. })),
        "an App is never unknown"
    );
    assert!(
        fx.stub.requests().is_empty(),
        "stored grants only: no GitHub call"
    );
}

#[tokio::test]
async fn capability_stored_token_answers_from_its_check() {
    let fx = Fx::new().await;
    let key = key(1);
    let host = fx.host();
    let token = "github_pat_mergeABCD";
    let aad = seal::credential_aad(
        FORGE,
        &host,
        ForgeCredentialKind::Pat,
        CredentialPurpose::Merge,
    );
    let sealed = seal::seal_credential(&key, &aad, token);
    let permissions = json!({ "kind": "fine_grained", "repos": [{
        "repo": "acme/web", "visible": true,
        "missing": ["Contents: write"], "error": null,
        "unverified": ["Pull requests: write"],
        "checked": ["Metadata: read", "Contents: read", "Contents: write",
                    "Pull requests: read", "Pull requests: write", "Issues: read", "Issues: write"]
    }]});
    fx.store
        .put_forge_credential(&NewForgeCredential {
            forge: FORGE,
            host: &host,
            kind: ForgeCredentialKind::Pat,
            purpose: CredentialPurpose::Merge,
            sealed: &sealed.sealed,
            key_id: &sealed.key_id,
            last4: Some("ABCD"),
            account_login: Some("mario"),
            permissions: Some(&permissions),
            expires_at: None,
            created_by: "owner",
            now: T0,
        })
        .await
        .unwrap();
    let r = fx.resolver(env(None, None), None, Some(key));
    let j = r
        .capabilities(&web(), TokenPurpose::Merge, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(j.kind, CredentialKind::FineGrained);
    assert_eq!(j.verdict(Capability::IssuesWrite), Verdict::Allowed);
    assert!(matches!(
        j.verdict(Capability::ContentsWrite),
        Verdict::Missing { fix, .. } if fix.contains("fine-grained token")
    ));
    assert!(matches!(
        j.verdict(Capability::PullsWrite),
        Verdict::Unknown { why, .. } if why.contains("404")
    ));
    // Never checked on another repository.
    let other = RepoRef::parse("acme/other").unwrap();
    let j = r
        .capabilities(
            &other,
            TokenPurpose::Merge,
            Some(&[Capability::IssuesWrite]),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        j.verdict(Capability::IssuesWrite),
        Verdict::Unknown { why, .. } if why.contains("axl github token")
    ));
    assert!(fx.stub.requests().is_empty());
}

#[tokio::test]
async fn capability_env_token_is_unknown() {
    let fx = Fx::new().await;
    let r = fx.resolver(env(Some("ghp_read"), Some("github_pat_merge")), None, None);
    let j = r
        .capabilities(&web(), TokenPurpose::Merge, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(j.kind, CredentialKind::FineGrained, "by the token's prefix");
    assert!(j.verdicts.iter().all(|(_, v)| matches!(
        v,
        Verdict::Unknown { why, .. } if why.contains("AXL_GITHUB_MERGE_TOKEN is not checked")
    )));
    let none = fx.resolver(env(Some("ghp_read"), None), None, None);
    assert_eq!(
        none.capabilities(&web(), TokenPurpose::Merge, None)
            .await
            .unwrap(),
        None
    );
    assert!(fx.stub.requests().is_empty());
}

#[tokio::test]
async fn capability_suspended_installation_is_the_error_not_a_permission() {
    let fx = Fx::new().await;
    fx.account("7", "123", &["acme/web"], AccountStatus::Suspended)
        .await;
    let r = fx.resolver(env(Some("ghp_read"), None), Some(test_app("123")), None);
    let err = r
        .capabilities(&web(), TokenPurpose::Read, None)
        .await
        .unwrap_err();
    assert_eq!(err.class(), "installation_suspended");
    assert!(fx.stub.requests().is_empty());
}
