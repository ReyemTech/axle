//! `/v1/admin/sources*`: owner-only, validate saves nothing, add maps project keys to ids and
//! queues the install decision, refresh reads again (an `auto` source under the poll's rules),
//! remove unsubscribes.

use crate::common;

use std::sync::Arc;

use axle::clock::SystemClock;
use axle::config::ServerConfig;
use axle::http::{AppState, router};
use axle::store::Store;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use common::github_stub::{GithubStub, StubResponse};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

const SECRET: &str = "test-secret-0123456789";
const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

struct App {
    store: Arc<dyn Store>,
    stub: GithubStub,
    router: axum::Router,
    _file: common::TempDb,
}

async fn app() -> App {
    let (store, file) = common::sqlite_store().await;
    let stub = GithubStub::start().await;
    let url = stub.url.clone();
    let config = ServerConfig::from_lookup(move |k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some(SECRET.into()),
        "AXL_GITHUB_API_URL" => Some(url.clone()),
        _ => None,
    })
    .unwrap();
    store
        .upsert_project(
            "github.com/acme/web",
            "acme/web",
            time::OffsetDateTime::now_utc(),
        )
        .await
        .unwrap();
    let state = AppState::new(store.clone(), Arc::new(SystemClock), config);
    App {
        store,
        stub,
        router: router(state),
        _file: file,
    }
}

impl App {
    async fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        owner: bool,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder()
            .method(method)
            .uri(path)
            .header(header::CONTENT_TYPE, "application/json");
        if owner {
            req = req.header("x-axl-admin-secret", SECRET);
        }
        let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
        let res = self
            .router
            .clone()
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }
}

#[tokio::test]
async fn only_the_owner_reaches_the_routes() {
    let a = app().await;
    let (status, _) = a.call("GET", "/v1/admin/sources", None, false).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn validate_reads_the_layout_and_saves_nothing() {
    let a = app().await;
    a.stub.skills_repo("acme/skills", A);
    let (status, v) = a
        .call(
            "POST",
            "/v1/admin/sources/validate",
            Some(json!({"repo": "acme/skills"})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["ref"], "main");
    assert_eq!(v["commit"], A);
    assert_eq!(v["skills"][0]["name"], "review");
    assert_eq!(v["requires_install_approval"], true);
    assert!(a.store.list_sources().await.unwrap().is_empty());

    let (status, v) = a
        .call(
            "POST",
            "/v1/admin/sources/validate",
            Some(json!({"repo": "not a repo"})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
}

#[tokio::test]
async fn add_refresh_and_remove_a_project_source() {
    let a = app().await;
    a.stub.skills_repo("acme/skills", A);
    let (status, v) = a
        .call(
            "POST",
            "/v1/admin/sources",
            Some(json!({"repo": "acme/skills", "mode": "install", "applies_to": ["github.com/nope/x"]})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{v}");

    let (status, v) = a
        .call(
            "POST",
            "/v1/admin/sources",
            Some(json!({"repo": "acme/skills", "mode": "install", "applies_to": ["github.com/acme/web"]})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["applies_to"], json!(["github.com/acme/web"]));
    assert_eq!(v["mode"], "install");
    assert_eq!(v["policy"], "review");
    assert_eq!(v["revision"], A);
    // `install` mode asks for the plugin's install (`serve` never would).
    assert_eq!(v["check"]["requires_install_approval"], true);
    // The store keeps the project's id; the hook needs the owner's install decision.
    let project = a
        .store
        .get_project_by_key("github.com/acme/web")
        .await
        .unwrap()
        .unwrap();
    let stored = a.store.list_sources().await.unwrap();
    assert_eq!(stored[0].applies_to, json!([project.id.to_string()]));
    let pending = a.store.open_pending_changes().await.unwrap();
    assert!(pending.iter().any(|c| c.kind == "source_install"));

    let (status, list) = a.call("GET", "/v1/admin/sources", None, true).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list.as_array().unwrap().len(), 1);

    // The branch moved. A `review` source is read again at its commit and reports the head.
    a.stub.get(
        "/repos/acme/skills/commits?per_page=1&sha=main",
        vec![StubResponse::ok(json!([{ "sha": B }]))],
    );
    a.stub.get(
        &format!("/repos/acme/skills/commits?per_page=1&sha={A}"),
        vec![StubResponse::ok(json!([{ "sha": A }]))],
    );
    a.stub.get(
        &format!("/repos/acme/skills/git/trees/{B}?recursive=1"),
        vec![StubResponse::ok(json!({"truncated": false, "tree": []}))],
    );
    let refresh = || {
        a.call(
            "POST",
            "/v1/admin/sources/refresh",
            Some(json!({"repo": "ACME/skills"})),
            true,
        )
    };
    let (status, v) = refresh().await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["revision"], A);
    assert_eq!(v["check"]["commit"], A);
    assert_eq!(v["check"]["newer_commit"], B);
    assert_eq!(v["ref"], "main");
    assert_eq!(v["mode"], "install");
    assert_eq!(a.store.list_sources().await.unwrap()[0].revision, A);

    // An `auto` source goes through the poll's rules: an untrusted owner (and install mode)
    // gets an update card, and the source stays at its commit.
    a.stub.get(
        &format!("/repos/acme/skills/compare/{A}...{B}?per_page=1"),
        vec![StubResponse::ok(json!({ "status": "ahead" }))],
    );
    let s = a.store.list_sources().await.unwrap().remove(0);
    a.store
        .put_source(&axle::store::AgentSourceWrite {
            id: s.id,
            repo: s.repo,
            path: s.path,
            reference: s.reference,
            revision: s.revision,
            policy: "auto".into(),
            mode: s.mode,
            applies_to: s.applies_to,
            audience: s.audience,
            live_commit: s.live_commit,
            seen_commit: s.seen_commit,
            origin: None,
            now: time::OffsetDateTime::now_utc(),
        })
        .await
        .unwrap();
    let (status, v) = refresh().await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["revision"], A);
    assert_eq!(v["check"]["update"], "review");
    assert_eq!(v["check"]["newer_commit"], B);
    let pending = a.store.open_pending_changes().await.unwrap();
    assert!(pending.iter().any(|c| c.kind == "source_update"));

    let (status, _) = a
        .call(
            "POST",
            "/v1/admin/sources/remove",
            Some(json!({"repo": "acme/skills"})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(a.store.list_sources().await.unwrap().is_empty());
    let (status, _) = a
        .call(
            "POST",
            "/v1/admin/sources/remove",
            Some(json!({"repo": "acme/skills"})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn refresh_of_a_gone_repository_succeeds_with_its_card() {
    let a = app().await; // Nothing scripted for acme/gone: every read is a 404.
    a.store
        .put_source(&axle::store::AgentSourceWrite {
            id: uuid::Uuid::now_v7(),
            repo: "acme/gone".into(),
            path: String::new(),
            reference: "main".into(),
            revision: A.into(),
            policy: "auto".into(),
            mode: "serve".into(),
            applies_to: json!("all"),
            audience: json!([]),
            live_commit: None,
            seen_commit: Some(A.into()),
            origin: None,
            now: time::OffsetDateTime::now_utc(),
        })
        .await
        .unwrap();
    let (status, v) = a
        .call(
            "POST",
            "/v1/admin/sources/refresh",
            Some(json!({"repo": "acme/gone"})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["policy"], "pin");
    assert_eq!(v["revision"], A);
    assert_eq!(v["check"]["update"], "gone");
    let pending = a.store.open_pending_changes().await.unwrap();
    assert!(
        pending
            .iter()
            .any(|c| c.kind == "source_update" && c.to_value.as_ref().unwrap()["kind"] == "gone")
    );
}

#[tokio::test]
async fn list_shows_config_file_sources_read_only() {
    let a = app().await;
    let now = time::OffsetDateTime::now_utc();
    a.store
        .put_source(&axle::store::AgentSourceWrite {
            id: uuid::Uuid::now_v7(),
            repo: "acme/skills".into(),
            path: String::new(),
            reference: "main".into(),
            revision: A.into(),
            policy: "review".into(),
            mode: "serve".into(),
            applies_to: json!("all"),
            audience: json!([]),
            live_commit: None,
            seen_commit: Some(A.into()),
            origin: None,
            now,
        })
        .await
        .unwrap();
    let project = a
        .store
        .get_project_by_key("github.com/acme/web")
        .await
        .unwrap()
        .unwrap();
    let text = format!("version = 1\n[[sources]]\nrepo = \"acme/tools\"\nrev = \"{B}\"\n");
    axle::service::config_files::apply(
        &*a.store,
        now,
        &axle::service::config_files::FetchedFile {
            project: Some(project.id),
            commit: "r1bbbbbbbb",
            blob_sha: "r1bbbbbbbb",
            text: &text,
            trusted: false,
            fence: None,
        },
    )
    .await
    .unwrap();
    for c in a.store.open_pending_changes().await.unwrap() {
        axle::service::config_files::decide(&*a.store, now, c.id, true, "owner")
            .await
            .unwrap();
    }

    let (status, list) = a.call("GET", "/v1/admin/sources", None, true).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let list = list.as_array().unwrap();
    assert_eq!(list.len(), 2, "{list:?}");
    assert_eq!(list[0]["repo"], "acme/skills");
    assert_eq!(list[0]["from"], Value::Null);
    assert_eq!(list[1]["repo"], "acme/tools");
    assert_eq!(list[1]["from"], ".axle/config.toml");
    assert_eq!(list[1]["policy"], "pin");
    assert_eq!(list[1]["revision"], B);
    assert_eq!(list[1]["id"], uuid::Uuid::nil().to_string());
    assert_eq!(list[1]["applies_to"], json!(["github.com/acme/web"]));

    // A repo only a file names is read-only here, not missing.
    for verb in ["remove", "refresh"] {
        let (status, v) = a
            .call(
                "POST",
                &format!("/v1/admin/sources/{verb}"),
                Some(json!({"repo": "acme/tools"})),
                true,
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{verb}: {v}");
        assert!(
            v["detail"].as_str().unwrap().contains(
                "acme/tools comes from .axle/config.toml: it is read-only here; change it in its file"
            ),
            "{v}"
        );
    }
}

#[tokio::test]
async fn list_shows_every_workspace_entry_and_where_an_added_source_shadows_it() {
    let a = app().await;
    let now = time::OffsetDateTime::now_utc();
    let web = a
        .store
        .get_project_by_key("github.com/acme/web")
        .await
        .unwrap()
        .unwrap();
    let add = |repo: &str, applies_to: Value| axle::store::AgentSourceWrite {
        id: uuid::Uuid::now_v7(),
        repo: repo.into(),
        path: String::new(),
        reference: "main".into(),
        revision: A.into(),
        policy: "review".into(),
        mode: "serve".into(),
        applies_to,
        audience: json!([]),
        live_commit: None,
        seen_commit: Some(A.into()),
        origin: None,
        now,
    };
    let only_web = json!([web.id.to_string()]);
    for s in [
        add("acme/everywhere", json!("all")),
        add("ACME/one", only_web.clone()),
        add("acme/two", only_web),
    ] {
        a.store.put_source(&s).await.unwrap();
    }
    let entry = |repo: &str, applies_to: &str| {
        format!("[[sources]]\nrepo = \"{repo}\"\nrev = \"{B}\"\napplies_to = {applies_to}\n")
    };
    let text = [
        "version = 1\n".to_string(),
        entry("acme/later", r#"["github.com/acme/later"]"#),
        entry("acme/everywhere", r#""all""#),
        entry("acme/one", r#"["github.com/acme/web"]"#),
        entry(
            "acme/two",
            r#"["github.com/acme/web", "github.com/acme/api"]"#,
        ),
    ]
    .concat();
    axle::service::config_files::apply(
        &*a.store,
        now,
        &axle::service::config_files::FetchedFile {
            project: None,
            commit: "w1bbbbbbbb",
            blob_sha: "w1bbbbbbbb",
            text: &text,
            trusted: true,
            fence: None,
        },
    )
    .await
    .unwrap();
    for c in a.store.open_pending_changes().await.unwrap() {
        axle::service::config_files::decide(&*a.store, now, c.id, true, "owner")
            .await
            .unwrap();
    }

    let (status, list) = a.call("GET", "/v1/admin/sources", None, true).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let files: Vec<&Value> = list
        .as_array()
        .unwrap()
        .iter()
        .filter(|v| !v["from"].is_null())
        .collect();
    let row = |repo: &str| {
        let rows: Vec<_> = files.iter().filter(|v| v["repo"] == repo).collect();
        assert_eq!(rows.len(), 1, "{repo}: {list}");
        *rows[0]
    };
    // An entry for a project not registered yet is listed once, as written.
    assert_eq!(
        row("acme/later")["applies_to"],
        json!(["github.com/acme/later"])
    );
    assert_eq!(row("acme/later")["shadowed_in"], Value::Null);
    assert_eq!(row("acme/everywhere")["shadowed_in"], "all");
    assert_eq!(row("acme/one")["shadowed_in"], "all");
    assert_eq!(
        row("acme/two")["shadowed_in"],
        json!(["github.com/acme/web"])
    );
    // A stored source is never shadowed.
    for v in list
        .as_array()
        .unwrap()
        .iter()
        .filter(|v| v["from"].is_null())
    {
        assert_eq!(v["shadowed_in"], Value::Null, "{v}");
    }
}
