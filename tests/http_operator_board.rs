//! The board and the Queue over the operator API (`docs/operator-api.md`, "Board and
//! Queue"): `GET /v1/operator/board`, `GET /v1/operator/queue` and
//! `POST /v1/operator/queue/rank`, with its role and its 409s.

use std::sync::Arc;

use axle::clock::TestClock;
use axle::config::ServerConfig;
use axle::domain::{OperatorRole, Priority, ProjectId, SessionId, TaskId};
use axle::http::{AppState, router};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::Completion;
use axle::service::tasks::{Caller, NewTask};
use axle::store::Store;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use time::Duration;
use time::macros::datetime;
use tower::ServiceExt;

struct App {
    state: AppState,
    clock: Arc<TestClock>,
    router: Router,
    project: ProjectId,
    agent: Resolved,
}

async fn app(store: Arc<dyn Store>) -> App {
    let clock = Arc::new(TestClock::new(datetime!(2027-01-02 12:00 UTC)));
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        _ => None,
    })
    .unwrap();
    let state = AppState::new(store, clock.clone(), config);
    let (token, _) = state.auth.create("mac").await.unwrap();
    let agent = IdentityService::resolve(
        &*state.store,
        &*clock,
        IdentityInput {
            project_key: Some("github.com/acme/web".into()),
            folder: None,
            host: "mac".into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token,
        },
    )
    .await
    .unwrap();
    App {
        router: router(state.clone()),
        clock,
        state,
        project: agent.agent.project_id.unwrap(),
        agent,
    }
}

impl App {
    async fn call(
        &self,
        method: &str,
        path: &str,
        token: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let req = Request::builder()
            .method(method)
            .uri(path)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
            .unwrap();
        let res = self.router.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// An operator token with `role`, through the device login.
    async fn operator(&self, role: OperatorRole) -> String {
        let req = |path: &str, body: Value| {
            Request::builder()
                .method("POST")
                .uri(path)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap()
        };
        let send = |r: Request<Body>| async {
            let res = self.router.clone().oneshot(r).await.unwrap();
            let bytes = res.into_body().collect().await.unwrap().to_bytes();
            serde_json::from_slice::<Value>(&bytes).unwrap()
        };
        let start = send(req(
            "/v1/login/start",
            json!({"host": "phone", "purpose": "operator"}),
        ))
        .await;
        let found = self
            .state
            .enroll
            .lookup_user_code(start["user_code"].as_str().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert!(
            self.state
                .enroll
                .decide_as(found.id, true, Some(role))
                .await
                .unwrap()
        );
        self.clock.advance(Duration::seconds(8));
        let body = send(req(
            "/v1/login/poll",
            json!({"device_code": start["device_code"], "purpose": "operator"}),
        ))
        .await;
        body["token"].as_str().unwrap().to_string()
    }

    async fn open(&self, title: &str, priority: Priority) -> TaskId {
        self.state
            .tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id: self.project,
                    title: title.into(),
                    requires_plan: Some(false),
                    priority: Some(priority),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap()
            .id
    }
}

fn titles(items: &Value, key: &str) -> Vec<String> {
    items
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i[key]["title"].as_str().unwrap().to_string())
        .collect()
}

store_matrix!(board_lists_columns_with_their_cards, |store| async move {
    let app = app(store).await;
    app.open("low one", Priority::Low).await;
    app.open("urgent one", Priority::Urgent).await;
    let viewer = app.operator(OperatorRole::Teammate).await;
    let (status, board) = app.call("GET", "/v1/operator/board", &viewer, None).await;
    assert_eq!(status, StatusCode::OK, "{board}");
    let columns: Vec<&str> = board["columns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["status"].as_str().unwrap())
        .collect();
    assert_eq!(columns, ["open", "claimed", "blocked", "review", "done"]);
    let open = &board["columns"][0];
    // Priority orders the Open column when nothing asks for attention.
    let cards: Vec<String> = open["cards"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["task"]["title"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(cards, ["urgent one", "low one"]);
    assert_eq!(board["columns"][4]["done"]["unseen"], 0);

    // Filtered to a priority, and to a project by its key.
    let (_, urgent) = app
        .call(
            "GET",
            "/v1/operator/board?priority=urgent&project=github.com/acme/web",
            &viewer,
            None,
        )
        .await;
    assert_eq!(urgent["columns"][0]["cards"].as_array().unwrap().len(), 1);
    let (status, _) = app
        .call("GET", "/v1/operator/board?project=nope", &viewer, None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // An agent token is not an operator.
    let (_, agent) = app.state.auth.create("box").await.unwrap();
    let (status, body) = app.call("GET", "/v1/operator/board", &agent, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
});

store_matrix!(queue_ranks_by_drop_and_by_position, |store| async move {
    let app = app(store).await;
    let a = app.open("a", Priority::High).await;
    let b = app.open("b", Priority::High).await;
    let c = app.open("c", Priority::High).await;
    let viewer = app.operator(OperatorRole::Teammate).await;
    let device = app.operator(OperatorRole::Device).await;

    let (status, queue) = app.call("GET", "/v1/operator/queue", &viewer, None).await;
    assert_eq!(status, StatusCode::OK, "{queue}");
    assert_eq!(queue["groups"][0]["priority"], "high");
    assert_eq!(
        titles(&queue["groups"][0]["items"], "task"),
        ["a", "b", "c"]
    );

    // A teammate only reads.
    let (status, body) = app
        .call(
            "POST",
            "/v1/operator/queue/rank",
            &viewer,
            Some(json!({"task": c.to_string(), "position": "top"})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"], "insufficient_role");

    // Move to top (the keyboard and touch path).
    let (status, moved) = app
        .call(
            "POST",
            "/v1/operator/queue/rank",
            &device,
            Some(json!({"task": c.to_string(), "position": "top"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{moved}");
    assert_eq!(
        (moved["position"].clone(), moved["of"].clone()),
        (json!(1), json!(3))
    );
    // Down one.
    let (_, moved) = app
        .call(
            "POST",
            "/v1/operator/queue/rank",
            &device,
            Some(json!({"task": c.to_string(), "position": "down"})),
        )
        .await;
    assert_eq!(moved["position"], 2);
    // A drop between its new neighbours.
    let (status, _) = app
        .call(
            "POST",
            "/v1/operator/queue/rank",
            &device,
            Some(json!({"task": a.to_string(), "after": b.to_string()})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, queue) = app.call("GET", "/v1/operator/queue", &viewer, None).await;
    assert_eq!(
        titles(&queue["groups"][0]["items"], "task"),
        ["c", "b", "a"]
    );
    assert!(queue["groups"][0]["items"][0]["ranked"].as_bool().unwrap());

    // A neighbour that left the group since you read it: nothing moves.
    app.state.tasks.cancel(Caller::Human, b).await.unwrap();
    let (status, body) = app
        .call(
            "POST",
            "/v1/operator/queue/rank",
            &device,
            Some(json!({"task": a.to_string(), "before": b.to_string()})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "queue_changed");
    // Only open tasks rank here.
    let (status, body) = app
        .call(
            "POST",
            "/v1/operator/queue/rank",
            &device,
            Some(json!({"task": b.to_string(), "position": "up"})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "not_open");
    // Position goes alone.
    let (status, _) = app
        .call(
            "POST",
            "/v1/operator/queue/rank",
            &device,
            Some(json!({"task": a.to_string(), "position": "up", "after": c.to_string()})),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    // And so does clear.
    let (status, _) = app
        .call(
            "POST",
            "/v1/operator/queue/rank",
            &device,
            Some(json!({"task": a.to_string(), "clear": true, "after": c.to_string()})),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
});

store_matrix!(shipping_cards_show_their_stage_column, |store| async move {
    use axle::domain::DeliveryStage;
    let app = app(store).await;
    // The project's first enabled stage is Merged; the task has not merged yet.
    let project = app
        .state
        .store
        .get_project(app.project)
        .await
        .unwrap()
        .unwrap();
    app.state
        .delivery
        .set_stages(&project, vec![DeliveryStage::Merged])
        .await
        .unwrap();
    let id = app.open("shipping one", Priority::Normal).await;
    app.state.tasks.claim(&app.agent, id).await.unwrap();
    app.state
        .delivery
        .link_pr(
            Caller::Agent(&app.agent),
            id,
            "https://github.com/acme/web/pull/3",
        )
        .await
        .unwrap();
    let done = app
        .state
        .tasks
        .complete(
            &app.agent,
            id,
            Completion {
                summary: "done".into(),
                ..Completion::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(done.status, axle::domain::TaskStatus::Delivering);
    let viewer = app.operator(OperatorRole::Teammate).await;
    let (status, board) = app.call("GET", "/v1/operator/board", &viewer, None).await;
    assert_eq!(status, StatusCode::OK, "{board}");
    let shipping = board["columns"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["label"] == "Shipping")
        .expect("a Shipping column");
    let card = &shipping["cards"][0];
    assert_eq!(card["task"]["title"], "shipping one");
    // Waiting for its project's first stage, as the stage columns and the classic board say.
    assert_eq!(
        (card["stage"].clone(), card["waiting_for"].clone()),
        (json!("merged"), json!(true))
    );
});

store_matrix!(clearing_a_rank_refuses_a_backlog_task, |store| async move {
    let app = app(store).await;
    let parked = app
        .state
        .tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: app.project,
                title: "parked".into(),
                requires_plan: Some(false),
                backlog: true,
                ..NewTask::default()
            },
        )
        .await
        .unwrap()
        .id;
    let device = app.operator(OperatorRole::Device).await;
    let (status, body) = app
        .call(
            "POST",
            "/v1/operator/queue/rank",
            &device,
            Some(json!({"task": parked.to_string(), "clear": true})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "not_open");
});
