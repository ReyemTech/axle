//! Wake-ups: auto-start (shown from Settings), pause and start-now.

use super::*;

// ---------------------------------------------------------------- wake-ups

async fn human_notes(app: &App) -> Vec<String> {
    app.state
        .store
        .list_messages(None, None, 50)
        .await
        .unwrap()
        .into_iter()
        .filter(|m| m.to == Address::Human && m.kind == axle::domain::MessageKind::System)
        .map(|m| m.body)
        .collect()
}

async fn skipped_wakes(app: &App) -> u32 {
    skipped_wakes_of(app, None).await
}

async fn skipped_wakes_of(app: &App, triggers: Option<Vec<axle::domain::WakeTrigger>>) -> u32 {
    use axle::domain::{WakeKind, WakeOutcome};
    use axle::store::AttemptQuery;
    app.state
        .store
        .count_wake_attempts(&AttemptQuery {
            kind: WakeKind::Wake,
            outcome: WakeOutcome::Skipped,
            session: None,
            task: None,
            from_agent: None,
            triggers,
            since: datetime!(2026-01-01 0:00 UTC),
            per_prompt: false,
        })
        .await
        .unwrap()
}

/// Auto-start moved to the Settings page (`work.auto_start_peer_requests`): the Projects page
/// shows it read-only with a link there, and the old toggle route is gone.
#[tokio::test]
async fn projects_page_shows_auto_start_from_settings() {
    use axle::settings::SettingScope;
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let project = infra.agent.project_id.unwrap();
    let csrf = csrf_for(&app, &cookie).await;

    let words = |page: &Page| page.text().split_whitespace().collect::<Vec<_>>().join(" ");
    let list = words(&app.get("/ui/projects", Some(&cookie)).await);
    assert!(list.contains("Auto-start peer requests: off"), "{list}");
    let detail = format!("/ui/projects/{project}");
    let page = app.get(&detail, Some(&cookie)).await;
    let text = words(&page);
    assert!(
        text.contains("Auto-start work requests from other agents: Off"),
        "{text}"
    );
    assert!(text.contains(
        "Peers can start work here without asking you. Changes still land on branches and PRs you merge."
    ));
    assert!(
        page.body.contains(&format!(
            "href=\"/ui/settings?scope={project}#setting-work.auto_start_peer_requests\""
        )),
        "{}",
        page.body
    );
    assert!(select_texts(&page, "input[name=auto_start]").is_empty());

    axle::service::settings::set(
        &*app.state.store,
        app.state.clock.now(),
        SettingScope::Project(project),
        "work.auto_start_peer_requests",
        &serde_json::json!(true),
    )
    .await
    .unwrap();
    let list = words(&app.get("/ui/projects", Some(&cookie)).await);
    assert!(list.contains("Auto-start peer requests: on"), "{list}");
    let text = words(&app.get(&detail, Some(&cookie)).await);
    assert!(text.contains("Auto-start work requests from other agents: On"));

    // The old toggle is gone; posting to it changes nothing.
    let old = app
        .post_form(
            &format!("/ui/projects/{project}/wake"),
            Some(&cookie),
            &form(&csrf, &[("auto_start", "off")]),
        )
        .await;
    assert_ne!(old.status, StatusCode::SEE_OTHER);
    assert!(
        axle::service::settings::effective(&*app.state.store, Some(project))
            .await
            .unwrap()
            .auto_start_peer_requests()
    );
    assert!(human_notes(&app).await.is_empty());
}

#[tokio::test]
async fn pause_wake_ups_shows_state_and_router_skips() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let project = infra.agent.project_id.unwrap();
    // An idle, wakeable, live session: free to take the task once wake-ups resume.
    let now = app.state.clock.now();
    app.state
        .store
        .report_turn(
            infra.session.id,
            Some(axle::domain::TurnState::Idle),
            Some(axle::domain::WakeChannel::ClaudeSocket),
            now - time::Duration::seconds(30),
        )
        .await
        .unwrap();
    app.state
        .store
        .touch_heartbeat(infra.session.id, now)
        .await
        .unwrap();
    let csrf = csrf_for(&app, &cookie).await;

    let top = app.get("/ui/", Some(&cookie)).await;
    assert!(top.text().contains("Pause wake-ups"));
    assert!(!top.text().contains("wake-ups paused"));

    let page = app
        .post_form(
            "/ui/settings/wake-pause",
            Some(&cookie),
            &form(&csrf, &[("pause", "on")]),
        )
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert!(app.state.store.server_settings().await.unwrap().wake_paused);
    assert!(
        human_notes(&app)
            .await
            .contains(&"Wake-ups paused".to_string())
    );
    let top = app.get("/ui/", Some(&cookie)).await;
    assert!(top.text().contains("wake-ups paused"));
    assert!(top.text().contains("Resume wake-ups"));

    // A Start-now task is queued with a skipped attempt.
    let created = app
        .post_form(
            "/ui/tasks",
            Some(&cookie),
            &form(
                &csrf,
                &[
                    ("project", &project.to_string()),
                    ("title", "Go now"),
                    ("start_now", "on"),
                ],
            ),
        )
        .await;
    assert_eq!(created.status, StatusCode::SEE_OTHER, "{}", created.body);
    assert_eq!(skipped_wakes(&app).await, 1);
    let queued = app
        .state
        .store
        .list_queued(app.state.clock.now())
        .await
        .unwrap();
    assert_eq!(queued.len(), 1);

    let page = app
        .post_form("/ui/settings/wake-pause", Some(&cookie), &form(&csrf, &[]))
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER);
    assert!(!app.state.store.server_settings().await.unwrap().wake_paused);
    assert!(
        human_notes(&app)
            .await
            .contains(&"Wake-ups resumed".to_string())
    );
    // Resuming placed the queued task: it is no longer waiting for a session.
    let queued = app
        .state
        .store
        .list_queued(app.state.clock.now())
        .await
        .unwrap();
    assert!(queued.is_empty(), "{queued:?}");
    let top = app.get("/ui/", Some(&cookie)).await;
    assert!(top.text().contains("Pause wake-ups"));
    assert!(!top.text().contains("wake-ups paused"));
}

#[tokio::test]
async fn start_now_ticked_by_default() {
    let app = app().await;
    let cookie = app.login().await;
    app.agent(INFRA, "mac", "claude-code").await;
    let board = app.get("/ui/board", Some(&cookie)).await;
    assert_eq!(
        select_texts(
            &board,
            ".new-task-fallback form[action='/ui/tasks'] input[name=start_now][value=on][checked]"
        )
        .len(),
        1
    );
    assert!(board.text().contains("Start now"));
}

#[tokio::test]
async fn start_now_unticked_creates_plain_open() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let project = infra.agent.project_id.unwrap();
    let csrf = csrf_for(&app, &cookie).await;
    // Paused, so a routed task would leave a skipped Start-now attempt; a plain one leaves
    // none (only its held new-task announcement is skipped).
    app.post_form(
        "/ui/settings/wake-pause",
        Some(&cookie),
        &form(&csrf, &[("pause", "on")]),
    )
    .await;
    let page = app
        .post_form(
            "/ui/tasks",
            Some(&cookie),
            &form(
                &csrf,
                &[("project", &project.to_string()), ("title", "Plain")],
            ),
        )
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    let id: TaskId = page
        .location
        .unwrap()
        .strip_prefix("/ui/tasks/")
        .unwrap()
        .parse()
        .unwrap();
    let task = app.state.store.get_task(id).await.unwrap().unwrap();
    assert_eq!(task.status, TaskStatus::Open);
    assert!(!task.sanctioned);
    assert_eq!(
        skipped_wakes_of(&app, Some(vec![axle::domain::WakeTrigger::StartNow])).await,
        0
    );
    let queued = app
        .state
        .store
        .list_queued(app.state.clock.now())
        .await
        .unwrap();
    assert!(queued.iter().all(|q| q.id != id), "{queued:?}");
}

#[tokio::test]
async fn wake_forms_need_csrf() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let project = infra.agent.project_id.unwrap();
    let _ = project;
    for path in ["/ui/settings/wake-pause".to_string()] {
        for body in ["", "csrf=wrong&pause=on"] {
            let page = app.post_form(&path, Some(&cookie), body).await;
            assert_eq!(page.status, StatusCode::FORBIDDEN, "{path} {body:?}");
        }
    }
    assert!(!app.state.store.server_settings().await.unwrap().wake_paused);
}

/// End to end: the human requests plan changes from the task page while the agent is
/// mid-turn; the wake is deferred (shown on the task page), and the agent's next idle report
/// through `/v1/turn` sends it.
#[tokio::test]
async fn plan_changes_while_busy_wake_the_agent_once_it_is_idle() {
    use axle::domain::{WakeKind, WakeOutcome, WakeTrigger};
    use axle::store::AttemptQuery;
    let app = app().await;
    let cookie = app.login().await;
    let (token_id, token) = app.state.auth.create("agent").await.unwrap();
    let agent = IdentityService::resolve(
        &*app.state.store,
        &*app.state.clock,
        IdentityInput {
            project_key: Some(INFRA.into()),
            folder: None,
            host: "mac".into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token: token_id,
        },
    )
    .await
    .unwrap();
    let task = submitted_plan(&app, &agent, "Gated work").await;
    let session = agent.session.id;
    let v1 = |path: &'static str, body: serde_json::Value| {
        let token = token.clone();
        let app = &app;
        async move {
            let page = app
                .send(
                    Request::post(path)
                        .header(header::AUTHORIZATION, format!("Bearer {token}"))
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body.to_string()))
                        .unwrap(),
                )
                .await;
            assert!(page.status.is_success(), "{path}: {}", page.body);
        }
    };
    v1(
        "/v1/heartbeat",
        serde_json::json!({"session_id": session, "wake_channel": "claude-socket"}),
    )
    .await;
    v1(
        "/v1/turn",
        serde_json::json!({"session_id": session, "state": "busy"}),
    )
    .await;

    let path = format!("/ui/tasks/{}", task.id);
    let page = app.get(&path, Some(&cookie)).await;
    let plan = input_value(&page, "#plan input[name=plan]");
    let page = app
        .post_form(
            &format!("{path}/plan/changes"),
            Some(&cookie),
            &form(
                &csrf_of(&page),
                &[("note", "Do web-app first"), ("plan", &plan)],
            ),
        )
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    let attempts = |outcome| AttemptQuery {
        kind: WakeKind::Wake,
        outcome,
        session: Some(session),
        task: Some(task.id),
        from_agent: None,
        triggers: Some(vec![WakeTrigger::HumanDecision]),
        since: datetime!(2026-01-01 0:00 UTC),
        per_prompt: false,
    };
    let store = &app.state.store;
    let count =
        |outcome| async move { store.count_wake_attempts(&attempts(outcome)).await.unwrap() };
    assert_eq!(count(WakeOutcome::Sent).await, 0);
    assert_eq!(count(WakeOutcome::Deferred).await, 1);
    let events = select_texts(&app.get(&path, Some(&cookie)).await, ".event");
    assert!(
        events
            .iter()
            .any(|e| e.contains("wake deferred") && e.contains("busy")),
        "{events:?}"
    );

    // The turn ends; the next idle report after the settle time sends the wake.
    v1(
        "/v1/turn",
        serde_json::json!({"session_id": session, "state": "idle"}),
    )
    .await;
    assert_eq!(count(WakeOutcome::Sent).await, 0, "still settling");
    app.clock.advance(time::Duration::seconds(6));
    v1("/v1/heartbeat", serde_json::json!({"session_id": session})).await;
    v1(
        "/v1/turn",
        serde_json::json!({"session_id": session, "state": "idle"}),
    )
    .await;
    assert_eq!(count(WakeOutcome::Sent).await, 1);
    assert!(store.pending_wakes(Some(session)).await.unwrap().is_empty());
    let s = store.get_session(session).await.unwrap().unwrap();
    assert!(
        s.wake_until.is_some(),
        "the session is reserved for the wake"
    );
    let events = select_texts(&app.get(&path, Some(&cookie)).await, ".event");
    assert!(events.iter().any(|e| e.contains("wake sent")), "{events:?}");
}

/// The task page's **Wake** names who it wakes, **Choose…** picks with the searchable picker,
/// and the forced wake shows in the timeline without reassigning the task.
#[tokio::test]
async fn the_task_page_wake_form_uses_the_picker_and_records_it() {
    use axle::clock::Clock;
    use axle::domain::{TurnState, WakeChannel};
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let new = |title: &str| NewTask {
        project_id: a.agent.project_id.unwrap(),
        title: title.into(),
        requires_plan: Some(false),
        ..NewTask::default()
    };
    let task = app
        .state
        .tasks
        .create(Caller::Human, new("Wake me"))
        .await
        .unwrap();
    app.state.tasks.claim(&a, task.id).await.unwrap();
    let now = app.clock.now();
    app.state
        .store
        .report_turn(
            a.session.id,
            Some(TurnState::Idle),
            Some(WakeChannel::ClaudeSocket),
            now - time::Duration::seconds(10),
        )
        .await
        .unwrap();
    app.state
        .store
        .touch_heartbeat(a.session.id, now)
        .await
        .unwrap();

    let path = format!("/ui/tasks/{}", task.id);
    // The page renders Wake… with no dry run; opening it loads the panel naming the target.
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(select_texts(&page, "details.task-wake summary"), ["Wake…"]);
    assert!(
        page.body.contains(&format!(
            "hx-get=\"{path}/wake\" hx-trigger=\"toggle once from:closest details\" \
             hx-select=\"unset\""
        )),
        // Inside #task-live, whose hx-select="#task-live" would otherwise be inherited
        // and swap in nothing from the panel fragment.
        "{}",
        page.body
    );
    assert!(select_texts(&page, &format!("form[action='{path}/wake']")).is_empty());
    let panel = app.get(&format!("{path}/wake"), Some(&cookie)).await;
    assert_eq!(panel.status, StatusCode::OK, "{}", panel.body);
    assert_eq!(
        select_texts(&panel, ".task-wake-title"),
        ["Wake Claude (mac), the holder?"]
    );
    assert!(
        select_texts(&panel, "select[data-picker][name=target] option")
            .contains(&"Holder only".to_string()),
        "{}",
        panel.body
    );

    let refused = app
        .post_form(&format!("{path}/wake"), Some(&cookie), "target=")
        .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    let woke = app
        .post_form(&format!("{path}/wake"), Some(&cookie), &form(&csrf, &[]))
        .await;
    assert_eq!(woke.status, StatusCode::SEE_OTHER, "{}", woke.body);
    let page = app.get(&path, Some(&cookie)).await;
    assert!(
        page.text().contains("Owner forced a wake of Claude (mac)"),
        "{}",
        page.body
    );
    let t = app.state.store.get_task(task.id).await.unwrap().unwrap();
    assert_eq!(t.owner_session_id, Some(a.session.id));

    // A finished task has no Wake.
    let done = app
        .state
        .tasks
        .create(Caller::Human, new("Over"))
        .await
        .unwrap();
    app.state
        .tasks
        .cancel(Caller::Human, done.id)
        .await
        .unwrap();
    let page = app
        .get(&format!("/ui/tasks/{}", done.id), Some(&cookie))
        .await;
    assert!(select_texts(&page, "details.task-wake").is_empty());
    assert!(select_texts(&page, &format!("form[action='/ui/tasks/{}/wake']", done.id)).is_empty());
}
