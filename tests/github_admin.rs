//! The owner's GitHub credential routes (`/v1/admin/github*`) on an in-process server, with
//! GitHub stubbed: owner auth, storing and checking a token, storing an App, revoking, and
//! no secret in any answer.

use crate::common;

use std::sync::Arc;

use axle::clock::SystemClock;
use axle::config::ServerConfig;
use axle::domain::ProjectDelivery;
use axle::http::AppState;
use axle::http::admin::{GrantPoll, GrantPurpose};
use axle::store::Store;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use common::app_key::test_pem;
use common::github_stub::{GithubStub, StubResponse};
use serde_json::{Value, json};

const SECRET: &str = "test-secret-0123456789";

struct Server {
    state: AppState,
    base: String,
    stub: GithubStub,
    http: reqwest::Client,
    _file: common::TempDb,
}

async fn server_with(extra: &[(&'static str, String)], key: bool) -> Server {
    let (store, file) = common::sqlite_store().await;
    let stub = GithubStub::start().await;
    let url = stub.url.clone();
    let extra = extra.to_vec();
    let config = ServerConfig::from_lookup(move |k| {
        if let Some((_, v)) = extra.iter().find(|(name, _)| *name == k) {
            return Some(v.clone());
        }
        match k {
            "DATABASE_URL" => Some("sqlite::memory:".into()),
            "AXL_ADMIN_SECRET" => Some(SECRET.into()),
            "AXL_GITHUB_API_URL" => Some(url.clone()),
            "AXL_SECRET_KEY" if key => Some(STANDARD.encode([7u8; 32])),
            _ => None,
        }
    })
    .unwrap();
    let p = store
        .upsert_project(
            "github.com/acme/web",
            "acme/web",
            time::OffsetDateTime::now_utc(),
        )
        .await
        .unwrap();
    store
        .set_project_delivery(
            &ProjectDelivery::defaults(&p, time::OffsetDateTime::now_utc()),
            None,
            None,
        )
        .await
        .unwrap();
    let state = AppState::new(store as Arc<dyn Store>, Arc::new(SystemClock), config);
    if let Some(r) = &state.credentials {
        r.set_binding(axle::delivery::github::resolver::Binding::Auto);
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axle::http::serve(
        listener,
        state.clone(),
        std::future::pending(),
    ));
    Server {
        state,
        base,
        stub,
        http: reqwest::Client::new(),
        _file: file,
    }
}

async fn server() -> Server {
    server_with(&[], true).await
}

/// An approved owner grant for `purpose`.
async fn grant(state: &AppState, purpose: GrantPurpose) -> String {
    let now = time::OffsetDateTime::now_utc();
    let start = state
        .admin_grants
        .start_for(purpose, "mac", None, now)
        .await
        .unwrap();
    let card = state
        .admin_grants
        .lookup(&start.user_code, now)
        .await
        .unwrap()
        .unwrap();
    assert!(state.admin_grants.decide(card.id, true, now).await.unwrap());
    match state
        .admin_grants
        .poll(&start.device_code, now)
        .await
        .unwrap()
    {
        GrantPoll::Grant(g) => g,
        other => panic!("{other:?}"),
    }
}

enum Auth<'a> {
    None,
    Secret,
    Bearer(&'a str),
}

impl Server {
    async fn call(
        &self,
        method: &str,
        path: &str,
        auth: Auth<'_>,
        body: Option<Value>,
    ) -> (u16, Value) {
        let url = format!("{}{path}", self.base);
        let mut req = match method {
            "POST" => self.http.post(&url),
            "DELETE" => self.http.delete(&url),
            _ => self.http.get(&url),
        };
        req = match auth {
            Auth::None => req,
            Auth::Secret => req.header("x-axl-admin-secret", SECRET),
            Auth::Bearer(t) => req.bearer_auth(t),
        };
        if let Some(b) = body {
            req = req.json(&b);
        }
        let res = req.send().await.unwrap();
        let status = res.status().as_u16();
        let text = res.text().await.unwrap();
        (
            status,
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
        )
    }

    async fn owner(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        self.call(method, path, Auth::Secret, body).await
    }

    /// `GET /user` and every read probe of `acme/web` answer 200; checks are refused.
    fn github_ok(&self) {
        self.stub.on(
            "GET",
            "/user",
            vec![StubResponse::ok(json!({ "login": "mario" }))],
        );
        self.stub.get(
            "/repos/acme/web",
            vec![StubResponse::ok(json!({ "default_branch": "main" }))],
        );
        for p in [
            "pulls?per_page=1",
            "commits?per_page=1",
            "commits/main/status",
        ] {
            self.stub.get(
                &format!("/repos/acme/web/{p}"),
                vec![StubResponse::ok(json!([]))],
            );
        }
        self.stub.get(
            "/repos/acme/web/deployments?per_page=1",
            vec![
                StubResponse::json(403, json!({}))
                    .header("x-accepted-github-permissions", "deployments=read"),
            ],
        );
    }
}

#[tokio::test]
async fn routes_need_owner() {
    let s = server().await;
    let (status, _) = s.call("GET", "/v1/admin/github", Auth::None, None).await;
    assert_eq!(status, 401);
    let (_, agent) = s.state.auth.create("agent").await.unwrap();
    let (status, _) = s
        .call("GET", "/v1/admin/github", Auth::Bearer(&agent), None)
        .await;
    assert_eq!(status, 403);
    let backup = grant(&s.state, GrantPurpose::Backup).await;
    let (status, _) = s
        .call("GET", "/v1/admin/github", Auth::Bearer(&backup), None)
        .await;
    assert_eq!(
        status, 401,
        "a backup grant does not open the GitHub routes"
    );
    let github = grant(&s.state, GrantPurpose::Github).await;
    let (status, body) = s
        .call("GET", "/v1/admin/github", Auth::Bearer(&github), None)
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["web_url"], s.stub.url.as_str());
    assert_eq!(body["secret_key"], true);
    // A github grant opens nothing else.
    let (status, _) = s
        .call("GET", "/v1/admin/info", Auth::Bearer(&github), None)
        .await;
    assert_eq!(status, 401);
    let effects = grant(&s.state, GrantPurpose::Effects).await;
    let (status, body) = s
        .call("GET", "/v1/admin/effects", Auth::Bearer(&effects), None)
        .await;
    assert_eq!(status, 200, "{body}");
    assert!(body["effects"].is_array());
    let (status, _) = s
        .call("GET", "/v1/admin/info", Auth::Bearer(&effects), None)
        .await;
    assert_eq!(
        status, 401,
        "effects grant cannot export or inspect server info"
    );
}

#[tokio::test]
async fn effects_grant_can_retry_dead_effect_and_records_audit() {
    let s = server().await;
    let now = s.state.clock.now();
    let effect = axle::store::NewQueuedEffect {
        id: uuid::Uuid::now_v7(),
        kind: "test.effect".into(),
        effect_key: "test:retry".into(),
        payload_ref: "test:payload".into(),
        max_attempts: 1,
        next_attempt_at: now,
        created_at: now,
    };
    s.state.store.enqueue_effect(&effect).await.unwrap();
    let claimed = s
        .state
        .store
        .claim_effects(axle::store::EffectClaim {
            now,
            lease: time::Duration::seconds(10),
            limit: 1,
        })
        .await
        .unwrap()
        .pop()
        .unwrap();
    s.state
        .store
        .settle_effect(&axle::store::EffectSettlement {
            id: claimed.id,
            lease_token: claimed.lease_token.unwrap(),
            now: now + time::Duration::seconds(1),
            next_attempt_at: Some(now + time::Duration::seconds(1)),
            error_class: Some("temporary".into()),
        })
        .await
        .unwrap();

    let grant = grant(&s.state, GrantPurpose::Effects).await;
    let (status, body) = s
        .call(
            "POST",
            &format!("/v1/admin/effects/{}/retry", effect.id),
            Auth::Bearer(&grant),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["requeued"], true);
    let rows = s
        .state
        .store
        .list_stuck_effects(axle::store::StuckEffectsQuery {
            now: now + time::Duration::seconds(1),
            limit: 10,
        })
        .await
        .unwrap();
    assert!(
        rows.iter()
            .any(|row| row.id == effect.id && row.state == "pending")
    );
}

#[tokio::test]
async fn effects_list_reports_retry_eligibility() {
    let s = server().await;
    let now = s.state.clock.now();
    let effect = axle::store::NewQueuedEffect {
        id: uuid::Uuid::now_v7(),
        kind: "engine_send".into(),
        effect_key: "manual:k1".into(),
        payload_ref: "engine-send:manual:k1".into(),
        max_attempts: 1,
        next_attempt_at: now,
        created_at: now,
    };
    s.state.store.enqueue_effect(&effect).await.unwrap();
    let claimed = s
        .state
        .store
        .claim_effects(axle::store::EffectClaim {
            now,
            lease: time::Duration::seconds(10),
            limit: 1,
        })
        .await
        .unwrap()
        .pop()
        .unwrap();
    s.state
        .store
        .settle_effect(&axle::store::EffectSettlement {
            id: claimed.id,
            lease_token: claimed.lease_token.unwrap(),
            now: now + time::Duration::seconds(1),
            next_attempt_at: Some(now + time::Duration::seconds(1)),
            error_class: Some("temporary".into()),
        })
        .await
        .unwrap();

    let grant = grant(&s.state, GrantPurpose::Effects).await;
    let (status, body) = s
        .call("GET", "/v1/admin/effects", Auth::Bearer(&grant), None)
        .await;
    assert_eq!(status, 200, "{body}");
    let row = body["effects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == effect.id.to_string())
        .expect("dead manual send listed");
    assert_eq!(row["state"], "dead", "{row}");
    assert_eq!(row["retryable"], false, "{row}");
    assert_eq!(
        row["retry_refusal"],
        "one-shot manual send: press the action again instead"
    );
    let (status, body) = s
        .call(
            "POST",
            &format!("/v1/admin/effects/{}/retry", effect.id),
            Auth::Bearer(&grant),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, 409, "{body}");
}

#[tokio::test]
async fn store_token_checks_and_stores() {
    let s = server().await;
    s.github_ok();
    let (status, body) = s
        .owner(
            "POST",
            "/v1/admin/github/tokens",
            Some(json!({ "purpose": "read", "token": " ghp_tokenWXYZ " })),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["check"]["login"], "mario");
    assert_eq!(body["check"]["repos"][0]["repo"], "acme/web");
    assert_eq!(body["check"]["repos"][0]["missing"][0], "Deployments: read");
    assert_eq!(body["credential"]["last4"], "WXYZ");
    assert_eq!(body["credential"]["purpose"], "read");
    let (_, list) = s.owner("GET", "/v1/admin/github/credentials", None).await;
    assert_eq!(list["credentials"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn dry_run_stores_nothing() {
    let s = server().await;
    s.github_ok();
    let (status, body) = s
        .owner(
            "POST",
            "/v1/admin/github/tokens",
            Some(json!({ "purpose": "merge", "token": "ghp_x1234", "dry_run": true })),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["credential"], Value::Null);
    let (_, list) = s.owner("GET", "/v1/admin/github/credentials", None).await;
    assert!(list["credentials"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn store_without_key_is_409() {
    let s = server_with(&[], false).await;
    let (status, body) = s
        .owner(
            "POST",
            "/v1/admin/github/tokens",
            Some(json!({ "purpose": "read", "token": "ghp_x1234" })),
        )
        .await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"], "no_secret_key");
    assert!(body["detail"].as_str().unwrap().contains("AXL_SECRET_KEY"));
    assert!(s.stub.requests().is_empty(), "nothing sent to GitHub");
    let (status, info) = s.owner("GET", "/v1/admin/github", None).await;
    assert_eq!(status, 200);
    assert_eq!(info["secret_key"], false);
    // The CLI sizes its wait for a token check from the repos the check reads.
    assert_eq!(info["check_repos"], 1);
    // The status still lists the repos, each without a credential.
    let (status, st) = s.owner("GET", "/v1/admin/github/status", None).await;
    assert_eq!(status, 200, "{st}");
    assert_eq!(st["repos"][0]["repo"], "acme/web");
    assert_eq!(st["repos"][0]["read"]["source"], Value::Null);
}

#[tokio::test]
async fn bad_requests_are_400() {
    let s = server().await;
    let (status, body) = s
        .owner(
            "POST",
            "/v1/admin/github/tokens",
            Some(json!({ "purpose": "write", "token": "x" })),
        )
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (400, Some("invalid_purpose"))
    );
    let (status, _) = s
        .owner(
            "POST",
            "/v1/admin/github/tokens",
            Some(json!({ "purpose": "read", "token": "  " })),
        )
        .await;
    assert_eq!(status, 400);
    let (status, _) = s
        .owner(
            "POST",
            "/v1/admin/github/app",
            Some(json!({ "app_id": "1" })),
        )
        .await;
    assert_eq!(status, 400);
    let (status, _) = s
        .owner("DELETE", "/v1/admin/github/credentials/nope", None)
        .await;
    assert_eq!(status, 400);
}

#[tokio::test]
async fn rejected_token_is_422() {
    let s = server().await;
    s.stub.on("GET", "/user", vec![StubResponse::status(401)]);
    let (status, body) = s
        .owner(
            "POST",
            "/v1/admin/github/tokens",
            Some(json!({ "purpose": "read", "token": "ghp_bad1" })),
        )
        .await;
    assert_eq!(status, 422, "{body}");
    assert_eq!(body["error"], "invalid_credential");
}

#[tokio::test]
async fn store_app_then_status_shows_it() {
    let s = server().await;
    s.stub.on(
        "GET",
        "/app",
        vec![StubResponse::ok(json!({ "slug": "axle-acme" }))],
    );
    s.stub.on(
        "GET",
        "/app/installations?per_page=100&page=1",
        vec![StubResponse::ok(json!([{ "id": 7,
            "account": { "login": "acme", "type": "Organization" },
            "repository_selection": "all",
            "permissions": { "metadata": "read", "contents": "write", "pull_requests": "write",
                             "checks": "read", "statuses": "write", "deployments": "read" },
            "events": ["push"] }]))],
    );
    s.stub.on(
        "POST",
        "/app/installations/7/access_tokens",
        vec![StubResponse::json(
            201,
            json!({ "token": "ghs_7", "expires_at": "2099-01-01T00:00:00Z" }),
        )],
    );
    s.stub.get(
        "/rate_limit",
        vec![StubResponse::ok(json!({ "resources": { "core": {
            "limit": 5000, "remaining": 4321, "reset": 1_796_810_400_i64 } } }))],
    );
    let (status, body) = s
        .owner(
            "POST",
            "/v1/admin/github/app",
            Some(
                json!({ "app_id": "123", "private_key": test_pem(), "webhook_secret": "whsec_x" }),
            ),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["credential"]["kind"], "app");
    assert_eq!(body["credential"]["account"], "axle-acme");
    assert_eq!(body["installations"], 1);
    assert_eq!(body["oauth_stored"], false, "no OAuth client was sent");
    let (status, st) = s.owner("GET", "/v1/admin/github/status", None).await;
    assert_eq!(status, 200, "{st}");
    assert_eq!(st["info"]["app"]["app_id"], "123");
    assert_eq!(st["info"]["app"]["from"], "stored");
    let web = &st["repos"][0];
    assert_eq!(web["read"]["source"], "app:installation/7");
    assert_eq!(web["write"]["source"], "app:installation/7");
    assert_eq!(web["rate_limit"]["remaining"], 4321);
    assert_eq!(web["webhook"], Value::Null);
}

#[tokio::test]
async fn store_app_keeps_its_oauth_client() {
    let s = server().await;
    s.github_ok();
    s.stub.on(
        "GET",
        "/app",
        vec![StubResponse::ok(json!({ "slug": "axle-acme" }))],
    );
    let (status, body) = s
        .owner(
            "POST",
            "/v1/admin/github/app",
            Some(json!({ "app_id": "123", "private_key": test_pem(),
                         "client_id": " Iv1.abc ", "client_secret": "cs_kept" })),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["oauth_stored"], true, "{body}");
    let app = s
        .state
        .credentials
        .as_ref()
        .unwrap()
        .app()
        .await
        .unwrap()
        .unwrap();
    let oauth = app.oauth().expect("stored with the App");
    assert_eq!(oauth.client_id, "Iv1.abc");

    // Half a client is not kept, and the answer says so.
    let (status, body) = s
        .owner(
            "POST",
            "/v1/admin/github/app",
            Some(json!({ "app_id": "123", "private_key": test_pem(),
                         "client_id": "Iv1.abc", "client_secret": "  " })),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["oauth_stored"], false, "{body}");
}

#[tokio::test]
async fn revoke_twice_is_404() {
    let s = server().await;
    s.github_ok();
    let (_, body) = s
        .owner(
            "POST",
            "/v1/admin/github/tokens",
            Some(json!({ "purpose": "read", "token": "ghp_abcd1234" })),
        )
        .await;
    let id = body["credential"]["id"].as_str().unwrap().to_string();
    let path = format!("/v1/admin/github/credentials/{id}");
    let (status, body) = s.owner("DELETE", &path, None).await;
    assert_eq!((status, body["revoked"].clone()), (200, json!(true)));
    let (status, _) = s.owner("DELETE", &path, None).await;
    assert_eq!(status, 404);
}

#[tokio::test]
async fn admin_answers_never_hold_secrets() {
    let s = server().await;
    s.github_ok();
    s.stub.on(
        "GET",
        "/app",
        vec![StubResponse::ok(json!({ "slug": "axle-acme" }))],
    );
    let pem = test_pem();
    let mut answers = Vec::new();
    answers.push(
        s.owner(
            "POST",
            "/v1/admin/github/tokens",
            Some(json!({ "purpose": "read", "token": "ghp_SUPERSECRETtoken" })),
        )
        .await
        .1,
    );
    answers.push(
        s.owner(
            "POST",
            "/v1/admin/github/app",
            Some(
                json!({ "app_id": "123", "private_key": pem, "webhook_secret": "whsec_HIDDEN",
                         "client_id": "Iv1.x", "client_secret": "cs_HIDDEN" }),
            ),
        )
        .await
        .1,
    );
    answers.push(s.owner("GET", "/v1/admin/github/credentials", None).await.1);
    answers.push(s.owner("GET", "/v1/admin/github/status", None).await.1);
    answers.push(s.owner("GET", "/v1/admin/github", None).await.1);
    let key_line = pem.lines().nth(1).unwrap().to_string();
    for (n, a) in answers.iter().enumerate() {
        let text = a.to_string();
        for (i, secret) in [
            "ghp_SUPERSECRETtoken",
            "SUPERSECRET",
            "whsec_HIDDEN",
            "cs_HIDDEN",
            &key_line,
            "sealed",
        ]
        .into_iter()
        .enumerate()
        {
            // Name the leak by position: the message never carries the secret itself.
            assert!(
                !text.contains(secret),
                "secret #{i} leaked into answer #{n}"
            );
        }
    }
}

#[tokio::test]
async fn first_credential_says_restart() {
    let s = server().await;
    s.github_ok();
    let (_, body) = s
        .owner(
            "POST",
            "/v1/admin/github/tokens",
            Some(json!({ "purpose": "read", "token": "ghp_abcd1234" })),
        )
        .await;
    assert_eq!(body["restart"], true, "{body}");

    let s = server_with(&[("AXL_GITHUB_TOKEN", "ghp_envread".to_string())], true).await;
    s.github_ok();
    let (_, body) = s
        .owner(
            "POST",
            "/v1/admin/github/tokens",
            Some(json!({ "purpose": "read", "token": "ghp_abcd1234" })),
        )
        .await;
    assert_eq!(body["restart"], false, "{body}");
    // The server started without a write provider: a merge token waits for a restart.
    let (_, body) = s
        .owner(
            "POST",
            "/v1/admin/github/tokens",
            Some(json!({ "purpose": "merge", "token": "ghp_abcd1234" })),
        )
        .await;
    assert_eq!(body["restart"], true, "{body}");
}
