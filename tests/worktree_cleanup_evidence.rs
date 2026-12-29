//! `GET /v1/worktree/evidence`: only the asking repository's project, only to a machine or
//! session in it, and only the tasks the request names.

use crate::common;

use std::future::IntoFuture;
use std::sync::Arc;

use axle::clock::SystemClock;
use axle::config::ServerConfig;
use axle::domain::{PrState, SessionId, TaskId};
use axle::http::{AppState, router};
use axle::service::identity::IdentityService;
use axle::service::tasks::{Caller, NewTask, WorkspaceInput};
use serde_json::{Value, json};

const APP: &str = "github.com/acme/app";
const OTHER: &str = "github.com/acme/other";

async fn live() -> (AppState, String, common::TempDb) {
    let (store, db) = common::sqlite_store().await;
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        _ => None,
    })
    .unwrap();
    let state = AppState::new(store, Arc::new(SystemClock), config);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, router(state.clone())).into_future());
    (state, server, db)
}

async fn register(server: &str, token: &str, project: &str) -> SessionId {
    let session = SessionId::new();
    let res = reqwest::Client::new()
        .post(format!("{server}/v1/register"))
        .bearer_auth(token)
        .json(&json!({"session_id": session, "host": "mac", "harness": "claude-code", "project_key": project}))
        .send()
        .await
        .unwrap();
    assert!(res.status().is_success());
    session
}

/// A task in `project` held by `session`, with a workspace and a merged PR on `branch`.
async fn task(state: &AppState, session: SessionId, project: &str, branch: &str, n: i64) -> TaskId {
    let p = state
        .store
        .get_project_by_key(project)
        .await
        .unwrap()
        .unwrap();
    let t = state
        .tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: p.id,
                title: format!("work {n}"),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let me = IdentityService::load(&*state.store, session)
        .await
        .unwrap()
        .unwrap();
    state.tasks.claim(&me, t.id).await.unwrap();
    let ws = WorkspaceInput::new(&format!("/w/{n}"), Some(branch)).unwrap();
    state.tasks.set_workspace(&me, t.id, &ws).await.unwrap();
    let repo = project.strip_prefix("github.com/").unwrap();
    state
        .delivery
        .link_pr(
            Caller::Human,
            t.id,
            &format!("https://github.com/{repo}/pull/{n}"),
        )
        .await
        .unwrap();
    state
        .store
        .update_pr_snapshot(
            &axle::store::PrSnapshot {
                repo: repo.into(),
                number: n,
                state: PrState::Merged,
                title: "x".into(),
                head_ref: branch.into(),
                head_sha: format!("{n:040}"),
                base_ref: "main".into(),
                default_branch: Some("main".into()),
                merged_at: Some(state.clock.now()),
                merge_commit_sha: None,
                mergeable: None,
                opened_at: None,
            },
            state.clock.now(),
        )
        .await
        .unwrap();
    t.id
}

async fn evidence(
    server: &str,
    token: &str,
    query: &[(&str, &str)],
    session: Option<SessionId>,
) -> (u16, Value) {
    let mut url = url::Url::parse(&format!("{server}/v1/worktree/evidence")).unwrap();
    url.query_pairs_mut().extend_pairs(query);
    let mut req = reqwest::Client::new().get(url).bearer_auth(token);
    if let Some(s) = session {
        req = req.header("X-Axl-Session", s.to_string());
    }
    let res = req.send().await.unwrap();
    let status = res.status().as_u16();
    (status, res.json().await.unwrap_or(Value::Null))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_cleanup_evidence_is_scoped_to_the_asking_project() {
    let (state, server, _db) = live().await;
    let mine = state.auth.create("mine").await.unwrap().1;
    let theirs = state.auth.create("theirs").await.unwrap().1;
    let s_app = register(&server, &mine, APP).await;
    let s_other = register(&server, &theirs, OTHER).await;
    let a = task(&state, s_app, APP, "feat/x", 1).await;
    let b = task(&state, s_app, APP, "feat/x", 2).await;
    let o = task(&state, s_other, OTHER, "feat/x", 3).await;
    let ids = [a, b, o].map(axle::domain::short_id);

    let q = [
        ("host", "mac"),
        ("project_key", APP),
        ("short_id", ids[0].as_str()),
        ("short_id", ids[2].as_str()),
        ("short_id", "axl-00000000"),
        ("branch", "feat/x"),
    ];
    let (status, body) = evidence(&server, &mine, &q, None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["project"], APP);
    assert_eq!(body["repository"], "acme/app");
    let mut got: Vec<&str> = body["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["short_id"].as_str().unwrap())
        .collect();
    got.sort();
    let mut want = vec![ids[0].as_str(), ids[1].as_str()];
    want.sort();
    // The other project's task never shows, even named by short id or sharing the branch; both
    // of this project's tasks on the branch do, so cleanup sees the ambiguity.
    assert_eq!(got, want, "{body}");
    let t = body["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["short_id"] == ids[0])
        .unwrap();
    assert_eq!(t["status"], "claimed");
    assert_eq!(t["lease_live"], true);
    assert_eq!(
        t["workspace"],
        json!({"host": "mac", "path": "/w/1", "branch": "feat/x"})
    );
    assert_eq!(t["prs"][0]["repository"], "acme/app");
    assert_eq!(t["prs"][0]["branch"], "feat/x");
    assert_eq!(t["prs"][0]["head_sha"], format!("{:040}", 1));
    assert_eq!(t["prs"][0]["merged"], true);
    assert!(t.get("title").is_none(), "only what cleanup needs: {t}");

    // A machine with no session in the other project is refused it.
    let q_other = [
        ("host", "mac"),
        ("project_key", OTHER),
        ("branch", "feat/x"),
    ];
    let (status, _) = evidence(&server, &mine, &q_other, None).await;
    assert_eq!(status, 403);
    // So is a session of another project, even with its own token.
    let (status, _) = evidence(&server, &mine, &q_other, Some(s_app)).await;
    assert_eq!(status, 403);
    let (status, _) = evidence(&server, &theirs, &q, Some(s_other)).await;
    assert_eq!(status, 403);
    // A session of this project reads it.
    let (status, body) = evidence(&server, &mine, &q, Some(s_app)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["tasks"].as_array().unwrap().len(), 2);
    // A workspace path on this host finds its task without a short id or branch.
    let q_path = [("host", "mac"), ("project_key", APP), ("path", "/w/2")];
    let (status, body) = evidence(&server, &mine, &q_path, None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["tasks"][0]["short_id"], ids[1], "{body}");
    assert_eq!(body["tasks"].as_array().unwrap().len(), 1);
    let q_path = [("host", "mac"), ("project_key", APP), ("path", "/w/3")];
    let (_, body) = evidence(&server, &mine, &q_path, None).await;
    assert_eq!(body["tasks"], json!([]), "the other project's workspace");
    // An unknown repository: no project, no tasks (cleanup keeps everything).
    let q_none = [
        ("host", "mac"),
        ("project_key", "github.com/acme/none"),
        ("branch", "feat/x"),
    ];
    let (status, body) = evidence(&server, &mine, &q_none, None).await;
    assert_eq!(status, 200);
    assert_eq!(
        body,
        json!({"project": null, "repository": null, "tasks": []})
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_cleanup_evidence_returns_a_workspace_only_claim_on_a_listed_branch() {
    let (state, server, _db) = live().await;
    let mine = state.auth.create("mine").await.unwrap().1;
    let s_app = register(&server, &mine, APP).await;
    let p = state.store.get_project_by_key(APP).await.unwrap().unwrap();
    let me = IdentityService::load(&*state.store, s_app)
        .await
        .unwrap()
        .unwrap();
    // A task recording branch `solo` at another path on this host, with no PR.
    let t = state
        .tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: p.id,
                title: "elsewhere".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    state.tasks.claim(&me, t.id).await.unwrap();
    let ws = WorkspaceInput::new("/w/other", Some("solo")).unwrap();
    state.tasks.set_workspace(&me, t.id, &ws).await.unwrap();

    let q = [
        ("host", "mac"),
        ("project_key", APP),
        ("path", "/w/mine"),
        ("branch", "solo"),
    ];
    let (status, body) = evidence(&server, &mine, &q, None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["tasks"].as_array().unwrap().len(), 1, "{body}");
    assert_eq!(body["tasks"][0]["short_id"], axle::domain::short_id(t.id));
    assert_eq!(
        body["tasks"][0]["workspace"],
        json!({"host": "mac", "path": "/w/other", "branch": "solo"})
    );
    // On another host the same branch is another machine's checkout: not returned.
    let q = [("host", "linux"), ("project_key", APP), ("branch", "solo")];
    let (_, body) = evidence(&server, &mine, &q, None).await;
    assert_eq!(body["tasks"], json!([]), "{body}");
}
