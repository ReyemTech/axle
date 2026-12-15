//! Machine names over HTTP: the clash check at `/v1/enroll` and `/v1/login/start`, and the
//! owner-only `/v1/admin/host/rename` with its scoped owner grant.

use std::sync::Arc;

use axle::clock::TestClock;
use axle::config::ServerConfig;
use axle::domain::SessionId;
use axle::http::admin::{GrantPoll, GrantPurpose};
use axle::http::{AppState, router};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::store::sqlite::SqliteStore;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use time::macros::datetime;
use tower::ServiceExt;

const SECRET: &str = "test-secret-0123456789";

struct App {
    state: AppState,
    router: Router,
}

async fn app() -> App {
    let opts: SqliteConnectOptions = "sqlite::memory:".parse().unwrap();
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .min_connections(1)
        .idle_timeout(None)
        .max_lifetime(None)
        .connect_with(opts.foreign_keys(true))
        .await
        .unwrap();
    let store = Arc::new(SqliteStore::from_pool(pool).await.unwrap());
    let clock = Arc::new(TestClock::new(datetime!(2026-11-29 9:00 UTC)));
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some(SECRET.into()),
        _ => None,
    })
    .unwrap();
    let state = AppState::new(store, clock, config);
    App {
        router: router(state.clone()),
        state,
    }
}

impl App {
    async fn post(&self, path: &str, body: Value, headers: &[(&str, &str)]) -> (StatusCode, Value) {
        let mut req = Request::post(path).header(header::CONTENT_TYPE, "application/json");
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let res = self
            .router
            .clone()
            .oneshot(req.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// A machine (its own token) with a session as `host`; the token's plaintext.
    async fn machine(&self, host: &str) -> (String, Resolved) {
        let (id, plaintext) = self.state.auth.create(host).await.unwrap();
        let r = IdentityService::resolve(
            &*self.state.store,
            &*self.state.clock,
            IdentityInput {
                project_key: Some("github.com/acme/web".into()),
                folder: None,
                host: host.into(),
                harness: "claude-code".into(),
                session: SessionId::new(),
                token: id,
            },
        )
        .await
        .unwrap();
        (plaintext, r)
    }
}

#[tokio::test]
async fn enroll_refuses_a_host_another_machine_uses_and_keeps_the_code() {
    let app = app().await;
    let (existing, _) = app.machine("Mac").await;
    let issued = app.state.enroll.issue_code("second mac").await.unwrap();

    let (status, body) = app
        .post(
            "/v1/enroll",
            json!({"code": issued.code, "host": "Mac"}),
            &[],
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "host_taken");
    let detail = body["detail"].as_str().unwrap();
    assert!(
        detail.contains("already uses the host name Mac"),
        "{detail}"
    );
    assert!(!detail.contains("second mac"), "names no token: {detail}");

    // The code was not burned: another name works.
    let (status, body) = app
        .post(
            "/v1/enroll",
            json!({"code": issued.code, "host": "MacMini"}),
            &[],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // The same machine logging in again (it presents its token) may keep its name.
    let again = app.state.enroll.issue_code("mac again").await.unwrap();
    let bearer = format!("Bearer {existing}");
    let (status, body) = app
        .post(
            "/v1/enroll",
            json!({"code": again.code, "host": "Mac"}),
            &[("authorization", &bearer)],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn device_login_start_refuses_a_taken_host() {
    let app = app().await;
    app.machine("Mac").await;
    let (status, body) = app
        .post("/v1/login/start", json!({"host": "Mac"}), &[])
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "host_taken");
    let (status, _) = app
        .post("/v1/login/start", json!({"host": "MacMini"}), &[])
        .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn admin_host_rename_is_owner_only_and_folds_the_machine() {
    let app = app().await;
    let (token, me) = app.machine("Mac").await;
    let (other_token, _) = app.machine("build-01").await;

    // An agent token is not the owner.
    let agent_bearer = format!("Bearer {token}");
    let (status, _) = app
        .post(
            "/v1/admin/host/rename",
            json!({"token": token, "host": "MacMini"}),
            &[("authorization", &agent_bearer)],
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // A host-rename grant renames, but cannot export.
    let grants = &app.state.admin_grants;
    let now = app.state.clock.now();
    let start = grants
        .start_for(GrantPurpose::HostRename, "Mac", None, now)
        .await
        .unwrap();
    let card = grants.lookup(&start.user_code, now).await.unwrap().unwrap();
    assert_eq!(card.purpose, GrantPurpose::HostRename);
    assert!(grants.decide(card.id, true, now).await.unwrap());
    let GrantPoll::Grant(grant) = grants.poll(&start.device_code, now).await.unwrap() else {
        panic!("no grant");
    };
    let bearer = format!("Bearer {grant}");
    let res = app
        .router
        .clone()
        .oneshot(
            Request::get("/v1/admin/info")
                .header("authorization", &bearer)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        res.status(),
        StatusCode::UNAUTHORIZED,
        "a rename grant exported"
    );

    // A name another machine uses is refused.
    let (status, body) = app
        .post(
            "/v1/admin/host/rename",
            json!({"token": token, "host": "build-01"}),
            &[("authorization", &bearer)],
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    let (status, body) = app
        .post(
            "/v1/admin/host/rename",
            json!({"token": token, "host": "MacMini"}),
            &[("authorization", &bearer)],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["host"], "MacMini");
    assert_eq!(body["agents"], 1);
    let agent = app
        .state
        .store
        .get_agent(me.agent.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(agent.host, "MacMini");

    // The admin secret works too; an unknown token is 404.
    let (status, _) = app
        .post(
            "/v1/admin/host/rename",
            json!({"token": "axl_nope", "host": "x"}),
            &[("x-axl-admin-secret", SECRET)],
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, body) = app
        .post(
            "/v1/admin/host/rename",
            json!({"token": other_token, "host": "build-02"}),
            &[("x-axl-admin-secret", SECRET)],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn admin_host_rename_reclaim_is_owner_only_and_releases_a_renamed_name() {
    let app = app().await;
    // A machine that reported "Mac" was renamed to "MBP"; the name stays reserved.
    let (old_token, _) = app.machine("Mac").await;
    let (status, body) = app
        .post(
            "/v1/admin/host/rename",
            json!({"token": old_token, "host": "MBP"}),
            &[("x-axl-admin-secret", SECRET)],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (token, me) = app.machine("Studio").await;

    // Without --reclaim: refused, naming the override.
    let (status, body) = app
        .post(
            "/v1/admin/host/rename",
            json!({"token": token, "host": "Mac"}),
            &[("x-axl-admin-secret", SECRET)],
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        body["detail"]
            .as_str()
            .unwrap()
            .contains("axl host rename Mac --reclaim"),
        "{body}"
    );

    // The reclaim needs the owner: no credential, or an agent token, is refused.
    let reclaim = json!({"token": token, "host": "Mac", "reclaim": true});
    let (status, _) = app
        .post("/v1/admin/host/rename", reclaim.clone(), &[])
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let agent_bearer = format!("Bearer {token}");
    let (status, _) = app
        .post(
            "/v1/admin/host/rename",
            reclaim.clone(),
            &[("authorization", &agent_bearer)],
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let agent = app
        .state
        .store
        .get_agent(me.agent.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(agent.host, "Studio", "renamed without the owner");

    // With the owner's approval (a host-rename grant), the name is released and taken.
    let grants = &app.state.admin_grants;
    let now = app.state.clock.now();
    let start = grants
        .start_for(GrantPurpose::HostRename, "Studio", None, now)
        .await
        .unwrap();
    let card = grants.lookup(&start.user_code, now).await.unwrap().unwrap();
    assert!(grants.decide(card.id, true, now).await.unwrap());
    let GrantPoll::Grant(grant) = grants.poll(&start.device_code, now).await.unwrap() else {
        panic!("no grant");
    };
    let bearer = format!("Bearer {grant}");
    let (status, body) = app
        .post(
            "/v1/admin/host/rename",
            reclaim,
            &[("authorization", &bearer)],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["host"], "Mac");
    assert_eq!(body["released"], 1);
    assert_eq!(body["released_to"], "MBP");
    assert_eq!(body["agents"], 1);
    let agent = app
        .state
        .store
        .get_agent(me.agent.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(agent.host, "Mac");

    // A name another machine actively uses is still refused with --reclaim.
    let (_, _) = app.machine("build-01").await;
    let (status, body) = app
        .post(
            "/v1/admin/host/rename",
            json!({"token": token, "host": "build-01", "reclaim": true}),
            &[("x-axl-admin-secret", SECRET)],
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "host_taken");
}

#[tokio::test]
async fn admin_host_rename_reclaim_refused_when_a_project_would_be_cut_off() {
    let app = app().await;
    let folder = "0123456789abcdef";
    let session = |token: axle::domain::TokenId, key: &str, host: &str| {
        let state = app.state.clone();
        let (key, host) = (key.to_string(), host.to_string());
        async move {
            IdentityService::resolve(
                &*state.store,
                &*state.clock,
                IdentityInput {
                    project_key: Some(key),
                    folder: Some(folder.into()),
                    host,
                    harness: "claude-code".into(),
                    session: SessionId::new(),
                    token,
                },
            )
            .await
            .unwrap()
        }
    };
    // A revoked "MBP" left a project at this path; "Mac" (same path) is renamed to "MBP".
    let (gone, _) = app.state.auth.create("old-mbp").await.unwrap();
    session(gone, "local/MBP/web", "MBP").await;
    app.state
        .store
        .revoke_token(gone, app.state.clock.now())
        .await
        .unwrap();
    let (mac, _) = app.state.auth.create("mac").await.unwrap();
    session(mac, "local/Mac/web", "Mac").await;
    app.state.hosts.rename(mac, "MBP").await.unwrap();
    let (third, _) = app.machine("Studio").await;

    let (status, body) = app
        .post(
            "/v1/admin/host/rename",
            json!({"token": third, "host": "Mac", "reclaim": true}),
            &[("x-axl-admin-secret", SECRET)],
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "reclaim_refused");
    let detail = body["detail"].as_str().unwrap();
    assert!(
        detail.contains("machine mac") && detail.contains("project local/Mac/web"),
        "{detail}"
    );
}

#[tokio::test]
async fn logging_in_again_on_the_same_machine_never_clashes_with_itself() {
    let app = app().await;
    let mut current: Option<String> = None;
    for round in 0..3 {
        let issued = app.state.enroll.issue_code("mac").await.unwrap();
        let bearer = current.as_ref().map(|t| format!("Bearer {t}"));
        let headers: Vec<(&str, &str)> = bearer
            .as_deref()
            .map(|b| vec![("authorization", b)])
            .unwrap_or_default();
        let (status, body) = app
            .post(
                "/v1/enroll",
                json!({"code": issued.code, "host": "Mac"}),
                &headers,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "round {round}: {body}");
        let token = body["token"].as_str().unwrap().to_string();
        // Its bridges use the new token, while sessions of the old ones are still recent.
        let id = app
            .state
            .auth
            .verify(&token, app.state.clock.now())
            .await
            .unwrap()
            .unwrap();
        IdentityService::resolve(
            &*app.state.store,
            &*app.state.clock,
            IdentityInput {
                project_key: Some("github.com/acme/web".into()),
                folder: None,
                host: "Mac".into(),
                harness: "claude-code".into(),
                session: SessionId::new(),
                token: id,
            },
        )
        .await
        .unwrap();
        current = Some(token);
    }
    // One machine, so no same-host warning on the Tokens page.
    let machines = app.state.hosts.machines().await.unwrap();
    assert!(
        machines.values().all(|m| m.clashes.is_empty()),
        "{machines:?}"
    );
    // Another machine (no token to present) is still refused.
    let issued = app.state.enroll.issue_code("other").await.unwrap();
    let (status, _) = app
        .post(
            "/v1/enroll",
            json!({"code": issued.code, "host": "Mac"}),
            &[],
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
}
