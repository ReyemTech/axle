//! Settings (UI rework 5/6): sections with an index, search (in place and `?q=`), overrides
//! visible from both scopes, the bar's project scope, save on change with Undo, and the
//! no-script section save. `tests/ui_settings.rs` covers each key's values and wording.

use super::*;
use axle::settings::{KEYS, SettingScope};
use axle::store::ProjectConfigSyncFinish;
use serde_json::json;

fn row(key: &str) -> String {
    format!("li[id=\"setting-{key}\"]")
}

/// A one-key write as htmx sends it (save on change, Reset, Undo): status, headers, body.
pub(super) async fn hx_post(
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

pub(super) async fn stored(app: &App, scope: SettingScope, key: &str) -> Option<serde_json::Value> {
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
async fn every_key_sits_in_one_of_ten_sections() {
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
            "Work and wake-ups 27",
            "Autonomy 10",
            "Review 12",
            "Delivery 27",
            "Needs you 4",
            "Handoff 5",
            "Knowledge 4",
            "Done 1",
            "Agent context 4",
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
            "work.plan_auto_approve",
            "work.plan_low",
            "work.autonomy_idle_minutes",
            "work.autonomy_max_nudges",
            "work.autonomy_reminder_minutes",
            "work.autonomy_busy_minutes",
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
        select_texts(&page, "#section-review li.setting .row-key")[..5],
        [
            "review.max_rounds",
            "review.request_message",
            "review.request_as",
            "review.reply_as",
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
async fn agent_instructions_save_as_text_up_to_their_byte_cap() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let page = app.get("/ui/settings", Some(&cookie)).await;
    let key = "agent.instructions";
    assert_eq!(
        page.attrs(&format!("#section-agent {} textarea", row(key)), "rows"),
        ["10"]
    );
    let save = |value: &str| {
        let field = format!("{key}:value");
        form(
            &csrf,
            &[
                ("scope", "user"),
                ("section", "agent"),
                ("key", key),
                (field.as_str(), value),
            ],
        )
    };
    let (status, _, body) = hx_post(
        &app,
        &cookie,
        "/ui/settings/set",
        save("Use conventional commits.\r\nNever merge."),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        stored(&app, SettingScope::User, key).await,
        Some(json!("Use conventional commits.\nNever merge."))
    );
    // 2,001 two-byte characters are within a character cap but over the byte cap.
    let (_, headers, _) =
        hx_post(&app, &cookie, "/ui/settings/set", save(&"é".repeat(2_001))).await;
    let trigger = headers.get("hx-trigger").unwrap().to_str().unwrap();
    assert!(trigger.contains("4000 bytes"), "{trigger}");
    assert_eq!(
        stored(&app, SettingScope::User, key).await,
        Some(json!("Use conventional commits.\nNever merge."))
    );
}

#[tokio::test]
async fn agent_context_page_shows_composed_hook_and_fixed_server_instructions() {
    let app = app().await;
    let cookie = app.login().await;
    let page = app.get("/ui/settings/context", Some(&cookie)).await;
    let text = page.text();
    assert!(text.contains("Workspace defaults"));
    assert!(text.contains("Composed context bundle"));
    assert!(text.contains("What a fresh SessionStart receives"));
    assert!(text.contains("Claude Code · additionalContext"));
    assert!(text.contains("Codex · additionalContext"));
    assert!(text.contains("Codex · systemMessage"));
    assert!(text.contains("OpenCode: fixed MCP server instructions below"));
    assert!(text.contains("10,000-character figure is a display reference"));
    assert!(text.contains("8,000 bytes"));
    assert!(text.contains("Fixed MCP server instructions"));
    assert!(text.contains("4,096-character display budget"));
    assert!(text.contains("Identity is automatic"));
    assert_eq!(
        page.attrs("#context-layers p[data-count]", "data-count"),
        ["0"]
    );
    let hook_counts = page.attrs("#context-hook p[data-count]", "data-count");
    assert_eq!(hook_counts.len(), 2);
    assert!(
        hook_counts
            .iter()
            .all(|n| n.parse::<usize>().is_ok_and(|n| n > 0 && n <= 10_000))
    );
    assert!(
        page.attrs("#context-server p[data-count]", "data-count")[0]
            .parse::<usize>()
            .is_ok_and(|n| n > 0 && n <= 4_096)
    );
}

#[tokio::test]
async fn agent_context_follows_remembered_scope_but_explicit_user_scope_wins() {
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
        "http://localhost/ui/settings/context",
    )
    .await;
    let scoped_cookie = format!("{cookie}; {}", super::nav::scope_pair(&cookies));

    let remembered = app.get("/ui/settings/context", Some(&scoped_cookie)).await;
    assert!(remembered.body.contains("acme/platform-infra"));
    assert!(remembered.body.contains(&format!("scope={id}")));

    let defaults = app
        .get("/ui/settings/context?scope=user", Some(&scoped_cookie))
        .await;
    assert!(defaults.body.contains("Workspace defaults"));
    assert!(!defaults.body.contains(&format!("scope={id}#section-agent")));
}

#[tokio::test]
async fn agent_context_lists_served_skills_and_turns_them_off_per_project() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let id = infra.agent.project_id.unwrap();
    let commit = "c".repeat(40);
    let source = |repo: &str| axle::store::AgentSourceWrite {
        id: uuid::Uuid::now_v7(),
        repo: repo.into(),
        path: String::new(),
        reference: "main".into(),
        revision: commit.clone(),
        policy: "review".into(),
        mode: "serve".into(),
        applies_to: json!("all"),
        audience: json!([]),
        live_commit: None,
        seen_commit: None,
        origin: None,
        now: axle::clock::Clock::now(&*app.clock),
    };
    for (repo, name) in [("acme/skills", "review"), ("acme/tools", "deploy")] {
        app.state.store.put_source(&source(repo)).await.unwrap();
        app.state.skills.insert(
            repo,
            "",
            &commit,
            true,
            vec![axle::service::sources::Skill {
                name: name.into(),
                description: format!("{name} <b>text</b>"),
                body: "Body.".into(),
                always: false,
                path: format!("skills/{name}/SKILL.md"),
                files: Default::default(),
            }],
        );
    }
    let path = format!("/ui/settings/context?scope={id}");
    let page = app.get(&path, Some(&cookie)).await;
    assert!(page.body.contains("<code>review</code>"));
    // The source's description is escaped, never markup.
    assert!(
        page.body
            .contains("<td>review &#60;b&#62;text&#60;/b&#62;</td>")
    );
    assert!(page.body.contains("Turn off here"));
    // Each served skill shows its commit and digest.
    let digest = axle::service::skills::digest(&axle::service::sources::Skill {
        name: "review".into(),
        description: String::new(),
        body: "Body.".into(),
        always: false,
        path: String::new(),
        files: Default::default(),
    });
    assert_eq!(digest.len(), 12);
    assert!(
        page.body
            .contains(&format!("<td><code>{digest}</code></td>"))
    );
    assert!(page.body.contains("<td><code>ccccccc</code></td>"));

    let switch = |kind: &str, target: &str, state: &str| {
        form(
            &csrf,
            &[
                ("project", &id.to_string()),
                ("kind", kind),
                ("target", target),
                ("state", state),
            ],
        )
    };
    let done = app
        .post_form(
            "/ui/settings/context/switch",
            Some(&cookie),
            &switch("skill", "review", "off"),
        )
        .await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    let page = app.get(&path, Some(&cookie)).await;
    assert!(page.body.contains("Skills off for this project"));
    assert!(page.body.contains("turned off for this project"));

    // Turning a source off removes its skills; turning it on restores them.
    app.post_form(
        "/ui/settings/context/switch",
        Some(&cookie),
        &switch("source", "acme/tools", "off"),
    )
    .await;
    let page = app.get(&path, Some(&cookie)).await;
    assert!(page.body.contains("Off for this project"));
    assert!(!page.body.contains("<code>deploy</code>"));
    app.post_form(
        "/ui/settings/context/switch",
        Some(&cookie),
        &switch("source", "acme/tools", "on"),
    )
    .await;
    let page = app.get(&path, Some(&cookie)).await;
    assert!(page.body.contains("<code>deploy</code>"));

    let bad = app
        .post_form(
            "/ui/settings/context/switch",
            Some(&cookie),
            &switch("plugin", "x", "off"),
        )
        .await;
    assert_eq!(bad.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn a_project_edits_only_its_own_instructions_layer() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let id = infra.agent.project_id.unwrap();
    let key = "agent.instructions";
    let save = |scope: &str, value: &str| {
        let field = format!("{key}:value");
        form(
            &csrf,
            &[
                ("scope", scope),
                ("section", "agent"),
                ("key", key),
                (field.as_str(), value),
            ],
        )
    };
    let (status, _, body) = hx_post(
        &app,
        &cookie,
        "/ui/settings/set",
        save("user", "Owner text."),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // The project's editor starts blank: the owner's text is added for it already.
    let tab = app
        .get(&format!("/ui/settings?scope={id}"), Some(&cookie))
        .await;
    assert_eq!(select_texts(&tab, &format!("{} textarea", row(key))), [""]);
    let scope = id.to_string();
    // Without script, saving the untouched section stores nothing for the project.
    let field = format!("{key}:value");
    let r = app
        .post_form(
            "/ui/settings/section",
            Some(&cookie),
            &form(
                &csrf,
                &[
                    ("scope", scope.as_str()),
                    ("section", "agent"),
                    (field.as_str(), ""),
                ],
            ),
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(stored(&app, SettingScope::Project(id), key).await, None);
    let (status, _, body) = hx_post(
        &app,
        &cookie,
        "/ui/settings/set",
        save(&scope, "Project text."),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        stored(&app, SettingScope::Project(id), key).await,
        Some(json!("Project text."))
    );
    assert_eq!(
        stored(&app, SettingScope::User, key).await,
        Some(json!("Owner text."))
    );
    // Its editor shows its own text; the owner's tab still shows the owner's.
    let tab = app
        .get(&format!("/ui/settings?scope={id}"), Some(&cookie))
        .await;
    assert_eq!(
        select_texts(&tab, &format!("{} textarea", row(key))),
        ["Project text."]
    );
    let page = app.get("/ui/settings?scope=user", Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, &format!("{} textarea", row(key))),
        ["Owner text."]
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

/// `delivery.github_budget_percent`: shown in words with its default of 60, saved per
/// project, and 0 or more than 100 refused.
#[tokio::test]
async fn the_github_budget_share_renders_saves_and_refuses_out_of_range() {
    let key = "delivery.github_budget_percent";
    let field = "delivery.github_budget_percent:value";
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let id = infra.agent.project_id.unwrap();
    let csrf = csrf_for(&app, &cookie).await;
    let page = app.get("/ui/settings?scope=user", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(
        select_texts(&page, &format!("#section-delivery {} .row-title", row(key))),
        ["GitHub budget share"]
    );
    assert_eq!(
        select_texts(&page, &format!("{} .setting-value", row(key))),
        ["60% of each GitHub credential's rate budget"]
    );
    assert_eq!(
        select_texts(&page, &format!("{} .setting-source", row(key))),
        ["Built-in default"]
    );
    for bad in ["0", "101"] {
        let body = form(&csrf, &[("scope", "user"), ("key", key), (field, bad)]);
        let (status, headers, body) = hx_post(&app, &cookie, "/ui/settings/set", body).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let trigger = headers.get("hx-trigger").unwrap().to_str().unwrap();
        assert!(trigger.contains("Not saved"), "{bad}: {trigger}");
        assert!(trigger.contains("from 1 to 100"), "{bad}: {trigger}");
        assert_eq!(stored(&app, SettingScope::User, key).await, None, "{bad}");
    }
    let body = form(
        &csrf,
        &[("scope", &id.to_string()), ("key", key), (field, "35")],
    );
    let (status, _, body) = hx_post(&app, &cookie, "/ui/settings/set", body).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        stored(&app, SettingScope::Project(id), key).await,
        Some(json!(35))
    );
    let tab = app
        .get(&format!("/ui/settings?scope={id}"), Some(&cookie))
        .await;
    assert_eq!(
        select_texts(&tab, &format!("{} .setting-value", row(key))),
        ["35% of each GitHub credential's rate budget"]
    );
    assert_eq!(
        select_texts(&tab, &format!("{} .setting-source", row(key))),
        ["Overridden for this project"]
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
    assert_eq!(forms.len(), 10);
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

// ---------------------------------------------------------------- auto-merge risk tiers

const TIERS: &str = "delivery.auto_merge_tiers";

/// A `lines` field's text exactly as the page holds it (untrimmed).
fn raw_text(page: &Page, css: &str) -> Vec<String> {
    let sel = Selector::parse(css).unwrap();
    page.html()
        .select(&sel)
        .map(|e| e.text().collect::<String>())
        .collect()
}

/// The risk tiers as the engine reads them, for `scope`, and how they tier `paths`.
async fn engine_tiers(
    app: &App,
    project: Option<axle::domain::ProjectId>,
    paths: &[&str],
) -> Vec<String> {
    use axle::delivery::engine::model::ChangedFile;
    use axle::delivery::engine::risk_tiers::classify;
    let tiers = axle::service::settings::effective_with_presets(&*app.state.store, project)
        .await
        .unwrap()
        .auto_merge_tiers();
    paths
        .iter()
        .map(|p| {
            let file = ChangedFile {
                path: (*p).to_string(),
                additions: 1,
                deletions: 0,
                change: "modified".into(),
                previous_path: None,
            };
            classify(&tiers, &[file], true).tier.as_str().to_string()
        })
        .collect()
}

/// The risk tiers are a list editor, not JSON: the default as a choice, each list one glob
/// per line in a full-width, never-wrapped field, and the saved JSON read-only under "View
/// JSON". On your defaults and on a project alike.
#[tokio::test]
async fn risk_tiers_render_as_a_list_editor() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let id = infra.agent.project_id.unwrap();
    for scope in ["user".to_string(), id.to_string()] {
        let page = app
            .get(&format!("/ui/settings?scope={scope}"), Some(&cookie))
            .await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        let r = row(TIERS);
        assert_eq!(page.attrs(&r, "class"), ["row setting setting-wide"]);
        assert_eq!(
            page.attrs(&format!("{r} select"), "name"),
            [format!("{TIERS}:default"), format!("{TIERS}:presets")]
        );
        let default = format!("{r} select[name='{TIERS}:default']");
        assert_eq!(
            select_texts(&page, &format!("{default} option")),
            ["Low risk", "High risk"]
        );
        assert_eq!(
            select_texts(&page, &format!("{default} option[selected]")),
            ["High risk"]
        );
        let lists = format!("{r} textarea.list-editor");
        assert_eq!(
            page.attrs(&lists, "name"),
            [format!("{TIERS}:high"), format!("{TIERS}:low")]
        );
        assert_eq!(page.attrs(&lists, "wrap"), ["off", "off"]);
        assert_eq!(
            page.attrs(&lists, "aria-describedby"),
            [format!("{TIERS}-high-check"), format!("{TIERS}-low-check")]
        );
        assert_eq!(
            raw_text(&page, &lists),
            [
                axle::settings::DEFAULT_HIGH_RISK_GLOBS.join("\n"),
                String::new()
            ]
        );
        assert_eq!(page.attrs(&lists, "rows"), ["12", "3"]);
        assert_eq!(
            select_texts(&page, &format!("{r} label")),
            [
                "Default for unmatched paths",
                "Presets",
                "High-risk paths, one glob per line",
                "Low-risk paths, one glob per line",
                "Test a path"
            ]
        );
        // No JSON to type any more; the JSON is there to copy.
        assert!(
            page.attrs(&format!("{r} [name='{TIERS}:value']"), "name")
                .is_empty()
        );
        assert_eq!(
            select_texts(&page, &format!("{r} details.setting-json summary")),
            ["View JSON", "What this covers"]
        );
        let json: serde_json::Value =
            serde_json::from_str(&select_texts(&page, &format!("{r} .setting-json-value"))[0])
                .unwrap();
        assert_eq!(
            json,
            json!({"high": axle::settings::DEFAULT_HIGH_RISK_GLOBS, "low": [], "default": "high"})
        );
    }
    // The live check ships on every page, served as JavaScript from this origin.
    let page = app.get("/ui/settings", Some(&cookie)).await;
    assert!(
        page.attrs("script", "src")
            .contains(&axle::ui::assets::url("settings.js"))
    );
}

/// Saving the list editor in place (htmx): lines trimmed, blanks and duplicates dropped,
/// globs normalised, and what is stored is exactly what the engine reads.
#[tokio::test]
async fn risk_tiers_save_from_the_list_editor() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let id = infra.agent.project_id.unwrap();
    let project = id.to_string();
    let high = format!("{TIERS}:high");
    let low = format!("{TIERS}:low");
    let default = format!("{TIERS}:default");
    let body = form(
        &csrf,
        &[
            ("scope", project.as_str()),
            ("key", TIERS),
            (default.as_str(), "low"),
            (
                high.as_str(),
                "  src/store/\r\n\r\nsrc/store/**\r\nsrc/delivery/github/credentials.rs  \r\n",
            ),
            (low.as_str(), "docs/**\n./docs/**\n\n"),
        ],
    );
    let (status, _, html) = hx_post(&app, &cookie, "/ui/settings/set", body).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("Saved Auto-merge risk tiers"), "{html}");
    let want = json!({
        "high": ["src/store/**", "src/delivery/github/credentials.rs"],
        "low": ["docs/**"],
        "default": "low",
    });
    let scope = SettingScope::Project(id);
    assert_eq!(stored(&app, scope, TIERS).await, Some(want.clone()));
    // The engine reads the same value: the effective setting is the stored JSON, and it
    // tiers paths by it.
    let effective = axle::service::settings::effective(&*app.state.store, Some(id))
        .await
        .unwrap();
    let value = effective
        .entries
        .iter()
        .find(|e| e.spec.key == TIERS)
        .map(|e| e.value.clone());
    assert_eq!(value, Some(want));
    assert_eq!(
        engine_tiers(
            &app,
            Some(id),
            &["src/store/tasks.rs", "docs/web-ui.md", "src/ui/settings.rs"]
        )
        .await,
        ["high", "low", "low"]
    );
    // Your defaults are untouched, and the engine there still reads the built-in tiers.
    assert_eq!(stored(&app, SettingScope::User, TIERS).await, None);
    assert_eq!(
        engine_tiers(&app, None, &["src/ui/settings.rs"]).await,
        ["high"]
    );
    // The row comes back with the saved lines.
    let page = app
        .get(&format!("/ui/settings?scope={project}"), Some(&cookie))
        .await;
    assert_eq!(
        raw_text(&page, &format!("{} textarea.list-editor", row(TIERS))),
        [
            "src/store/**\nsrc/delivery/github/credentials.rs".to_string(),
            "docs/**".to_string()
        ]
    );
    assert_eq!(
        select_texts(&page, &format!("{} .setting-value", row(TIERS))),
        ["2 high-risk globs · 1 low-risk glob · other paths low"]
    );
}

/// Presets named in the list editor are stored with the tiers and merged in when the engine
/// reads them; your own presets are saved as JSON in your defaults and named `custom:`.
#[tokio::test]
async fn risk_tiers_presets_save_and_merge() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let id = infra.agent.project_id.unwrap();
    let project = id.to_string();
    const PRESETS: &str = "delivery.auto_merge_presets";
    let value = format!("{PRESETS}:value");
    let body = form(
        &csrf,
        &[
            ("scope", "user"),
            ("key", PRESETS),
            (
                value.as_str(),
                r#"{"mine": {"description": "Ours", "high": ["db/**"], "low": ["site/**"],
                    "default": "low"}}"#,
            ),
        ],
    );
    let (status, _, html) = hx_post(&app, &cookie, "/ui/settings/set", body).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    let presets = format!("{TIERS}:presets");
    let default = format!("{TIERS}:default");
    let high = format!("{TIERS}:high");
    let low = format!("{TIERS}:low");
    let body = form(
        &csrf,
        &[
            ("scope", project.as_str()),
            ("key", TIERS),
            (presets.as_str(), "custom:mine, docs"),
            (default.as_str(), "low"),
            (high.as_str(), "secrets/**"),
            (low.as_str(), ""),
        ],
    );
    let (status, _, html) = hx_post(&app, &cookie, "/ui/settings/set", body).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert_eq!(
        stored(&app, SettingScope::Project(id), TIERS).await,
        Some(
            json!({"presets": ["custom:mine", "docs"], "high": ["secrets/**"], "low": [],
                    "default": "low"})
        )
    );
    // `docs` is high by default, so unmatched paths are high; each layer's globs count.
    assert_eq!(
        engine_tiers(
            &app,
            Some(id),
            &[
                "site/a.html",
                "docs/a.md",
                "db/x.sql",
                "mkdocs.yml",
                "secrets/k",
                "src/x"
            ]
        )
        .await,
        ["low", "low", "high", "high", "high", "high"]
    );
    let page = app
        .get(&format!("/ui/settings?scope={project}"), Some(&cookie))
        .await;
    assert_eq!(
        page.attrs(
            &format!("{} select[name='{presets}'] option[selected]", row(TIERS)),
            "value"
        ),
        ["docs", "custom:mine"]
    );
    assert_eq!(
        select_texts(&page, &format!("{} .setting-value", row(TIERS))),
        [
            "presets custom:mine, docs · plus 1 high-risk glob · 0 low-risk globs · own default \
          low, the strictest default applies"
        ]
    );
    // A name that is not a preset name is refused, and nothing changes.
    let body = form(
        &csrf,
        &[
            ("scope", project.as_str()),
            ("key", TIERS),
            (presets.as_str(), "Rust!"),
            (default.as_str(), "low"),
            (high.as_str(), ""),
            (low.as_str(), ""),
        ],
    );
    let (_, headers, _) = hx_post(&app, &cookie, "/ui/settings/set", body).await;
    let trigger = headers["hx-trigger"].to_str().unwrap();
    assert!(trigger.contains("not a preset name"), "{trigger}");
    assert_eq!(
        stored(&app, SettingScope::Project(id), TIERS)
            .await
            .unwrap()["presets"],
        json!(["custom:mine", "docs"])
    );
    // Deleting the custom preset makes every path high, rather than dropping its globs.
    let body = form(
        &csrf,
        &[("scope", "user"), ("key", PRESETS), (value.as_str(), "{}")],
    );
    let (status, _, html) = hx_post(&app, &cookie, "/ui/settings/set", body).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert_eq!(
        engine_tiers(&app, Some(id), &["site/a.html", "docs/a.md"]).await,
        ["high", "high"]
    );
}

/// The presets field is the shared multi-select picker: the built-in presets in one group,
/// your own (`custom:<name>`) in another, each with its description; the saved ones
/// selected. A saved name that no longer names a preset stays selected, labelled unknown.
#[tokio::test]
async fn risk_tier_presets_are_a_multi_select_picker() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let id = infra.agent.project_id.unwrap();
    let project = id.to_string();
    let value = "delivery.auto_merge_presets:value".to_string();
    let body = form(
        &csrf,
        &[
            ("scope", "user"),
            ("key", "delivery.auto_merge_presets"),
            (
                value.as_str(),
                r#"{"mine": {"description": "Ours", "high": [], "low": [], "default": "high"}}"#,
            ),
        ],
    );
    let (status, _, html) = hx_post(&app, &cookie, "/ui/settings/set", body).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    let presets = format!("{TIERS}:presets");
    let default = format!("{TIERS}:default");
    let body = form(
        &csrf,
        &[
            ("scope", project.as_str()),
            ("key", TIERS),
            (presets.as_str(), "rust, custom:gone"),
            (default.as_str(), "high"),
        ],
    );
    let (status, _, html) = hx_post(&app, &cookie, "/ui/settings/set", body).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    let page = app
        .get(&format!("/ui/settings?scope={project}"), Some(&cookie))
        .await;
    let picker = format!("{} select[name='{presets}']", row(TIERS));
    assert_eq!(page.attrs(&picker, "data-picker"), [""]);
    assert_eq!(page.attrs(&picker, "multiple"), [""]);
    assert_eq!(
        page.attrs(&picker, "data-picker-placeholder"),
        ["Add presets"]
    );
    assert_eq!(
        page.attrs(&format!("{picker} optgroup"), "label"),
        ["Built-in", "Your presets"]
    );
    assert_eq!(
        page.attrs(&format!("{picker} optgroup option"), "value"),
        [
            "rust",
            "node",
            "react",
            "nextjs",
            "laravel",
            "helm",
            "terraform",
            "docs",
            "custom:mine"
        ]
    );
    assert_eq!(
        page.attrs(
            &format!("{picker} option[value='custom:mine']"),
            "data-hint"
        ),
        ["Ours"]
    );
    let rust_hint = page.attrs(&format!("{picker} option[value='rust']"), "data-hint");
    assert!(rust_hint[0].starts_with("A Rust crate"), "{rust_hint:?}");
    // A built-in option says how many globs it adds.
    assert!(rust_hint[0].ends_with(" · 14 high, 6 low"), "{rust_hint:?}");
    assert_eq!(
        page.attrs(&format!("{picker} option[selected]"), "value"),
        ["rust", "custom:gone"]
    );
    assert_eq!(
        select_texts(&page, &format!("{picker} option[value='custom:gone']")),
        ["custom:gone (unknown)"]
    );
    // Saving the row as the page holds it keeps the unknown name.
    let body = form(
        &csrf,
        &[
            ("scope", project.as_str()),
            ("key", TIERS),
            (presets.as_str(), "rust"),
            (presets.as_str(), "custom:gone"),
            (default.as_str(), "high"),
        ],
    );
    let (status, _, html) = hx_post(&app, &cookie, "/ui/settings/set", body).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert_eq!(
        stored(&app, SettingScope::Project(id), TIERS)
            .await
            .unwrap()["presets"],
        json!(["rust", "custom:gone"])
    );
}

/// Saving your presets in place brings the risk-tiers row back too (out of band, same
/// scope), so its picker offers a new `custom:<name>` at once; so does Reset.
#[tokio::test]
async fn saving_custom_presets_refreshes_the_tiers_picker() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    const PRESETS: &str = "delivery.auto_merge_presets";
    let value = format!("{PRESETS}:value");
    let body = form(
        &csrf,
        &[
            ("scope", "user"),
            ("key", PRESETS),
            (
                value.as_str(),
                r#"{"fresh": {"description": "New", "high": [], "low": [], "default": "high"}}"#,
            ),
        ],
    );
    let (status, _, html) = hx_post(&app, &cookie, "/ui/settings/set", body).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    let frag = Html::parse_fragment(&html);
    let tiers = Selector::parse(&row(TIERS)).unwrap();
    let li = frag.select(&tiers).next().expect(&html);
    assert_eq!(
        li.value().attr("hx-swap-oob"),
        Some("outerHTML:[id='setting-delivery.auto_merge_tiers'][data-scope='user']")
    );
    let opt = Selector::parse(&format!(
        "select[name='{TIERS}:presets'] option[value='custom:fresh']"
    ))
    .unwrap();
    assert_eq!(li.select(&opt).count(), 1, "{html}");
    // Marked as another key's refresh, so it never replaces tiers being edited.
    assert_eq!(li.value().attr("data-setting-refresh"), Some(""));
    // Reset drops it from the picker the same way.
    let body = form(&csrf, &[("scope", "user"), ("key", PRESETS)]);
    let (status, _, html) = hx_post(&app, &cookie, "/ui/settings/reset", body).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    let frag = Html::parse_fragment(&html);
    let li = frag.select(&tiers).next().expect(&html);
    assert_eq!(li.select(&opt).count(), 0, "{html}");
}

/// The picker posts `presets` once per chosen preset; every one is saved, in order. With
/// none chosen the field is absent and the tiers name no presets.
#[tokio::test]
async fn risk_tier_presets_save_from_repeated_values() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let presets = format!("{TIERS}:presets");
    let default = format!("{TIERS}:default");
    let body = form(
        &csrf,
        &[
            ("scope", "user"),
            ("key", TIERS),
            (presets.as_str(), "rust"),
            (presets.as_str(), "docs"),
            (presets.as_str(), "helm"),
            (default.as_str(), "low"),
        ],
    );
    let (status, _, html) = hx_post(&app, &cookie, "/ui/settings/set", body).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert_eq!(
        stored(&app, SettingScope::User, TIERS).await,
        Some(
            json!({"presets": ["rust", "docs", "helm"], "high": [], "low": [],
                    "default": "low"})
        )
    );
    let body = form(
        &csrf,
        &[("scope", "user"), ("key", TIERS), (default.as_str(), "low")],
    );
    let (status, _, html) = hx_post(&app, &cookie, "/ui/settings/set", body).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert_eq!(
        stored(&app, SettingScope::User, TIERS).await,
        Some(json!({"high": [], "low": [], "default": "low"}))
    );
}

/// "View JSON" follows the edits: the row's fields post to the preview, which parses and
/// checks them as a save does and answers with the JSON, or the reason a save would be
/// refused, in the same place. It never writes.
#[tokio::test]
async fn risk_tiers_json_preview_follows_the_form_and_writes_nothing() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let page = app.get("/ui/settings?scope=user", Some(&cookie)).await;
    let form_div = format!("{} .setting-form", row(TIERS));
    assert_eq!(page.attrs(&form_div, "hx-post"), ["/ui/settings/preview"]);
    assert_eq!(
        page.attrs(&form_div, "hx-target"),
        ["next .setting-json-live"]
    );
    assert_eq!(
        page.attrs(&format!("{} .setting-json-live pre", row(TIERS)), "class"),
        ["setting-json-value"]
    );
    let presets = format!("{TIERS}:presets");
    let default = format!("{TIERS}:default");
    let high = format!("{TIERS}:high");
    let preview = |high_text: &'static str, default_value: &'static str| {
        form(
            &csrf,
            &[
                ("scope", "user"),
                ("key", TIERS),
                (presets.as_str(), "rust"),
                (presets.as_str(), "docs"),
                (default.as_str(), default_value),
                (high.as_str(), high_text),
            ],
        )
    };
    let (status, _, html) = hx_post(
        &app,
        &cookie,
        "/ui/settings/preview",
        preview("src/store/\n", "low"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{html}");
    let frag = Html::parse_fragment(&html);
    let pre = Selector::parse("pre.setting-json-value").unwrap();
    let text: String = frag.select(&pre).next().expect(&html).text().collect();
    let json: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        json,
        json!({"presets": ["rust", "docs"], "high": ["src/store/**"], "low": [],
               "default": "low"})
    );
    let error = |html: &str| {
        let frag = Html::parse_fragment(html);
        let p = Selector::parse("p.setting-error[role='status']").unwrap();
        frag.select(&p)
            .next()
            .map(|e| e.text().collect::<String>())
            .unwrap_or_default()
    };
    let (status, _, html) = hx_post(
        &app,
        &cookie,
        "/ui/settings/preview",
        preview("src/[", "low"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(
        error(&html).contains("High-risk line 1: invalid glob"),
        "{html}"
    );
    let (status, _, html) =
        hx_post(&app, &cookie, "/ui/settings/preview", preview("", "medium")).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(error(&html).contains("must be low or high"), "{html}");
    assert_eq!(stored(&app, SettingScope::User, TIERS).await, None);
}

/// A bad glob is named by its list and line (blank lines counted, as the field shows them),
/// and nothing is saved. In place the row keeps what was typed (only a toast comes back);
/// without script the page comes back with the section as typed.
#[tokio::test]
async fn a_bad_glob_names_its_line_and_keeps_the_input() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let high = format!("{TIERS}:high");
    let low = format!("{TIERS}:low");
    let default = format!("{TIERS}:default");
    let typed_high = "src/store/**\n\nsrc/[\nCargo.toml";
    let fields = |extra: &[(&str, &str)]| {
        let mut all = vec![
            ("scope", "user"),
            (default.as_str(), "low"),
            (high.as_str(), typed_high),
            (low.as_str(), "docs/**"),
        ];
        all.extend_from_slice(extra);
        form(&csrf, &all)
    };
    let want = "High-risk line 3: invalid glob \\\"src/[\\\"";
    // In place: a warning toast, the row not swapped.
    let (status, headers, body) =
        hx_post(&app, &cookie, "/ui/settings/set", fields(&[("key", TIERS)])).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_empty(), "{body}");
    assert_eq!(headers["hx-reswap"], "none");
    let trigger = headers["hx-trigger"].to_str().unwrap();
    assert!(trigger.contains(want), "{trigger}");
    assert!(trigger.contains("Not saved"), "{trigger}");
    let bad_low = form(
        &csrf,
        &[
            ("scope", "user"),
            ("key", TIERS),
            (default.as_str(), "low"),
            (high.as_str(), ""),
            (low.as_str(), "docs/**\n/etc/passwd"),
        ],
    );
    let (_, headers, _) = hx_post(&app, &cookie, "/ui/settings/set", bad_low).await;
    let trigger = headers["hx-trigger"].to_str().unwrap();
    assert!(
        trigger.contains("Low-risk line 2: invalid glob \\\"/etc/passwd\\\": must be relative"),
        "{trigger}"
    );
    assert_eq!(stored(&app, SettingScope::User, TIERS).await, None);

    // Without script: the section form comes back (422) as typed, the row says why, and
    // another row's change in the same section is kept on screen, not saved.
    let r = app
        .post_form(
            "/ui/settings/section",
            Some(&cookie),
            &fields(&[
                ("section", "delivery"),
                ("delivery.auto_merge:value", "shadow"),
            ]),
        )
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);
    let row_error = select_texts(&r, &format!("{} [data-setting-error]", row(TIERS)));
    assert_eq!(row_error.len(), 1);
    assert!(
        row_error[0].starts_with("Not saved: High-risk line 3: invalid glob \"src/[\""),
        "{row_error:?}"
    );
    let page_error = select_texts(&r, "p.error[role=alert]");
    assert!(
        page_error
            .iter()
            .any(|t| t.starts_with("Auto-merge risk tiers: Not saved: High-risk line 3")),
        "{page_error:?}"
    );
    assert_eq!(
        raw_text(&r, &format!("{} textarea.list-editor", row(TIERS))),
        [typed_high.to_string(), "docs/**".to_string()]
    );
    assert_eq!(
        select_texts(&r, &format!("{} select option[selected]", row(TIERS))),
        ["Low risk"]
    );
    assert_eq!(
        select_texts(
            &r,
            &format!("{} select option[selected]", row("delivery.auto_merge"))
        ),
        ["Shadow: record what it would merge"]
    );
    assert_eq!(stored(&app, SettingScope::User, TIERS).await, None);
    assert_eq!(
        stored(&app, SettingScope::User, "delivery.auto_merge").await,
        None
    );
}

/// Without script the delivery section's Save posts the list editor like any row and saves
/// it; with nothing changed it writes nothing.
#[tokio::test]
async fn without_script_the_list_editor_saves_with_its_section() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let high = format!("{TIERS}:high");
    let low = format!("{TIERS}:low");
    let default = format!("{TIERS}:default");
    let defaults = axle::settings::DEFAULT_HIGH_RISK_GLOBS.join("\r\n");
    let section = |high_text: &str| {
        form(
            &csrf,
            &[
                ("scope", "user"),
                ("section", "delivery"),
                (default.as_str(), "high"),
                (high.as_str(), high_text),
                (low.as_str(), ""),
            ],
        )
    };
    // Unchanged: the inherited built-in default stays a default.
    let r = app
        .post_form("/ui/settings/section", Some(&cookie), &section(&defaults))
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(stored(&app, SettingScope::User, TIERS).await, None);
    // One glob more is saved.
    let more = format!("{defaults}\r\nsrc/settings.rs\r\n");
    let r = app
        .post_form("/ui/settings/section", Some(&cookie), &section(&more))
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(
        r.location.as_deref(),
        Some("/ui/settings?scope=user#section-delivery")
    );
    let mut want: Vec<&str> = axle::settings::DEFAULT_HIGH_RISK_GLOBS.to_vec();
    want.push("src/settings.rs");
    assert_eq!(
        stored(&app, SettingScope::User, TIERS).await,
        Some(json!({"high": want, "low": [], "default": "high"}))
    );
    assert_eq!(
        engine_tiers(&app, None, &["src/settings.rs", "README.md"]).await,
        ["high", "high"]
    );
}

// ---------------------------------------------------------------- labels and presets

const LABELS: &str = "delivery.pr_labels";
const PRESETS: &str = "delivery.auto_merge_presets";

/// The text of the first element `css` selects in an htmx answer, or blank.
fn frag_text(html: &str, css: &str) -> String {
    let frag = Html::parse_fragment(html);
    let sel = Selector::parse(css).unwrap();
    frag.select(&sel)
        .next()
        .map(|e| e.text().collect::<String>())
        .unwrap_or_default()
}

/// Pull request labels are a mode and a list editor of `key = Name` lines, not JSON; a save
/// round-trips, an unknown key is refused by its line, and an empty editor saves no names.
#[tokio::test]
async fn pr_labels_edit_as_a_mode_and_name_lines() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let r = row(LABELS);
    let page = app.get("/ui/settings?scope=user", Some(&cookie)).await;
    assert!(
        page.attrs(&format!("{r} [name='{LABELS}:value']"), "name")
            .is_empty()
    );
    assert_eq!(
        select_texts(&page, &format!("{r} select[name='{LABELS}:mode'] option")),
        [
            "Shadow: record the labels it would apply",
            "Live: create and reconcile labels (needs Issues: write)"
        ]
    );
    let names = format!("{r} textarea.list-editor[name='{LABELS}:names']");
    let keys = page.attrs(&names, "data-list-keys");
    assert!(keys[0].split(' ').any(|k| k == "risk:high"), "{keys:?}");
    assert_eq!(
        select_texts(&page, &format!("{r} .setting-value")),
        ["Shadow · default label names"]
    );
    let mode = format!("{LABELS}:mode");
    let lines = format!("{LABELS}:names");
    let save = |m: &'static str, text: &'static str| {
        form(
            &csrf,
            &[
                ("scope", "user"),
                ("key", LABELS),
                (mode.as_str(), m),
                (lines.as_str(), text),
            ],
        )
    };
    let (status, _, html) = hx_post(
        &app,
        &cookie,
        "/ui/settings/set",
        save("live", " feature = type: feature \r\n\r\nagent = bot\r\n"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert_eq!(
        stored(&app, SettingScope::User, LABELS).await,
        Some(json!({"mode": "live", "names": {"feature": "type: feature", "agent": "bot"}}))
    );
    let page = app.get("/ui/settings?scope=user", Some(&cookie)).await;
    let text = raw_text(&page, &names);
    assert!(text[0].contains("feature = type: feature"), "{text:?}");
    assert!(text[0].contains("agent = bot"), "{text:?}");
    assert_eq!(
        select_texts(&page, &format!("{r} .setting-value")),
        ["Live · 2 labels renamed"]
    );
    // An unknown key is named by its line (blank lines counted); nothing changes.
    let (_, headers, _) = hx_post(
        &app,
        &cookie,
        "/ui/settings/set",
        save("live", "bug = Bug\n\nfeat = Feature"),
    )
    .await;
    let trigger = headers["hx-trigger"].to_str().unwrap();
    assert!(
        trigger.contains("Label names line 3: unknown label key"),
        "{trigger}"
    );
    assert_eq!(
        stored(&app, SettingScope::User, LABELS).await.unwrap()["names"]["agent"],
        json!("bot")
    );
    // An empty editor saves no names: every label keeps its default name.
    let (status, _, html) = hx_post(&app, &cookie, "/ui/settings/set", save("shadow", "")).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert_eq!(
        stored(&app, SettingScope::User, LABELS).await,
        Some(json!({"mode": "shadow", "names": {}}))
    );
}

/// The planning model is a list editor of `harness = model` lines whose keys are the known
/// harnesses; a save round-trips and an unknown harness is refused by its line.
#[tokio::test]
async fn planning_model_edits_as_harness_lines() {
    const KEY: &str = "work.planning_model";
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let r = row(KEY);
    let page = app.get("/ui/settings?scope=user", Some(&cookie)).await;
    let models = format!("{r} textarea.list-editor[name='{KEY}:models']");
    let keys = page.attrs(&models, "data-list-keys");
    assert!(keys[0].split(' ').any(|k| k == "claude-code"), "{keys:?}");
    assert_eq!(
        select_texts(&page, &format!("{r} .setting-value")),
        ["Best model for every harness"]
    );
    let field = format!("{KEY}:models");
    let save = |text: &'static str| {
        form(
            &csrf,
            &[("scope", "user"), ("key", KEY), (field.as_str(), text)],
        )
    };
    let (status, _, html) = hx_post(
        &app,
        &cookie,
        "/ui/settings/set",
        save("claude-code = fable\r\n\r\ncodex = best\r\n"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert_eq!(
        stored(&app, SettingScope::User, KEY).await,
        Some(json!({"claude-code": "fable", "codex": "best"}))
    );
    let page = app.get("/ui/settings?scope=user", Some(&cookie)).await;
    let text = raw_text(&page, &models);
    assert!(text[0].contains("claude-code = fable"), "{text:?}");
    let (_, headers, _) = hx_post(
        &app,
        &cookie,
        "/ui/settings/set",
        save("codex = x\n\nemacs = y"),
    )
    .await;
    let trigger = headers["hx-trigger"].to_str().unwrap();
    assert!(
        trigger.contains("Planning models line 3: unknown harness"),
        "{trigger}"
    );
    assert_eq!(
        stored(&app, SettingScope::User, KEY).await.unwrap()["codex"],
        json!("best")
    );
    // What the machines reported shows under the editor, the default marked in words.
    assert!(select_texts(&page, &format!("{r} .setting-reported li")).is_empty());
    let now = app.state.clock.now();
    let agent = app
        .state
        .store
        .upsert_agent(None, "studio", "codex", now)
        .await
        .unwrap();
    let model = |id: &str, is_default| axle::store::ReportedModel {
        id: id.into(),
        display_name: String::new(),
        resolved: None,
        is_default,
    };
    app.state
        .store
        .put_agent_models(
            agent.id,
            &[model("gpt-6.3-astra", true), model("gpt-6.2-sol", false)],
            now,
        )
        .await
        .unwrap();
    let page = app.get("/ui/settings?scope=user", Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, &format!("{r} .setting-reported li")),
        ["codex on studio: gpt-6.3-astra (default), gpt-6.2-sol"]
    );
}

/// Fleet labels are a list editor of one word per line: a save trims, drops blanks and
/// repeats, and a line with a space is refused by its line.
#[tokio::test]
async fn fleet_labels_edit_as_lines() {
    const KEY: &str = "fleet.labels";
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let r = row(KEY);
    let page = app.get("/ui/settings?scope=user", Some(&cookie)).await;
    let labels = format!("{r} textarea.list-editor[name='{KEY}:value']");
    assert_eq!(page.attrs(&labels, "data-list-words"), [""]);
    assert!(page.attrs(&labels, "data-list-keys").is_empty());
    let field = format!("{KEY}:value");
    let save = |text: &'static str| {
        form(
            &csrf,
            &[("scope", "user"), ("key", KEY), (field.as_str(), text)],
        )
    };
    let (status, _, html) = hx_post(
        &app,
        &cookie,
        "/ui/settings/set",
        save(" arm64\r\n\r\nexecutor:docker\narm64\n"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert_eq!(
        stored(&app, SettingScope::User, KEY).await,
        Some(json!(["arm64", "executor:docker"]))
    );
    let page = app.get("/ui/settings?scope=user", Some(&cookie)).await;
    assert_eq!(raw_text(&page, &labels)[0].trim(), "arm64\nexecutor:docker");
    let (_, headers, _) =
        hx_post(&app, &cookie, "/ui/settings/set", save("gpu\n\ntwo words")).await;
    let trigger = headers["hx-trigger"].to_str().unwrap();
    assert!(trigger.contains("Fleet labels line 3:"), "{trigger}");
    assert_eq!(
        stored(&app, SettingScope::User, KEY).await,
        Some(json!(["arm64", "executor:docker"]))
    );
}

/// Your presets are one group of fields per preset plus an empty group: naming the empty
/// group adds a preset, editing a group edits it, clearing a name removes it, and a bad name
/// is refused.
#[tokio::test]
async fn presets_edit_as_groups_of_fields() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let r = row(PRESETS);
    let page = app.get("/ui/settings?scope=user", Some(&cookie)).await;
    assert!(
        page.attrs(&format!("{r} [name='{PRESETS}:value']"), "name")
            .is_empty()
    );
    assert_eq!(
        select_texts(&page, &format!("{r} fieldset.setting-group legend")),
        ["New preset: name it to add it"]
    );
    assert_eq!(
        page.attrs(&format!("{r} fieldset [name]"), "name"),
        ["name", "description", "default", "high", "low"].map(|f| format!("{PRESETS}:p0:{f}"))
    );
    let f = |i: usize, name: &str| format!("{PRESETS}:p{i}:{name}");
    let names: Vec<String> = (0..2)
        .flat_map(|i| ["name", "description", "default", "high", "low"].map(|n| f(i, n)))
        .collect();
    let save = |values: [&str; 10]| {
        let mut fields = vec![("scope", "user"), ("key", PRESETS)];
        fields.extend(names.iter().map(String::as_str).zip(values));
        form(&csrf, &fields)
    };
    // Add: fill in the empty group.
    let (status, _, html) = hx_post(
        &app,
        &cookie,
        "/ui/settings/set",
        save(["mine", "Ours", "low", "db/", "site/**", "", "", "", "", ""]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert_eq!(
        stored(&app, SettingScope::User, PRESETS).await,
        Some(
            json!({"mine": {"description": "Ours", "high": ["db/**"], "low": ["site/**"],
                             "default": "low"}})
        )
    );
    let page = app.get("/ui/settings?scope=user", Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, &format!("{r} fieldset.setting-group legend")),
        [
            "Preset mine: clear its name to remove it",
            "New preset: name it to add it"
        ]
    );
    assert_eq!(
        page.attrs(&format!("{r} input[name='{}']", f(0, "name")), "value"),
        ["mine"]
    );
    assert_eq!(
        page.attrs(&format!("{r} input[name='{}']", f(1, "name")), "value"),
        [""]
    );
    // Edit one, add another.
    let (status, _, html) = hx_post(
        &app,
        &cookie,
        "/ui/settings/set",
        save([
            "mine", "Changed", "high", "db/**", "", "two", "", "low", "", "docs/**",
        ]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert_eq!(
        stored(&app, SettingScope::User, PRESETS).await,
        Some(json!({
            "mine": {"description": "Changed", "high": ["db/**"], "low": [], "default": "high"},
            "two": {"description": "", "high": [], "low": ["docs/**"], "default": "low"}
        }))
    );
    // A bad name is refused; nothing changes.
    let (_, headers, _) = hx_post(
        &app,
        &cookie,
        "/ui/settings/set",
        save(["Mine!", "", "high", "", "", "two", "", "low", "", ""]),
    )
    .await;
    let trigger = headers["hx-trigger"].to_str().unwrap();
    assert!(trigger.contains("not a preset name"), "{trigger}");
    assert!(stored(&app, SettingScope::User, PRESETS).await.unwrap()["mine"].is_object());
    // Remove: clear its name.
    let (status, _, html) = hx_post(
        &app,
        &cookie,
        "/ui/settings/set",
        save([
            "", "Changed", "high", "db/**", "", "two", "", "low", "", "docs/**",
        ]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert_eq!(
        stored(&app, SettingScope::User, PRESETS).await,
        Some(json!({"two": {"description": "", "high": [], "low": ["docs/**"], "default": "low"}}))
    );
}

/// An in-place save re-renders your presets in the order they were posted, not the stored
/// (sorted) order: naming the new group `alpha` after `zulu` keeps `alpha` in group p1, so
/// the field focused there (its Description) still belongs to it.
#[tokio::test]
async fn a_new_preset_keeps_its_group_after_an_in_place_save() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let f = |i: usize, name: &str| format!("{PRESETS}:p{i}:{name}");
    let names: Vec<String> = (0..2)
        .flat_map(|i| ["name", "description", "default", "high", "low"].map(|n| f(i, n)))
        .collect();
    let save = |values: [&str; 10]| {
        let mut fields = vec![("scope", "user"), ("key", PRESETS)];
        fields.extend(names.iter().map(String::as_str).zip(values));
        form(&csrf, &fields)
    };
    let (status, _, html) = hx_post(
        &app,
        &cookie,
        "/ui/settings/set",
        save(["zulu", "Z", "high", "", "", "", "", "high", "", ""]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{html}");
    // The page holds zulu in p0 and the empty group in p1; name the empty group alpha.
    let (status, _, html) = hx_post(
        &app,
        &cookie,
        "/ui/settings/set",
        save(["zulu", "Z", "high", "", "", "alpha", "", "high", "", ""]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{html}");
    let frag = Html::parse_fragment(&html);
    let value = |name: String| {
        let sel = Selector::parse(&format!("input[name='{name}']")).unwrap();
        frag.select(&sel)
            .next()
            .and_then(|e| e.value().attr("value"))
            .map(str::to_string)
    };
    assert_eq!(value(f(0, "name")).as_deref(), Some("zulu"), "{html}");
    assert_eq!(value(f(0, "description")).as_deref(), Some("Z"));
    assert_eq!(value(f(1, "name")).as_deref(), Some("alpha"));
    assert_eq!(value(f(1, "description")).as_deref(), Some(""));
    assert_eq!(value(f(2, "name")).as_deref(), Some(""));
    // A fresh page lists them by name.
    let page = app.get("/ui/settings?scope=user", Some(&cookie)).await;
    assert_eq!(
        page.attrs(
            &format!("{} input[name='{}']", row(PRESETS), f(0, "name")),
            "value"
        ),
        ["alpha"]
    );
}

/// The risk-tiers preview: "What this covers" lists each chosen preset's globs, then the
/// row's own; "Test a path" says which tier a path takes and which glob decided it. Both
/// come back out of band, and saving never stores the tested path.
#[tokio::test]
async fn risk_tiers_preview_covers_presets_and_tests_a_path() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let presets = format!("{TIERS}:presets");
    let default = format!("{TIERS}:default");
    let high = format!("{TIERS}:high");
    let low = format!("{TIERS}:low");
    let test = format!("{TIERS}:test");
    let fields = |path: &'static str| {
        [
            ("scope", "user"),
            ("key", TIERS),
            (presets.as_str(), "docs"),
            (default.as_str(), "low"),
            (high.as_str(), "src/store/"),
            (low.as_str(), ""),
            (test.as_str(), path),
        ]
    };
    let preview = |path| form(&csrf, &fields(path));
    let (status, _, html) = hx_post(&app, &cookie, "/ui/settings/preview", preview("")).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    let cover = format!("div[hx-swap-oob=\"innerHTML:[id='{TIERS}-cover']\"]");
    let frag = Html::parse_fragment(&html);
    let titles: Vec<String> = frag
        .select(&Selector::parse(&format!("{cover} .setting-cover-title")).unwrap())
        .map(|e| e.text().collect())
        .collect();
    assert_eq!(titles, ["Preset docs", "This row's own lists"]);
    let globs: Vec<String> = frag
        .select(&Selector::parse(&format!("{cover} code")).unwrap())
        .map(|e| e.text().collect())
        .collect();
    assert!(globs.contains(&"**/mkdocs.yml".to_string()), "{globs:?}");
    assert!(globs.contains(&"**/*.{md,rst}".to_string()), "{globs:?}");
    assert!(globs.contains(&"src/store/**".to_string()), "{globs:?}");
    let answer = |html: &str| {
        frag_text(
            html,
            &format!("p[hx-swap-oob=\"innerHTML:[id='{TIERS}-test-answer']\"]"),
        )
    };
    for (path, want) in [
        (
            "src/store/tasks.rs",
            "High risk: matched src/store/** (your high list)",
        ),
        (
            "guide/a.md",
            "Low risk: matched **/*.{md,rst} (preset docs, low list)",
        ),
        (
            "src/main.rs",
            "High risk: no glob matched; the default is high",
        ),
    ] {
        let (_, _, html) = hx_post(&app, &cookie, "/ui/settings/preview", preview(path)).await;
        assert_eq!(answer(&html), want, "{path}");
    }
    // Saving ignores the tested path, and the row keeps it with its answer.
    let (status, _, html) = hx_post(
        &app,
        &cookie,
        "/ui/settings/set",
        form(&csrf, &fields("src/store/tasks.rs")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert_eq!(
        stored(&app, SettingScope::User, TIERS).await,
        Some(
            json!({"presets": ["docs"], "high": ["src/store/**"], "low": [],
                    "default": "low"})
        )
    );
    let frag = Html::parse_fragment(&html);
    let input = Selector::parse(&format!("input[name='{test}']")).unwrap();
    assert_eq!(
        frag.select(&input)
            .next()
            .expect(&html)
            .value()
            .attr("value"),
        Some("src/store/tasks.rs")
    );
    assert_eq!(
        frag_text(&html, "p.setting-test-answer"),
        "High risk: matched src/store/** (your high list)"
    );

    // Refused tiers clear the answer and the cover rather than describe the old tiers.
    let bad = form(
        &csrf,
        &[
            ("scope", "user"),
            ("key", TIERS),
            (default.as_str(), "low"),
            (high.as_str(), "src/["),
            (test.as_str(), "src/x"),
        ],
    );
    let (_, _, html) = hx_post(&app, &cookie, "/ui/settings/preview", bad).await;
    assert_eq!(
        answer(&html),
        "Not tested: a save would refuse these tiers (see View JSON)."
    );
    assert!(
        frag_text(&html, &format!("{cover} p.hint")).starts_with("Not shown"),
        "{html}"
    );
}

/// Leaving "Test a path" fires the row's save; on a project that inherits its tiers, that
/// save writes nothing, so testing never turns the inherited tiers into an override.
#[tokio::test]
async fn testing_a_path_never_creates_an_override() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let id = infra.agent.project_id.unwrap();
    let project = id.to_string();
    let default = format!("{TIERS}:default");
    let high = format!("{TIERS}:high");
    let low = format!("{TIERS}:low");
    let test = format!("{TIERS}:test");
    let defaults = axle::settings::DEFAULT_HIGH_RISK_GLOBS.join("\n");
    let body = form(
        &csrf,
        &[
            ("scope", project.as_str()),
            ("key", TIERS),
            (default.as_str(), "high"),
            (high.as_str(), defaults.as_str()),
            (low.as_str(), ""),
            (test.as_str(), "src/store/x.rs"),
        ],
    );
    let (status, _, html) = hx_post(&app, &cookie, "/ui/settings/set", body).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("No change"), "{html}");
    assert_eq!(stored(&app, SettingScope::Project(id), TIERS).await, None);
}

/// The stale-save guard in `static/settings.js` holds back only the answer to the row's own
/// save (the element htmx is answering, set on `htmx:beforeSwap`), so Reset and the toast's
/// Undo (whose form sits outside the row) always replace the row.
#[test]
fn settings_js_guards_only_the_rows_own_save() {
    let js = include_str!("../../static/settings.js");
    assert!(
        js.contains("'htmx:beforeSwap'"),
        "tracks which request is answered"
    );
    assert!(
        js.contains("answering === row && sent.has(row)"),
        "the guard needs the answer to be the row's own save"
    );
    assert_eq!(js.matches("e.detail.shouldSwap = false").count(), 1);
    assert!(
        js.contains("dirty.has(row) && !!copy && copy.hasAttribute('data-setting-refresh')"),
        "another row's answer never replaces a row edited since it was rendered"
    );
    assert!(
        js.contains("if (!t || !t.name || !t.closest) return;"),
        "only a named form field marks a row edited, never a picker's search text"
    );
}

#[tokio::test]
async fn guardrails_enforce_sits_under_review_and_saves_in_place() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let page = app.get("/ui/settings", Some(&cookie)).await;
    let r = format!("#section-review {}", row("guardrails.enforce"));
    assert_eq!(
        select_texts(&page, &format!("{r} .setting-value")),
        vec!["Off: record results only"]
    );
    assert_eq!(
        select_texts(&page, &format!("{r} option")),
        [
            "Off: record results only",
            "Warn: complete and note it",
            "Block: refuse task_complete"
        ]
    );
    let body = form(
        &csrf,
        &[
            ("scope", "user"),
            ("section", "review"),
            ("key", "guardrails.enforce"),
            ("guardrails.enforce:value", "block"),
        ],
    );
    let (status, _, body) = hx_post(&app, &cookie, "/ui/settings/set", body).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        stored(&app, SettingScope::User, "guardrails.enforce").await,
        Some(json!("block"))
    );
}

/// `work.schedules` is one group of fields per schedule plus an empty group that adds one;
/// clearing a name removes it, and a bad `when` is refused with its reason.
#[tokio::test]
async fn schedules_save_as_named_groups() {
    const KEY: &str = "work.schedules";
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let id = infra.agent.project_id.unwrap();
    let project = id.to_string();
    let body = |when: &str, second: &str| {
        let f = |i: usize, name: &str| format!("{KEY}:s{i}:{name}");
        let pairs = [
            ("scope".to_string(), project.as_str()),
            ("key".to_string(), KEY),
            (f(0, "name"), "triage"),
            (f(0, "title"), "Triage new issues"),
            (f(0, "when"), when),
            (f(0, "body"), "Label them"),
            (f(0, "if_open"), "stack"),
            (f(0, "priority"), "high"),
            (f(0, "start_now"), "on"),
            (f(1, "name"), second),
            (f(1, "title"), ""),
            (f(1, "when"), ""),
        ];
        let pairs: Vec<(&str, &str)> = pairs.iter().map(|(k, v)| (k.as_str(), *v)).collect();
        form(&csrf, &pairs)
    };
    let post = |b: String| hx_post(&app, &cookie, "/ui/settings/set", b);
    let (status, _, html) = post(body("weekly mon 09:00", "")).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert_eq!(
        stored(&app, SettingScope::Project(id), KEY).await,
        Some(
            json!({"triage": {"title": "Triage new issues", "body": "Label them",
                               "when": "weekly mon 09:00", "if_open": "stack",
                               "start_now": true, "priority": "high"}})
        )
    );
    let page = app
        .get(&format!("/ui/settings?scope={project}"), Some(&cookie))
        .await;
    assert_eq!(
        select_texts(
            &page,
            &format!("{} fieldset.setting-group legend", row(KEY))
        ),
        [
            "Schedule triage: clear its name to remove it",
            "New schedule: name it to add it"
        ]
    );
    // A cron expression that cannot parse is refused with its reason; nothing changes.
    let (_, headers, _) = post(body("61 * * * *", "")).await;
    let trigger = headers["hx-trigger"].to_str().unwrap();
    assert!(trigger.contains("minute field"), "{trigger}");
    // The new group needs a title once it has a name.
    let (_, headers, _) = post(body("daily 09:00", "bump")).await;
    let trigger = headers["hx-trigger"].to_str().unwrap();
    assert!(trigger.contains("schedule bump title"), "{trigger}");
    assert_eq!(
        stored(&app, SettingScope::Project(id), KEY).await.unwrap()["triage"]["when"],
        "weekly mon 09:00"
    );
}

/// In a project with standing jobs, each schedule picks one in "Standing job" (default
/// None); the save stores its name, and a blank choice stores none.
#[tokio::test]
async fn schedule_form_picks_a_standing_job() {
    use axle::store::{StandingJobDraft, StandingJobWrite};
    const KEY: &str = "work.schedules";
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let id = infra.agent.project_id.unwrap();
    let project = id.to_string();
    let saved = app
        .state
        .store
        .create_standing_job(&StandingJobDraft {
            id: axle::domain::StandingJobId::new(),
            project: id,
            name: "Triage",
            instructions: "",
            pin_host: None,
            pin_harness: None,
            sources: None,
            close_issue_on_cancel: false,
            now: datetime!(2026-12-14 12:00 UTC),
        })
        .await
        .unwrap();
    assert!(matches!(saved, StandingJobWrite::Saved(_)));
    let body = |job: &str| {
        let f = |name: &str| format!("{KEY}:s0:{name}");
        let pairs = [
            ("scope".to_string(), project.as_str()),
            ("key".to_string(), KEY),
            (f("name"), "triage"),
            (f("title"), "Triage new issues"),
            (f("when"), "daily 09:00"),
            (f("if_open"), "skip"),
            (f("priority"), "normal"),
            (f("job"), job),
        ];
        let pairs: Vec<(&str, &str)> = pairs.iter().map(|(k, v)| (k.as_str(), *v)).collect();
        form(&csrf, &pairs)
    };
    let post = |b: String| hx_post(&app, &cookie, "/ui/settings/set", b);
    let (status, headers, html) = post(body("Triage")).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    let value = stored(&app, SettingScope::Project(id), KEY)
        .await
        .unwrap_or_else(|| panic!("{:?}", headers.get("hx-trigger")));
    assert_eq!(value["triage"]["job"], "Triage");
    let page = app
        .get(&format!("/ui/settings?scope={project}"), Some(&cookie))
        .await;
    assert_eq!(
        select_texts(
            &page,
            &format!("{} select[name$=\"s0:job\"] option[selected]", row(KEY))
        ),
        ["Triage"]
    );
    post(body("")).await;
    let value = stored(&app, SettingScope::Project(id), KEY).await.unwrap();
    assert!(value["triage"].get("job").is_none(), "{value}");
}

/// A section save whose schedule names a job the project does not have is refused whole,
/// before any key is written: the form comes back as typed and quiet hours stay unset.
#[tokio::test]
async fn a_section_save_with_an_unknown_job_saves_nothing() {
    const KEY: &str = "work.schedules";
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let id = infra.agent.project_id.unwrap();
    let project = id.to_string();
    let f = |name: &str| format!("{KEY}:s0:{name}");
    let pairs = [
        ("scope".to_string(), project.as_str()),
        ("section".to_string(), "work"),
        ("work.quiet_hours:ranges".to_string(), "22:00-07:00"),
        (f("name"), "triage"),
        (f("title"), "Triage new issues"),
        (f("when"), "daily 09:00"),
        (f("if_open"), "skip"),
        (f("priority"), "normal"),
        (f("job"), "Nope"),
    ];
    let pairs: Vec<(&str, &str)> = pairs.iter().map(|(k, v)| (k.as_str(), *v)).collect();
    let r = app
        .post_form("/ui/settings/section", Some(&cookie), &form(&csrf, &pairs))
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);
    assert!(
        r.body.contains("which this project does not have"),
        "{}",
        r.body
    );
    assert!(r.body.contains("22:00-07:00"), "the form keeps its input");
    let scope = SettingScope::Project(id);
    assert_eq!(stored(&app, scope, "work.quiet_hours").await, None);
    assert_eq!(stored(&app, scope, KEY).await, None);
}

/// The schedule form: "Repeats" picks a preset (with its weekday, day and time) or the
/// advanced cron field; the save composes `when` from them and keeps every other field;
/// a bad cron is refused; each group shows its next run, which the preview recomputes.
#[tokio::test]
async fn schedule_form_presets_cron_and_next_run() {
    const KEY: &str = "work.schedules";
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let id = infra.agent.project_id.unwrap();
    let project = id.to_string();
    let body = |parts: &[(&str, &str)]| {
        let f = |name: &str| format!("{KEY}:s0:{name}");
        let mut pairs: Vec<(String, &str)> = vec![
            ("scope".into(), project.as_str()),
            ("key".into(), KEY),
            (f("name"), "triage"),
            (f("title"), "Triage new issues"),
            (f("body"), "Label them"),
            (f("if_open"), "stack"),
            (f("priority"), "high"),
            (f("start_now"), "on"),
            (f("weekday"), "mon"),
            (f("day"), "1"),
            (f("time"), "09:00"),
            (f("cron"), ""),
            (format!("{KEY}:s1:name"), ""),
        ];
        pairs.extend(parts.iter().map(|(k, v)| (f(k), *v)));
        let pairs: Vec<(&str, &str)> = pairs.iter().map(|(k, v)| (k.as_str(), *v)).collect();
        form(&csrf, &pairs)
    };
    let stored_when =
        || async { stored(&app, SettingScope::Project(id), KEY).await.unwrap()["triage"].clone() };

    // The empty form: Repeats, its preset fields, the cron field, and a next run.
    let page = app
        .get(&format!("/ui/settings?scope={project}"), Some(&cookie))
        .await;
    let r = row(KEY);
    assert_eq!(
        page.attrs(
            &format!("{r} select[name='{KEY}:s0:repeat'] option"),
            "value"
        ),
        ["daily", "weekly", "monthly", "cron"]
    );
    assert_eq!(
        page.attrs(&format!("{r} input[name='{KEY}:s0:time']"), "type"),
        ["time"]
    );
    assert_eq!(
        page.attrs(&format!("{r} [data-show-for='cron'] input"), "name"),
        [format!("{KEY}:s0:cron")]
    );
    // The test clock is Friday 27 November 2026, 09:00 UTC.
    assert_eq!(
        select_texts(&page, &format!("{r} .setting-next-run")),
        ["Next run: Saturday 28 November 2026, 09:00, in the server's time zone"]
    );

    // A weekly preset saves as `weekly mon 09:00`, every other field kept.
    let post = |b: String| hx_post(&app, &cookie, "/ui/settings/set", b);
    let (status, _, html) = post(body(&[("repeat", "weekly")])).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert_eq!(
        stored_when().await,
        json!({"title": "Triage new issues", "body": "Label them", "when": "weekly mon 09:00",
               "if_open": "stack", "start_now": true, "priority": "high"})
    );
    let page = app
        .get(&format!("/ui/settings?scope={project}"), Some(&cookie))
        .await;
    assert_eq!(
        page.attrs(
            &format!("{r} select[name='{KEY}:s0:repeat'] option[selected]"),
            "value"
        ),
        ["weekly"]
    );
    assert_eq!(
        select_texts(&page, &format!("{r} .setting-next-run"))[0],
        "Next run: Monday 30 November 2026, 09:00, in the server's time zone"
    );

    // Monthly, then a cron expression; the cron form shows it back in the cron field.
    post(body(&[
        ("repeat", "monthly"),
        ("day", "15"),
        ("time", "07:05"),
    ]))
    .await;
    assert_eq!(stored_when().await["when"], "monthly 15 07:05");
    post(body(&[("repeat", "cron"), ("cron", "30 9 * * mon-fri")])).await;
    let saved = stored_when().await;
    assert_eq!(saved["when"], "30 9 * * mon-fri");
    assert_eq!(saved["body"], "Label them");
    assert_eq!(saved["priority"], "high");
    let page = app
        .get(&format!("/ui/settings?scope={project}"), Some(&cookie))
        .await;
    assert_eq!(
        page.attrs(&format!("{r} input[name='{KEY}:s0:cron']"), "value"),
        ["30 9 * * mon-fri"]
    );

    // A bad cron is refused with its reason and nothing changes.
    let (_, headers, _) = post(body(&[("repeat", "cron"), ("cron", "61 * * * *")])).await;
    let trigger = headers["hx-trigger"].to_str().unwrap();
    assert!(trigger.contains("minute field"), "{trigger}");
    assert_eq!(stored_when().await["when"], "30 9 * * mon-fri");

    // The preview recomputes each next run, and says why a bad one is refused, writing
    // nothing.
    let preview = |b: String| hx_post(&app, &cookie, "/ui/settings/preview", b);
    let (status, _, html) = preview(body(&[("repeat", "daily"), ("time", "10:30")])).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(
        html.contains(&format!("innerHTML:[id='{KEY}-s0:next']"))
            && html.contains("Next run: Friday 27 November 2026, 10:30"),
        "{html}"
    );
    let (_, _, html) = preview(body(&[("repeat", "cron"), ("cron", "0 25 * * *")])).await;
    assert!(
        html.contains("class=\"setting-error\">Not valid, not saved: hour field"),
        "{html}"
    );
    assert_eq!(stored_when().await["when"], "30 9 * * mon-fri");
}

// ---------------------------------------------------------------- config files

/// Applies `text` as the workspace's `axle.toml` (`project` `None`) or a project's
/// `.axle/config.toml` at `commit` (also its blob SHA).
pub(super) async fn config_file(
    app: &App,
    project: Option<axle::domain::ProjectId>,
    commit: &str,
    text: &str,
    trusted: bool,
) -> axle::service::config_files::Applied {
    axle::service::config_files::apply(
        &*app.state.store,
        app.state.clock.now(),
        &axle::service::config_files::FetchedFile {
            project,
            commit,
            blob_sha: commit,
            text,
            trusted,
            fence: None,
        },
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn a_row_names_its_config_file_and_a_lock_disables_it() {
    let app = app().await;
    let cookie = app.login().await;
    let now = app.state.clock.now();
    let p = app
        .state
        .store
        .upsert_project("github.com/acme/web", "web", now)
        .await
        .unwrap()
        .id;
    config_file(
        &app,
        None,
        "w1aaaaaaaa",
        "version = 1\nlock = [\"work.stall_minutes\", \"delivery.auto_merge_tiers\"]\n[settings]\nwork.stall_minutes = 30\nwork.stall_release_hours = 12\n",
        true,
    )
    .await;
    config_file(
        &app,
        Some(p),
        "r1bbbbbbbb",
        "version = 1\n[settings]\nwork.followup_owner_grace = 45\n",
        false,
    )
    .await;
    axle::service::settings::set(
        &*app.state.store,
        now,
        SettingScope::User,
        "work.stall_release_hours",
        &json!(24),
    )
    .await
    .unwrap();
    let page = app.get("/ui/settings?scope=user", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let source = |page: &Page, key: &str| {
        select_texts(page, &format!("{} .setting-source", row(key))).join(" ")
    };
    // A locked row: its source and why, its controls disabled and not saved on change.
    let locked = row("work.stall_minutes");
    assert_eq!(
        source(&page, "work.stall_minutes"),
        "Locked: Set by the workspace repo's axle.toml @ w1aaaaa"
    );
    assert_eq!(
        select_texts(&page, &format!("{locked} [data-setting-lock]")),
        ["Locked by the workspace repo's axle.toml @ w1aaaaa: change it there, not here."]
    );
    assert_eq!(page.attrs(&format!("{locked} input"), "disabled"), [""]);
    assert!(page.attrs(&locked, "hx-post").is_empty());
    assert_eq!(page.attrs(&locked, "data-locked"), [""]);
    // A picker is disabled too.
    assert_eq!(
        page.attrs(
            &format!("{} select[multiple]", row("delivery.auto_merge_tiers")),
            "disabled"
        ),
        [""]
    );
    // Your own value hides the workspace file's, and says so.
    assert_eq!(
        source(&page, "work.stall_release_hours"),
        "Your default; overrides axle.toml"
    );
    assert!(
        page.attrs(
            &format!("{} input", row("work.stall_release_hours")),
            "disabled"
        )
        .is_empty()
    );
    // On the project: the repo file's value, and the lock still applies.
    let tab = app
        .get(&format!("/ui/settings?scope={p}"), Some(&cookie))
        .await;
    assert_eq!(
        source(&tab, "work.followup_owner_grace"),
        "Set by this project's .axle/config.toml @ r1bbbbb"
    );
    assert_eq!(
        select_texts(&tab, &format!("{locked} [data-setting-lock]")).len(),
        1
    );
    // A write to the locked key is refused (a warning toast; nothing stored).
    let csrf = csrf_for(&app, &cookie).await;
    let (_, headers, _) = hx_post(
        &app,
        &cookie,
        "/ui/settings/set",
        form(
            &csrf,
            &[
                ("scope", "user"),
                ("key", "work.stall_minutes"),
                ("work.stall_minutes:value", "60"),
            ],
        ),
    )
    .await;
    assert!(
        format!("{headers:?}").to_lowercase().contains("lock"),
        "{headers:?}"
    );
    assert_eq!(
        stored(&app, SettingScope::User, "work.stall_minutes").await,
        None
    );
}

#[tokio::test]
async fn a_refused_config_file_shows_its_reasons_and_what_stays() {
    let app = app().await;
    let cookie = app.login().await;
    let page = app.get("/ui/settings?scope=user", Some(&cookie)).await;
    assert!(select_texts(&page, "[data-config-error]").is_empty());
    config_file(
        &app,
        None,
        "good111111",
        "version = 1\n[settings]\nwork.stall_minutes = 30\n",
        false,
    )
    .await;
    config_file(
        &app,
        None,
        "bad2222222",
        "version = 1\n[settings]\nwork.stall_minutes = 1\n",
        false,
    )
    .await;
    let page = app.get("/ui/settings?scope=user", Some(&cookie)).await;
    let error = select_texts(&page, "[data-config-error]").join(" ");
    assert!(
        error.contains("The workspace repo's axle.toml @ bad2222 was refused:"),
        "{error}"
    );
    assert!(error.contains("work.stall_minutes"), "{error}");
    assert!(
        error.contains("The last good version, @ good111, is still in use"),
        "{error}"
    );
    // The value in force is still the good file's.
    assert_eq!(
        select_texts(
            &page,
            &format!("{} .setting-source", row("work.stall_minutes"))
        ),
        ["Set by the workspace repo's axle.toml @ good111"]
    );
    // A fixed file clears the error.
    config_file(
        &app,
        None,
        "fix3333333",
        "version = 1\n[settings]\nwork.stall_minutes = 40\n",
        false,
    )
    .await;
    let page = app.get("/ui/settings?scope=user", Some(&cookie)).await;
    assert!(select_texts(&page, "[data-config-error]").is_empty());
}

#[tokio::test]
async fn a_project_repo_read_failure_warns_only_when_a_good_config_is_retained() {
    let app = app().await;
    let cookie = app.login().await;
    let now = app.state.clock.now();
    let p = app
        .state
        .store
        .upsert_project("github.com/acme/with-config", "with-config", now)
        .await
        .unwrap()
        .id;
    config_file(
        &app,
        Some(p),
        "good111111",
        "version = 1\n[settings]\nwork.followup_owner_grace = 45\n",
        false,
    )
    .await;
    let row = app
        .state
        .store
        .claim_project_config_syncs(
            &[p],
            10,
            now + time::Duration::hours(1),
            now + time::Duration::minutes(2),
            now,
        )
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert!(
        app.state
            .store
            .finish_project_config_sync(&ProjectConfigSyncFinish {
                id: row.id,
                token: row.lease_token.unwrap(),
                seen: row.payload_ref,
                failed: true,
                error_message: Some("GitHub returned 502: upstream unavailable".into()),
                next: now + time::Duration::minutes(5),
                now,
            })
            .await
            .unwrap()
    );
    let page = app
        .get(&format!("/ui/settings?scope={p}"), Some(&cookie))
        .await;
    let warning = select_texts(&page, "[data-config-error]").join(" ");
    assert!(warning.contains("Check GitHub App access"), "{warning}");
    assert!(
        warning.contains("GitHub returned 502: upstream unavailable"),
        "{warning}"
    );
    assert!(warning.contains("good111"), "{warning}");

    let retry_at = now + time::Duration::minutes(5);
    let row = app
        .state
        .store
        .claim_project_config_syncs(
            &[p],
            10,
            retry_at + time::Duration::hours(1),
            retry_at + time::Duration::minutes(2),
            retry_at,
        )
        .await
        .unwrap()
        .pop()
        .unwrap();
    app.state
        .store
        .finish_project_config_sync(&ProjectConfigSyncFinish {
            id: row.id,
            token: row.lease_token.unwrap(),
            seen: row.payload_ref,
            failed: false,
            error_message: None,
            next: retry_at + time::Duration::hours(1),
            now: retry_at,
        })
        .await
        .unwrap();
    let page = app
        .get(&format!("/ui/settings?scope={p}"), Some(&cookie))
        .await;
    assert!(select_texts(&page, "[data-config-error]").is_empty());

    let no_config = app
        .state
        .store
        .upsert_project("github.com/acme/no-config", "no-config", now)
        .await
        .unwrap()
        .id;
    let row = app
        .state
        .store
        .claim_project_config_syncs(
            &[no_config],
            10,
            now + time::Duration::hours(1),
            now + time::Duration::minutes(2),
            now,
        )
        .await
        .unwrap()
        .pop()
        .unwrap();
    app.state
        .store
        .finish_project_config_sync(&ProjectConfigSyncFinish {
            id: row.id,
            token: row.lease_token.unwrap(),
            seen: row.payload_ref,
            failed: true,
            error_message: Some("GitHub returned 404".into()),
            next: now + time::Duration::minutes(5),
            now,
        })
        .await
        .unwrap();
    let page = app
        .get(&format!("/ui/settings?scope={no_config}"), Some(&cookie))
        .await;
    assert!(select_texts(&page, "[data-config-error]").is_empty());
}

#[tokio::test]
async fn a_pending_change_is_approved_or_rejected_on_its_row() {
    let app = app().await;
    let cookie = app.login().await;
    let key = "review.max_rounds";
    config_file(
        &app,
        None,
        "w1aaaaaaaa",
        "version = 1\n[settings]\nreview.max_rounds = 3\n",
        false,
    )
    .await;
    let page = app.get("/ui/settings?scope=user", Some(&cookie)).await;
    let pending = format!("{} [data-pending-change]", row(key));
    let text = select_texts(&page, &pending).join(" ");
    assert!(
        text.contains("the workspace repo's axle.toml @ w1aaaaa changes this from not set to 3"),
        "{text}"
    );
    assert_eq!(
        select_texts(&page, &format!("{pending} button")),
        ["Approve change", "Reject change"]
    );
    assert_eq!(
        page.attrs(&format!("{pending} button"), "formaction"),
        [
            "/ui/settings/pending/approve",
            "/ui/settings/pending/reject"
        ]
    );
    // The buttons submit the page's own decisions form, never the section's: the section's
    // Save is its own submit button, and the decisions form sits outside every section.
    assert_eq!(
        page.attrs(&format!("{pending} button"), "form"),
        ["pending-decisions", "pending-decisions"]
    );
    let section = "#section-review form.settings-form";
    assert_eq!(
        select_texts(
            &page,
            &format!("{section} > .button-row button[type=submit]")
        ),
        ["Save review"]
    );
    assert!(
        page.attrs(&format!("{section} > .button-row button"), "form")
            .is_empty()
    );
    assert!(select_texts(&page, "form.settings-form form").is_empty());
    assert_eq!(
        page.attrs("form#pending-decisions input[name=csrf]", "value")
            .len(),
        1
    );
    assert_eq!(
        page.attrs("form#pending-decisions input[name=scope]", "value"),
        ["user"]
    );
    let id = page.attrs(&format!("{pending} button"), "value")[0].clone();
    // Without the CSRF token nothing is decided.
    let refused = app
        .post_form(
            "/ui/settings/pending/approve",
            Some(&cookie),
            &serde_urlencoded::to_string([("scope", "user"), ("id", id.as_str())]).unwrap(),
        )
        .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert_eq!(
        app.state.store.open_pending_changes().await.unwrap().len(),
        1
    );
    // Approved: the file's value is in force, and the page says so.
    let csrf = csrf_for(&app, &cookie).await;
    let done = app
        .post_form(
            "/ui/settings/pending/approve",
            Some(&cookie),
            &form(&csrf, &[("scope", "user"), ("id", &id)]),
        )
        .await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    assert_eq!(
        done.location.as_deref(),
        Some(format!("/ui/settings?scope=user&decided=approved#setting-{key}").as_str())
    );
    let page = app
        .get("/ui/settings?scope=user&decided=approved", Some(&cookie))
        .await;
    assert!(select_texts(&page, &pending).is_empty());
    assert_eq!(
        select_texts(&page, &format!("{} .setting-source", row(key))),
        ["Set by the workspace repo's axle.toml @ w1aaaaa"]
    );
    assert!(page.text().contains("Change approved"));
    // Deciding it again says it is gone.
    let again = app
        .post_form(
            "/ui/settings/pending/reject",
            Some(&cookie),
            &form(&csrf, &[("scope", "user"), ("id", &id)]),
        )
        .await;
    assert_eq!(
        again.location.as_deref(),
        Some("/ui/settings?scope=user&decided=gone#config-files")
    );
    // A newer file's change, rejected: the approved value stays.
    config_file(
        &app,
        None,
        "w2cccccccc",
        "version = 1\n[settings]\nreview.max_rounds = 9\n",
        false,
    )
    .await;
    let page = app.get("/ui/settings?scope=user", Some(&cookie)).await;
    let id = page.attrs(&format!("{pending} button"), "value")[0].clone();
    let done = app
        .post_form(
            "/ui/settings/pending/reject",
            Some(&cookie),
            &form(&csrf, &[("scope", "user"), ("id", &id)]),
        )
        .await;
    assert_eq!(
        done.location.as_deref(),
        Some(format!("/ui/settings?scope=user&decided=rejected#setting-{key}").as_str())
    );
    let e = axle::service::settings::effective(&*app.state.store, None)
        .await
        .unwrap();
    assert_eq!(e.get(key).unwrap().value, json!(3));
    assert!(
        app.state
            .store
            .open_pending_changes()
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn a_pending_local_preset_change_is_rendered_on_the_risk_tiers_row() {
    let app = app().await;
    let cookie = app.login().await;
    let commit = "a".repeat(40);
    let preset = (
        ".axle/presets/acme.toml".to_string(),
        "name = \"acme\"\ndescription = \"Acme tiers\"\ndefault = \"high\"\nhigh = [\"deploy/**\"]\nlow = []\n".to_string(),
    );
    axle::service::config_files::apply_with_presets(
        &*app.state.store,
        app.state.clock.now(),
        &axle::service::config_files::FetchedFile {
            project: None,
            commit: &commit,
            blob_sha: &commit,
            text: "version = 1\n",
            trusted: false,
            fence: None,
        },
        &[preset],
    )
    .await
    .unwrap();

    let page = app.get("/ui/settings?scope=user", Some(&cookie)).await;
    let pending = format!("{} [data-pending-change]", row("delivery.auto_merge_tiers"));
    let text = select_texts(&page, &pending).join(" ");
    assert!(
        text.contains("the workspace repo's axle.toml") && text.contains("Acme tiers"),
        "{text}"
    );
    assert_eq!(page.attrs("#setting-presets", "id"), ["setting-presets"]);
    assert_eq!(
        select_texts(&page, &format!("{pending} button")),
        ["Approve change", "Reject change"]
    );
    assert_eq!(
        page.attrs(&format!("{pending} button"), "form"),
        ["pending-decisions", "pending-decisions"]
    );
}

#[tokio::test]
async fn a_lock_list_change_waits_at_the_top_of_the_page() {
    let app = app().await;
    let cookie = app.login().await;
    config_file(
        &app,
        None,
        "w1aaaaaaaa",
        "version = 1\nlock = [\"work.stall_minutes\"]\n",
        false,
    )
    .await;
    let page = app.get("/ui/settings?scope=user", Some(&cookie)).await;
    let pending = "#config-files [data-pending-change]";
    let text = select_texts(&page, pending).join(" ");
    assert!(
        text.contains("changes the locked settings from [] to [\"work.stall_minutes\"]"),
        "{text}"
    );
    // Not locked until approved.
    assert!(
        page.attrs(&row("work.stall_minutes"), "data-locked")
            .is_empty()
    );
    let id = page.attrs(&format!("{pending} input[name=id]"), "value")[0].clone();
    let csrf = csrf_for(&app, &cookie).await;
    let done = app
        .post_form(
            "/ui/settings/pending/approve",
            Some(&cookie),
            &form(&csrf, &[("scope", "user"), ("id", &id)]),
        )
        .await;
    assert_eq!(
        done.location.as_deref(),
        Some("/ui/settings?scope=user&decided=approved#config-files")
    );
    let page = app.get("/ui/settings?scope=user", Some(&cookie)).await;
    assert_eq!(page.attrs(&row("work.stall_minutes"), "data-locked"), [""]);
    assert!(select_texts(&page, pending).is_empty());
}

#[tokio::test]
async fn registry_preset_is_offered_and_selected_only_in_its_project() {
    use axle::store::{ConfigSnapshotWrite, ExtensionApprovalWrite, ExtensionRegistryWrite};
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let project = app
        .agent(INFRA, "mac", "claude-code")
        .await
        .agent
        .project_id
        .unwrap();
    let registry = uuid::Uuid::new_v4();
    let sha = "a".repeat(40);
    let store = &app.state.store;
    store
        .put_extension_registry(&ExtensionRegistryWrite {
            id: registry,
            forge: "github".into(),
            host: "github.com".into(),
            repo: "acme/packs".into(),
            commit_sha: Some(sha.clone()),
            rev: None,
            state: "active".into(),
            now: app.state.clock.now(),
        })
        .await
        .unwrap();
    let entry = json!({
        "name":"acme.docs", "version":"1", "kind":"tier-preset", "checksum":"sha256:pack",
        "file":"docs.toml",
        "_pack_content":"description='Approved documentation'\nhigh=[]\nlow=['docs/**']\ndefault='high'\n",
    });
    store
        .put_config_snapshot(&ConfigSnapshotWrite {
            id: uuid::Uuid::new_v4(),
            project_id: None,
            source_id: Some(registry),
            commit_sha: sha,
            path: "axle-registry.toml".into(),
            blob_sha: None,
            parsed_json: Some(json!({"entries":[entry]})),
            errors: json!([]),
            state: "valid".into(),
            created_at: app.state.clock.now(),
        })
        .await
        .unwrap();
    store
        .put_extension_approval(&ExtensionApprovalWrite {
            project_id: project.as_uuid(),
            registry_id: registry,
            name: "acme.docs".into(),
            version: "1".into(),
            checksum: "sha256:pack".into(),
            permissions: json!([]),
            mode: "live".into(),
            state: "enabled".into(),
            now: app.state.clock.now(),
            clears_pin: true,
        })
        .await
        .unwrap();
    let page_url = format!("/ui/settings?scope={project}");
    let option = format!(
        "{} select[name='{TIERS}:presets'] option[value='custom:docs']",
        row(TIERS)
    );
    let page = app.get(&page_url, Some(&cookie)).await;
    assert_eq!(page.attrs(&option, "data-hint"), ["Approved documentation"]);
    let defaults = app.get("/ui/settings?scope=user", Some(&cookie)).await;
    assert!(defaults.attrs(&option, "value").is_empty());
    let fields = form(
        &csrf,
        &[
            ("scope", &project.to_string()),
            ("key", TIERS),
            (&format!("{TIERS}:presets"), "custom:docs"),
            (&format!("{TIERS}:default"), "high"),
        ],
    );
    let (status, _, html) = hx_post(&app, &cookie, "/ui/settings/set", fields).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(!html.contains("custom:docs (unknown)"));
    let saved = app.get(&page_url, Some(&cookie)).await;
    assert_eq!(
        saved.attrs(&format!("{option}[selected]"), "data-hint"),
        ["Approved documentation"]
    );
    assert_eq!(
        engine_tiers(&app, Some(project), &["docs/a.md", "src/lib.rs"]).await,
        ["low", "high"]
    );
}

const SRC_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SRC_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

/// The app with its GitHub API on `stub`, signed in: the cookie and the CSRF token.
async fn sources_app(stub: &crate::github_stub::GithubStub) -> (App, String, String) {
    let url = stub.url.clone();
    let app = app_with(move |c| {
        *c = ServerConfig::from_lookup(|k| match k {
            // These tests read the classic pages.
            "AXL_UI_REACT" => Some("off".into()),
            "DATABASE_URL" => Some("sqlite::memory:".into()),
            "AXL_ADMIN_SECRET" => Some(SECRET.into()),
            "AXL_GITHUB_API_URL" => Some(url.clone()),
            _ => None,
        })
        .unwrap();
    })
    .await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    (app, cookie, csrf)
}

#[tokio::test]
async fn agent_context_lists_config_file_sources() {
    let app = app().await;
    let cookie = app.login().await;
    let now = app.state.clock.now();
    let p = app
        .state
        .store
        .upsert_project("github.com/acme/web", "web", now)
        .await
        .unwrap()
        .id;
    let rev = "0123456789abcdef0123456789abcdef01234567";
    let file =
        format!("version = 1\n[[sources]]\nrepo = \"pbakaus/impeccable\"\nrev = \"{rev}\"\n");
    config_file(&app, Some(p), "r1bbbbbbbb", &file, false).await;
    for c in app.state.store.open_pending_changes().await.unwrap() {
        axle::service::config_files::decide(&*app.state.store, now, c.id, true, "owner")
            .await
            .unwrap()
            .unwrap();
    }
    let page = app
        .get(&format!("/ui/settings/context?scope={p}"), Some(&cookie))
        .await;
    assert!(page.body.contains("pbakaus/impeccable"), "{}", page.body);
    assert!(page.body.contains(".axle/config.toml"));
    assert!(page.body.contains("From this project"));
    assert!(page.body.contains("Change it in its file"));
    assert!(page.body.contains("<td>Served</td>"));
    // Read-only: no store-source form names its repo.
    assert!(
        !page
            .body
            .contains("name=\"repo\" value=\"pbakaus/impeccable\"")
    );
    assert!(!page.body.contains("/ui/settings/context/sources/remove"));
}

#[tokio::test]
async fn agent_context_applies_the_project_files_disables_to_store_sources() {
    let app = app().await;
    let cookie = app.login().await;
    let now = app.state.clock.now();
    let p = app
        .state
        .store
        .upsert_project("github.com/acme/web", "web", now)
        .await
        .unwrap()
        .id;
    for repo in ["acme/tools", "acme/locked"] {
        app.state
            .store
            .put_source(&axle::store::AgentSourceWrite {
                id: uuid::Uuid::now_v7(),
                repo: repo.into(),
                path: String::new(),
                reference: "main".into(),
                revision: "c".repeat(40),
                policy: "pin".into(),
                mode: "serve".into(),
                applies_to: json!([p.to_string()]),
                audience: json!([]),
                live_commit: None,
                seen_commit: None,
                origin: None,
                now,
            })
            .await
            .unwrap();
    }
    config_file(
        &app,
        None,
        "w1aaaaaaaa",
        "version = 1\nlock = [\"source:acme/locked\"]\n",
        false,
    )
    .await;
    config_file(
        &app,
        Some(p),
        "r1bbbbbbbb",
        "version = 1\n[context]\ndisable = [\"acme/tools\", \"acme/locked\"]\n",
        false,
    )
    .await;
    for c in app.state.store.open_pending_changes().await.unwrap() {
        axle::service::config_files::decide(&*app.state.store, now, c.id, true, "owner")
            .await
            .unwrap()
            .unwrap();
    }
    let page = app
        .get(&format!("/ui/settings/context?scope={p}"), Some(&cookie))
        .await;
    assert!(
        page.body
            .contains("<td>Off for this project (by .axle/config.toml)</td>"),
        "{}",
        page.body
    );
    // The file decides: no switch for the repo it turns off.
    assert!(!page.body.contains("name=\"target\" value=\"acme/tools\""));
    // A lock still wins over the file's disable.
    assert!(
        page.body
            .contains("<td>Locked by axle.toml: the disable is ignored</td>")
    );
}

#[tokio::test]
async fn agent_context_adds_refreshes_pins_and_removes_sources() {
    use crate::github_stub::{GithubStub, StubResponse};
    let stub = GithubStub::start().await;
    let (app, cookie, csrf) = sources_app(&stub).await;
    let id = app
        .agent(INFRA, "mac", "claude-code")
        .await
        .agent
        .project_id
        .unwrap();
    let scope = id.to_string();
    let path = format!("/ui/settings/context?scope={id}");

    // The sections render; one owner gets "Add for all projects" on both pages, and only a
    // project's page offers "Add for this project".
    let page = app.get(&path, Some(&cookie)).await;
    for section in ["context-needs", "context-sources", "context-skills"] {
        assert!(
            page.body.contains(&format!("id=\"{section}\"")),
            "{section}"
        );
    }
    assert!(page.body.contains("Add for this project"));
    assert!(page.body.contains("Add for all projects"));
    let defaults = app
        .get("/ui/settings/context?scope=user", Some(&cookie))
        .await;
    assert!(defaults.body.contains("Add for all projects"));
    assert!(!defaults.body.contains("Add for this project"));

    // Every source action requires the CSRF token.
    for (action, extra) in [
        ("", ("applies", "project")),
        ("/refresh", ("scope", scope.as_str())),
        ("/pin", ("policy", "pin")),
        ("/remove", ("scope", scope.as_str())),
    ] {
        let body = serde_urlencoded::to_string([("repo", "acme/skills"), ("scope", &scope), extra])
            .unwrap();
        let refused = app
            .post_form(
                &format!("/ui/settings/context/sources{action}"),
                Some(&cookie),
                &body,
            )
            .await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{action}");
    }
    assert!(app.state.store.list_sources().await.unwrap().is_empty());

    // Add for this project: read at the resolved commit, with GitHub's licence.
    stub.skills_repo("acme/skills", SRC_A);
    stub.get(
        "/repos/acme/skills",
        vec![StubResponse::ok(json!({
            "id": 1, "full_name": "acme/skills", "default_branch": "main",
            "license": {"spdx_id": "MIT"},
        }))],
    );
    let add = |applies: &str| {
        form(
            &csrf,
            &[
                ("repo", "acme/skills"),
                ("mode", "serve"),
                ("scope", &scope),
                ("applies", applies),
            ],
        )
    };
    let done = app
        .post_form(
            "/ui/settings/context/sources",
            Some(&cookie),
            &add("project"),
        )
        .await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    assert_eq!(
        done.location.as_deref(),
        Some(format!("/ui/settings/context?scope={id}#context-sources").as_str())
    );
    let stored = app.state.store.list_sources().await.unwrap().remove(0);
    assert_eq!(stored.applies_to, json!([id.to_string()]));
    assert_eq!(stored.mode, "serve");
    assert_eq!(stored.license.as_deref(), Some("MIT"));
    assert_eq!(stored.behind_by, Some(0));
    let page = app.get(&path, Some(&cookie)).await;
    assert!(page.body.contains("<td>MIT</td>"), "{}", page.body);
    assert!(page.body.contains("Policy review: Up to date"));
    assert!(page.body.contains("<code>aaaaaaa</code>"));
    assert!(page.body.contains("Its skills are served to sessions"));

    // The branch moved three commits: a refresh counts them; the review source stays at A.
    stub.get(
        "/repos/acme/skills/commits?per_page=1&sha=main",
        vec![StubResponse::ok(json!([{ "sha": SRC_B }]))],
    );
    stub.get(
        &format!("/repos/acme/skills/commits?per_page=1&sha={SRC_A}"),
        vec![StubResponse::ok(json!([{ "sha": SRC_A }]))],
    );
    stub.get(
        &format!("/repos/acme/skills/compare/{SRC_A}...{SRC_B}?per_page=1"),
        vec![StubResponse::ok(
            json!({ "status": "ahead", "ahead_by": 3 }),
        )],
    );
    let action = |name: &str, extra: &[(&str, &str)]| {
        let mut fields = vec![("repo", "acme/skills"), ("scope", scope.as_str())];
        fields.extend_from_slice(extra);
        (
            format!("/ui/settings/context/sources/{name}"),
            form(&csrf, &fields),
        )
    };
    let (to, body) = action("refresh", &[]);
    let done = app.post_form(&to, Some(&cookie), &body).await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    let page = app.get(&path, Some(&cookie)).await;
    assert!(
        page.body.contains("Policy review: 3 commits behind"),
        "{}",
        page.body
    );

    // Pin, then unpin; any other policy is refused.
    let (to, body) = action("pin", &[("policy", "auto")]);
    let bad = app.post_form(&to, Some(&cookie), &body).await;
    assert_eq!(bad.status, StatusCode::UNPROCESSABLE_ENTITY);
    let (to, body) = action("pin", &[("policy", "pin")]);
    let done = app.post_form(&to, Some(&cookie), &body).await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    let stored = app.state.store.list_sources().await.unwrap().remove(0);
    assert_eq!(
        (stored.policy.as_str(), stored.revision.as_str()),
        ("pin", SRC_A)
    );
    let page = app.get(&path, Some(&cookie)).await;
    assert!(page.body.contains(">Unpin</button>"));
    let (to, body) = action("pin", &[("policy", "review")]);
    app.post_form(&to, Some(&cookie), &body).await;
    assert_eq!(
        app.state.store.list_sources().await.unwrap()[0].policy,
        "review"
    );

    // Add for all projects widens it; the branch's new head goes through the poll, so the
    // review source stays at A with an update card. A bad spec is the service's error.
    stub.get(
        &format!("/repos/acme/skills/git/trees/{SRC_B}?recursive=1"),
        vec![StubResponse::ok(json!({"truncated": false, "tree": []}))],
    );
    let done = app
        .post_form("/ui/settings/context/sources", Some(&cookie), &add("all"))
        .await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    let stored = app.state.store.list_sources().await.unwrap().remove(0);
    assert_eq!(
        (stored.applies_to, stored.revision.as_str()),
        (json!("all"), SRC_A)
    );
    assert!(
        app.state
            .store
            .open_pending_changes()
            .await
            .unwrap()
            .iter()
            .any(|c| c.kind == "source_update")
    );
    let bad = app
        .post_form(
            "/ui/settings/context/sources",
            Some(&cookie),
            &form(
                &csrf,
                &[
                    ("repo", "not a repo"),
                    ("mode", "serve"),
                    ("applies", "all"),
                ],
            ),
        )
        .await;
    assert_eq!(bad.status, StatusCode::UNPROCESSABLE_ENTITY);

    let (to, body) = action("remove", &[]);
    let done = app.post_form(&to, Some(&cookie), &body).await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    assert!(app.state.store.list_sources().await.unwrap().is_empty());
    let done = app.post_form(&to, Some(&cookie), &body).await;
    assert_eq!(done.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn agent_context_shows_source_diffs_and_decides_them() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let now = axle::clock::Clock::now(&*app.clock);
    let mut cards = Vec::new();
    for repo in ["acme/one", "acme/two"] {
        let source = app
            .state
            .store
            .put_source(&axle::store::AgentSourceWrite {
                id: uuid::Uuid::now_v7(),
                repo: repo.into(),
                path: String::new(),
                reference: "main".into(),
                revision: SRC_A.into(),
                policy: "review".into(),
                mode: "serve".into(),
                applies_to: json!("all"),
                audience: json!([]),
                live_commit: None,
                seen_commit: None,
                origin: None,
                now,
            })
            .await
            .unwrap();
        // The add counted nothing behind A; the poll below sees B, so that count is stale.
        app.state
            .store
            .set_source_facts(source.id, None, Some((0, SRC_A)))
            .await
            .unwrap();
        let card = uuid::Uuid::now_v7();
        assert!(
            app.state
                .store
                .record_source_poll(&axle::store::SourcePollWrite {
                    source_id: source.id,
                    expect_rev: SRC_A.into(),
                    expect_policy: "review".into(),
                    seen_commit: Some(SRC_B.into()),
                    apply: None,
                    change: Some(axle::store::PendingChangeWrite {
                        id: card,
                        kind: "source_update".into(),
                        subject: repo.into(),
                        from_value: None,
                        to_value: Some(json!({
                            "kind": "update", "source_id": source.id, "repo": repo,
                            "from": SRC_A, "to": SRC_B, "more_files": 0, "reasons": [],
                            "files": [{"path": "skills/review/SKILL.md", "status": "modified",
                                "diff": "-Review <b>carefully</b>.\n+Review quickly."}],
                        })),
                        snapshot_id: None,
                        created_at: now,
                    }),
                    now,
                })
                .await
                .unwrap()
        );
        cards.push(card);
    }
    let page = app
        .get("/ui/settings/context?scope=user", Some(&cookie))
        .await;
    assert!(page.body.contains("acme/one update: aaaaaaa to bbbbbbb"));
    // The diff is peer text: escaped, never markup.
    assert!(
        page.body
            .contains("-Review &#60;b&#62;carefully&#60;/b&#62;.")
    );
    assert!(page.body.contains("Behind: newer commit bbbbbbb seen"));
    assert!(
        !page.body.contains("Policy review: Up to date"),
        "{}",
        page.body
    );
    let back = "/ui/settings/context?scope=user#context-sources";
    assert!(page.body.contains(&format!("value=\"{back}\"")));

    let decide = |id: uuid::Uuid, word: &str| {
        (
            format!("/ui/sources/updates/{id}/{word}"),
            form(&csrf, &[("back", back)]),
        )
    };
    let (to, body) = decide(cards[0], "approve");
    let refused = app
        .post_form(
            &to,
            Some(&cookie),
            &serde_urlencoded::to_string([("back", back)]).unwrap(),
        )
        .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    let done = app.post_form(&to, Some(&cookie), &body).await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    assert_eq!(done.location.as_deref(), Some(back));
    let (to, body) = decide(cards[1], "reject");
    let done = app.post_form(&to, Some(&cookie), &body).await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);

    let sources = app.state.store.list_sources().await.unwrap();
    assert_eq!(
        sources[0].revision, SRC_B,
        "approved: serves the new commit"
    );
    assert_eq!(
        sources[1].revision, SRC_A,
        "rejected: keeps serving the old one"
    );
    let page = app
        .get("/ui/settings/context?scope=user", Some(&cookie))
        .await;
    assert!(page.body.contains("No source update waits for you."));
}

#[tokio::test]
async fn agent_context_labels_the_official_marketplace_and_holds_it_until_approved() {
    let app = app().await;
    let cookie = app.login().await;
    let commit = "c".repeat(40);
    for repo in ["ReyemTech/axle-plugins", "acme/skills"] {
        app.state
            .store
            .put_source(&axle::store::AgentSourceWrite {
                id: uuid::Uuid::now_v7(),
                repo: repo.into(),
                path: String::new(),
                reference: "main".into(),
                revision: commit.clone(),
                policy: "review".into(),
                mode: "auto".into(),
                applies_to: json!("all"),
                audience: json!([]),
                live_commit: None,
                seen_commit: None,
                origin: (repo == "ReyemTech/axle-plugins").then(|| "official".into()),
                now: axle::clock::Clock::now(&*app.clock),
            })
            .await
            .unwrap();
    }
    let page = app.get("/ui/settings/context", Some(&cookie)).await;
    let rows = select_texts(&page, "tbody tr");
    let row = |repo: &str| {
        rows.iter()
            .find(|r| r.contains(repo))
            .unwrap_or_else(|| panic!("no row for {repo}"))
            .clone()
    };
    let official = row("ReyemTech/axle-plugins");
    assert!(official.contains("official"), "{official}");
    assert!(official.contains("nothing is served until you approve"));
    assert!(official.contains("Not served"));
    let other = row("acme/skills");
    assert!(other.contains("untrusted"), "{other}");
}

#[tokio::test]
async fn agent_context_lists_plugin_installs_by_machine_and_asks_again() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let id = infra.agent.project_id.unwrap();
    let now = axle::clock::Clock::now(&*app.clock);
    let other = app
        .state
        .store
        .upsert_project("github.com/acme/other", "other", now)
        .await
        .unwrap();
    let store = &app.state.store;
    let report = |project_id, host: &str| axle::store::PluginInstallReport {
        host: host.into(),
        harness: "claude-code".into(),
        project_id,
        repos: vec!["acme/market".into()],
        rows: vec![axle::store::PluginInstall {
            host: host.into(),
            harness: "claude-code".into(),
            project_id,
            repo: "acme/market".into(),
            plugin: "tool@market".into(),
            installed: true,
            install_scope: Some(
                if project_id.is_some() {
                    "local"
                } else {
                    "user"
                }
                .into(),
            ),
            version: Some("1.2.0".into()),
            git_commit_sha: Some("abcdef0123456789".into()),
            auto_update: Some(true),
            reported_at: now,
        }],
        now,
    };
    store
        .replace_plugin_installs(&report(None, "mac"))
        .await
        .unwrap();
    store
        .replace_plugin_installs(&report(Some(other.id.as_uuid()), "linux"))
        .await
        .unwrap();
    store
        .put_plugin_answer(&axle::store::PluginAnswer {
            host: "mac".into(),
            harness: "claude-code".into(),
            project_id: Some(id.as_uuid()),
            repo: "acme/market".into(),
            plugin: "tool".into(),
            answer: "skip".into(),
            approved_commit: "c".repeat(40),
            version: Some("1.3.0".into()),
            answered_at: now,
        })
        .await
        .unwrap();

    // All projects: the machine-wide install, the other project's, and this project's answer
    // (shown with the machine-wide install it is about).
    let page = app
        .get("/ui/settings/context?scope=user", Some(&cookie))
        .await;
    let rows = select_texts(&page, "#context-plugins tbody tr");
    let rows: Vec<String> = rows
        .iter()
        .map(|t| t.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect();
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert!(rows[0].starts_with("linux (claude-code) tool acme/market other 1.2.0, commit abcdef0 local, auto-update on No answer None"), "{rows:?}");
    assert!(
        rows[1].contains("All projects (machine-wide)") && rows[1].contains("No answer"),
        "{rows:?}"
    );
    assert!(
        rows[2].contains("Skip this version (1.3.0) Ask again"),
        "{rows:?}"
    );

    // One project: its rows and the machine-wide ones only.
    let path = format!("/ui/settings/context?scope={id}");
    let page = app.get(&path, Some(&cookie)).await;
    let rows = select_texts(&page, "#context-plugins tbody tr");
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(page.body.contains("Show all projects"));

    let done = app
        .post_form(
            "/ui/settings/context/plugin-answers/clear",
            Some(&cookie),
            &form(
                &csrf,
                &[
                    ("host", "mac"),
                    ("harness", "claude-code"),
                    ("repo", "acme/market"),
                    ("plugin", "tool"),
                    ("project", &id.to_string()),
                    ("scope", &id.to_string()),
                ],
            ),
        )
        .await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    assert!(store.list_plugin_answers().await.unwrap().is_empty());
    let page = app.get(&path, Some(&cookie)).await;
    assert!(!page.body.contains("Ask again</button>"));
    // Nothing left to forget.
    let again = app
        .post_form(
            "/ui/settings/context/plugin-answers/clear",
            Some(&cookie),
            &form(
                &csrf,
                &[
                    ("host", "mac"),
                    ("harness", "claude-code"),
                    ("repo", "acme/market"),
                    ("plugin", "tool"),
                    ("project", &id.to_string()),
                ],
            ),
        )
        .await;
    assert_eq!(again.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_owner_turns_auto_install_on_for_workspace_sources_only() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let id = infra.agent.project_id.unwrap();
    let source = |repo: &str, applies_to: serde_json::Value| axle::store::AgentSourceWrite {
        id: uuid::Uuid::now_v7(),
        repo: repo.into(),
        path: String::new(),
        reference: "main".into(),
        revision: "c".repeat(40),
        policy: "review".into(),
        mode: "install".into(),
        applies_to,
        audience: json!([]),
        live_commit: None,
        seen_commit: None,
        origin: None,
        now: axle::clock::Clock::now(&*app.clock),
    };
    let store = &app.state.store;
    store
        .put_source(&source("acme/market", json!("all")))
        .await
        .unwrap();
    store
        .put_source(&source("acme/mine", json!([id.to_string()])))
        .await
        .unwrap();
    let page = app.get("/ui/settings/context", Some(&cookie)).await;
    assert_eq!(
        page.body.matches("Install on fleet runs</button>").count(),
        1
    );
    assert!(page.body.contains("Fleet runs do not install its plugins."));

    let set = |repo: &str, state: &str| {
        form(
            &csrf,
            &[("scope", "user"), ("repo", repo), ("state", state)],
        )
    };
    let path = "/ui/settings/context/sources/auto-install";
    // Signed out: sent to sign in, and nothing changes.
    app.post_form(path, None, &set("acme/market", "on")).await;
    let on = |repo: &str| {
        let store = store.clone();
        let repo = repo.to_string();
        async move {
            store
                .list_sources()
                .await
                .unwrap()
                .into_iter()
                .find(|s| s.repo == repo)
                .unwrap()
                .auto_install
        }
    };
    assert!(!on("acme/market").await);

    let done = app
        .post_form(path, Some(&cookie), &set("acme/market", "on"))
        .await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    assert!(on("acme/market").await);
    let page = app.get("/ui/settings/context", Some(&cookie)).await;
    assert!(
        page.body
            .contains("Fleet runs install its approved plugins themselves.")
    );
    assert!(page.body.contains("Stop installing on fleet runs</button>"));

    // A project's source never takes it.
    let bad = app
        .post_form(path, Some(&cookie), &set("acme/mine", "on"))
        .await;
    assert_eq!(bad.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", bad.body);
    assert!(
        bad.body
            .contains("only a workspace source installs on fleet runs")
    );
    assert!(!on("acme/mine").await);

    app.post_form(path, Some(&cookie), &set("acme/market", "off"))
        .await;
    assert!(!on("acme/market").await);
}
