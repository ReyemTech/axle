//! The React UI's server side (`src/ui/react.rs`): the operator table under `/ui/api` behind
//! the session cookie (CSRF and same-origin on writes, no bearer), its event stream ending on
//! logout, the server-rendered shell and the `AXL_UI_REACT` / `?classic=1` kill switch.

use super::*;

/// The app with the React UI on (the other UI tests run it off) and a short stream recheck.
async fn react_app() -> App {
    app_with(|c| {
        c.ui_react = true;
        c.operator_stream_recheck = Duration::from_millis(50);
    })
    .await
}

/// A signed-in cookie and its session's CSRF token (from the React shell's meta tag).
async fn signed_in(app: &App) -> (String, String) {
    let cookie = app.login().await;
    let page = app.get("/ui/usage", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    (cookie.clone(), csrf_of(&page))
}

fn api(method: &str, path: &str, cookie: Option<&str>) -> axum::http::request::Builder {
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(c) = cookie {
        req = req.header(header::COOKIE, c);
    }
    req
}

fn pause(req: axum::http::request::Builder) -> Request<Body> {
    req.body(Body::from(r#"{"paused":true}"#)).unwrap()
}

#[tokio::test]
async fn ui_api_mount_reads_with_the_cookie_alone() {
    let app = react_app().await;
    let (cookie, _) = signed_in(&app).await;
    let page = app
        .send(
            api("GET", "/ui/api/v1/operator/usage", Some(&cookie))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let body: serde_json::Value = serde_json::from_str(&page.body).unwrap();
    assert!(body["from"].is_string(), "{body}");
    // The session acts as the owner: an owner-only read answers too.
    let devices = app.get("/ui/api/v1/operator/devices", Some(&cookie)).await;
    assert_eq!(devices.status, StatusCode::OK, "{}", devices.body);
    let me = app.get("/ui/api/v1/operator/me", Some(&cookie)).await;
    let me: serde_json::Value = serde_json::from_str(&me.body).unwrap();
    assert_eq!(me["role"], "owner", "{me}");
    assert_eq!(me["label"], "web UI");
    // The store's own scope, by id, as a bearer request in it would carry.
    assert_eq!(me["scope"]["id"], app.state.store.scope_id().to_string());
    assert_eq!(me["scope"]["name"], "default");
}

#[tokio::test]
async fn ui_api_mount_writes_need_csrf_and_the_same_origin() {
    let app = react_app().await;
    let (cookie, csrf) = signed_in(&app).await;
    let path = "/ui/api/v1/operator/wake-pause";
    let paused = || async { app.state.store.server_settings().await.unwrap().wake_paused };

    let no_csrf = app
        .send(pause(
            api("POST", path, Some(&cookie)).header(header::ORIGIN, "http://127.0.0.1:7420"),
        ))
        .await;
    assert_eq!(no_csrf.status, StatusCode::FORBIDDEN, "{}", no_csrf.body);

    let wrong_csrf = app
        .send(pause(
            api("POST", path, Some(&cookie))
                .header("x-csrf-token", "0".repeat(64))
                .header(header::ORIGIN, "http://127.0.0.1:7420"),
        ))
        .await;
    assert_eq!(wrong_csrf.status, StatusCode::FORBIDDEN);

    let cross = app
        .send(pause(
            api("POST", path, Some(&cookie))
                .header("x-csrf-token", &csrf)
                .header(header::ORIGIN, "https://evil.example"),
        ))
        .await;
    assert_eq!(cross.status, StatusCode::FORBIDDEN, "{}", cross.body);
    assert!(cross.body.contains("origin_refused"), "{}", cross.body);

    let no_origin = app
        .send(pause(
            api("POST", path, Some(&cookie)).header("x-csrf-token", &csrf),
        ))
        .await;
    assert_eq!(no_origin.status, StatusCode::FORBIDDEN);
    assert!(!paused().await, "nothing was done");

    let ok = app
        .send(pause(
            api("POST", path, Some(&cookie))
                .header("x-csrf-token", &csrf)
                .header(header::ORIGIN, "http://127.0.0.1:7420"),
        ))
        .await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.body);
    assert!(paused().await);
}

#[tokio::test]
async fn ui_api_mount_without_a_session_goes_to_sign_in() {
    let app = react_app().await;
    let page = app.get("/ui/api/v1/operator/usage", None).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER);
    assert_eq!(page.location.as_deref(), Some("/ui/login"));
}

#[tokio::test]
async fn ui_api_mount_refuses_a_bearer_token_alone() {
    let app = react_app().await;
    let (token, _) = app.state.auth.create("phone").await.unwrap();
    let page = app
        .send(
            api("GET", "/ui/api/v1/operator/usage", None)
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert_eq!(page.location.as_deref(), Some("/ui/login"));
}

#[tokio::test]
async fn ui_api_mount_leaves_v1_operator_bearer_only() {
    let app = react_app().await;
    let (cookie, csrf) = signed_in(&app).await;
    // The cookie is never read at /v1/operator.
    let page = app
        .send(
            api("GET", "/v1/operator/usage", Some(&cookie))
                .header("x-csrf-token", &csrf)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(page.status, StatusCode::UNAUTHORIZED, "{}", page.body);
    // The public OpenAPI document still describes /v1/operator only.
    let doc = app.get("/v1/openapi.json", None).await;
    assert_eq!(doc.status, StatusCode::OK);
    assert!(doc.body.contains("/v1/operator/usage"));
    assert!(!doc.body.contains("/ui/api"));
}

#[tokio::test]
async fn ui_api_mount_event_stream_ends_on_logout() {
    let app = react_app().await;
    let (cookie, csrf) = signed_in(&app).await;
    let res = app
        .router
        .clone()
        .oneshot(
            Request::get("/ui/api/v1/operator/events")
                .header(header::COOKIE, &cookie)
                .header(header::ACCEPT, "text/event-stream")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()[header::CONTENT_TYPE], "text/event-stream");
    let mut body = res.into_body().into_data_stream();
    let out = app
        .post_form("/ui/logout", Some(&cookie), &format!("csrf={csrf}"))
        .await;
    assert!(out.status.is_redirection(), "{}", out.body);
    let ended = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(chunk) = body.next().await {
            if chunk.is_err() {
                break;
            }
        }
    })
    .await;
    assert!(ended.is_ok(), "the stream outlived its session");
}

#[tokio::test]
async fn ui_api_mount_shell_carries_the_token_theme_density_and_bundle() {
    let app = react_app().await;
    let cookie = app.login().await;
    let page = app
        .get("/ui/usage", Some(&format!("{cookie}; axl_density=compact")))
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(!csrf_of(&page).is_empty());
    assert_eq!(page.attrs("html", "data-density"), ["compact"]);
    // Theme "system" (the default) sets no attribute; the CSS follows the system.
    assert!(page.attrs("html", "data-theme").is_empty());
    // All projects (no scope cookie) is an empty scope; a sign-in offers Log out.
    assert_eq!(page.attrs("meta[name=axl-scope]", "content"), [""]);
    assert_eq!(page.attrs("meta[name=axl-logout]", "content"), ["1"]);
    let css = page.attrs("link[rel=stylesheet]", "href");
    assert_eq!(css.len(), 1);
    assert!(css[0].starts_with("/ui/static/react/app.") && css[0].ends_with(".css"));
    let scripts = page.attrs("script", "src");
    assert_eq!(scripts.len(), 1);
    assert!(scripts[0].starts_with("/ui/static/react/app.") && scripts[0].ends_with(".js"));
    // No inline script: every script element loads a file.
    let sel = Selector::parse("script").unwrap();
    assert!(
        page.html()
            .select(&sel)
            .all(|s| s.value().attr("src").is_some()
                && s.text().collect::<String>().trim().is_empty())
    );
    // The bundle is served, immutable at its hashed name.
    let js = app.get(&scripts[0], None).await;
    assert_eq!(js.status, StatusCode::OK);
}

#[tokio::test]
async fn ui_api_mount_kill_switch_serves_the_classic_page() {
    let react = react_app().await;
    let cookie = react.login().await;
    let shell = react.get("/ui/usage", Some(&cookie)).await;
    assert!(
        shell.body.contains(r#"<div id="root">"#),
        "React by default"
    );
    // One request: ?classic=1, the other filters kept.
    let classic = react
        .get("/ui/usage?range=30d&classic=1", Some(&cookie))
        .await;
    assert_eq!(classic.status, StatusCode::OK);
    assert!(!classic.body.contains(r#"<div id="root">"#));
    assert!(
        classic.text().contains("API-equivalent cost"),
        "{}",
        classic.body
    );
    // A boosted navigation from a classic page loads the React page in full.
    let boosted = react
        .send(
            Request::get("/ui/usage?range=30d")
                .header(header::COOKIE, &cookie)
                .header("hx-request", "true")
                .header("hx-boosted", "true")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(boosted.status, StatusCode::OK);
    assert!(boosted.body.is_empty());

    // AXL_UI_REACT=off: every request.
    let off = app_with(|c| c.ui_react = false).await;
    let cookie = off.login().await;
    let page = off.get("/ui/usage", Some(&cookie)).await;
    assert!(!page.body.contains(r#"<div id="root">"#));
    assert!(page.text().contains("API-equivalent cost"));
}

#[tokio::test]
async fn ui_api_mount_serves_the_react_backlog() {
    let app = react_app().await;
    let cookie = app.login().await;
    let page = app.get("/ui/backlog", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains(r#"<div id="root">"#));
    assert!(page.body.contains("<title>Backlog"), "{}", page.body);
    let classic = app.get("/ui/backlog?classic=1", Some(&cookie)).await;
    assert_eq!(classic.status, StatusCode::OK);
    assert!(!classic.body.contains(r#"<div id="root">"#));
    assert!(classic.text().contains("Work parked until you press Start"));
}

#[tokio::test]
async fn ui_api_mount_shell_names_the_remembered_scope() {
    let app = react_app().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let (cookie, csrf) = signed_in(&app).await;
    let pid = infra.agent.project_id.unwrap();
    // The React scope switch posts the same classic form the top bar does.
    let (_, cookies) = super::nav::post_cookies(
        &app,
        "/ui/scope",
        &cookie,
        &form(&csrf, &[("project", &pid.to_string())]),
        "http://localhost/ui/usage",
    )
    .await;
    let scoped = format!("{cookie}; {}", super::nav::scope_pair(&cookies));
    let page = app.get("/ui/usage", Some(&scoped)).await;
    assert_eq!(
        page.attrs("meta[name=axl-scope]", "content"),
        [pid.to_string()]
    );
}

#[tokio::test]
async fn ui_api_mount_chat_is_react_with_a_classic_switch() {
    let app = react_app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let id = infra.agent.id;
    for path in ["/ui/chat".to_string(), format!("/ui/chat/{id}")] {
        let page = app.get(&path, Some(&cookie)).await;
        assert_eq!(page.status, StatusCode::OK, "{path}");
        assert!(page.body.contains(r#"<div id="root">"#), "{path} is React");
        assert!(
            page.body.contains("<title>Chat · axle</title>"),
            "{}",
            page.body
        );
        let classic = app.get(&format!("{path}?classic=1"), Some(&cookie)).await;
        assert_eq!(classic.status, StatusCode::OK, "{path}?classic=1");
        assert!(!classic.body.contains(r#"<div id="root">"#));
        assert!(classic.body.contains(r#"data-component="chat""#), "{path}");
    }
    // A malformed agent is still the classic 404, before any shell.
    assert_eq!(
        app.get("/ui/chat/not-an-id", Some(&cookie)).await.status,
        StatusCode::NOT_FOUND
    );
    // The page's reads reach the operator table with the cookie.
    let res = app
        .send(
            api("GET", "/ui/api/v1/operator/chats/agents", Some(&cookie))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    let body: serde_json::Value = serde_json::from_str(&res.body).unwrap();
    assert_eq!(body["agents"][0]["agent"]["id"], id.to_string());
}

#[tokio::test]
async fn ui_api_mount_task_page_is_react_unless_classic() {
    let app = react_app().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let task = app.task(&infra, "Rotate the certificate", None).await;
    let cookie = app.login().await;
    let page = app
        .get(&format!("/ui/tasks/{}", task.id), Some(&cookie))
        .await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains(r#"<div id="root">"#), "React by default");
    let classic = app
        .get(&format!("/ui/tasks/{}?classic=1", task.id), Some(&cookie))
        .await;
    assert_eq!(classic.status, StatusCode::OK);
    assert!(!classic.body.contains(r#"<div id="root">"#));
    assert!(classic.text().contains("Rotate the certificate"));
}

#[tokio::test]
async fn ui_api_mount_url_project_wins_over_the_remembered_scope() {
    let app = react_app().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let web = app.agent(WEB_APP, "mac", "claude-code").await;
    let (cookie, csrf) = signed_in(&app).await;
    let remembered = infra.agent.project_id.unwrap();
    let asked = web.agent.project_id.unwrap();
    let (_, cookies) = super::nav::post_cookies(
        &app,
        "/ui/scope",
        &cookie,
        &form(&csrf, &[("project", &remembered.to_string())]),
        "http://localhost/ui/backlog",
    )
    .await;
    let scoped = format!("{cookie}; {}", super::nav::scope_pair(&cookies));
    let scope_of = |path: String| {
        let app = &app;
        let scoped = scoped.clone();
        async move {
            let page = app.get(&path, Some(&scoped)).await;
            (page.status, page.attrs("meta[name=axl-scope]", "content"))
        }
    };
    // A bookmarked or classic return link's project, by id or key, on every React page.
    for page in ["/ui/backlog", "/ui/needs", "/ui/usage", "/ui/chat"] {
        let (status, scope) = scope_of(format!("{page}?project={asked}")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(scope, [asked.to_string()], "{page}");
        let (_, scope) = scope_of(format!("{page}?project={WEB_APP}")).await;
        assert_eq!(scope, [asked.to_string()], "{page} by key");
        // Blank is All projects; absent keeps the remembered scope.
        let (_, scope) = scope_of(format!("{page}?project=")).await;
        assert_eq!(scope, [String::new()], "{page} blank");
        let (_, scope) = scope_of(page.to_string()).await;
        assert_eq!(scope, [remembered.to_string()], "{page} remembered");
        let (status, _) = scope_of(format!("{page}?project=github.com/no/such")).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{page} unknown");
    }
}

#[tokio::test]
async fn ui_api_mount_needs_serves_react_unless_classic() {
    let react = react_app().await;
    let cookie = react.login().await;
    let shell = react.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(shell.status, StatusCode::OK);
    assert!(
        shell.body.contains(r#"<div id="root">"#),
        "React by default"
    );
    assert!(shell.body.contains("<title>Needs you"), "{}", shell.body);
    let classic = react.get("/ui/needs?classic=1", Some(&cookie)).await;
    assert_eq!(classic.status, StatusCode::OK);
    assert!(!classic.body.contains(r#"<div id="root">"#));
    assert!(classic.text().contains("Nothing needs you right now"));

    let off = app_with(|c| c.ui_react = false).await;
    let cookie = off.login().await;
    let page = off.get("/ui/needs", Some(&cookie)).await;
    assert!(!page.body.contains(r#"<div id="root">"#));
    assert!(page.text().contains("Nothing needs you right now"));
}
