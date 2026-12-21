//! `/v1/fleet/*` over HTTP (plan §4): node enrollment, the token-kind matrix, claim, the
//! epoch guard, heartbeat cancels, git-token without an App, and the scheduler's pass
//! settling a lost run.

use std::sync::Arc;

use axle::clock::TestClock;
use axle::config::ServerConfig;
use axle::domain::{EnrollmentPurpose, SessionId, TaskStatus};
use axle::http::{AppState, router};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, NewTask};
use axle::store::sqlite::SqliteStore;
use axle::store::{RunOutcome, RunStatus};
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use time::Duration;
use time::macros::datetime;
use tower::ServiceExt;

struct App {
    state: AppState,
    clock: Arc<TestClock>,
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
    let clock = Arc::new(TestClock::new(datetime!(2026-12-21 12:00 UTC)));
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        _ => None,
    })
    .unwrap();
    let state = AppState::new(store, clock.clone(), config);
    App {
        router: router(state.clone()),
        clock,
        state,
    }
}

impl App {
    async fn call(
        &self,
        method: &str,
        path: &str,
        token: Option<&str>,
        epoch: Option<i64>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder()
            .method(method)
            .uri(path)
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(t) = token {
            req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        if let Some(e) = epoch {
            req = req.header("x-axl-run-epoch", e.to_string());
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

    /// An agent machine on `github.com/acme/web`: its token's plaintext and session.
    async fn agent(&self, host: &str) -> (String, Resolved) {
        let (id, plaintext) = self.state.auth.create(host).await.unwrap();
        (plaintext, self.session(host, id).await)
    }

    async fn session(&self, host: &str, token: axle::domain::TokenId) -> Resolved {
        IdentityService::resolve(
            &*self.state.store,
            &*self.state.clock,
            IdentityInput {
                project_key: Some("github.com/acme/web".into()),
                folder: None,
                host: host.into(),
                harness: "claude-code".into(),
                session: SessionId::new(),
                token,
            },
        )
        .await
        .unwrap()
    }

    /// Enrolls a node through `POST /v1/enroll` with a node code; its token.
    async fn node(&self, host: &str) -> String {
        let issued = self
            .state
            .enroll
            .issue_code_for("node", EnrollmentPurpose::Node)
            .await
            .unwrap();
        let (status, body) = self
            .call(
                "POST",
                "/v1/enroll",
                None,
                None,
                Some(json!({"code": issued.code, "host": host, "purpose": "node"})),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body["node_id"].is_string(), "{body}");
        body["token"].as_str().unwrap().to_string()
    }
}

fn harnesses() -> Value {
    json!([{ "name": "claude-code", "version": "2.1.351 (Claude Code)", "login": "ok" }])
}

#[tokio::test]
async fn node_and_run_tokens_reach_their_routes_only() {
    let app = app().await;
    let (agent, creator) = app.agent("mac").await;
    let node = app.node("macmini").await;

    // A node token is refused off the node routes; an agent token on them.
    let (status, body) = app.call("GET", "/v1/whoami", Some(&node), None, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "wrong_token_kind");
    let (status, _) = app
        .call("POST", "/mcp", Some(&node), None, Some(json!({})))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, body) = app
        .call(
            "POST",
            "/v1/fleet/claim",
            Some(&agent),
            None,
            Some(json!({"free": 1, "harnesses": harnesses()})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // Nothing queued: 204.
    let claim = json!({"free": 1, "harnesses": harnesses()});
    let (status, _) = app
        .call(
            "POST",
            "/v1/fleet/claim",
            Some(&node),
            None,
            Some(claim.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let task = app
        .state
        .tasks
        .create(
            Caller::Agent(&creator),
            NewTask {
                project_id: creator.project.as_ref().unwrap().id,
                title: "ship it".into(),
                requires_plan: Some(false),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    let svc = axle::http::fleet::service(&app.state);
    let queued = svc.request_run(task.id, None, "human").await.unwrap();
    assert_eq!(queued.harness, "claude-code");
    let other_task = app
        .state
        .tasks
        .create(
            Caller::Agent(&creator),
            NewTask {
                project_id: creator.project.as_ref().unwrap().id,
                title: "and this".into(),
                requires_plan: Some(false),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    let other = svc.request_run(other_task.id, None, "human").await.unwrap();

    // An old harness version is not offered.
    let (status, _) = app
        .call(
            "POST",
            "/v1/fleet/claim",
            Some(&node),
            None,
            Some(json!({"free": 1, "harnesses": [
                { "name": "claude-code", "version": "1.0.0", "login": "ok" }
            ]})),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, claimed) = app
        .call(
            "POST",
            "/v1/fleet/claim",
            Some(&node),
            None,
            Some(claim.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{claimed}");
    assert_eq!(claimed["run"], json!(queued.id.as_uuid()));
    assert_eq!(claimed["repo_url"], "https://github.com/acme/web.git");
    assert!(
        claimed["prompt"]
            .as_str()
            .unwrap()
            .contains(&task.id.to_string())
    );
    let run_token = claimed["token"].as_str().unwrap().to_string();
    let epoch = claimed["epoch"].as_i64().unwrap();
    let run_path = |id: &dyn std::fmt::Display, what: &str| format!("/v1/fleet/runs/{id}/{what}");

    // The run token acts as an agent, and on its own run only.
    let (status, _) = app
        .call("GET", "/v1/whoami", Some(&run_token), None, None)
        .await;
    assert_ne!(status, StatusCode::FORBIDDEN);
    let (status, _) = app
        .call(
            "POST",
            "/v1/fleet/claim",
            Some(&run_token),
            None,
            Some(claim.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let phase = json!({"phase": "preparing"});
    let (status, _) = app
        .call(
            "POST",
            &run_path(&other.id, "phase"),
            Some(&run_token),
            Some(epoch),
            Some(phase.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = app
        .call(
            "POST",
            &run_path(&queued.id, "phase"),
            Some(&node),
            Some(epoch),
            Some(phase.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = app
        .call(
            "POST",
            &run_path(&queued.id, "phase"),
            Some(&agent),
            Some(epoch),
            Some(phase.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // The epoch guard: another epoch is `run_lost`.
    let (status, body) = app
        .call(
            "POST",
            &run_path(&queued.id, "phase"),
            Some(&run_token),
            Some(epoch + 1),
            Some(phase.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "run_lost");
    let (status, _) = app
        .call(
            "POST",
            &run_path(&queued.id, "phase"),
            Some(&run_token),
            Some(epoch),
            Some(phase),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, body) = app
        .call(
            "POST",
            &run_path(&queued.id, "log"),
            Some(&run_token),
            Some(epoch),
            Some(json!({"chunks": [{"seq": 1, "stream": "stdout", "text": "hi"}]})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"accepted": 1, "capped": false}));

    // No App on this server: the node uses the machine's own credentials.
    let (status, body) = app
        .call(
            "POST",
            &run_path(&queued.id, "git-token"),
            Some(&run_token),
            Some(epoch),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "no_app");

    // A heartbeat that lists a run at another epoch is told to cancel it.
    let (status, body) = app
        .call(
            "POST",
            "/v1/fleet/heartbeat",
            Some(&node),
            None,
            Some(json!({
                "harnesses": harnesses(), "capacity": 1, "free": 0,
                "active": [{"run": queued.id.as_uuid(), "epoch": epoch + 5}]
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["cancel"], json!([queued.id.as_uuid()]));
    assert_eq!(body["drain"], false);

    // The harness's session binds the run; it claims the task, then the node goes quiet.
    let run_token_id = app
        .state
        .store
        .fleet_run(queued.id)
        .await
        .unwrap()
        .unwrap()
        .run_token_id
        .unwrap();
    let harness = app.session("macmini.f1", run_token_id).await;
    assert!(matches!(
        app.state.tasks.claim(&harness, task.id).await.unwrap(),
        axle::service::tasks::ClaimOutcome::Claimed(_)
    ));
    app.clock.advance(Duration::minutes(3));
    svc.pass(false).await.unwrap();
    let lost = app.state.store.fleet_run(queued.id).await.unwrap().unwrap();
    assert_eq!(lost.status, RunStatus::Lost);
    assert_eq!(lost.outcome, Some(RunOutcome::NoProgress));
    // Only `no_progress` gives the task back; the retry then holds the reservation.
    let task = app.state.store.get_task(task.id).await.unwrap().unwrap();
    assert_eq!(task.status, TaskStatus::Open);
    let live = app
        .state
        .store
        .fleet_runs(&axle::store::RunFilter {
            task: Some(task.id),
            live_only: true,
            unsettled: false,
            ended_only: false,
            limit: 5,
        })
        .await
        .unwrap();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].retry_of, Some(queued.id));
    // The lost run's token no longer authenticates.
    let (status, _) = app
        .call(
            "POST",
            &run_path(&queued.id, "finish"),
            Some(&run_token),
            Some(epoch),
            Some(json!({"exit_code": 0})),
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn local_projects_cannot_run_on_a_fleet() {
    let app = app().await;
    let (id, _) = app.state.auth.create("mac").await.unwrap();
    let local = IdentityService::resolve(
        &*app.state.store,
        &*app.state.clock,
        IdentityInput {
            project_key: Some("local/mac/scratch".into()),
            folder: Some("0123456789abcdef".into()),
            host: "mac".into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token: id,
        },
    )
    .await
    .unwrap();
    let task = app
        .state
        .tasks
        .create(
            Caller::Agent(&local),
            NewTask {
                project_id: local.project.as_ref().unwrap().id,
                title: "local".into(),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    let err = axle::http::fleet::service(&app.state)
        .request_run(task.id, None, "human")
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .starts_with("Local projects cannot run on a fleet"),
        "{err}"
    );
    let err = axle::http::fleet::service(&app.state)
        .request_run(task.id, Some("opencode"), "human")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Local projects"), "{err}");
}

#[tokio::test]
async fn settling_reads_the_outcome_from_the_task_and_only_no_progress_releases() {
    let app = app().await;
    let (_, creator) = app.agent("mac").await;
    let svc = axle::http::fleet::service(&app.state);
    let node = app.node("macmini").await;
    let mut claim = json!({"free": 1, "harnesses": harnesses()});
    let new_task = |title: &'static str| {
        let tasks = app.state.tasks.clone();
        let creator = creator.clone();
        async move {
            tasks
                .create(
                    Caller::Agent(&creator),
                    NewTask {
                        project_id: creator.project.as_ref().unwrap().id,
                        title: title.into(),
                        requires_plan: Some(false),
                        ..NewTask::default()
                    },
                )
                .await
                .unwrap()
        }
    };

    // A run whose harness blocked its task ends `blocked`; the task stays blocked.
    let blocked = new_task("blocked").await;
    let run = svc.request_run(blocked.id, None, "human").await.unwrap();
    let (status, claimed) = app
        .call(
            "POST",
            "/v1/fleet/claim",
            Some(&node),
            None,
            Some(claim.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let token_id = app
        .state
        .store
        .fleet_run(run.id)
        .await
        .unwrap()
        .unwrap()
        .run_token_id;
    let harness = app.session("macmini.f1", token_id.unwrap()).await;
    app.state.tasks.claim(&harness, blocked.id).await.unwrap();
    app.state
        .tasks
        .block(&harness, blocked.id, "needs the human")
        .await
        .unwrap();
    let path = format!("/v1/fleet/runs/{}/finish", run.id);
    let (status, _) = app
        .call(
            "POST",
            &path,
            Some(claimed["token"].as_str().unwrap()),
            claimed["epoch"].as_i64(),
            Some(json!({"exit_code": 0, "summary": "blocked on the human", "log_tail": "last words"})),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let ended = app.state.store.fleet_run(run.id).await.unwrap().unwrap();
    assert_eq!(ended.status, RunStatus::Finished);
    assert_eq!(ended.outcome, Some(RunOutcome::Blocked));
    assert_eq!(ended.log_tail.as_deref(), Some("last words"));
    let task = app.state.store.get_task(blocked.id).await.unwrap().unwrap();
    assert_eq!(task.status, TaskStatus::Blocked);

    // A run that never started its harness ends `no_progress` and leaves the task open.
    let idle = new_task("idle").await;
    let run = svc.request_run(idle.id, None, "human").await.unwrap();
    claim["free"] = json!(1);
    let (_, claimed) = app
        .call(
            "POST",
            "/v1/fleet/claim",
            Some(&node),
            None,
            Some(claim.clone()),
        )
        .await;
    let (status, _) = app
        .call(
            "POST",
            &format!("/v1/fleet/runs/{}/finish", run.id),
            Some(claimed["token"].as_str().unwrap()),
            claimed["epoch"].as_i64(),
            Some(json!({"exit_code": 1, "error": "clone failed"})),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let ended = app.state.store.fleet_run(run.id).await.unwrap().unwrap();
    assert_eq!(ended.status, RunStatus::Failed);
    assert_eq!(ended.outcome, Some(RunOutcome::NoProgress));
    assert_eq!(
        app.state
            .store
            .get_task(idle.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        TaskStatus::Open
    );
    // The scheduler's pass is idempotent: nothing is live, nothing changes.
    svc.pass(true).await.unwrap();
    svc.pass(true).await.unwrap();
    assert_eq!(
        app.state
            .store
            .fleet_run(run.id)
            .await
            .unwrap()
            .unwrap()
            .outcome,
        Some(RunOutcome::NoProgress)
    );
}

#[tokio::test]
async fn the_scheduler_settles_a_run_whose_settlement_was_cut_short() {
    let app = app().await;
    let (_, creator) = app.agent("mac").await;
    let svc = axle::http::fleet::service(&app.state);
    let node = app.node("macmini").await;
    let task = app
        .state
        .tasks
        .create(
            Caller::Agent(&creator),
            NewTask {
                project_id: creator.project.as_ref().unwrap().id,
                title: "cut short".into(),
                requires_plan: Some(false),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    let run = svc.request_run(task.id, None, "human").await.unwrap();
    let (status, claimed) = app
        .call(
            "POST",
            "/v1/fleet/claim",
            Some(&node),
            None,
            Some(json!({"free": 1, "harnesses": harnesses()})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let token_id = app
        .state
        .store
        .fleet_run(run.id)
        .await
        .unwrap()
        .unwrap()
        .run_token_id;
    let harness = app.session("macmini.f1", token_id.unwrap()).await;
    app.state.tasks.claim(&harness, task.id).await.unwrap();
    // The run ends, but the server stops before settling it.
    app.state
        .store
        .fleet_finish(
            run.id,
            claimed["epoch"].as_i64().unwrap(),
            &axle::store::RunFinish {
                exit_code: 0,
                summary: None,
                branch: None,
                head_sha: None,
                error: None,
                log_tail: None,
                auth_failed: false,
                now: app.state.clock.now(),
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        app.state
            .store
            .fleet_run(run.id)
            .await
            .unwrap()
            .unwrap()
            .outcome,
        None
    );
    svc.pass(false).await.unwrap();
    let settled = app.state.store.fleet_run(run.id).await.unwrap().unwrap();
    assert_eq!(settled.outcome, Some(RunOutcome::NoProgress));
    assert_eq!(
        app.state
            .store
            .get_task(task.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        TaskStatus::Open
    );
}
