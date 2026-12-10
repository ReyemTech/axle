//! How `AppState` wires GitHub credentials: a token-only server is unchanged (same token,
//! no merge without a merge token), an env App turns writes on, stored credentials are
//! adopted at start, the binding stays signed-state unless `axl serve` sets it, and merges
//! name the credential GitHub refused.

#[macro_use]
mod common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::config::ServerConfig;
use axle::delivery::github::client::{GhError, GithubClient, MergeMethod, MergeRefused};
use axle::delivery::github::credentials::{CredentialError, CredentialSource, TokenPurpose};
use axle::delivery::github::resolver::{Binding, FORGE};
use axle::delivery::links::RepoRef;
use axle::delivery::seal::{self, SecretKey};
use axle::http::AppState;
use axle::store::{
    AccountBinding, AccountStatus, CredentialPurpose, ForgeAccountWrite, ForgeCredentialKind,
    ForgeCredentialStatus, NewForgeCredential, RepoSelection, Store,
};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use common::app_key::test_pem;
use common::github_stub::{GithubStub, StubResponse};
use serde_json::json;
use time::OffsetDateTime;
use time::macros::datetime;

const T0: OffsetDateTime = datetime!(2026-12-09 9:00 UTC);

fn key_b64(byte: u8) -> String {
    STANDARD.encode([byte; 32])
}

fn web() -> RepoRef {
    RepoRef::parse("acme/web").unwrap()
}

struct Fx {
    store: Arc<dyn Store>,
    stub: GithubStub,
    clock: Arc<TestClock>,
    _db: common::TempDb,
}

impl Fx {
    async fn new() -> Self {
        let (store, db) = common::sqlite_store().await;
        Self {
            store,
            stub: GithubStub::start().await,
            clock: Arc::new(TestClock::new(T0)),
            _db: db,
        }
    }

    fn state(&self, vars: &[(&str, String)]) -> AppState {
        let url = self.stub.url.clone();
        let vars: Vec<(String, String)> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect();
        let config = ServerConfig::from_lookup(|k| match k {
            "DATABASE_URL" => Some("sqlite::memory:".into()),
            "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
            "AXL_GITHUB_API_URL" => Some(url.clone()),
            other => vars
                .iter()
                .find(|(n, _)| n == other)
                .map(|(_, v)| v.clone()),
        })
        .unwrap();
        AppState::new(self.store.clone(), self.clock.clone(), config)
    }

    fn host(&self) -> String {
        axle::delivery::engine::github::github_host(&self.stub.url)
    }

    async fn put_pat(&self, key: &SecretKey, purpose: CredentialPurpose, token: &str) {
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
                account_login: None,
                permissions: None,
                expires_at: None,
                created_by: "owner",
                now: T0,
            })
            .await
            .unwrap();
    }

    async fn account(&self) {
        let host = self.host();
        let repos = vec!["acme/web".to_string()];
        self.store
            .upsert_forge_account(&ForgeAccountWrite {
                forge: FORGE,
                host: &host,
                external_id: "7",
                account_login: "acme",
                account_kind: "organization",
                app_id: "123",
                selection: RepoSelection::Selected,
                repositories: &repos,
                permissions: &json!({}),
                events: &[],
                status: AccountStatus::Active,
                binding: AccountBinding::Auto,
                now: T0,
            })
            .await
            .unwrap();
    }

    fn mint_ok(&self) {
        self.stub.on(
            "POST",
            "/app/installations/7/access_tokens",
            vec![StubResponse::json(
                201,
                json!({ "token": "ghs_x", "expires_at": "2026-12-09T10:00:00Z" }),
            )],
        );
    }
}

fn app_vars() -> Vec<(&'static str, String)> {
    vec![
        ("AXL_GITHUB_APP_ID", "123".into()),
        ("AXL_GITHUB_APP_PRIVATE_KEY", test_pem()),
    ]
}

#[tokio::test]
async fn app_state_env_only_unchanged() {
    let fx = Fx::new().await;
    let state = fx.state(&[("AXL_GITHUB_TOKEN", "t0k".into())]);
    let github = state.github.as_ref().expect("the source is on");
    assert_eq!(
        github
            .read
            .source_for(&web(), TokenPurpose::Read)
            .await
            .unwrap(),
        Some(CredentialSource::Env {
            var: "AXL_GITHUB_TOKEN"
        })
    );
    assert!(github.merge.is_none());
    assert!(state.merger.is_none());
    assert!(state.engine_handle.is_some());
    assert!(state.credentials.is_some());
    // Adopting finds nothing stored and changes nothing.
    let state = state.adopt_stored_credentials().await;
    assert!(state.merger.is_none());
    assert!(fx.stub.requests().is_empty());
    // With a merge token, merges use it.
    let both = fx.state(&[
        ("AXL_GITHUB_TOKEN", "t0k".into()),
        ("AXL_GITHUB_MERGE_TOKEN", "m3rge".into()),
    ]);
    let merge = both.github.as_ref().unwrap().merge.clone().unwrap();
    assert_eq!(
        merge.source_for(&web(), TokenPurpose::Merge).await.unwrap(),
        Some(CredentialSource::Env {
            var: "AXL_GITHUB_MERGE_TOKEN"
        })
    );
    assert!(both.merger.is_some());
}

#[tokio::test]
async fn app_state_without_credentials_is_off() {
    let fx = Fx::new().await;
    let state = fx.state(&[]);
    assert!(state.github.is_none());
    assert!(state.credentials.is_none());
    assert!(state.merger.is_none());
    let state = state.adopt_stored_credentials().await;
    assert!(state.github.is_none());
}

#[tokio::test]
async fn app_state_defaults_to_signed_state() {
    let fx = Fx::new().await;
    let state = fx.state(&app_vars());
    let resolver = state.credentials.clone().unwrap();
    assert_eq!(resolver.binding(), Binding::SignedState);
    resolver.set_binding(Binding::Auto);
    assert_eq!(resolver.binding(), Binding::Auto);
}

#[tokio::test]
async fn app_state_with_env_app_merges() {
    let fx = Fx::new().await;
    let state = fx.state(&app_vars());
    assert!(state.github.is_some());
    assert!(state.merger.is_some());
}

#[tokio::test]
async fn adopt_stored_credentials_turns_source_on() {
    let fx = Fx::new().await;
    let k = SecretKey::from_base64(&key_b64(1)).unwrap();
    let state = fx.state(&[("AXL_SECRET_KEY", key_b64(1))]);
    assert!(state.github.is_none());
    fx.put_pat(&k, CredentialPurpose::Read, "ghp_storedREAD")
        .await;
    let state = state.adopt_stored_credentials().await;
    let github = state.github.as_ref().expect("adopted");
    let source = github
        .read
        .source_for(&web(), TokenPurpose::Read)
        .await
        .unwrap()
        .unwrap();
    assert!(source.label().starts_with("pat:stored/read/"), "{source:?}");
    assert!(
        state.merger.is_none(),
        "a stored read token alone does not merge"
    );
}

#[tokio::test]
async fn secret_key_alone_adds_no_merger() {
    let fx = Fx::new().await;
    let k = SecretKey::from_base64(&key_b64(1)).unwrap();
    let vars = [
        ("AXL_GITHUB_TOKEN", "t0k".to_string()),
        ("AXL_SECRET_KEY", key_b64(1)),
    ];
    let state = fx.state(&vars).adopt_stored_credentials().await;
    assert!(state.merger.is_none());
    fx.put_pat(&k, CredentialPurpose::Merge, "ghp_storedMRGE")
        .await;
    let state = fx.state(&vars).adopt_stored_credentials().await;
    assert!(state.merger.is_some());
    let merge = state.github.as_ref().unwrap().merge.clone().unwrap();
    let source = merge
        .source_for(&web(), TokenPurpose::Merge)
        .await
        .unwrap()
        .unwrap();
    assert!(
        source.label().starts_with("pat:stored/merge/"),
        "{source:?}"
    );
}

#[tokio::test]
async fn can_merge_does_not_mint() {
    let fx = Fx::new().await;
    fx.account().await;
    let state = fx.state(&app_vars());
    assert!(state.merger.as_ref().unwrap().can_merge(&web()).await);
    assert!(fx.stub.requests().is_empty());
}

#[tokio::test]
async fn merge_forbidden_names_credential() {
    let fx = Fx::new().await;
    fx.account().await;
    fx.mint_ok();
    fx.stub.on(
        "PUT",
        "/repos/acme/web/pulls/7/merge",
        vec![StubResponse::json(403, json!({ "message": "no" }))],
    );
    let state = fx.state(&app_vars());
    let creds = state.github.as_ref().unwrap().merge.clone().unwrap();
    let client = GithubClient::new(
        fx.stub.url.clone(),
        creds,
        fx.store.clone(),
        fx.clock.clone(),
    );
    let err = client
        .merge_sync(&web(), 7, &"a".repeat(40), MergeMethod::Merge)
        .await
        .unwrap_err();
    assert_eq!(
        err,
        MergeRefused::ForbiddenBy {
            credential: "GitHub App installation 7 (acme)".into()
        }
    );
    assert!(err.to_string().contains("GitHub App installation 7 (acme)"));
    // The env merge token keeps its words.
    let env = fx.state(&[
        ("AXL_GITHUB_TOKEN", "t0k".into()),
        ("AXL_GITHUB_MERGE_TOKEN", "m3rge".into()),
    ]);
    let creds = env.github.as_ref().unwrap().merge.clone().unwrap();
    let client = GithubClient::new(
        fx.stub.url.clone(),
        creds,
        fx.store.clone(),
        fx.clock.clone(),
    );
    let err = client
        .merge_sync(
            &RepoRef::parse("acme/web").unwrap(),
            7,
            &"a".repeat(40),
            MergeMethod::Merge,
        )
        .await;
    // acme/web is covered by the App account, but this state has no App: env decides.
    assert_eq!(err.unwrap_err(), MergeRefused::Forbidden);
}

#[tokio::test]
async fn merge_credential_error_is_named() {
    let fx = Fx::new().await;
    let other = SecretKey::from_base64(&key_b64(2)).unwrap();
    fx.put_pat(&other, CredentialPurpose::Merge, "ghp_storedMRGE")
        .await;
    let state = fx.state(&[
        ("AXL_GITHUB_TOKEN", "t0k".into()),
        ("AXL_SECRET_KEY", key_b64(1)),
    ]);
    let state = state.adopt_stored_credentials().await;
    let creds = state.github.as_ref().unwrap().merge.clone().unwrap();
    let client = GithubClient::new(
        fx.stub.url.clone(),
        creds,
        fx.store.clone(),
        fx.clock.clone(),
    );
    let err = client
        .merge_sync(&web(), 7, &"a".repeat(40), MergeMethod::Merge)
        .await
        .unwrap_err();
    match &err {
        MergeRefused::Gh(GhError::Credential(CredentialError::KeyMismatch { what, key_id })) => {
            assert!(what.contains("stored merge token"), "{what}");
            assert_eq!(key_id, &other.key_id());
        }
        other => panic!("{other:?}"),
    }
    assert!(fx.stub.requests().is_empty());
}

/// A 401 on a cached App installation token drops it: the next request mints again
/// instead of reusing the revoked token until its refresh margin.
#[tokio::test]
async fn app_token_rejected_is_minted_again() {
    let fx = Fx::new().await;
    fx.account().await;
    fx.mint_ok();
    fx.stub.get(
        "/repos/acme/web/pulls/1",
        vec![
            StubResponse::status(401),
            StubResponse::ok(json!({ "number": 1 })),
        ],
    );
    let state = fx.state(&app_vars());
    let creds = state.github.as_ref().unwrap().read.clone();
    let client = GithubClient::new(
        fx.stub.url.clone(),
        creds,
        fx.store.clone(),
        fx.clock.clone(),
    );
    let mints = || {
        fx.stub
            .paths()
            .iter()
            .filter(|p| p.ends_with("/access_tokens"))
            .count()
    };
    let err = client
        .get_fresh::<serde_json::Value>(&web(), "/pulls/1")
        .await
        .unwrap_err();
    assert_eq!(err, GhError::Unauthorized);
    assert_eq!(mints(), 1);
    client
        .get_fresh::<serde_json::Value>(&web(), "/pulls/1")
        .await
        .unwrap();
    assert_eq!(mints(), 2, "the rejected token was dropped");
}

/// A 401 on a stored token marks it invalid, so the next request names it instead of
/// sending it again.
#[tokio::test]
async fn stored_token_rejected_is_marked_invalid() {
    let fx = Fx::new().await;
    let k = SecretKey::from_base64(&key_b64(1)).unwrap();
    fx.put_pat(&k, CredentialPurpose::Read, "ghp_storedREAD")
        .await;
    fx.stub
        .get("/repos/acme/web/pulls/1", vec![StubResponse::status(401)]);
    let state = fx
        .state(&[("AXL_SECRET_KEY", key_b64(1))])
        .adopt_stored_credentials()
        .await;
    let creds = state.github.as_ref().unwrap().read.clone();
    let client = GithubClient::new(
        fx.stub.url.clone(),
        creds,
        fx.store.clone(),
        fx.clock.clone(),
    );
    let err = client
        .get_fresh::<serde_json::Value>(&web(), "/pulls/1")
        .await
        .unwrap_err();
    assert_eq!(err, GhError::Unauthorized);
    let rows = fx.store.list_forge_credentials().await.unwrap();
    assert_eq!(rows[0].status, ForgeCredentialStatus::Invalid);
    let sent = fx.stub.requests().len();
    let err = client
        .get_fresh::<serde_json::Value>(&web(), "/pulls/1")
        .await
        .unwrap_err();
    assert_eq!(
        err,
        GhError::Credential(CredentialError::Invalid {
            what: "stored read token …READ".into(),
            reason: Some("GitHub answered 401".into()),
        })
    );
    assert_eq!(fx.stub.requests().len(), sent, "nothing more is sent");
}

/// The env token is unchanged by a 401: the next request sends it again.
#[tokio::test]
async fn env_token_rejected_is_sent_again() {
    let fx = Fx::new().await;
    fx.stub
        .get("/repos/acme/web/pulls/1", vec![StubResponse::status(401)]);
    let state = fx.state(&[("AXL_GITHUB_TOKEN", "t0k".into())]);
    let creds = state.github.as_ref().unwrap().read.clone();
    let client = GithubClient::new(
        fx.stub.url.clone(),
        creds,
        fx.store.clone(),
        fx.clock.clone(),
    );
    for _ in 0..2 {
        assert_eq!(
            client
                .get_fresh::<serde_json::Value>(&web(), "/pulls/1")
                .await
                .unwrap_err(),
            GhError::Unauthorized
        );
    }
    assert_eq!(fx.stub.requests().len(), 2);
}

/// A server whose only stored credential was revoked behaves like one with none: no
/// source, no merger.
#[tokio::test]
async fn revoked_stored_credential_is_no_source() {
    let fx = Fx::new().await;
    let k = SecretKey::from_base64(&key_b64(1)).unwrap();
    fx.put_pat(&k, CredentialPurpose::Merge, "ghp_storedMRGE")
        .await;
    let id = fx.store.list_forge_credentials().await.unwrap()[0].id;
    assert!(
        fx.store
            .set_forge_credential_status(id, ForgeCredentialStatus::Revoked, None, T0)
            .await
            .unwrap()
    );
    let state = fx.state(&[("AXL_SECRET_KEY", key_b64(1))]);
    let resolver = state
        .credentials
        .clone()
        .expect("a secret key gives a resolver");
    assert!(!resolver.has_any_source().await);
    assert!(!resolver.may_merge().await);
    let state = state.adopt_stored_credentials().await;
    assert!(state.github.is_none());
    assert!(state.merger.is_none());

    // With an env token, the revoked merge token adds no merger either.
    let state = fx
        .state(&[
            ("AXL_GITHUB_TOKEN", "t0k".into()),
            ("AXL_SECRET_KEY", key_b64(1)),
        ])
        .adopt_stored_credentials()
        .await;
    assert!(state.github.is_some());
    assert!(state.merger.is_none());
}
