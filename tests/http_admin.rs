//! The `axl move` admin routes: owner-only access (an agent token is refused), the owner
//! grant approved in the UI, export into import, and the refusals (non-empty target,
//! version or migration mismatch, a broken archive).

use std::sync::Arc;

use axle::clock::TestClock;
use axle::config::ServerConfig;
use axle::http::{AppState, router};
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
    let clock = Arc::new(TestClock::new(datetime!(2026-11-27 9:00 UTC)));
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

struct Reply {
    status: StatusCode,
    headers: header::HeaderMap,
    bytes: Vec<u8>,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.bytes).unwrap_or(Value::Null)
    }
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes).to_string()
    }
}

enum Auth<'a> {
    None,
    Secret(&'a str),
    Bearer(&'a str),
}

impl App {
    async fn send(&self, req: Request<Body>) -> Reply {
        let res = self.router.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let headers = res.headers().clone();
        let bytes = res.into_body().collect().await.unwrap().to_bytes().to_vec();
        Reply {
            status,
            headers,
            bytes,
        }
    }

    async fn call(&self, method: &str, path: &str, auth: Auth<'_>, body: Body) -> Reply {
        let mut req = Request::builder().method(method).uri(path);
        req = match auth {
            Auth::None => req,
            Auth::Secret(s) => req.header("x-axl-admin-secret", s),
            Auth::Bearer(t) => req.header(header::AUTHORIZATION, format!("Bearer {t}")),
        };
        self.send(req.body(body).unwrap()).await
    }

    async fn json_post(&self, path: &str, body: Value) -> Reply {
        self.send(
            Request::post(path)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
    }

    async fn export(&self) -> Vec<u8> {
        let r = self
            .call(
                "GET",
                "/v1/admin/export",
                Auth::Secret(SECRET),
                Body::empty(),
            )
            .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text());
        assert_eq!(r.headers[header::CONTENT_TYPE], "application/x-ndjson");
        assert_eq!(r.headers[header::CACHE_CONTROL], "no-store");
        r.bytes
    }

    async fn import(&self, archive: Vec<u8>) -> Reply {
        self.call(
            "POST",
            "/v1/admin/import",
            Auth::Secret(SECRET),
            Body::from(archive),
        )
        .await
    }

    async fn seed(&self) -> String {
        let (_, token) = self.state.auth.create("agent box").await.unwrap();
        self.state
            .store
            .upsert_project("github.com/acme/web", "Web", datetime!(2026-11-27 9:00 UTC))
            .await
            .unwrap();
        token
    }
}

#[tokio::test]
async fn admin_routes_refuse_agent_tokens_and_anonymous_callers() {
    let app = app().await;
    let token = app.seed().await;
    for (method, path) in [
        ("GET", "/v1/admin/info"),
        ("GET", "/v1/admin/export"),
        ("POST", "/v1/admin/import"),
    ] {
        let anon = app.call(method, path, Auth::None, Body::empty()).await;
        assert_eq!(anon.status, StatusCode::UNAUTHORIZED, "{path}");
        let agent = app
            .call(method, path, Auth::Bearer(&token), Body::empty())
            .await;
        assert_eq!(
            agent.status,
            StatusCode::FORBIDDEN,
            "{path}: {}",
            agent.text()
        );
        assert!(
            agent.json()["error"]
                .as_str()
                .unwrap()
                .contains("agent token")
        );
        let wrong = app
            .call(
                method,
                path,
                Auth::Secret("not-the-secret-0000"),
                Body::empty(),
            )
            .await;
        assert_eq!(wrong.status, StatusCode::UNAUTHORIZED, "{path}");
        let fake_grant = app
            .call(method, path, Auth::Bearer("axlo_deadbeef"), Body::empty())
            .await;
        assert_eq!(fake_grant.status, StatusCode::UNAUTHORIZED, "{path}");
    }
    let info = app
        .call("GET", "/v1/admin/info", Auth::Secret(SECRET), Body::empty())
        .await;
    assert_eq!(info.status, StatusCode::OK);
    let info = info.json();
    assert_eq!(info["axle_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(info["backend"], "sqlite");
    assert_eq!(info["counts"]["tokens"], 1);
    assert_eq!(info["counts"]["projects"], 1);
    assert_eq!(info["empty"], false);
    assert_eq!(info["blocking"], json!({ "projects": 1 }));
}

#[tokio::test]
async fn owner_grant_is_approved_in_the_ui_and_works_once() {
    let app = app().await;
    let start = app
        .json_post("/v1/admin/grant/start", json!({ "host": "mac" }))
        .await;
    assert_eq!(start.status, StatusCode::OK, "{}", start.text());
    let start = start.json();
    assert_eq!(start["verify_url"], "http://127.0.0.1:7420/ui/move-grant");
    let device = start["device_code"].as_str().unwrap().to_string();
    let user_code = start["user_code"].as_str().unwrap().to_string();

    let pending = app
        .json_post("/v1/admin/grant/poll", json!({ "device_code": device }))
        .await;
    assert_eq!(pending.json()["error"], "authorization_pending");

    // The owner signs in, types the code, sees the request, approves.
    let login = app
        .send(
            Request::post("/ui/login")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!("secret={SECRET}")))
                .unwrap(),
        )
        .await;
    let cookie = login.headers[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let page = app
        .send(
            Request::get("/ui/move-grant")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(page.status, StatusCode::OK);
    let body = page.text();
    let csrf = body
        .split("name=\"csrf-token\" content=\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .expect("csrf meta")
        .to_string();
    let form = |path: &str, body: String| {
        Request::post(path)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(header::COOKIE, &cookie)
            .body(Body::from(body))
            .unwrap()
    };
    let typed = user_code.to_lowercase().replace('-', "");
    let card = app
        .send(form(
            "/ui/move-grant/lookup",
            format!("csrf={csrf}&user_code={typed}"),
        ))
        .await;
    assert_eq!(card.status, StatusCode::OK, "{}", card.text());
    assert!(card.text().contains("Allow this move?"));
    assert!(card.text().contains("mac"));
    let id = card
        .text()
        .split("/ui/move-grant/")
        .nth(1)
        .and_then(|s| s.split('/').next())
        .unwrap()
        .to_string();
    let done = app
        .send(form(
            &format!("/ui/move-grant/{id}/approve"),
            format!("csrf={csrf}"),
        ))
        .await;
    assert!(done.text().contains("Approved."), "{}", done.text());

    let granted = app
        .json_post("/v1/admin/grant/poll", json!({ "device_code": device }))
        .await;
    assert_eq!(granted.status, StatusCode::OK);
    let grant = granted.json()["grant"].as_str().unwrap().to_string();
    assert!(grant.starts_with("axlo_"));
    // Handed out once.
    let again = app
        .json_post("/v1/admin/grant/poll", json!({ "device_code": device }))
        .await;
    assert_eq!(again.json()["error"], "expired");

    let info = app
        .call("GET", "/v1/admin/info", Auth::Bearer(&grant), Body::empty())
        .await;
    assert_eq!(info.status, StatusCode::OK, "{}", info.text());
    // The grant is not an agent token: /v1 and /mcp refuse it.
    let whoami = app
        .call("GET", "/v1/whoami", Auth::Bearer(&grant), Body::empty())
        .await;
    assert_eq!(whoami.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn denied_grant_is_reported() {
    let app = app().await;
    let now = app.state.clock.now();
    let start = app
        .state
        .admin_grants
        .start("mac", None, now)
        .await
        .unwrap();
    let card = app
        .state
        .admin_grants
        .lookup(&start.user_code, now)
        .await
        .unwrap()
        .unwrap();
    assert!(
        app.state
            .admin_grants
            .decide(card.id, false, now)
            .await
            .unwrap()
    );
    let r = app
        .json_post(
            "/v1/admin/grant/poll",
            json!({ "device_code": start.device_code }),
        )
        .await;
    assert_eq!(r.json()["error"], "denied");
}

#[tokio::test]
async fn export_imports_into_an_empty_server_and_not_twice() {
    let (src, dst) = (app().await, app().await);
    let token = src.seed().await;
    let archive = src.export().await;
    let text = String::from_utf8(archive.clone()).unwrap();
    let first: Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    assert_eq!(first["type"], "manifest");
    assert_eq!(first["format"], "axle-archive");
    assert_eq!(first["token_hashes_included"], true);
    assert_eq!(first["counts"]["projects"], 1);
    let last: Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
    assert_eq!(last, json!({ "type": "end", "rows": 2 }));

    let r = dst.import(archive.clone()).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(r.json()["imported"]["projects"], 1);
    assert_eq!(r.json()["imported"]["tokens"], 1);
    // The agent token works on the target: its hash moved.
    let whoami = dst
        .call("GET", "/v1/whoami", Auth::Bearer(&token), Body::empty())
        .await;
    assert_eq!(whoami.status, StatusCode::OK, "{}", whoami.text());

    let again = dst.import(archive).await;
    assert_eq!(again.status, StatusCode::CONFLICT);
    assert_eq!(again.json()["error"], "not_empty");
    assert!(
        again.json()["detail"]
            .as_str()
            .unwrap()
            .contains("1 projects"),
        "{}",
        again.text()
    );
}

/// `?merge=true` imports into a server that already holds data, `&dry_run=true` previews it
/// and writes nothing; info lists the mode so a client can tell an older server apart.
#[tokio::test]
async fn merge_imports_into_a_non_empty_server() {
    let (src, dst) = (app().await, app().await);
    let token = src.seed().await;
    dst.state
        .store
        .upsert_project("github.com/acme/web", "Web", datetime!(2026-11-27 9:00 UTC))
        .await
        .unwrap();
    dst.state
        .store
        .upsert_project("github.com/acme/api", "Api", datetime!(2026-11-27 9:00 UTC))
        .await
        .unwrap();
    let info = dst
        .call("GET", "/v1/admin/info", Auth::Secret(SECRET), Body::empty())
        .await
        .json();
    assert_eq!(info["import_modes"], json!(["fresh", "merge"]));
    let archive = src.export().await;

    let post = |query: &'static str, archive: Vec<u8>| {
        let dst = &dst;
        async move {
            dst.call(
                "POST",
                &format!("/v1/admin/import{query}"),
                Auth::Secret(SECRET),
                Body::from(archive),
            )
            .await
        }
    };
    for bad in ["?dry_run=true", "?merge=yes", "?merge=true&force=true"] {
        let r = post(bad, archive.clone()).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{bad}: {}", r.text());
    }
    let refused = post("", archive.clone()).await;
    assert_eq!(refused.json()["error"], "not_empty");
    assert!(
        refused.json()["detail"]
            .as_str()
            .unwrap()
            .contains("--merge"),
        "{}",
        refused.text()
    );

    let preview = post("?merge=true&dry_run=true", archive.clone()).await;
    assert_eq!(preview.status, StatusCode::OK, "{}", preview.text());
    let p = preview.json();
    assert_eq!(p["mode"], "merge");
    assert_eq!(p["dry_run"], true);
    assert_eq!(p["matched"]["projects"], 1);
    assert_eq!(p["imported"]["tokens"], 1);
    assert_eq!(p["notes"][0]["table"], "projects");
    assert_eq!(p["notes"][0]["key"], "github.com/acme/web");
    assert_eq!(p["notes"][0]["action"], "matched");
    let whoami = dst
        .call("GET", "/v1/whoami", Auth::Bearer(&token), Body::empty())
        .await;
    assert_eq!(
        whoami.status,
        StatusCode::UNAUTHORIZED,
        "a dry run wrote nothing"
    );

    let merged = post("?merge=true", archive).await;
    assert_eq!(merged.status, StatusCode::OK, "{}", merged.text());
    let m = merged.json();
    assert_eq!(m["dry_run"], false);
    assert_eq!(m["verified"], "before_commit");
    assert_eq!(m["manifest_counts"]["projects"], 1);
    assert_eq!(dst.state.store.list_projects().await.unwrap().len(), 2);
    let whoami = dst
        .call("GET", "/v1/whoami", Auth::Bearer(&token), Body::empty())
        .await;
    assert_eq!(whoami.status, StatusCode::OK, "{}", whoami.text());
}

fn edit_manifest(archive: &[u8], f: impl FnOnce(&mut Value)) -> Vec<u8> {
    let text = String::from_utf8(archive.to_vec()).unwrap();
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let mut manifest: Value = serde_json::from_str(&lines[0]).unwrap();
    f(&mut manifest);
    lines[0] = manifest.to_string();
    (lines.join("\n") + "\n").into_bytes()
}

#[tokio::test]
async fn version_and_migration_mismatches_are_refused() {
    let src = app().await;
    src.seed().await;
    let archive = src.export().await;

    let dst = app().await;
    let older = edit_manifest(&archive, |m| m["axle_version"] = json!("0.0.1"));
    let r = dst.import(older).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.text());
    assert_eq!(r.json()["error"], "version_mismatch");
    assert!(r.json()["detail"].as_str().unwrap().contains("0.0.1"));

    let fewer = edit_manifest(&archive, |m| {
        m["migrations"].as_array_mut().unwrap().pop();
    });
    let r = dst.import(fewer).await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    assert_eq!(r.json()["error"], "version_mismatch");
    assert!(r.json()["detail"].as_str().unwrap().contains("migrations"));

    let format = edit_manifest(&archive, |m| m["format_version"] = json!(99));
    assert_eq!(dst.import(format).await.status, StatusCode::CONFLICT);

    // Nothing was written by any of them.
    let info = dst
        .call("GET", "/v1/admin/info", Auth::Secret(SECRET), Body::empty())
        .await
        .json();
    assert_eq!(info["empty"], true);
    assert_eq!(info["counts"]["tokens"], 0);
}

#[tokio::test]
async fn broken_archives_are_refused_and_commit_nothing() {
    let src = app().await;
    src.seed().await;
    let archive = src.export().await;
    let dst = app().await;

    let garbage = dst.import(b"not json\n".to_vec()).await;
    assert_eq!(garbage.status, StatusCode::BAD_REQUEST);

    // Cut before the end line.
    let text = String::from_utf8(archive.clone()).unwrap();
    let cut: Vec<&str> = text.lines().collect();
    let truncated = (cut[..cut.len() - 1].join("\n") + "\n").into_bytes();
    let r = dst.import(truncated).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text());
    assert_eq!(r.json()["error"], "invalid_archive");
    assert!(r.json()["detail"].as_str().unwrap().contains("truncated"));

    // A manifest that counts more rows than arrive.
    let short = edit_manifest(&archive, |m| m["counts"]["projects"] = json!(5));
    let r = dst.import(short).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(r.json()["detail"].as_str().unwrap().contains("projects"));

    let info = dst
        .call("GET", "/v1/admin/info", Auth::Secret(SECRET), Body::empty())
        .await
        .json();
    assert_eq!(info["empty"], true);
    assert_eq!(info["counts"]["tokens"], 0);
}

#[tokio::test]
async fn github_grant_card_names_github() {
    let app = app().await;
    let start = app
        .json_post(
            "/v1/admin/grant/start",
            json!({ "host": "mac", "purpose": "github" }),
        )
        .await
        .json();
    let user_code = start["user_code"].as_str().unwrap().to_string();
    let login = app
        .send(
            Request::post("/ui/login")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!("secret={SECRET}")))
                .unwrap(),
        )
        .await;
    let cookie = login.headers[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let page = app
        .send(
            Request::get("/ui/move-grant")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    let csrf = page
        .text()
        .split("name=\"csrf-token\" content=\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .unwrap()
        .to_string();
    let card = app
        .send(
            Request::post("/ui/move-grant/lookup")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::COOKIE, &cookie)
                .body(Body::from(format!("csrf={csrf}&user_code={user_code}")))
                .unwrap(),
        )
        .await;
    assert_eq!(card.status, StatusCode::OK, "{}", card.text());
    assert!(
        card.text()
            .contains("Allow these GitHub credential changes?")
    );
    assert!(card.text().contains("<code>axl github</code>"));
}
