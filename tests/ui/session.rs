//! Session refresh: per-server cookies and posts from an unknown session.

use super::*;

/// Every `Set-Cookie` of a response, as `name=value` pairs plus the whole header.
fn set_cookies(res: &axum::response::Response) -> Vec<String> {
    res.headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|v| v.to_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn two_servers_on_one_host_keep_separate_session_cookies() {
    let a = open_app(&[("AXL_BIND", "127.0.0.1:7420")]).await;
    let b = open_app(&[("AXL_BIND", "127.0.0.1:7421")]).await;
    let (name_a, name_b) = (a.state.ui.cookie(), b.state.ui.cookie());
    assert_ne!(name_a, name_b);
    assert!(name_a.starts_with("axl_ui_") && name_b.starts_with("axl_ui_"));

    let page_a = a.send(get_host("/ui/", "127.0.0.1:7420", None)).await;
    let page_b = b.send(get_host("/ui/", "127.0.0.1:7421", None)).await;
    let cookie_a = cookie_pair(page_a.set_cookie.as_deref().unwrap());
    let cookie_b = cookie_pair(page_b.set_cookie.as_deref().unwrap());
    assert!(cookie_a.starts_with(&format!("{name_a}=")), "{cookie_a}");
    assert!(cookie_b.starts_with(&format!("{name_b}=")), "{cookie_b}");

    // The browser keeps both (one host, different names) and sends both to each server;
    // each finds its own session and keeps its token.
    let jar = format!("{cookie_b}; {cookie_a}");
    let again_a = a.send(get_host("/ui/", "127.0.0.1:7420", Some(&jar))).await;
    assert!(again_a.set_cookie.is_none(), "server A kept its session");
    assert_eq!(csrf_of(&again_a), csrf_of(&page_a));
    let again_b = b.send(get_host("/ui/", "127.0.0.1:7421", Some(&jar))).await;
    assert!(again_b.set_cookie.is_none(), "server B kept its session");
    assert_eq!(csrf_of(&again_b), csrf_of(&page_b));

    // Restarting a server keeps its cookie name.
    let a2 = open_app(&[("AXL_BIND", "127.0.0.1:7420")]).await;
    assert_eq!(a2.state.ui.cookie(), name_a);
}

#[tokio::test]
async fn unknown_session_post_is_sent_back_with_a_notice_and_not_performed() {
    let app = open_app(&[]).await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let task = app.task(&infra, "Keep me", None).await;
    let page_path = format!("/ui/tasks/{}", task.id);
    let name = app.state.ui.cookie().to_string();
    let cancelled = || async {
        app.state
            .store
            .get_task(task.id)
            .await
            .unwrap()
            .unwrap()
            .status
            == TaskStatus::Cancelled
    };
    let post = |cookie: &str, csrf: &str, referer: &str| {
        Request::post(format!("{page_path}/cancel"))
            .header(header::HOST, "127.0.0.1:7420")
            .header(header::COOKIE, cookie)
            .header(header::REFERER, referer)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!("csrf={csrf}")))
            .unwrap()
    };

    // A session the server does not know (another server overwrote it, or a restart).
    let stale = format!("{name}=0000; other=1");
    let res = app
        .router
        .clone()
        .oneshot(post(
            &stale,
            "stale-token",
            &format!("http://127.0.0.1:7420{page_path}?tab=plan#lease"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        res.headers()[header::LOCATION],
        format!("{page_path}?tab=plan").as_str()
    );
    let cookies = set_cookies(&res);
    assert_eq!(cookies.len(), 2, "{cookies:?}");
    assert!(cookies[0].starts_with(&format!("{name}=")), "{cookies:?}");
    assert!(cookies[0].contains("HttpOnly") && cookies[0].contains("SameSite=Strict"));
    assert!(
        cookies[1].starts_with(&format!("{name}_notice=1")),
        "{cookies:?}"
    );
    assert!(!cancelled().await, "the unknown session's POST did nothing");

    // The page it lands on shows the notice once and clears it.
    let fresh = cookie_pair(&cookies[0]);
    let notice = cookie_pair(&cookies[1]);
    let jar = format!("{fresh}; {notice}");
    let res = app
        .router
        .clone()
        .oneshot(get_host(&page_path, "127.0.0.1:7420", Some(&jar)))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let cleared = set_cookies(&res);
    assert!(
        cleared
            .iter()
            .any(|c| c.starts_with(&format!("{name}_notice=;")) && c.contains("Max-Age=0")),
        "{cleared:?}"
    );
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let page = Page {
        status: StatusCode::OK,
        location: None,
        set_cookie: None,
        body: String::from_utf8(bytes.to_vec()).unwrap(),
    };
    assert_eq!(
        select_texts(&page, ".notice"),
        ["Your session was refreshed, please try again."]
    );
    let csrf = csrf_of(&page);
    let plain = app
        .send(get_host(&page_path, "127.0.0.1:7420", Some(&fresh)))
        .await;
    assert!(select_texts(&plain, ".notice").is_empty(), "shown once");

    // A foreign or non-UI Referer is not followed: back to the overview.
    for referer in [
        format!("http://evil.example{page_path}"),
        "http://127.0.0.1:7420/v1/tasks".to_string(),
        "//evil.example/ui/".to_string(),
    ] {
        let page = app.send(post(&stale, "x", &referer)).await;
        assert_eq!(page.status, StatusCode::SEE_OTHER, "{referer}");
        assert_eq!(page.location.as_deref(), Some("/ui/"), "{referer}");
    }
    assert!(!cancelled().await);

    // A live session with a stale token (a tab left open across a renewal) or none: still a
    // 403, nothing happens, and the next page shows the notice.
    for token in ["wrong", ""] {
        let res = app
            .router
            .clone()
            .oneshot(post(
                &fresh,
                token,
                &format!("http://127.0.0.1:7420{page_path}"),
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN, "{token:?}");
        assert!(res.headers().get("hx-refresh").is_none(), "not htmx");
        let cookies = set_cookies(&res);
        assert_eq!(cookies.len(), 1, "the session stays: {cookies:?}");
        assert!(
            cookies[0].starts_with(&format!("{name}_notice=1")),
            "{cookies:?}"
        );
        assert!(!cancelled().await);
    }

    // The retry with the fresh session's token goes through.
    let page = app.send(post(&fresh, &csrf, "")).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER);
    assert!(cancelled().await);
}

#[tokio::test]
async fn unknown_session_htmx_post_asks_for_a_refresh() {
    let app = open_app(&[]).await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let task = app.task(&infra, "Keep me", None).await;
    let name = app.state.ui.cookie().to_string();
    let htmx = |cookie: &str, csrf: &str| {
        Request::post(format!("/ui/tasks/{}/cancel", task.id))
            .header(header::HOST, "127.0.0.1:7420")
            .header(header::COOKIE, cookie)
            .header("hx-request", "true")
            .header("x-csrf-token", csrf)
            .body(Body::empty())
            .unwrap()
    };
    let res = app
        .router
        .clone()
        .oneshot(htmx(&format!("{name}=0000"), "stale-token"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CONFLICT);
    assert_eq!(res.headers()["hx-refresh"], "true");
    let cookies = set_cookies(&res);
    assert!(cookies[0].starts_with(&format!("{name}=")), "{cookies:?}");
    let after = app.state.store.get_task(task.id).await.unwrap().unwrap();
    assert_ne!(after.status, TaskStatus::Cancelled);

    // On a live session a stale htmx token (the page outlived a renewal) is still a 403 and
    // does nothing, but the page reloads to pick up the session's token, with the notice.
    let fresh = cookie_pair(&cookies[0]);
    let res = app
        .router
        .clone()
        .oneshot(htmx(&fresh, "wrong"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    assert_eq!(res.headers()["hx-refresh"], "true");
    let cookies = set_cookies(&res);
    assert_eq!(cookies.len(), 1, "the session stays: {cookies:?}");
    assert!(
        cookies[0].starts_with(&format!("{name}_notice=1")),
        "{cookies:?}"
    );
    let after = app.state.store.get_task(task.id).await.unwrap().unwrap();
    assert_ne!(after.status, TaskStatus::Cancelled);
}

#[tokio::test]
async fn secret_mode_unknown_session_post_still_goes_to_login() {
    let app = app().await;
    let forged = format!("{}=0000", app.state.ui.cookie());
    let page = app
        .post_form("/ui/messages", Some(&forged), "csrf=x&to=x&body=hi")
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER);
    assert_eq!(page.location.as_deref(), Some("/ui/login"));
    assert!(page.set_cookie.is_none());
}

/// A plan with lettered options: quick replies on its Needs-you card and on the task page
/// approve it, recording the choice (and any note) as the approval note.
#[tokio::test]
async fn plan_options_are_quick_replies_that_approve() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let task = submitted_plan(&app, &infra, "Gated work").await;
    app.state
        .tasks
        .propose_plan(
            &infra,
            task.id,
            "Do it.\n\n## Questions\n- **A** — Do it all ← recommended\n- **B** — Only the core\n"
                .into(),
            None,
        )
        .await
        .unwrap();
    let path = format!("/ui/tasks/{}", task.id);
    let page = app.get(&path, Some(&cookie)).await;
    // Each path is a primary button; the plain approval steps back to secondary.
    assert_eq!(
        select_texts(&page, "#plan .plan-quick button:not(.secondary)"),
        [
            "Approve A — Do it all ← recommended",
            "Approve B — Only the core"
        ]
    );
    assert_eq!(
        select_texts(
            &page,
            "#plan .plan-actions > form:not(.plan-quick) button.secondary"
        ),
        ["Approve as written", "Request changes"]
    );
    assert!(!page.text().contains("Approve plan"));
    let board = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(
        select_texts(
            &board,
            ".need-card[data-need=plan] .plan-quick button:not(.secondary)"
        ),
        [
            "Approve A — Do it all ← recommended",
            "Approve B — Only the core"
        ]
    );
    assert_eq!(
        select_texts(
            &board,
            ".need-card[data-need=plan] form[action$='/plan/approve']:not(.plan-quick) button.secondary"
        ),
        ["Approve as written"]
    );
    // The button's value is the option itself, so the approval note names it.
    let values: Vec<String> = board
        .html()
        .select(&Selector::parse(".need-card .plan-quick button").unwrap())
        .map(|b| b.value().attr("value").unwrap().to_string())
        .collect();
    assert_eq!(values, ["A — Do it all ← recommended", "B — Only the core"]);
    let csrf = csrf_of(&board);
    let plan = input_value(&board, ".need-card .plan-quick input[name=plan]");
    assert_eq!(
        input_value(&board, ".need-card .plan-quick input[name=choose]"),
        "1"
    );
    // The quick-reply form without a chosen option (Cmd/Ctrl+Enter in its note) approves
    // nothing, with or without a note; a note alone never approves either.
    for fields in [
        vec![("choose", "1"), ("note", "skip the UI")],
        vec![("choose", "1")],
        vec![("note", "skip the UI")],
    ] {
        let mut fields = fields;
        fields.extend([("back", "/ui/board"), ("plan", plan.as_str())]);
        let refused = app
            .post_form(
                &format!("{path}/plan/approve"),
                Some(&cookie),
                &form(&csrf, &fields),
            )
            .await;
        assert_eq!(
            refused.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{fields:?}"
        );
        assert_eq!(
            app.state.tasks.get(task.id).await.unwrap().task.status,
            TaskStatus::Planning
        );
    }
    let done = app
        .post_form(
            &format!("{path}/plan/approve"),
            Some(&cookie),
            &form(
                &csrf,
                &[
                    ("back", "/ui/board"),
                    ("plan", &plan),
                    ("option", "B — Only the core"),
                    ("note", "skip the UI"),
                ],
            ),
        )
        .await;
    assert_eq!(done.location.as_deref(), Some("/ui/board#needs-you"));
    let detail = app.state.tasks.get(task.id).await.unwrap();
    assert_eq!(detail.task.status, TaskStatus::Claimed);
    let approved = detail
        .events
        .iter()
        .rev()
        .find(|e| e.kind == axle::domain::TaskEventKind::PlanApproved)
        .unwrap();
    assert_eq!(
        approved.note.as_deref(),
        Some("B — Only the core\n\nskip the UI")
    );
    let thread = app.state.store.task_thread(task.id).await.unwrap();
    assert!(
        thread
            .last()
            .unwrap()
            .body
            .ends_with("Their choice: B — Only the core\n\nskip the UI"),
        "{:?}",
        thread.last()
    );
}

/// Explicit `options` on a plan win over lettered lines in its text: they are the path
/// buttons, and pressing one approves with it as the note. "Approve as written" approves
/// without a choice.
#[tokio::test]
async fn explicit_plan_paths_are_primary_buttons() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let task = submitted_plan(&app, &infra, "Gated work").await;
    app.state
        .tasks
        .propose_plan(
            &infra,
            task.id,
            "Pick one.\n\nA) parsed one\nB) parsed two\n".into(),
            Some(vec!["Path 1 — small".into(), "Path 2 — big".into()]),
        )
        .await
        .unwrap();
    let path = format!("/ui/tasks/{}", task.id);
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, "#plan .plan-quick button:not(.secondary)"),
        ["Approve Path 1 — small", "Approve Path 2 — big"]
    );
    let csrf = csrf_of(&page);
    let plan = input_value(&page, "#plan .plan-quick input[name=plan]");
    let done = app
        .post_form(
            &format!("{path}/plan/approve"),
            Some(&cookie),
            &form(
                &csrf,
                &[("choose", "1"), ("plan", &plan), ("option", "Path 2 — big")],
            ),
        )
        .await;
    assert_eq!(done.status, StatusCode::SEE_OTHER);
    let detail = app.state.tasks.get(task.id).await.unwrap();
    assert_eq!(detail.task.status, TaskStatus::Claimed);
    let approved = detail
        .events
        .iter()
        .rev()
        .find(|e| e.kind == axle::domain::TaskEventKind::PlanApproved)
        .unwrap();
    assert_eq!(approved.note.as_deref(), Some("Path 2 — big"));

    // "Approve as written" on a plan with paths approves with no choice.
    let other = submitted_plan(&app, &infra, "Other work").await;
    app.state
        .tasks
        .propose_plan(
            &infra,
            other.id,
            "Option A: one\nOption B: two".into(),
            None,
        )
        .await
        .unwrap();
    let path = format!("/ui/tasks/{}", other.id);
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, "#plan .plan-quick button"),
        ["Approve A — one", "Approve B — two"]
    );
    let plan = input_value(&page, "#plan .plan-quick input[name=plan]");
    let done = app
        .post_form(
            &format!("{path}/plan/approve"),
            Some(&cookie),
            &form(&csrf_of(&page), &[("plan", &plan)]),
        )
        .await;
    assert_eq!(done.status, StatusCode::SEE_OTHER);
    let detail = app.state.tasks.get(other.id).await.unwrap();
    assert_eq!(detail.task.status, TaskStatus::Claimed);
}

/// After a restart (or an expiry) an open tab's live stream reconnects with a cookie the
/// server no longer knows: it starts a fresh session, and its first event tells the page to
/// reload, so the page's CSRF token is the new session's.
#[tokio::test]
async fn live_stream_on_an_unknown_session_tells_the_page_to_reload() {
    let app = open_app(&[]).await;
    let name = app.state.ui.cookie().to_string();
    let res = app
        .router
        .clone()
        .oneshot(
            Request::get("/ui/live")
                .header(header::HOST, "127.0.0.1:7420")
                .header(header::COOKIE, format!("{name}=0000"))
                .header(header::ACCEPT, "text/event-stream")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let cookies = set_cookies(&res);
    assert!(cookies[0].starts_with(&format!("{name}=")), "{cookies:?}");
    assert!(
        !cookies[0].starts_with(&format!("{name}=0000")),
        "{cookies:?}"
    );
    let mut stream = res
        .into_body()
        .into_data_stream()
        .map(|c| String::from_utf8(c.unwrap().to_vec()).unwrap());
    let first = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .expect("a first event")
        .expect("a chunk");
    let first_event = first
        .lines()
        .find_map(|l| l.strip_prefix("event:"))
        .map(str::trim);
    assert_eq!(first_event, Some("reload"), "{first}");
    // Its data is the new session's CSRF token, which a page holding a draft adopts instead
    // of reloading.
    let fresh = cookie_pair(&cookies[0]);
    let token = first
        .lines()
        .find_map(|l| l.strip_prefix("data:"))
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    let page = app
        .send(get_host("/ui/", "127.0.0.1:7420", Some(&fresh)))
        .await;
    assert_eq!(token, csrf_of(&page), "{first}");

    // The reloaded page carries the new cookie: its stream starts no session and sends no
    // reload, so the page does not loop. It still opens with the session's token
    // (`session`), which this page already holds; a second tab still holding the old token
    // catches up from it.
    let res = app
        .router
        .clone()
        .oneshot(
            Request::get("/ui/live")
                .header(header::HOST, "127.0.0.1:7420")
                .header(header::COOKIE, &fresh)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(set_cookies(&res).is_empty(), "the session is known");
    let mut stream = res
        .into_body()
        .into_data_stream()
        .map(|c| String::from_utf8(c.unwrap().to_vec()).unwrap());
    let first = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .expect("a first event")
        .expect("a chunk");
    assert!(first.contains("event: session"), "{first}");
    assert!(first.contains(&format!("data: {token}")), "{first}");
    assert!(
        wait_for_event(&mut stream, "reload", Duration::from_millis(500))
            .await
            .is_none()
    );
}

#[test]
fn app_js_reloads_when_the_live_stream_says_the_session_was_renewed() {
    let js = include_str!("../../static/app.js");
    assert!(
        js.contains("htmx:sseOpen"),
        "listens for the stream opening"
    );
    assert!(
        js.contains("source.addEventListener(\"reload\", reloadOnRenewedSession)"),
        "reloads on the stream's reload event"
    );
    assert!(js.contains("location.reload()"));
    assert!(
        js.contains("axl-session-reload"),
        "guards against a reload loop"
    );
    // A page with a draft keeps it: no reload, the event's token replaces the old one in the
    // meta tag and in every form, and a toast says so.
    assert!(
        js.contains("source.addEventListener(\"session\", reloadOnRenewedSession)"),
        "a tab whose cookie another tab renewed catches up too"
    );
    assert!(
        js.contains("token === csrfToken()"),
        "a matching token changes nothing"
    );
    assert!(js.contains("input[type=password]") && js.contains("input[type=url]"));
    // A ticked box, another option or a cleared field is a draft too.
    assert!(js.contains("f.checked !== f.defaultChecked"));
    assert!(js.contains("o.selected !== o.defaultSelected"));
    assert!(js.contains("f.value !== f.defaultValue"));
    let branch = &js[js.find("function reloadOnRenewedSession").unwrap()..];
    let branch = &branch[..branch.find("location.reload()").unwrap()];
    assert!(branch.contains("pageHasDraft()"), "{branch}");
    assert!(branch.contains("adoptToken(token)"), "{branch}");
    assert!(branch.contains("your draft is kept"), "{branch}");
    assert!(
        branch.contains("return;"),
        "the draft branch returns before reloading"
    );
    let adopt = &js[js.find("function adoptToken").unwrap()..];
    let adopt = &adopt[..adopt.find("function reloadOnRenewedSession").unwrap()];
    assert!(adopt.contains(r#"meta[name="csrf-token"]"#), "{adopt}");
    assert!(adopt.contains(r#"input[name="csrf"]"#), "{adopt}");
}
