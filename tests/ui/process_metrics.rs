use super::*;

#[tokio::test]
async fn process_metrics_ui_and_v1_match_filters() {
    let app = app().await;
    let alice = app.agent(INFRA, "mac", "codex").await;
    let bob = app.agent("github.com/acme/other", "pc", "codex").await;
    let a = app.task(&alice, "Waiting in infra", None).await;
    let b = app.task(&bob, "Waiting in other project", None).await;
    app.claim(&alice, a.id).await;
    app.claim(&bob, b.id).await;
    app.clock.advance(time::Duration::minutes(35));
    let (_, token) = app.state.auth.create("metrics reader").await.unwrap();

    assert_eq!(
        app.get("/v1/metrics", None).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        app.get("/ui/metrics", None).await.status,
        StatusCode::SEE_OTHER
    );
    let cookie = app.login().await;
    let request = |uri: &str| {
        Request::get(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap()
    };
    let api = app
        .send(request(&format!("/v1/metrics?project={INFRA}&days=7")))
        .await;
    assert_eq!(api.status, StatusCode::OK, "{}", api.body);
    let data: serde_json::Value = serde_json::from_str(&api.body).unwrap();
    assert_eq!(data["days"], 7);
    assert_eq!(data["project"], INFRA);
    assert_eq!(data["stalled_tasks"].as_array().unwrap().len(), 1);
    assert_eq!(data["stalled_tasks"][0]["title"], a.title);

    let ui = app
        .get(
            &format!("/ui/metrics?project={INFRA}&days=7"),
            Some(&cookie),
        )
        .await;
    assert_eq!(ui.status, StatusCode::OK, "{}", ui.body);
    let text = ui.text();
    for label in [
        "Process metrics",
        "Completed durations",
        "In-progress age",
        "Review rounds by pull request",
        "Observed failure episodes",
        "same head SHA",
        "Stalled tasks now",
        "Refused wakes",
        "Waiting in infra",
    ] {
        assert!(text.contains(label), "missing {label}");
    }
    assert!(!text.contains(&b.title));
    let html = ui.html();
    let project_id = alice.project.as_ref().unwrap().id.to_string();
    for (name, value) in [("project", project_id.as_str()), ("days", "7")] {
        let selector = Selector::parse(&format!(
            "select[name='{name}'] option[value='{value}'][selected]"
        ))
        .unwrap();
        assert!(html.select(&selector).next().is_some(), "selected {name}");
    }
    let all = app.send(request("/v1/metrics?project=all")).await;
    let data: serde_json::Value = serde_json::from_str(&all.body).unwrap();
    assert!(data["project"].is_null());
    assert_eq!(data["days"], 30);
    assert_eq!(data["stalled_tasks"].as_array().unwrap().len(), 2);
    assert_eq!(
        app.send(request("/v1/metrics?days=15")).await.status,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        app.get("/ui/metrics?days=15", Some(&cookie)).await.status,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn process_metrics_defaults_to_the_top_bar_scope() {
    let app = app().await;
    let alice = app.agent(INFRA, "mac", "codex").await;
    let bob = app.agent("github.com/acme/other", "pc", "codex").await;
    let a = app.task(&alice, "Scoped task", None).await;
    let b = app.task(&bob, "Other task", None).await;
    app.claim(&alice, a.id).await;
    app.claim(&bob, b.id).await;
    app.clock.advance(time::Duration::minutes(35));

    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let project_id = alice.agent.project_id.unwrap();
    let (scope_response, scope_cookies) = nav::post_cookies(
        &app,
        "/ui/scope",
        &cookie,
        &form(&csrf, &[("project", &project_id.to_string())]),
        "http://localhost/ui/metrics",
    )
    .await;
    assert_eq!(scope_response.status, StatusCode::SEE_OTHER);
    let scoped_cookie = format!("{cookie}; {}", nav::scope_pair(&scope_cookies));

    let scoped = app.get("/ui/metrics", Some(&scoped_cookie)).await;
    assert_eq!(scoped.status, StatusCode::OK, "{}", scoped.body);
    let html = scoped.html();
    let selected = Selector::parse("#metrics-project option[selected]").unwrap();
    let selected_project = project_id.to_string();
    assert_eq!(
        html.select(&selected).next().unwrap().value().attr("value"),
        Some(selected_project.as_str())
    );

    let overridden = app.get("/ui/metrics?project=", Some(&scoped_cookie)).await;
    assert_eq!(overridden.status, StatusCode::OK, "{}", overridden.body);
    let html = overridden.html();
    assert_eq!(
        html.select(&selected).next().unwrap().value().attr("value"),
        Some("")
    );
}
