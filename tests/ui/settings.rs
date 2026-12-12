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
            "Work and wake-ups 6",
            "Autonomy 6",
            "Review 8",
            "Delivery 5",
            "Needs you 3",
            "Handoff 5",
            "Done 1",
            "GitHub credentials 0"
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
        ["app", "pat"]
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
        select_texts(&scoped, "select#settings-scope option[selected]"),
        ["acme/platform-infra"]
    );
    for explicit in ["/ui/settings?scope=user", "/ui/settings?scope="] {
        let defaults = app.get(explicit, Some(&both)).await;
        assert_eq!(
            select_texts(&defaults, "select#settings-scope option[selected]"),
            ["Your defaults"],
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

// ---------------------------------------------------------------- GitHub credentials

mod github_credentials {
    use super::*;
    use crate::github_stub::{GithubStub, StubResponse};
    use axle::clock::Clock;
    use axle::domain::ProjectDelivery;

    const READ_TOKEN: &str = "ghp_storedReadSecretABCD";
    const WRITE_TOKEN: &str = "ghp_storedWriteSecretWXYZ";
    const ENV_READ: &str = "ghp_envReadSecretQRST";
    const ENV_MERGE: &str = "ghp_envMergeSecretLMNO";

    /// An app whose GitHub API is `stub`, with `AXL_SECRET_KEY`, the env tokens in `env`,
    /// and one project on `acme/web`.
    async fn gh_app(stub: &GithubStub, env: &[(&'static str, &'static str)]) -> App {
        let url = stub.url.clone();
        let env = env.to_vec();
        let app = app_with(move |c| {
            *c = ServerConfig::from_lookup(|k| {
                if let Some((_, v)) = env.iter().find(|(n, _)| *n == k) {
                    return Some(v.to_string());
                }
                match k {
                    "DATABASE_URL" => Some("sqlite::memory:".into()),
                    "AXL_ADMIN_SECRET" => Some(SECRET.into()),
                    "AXL_GITHUB_API_URL" => Some(url.clone()),
                    "AXL_SECRET_KEY" => Some(
                        "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=".into(), // 32 × 0x07
                    ),
                    _ => None,
                }
            })
            .unwrap();
        })
        .await;
        let now = app.clock.now();
        let p = app
            .state
            .store
            .upsert_project("github.com/acme/web", "acme/web", now)
            .await
            .unwrap();
        app.state
            .store
            .set_project_delivery(&ProjectDelivery::defaults(&p, now), None, None)
            .await
            .unwrap();
        app
    }

    /// `GET /user` answers `mario`; `acme/web` reads fine except checks.
    fn github_ok(stub: &GithubStub) {
        stub.on(
            "GET",
            "/user",
            vec![StubResponse::ok(json!({ "login": "mario" }))],
        );
        stub.get(
            "/repos/acme/web",
            vec![StubResponse::ok(json!({ "default_branch": "main" }))],
        );
        for p in [
            "pulls?per_page=1",
            "commits?per_page=1",
            "deployments?per_page=1",
            "commits/main/status",
        ] {
            stub.get(
                &format!("/repos/acme/web/{p}"),
                vec![StubResponse::ok(json!([]))],
            );
        }
        stub.get(
            "/repos/acme/web/commits/main/check-runs?per_page=1",
            vec![
                StubResponse::json(403, json!({}))
                    .header("x-accepted-github-permissions", "checks=read"),
            ],
        );
    }

    async fn add(app: &App, cookie: &str, csrf: &str, role: &str, pat: &str, hx: bool) -> Page {
        let body = form(csrf, &[("role", role), ("pat", pat)]);
        let mut req = Request::post("/ui/settings/github/tokens")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(header::COOKIE, cookie);
        if hx {
            req = req.header("HX-Request", "true");
        }
        app.send(req.body(Body::from(body)).unwrap()).await
    }

    fn no_secret(page: &Page, secrets: &[&str]) {
        for s in secrets {
            assert!(!page.body.contains(s), "the page holds the secret {s}");
        }
    }

    #[tokio::test]
    async fn the_section_lists_stored_and_env_credentials_by_their_last_four() {
        let stub = GithubStub::start().await;
        github_ok(&stub);
        let app = gh_app(
            &stub,
            &[
                ("AXL_GITHUB_TOKEN", ENV_READ),
                ("AXL_GITHUB_MERGE_TOKEN", ENV_MERGE),
            ],
        )
        .await;
        let cookie = app.login().await;
        let csrf = csrf_for(&app, &cookie).await;
        let r = add(&app, &cookie, &csrf, "write", WRITE_TOKEN, true).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        let page = app.get("/ui/settings", Some(&cookie)).await;
        assert_eq!(page.status, StatusCode::OK);
        let titles = select_texts(&page, "#github-credentials li.cred .row-title");
        assert_eq!(
            titles,
            ["Write (merge) token", "Read token", "Write (merge) token"]
        );
        assert_eq!(
            select_texts(&page, "#github-credentials .cred-last4"),
            ["WXYZ", "QRST", "LMNO"]
        );
        let origins = select_texts(&page, "#github-credentials .cred-origin");
        assert!(origins[0].starts_with("Stored in Axle"), "{origins:?}");
        assert_eq!(
            origins[1],
            "Set by the server's environment (AXL_GITHUB_TOKEN); change it there."
        );
        assert_eq!(
            origins[2],
            "Set by the server's environment (AXL_GITHUB_MERGE_TOKEN); change it there."
        );
        // The stored one: its login, last check and per-repo result; removable.
        let stored = "#github-credentials li.cred[data-origin=stored]";
        assert_eq!(
            select_texts(&page, &format!("{stored} .cred-login")),
            ["mario"]
        );
        let repos = select_texts(&page, &format!("{stored} .cred-repos li"));
        assert_eq!(repos.len(), 1, "{repos:?}");
        assert!(repos[0].starts_with("acme/web:"), "{repos:?}");
        assert!(
            select_texts(&page, &format!("{stored} time"))
                .iter()
                .any(|t| !t.is_empty()),
            "the last check's time"
        );
        assert_eq!(
            page.attrs(&format!("{stored} dialog form"), "action"),
            [format!(
                "/ui/settings/github/credentials/{}/remove",
                app.state.store.list_forge_credentials().await.unwrap()[0].id
            )]
        );
        // The env merge token is shadowed by the stored one; env rows cannot be removed.
        let env_uses = select_texts(
            &page,
            "#github-credentials li[id=github-env-merge] .cred-uses li",
        );
        assert_eq!(
            env_uses,
            ["Not used while a stored write (merge) token is set"]
        );
        assert!(
            page.attrs(
                "#github-credentials li.cred[data-origin=env] form",
                "action"
            )
            .is_empty()
        );
        // The index links to the section, and review.request_as's More… links to it.
        assert!(
            page.attrs("nav.page-index a", "href")
                .contains(&"#github-credentials".to_string())
        );
        assert_eq!(
            page.attrs(
                &format!("{} .setting-more a", row("review.request_as")),
                "href"
            ),
            ["#github-credentials"]
        );
        no_secret(&page, &[WRITE_TOKEN, ENV_READ, ENV_MERGE]);
    }

    #[tokio::test]
    async fn adding_a_token_that_passes_its_check_stores_it_and_shows_the_login() {
        let stub = GithubStub::start().await;
        github_ok(&stub);
        let app = gh_app(&stub, &[]).await;
        let cookie = app.login().await;
        let csrf = csrf_for(&app, &cookie).await;
        // With htmx: the section comes back, with the result and an empty field.
        let r = add(
            &app,
            &cookie,
            &csrf,
            "read",
            &format!(" {READ_TOKEN} "),
            true,
        )
        .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        assert_eq!(
            select_texts(&r, ".cred-result[data-stored=yes] .cred-login"),
            ["mario"]
        );
        assert!(select_texts(&r, ".cred-result .cred-repos li")[0].contains("acme/web"));
        assert_eq!(r.attrs("input[name=pat]", "type"), ["password"]);
        assert_eq!(r.attrs("input[name=pat]", "autocomplete"), ["off"]);
        assert!(r.attrs("input[name=pat]", "value").is_empty());
        no_secret(&r, &[READ_TOKEN]);
        let stored = app.state.store.list_forge_credentials().await.unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].last4.as_deref(), Some("ABCD"));
        assert_eq!(stored[0].account_login.as_deref(), Some("mario"));
        // Without script: the whole Settings page, with the result; replacing the token.
        let r = add(&app, &cookie, &csrf, "read", "ghp_replacementREAD", false).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        assert!(r.body.contains("<title>"));
        assert!(
            select_texts(&r, ".cred-result[data-stored=yes] .cred-result-head")[0]
                .contains("ending READ")
        );
        no_secret(&r, &["ghp_replacementREAD"]);
        let stored = app.state.store.list_forge_credentials().await.unwrap();
        assert_eq!(stored.len(), 1, "a token replaces its role's token");
        assert_eq!(stored[0].last4.as_deref(), Some("READ"));
    }

    #[tokio::test]
    async fn a_failing_check_stores_nothing_and_says_why() {
        let stub = GithubStub::start().await;
        stub.on("GET", "/user", vec![StubResponse::json(401, json!({}))]);
        let app = gh_app(&stub, &[]).await;
        let cookie = app.login().await;
        let csrf = csrf_for(&app, &cookie).await;
        let r = add(&app, &cookie, &csrf, "write", WRITE_TOKEN, true).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        let note = select_texts(&r, ".cred-result[data-stored=no] .cred-note");
        assert_eq!(
            note,
            ["GitHub rejected the token: it is mistyped, expired or revoked."]
        );
        no_secret(&r, &[WRITE_TOKEN]);
        assert!(
            app.state
                .store
                .list_forge_credentials()
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn remove_revokes_and_warns_about_the_review_fallback() {
        let stub = GithubStub::start().await;
        github_ok(&stub);
        let app = gh_app(&stub, &[]).await;
        let cookie = app.login().await;
        let csrf = csrf_for(&app, &cookie).await;
        assert_eq!(
            add(&app, &cookie, &csrf, "write", WRITE_TOKEN, true)
                .await
                .status,
            StatusCode::OK
        );
        axle::service::settings::set(
            &*app.state.store,
            app.clock.now(),
            SettingScope::User,
            "review.request_as",
            &json!("pat"),
        )
        .await
        .unwrap();
        let page = app.get("/ui/settings", Some(&cookie)).await;
        let consequence = select_texts(&page, "#github-credentials dialog .dialog-consequence");
        assert_eq!(consequence.len(), 1);
        assert!(
            consequence[0].contains("review requests will then be posted with the GitHub App"),
            "{consequence:?}"
        );
        let id = app.state.store.list_forge_credentials().await.unwrap()[0].id;
        // Without the CSRF token: refused, nothing revoked.
        let r = app
            .post_form(
                &format!("/ui/settings/github/credentials/{id}/remove"),
                Some(&cookie),
                "",
            )
            .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN);
        assert_eq!(
            app.state
                .store
                .list_forge_credentials()
                .await
                .unwrap()
                .len(),
            1
        );
        let r = app
            .post_form(
                &format!("/ui/settings/github/credentials/{id}/remove"),
                Some(&cookie),
                &form(&csrf, &[]),
            )
            .await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
        assert_eq!(
            r.location.as_deref(),
            Some("/ui/settings?scope=user#github-credentials")
        );
        assert!(
            app.state
                .store
                .list_forge_credentials()
                .await
                .unwrap()
                .is_empty()
        );
        let page = app.get("/ui/settings", Some(&cookie)).await;
        assert!(
            select_texts(&page, "#github-credentials .notice")
                .iter()
                .any(|t| t.contains("review requests are posted with the GitHub App")),
        );
        // Removing it again: not found.
        let r = app
            .post_form(
                &format!("/ui/settings/github/credentials/{id}/remove"),
                Some(&cookie),
                &form(&csrf, &[]),
            )
            .await;
        assert_eq!(r.status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn adding_without_csrf_is_refused_and_sends_nothing() {
        let stub = GithubStub::start().await;
        github_ok(&stub);
        let app = gh_app(&stub, &[]).await;
        let cookie = app.login().await;
        let r = app
            .post_form(
                "/ui/settings/github/tokens",
                Some(&cookie),
                &format!("role=read&pat={READ_TOKEN}"),
            )
            .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN);
        no_secret(&r, &[READ_TOKEN]);
        assert!(stub.requests().is_empty(), "nothing sent to GitHub");
        assert!(
            app.state
                .store
                .list_forge_credentials()
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn without_a_secret_key_the_form_is_replaced_by_how_to_enable_it() {
        let app = app().await;
        let cookie = app.login().await;
        let page = app.get("/ui/settings", Some(&cookie)).await;
        assert!(
            page.attrs("#github-credentials input[name=pat]", "name")
                .is_empty()
        );
        assert!(
            select_texts(&page, "#github-credentials .cred-no-key")[0].contains("AXL_SECRET_KEY")
        );
        let csrf = csrf_for(&app, &cookie).await;
        let r = add(&app, &cookie, &csrf, "read", READ_TOKEN, true).await;
        assert!(
            select_texts(&r, ".cred-result[data-stored=no] .cred-note")[0]
                .contains("AXL_SECRET_KEY")
        );
        no_secret(&r, &[READ_TOKEN]);
    }
}

#[tokio::test]
async fn a_token_stored_for_another_host_is_listed_apart_and_not_counted() {
    use axle::clock::Clock;
    use axle::store::{CredentialPurpose, ForgeCredentialKind, NewForgeCredential};
    let stub = crate::github_stub::GithubStub::start().await;
    let url = stub.url.clone();
    let app = app_with(move |c| {
        *c = ServerConfig::from_lookup(|k| match k {
            "DATABASE_URL" => Some("sqlite::memory:".into()),
            "AXL_ADMIN_SECRET" => Some(SECRET.into()),
            "AXL_GITHUB_API_URL" => Some(url.clone()),
            "AXL_SECRET_KEY" => Some("BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=".into()),
            "AXL_GITHUB_MERGE_TOKEN" => Some("ghp_envMergeSecretLMNO".into()),
            _ => None,
        })
        .unwrap();
    })
    .await;
    // A write token stored while the server talked to another GitHub.
    let old = app
        .state
        .store
        .put_forge_credential(&NewForgeCredential {
            forge: "github",
            host: "ghe.example.com",
            kind: ForgeCredentialKind::Pat,
            purpose: CredentialPurpose::Merge,
            sealed: "sealed-elsewhere",
            key_id: "k1",
            last4: Some("OLD4"),
            account_login: Some("mario-ghe"),
            permissions: None,
            expires_at: None,
            created_by: "owner",
            now: app.clock.now(),
        })
        .await
        .unwrap();
    axle::service::settings::set(
        &*app.state.store,
        app.clock.now(),
        SettingScope::User,
        "review.request_as",
        &json!("pat"),
    )
    .await
    .unwrap();
    let cookie = app.login().await;
    let page = app.get("/ui/settings", Some(&cookie)).await;
    // The current list has only the env merge token, and it is in use.
    assert_eq!(
        select_texts(
            &page,
            "#github-credentials .cred-list:not(.cred-others) .cred-last4"
        ),
        ["LMNO"]
    );
    let uses = select_texts(
        &page,
        "#github-credentials li[id=github-env-merge] .cred-uses li",
    );
    assert!(uses[0].starts_with("Writing and merging"), "{uses:?}");
    // The other host's token is apart, names its host, and can be removed.
    assert_eq!(
        select_texts(&page, "#github-credentials-other"),
        ["Other hosts (not used)"]
    );
    let other = format!(
        "#github-credentials .cred-others li[id=github-cred-{}]",
        old.id
    );
    assert_eq!(
        select_texts(&page, &format!("{other} .cred-last4")),
        ["OLD4"]
    );
    assert!(select_texts(&page, &format!("{other} .cred-origin"))[0].contains("ghe.example.com"));
    assert_eq!(
        page.attrs(&format!("{other} dialog form"), "action"),
        [format!("/ui/settings/github/credentials/{}/remove", old.id)]
    );
    // The env merge token, not the other host's token, serves review requests: no warning.
    assert!(
        select_texts(&page, "#github-credentials .notice").is_empty(),
        "the env merge token still serves review requests"
    );
    let csrf = csrf_for(&app, &cookie).await;
    let r = app
        .post_form(
            &format!("/ui/settings/github/credentials/{}/remove", old.id),
            Some(&cookie),
            &form(&csrf, &[]),
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(
        app.state
            .store
            .list_forge_credentials()
            .await
            .unwrap()
            .is_empty()
    );
}
