//! Settings (UI rework 5/6): sections with an index, search (in place and `?q=`), overrides
//! visible from both scopes, the bar's project scope, save on change with Undo, and the
//! no-script section save. `tests/ui_settings.rs` covers each key's values and wording.

use super::*;
use axle::settings::{KEYS, SettingScope};
use serde_json::json;

fn row(key: &str) -> String {
    format!("li[id=\"setting-{key}\"]")
}

/// A one-key write as htmx sends it (save on change, Reset, Undo): status, headers, body.
async fn hx_post(
    app: &App,
    cookie: &str,
    path: &str,
    body: String,
) -> (StatusCode, axum::http::HeaderMap, String) {
    let req = Request::post(path)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::COOKIE, cookie)
        .header("HX-Request", "true")
        .body(Body::from(body))
        .unwrap();
    let res = app.router.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (status, headers, String::from_utf8(bytes.to_vec()).unwrap())
}

async fn stored(app: &App, scope: SettingScope, key: &str) -> Option<serde_json::Value> {
    app.state
        .store
        .list_settings(scope)
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.key == key)
        .map(|r| r.value)
}

#[tokio::test]
async fn every_key_sits_in_one_of_eight_sections() {
    let app = app().await;
    let cookie = app.login().await;
    let page = app.get("/ui/settings", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let titles: Vec<String> = select_texts(&page, ".settings-section > h2")
        .iter()
        .map(|t| t.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect();
    assert_eq!(
        titles,
        [
            "Interface 5",
            "Work and wake-ups 7",
            "Autonomy 6",
            "Review 9",
            "Delivery 10",
            "Needs you 3",
            "Handoff 5",
            "Done 1",
        ]
    );
    let mut seen = 0;
    for spec in KEYS.iter() {
        let n = select_texts(&page, &format!(".settings-section {}", row(spec.key))).len();
        assert_eq!(n, 1, "{}", spec.key);
        seen += 1;
    }
    assert_eq!(seen, select_texts(&page, "li.setting").len());
    assert_eq!(
        select_texts(&page, "#section-autonomy li.setting .row-key"),
        [
            "work.autonomy",
            "work.autonomy_idle_minutes",
            "work.autonomy_max_nudges",
            "work.autonomy_limit_percent",
            "work.autonomy_daily_budget",
            "work.autonomy_daily_budget_all"
        ]
    );
    // The index links to each section with its count.
    assert_eq!(
        page.attrs("nav.page-index a", "href")[..2],
        ["#section-interface", "#section-work"]
    );
    // Help shows its first sentence; the rest is behind More….
    let help = select_texts(
        &page,
        &format!("{} .setting-main > .setting-help", row("ui.default_view")),
    );
    assert_eq!(help.len(), 1);
    assert!(!help[0].is_empty());
}

#[tokio::test]
async fn the_review_request_settings_render_with_the_tooltip_and_save() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let page = app.get("/ui/settings", Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, "#section-review li.setting .row-key")[..4],
        [
            "review.max_rounds",
            "review.request_message",
            "review.request_as",
            "review.reviewer_login"
        ]
    );
    // The message is a textarea (it may hold line breaks), the login a text field.
    assert_eq!(
        select_texts(
            &page,
            &format!("{} textarea", row("review.request_message"))
        ),
        ["@codex review"]
    );
    assert_eq!(
        page.attrs(
            &format!("{} input[type=text]", row("review.reviewer_login")),
            "value"
        ),
        ["chatgpt-codex-connector[bot]"]
    );
    // Who posts: a choice, with the tooltip on its label and the words in its help.
    assert_eq!(
        page.attrs(
            &format!("{} select option", row("review.request_as")),
            "value"
        ),
        ["app", "pat", "none"]
    );
    let tip = "Some review bots, Codex among them, ignore requests posted by an app or bot \
               account. Posting with your own token makes them answer.";
    assert_eq!(
        page.attrs(&format!("{} .row-title", row("review.request_as")), "title"),
        [tip]
    );
    assert!(
        select_texts(
            &page,
            &format!("{} .setting-more", row("review.request_as"))
        )[0]
        .contains("ignore requests posted by an app or bot account")
    );
    // A row saves its text; an empty one is refused.
    let save = |key: &str, value: &str| {
        let field = format!("{key}:value");
        form(
            &csrf,
            &[
                ("scope", "user"),
                ("section", "review"),
                ("key", key),
                (field.as_str(), value),
            ],
        )
    };
    let (status, _, body) = hx_post(
        &app,
        &cookie,
        "/ui/settings/set",
        save("review.request_message", "/gemini review"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        stored(&app, SettingScope::User, "review.request_message").await,
        Some(json!("/gemini review"))
    );
    let (_, headers, _) = hx_post(
        &app,
        &cookie,
        "/ui/settings/set",
        save("review.reviewer_login", "not a login"),
    )
    .await;
    let trigger = headers.get("hx-trigger").unwrap().to_str().unwrap();
    assert!(trigger.contains("Not saved"), "{trigger}");
    assert_eq!(
        stored(&app, SettingScope::User, "review.reviewer_login").await,
        None
    );
}

#[tokio::test]
async fn search_reaches_every_key_with_and_without_script() {
    let app = app().await;
    let cookie = app.login().await;
    let page = app.get("/ui/settings", Some(&cookie)).await;
    assert_eq!(
        page.attrs("input#settings-q", "data-filter-list"),
        ["settings-list"]
    );
    // Enter filters in place too: the form is not boosted, so htmx does not swap the
    // page for the server-filtered `?q=` list (which clearing the box could not undo).
    assert_eq!(
        page.attrs("form.list-search:has(#settings-q)", "hx-boost"),
        ["false"]
    );
    // Every row says what the box matches: its label, key and help.
    for spec in KEYS.iter() {
        let search = page.attrs(&row(spec.key), "data-search");
        assert!(search[0].contains(spec.key), "{}", spec.key);
        assert!(
            search[0].contains(&spec.label.to_lowercase()),
            "{}",
            spec.key
        );
    }
    // Without script, `?q=` finds every key by its key.
    for spec in KEYS.iter() {
        let found = app
            .get(&format!("/ui/settings?q={}", spec.key), Some(&cookie))
            .await;
        assert_eq!(
            select_texts(&found, &row(spec.key)).len(),
            1,
            "{}",
            spec.key
        );
    }
    // A narrow search hides the sections it empties; none says so.
    let quiet = app.get("/ui/settings?q=quiet_hours", Some(&cookie)).await;
    let shown: Vec<String> = quiet.attrs("[data-filter-group]:not([hidden])", "data-filter-group");
    assert_eq!(shown, ["section-work"]);
    let none = app
        .get("/ui/settings?q=merge%20queue%20xyz", Some(&cookie))
        .await;
    assert!(select_texts(&none, "li.setting").is_empty());
    let msg = select_texts(&none, "[data-filter-empty=settings-list]:not([hidden])");
    assert_eq!(msg.len(), 1);
    assert!(
        msg[0].contains("No setting matches \"merge queue xyz\""),
        "{msg:?}"
    );
}

#[tokio::test]
async fn overrides_show_from_both_scopes() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let id = infra.agent.project_id.unwrap();
    axle::service::settings::set(
        &*app.state.store,
        app.state.clock.now(),
        SettingScope::Project(id),
        "review.max_rounds",
        &json!(9),
    )
    .await
    .unwrap();
    // Your defaults: the row names the project that overrides it, as a link.
    let page = app.get("/ui/settings", Some(&cookie)).await;
    let over = format!("{} .setting-overridden-in", row("review.max_rounds"));
    assert_eq!(
        select_texts(&page, &over),
        ["Overridden in: acme/platform-infra"]
    );
    assert_eq!(
        page.attrs(&format!("{over} a"), "href"),
        [format!("/ui/settings?scope={id}#setting-review.max_rounds")]
    );
    assert!(select_texts(&page, ".settings-scope")[0].contains("1 setting is overridden"));
    // The project: an amber "Overridden" label in words, the inherited rows say so.
    let tab = app
        .get(&format!("/ui/settings?scope={id}"), Some(&cookie))
        .await;
    assert_eq!(
        select_texts(&tab, &format!("{} .setting-flag", row("review.max_rounds"))),
        ["Overridden"]
    );
    assert!(select_texts(&tab, &format!("{} .setting-flag", row("review.local"))).is_empty());
    assert_eq!(
        select_texts(&tab, ".settings-scope")[0],
        "Overrides for acme/platform-infra: 1 set here, the rest inherited from your defaults."
    );
    // A defaults-only key on a project links to your defaults explicitly.
    assert_eq!(
        tab.attrs(
            &format!("{} .setting-defaults-link", row("ui.theme")),
            "href"
        ),
        ["/ui/settings?scope=user#setting-ui.theme"]
    );
}

#[test]
fn boosted_links_to_a_dotted_setting_id_scroll_by_get_element_by_id() {
    // htmx scrolls to a boosted link's fragment with querySelector("#" + id), which reads the
    // dot in setting-ui.theme as a class; app.js finds the row by id instead.
    let js = include_str!("../../static/app.js");
    assert!(js.contains("\"htmx:afterSettle\", scrollToBoostedAnchor") && js.contains("pathInfo"));
    assert!(js.contains("document.getElementById(id)"));
}

#[tokio::test]
async fn settings_follow_the_bar_scope_unless_the_url_names_one() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let id = infra.agent.project_id.unwrap();
    let csrf = csrf_for(&app, &cookie).await;
    let (_, cookies) = super::nav::post_cookies(
        &app,
        "/ui/scope",
        &cookie,
        &form(&csrf, &[("project", &id.to_string())]),
        "http://localhost/ui/board",
    )
    .await;
    let both = format!("{cookie}; {}", super::nav::scope_pair(&cookies));
    let scoped = app.get("/ui/settings", Some(&both)).await;
    assert_eq!(
        select_texts(&scoped, ".settings-editing"),
        ["Editing: acme/platform-infra · change scope in the top bar"]
    );
    for explicit in ["/ui/settings?scope=user", "/ui/settings?scope="] {
        let defaults = app.get(explicit, Some(&both)).await;
        assert_eq!(
            select_texts(&defaults, ".settings-editing"),
            ["Editing: Your defaults · change scope in the top bar"],
            "{explicit}"
        );
    }
}

#[tokio::test]
async fn a_change_saves_in_place_and_undo_writes_the_previous_value_back() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let page = app.get("/ui/settings", Some(&cookie)).await;
    // Each row saves itself on change; its fields are named for the section form.
    let r = row("ui.board_column_cap");
    assert_eq!(page.attrs(&r, "hx-post"), ["/ui/settings/set"]);
    assert!(page.attrs(&r, "hx-trigger")[0].starts_with("change"));
    assert_eq!(
        page.attrs(&r, "hx-vals"),
        ["{\"key\": \"ui.board_column_cap\"}"]
    );
    assert_eq!(
        page.attrs(&format!("{r} input[type=number]"), "name"),
        ["ui.board_column_cap:value"]
    );

    // What htmx sends: the whole section form plus the row's key.
    let save = |value: &str| {
        form(
            &csrf,
            &[
                ("scope", "user"),
                ("section", "interface"),
                ("key", "ui.board_column_cap"),
                ("ui.board_column_cap:value", value),
                ("ui.theme:value", "system"),
            ],
        )
    };
    let (status, _, body) = hx_post(&app, &cookie, "/ui/settings/set", save("20")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body.contains(
            "hx-swap-oob=\"outerHTML:[id='setting-ui.board_column_cap'][data-scope='user']\""
        ),
        "{body}"
    );
    assert!(body.contains("Saved Board column cap: 20 cards."), "{body}");
    assert!(body.contains("hx-swap-oob=\"beforeend:#toasts\""), "{body}");
    let frag = Html::parse_fragment(&body);
    let undo = Selector::parse("form.toast-undo").unwrap();
    let undo = frag.select(&undo).next().expect("an Undo form");
    assert_eq!(undo.value().attr("action"), Some("/ui/settings/undo"));
    let previous = Selector::parse("input[name=previous]").unwrap();
    assert_eq!(
        undo.select(&previous).next().unwrap().value().attr("value"),
        Some(""),
        "your defaults set nothing before"
    );
    assert_eq!(
        stored(&app, SettingScope::User, "ui.board_column_cap").await,
        Some(json!(20))
    );
    // The theme field in the same section form was not touched.
    assert_eq!(stored(&app, SettingScope::User, "ui.theme").await, None);

    // A second change, then Undo: back to 20, recorded as a new write.
    let (_, _, body) = hx_post(&app, &cookie, "/ui/settings/set", save("30")).await;
    assert!(body.contains("name=\"previous\" value=\"20\""), "{body}");
    let undo_body = form(
        &csrf,
        &[
            ("scope", "user"),
            ("key", "ui.board_column_cap"),
            ("previous", "20"),
        ],
    );
    let (status, _, body) = hx_post(&app, &cookie, "/ui/settings/undo", undo_body).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body.contains("Undone, back to Board column cap: 20 cards."),
        "{body}"
    );
    assert_eq!(
        stored(&app, SettingScope::User, "ui.board_column_cap").await,
        Some(json!(20))
    );
    // Undo of the first save (nothing set before) resets.
    let undo_body = form(
        &csrf,
        &[
            ("scope", "user"),
            ("key", "ui.board_column_cap"),
            ("previous", ""),
        ],
    );
    hx_post(&app, &cookie, "/ui/settings/undo", undo_body).await;
    assert_eq!(
        stored(&app, SettingScope::User, "ui.board_column_cap").await,
        None
    );
    let log = app
        .state
        .store
        .setting_events(SettingScope::User, 10)
        .await
        .unwrap();
    assert_eq!(log.len(), 4, "every write, Undo included, is in the log");

    // Without script the Undo form posts and returns to the row.
    let undo_body = form(
        &csrf,
        &[
            ("scope", "user"),
            ("key", "ui.board_column_cap"),
            ("previous", "7"),
        ],
    );
    let r = app
        .post_form("/ui/settings/undo", Some(&cookie), &undo_body)
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(
        r.location.as_deref(),
        Some("/ui/settings?scope=user#setting-ui.board_column_cap")
    );
    // Undo needs the CSRF token like every POST.
    let r = app
        .post_form(
            "/ui/settings/undo",
            Some(&cookie),
            "scope=user&key=ui.board_column_cap&previous=",
        )
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_refused_value_in_place_is_a_toast_and_saves_nothing() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    for (key, field, value) in [
        ("ui.board_column_cap", "ui.board_column_cap:value", "3"),
        ("ui.board_column_cap", "ui.board_column_cap:value", "lots"),
        ("work.quiet_hours", "work.quiet_hours:ranges", "late"),
    ] {
        let body = form(&csrf, &[("scope", "user"), ("key", key), (field, value)]);
        let (status, headers, body) = hx_post(&app, &cookie, "/ui/settings/set", body).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(headers.get("hx-reswap").unwrap(), "none");
        let trigger = headers.get("hx-trigger").unwrap().to_str().unwrap();
        assert!(trigger.contains("Not saved"), "{trigger}");
        assert_eq!(
            stored(&app, SettingScope::User, key).await,
            None,
            "{key}={value}"
        );
    }
}

/// The toast (and its Undo) outlives a switch of the Settings scope, so the row a write
/// sends back out of band names its scope: a project's Undo must not replace the row of
/// your defaults (or of another project) that is on screen by then.
#[tokio::test]
async fn the_row_swapped_after_a_write_targets_only_its_own_scope() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let id = infra.agent.project_id.unwrap();
    let csrf = csrf_for(&app, &cookie).await;
    // Each scope's page labels its rows with that scope.
    let defaults = app.get("/ui/settings?scope=user", Some(&cookie)).await;
    assert_eq!(
        defaults.attrs(&row("review.max_rounds"), "data-scope"),
        ["user"]
    );
    let tab = app
        .get(&format!("/ui/settings?scope={id}"), Some(&cookie))
        .await;
    assert_eq!(
        tab.attrs(&row("review.max_rounds"), "data-scope"),
        [id.to_string()]
    );
    // A save in the project, then its Undo: both swap only the project's row.
    let target =
        format!("hx-swap-oob=\"outerHTML:[id='setting-review.max_rounds'][data-scope='{id}']\"");
    let save = form(
        &csrf,
        &[
            ("scope", &id.to_string()),
            ("key", "review.max_rounds"),
            ("review.max_rounds:value", "7"),
        ],
    );
    let (status, _, body) = hx_post(&app, &cookie, "/ui/settings/set", save).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains(&target), "{body}");
    assert!(!body.contains("data-scope='user'"), "{body}");
    let undo = form(
        &csrf,
        &[
            ("scope", &id.to_string()),
            ("key", "review.max_rounds"),
            ("previous", ""),
        ],
    );
    let (status, _, body) = hx_post(&app, &cookie, "/ui/settings/undo", undo).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains(&target), "{body}");
    assert!(!body.contains("data-scope='user'"), "{body}");
    assert_eq!(
        stored(&app, SettingScope::Project(id), "review.max_rounds").await,
        None
    );
}

#[tokio::test]
async fn reset_in_place_offers_undo_of_the_override() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let id = infra.agent.project_id.unwrap();
    let csrf = csrf_for(&app, &cookie).await;
    let scope = SettingScope::Project(id);
    axle::service::settings::set(
        &*app.state.store,
        app.state.clock.now(),
        scope,
        "review.max_rounds",
        &json!(9),
    )
    .await
    .unwrap();
    let tab = app
        .get(&format!("/ui/settings?scope={id}"), Some(&cookie))
        .await;
    let reset = format!("{} button.link", row("review.max_rounds"));
    assert_eq!(select_texts(&tab, &reset), ["Reset to inherit"]);
    // Without script it is a submit button of the section form, aimed at reset.
    assert_eq!(tab.attrs(&reset, "formaction"), ["/ui/settings/reset"]);
    assert_eq!(tab.attrs(&reset, "value"), ["review.max_rounds"]);
    let body = form(
        &csrf,
        &[("scope", &id.to_string()), ("key", "review.max_rounds")],
    );
    let (status, _, body) = hx_post(&app, &cookie, "/ui/settings/reset", body).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("Reset Review rounds"), "{body}");
    assert!(body.contains("name=\"previous\" value=\"9\""), "{body}");
    assert!(body.contains("Inherited"), "{body}");
    assert_eq!(stored(&app, scope, "review.max_rounds").await, None);
}

#[tokio::test]
async fn without_script_a_section_saves_only_what_changed() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let id = infra.agent.project_id.unwrap();
    let project = id.to_string();
    let csrf = csrf_for(&app, &cookie).await;
    let tab = app
        .get(&format!("/ui/settings?scope={id}"), Some(&cookie))
        .await;
    // Each section is one form with one Save button (hidden while script saves in place).
    let forms = tab.attrs(".settings-section form.settings-form", "action");
    assert_eq!(forms.len(), 8);
    assert!(forms.iter().all(|a| a == "/ui/settings/section"));
    assert_eq!(
        select_texts(&tab, "#section-review [data-nojs-only] button"),
        ["Save review"]
    );
    // Post the section as the browser would: every row's current value, one changed.
    let section = |rounds: &str| {
        form(
            &csrf,
            &[
                ("scope", project.as_str()),
                ("section", "review"),
                ("review.max_rounds:value", rounds),
                ("review.blocking_severity:value", "P2"),
                ("review.local:value", "true"),
                ("review.local_rounds:value", "2"),
                ("review.local_reviewer:value", "auto"),
            ],
        )
    };
    let r = app
        .post_form("/ui/settings/section", Some(&cookie), &section("8"))
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(
        r.location,
        Some(format!("/ui/settings?scope={id}#section-review"))
    );
    let scope = SettingScope::Project(id);
    let rows = app.state.store.list_settings(scope).await.unwrap();
    assert_eq!(
        rows.iter().map(|r| r.key.as_str()).collect::<Vec<_>>(),
        ["review.max_rounds"],
        "the inherited values stay inherited"
    );
    // One bad value refuses the whole section.
    let r = app
        .post_form("/ui/settings/section", Some(&cookie), &section("99"))
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(r.body.contains("Review rounds"), "{}", r.body);
    assert_eq!(
        stored(&app, scope, "review.max_rounds").await,
        Some(json!(8))
    );
    // CSRF and an unknown section.
    let forged = section("7").replacen(&format!("csrf={csrf}"), "csrf=nope", 1);
    let r = app
        .post_form("/ui/settings/section", Some(&cookie), &forged)
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = app
        .post_form(
            "/ui/settings/section",
            Some(&cookie),
            &form(&csrf, &[("scope", "user"), ("section", "nope")]),
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_multiline_review_message_survives_a_section_save() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let message = "@codex review\nFocus on the store changes.";
    axle::service::settings::set(
        &*app.state.store,
        app.state.clock.now(),
        SettingScope::User,
        "review.request_message",
        &json!(message),
    )
    .await
    .unwrap();
    // It renders in a textarea with its line break, not a one-line input that drops it.
    let page = app.get("/ui/settings?scope=user", Some(&cookie)).await;
    let field = format!("{} textarea", row("review.request_message"));
    assert_eq!(page.attrs(&field, "name"), ["review.request_message:value"]);
    assert_eq!(select_texts(&page, &field), [message]);
    assert!(
        page.attrs(
            &format!("{} input[type=text]", row("review.request_message")),
            "value"
        )
        .is_empty()
    );
    // Without script the section posts every row as the browser sends it (a textarea's
    // line breaks as CRLF); changing another setting keeps the message's line break.
    let r = app
        .post_form(
            "/ui/settings/section",
            Some(&cookie),
            &form(
                &csrf,
                &[
                    ("scope", "user"),
                    ("section", "review"),
                    ("review.max_rounds:value", "7"),
                    (
                        "review.request_message:value",
                        "@codex review\r\nFocus on the store changes.",
                    ),
                    ("review.request_as:value", "app"),
                    (
                        "review.reviewer_login:value",
                        "chatgpt-codex-connector[bot]",
                    ),
                    ("review.blocking_severity:value", "P2"),
                    ("review.local:value", "true"),
                    ("review.local_rounds:value", "2"),
                    ("review.local_reviewer:value", "auto"),
                ],
            ),
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(
        stored(&app, SettingScope::User, "review.max_rounds").await,
        Some(json!(7))
    );
    assert_eq!(
        stored(&app, SettingScope::User, "review.request_message").await,
        Some(json!(message))
    );
    let page = app.get("/ui/settings?scope=user", Some(&cookie)).await;
    assert_eq!(select_texts(&page, &field), [message]);
}

// ---------------------------------------------------------------- GitHub tokens moved

/// GitHub tokens live on the Tokens page now (`tests/ui/tokens.rs`): Settings says so in one
/// line, at the old anchor, and renders no credential or form.
#[tokio::test]
async fn settings_links_to_github_tokens_on_the_tokens_page() {
    let app = app().await;
    let cookie = app.login().await;
    let page = app.get("/ui/settings", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(
        select_texts(&page, "#github-credentials"),
        ["GitHub tokens moved to Tokens › GitHub."]
    );
    assert_eq!(
        page.attrs("#github-credentials a", "href"),
        ["/ui/tokens#github-credentials"]
    );
    assert!(page.attrs("input[name=pat]", "name").is_empty());
    assert!(select_texts(&page, ".cred").is_empty());
    assert!(
        !page
            .attrs("nav.page-index a", "href")
            .contains(&"#github-credentials".to_string())
    );
}
