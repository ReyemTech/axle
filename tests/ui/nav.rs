//! Navigation (rework phase 3): the four primary items and More, `aria-current`, the
//! remembered project scope and its URL override, the palette's search and the Wake-ups
//! toggle behind a confirm.

use super::*;
use axle::domain::short_id;
use time::Duration;

/// `name=value` pairs from every `Set-Cookie` of a response, joined for a `Cookie` header.
pub(super) async fn post_cookies(
    app: &App,
    path: &str,
    cookie: &str,
    body: &str,
    referer: &str,
) -> (Page, Vec<String>) {
    let req = Request::post(path)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::COOKIE, cookie)
        .header(header::HOST, "localhost")
        .header(header::REFERER, referer)
        .body(Body::from(body.to_string()))
        .unwrap();
    let res = app.router.clone().oneshot(req).await.unwrap();
    let cookies: Vec<String> = res
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|v| v.to_str().unwrap().to_string())
        .collect();
    let status = res.status();
    let location = res
        .headers()
        .get(header::LOCATION)
        .map(|v| v.to_str().unwrap().to_string());
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (
        Page {
            status,
            location,
            set_cookie: None,
            body: String::from_utf8(bytes.to_vec()).unwrap(),
        },
        cookies,
    )
}

/// The scope cookie's `name=value` from a set of `Set-Cookie` values.
pub(super) fn scope_pair(cookies: &[String]) -> String {
    let c = cookies
        .iter()
        .find(|c| c.split('=').next().unwrap().ends_with("_scope"))
        .expect("scope cookie");
    cookie_pair(c)
}

#[tokio::test]
async fn nav_has_six_primary_items_and_more_with_insights_and_admin() {
    let app = app().await;
    let cookie = app.login().await;
    let page = app.get("/ui/board", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK);
    let primary: Vec<String> = select_texts(&page, "nav.tabs > a[data-nav-item]")
        .iter()
        .map(|t| t.split_whitespace().next().unwrap_or("").to_string())
        .collect();
    assert_eq!(
        primary,
        ["Home", "Needs", "Board", "Backlog", "Activity", "Chat"]
    );
    assert_eq!(
        select_texts(&page, "nav.tabs details.more > summary")[0].trim(),
        "More"
    );
    assert_eq!(select_texts(&page, ".more-group"), ["Insights", "Admin"]);
    assert_eq!(
        select_texts(&page, "ul[aria-labelledby=more-insights] a"),
        ["Usage", "Metrics", "Engine"]
    );
    assert_eq!(
        select_texts(&page, "ul[aria-labelledby=more-admin] a"),
        ["Projects", "Fleet", "Tokens", "Settings", "Approve a code"]
    );
    assert_eq!(
        select_texts(&page, ".more-menu .logout button"),
        ["Log out"]
    );
    // The old eleven tabs are gone from the row.
    assert!(select_texts(&page, "nav.tabs > a").len() == 6);
}

#[tokio::test]
async fn aria_current_marks_the_page_and_more_names_it() {
    let app = app().await;
    let cookie = app.login().await;
    let board = app.get("/ui/board", Some(&cookie)).await;
    assert_eq!(
        select_texts(&board, "nav.tabs a[aria-current=page]"),
        ["Board"]
    );
    assert!(select_texts(&board, "summary[data-current]").is_empty());
    let settings = app.get("/ui/settings", Some(&cookie)).await;
    assert_eq!(
        select_texts(&settings, "nav.tabs a[aria-current=page]"),
        ["Settings"]
    );
    assert_eq!(
        select_texts(&settings, "summary[data-current] [data-more-current]"),
        [": Settings"]
    );
    let home = app.get("/ui/", Some(&cookie)).await;
    assert_eq!(
        select_texts(&home, "nav.tabs a[aria-current=page]"),
        ["Home"]
    );
    let inbox = app.get("/ui/activity", Some(&cookie)).await;
    assert_eq!(
        select_texts(&inbox, "nav.tabs a[aria-current=page]"),
        ["Activity"]
    );
}

#[tokio::test]
async fn the_scope_is_remembered_and_the_url_wins() {
    let app = app().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let b = app.agent(WEB_APP, "mac", "claude-code").await;
    app.task(&a, "Infra only task", None).await;
    app.task(&b, "Web only task", None).await;
    let infra = a.agent.project_id.unwrap();
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let (page, cookies) = post_cookies(
        &app,
        "/ui/scope",
        &cookie,
        &form(&csrf, &[("project", &infra.to_string())]),
        "http://localhost/ui/board",
    )
    .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert_eq!(page.location.as_deref(), Some("/ui/board"));
    let both = format!("{cookie}; {}", scope_pair(&cookies));

    // Remembered: the board shows only the scoped project, and the picker selects it.
    let board = app.get("/ui/board", Some(&both)).await;
    assert!(board.body.contains("Infra only task"));
    assert!(!board.body.contains("Web only task"));
    let selected = board
        .html()
        .select(&Selector::parse("#scope-picker option[selected]").unwrap())
        .next()
        .unwrap()
        .value()
        .attr("value")
        .unwrap()
        .to_string();
    assert_eq!(selected, infra.to_string());

    // The URL wins: blank is All projects for this view.
    let all = app.get("/ui/board?project=", Some(&both)).await;
    assert!(all.body.contains("Infra only task") && all.body.contains("Web only task"));

    // A boosted navigation honours the same scope.
    let req = Request::get("/ui/board")
        .header(header::COOKIE, &both)
        .header("HX-Request", "true")
        .header("HX-Boosted", "true")
        .body(Body::empty())
        .unwrap();
    let boosted = app.send(req).await;
    assert!(boosted.body.contains("Infra only task"));
    assert!(!boosted.body.contains("Web only task"));

    // All projects forgets it; a page URL naming a project follows the new choice.
    let (page, cookies) = post_cookies(
        &app,
        "/ui/scope",
        &both,
        &form(&csrf, &[("project", "")]),
        &format!("http://localhost/ui/board?project={infra}&priority=high"),
    )
    .await;
    assert_eq!(page.location.as_deref(), Some("/ui/board?priority=high"));
    assert!(
        cookies
            .iter()
            .any(|c| c.contains("_scope=;") && c.contains("Max-Age=0"))
    );
}

#[tokio::test]
async fn scope_navigation_shows_five_recent_projects_all_and_an_out_of_rank_current_project() {
    let app = app().await;
    let cookie = app.login().await;
    let projects = [
        ("github.com/acme/a-old", 0),
        ("github.com/acme/b-tie", 1),
        ("github.com/acme/c-tie", 1),
        ("github.com/acme/d-new", 2),
        ("github.com/acme/e-newer", 3),
        ("github.com/acme/f-newest", 4),
    ];
    let mut old_id = None;
    let mut last_minute = 0;
    for (key, minute) in projects {
        if minute > last_minute {
            app.clock.advance(Duration::minutes(minute - last_minute));
            last_minute = minute;
        }
        let agent = app.agent(key, "mac", "claude-code").await;
        let task = app
            .task(&agent, key.rsplit('/').next().unwrap(), None)
            .await;
        if minute == 0 {
            old_id = Some(task.project_id);
        }
    }
    let old_id = old_id.unwrap();
    let csrf = csrf_for(&app, &cookie).await;
    let (_, cookies) = post_cookies(
        &app,
        "/ui/scope",
        &cookie,
        &form(&csrf, &[("project", &old_id.to_string())]),
        "http://localhost/ui/board",
    )
    .await;
    let scoped_cookie = format!("{cookie}; {}", scope_pair(&cookies));
    let page = app.get("/ui/board", Some(&scoped_cookie)).await;
    // Before typing the picker shows Recent: All, the five most active projects, and the
    // current project outside them.
    assert_eq!(
        select_texts(&page, "#scope-picker option[data-initial]"),
        [
            "All projects",
            "acme › f-newest",
            "acme › e-newer",
            "acme › d-new",
            "acme › b-tie",
            "acme › c-tie",
            "acme › a-old",
        ]
    );
    assert!(
        page.html()
            .select(&Selector::parse(".scope-switches").unwrap())
            .next()
            .is_none()
    );
    let doc = page.html();
    let selected = doc
        .select(&Selector::parse("#scope-picker option[selected]").unwrap())
        .next()
        .unwrap()
        .value()
        .attr("value")
        .unwrap()
        .to_string();
    assert_eq!(selected, old_id.to_string());
    assert_eq!(
        select_texts(&page, "#scope-picker option").len(),
        7,
        "every project once"
    );
}

#[tokio::test]
async fn changing_the_scope_restarts_history_pagination() {
    let app = app().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let b = app.agent(WEB_APP, "mac", "claude-code").await;
    let t = app.task(&a, "Infra task", None).await;
    let infra = a.agent.project_id.unwrap();
    let web = b.agent.project_id.unwrap();
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    // A cursor from the old project would page the new one from the wrong place.
    let (page, _) = post_cookies(
        &app,
        "/ui/scope",
        &cookie,
        &form(&csrf, &[("project", &web.to_string())]),
        &format!(
            "http://localhost/ui/activity?view=finished&project={infra}&q=x&after={}",
            t.id
        ),
    )
    .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert_eq!(
        page.location.as_deref(),
        Some(format!("/ui/activity?view=finished&q=x&project={web}").as_str())
    );
}

#[tokio::test]
async fn changing_the_scope_needs_the_csrf_token_and_a_real_project() {
    let app = app().await;
    let cookie = app.login().await;
    let page = app.post_form("/ui/scope", Some(&cookie), "project=").await;
    assert_eq!(page.status, StatusCode::FORBIDDEN);
    let csrf = csrf_for(&app, &cookie).await;
    let page = app
        .post_form(
            "/ui/scope",
            Some(&cookie),
            &form(
                &csrf,
                &[("project", "0190b5a0-0000-7000-8000-000000000001")],
            ),
        )
        .await;
    assert_eq!(page.status, StatusCode::NOT_FOUND);
    // The one scope picker's form carries its token.
    let board = app.get("/ui/board", Some(&cookie)).await;
    assert_eq!(
        select_texts(&board, ".scope-full[action='/ui/scope'] input[name=csrf]").len(),
        1
    );
}

#[tokio::test]
async fn the_palette_lists_pages_projects_and_resolves_a_short_id() {
    let app = app().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let b = app.agent(WEB_APP, "mac", "claude-code").await;
    let t = app.task(&a, "Rotate <b>keys</b>", None).await;
    let other = app.task(&b, "Web thing", None).await;
    let cookie = app.login().await;

    let all = app.get("/ui/search/results?q=", Some(&cookie)).await;
    assert_eq!(all.status, StatusCode::OK);
    assert!(all.body.contains("Go to Board") && all.body.contains("Go to Settings"));
    assert!(all.body.contains("Scope to All projects"));
    let projects = select_texts(&all, "#palette-projects ~ ul button");
    assert_eq!(projects.len(), 3, "{projects:?}");
    // Project choices are CSRF-protected POSTs.
    assert_eq!(
        select_texts(&all, "form[action='/ui/scope'] input[name=csrf]").len(),
        3
    );

    let filtered = app.get("/ui/search/results?q=sett", Some(&cookie)).await;
    assert_eq!(
        select_texts(&filtered, "#palette-pages ~ ul a"),
        ["Go to Settings Admin"]
    );

    let short = short_id(t.id);
    let found = app
        .get(&format!("/ui/search/results?q={short}"), Some(&cookie))
        .await;
    let hrefs: Vec<String> = found
        .html()
        .select(&Selector::parse("#palette-tasks ~ ul a").unwrap())
        .map(|a| a.value().attr("href").unwrap().to_string())
        .collect();
    assert_eq!(hrefs, [format!("/ui/tasks/{}", t.id)]);
    // A peer-written title is escaped, never markup.
    assert!(
        found.body.contains("Rotate &#60;b&#62;keys"),
        "{}",
        found.body
    );
    assert!(!found.body.contains("<b>keys</b>"));

    // Scope isolation: with a remembered scope, another project's task is not listed.
    let csrf = csrf_for(&app, &cookie).await;
    let (_, cookies) = post_cookies(
        &app,
        "/ui/scope",
        &cookie,
        &form(
            &csrf,
            &[("project", &a.agent.project_id.unwrap().to_string())],
        ),
        "http://localhost/ui/",
    )
    .await;
    let scoped = format!("{cookie}; {}", scope_pair(&cookies));
    let miss = app
        .get(
            &format!("/ui/search/results?q={}", short_id(other.id)),
            Some(&scoped),
        )
        .await;
    assert!(select_texts(&miss, "#palette-tasks ~ ul a").is_empty());
    assert!(miss.text().contains("No task with the id"));

    // Choosing a scope on the search page goes Home rather than back to the search.
    let (back, _) = post_cookies(
        &app,
        "/ui/scope",
        &cookie,
        &form(&csrf, &[("project", "")]),
        "http://localhost/ui/search?q=web",
    )
    .await;
    assert_eq!(back.location.as_deref(), Some("/ui/"));

    // Without JS, /ui/search is a page with the same results.
    let page = app.get("/ui/search?q=board", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("Go to Board"));
}

/// The palette's Enter acts only on results for the query typed now (static/app.js), so each
/// results fragment names the (trimmed) query it answers, escaped as an attribute.
#[tokio::test]
async fn palette_results_carry_the_query_they_answer() {
    let app = app().await;
    let cookie = app.login().await;
    let query_of = |r: &Page| -> Vec<String> {
        r.html()
            .select(&Selector::parse("[data-component='palette-results']").unwrap())
            .map(|d| d.value().attr("data-query").unwrap().to_string())
            .collect()
    };

    let all = app.get("/ui/search/results?q=", Some(&cookie)).await;
    assert_eq!(query_of(&all), [""]);
    let sett = app
        .get("/ui/search/results?q=%20sett%20", Some(&cookie))
        .await;
    assert_eq!(query_of(&sett), ["sett"]);
    let odd = app
        .get("/ui/search/results?q=a%22%3Cb%3E", Some(&cookie))
        .await;
    assert_eq!(query_of(&odd), ["a\"<b>"]);
    assert!(!odd.body.contains("data-query=\"a\"<b>"), "{}", odd.body);
}

#[tokio::test]
async fn wake_ups_toggle_states_its_state_and_requires_a_confirm() {
    let app = app().await;
    let cookie = app.login().await;
    let page = app.get("/ui/board", Some(&cookie)).await;
    // The opener is a plain button naming the state; only the dialog's form posts.
    let opener = select_texts(&page, ".wake > button[data-dialog-open=wake-toggle]");
    assert_eq!(opener, ["Wake-ups: on"]);
    assert!(select_texts(&page, ".wake > form").is_empty());
    assert_eq!(
        select_texts(
            &page,
            "dialog#wake-toggle form[action='/ui/settings/wake-pause'] button[type=submit]"
        ),
        ["Pause wake-ups"]
    );
    let pause_fields = page
        .html()
        .select(&Selector::parse("dialog#wake-toggle input[name=pause][value=on]").unwrap())
        .count();
    assert_eq!(pause_fields, 1);
    assert!(
        page.body
            .contains("No agent is woken for new work until you resume")
    );
    // Without script the opener is hidden (`data-js-only`) and a disclosure inside
    // <noscript> carries the same confirm: the consequence, the CSRF token and the field.
    let start = page
        .body
        .find(r#"<noscript><details class="confirm-fallback""#)
        .expect("no-script confirm");
    let end = start + page.body[start..].find("</noscript>").unwrap();
    let fallback = &page.body[start..end];
    assert!(
        fallback.contains(r#"<summary class="secondary">Wake-ups: on</summary>"#),
        "{fallback}"
    );
    assert!(fallback.contains("No agent is woken for new work until you resume"));
    assert!(fallback.contains(r#"action="/ui/settings/wake-pause""#));
    assert!(fallback.contains(r#"name="csrf""#));
    assert!(fallback.contains(r#"name="pause" value="on""#));
    assert!(fallback.contains("Pause wake-ups</button>"));
    assert_eq!(
        select_texts(&page, ".wake > button[data-js-only][data-dialog-open]").len(),
        1
    );

    let csrf = csrf_of(&page);
    let (res, _) = post_cookies(
        &app,
        "/ui/settings/wake-pause",
        &cookie,
        &form(&csrf, &[("pause", "on")]),
        "http://localhost/ui/board",
    )
    .await;
    assert_eq!(res.location.as_deref(), Some("/ui/board"));
    let paused = app.get("/ui/board", Some(&cookie)).await;
    assert_eq!(
        select_texts(&paused, ".wake[data-state=paused] > button"),
        ["Wake-ups: paused"]
    );
    assert_eq!(
        select_texts(&paused, "dialog#wake-toggle button[type=submit]"),
        ["Resume wake-ups"]
    );
}

#[tokio::test]
async fn the_needs_page_follows_the_scope() {
    let app = app().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let b = app.agent(WEB_APP, "mac", "claude-code").await;
    for (who, title) in [(&a, "Infra needs a key"), (&b, "Web needs a key")] {
        let t = app.task(who, title, None).await;
        app.claim(who, t.id).await;
        block(
            &app,
            who,
            t.id,
            "which key?",
            WaitingOn::Human,
            "say which key",
        )
        .await;
    }
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let (_, cookies) = post_cookies(
        &app,
        "/ui/scope",
        &cookie,
        &form(
            &csrf,
            &[("project", &a.agent.project_id.unwrap().to_string())],
        ),
        "http://localhost/ui/needs",
    )
    .await;
    let scoped = format!("{cookie}; {}", scope_pair(&cookies));
    let page = app.get("/ui/needs", Some(&scoped)).await;
    assert!(page.body.contains("Infra needs a key"));
    assert!(!page.body.contains("Web needs a key"));
    // Its live re-fetch keeps the scope.
    let href = page
        .html()
        .select(&Selector::parse("#needs-you").unwrap())
        .next()
        .unwrap()
        .value()
        .attr("hx-get")
        .unwrap()
        .to_string();
    let refetch = app.get(&href, Some(&scoped)).await;
    assert!(refetch.body.contains("Infra needs a key"), "{href}");
    assert!(!refetch.body.contains("Web needs a key"), "{href}");
    let all = app.get("/ui/needs?project=", Some(&scoped)).await;
    assert!(all.body.contains("Infra needs a key") && all.body.contains("Web needs a key"));
}

#[tokio::test]
async fn nav_flows_reload_when_their_session_was_renewed() {
    // The palette's fetch and a boosted Search page start a fresh session after a restart:
    // htmx reloads the page, so its scope and palette forms carry the new CSRF token. A
    // scope change posted with the old session is not performed but sent back to retry.
    let app = open_app(&[("AXL_UI_AUTH", "none")]).await;
    let host = "127.0.0.1:7420";
    for (path, boosted) in [("/ui/search/results?q=b", false), ("/ui/search", true)] {
        let mut req = Request::get(path)
            .header(header::HOST, host)
            .header(header::COOKIE, "axl_ui_gone=stale")
            .header("HX-Request", "true");
        if boosted {
            req = req.header("HX-Boosted", "true");
        }
        let res = app
            .router
            .clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.headers()["hx-refresh"], "true", "{path}");
    }
    let req = Request::post("/ui/scope")
        .header(header::HOST, host)
        .header(header::COOKIE, "axl_ui_gone=stale")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from("csrf=old&project="))
        .unwrap();
    let res = app.router.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert!(
        res.headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .all(|c| !c.to_str().unwrap().contains("_scope=")),
        "nothing performed"
    );
}

#[tokio::test]
async fn an_explicit_all_projects_survives_the_pages_own_links() {
    let app = app().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    app.agent(WEB_APP, "mac", "claude-code").await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let (_, cookies) = post_cookies(
        &app,
        "/ui/scope",
        &cookie,
        &form(
            &csrf,
            &[("project", &a.agent.project_id.unwrap().to_string())],
        ),
        "http://localhost/ui/board",
    )
    .await;
    let scoped = format!("{cookie}; {}", scope_pair(&cookies));
    let hrefs = |page: &Page, css: &str| -> Vec<String> {
        page.html()
            .select(&Selector::parse(css).unwrap())
            .filter_map(|a| a.value().attr("href").map(str::to_string))
            .collect()
    };
    // Board: the priority and density links keep `project=` (All), not the remembered one.
    let board = app.get("/ui/board?project=", Some(&scoped)).await;
    let links: Vec<String> = hrefs(&board, "main a[href^='/ui/board']")
        .into_iter()
        .filter(|h| h.contains("priority=") || h.contains("density"))
        .collect();
    assert!(!links.is_empty());
    for h in &links {
        assert!(h.contains("project=&") || h.ends_with("project="), "{h}");
    }
    // Following one shows every project.
    let high = app
        .get("/ui/board?project=&priority=high", Some(&scoped))
        .await;
    assert_eq!(high.status, StatusCode::OK);
    // History: its own links keep the explicit All.
    let history = app
        .get("/ui/activity?view=finished&project=&q=x", Some(&scoped))
        .await;
    let own: Vec<String> = hrefs(&history, "main a[href^='/ui/activity?view=finished&']");
    assert!(own.iter().all(|h| h.contains("project=")), "{own:?}");
    // Without the override, links carry the remembered project as before.
    let remembered = app.get("/ui/board", Some(&scoped)).await;
    let id = a.agent.project_id.unwrap().to_string();
    assert!(
        hrefs(&remembered, "main a[href*='priority=']")
            .iter()
            .all(|h| h.contains(&format!("project={id}")))
    );
}

/// The palette finds a setting by its key or its label and opens its Settings row; an empty
/// query lists no settings (they would crowd out the pages).
#[tokio::test]
async fn the_palette_finds_a_setting_by_key() {
    let app = app().await;
    let cookie = app.login().await;
    let hrefs = |r: &Page| -> Vec<String> {
        r.html()
            .select(&Selector::parse("#palette-settings ~ ul a").unwrap())
            .map(|a| a.value().attr("href").unwrap().to_string())
            .collect()
    };
    let by_key = app
        .get(
            "/ui/search/results?q=work.max_parallel_builds",
            Some(&cookie),
        )
        .await;
    assert_eq!(
        hrefs(&by_key),
        ["/ui/settings#setting-work.max_parallel_builds"]
    );
    assert_eq!(
        select_texts(&by_key, "#palette-settings ~ ul a .mono"),
        ["work.max_parallel_builds"]
    );
    // Partial keys and labels match too, case-insensitively.
    let partial = app.get("/ui/search/results?q=REVIEW.", Some(&cookie)).await;
    assert!(
        hrefs(&partial)
            .iter()
            .all(|h| h.starts_with("/ui/settings#setting-review.")),
        "{:?}",
        hrefs(&partial)
    );
    assert!(!hrefs(&partial).is_empty());
    let none = app.get("/ui/search/results?q=", Some(&cookie)).await;
    assert!(hrefs(&none).is_empty());
    // The row the link names exists on the Settings page.
    let settings = app.get("/ui/settings", Some(&cookie)).await;
    assert_eq!(
        select_texts(&settings, "#setting-work\\.max_parallel_builds .row-key"),
        ["work.max_parallel_builds"]
    );
}

/// The keyboard help (`?`) is a labelled dialog in the kept top bar: one go-to link per
/// `g` shortcut, from the same table app.js reads, and a visible opener at the foot of the
/// page instead of the old aria-hidden footer.
#[tokio::test]
async fn the_keyboard_help_lists_the_go_to_shortcuts() {
    use axle::ui::components::go_keys;
    let app = app().await;
    let cookie = app.login().await;
    let page = app.get("/ui/board", Some(&cookie)).await;
    let help = select_texts(
        &page,
        "dialog#keys-help[aria-labelledby=keys-help-title] h2",
    );
    assert_eq!(help, ["Keyboard shortcuts"]);
    let links: Vec<(String, String)> = page
        .html()
        .select(&Selector::parse("#keys-help a[data-go-key]").unwrap())
        .map(|a| {
            (
                a.value().attr("data-go-key").unwrap().to_string(),
                a.value().attr("href").unwrap().to_string(),
            )
        })
        .collect();
    let want: Vec<(String, String)> = go_keys()
        .map(|g| (g.key.to_string(), g.href.to_string()))
        .collect();
    assert_eq!(links, want);
    for (key, href) in [
        ("h", "/ui/"),
        ("b", "/ui/board"),
        ("a", "/ui/activity"),
        ("p", "/ui/projects"),
        ("s", "/ui/settings"),
    ] {
        assert!(
            links.contains(&(key.to_string(), href.to_string())),
            "g {key} -> {href}: {links:?}"
        );
    }
    // Every go-to link says where it goes, in words.
    for label in select_texts(&page, "#keys-help a[data-go-key]") {
        assert!(label.starts_with("g "), "{label}");
    }
    assert_eq!(
        select_texts(&page, "footer.keys button[data-dialog-open=keys-help]"),
        ["Keyboard shortcuts ?"]
    );
    assert!(select_texts(&page, "footer[aria-hidden]").is_empty());
    // A boosted navigation keeps the bar, so the dialog is not sent again.
    let req = Request::get("/ui/board")
        .header(header::COOKIE, &cookie)
        .header("HX-Request", "true")
        .header("HX-Boosted", "true")
        .body(Body::empty())
        .unwrap();
    let boosted = app.send(req).await;
    assert!(select_texts(&boosted, "#keys-help").is_empty());
}

/// One complete listing of installation `7` on github.com: `repos` (`acme/<name>`, id).
async fn app_lists(app: &App, repos: &[(&str, i64)]) {
    let seen: Vec<axle::store::ForgeRepoSeen> = repos
        .iter()
        .map(|(name, id)| axle::store::ForgeRepoSeen {
            key: format!("github.com/acme/{name}"),
            display_name: (*name).to_string(),
            repo_id: *id,
            full_name: format!("acme/{name}"),
            archived: false,
        })
        .collect();
    let now = axle::clock::Clock::now(&*app.clock);
    app.state
        .store
        .sync_forge_repos(axle::store::ForgeRepoSync {
            forge: "github",
            host: "github.com",
            account_external_id: "7",
            repos: &seen,
            complete: true,
            run_started: now,
            now,
        })
        .await
        .unwrap();
    app.clock.advance(Duration::minutes(1));
}

#[tokio::test]
async fn pickers_leave_out_hidden_and_no_longer_visible_projects() {
    let app = app().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let b = app.agent(WEB_APP, "mac", "claude-code").await;
    app.task(&a, "Infra task", None).await;
    app.task(&b, "Web task", None).await;
    let web = b.agent.project_id.unwrap();
    // `acme/listed` stays visible; `acme/gone` stops being listed.
    app_lists(&app, &[("listed", 1), ("gone", 2)]).await;
    app_lists(&app, &[("listed", 1)]).await;
    app.state
        .store
        .set_project_hidden(web, true, axle::clock::Clock::now(&*app.clock))
        .await
        .unwrap();
    let cookie = app.login().await;

    let page = app.get("/ui/board", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let scope = select_texts(&page, "#scope-picker option");
    assert!(
        scope.iter().any(|o| o.contains("platform-infra")),
        "{scope:?}"
    );
    assert!(scope.iter().any(|o| o == "acme › listed"), "{scope:?}");
    assert!(!scope.iter().any(|o| o.contains("web-app")), "{scope:?}");
    assert!(!scope.iter().any(|o| o.ends_with("gone")), "{scope:?}");
    let quick = select_texts(&page, "#scope-picker option[data-initial]");
    assert!(!quick.iter().any(|o| o.contains("web-app")), "{quick:?}");
    // The board's new-task picker too.
    let lead = select_texts(&page, "#new-project option");
    assert!(
        !lead
            .iter()
            .any(|o| o.contains("web-app") || o.ends_with("gone")),
        "{lead:?}"
    );

    let palette = app.get("/ui/search/results?q=", Some(&cookie)).await;
    let projects = select_texts(&palette, "#palette-projects ~ ul button").join(" | ");
    assert!(projects.contains("platform-infra"), "{projects}");
    assert!(
        !projects.contains("web-app") && !projects.contains("acme/gone"),
        "{projects}"
    );

    // A hidden project that is the current scope still shows, selected.
    let csrf = csrf_for(&app, &cookie).await;
    let (_, cookies) = post_cookies(
        &app,
        "/ui/scope",
        &cookie,
        &form(&csrf, &[("project", &web.to_string())]),
        "http://localhost/ui/board",
    )
    .await;
    let scoped = format!("{cookie}; {}", scope_pair(&cookies));
    let page = app.get("/ui/board", Some(&scoped)).await;
    let doc = page.html();
    let selected: Vec<_> = doc
        .select(&Selector::parse("#scope-picker option[selected]").unwrap())
        .map(|o| o.value().attr("value").unwrap_or_default().to_string())
        .collect();
    assert_eq!(selected, [web.to_string()]);
}

#[tokio::test]
async fn projects_changed_refreshes_the_scope_controls_keeping_the_scope() {
    let app = app().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let b = app.agent(WEB_APP, "mac", "claude-code").await;
    app.task(&a, "Infra task", None).await;
    app.task(&b, "Web task", None).await;
    let infra = a.agent.project_id.unwrap();
    let web = b.agent.project_id.unwrap();
    app_lists(&app, &[("listed", 1)]).await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let (_, cookies) = post_cookies(
        &app,
        "/ui/scope",
        &cookie,
        &form(&csrf, &[("project", &infra.to_string())]),
        "http://localhost/ui/board",
    )
    .await;
    let scoped = format!("{cookie}; {}", scope_pair(&cookies));

    // The bar's controls re-fetch themselves on the live stream's `scope` event.
    let page = app.get("/ui/board", Some(&scoped)).await;
    assert_eq!(
        page.attrs("[data-component=project-scope]", "hx-get"),
        ["/ui/scope/controls"]
    );
    assert_eq!(
        page.attrs("[data-component=project-scope]", "hx-trigger"),
        ["sse:scope delay:300ms"]
    );

    // Hiding one project and losing another publish `ProjectsChanged`: `scope` arrives.
    let mut stream = open_live(&app, &scoped).await;
    axle::service::forge_projects::set_project_hidden(
        &*app.state.store,
        &app.state.bus,
        web,
        true,
        axle::clock::Clock::now(&*app.clock),
    )
    .await
    .unwrap();
    assert!(
        wait_for_event(&mut stream, "scope", std::time::Duration::from_secs(2))
            .await
            .is_some(),
        "the scope controls are told to re-fetch"
    );
    app_lists(&app, &[]).await;

    // What they fetch: the viewer's controls without the hidden or gone project, the
    // remembered scope still selected, and a CSRF token on every form.
    let controls = app.get("/ui/scope/controls", Some(&scoped)).await;
    assert_eq!(controls.status, StatusCode::OK, "{}", controls.body);
    let options = select_texts(&controls, "#scope-picker option");
    assert!(
        options.iter().any(|o| o.contains("platform-infra")),
        "{options:?}"
    );
    assert!(
        !options.iter().any(|o| o.contains("web-app")),
        "{options:?}"
    );
    assert!(!options.iter().any(|o| o == "listed"), "{options:?}");
    let quick = select_texts(&controls, ".scope-switches button");
    assert!(!quick.iter().any(|o| o.contains("web-app")), "{quick:?}");
    assert_eq!(
        controls.attrs("#scope-picker option[selected]", "value"),
        [infra.to_string()]
    );
    assert!(
        !controls.body.contains("topbar"),
        "the controls alone, not the bar"
    );
    assert_eq!(
        select_texts(&controls, "form[action='/ui/scope']").len(),
        controls
            .attrs("form[action='/ui/scope'] input[name=csrf]", "value")
            .len()
    );
}
