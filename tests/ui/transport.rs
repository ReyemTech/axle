//! UI transport (rework phase 2): boosted content-only navigation, item actions answered in
//! place, the top bar pushed over `/ui/live`, the lazy Needs you strip and the preload
//! extension.

use super::*;

/// A request as htmx sends it: `boosted` for a link or form under `hx-boost`.
fn hx(
    req: axum::http::request::Builder,
    cookie: &str,
    boosted: bool,
) -> axum::http::request::Builder {
    let req = req
        .header(header::COOKIE, cookie)
        .header("HX-Request", "true")
        .header("HX-Current-URL", "http://localhost/ui/board");
    if boosted {
        req.header("HX-Boosted", "true")
    } else {
        req
    }
}

async fn send_full(app: &App, req: Request<Body>) -> (axum::http::HeaderMap, Page) {
    let res = app.router.clone().oneshot(req).await.unwrap();
    let headers = res.headers().clone();
    let status = res.status();
    let location = headers
        .get(header::LOCATION)
        .map(|v| v.to_str().unwrap().to_string());
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (
        headers,
        Page {
            status,
            location,
            set_cookie: None,
            body: String::from_utf8(bytes.to_vec()).unwrap(),
        },
    )
}

/// A plan waiting on the human, so there is a Needs you card.
async fn one_need(app: &App) -> Task {
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let t = app.task(&a, "Rotate the key", None).await;
    app.claim(&a, t.id).await;
    block(
        app,
        &a,
        t.id,
        "which key?",
        WaitingOn::Human,
        "say which key",
    )
    .await;
    t
}

#[tokio::test]
async fn boosted_navigation_renders_only_the_content() {
    let app = app().await;
    let cookie = app.login().await;
    one_need(&app).await;
    for path in [
        "/ui/board",
        "/ui/",
        "/ui/needs",
        "/ui/activity?view=finished",
        "/ui/settings",
    ] {
        let full = app.get(path, Some(&cookie)).await;
        assert_eq!(full.status, StatusCode::OK, "{path}");
        assert!(full.body.contains("<!doctype html>"), "{path}");
        assert!(full.body.contains("data-component=\"topbar\""), "{path}");
        assert!(full.body.contains("hx-boost=\"true\""), "{path}");

        let req = hx(Request::get(path), &cookie, true)
            .body(Body::empty())
            .unwrap();
        let (headers, part) = send_full(&app, req).await;
        assert_eq!(part.status, StatusCode::OK, "{path}");
        assert!(!part.body.contains("<html"), "{path}: {}", part.body);
        assert!(!part.body.contains("data-component=\"topbar\""), "{path}");
        assert!(!part.body.contains("id=\"pulse\""), "{path}");
        assert!(!part.body.contains("sse-connect"), "{path}");
        assert!(part.body.contains("<title>"), "{path}");
        assert!(part.body.contains("<main id=\"main\""), "{path}");
        assert_eq!(headers["hx-retarget"], "#main");
        assert_eq!(headers["hx-reselect"], "#main");
        assert!(
            headers["hx-reswap"]
                .to_str()
                .unwrap()
                .starts_with("outerHTML"),
            "{path}"
        );
    }

    // The current tab rides on <main> for the kept bar.
    let req = hx(Request::get("/ui/board"), &cookie, true)
        .body(Body::empty())
        .unwrap();
    let (_, part) = send_full(&app, req).await;
    assert!(part.body.contains("data-nav-current=\"/ui/board\""));
    // The Needs you strip does not hold the page up: it loads itself after the swap.
    assert_eq!(
        select_texts(
            &part,
            "#needs-you[hx-get=\"/ui/needs-you\"][hx-trigger=\"load, axl:refresh\"][sse-swap=\"needs-strip\"]"
        )
        .len(),
        1,
        "{}",
        part.body
    );

    // A history restore (cache miss) and a plain htmx fragment request get the full page.
    let req = hx(Request::get("/ui/board"), &cookie, true)
        .header("HX-History-Restore-Request", "true")
        .body(Body::empty())
        .unwrap();
    let (headers, restore) = send_full(&app, req).await;
    assert!(restore.body.contains("data-component=\"topbar\""));
    assert!(headers.get("hx-retarget").is_none());
}

#[tokio::test]
async fn a_boosted_error_page_is_shown_not_dropped() {
    let app = app().await;
    let cookie = app.login().await;
    let req = hx(Request::get("/ui/tasks/nope"), &cookie, true)
        .body(Body::empty())
        .unwrap();
    let (headers, page) = send_full(&app, req).await;
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(headers["hx-retarget"], "#main");
    assert!(page.body.contains("id=\"main\""), "{}", page.body);
}

#[tokio::test]
async fn a_boosted_post_that_is_not_redirected_is_not_pushed() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    // An unknown message: the handler answers with an error page, not a redirect.
    let req = hx(Request::post("/ui/inbox/nope/archive"), &cookie, true)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(form(&csrf, &[])))
        .unwrap();
    let (headers, _) = send_full(&app, req).await;
    assert_eq!(headers["hx-push-url"], "false");
}

#[tokio::test]
async fn ack_in_place_and_without_js() {
    let app = app().await;
    let (tasks, cookie, csrf) = board_with_done(&app, &["One", "Two"]).await;

    // The board's Ack button posts with htmx and swaps itself out.
    let board = app.get("/ui/board", Some(&cookie)).await;
    let hx_post = format!("form.ack[hx-post=\"/ui/tasks/{}/ack\"]", tasks[0].id);
    assert_eq!(select_texts(&board, &hx_post).len(), 1, "{hx_post}");

    let path = format!("/ui/tasks/{}/ack", tasks[0].id);
    let req = hx(Request::post(&path), &cookie, false)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(form(&csrf, &[("back", "/ui/board")])))
        .unwrap();
    let (_, page) = send_full(&app, req).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.location.is_none());
    assert!(
        page.body.contains(&format!(
            "id=\"task-{}\" hx-swap-oob=\"delete\"",
            tasks[0].id
        )),
        "{}",
        page.body
    );
    assert!(page.body.len() < 2048, "{} bytes", page.body.len());
    // The Done column's count follows, out of band: one left unseen.
    assert!(
        page.body
            .contains(r#"<span id="done-unseen" class="count" hx-swap-oob="true">1 unseen</span>"#),
        "{}",
        page.body
    );
    assert_eq!(select_texts(&board, "#done-unseen"), ["2 unseen"]);

    // Without JS: the same form posts natively and is redirected back.
    let path = format!("/ui/tasks/{}/ack", tasks[1].id);
    let page = app
        .post_form(&path, Some(&cookie), &form(&csrf, &[("back", "/ui/board")]))
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER);
    let board = app.get("/ui/board", Some(&cookie)).await;
    assert!(!board.body.contains(&format!("task-{}\"", tasks[1].id)));
}

#[tokio::test]
async fn csrf_is_enforced_on_htmx_posts() {
    let app = app().await;
    let (tasks, cookie, _) = board_with_done(&app, &["One"]).await;
    let path = format!("/ui/tasks/{}/ack", tasks[0].id);
    for boosted in [false, true] {
        let req = hx(Request::post(&path), &cookie, boosted)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("back=%2Fui%2Fboard"))
            .unwrap();
        let (_, page) = send_full(&app, req).await;
        // A boosted error is sent as 200 so htmx shows it; the action is still refused.
        if boosted {
            assert!(page.body.contains("CSRF"), "{}", page.body);
        } else {
            assert_eq!(page.status, StatusCode::FORBIDDEN);
        }
        let req = hx(Request::post(&path), &cookie, boosted)
            .header("X-CSRF-Token", "wrong")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("back=%2Fui%2Fboard"))
            .unwrap();
        let (_, page) = send_full(&app, req).await;
        assert!(page.body.contains("CSRF"), "{}", page.body);
    }
    let board = app.get("/ui/board", Some(&cookie)).await;
    assert!(
        board.body.contains(&format!("task-{}\"", tasks[0].id)),
        "still not acked"
    );
}

#[tokio::test]
async fn snooze_in_place_answers_with_an_empty_item_and_refusals_as_toasts() {
    let app = app().await;
    let cookie = app.login().await;
    one_need(&app).await;
    let page = app.get("/ui/needs", Some(&cookie)).await;
    let menu = ".need-card[data-need=\"blocked\"] .need-snooze-menu";
    assert_eq!(
        select_texts(
            &page,
            &format!("{menu}[hx-post=\"/ui/needs/hide\"][hx-swap=\"delete\"]")
        )
        .len(),
        1,
        "{}",
        page.body
    );
    let key = input_value(&page, &format!("{menu} input[name=key]"));
    let fp = input_value(&page, &format!("{menu} input[name=fingerprint]"));
    let csrf = csrf_of(&page);
    let body = form(
        &csrf,
        &[
            ("key", &key),
            ("fingerprint", &fp),
            ("for", "1h"),
            ("back", "/ui/needs"),
        ],
    );
    let req = hx(Request::post("/ui/needs/hide"), &cookie, false)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body.clone()))
        .unwrap();
    let (_, done) = send_full(&app, req).await;
    assert_eq!(done.status, StatusCode::OK);
    // No tab open: no counts kept current, so none are sent (the card goes by its own
    // `delete`).
    assert!(done.body.is_empty(), "{}", done.body);

    // A card that changed since the page showed it: nothing is swapped and a toast says why.
    let stale = form(
        &csrf,
        &[
            ("key", &key),
            ("fingerprint", "stale"),
            ("for", "1h"),
            ("back", "/ui/needs"),
        ],
    );
    let req = hx(Request::post("/ui/needs/hide"), &cookie, false)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(stale))
        .unwrap();
    let (headers, refused) = send_full(&app, req).await;
    assert_eq!(refused.status, StatusCode::OK);
    assert_eq!(headers["hx-reswap"], "none");
    assert!(
        headers["hx-trigger"].to_str().unwrap().contains("toast"),
        "{headers:?}"
    );
}

#[tokio::test]
async fn the_strip_ships_counts_and_loads_its_rows_on_open() {
    let app = app().await;
    let cookie = app.login().await;
    one_need(&app).await;
    for path in ["/ui/board"] {
        let page = app.get(path, Some(&cookie)).await;
        assert_eq!(
            select_texts(&page, "#needs-you .needs-head .count"),
            ["1"],
            "{path}"
        );
        assert!(
            select_texts(&page, "#needs-you .need-row[data-need]").is_empty(),
            "{path}"
        );
        assert_eq!(
            select_texts(
                &page,
                "#needs-you ul.need-rows[hx-get=\"/ui/needs-you/rows\"][hx-trigger=\"toggle once from:closest details\"]"
            )
            .len(),
            1,
            "{path}"
        );
    }
    // Opening it fetches the rows, with forms sending the human back to the page it is on.
    let req = hx(Request::get("/ui/needs-you/rows"), &cookie, false)
        .header("HX-Current-URL", "http://localhost/ui/")
        .body(Body::empty())
        .unwrap();
    let (_, rows) = send_full(&app, req).await;
    assert_eq!(rows.status, StatusCode::OK);
    assert!(
        rows.body
            .trim_start()
            .starts_with("<ul class=\"need-rows\">"),
        "{}",
        rows.body
    );
    assert!(rows.body.contains("Rotate the key"));
    assert!(!rows.body.contains("<html"));
}

#[tokio::test]
async fn the_top_bar_is_pushed_once_for_every_tab() {
    let app = app().await;
    let cookie = app.login().await;
    let other = app.login().await;
    let mut one = open_live(&app, &cookie).await;
    let mut two = open_live(&app, &other).await;
    // The first stream starts the hub; let it settle before the event.
    past_the_pulse_gap().await;
    one_need(&app).await;
    // The first event's counts go out at once; the rest of the burst follows within the gap.
    let a = pulse_needing(&mut one, "1").await;
    let b = pulse_needing(&mut two, "1").await;
    assert_eq!(need_of(&b).as_deref(), Some("1"), "{b}");
    assert!(a.contains("id=\"tab-need-count\""), "{a}");
    assert!(a.contains("hx-swap-oob"), "{a}");
    assert!(!a.contains('\n'));
    // The strip's summary rides along, with no token and no rows.
    let strip = wait_for_event(&mut one, "needs-strip", Duration::from_secs(4))
        .await
        .expect("strip summary");
    assert!(strip.contains("sse-swap=\"needs-strip\""), "{strip}");
    assert!(!strip.contains("name=\"csrf\""), "{strip}");
    assert!(!strip.contains("Rotate the key"), "{strip}");

    // The fragment is the owner's counts: a signed-out stream gets nothing.
    let res = app
        .router
        .clone()
        .oneshot(Request::get("/ui/live").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_ne!(res.status(), StatusCode::OK);
}

#[tokio::test]
async fn open_tabs_share_one_computation_of_the_counts() {
    let app = app().await;
    let cookie = app.login().await;
    let store_calls = |h: &axum::http::HeaderMap| -> String {
        let t = h["server-timing"].to_str().unwrap();
        t.split("desc=\"")
            .nth(1)
            .unwrap()
            .split(' ')
            .next()
            .unwrap()
            .to_string()
    };
    // No tab open: each request computes the counts itself.
    let get = |path: &'static str| {
        let req = Request::get(path)
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap();
        send_full(&app, req)
    };
    let (h, _) = get("/ui/pulse").await;
    assert_ne!(store_calls(&h), "0");
    // With a tab open, the hub's computation answers the top bar and the strip while
    // nothing changes.
    let mut tab = open_live(&app, &cookie).await;
    wait_for_event(&mut tab, "pulse", Duration::from_secs(4))
        .await
        .expect("first push");
    let (h, _) = get("/ui/pulse").await;
    // Only the request's session read (UI sessions live in the database).
    assert_eq!(store_calls(&h), "1");
    // A change: the next request computes again, and the tab is told the cards changed.
    past_the_pulse_gap().await;
    one_need(&app).await;
    let (h, p) = get("/ui/pulse").await;
    assert_ne!(store_calls(&h), "0");
    assert_eq!(need_of(&p.body).as_deref(), Some("1"), "{}", p.body);
    wait_for_event(&mut tab, "needs-changed", Duration::from_secs(4))
        .await
        .expect("needs-changed");
    // The Needs you page re-fetches on that, not on every event.
    let page = app.get("/ui/needs", Some(&cookie)).await;
    let trigger = page
        .html()
        .select(&Selector::parse("section#needs-you").unwrap())
        .next()
        .unwrap()
        .value()
        .attr("hx-trigger")
        .unwrap()
        .to_string();
    assert!(trigger.starts_with("sse:needs-changed"), "{trigger}");
    assert!(!trigger.contains("sse:overview"), "{trigger}");

    // Snoozing in place answers with the counts it leaves, out of band, and every tab gets
    // the recomputed counts pushed.
    let menu = ".need-card[data-need=\"blocked\"] .need-snooze-menu";
    let key = input_value(&page, &format!("{menu} input[name=key]"));
    let fp = input_value(&page, &format!("{menu} input[name=fingerprint]"));
    let body = form(
        &csrf_of(&page),
        &[
            ("key", &key),
            ("fingerprint", &fp),
            ("for", "1h"),
            ("back", "/ui/needs"),
        ],
    );
    let req = hx(Request::post("/ui/needs/hide"), &cookie, false)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body))
        .unwrap();
    let (h, done) = send_full(&app, req).await;
    assert_eq!(done.status, StatusCode::OK);
    assert!(
        done.body
            .contains(r#"<div id="pulse" hx-swap-oob="innerHTML">"#),
        "{}",
        done.body
    );
    assert_eq!(need_of(&done.body).as_deref(), Some("0"), "{}", done.body);
    assert!(
        done.body.contains(r#"id="tab-need-count""#),
        "{}",
        done.body
    );
    assert!(done.body.len() < 2048, "{} bytes", done.body.len());
    let calls: u32 = store_calls(&h).parse().unwrap();
    // Its own four, plus the request's session read.
    assert!(calls <= 5, "snooze made {calls} store calls");
    pulse_needing(&mut tab, "0").await;
}

#[tokio::test]
async fn a_new_stream_starts_with_the_latest_counts() {
    let app = app().await;
    let cookie = app.login().await;
    let mut one = open_live(&app, &cookie).await;
    past_the_pulse_gap().await;
    one_need(&app).await;
    pulse_needing(&mut one, "1").await;
    // A reconnecting tab receives the latest push at once, without a new event.
    let mut again = open_live(&app, &cookie).await;
    let p = wait_for_event(&mut again, "pulse", Duration::from_secs(1))
        .await
        .expect("latest pulse");
    assert_eq!(need_of(&p).as_deref(), Some("1"), "{p}");
}

#[tokio::test]
async fn the_preload_extension_is_served_and_used() {
    let app = app().await;
    let cookie = app.login().await;
    let page = app.get("/ui/board", Some(&cookie)).await;
    let src = page
        .html()
        .select(&Selector::parse("script[src*=\"htmx-ext-preload\"]").unwrap())
        .next()
        .and_then(|s| s.value().attr("src").map(str::to_string))
        .expect("preload script tag");
    let js = app.get(&src, None).await;
    assert_eq!(js.status, StatusCode::OK);
    assert!(js.body.contains("htmx.defineExtension('preload'"), "served");
    assert!(page.body.contains("hx-ext=\"sse, preload\""));
    assert_eq!(
        select_texts(&page, "nav.tabs[preload=\"mousedown\"]").len(),
        1,
        "nav links preload on mousedown"
    );
    // Pause and Log out change the bar itself, so they reload the page.
    assert_eq!(
        select_texts(&page, "form.logout[hx-boost=\"false\"]").len(),
        1
    );
}

#[tokio::test]
async fn the_closed_strip_links_to_its_cards_without_js() {
    let app = app().await;
    let cookie = app.login().await;
    one_need(&app).await;
    for path in ["/ui/board"] {
        let page = app.get(path, Some(&cookie)).await;
        assert_eq!(
            select_texts(
                &page,
                "#needs-you ul.need-rows .need-rows-fallback a[href=\"/ui/needs\"]"
            ),
            ["Show every card on the Needs you page"],
            "{path}"
        );
    }
    // The link is a plain page with every card and its actions.
    let needs = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(needs.status, StatusCode::OK);
    assert!(needs.body.contains("<!doctype html>"));
    assert_eq!(
        select_texts(&needs, ".need-card[data-need=\"blocked\"] .card-title"),
        ["Rotate the key"]
    );
    assert!(!select_texts(&needs, ".need-card .need-snooze-menu button").is_empty());
}

#[tokio::test]
async fn theme_changes_reload_the_whole_page() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    // The theme row saves on change like every row ...
    let page = app.get("/ui/settings", Some(&cookie)).await;
    assert_eq!(
        page.attrs("li[id=\"setting-ui.theme\"]", "hx-post"),
        ["/ui/settings/set"]
    );
    // ... and a changed theme answers HX-Refresh: `<html data-theme>` is outside the
    // boosted `<main>`, so only a reload repaints it. Another key, or no change, does not.
    let save = |key: &'static str, value: &'static str| {
        hx(Request::post("/ui/settings/set"), &cookie, false)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(form(
                &csrf,
                &[("scope", "user"), ("key", key), ("value", value)],
            )))
            .unwrap()
    };
    let (headers, page) = send_full(&app, save("ui.theme", "dark")).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(headers.get("hx-refresh").unwrap(), "true");
    let (headers, _) = send_full(&app, save("ui.theme", "dark")).await;
    assert!(headers.get("hx-refresh").is_none());
    let (headers, _) = send_full(&app, save("ui.board_column_cap", "9")).await;
    assert!(headers.get("hx-refresh").is_none());
}

#[tokio::test]
async fn density_links_are_not_boosted() {
    // app.js rewrites their href on click to keep expanded columns; a boosted link would
    // request the href htmx captured earlier and collapse them.
    let app = app().await;
    let cookie = app.login().await;
    let board = app.get("/ui/board", Some(&cookie)).await;
    assert_eq!(
        select_texts(&board, "a[data-density-link][hx-boost=\"false\"]"),
        ["Detailed", "Compact"]
    );
    assert!(select_texts(&board, "a[data-density-link]:not([hx-boost=\"false\"])").is_empty());
}

#[tokio::test]
async fn an_htmx_request_that_starts_a_session_reloads_the_page() {
    // No sign-in: an unknown cookie (a restart, an expiry) starts a fresh session whose token
    // the open page does not have, so htmx is told to reload it.
    let app = open_app(&[("AXL_UI_AUTH", "none")]).await;
    let host = "127.0.0.1:7420";
    for boosted in [true, false] {
        let mut req = Request::get("/ui/board")
            .header(header::HOST, host)
            .header(header::COOKIE, "axl_ui_gone=stale")
            .header("HX-Request", "true");
        if boosted {
            req = req.header("HX-Boosted", "true");
        }
        let (headers, page) = send_full(&app, req.body(Body::empty()).unwrap()).await;
        assert_eq!(page.status, StatusCode::OK);
        assert!(headers.contains_key(header::SET_COOKIE), "a fresh session");
        assert_eq!(headers["hx-refresh"], "true", "boosted: {boosted}");
    }
    // A plain page load with a fresh session renders its own token: no reload needed.
    let (headers, page) = send_full(&app, get_host("/ui/board", host, None)).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(headers.get("hx-refresh").is_none());
    // Nor does an htmx request in a session the server knows.
    let cookie = cookie_pair(headers[header::SET_COOKIE].to_str().unwrap());
    let req = Request::get("/ui/board")
        .header(header::HOST, host)
        .header(header::COOKIE, &cookie)
        .header("HX-Request", "true")
        .header("HX-Boosted", "true")
        .body(Body::empty())
        .unwrap();
    let (headers, _) = send_full(&app, req).await;
    assert!(headers.get("hx-refresh").is_none());
}

#[test]
fn a_kept_filter_fetches_every_card_after_a_boosted_swap() {
    // The top bar's filter survives boosted navigation; the new page's capped columns are
    // refetched uncapped when it is in use (static/app.js, htmx:afterSettle on #main).
    let js = include_str!("../../static/app.js");
    let start = js
        .find("document.addEventListener(\"htmx:afterSettle\", function")
        .expect("afterSettle handler");
    let handler = &js[start..start + js[start..].find("});").unwrap()];
    assert!(handler.contains("e.target.id === \"main\""), "{handler}");
    assert!(handler.contains("fetchedAll = false"), "{handler}");
    assert!(
        handler.contains("if (searchQuery() !== \"\") refetchForSearch();"),
        "{handler}"
    );
}

#[test]
fn a_boosted_link_to_snoozed_opens_its_lists() {
    // `/ui/needs#snoozed` reached by a boosted link fires no hashchange: the #main settle
    // handler opens the snoozed lists itself.
    let js = include_str!("../../static/app.js");
    let start = js
        .find("document.addEventListener(\"htmx:afterSettle\", function")
        .expect("afterSettle handler");
    let handler = &js[start..start + js[start..].find("});").unwrap()];
    assert!(
        handler.contains("if (window.location.hash === \"#snoozed\") openSnoozed();"),
        "{handler}"
    );
    assert!(js.contains("function openSnoozed()"));
}

// ---------------------------------------------------------------- live counters

#[tokio::test]
async fn a_hide_in_one_tab_pushes_the_counts_to_another() {
    let app = app().await;
    let cookie = app.login().await;
    let other = app.login().await;
    let mut tab_b = open_live(&app, &other).await;
    past_the_pulse_gap().await;
    one_need(&app).await;
    pulse_needing(&mut tab_b, "1").await;
    // Tab A dismisses the card; tab B is pushed a pulse with the new count, which its
    // counters sink follows.
    let page = app.get("/ui/needs", Some(&cookie)).await;
    let menu = ".need-card[data-need=\"blocked\"] .need-snooze-menu";
    let body = form(
        &csrf_of(&page),
        &[
            (
                "key",
                &input_value(&page, &format!("{menu} input[name=key]")),
            ),
            (
                "fingerprint",
                &input_value(&page, &format!("{menu} input[name=fingerprint]")),
            ),
            ("for", "dismiss"),
            ("back", "/ui/needs"),
        ],
    );
    let done = hx_from(
        &app,
        "POST",
        "/ui/needs/hide",
        &cookie,
        "/ui/needs",
        Some(body),
    )
    .await;
    assert_eq!(oob(&done, "needs-count-blocked").as_deref(), Some("0"));
    pulse_needing(&mut tab_b, "0").await;
    let counters = counters_from(&app, &other, "/ui/needs").await;
    assert_eq!(
        oob(&counters, "needs-count-dismissed").as_deref(),
        Some("1")
    );
    assert_eq!(oob(&counters, "tab-need-count").as_deref(), Some(""));
}

#[tokio::test]
async fn the_counters_follow_the_page_and_its_scope() {
    let app = app().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let web = app.agent(WEB_APP, "mini", "codex").await;
    for (by, title) in [(&infra, "infra"), (&web, "web one"), (&web, "web two")] {
        let t = app.task(by, title, None).await;
        app.claim(by, t.id).await;
        block(&app, by, t.id, "which?", WaitingOn::Human, "say").await;
    }
    let cookie = app.login().await;
    let pid = infra.agent.project_id.unwrap();

    // The Needs you page, scoped: that project's counts, and only that page's ids.
    let c = counters_from(&app, &cookie, &format!("/ui/needs?project={pid}")).await;
    assert_eq!(oob(&c, "needs-count-blocked").as_deref(), Some("1"));
    assert_eq!(oob(&c, "needs-count-snoozed").as_deref(), Some("0"));
    assert_eq!(oob(&c, "tab-need-count").as_deref(), Some("3"));
    for absent in ["needs-strip-count", "home-needs-count", "activity-unread"] {
        assert!(oob(&c, absent).is_none(), "{absent}: {}", c.body);
    }
    let c = counters_from(&app, &cookie, "/ui/needs").await;
    assert_eq!(oob(&c, "needs-count-blocked").as_deref(), Some("3"));
    // Behind a prefix too; and a project no longer known is not All projects.
    let c = counters_from(&app, &cookie, "/axle/ui/needs").await;
    assert_eq!(oob(&c, "needs-count-blocked").as_deref(), Some("3"));
    let c = counters_from(&app, &cookie, "/ui/needs?project=gone").await;
    assert!(oob(&c, "needs-count-blocked").is_none(), "{}", c.body);
    assert_eq!(oob(&c, "needs-count-snoozed").as_deref(), Some("0"));
    // The board: the strip's count (every project, as the strip shows it).
    let c = counters_from(&app, &cookie, &format!("/ui/board?project={pid}")).await;
    assert_eq!(oob(&c, "needs-strip-count").as_deref(), Some("3"));
    assert!(oob(&c, "needs-count-blocked").is_none(), "{}", c.body);
    // Home: its Needs you count in scope.
    let c = counters_from(&app, &cookie, &format!("/ui/?project={pid}")).await;
    assert_eq!(oob(&c, "home-needs-count").as_deref(), Some("1"));
    // Activity: For you's unread count.
    let c = counters_from(&app, &cookie, "/ui/activity?view=all").await;
    assert_eq!(oob(&c, "activity-unread").as_deref(), Some(""));
    // Another page: only the top bar's.
    let c = counters_from(&app, &cookie, "/ui/settings").await;
    assert!(oob(&c, "tab-need-count").is_some(), "{}", c.body);
    assert!(!c.body.contains("needs-count-"), "{}", c.body);

    // The page names the scope it was rendered in, to the sink and in its forms' `back`; the
    // counts follow it, not `HX-Current-URL` nor a scope remembered since.
    let page = app
        .get(&format!("/ui/needs?project={pid}"), Some(&cookie))
        .await;
    let sink = page.attrs("#counters", "hx-get").remove(0);
    assert!(sink.contains("&page=/ui/needs%3Fproject%3D"), "{sink}");
    let c = hx_from(
        &app,
        "GET",
        &format!("{sink}&kind=blocked"),
        &cookie,
        "/ui/needs",
        None,
    )
    .await;
    assert_eq!(oob(&c, "needs-count-blocked").as_deref(), Some("1"));
    let mut tab = open_live(&app, &cookie).await;
    pulse_needing(&mut tab, "3").await;
    let menu = ".need-card[data-need=\"blocked\"] .need-snooze-menu";
    let back = input_value(&page, &format!("{menu} input[name=back]"));
    assert!(back.starts_with("/ui/needs?project="), "{back}");
    let body = form(
        &csrf_of(&page),
        &[
            (
                "key",
                &input_value(&page, &format!("{menu} input[name=key]")),
            ),
            (
                "fingerprint",
                &input_value(&page, &format!("{menu} input[name=fingerprint]")),
            ),
            ("for", "dismiss"),
            ("back", &back),
        ],
    );
    let done = hx_from(
        &app,
        "POST",
        "/ui/needs/hide",
        &cookie,
        "/ui/needs",
        Some(body),
    )
    .await;
    assert_eq!(oob(&done, "needs-count-blocked").as_deref(), Some("0"));
    assert_eq!(oob(&done, "tab-need-count").as_deref(), Some("2"));
}

#[tokio::test]
async fn every_live_page_has_the_counters_sink_outside_its_draft_regions() {
    let app = app().await;
    one_need(&app).await;
    let cookie = app.login().await;
    for path in ["/ui/needs", "/ui/board", "/ui/activity", "/ui/"] {
        let page = app.get(path, Some(&cookie)).await;
        let sink = "main #counters[hx-get^=\"/ui/counters\"][hx-swap=\"none\"]";
        assert_eq!(select_texts(&page, sink).len(), 1, "{path}");
        assert_eq!(
            page.attrs("#counters", "hx-trigger"),
            ["sse:pulse delay:150ms"],
            "{path}"
        );
        assert!(
            select_texts(&page, "[data-keep-drafts] #counters").is_empty(),
            "{path}"
        );
    }
}

#[tokio::test]
async fn an_agent_event_pushes_a_pulse_and_the_counters_follow() {
    let app = app().await;
    let cookie = app.login().await;
    let mut tab = open_live(&app, &cookie).await;
    wait_for_event(&mut tab, "pulse", Duration::from_secs(4))
        .await
        .expect("first push");
    past_the_pulse_gap().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let t = app.task(&a, "Rotate the key", None).await;
    app.claim(&a, t.id).await;
    block(&app, &a, t.id, "which key?", WaitingOn::Human, "say").await;
    pulse_needing(&mut tab, "1").await;
    let c = counters_from(&app, &cookie, "/ui/needs").await;
    assert_eq!(oob(&c, "needs-count-blocked").as_deref(), Some("1"));
    let c = counters_from(&app, &cookie, "/ui/").await;
    assert_eq!(oob(&c, "home-needs-count").as_deref(), Some("1"));
    // The agent cancels it: the card goes, and so do the counts.
    past_the_pulse_gap().await;
    app.state
        .tasks
        .cancel(Caller::Agent(&a), t.id)
        .await
        .unwrap();
    pulse_needing(&mut tab, "0").await;
    let c = counters_from(&app, &cookie, "/ui/").await;
    assert_eq!(oob(&c, "home-needs-count").as_deref(), Some("0"));
    let c = counters_from(&app, &cookie, "/ui/board").await;
    assert!(oob(&c, "needs-strip-count").is_none(), "{}", c.body);
}

#[tokio::test]
async fn a_group_emptied_elsewhere_gets_its_zero_from_the_sink() {
    let app = app().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let t = app.task(&a, "Rotate the key", None).await;
    app.claim(&a, t.id).await;
    block(&app, &a, t.id, "which key?", WaitingOn::Human, "say").await;
    urgent_to_human(&app, &a, "A question").await;
    let cookie = app.login().await;
    let other = app.login().await;
    let mut tab_b = open_live(&app, &other).await;
    pulse_needing(&mut tab_b, "2").await;
    // Tab A (say, with a reply being written, which holds back its region's refresh) shows
    // both groups; each names its kind for the sink, which includes them.
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(
        page.attrs("#needs-you [data-counter]", "value"),
        ["blocked", "reply"]
    );
    assert_eq!(page.attrs("#counters", "hx-include"), ["[data-counter]"]);
    // The agent resolves the last card of a kind: the next pulse's counters give it 0.
    past_the_pulse_gap().await;
    app.state
        .tasks
        .cancel(Caller::Agent(&a), t.id)
        .await
        .unwrap();
    pulse_needing(&mut tab_b, "1").await;
    let c = counters_from(&app, &other, "/ui/needs").await;
    // Without the page's kinds, a kind with no card left is not known.
    assert!(oob(&c, "needs-count-blocked").is_none(), "{}", c.body);
    let sink = hx_from(
        &app,
        "GET",
        "/ui/counters?kinds=&kind=blocked&kind=reply",
        &other,
        "/ui/needs",
        None,
    )
    .await;
    assert_eq!(oob(&sink, "needs-count-blocked").as_deref(), Some("0"));
    assert_eq!(sink.attrs("#needs-count-blocked", "data-empty").len(), 1);
    assert_eq!(oob(&sink, "needs-count-reply").as_deref(), Some("1"));
    // A page with no groups sends none, and gets no kind back.
    let none = hx_from(
        &app,
        "GET",
        "/ui/counters?kinds=",
        &other,
        "/ui/needs",
        None,
    )
    .await;
    assert!(!none.body.contains("needs-count-reply"), "{}", none.body);
    assert_eq!(oob(&none, "needs-count-snoozed").as_deref(), Some("0"));
}

#[tokio::test]
async fn an_unscoped_page_keeps_counting_all_projects_after_a_scope_is_remembered() {
    let app = app().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let web = app.agent(WEB_APP, "mini", "codex").await;
    for (by, title) in [(&infra, "infra"), (&web, "web one")] {
        let t = app.task(by, title, None).await;
        app.claim(by, t.id).await;
        block(&app, by, t.id, "which?", WaitingOn::Human, "say").await;
    }
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    // Tab A opens Needs you and Home with no scope remembered: All projects, said explicitly
    // to its sink and its item forms.
    let needs = app.get("/ui/needs", Some(&cookie)).await;
    let needs_sink = needs.attrs("#counters", "hx-get").remove(0);
    assert!(
        needs_sink.ends_with("&page=/ui/needs%3Fproject%3D"),
        "{needs_sink}"
    );
    assert_eq!(
        needs.attrs("#counters-page", "value"),
        ["/ui/needs?project="]
    );
    let include = needs.attrs("form[hx-post=\"/ui/needs/hide\"]", "hx-include");
    assert!(!include.is_empty() && include.iter().all(|i| i == "#counters-page"));
    let home = app.get("/ui/", Some(&cookie)).await;
    let home_sink = home.attrs("#counters", "hx-get").remove(0);
    assert!(
        home_sink.ends_with("&page=/ui/%3Fproject%3D"),
        "{home_sink}"
    );
    // Tab B remembers the infra project.
    let pid = infra.agent.project_id.unwrap();
    let (_, cookies) = super::nav::post_cookies(
        &app,
        "/ui/scope",
        &cookie,
        &form(&csrf, &[("project", &pid.to_string())]),
        "http://localhost/ui/board",
    )
    .await;
    let scoped = format!("{cookie}; {}", super::nav::scope_pair(&cookies));
    // Tab A's sinks still count every project.
    let c = hx_from(
        &app,
        "GET",
        &format!("{needs_sink}&kind=blocked"),
        &scoped,
        "/ui/needs",
        None,
    )
    .await;
    assert_eq!(oob(&c, "needs-count-blocked").as_deref(), Some("2"));
    let c = hx_from(&app, "GET", &home_sink, &scoped, "/ui/", None).await;
    assert_eq!(oob(&c, "home-needs-count").as_deref(), Some("2"));
    // So does an item action's answer from it.
    let mut tab = open_live(&app, &scoped).await;
    pulse_needing(&mut tab, "2").await;
    let menu = ".need-card[data-need=\"blocked\"] .need-snooze-menu";
    let body = form(
        &csrf,
        &[
            (
                "key",
                &input_value(&needs, &format!("{menu} input[name=key]")),
            ),
            (
                "fingerprint",
                &input_value(&needs, &format!("{menu} input[name=fingerprint]")),
            ),
            ("for", "dismiss"),
            ("back", "/ui/needs"),
            ("counters_page", "/ui/needs?project="),
        ],
    );
    let done = hx_from(
        &app,
        "POST",
        "/ui/needs/hide",
        &scoped,
        "/ui/needs",
        Some(body),
    )
    .await;
    assert_eq!(oob(&done, "needs-count-blocked").as_deref(), Some("1"));
    // A page opened in the remembered scope names that scope.
    let page = app.get("/ui/needs", Some(&scoped)).await;
    let own = page.attrs("#counters-page", "value").remove(0);
    assert!(
        own.starts_with("/ui/needs?project=") && own.len() > "/ui/needs?project=".len(),
        "{own}"
    );
}

#[tokio::test]
async fn concurrent_misses_share_one_computation_of_the_counts() {
    let (app, pausing) = app_pausing().await;
    let cookie = app.login().await;
    // No tab open, so nothing is current: every request misses. Hold the first computation
    // (its unread counts, read once per computation) while two more requests arrive.
    let before = pausing.calls("human_unread_counts");
    let mut paused = pausing.pause_at("human_unread_counts");
    let get = || {
        let router = app.router.clone();
        let cookie = cookie.clone();
        tokio::spawn(async move {
            router
                .oneshot(
                    Request::get("/ui/pulse")
                        .header(header::COOKIE, cookie)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
                .status()
        })
    };
    let first = get();
    paused.reached().await;
    let others = [get(), get()];
    // Let them reach the computation in flight.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    paused.resume();
    assert_eq!(first.await.unwrap(), StatusCode::OK);
    for other in others {
        assert_eq!(other.await.unwrap(), StatusCode::OK);
    }
    assert_eq!(
        pausing.calls("human_unread_counts") - before,
        1,
        "one computation"
    );
    // A miss after it finished computes again (a finished computation is not reused
    // without a tab open).
    assert_eq!(get().await.unwrap(), StatusCode::OK);
    assert_eq!(pausing.calls("human_unread_counts") - before, 2);
}

#[tokio::test]
async fn one_snapshot_computation_at_a_time() {
    let (app, pausing) = app_pausing().await;
    let cookie = app.login().await;
    let mut tab = open_live(&app, &cookie).await;
    wait_for_event(&mut tab, "pulse", Duration::from_secs(4))
        .await
        .expect("a first push");
    // An event starts the hub's computation; hold it at its unread counts (read once per
    // computation).
    let before = pausing.calls("human_unread_counts");
    let mut paused = pausing.pause_at("human_unread_counts");
    let event = || {
        app.state.bus.publish(axle::events::Event::WakeRequested {
            session: axle::domain::SessionId::new(),
            task: None,
            trigger: axle::domain::WakeTrigger::DirectMessage,
            text: "wake".into(),
            steer_ok: false,
            id: None,
            model: None,
        })
    };
    event().await.unwrap();
    paused.reached().await;
    let get = || {
        let router = app.router.clone();
        let cookie = cookie.clone();
        tokio::spawn(async move {
            router
                .oneshot(
                    Request::get("/ui/counters")
                        .header(header::COOKIE, cookie)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
                .status()
        })
    };
    let mut requests = Vec::new();
    for _ in 0..3 {
        event().await.unwrap();
        requests.push(get());
    }
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(
        pausing.calls("human_unread_counts") - before,
        1,
        "no computation beside the held one"
    );
    paused.resume();
    for r in requests {
        assert_eq!(r.await.unwrap(), StatusCode::OK);
    }
    let total = pausing.calls("human_unread_counts") - before;
    assert!(total <= 2, "{total} computations for three requests");
}

/// `app` with the shared counts kept warm between pages, as in production.
fn warm(app: App) -> App {
    let state = app.state.clone().with_timing(axle::http::Timing {
        pulse_warm_for: axle::ui::transport::PULSE_WARM_FOR,
        ..app.state.timing
    });
    App {
        router: router(state.clone()),
        state,
        ..app
    }
}

/// A request's own store calls (`Server-Timing`).
fn own_calls(h: &axum::http::HeaderMap) -> u32 {
    let t = h["server-timing"].to_str().unwrap();
    t.split("desc=\"")
        .nth(1)
        .unwrap()
        .split(' ')
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

#[tokio::test]
async fn a_warm_full_page_shows_a_write_at_once() {
    let app = warm(app().await);
    let cookie = app.login().await;
    let get = |path: &'static str| {
        let req = Request::get(path)
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap();
        send_full(&app, req)
    };
    // No tab open: the first full page computes the counts and keeps them warm.
    let (_, page) = get("/ui/").await;
    assert_eq!(need_of(&page.body).as_deref(), Some("0"), "{}", page.body);
    // A write through the service publishes an event: the next full page shows it at once.
    one_need(&app).await;
    let (_, page) = get("/ui/").await;
    assert_eq!(need_of(&page.body).as_deref(), Some("1"), "{}", page.body);
    // Nothing changed since: the top bar reads the warm snapshot (only the session read).
    let (h, pulse) = get("/ui/pulse").await;
    assert_eq!(need_of(&pulse.body).as_deref(), Some("1"), "{}", pulse.body);
    assert_eq!(own_calls(&h), 1);
}

#[tokio::test]
async fn the_page_after_a_post_recomputes_the_counts() {
    let app = warm(app().await);
    let cookie = app.login().await;
    one_need(&app).await;
    let needs = app.get("/ui/needs", Some(&cookie)).await;
    let menu = ".need-card[data-need=\"blocked\"] .need-snooze-menu";
    let key = input_value(&needs, &format!("{menu} input[name=key]"));
    let fingerprint = input_value(&needs, &format!("{menu} input[name=fingerprint]"));
    let page = app.get("/ui/", Some(&cookie)).await;
    assert_eq!(need_of(&page.body).as_deref(), Some("1"), "{}", page.body);
    // A write straight to the store: no event, no `invalidate`.
    app.state
        .store
        .set_needs_you_hide(
            &axle::store::NeedsYouHide {
                card_key: key,
                fingerprint,
                until: None,
                created_at: app.state.clock.now(),
            },
            None,
        )
        .await
        .unwrap();
    // Without the write cookie the warm snapshot still answers (up to `PULSE_SAFETY`) ...
    let page = app.get("/ui/", Some(&cookie)).await;
    assert_eq!(need_of(&page.body).as_deref(), Some("1"), "{}", page.body);
    // ... and the full page after an owner write recomputes, then clears the cookie.
    let wrote = format!("{}_wrote", cookie.split('=').next().unwrap());
    let req = Request::get("/ui/")
        .header(header::COOKIE, format!("{cookie}; {wrote}=1"))
        .body(Body::empty())
        .unwrap();
    let (h, page) = send_full(&app, req).await;
    assert_eq!(need_of(&page.body).as_deref(), Some("0"), "{}", page.body);
    let cleared = h
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|v| v.to_str().unwrap())
        .any(|v| v.starts_with(&format!("{wrote}=;")) && v.contains("Max-Age=0"));
    assert!(cleared, "{h:?}");
}

#[tokio::test]
async fn a_successful_post_sets_the_write_cookie() {
    let app = app().await;
    let cookie = app.login().await;
    let page = app.get("/ui/settings", Some(&cookie)).await;
    let body = form(
        &csrf_of(&page),
        &[
            ("scope", "user"),
            ("key", "ui.board_column_cap"),
            ("ui.board_column_cap:value", "20"),
        ],
    );
    let req = Request::post("/ui/settings/set")
        .header(header::COOKIE, &cookie)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body))
        .unwrap();
    let (h, done) = send_full(&app, req).await;
    assert!(
        done.status.is_redirection() || done.status.is_success(),
        "{}",
        done.status
    );
    let wrote = format!("{}_wrote=1;", cookie.split('=').next().unwrap());
    let set = h
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|v| v.to_str().unwrap().to_string())
        .find(|v| v.starts_with(&wrote));
    let set = set.unwrap_or_else(|| panic!("{h:?}"));
    assert!(
        set.contains("Max-Age=5") && set.contains("HttpOnly") && set.contains("SameSite=Strict"),
        "{set}"
    );
}
