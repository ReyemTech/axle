//! The Settings page and the four `ui.*` keys it wires up (landing page, theme, board column
//! cap, default layout), against in-memory SQLite.

use std::sync::Arc;

use axle::clock::TestClock;
use axle::config::ServerConfig;
use axle::domain::SessionId;
use axle::http::{AppState, router};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, NewTask};
use axle::settings::SettingScope;
use axle::store::sqlite::SqliteStore;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use scraper::{Html, Selector};
use serde_json::json;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use time::macros::datetime;
use tower::ServiceExt;

const SECRET: &str = "test-secret-0123456789";
const INFRA: &str = "github.com/acme/platform-infra";

struct App {
    state: AppState,
    router: Router,
    cookie: String,
    csrf: String,
}

struct Page {
    status: StatusCode,
    location: Option<String>,
    body: String,
}

impl Page {
    fn html(&self) -> Html {
        Html::parse_document(&self.body)
    }

    fn texts(&self, css: &str) -> Vec<String> {
        let sel = Selector::parse(css).unwrap();
        self.html()
            .select(&sel)
            .map(|e| {
                e.text()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect()
    }

    fn attr(&self, css: &str, name: &str) -> Option<String> {
        let sel = Selector::parse(css).unwrap();
        self.html()
            .select(&sel)
            .next()
            .and_then(|e| e.value().attr(name).map(str::to_string))
    }
}

async fn app() -> App {
    let opts: SqliteConnectOptions = "sqlite::memory:".parse().unwrap();
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .min_connections(1)
        .idle_timeout(None)
        .max_lifetime(None)
        .connect_with(opts.foreign_keys(true))
        .await
        .unwrap();
    let store = Arc::new(SqliteStore::from_pool(pool).await.unwrap());
    let clock = Arc::new(TestClock::new(datetime!(2026-11-28 9:00 UTC)));
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some(SECRET.into()),
        _ => None,
    })
    .unwrap();
    // Cold top-bar counts: these tests add agents straight to the store (no event) between
    // full pages, and expect the next page's project picker to list them.
    let state = AppState::new(store, clock, config).with_timing(axle::http::Timing {
        pulse_warm_for: std::time::Duration::ZERO,
        ..Default::default()
    });
    let mut app = App {
        router: router(state.clone()),
        state,
        cookie: String::new(),
        csrf: String::new(),
    };
    let res = app
        .router
        .clone()
        .oneshot(
            Request::post("/ui/login")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!("secret={SECRET}")))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(res.headers()[header::LOCATION], "/ui");
    let set_cookie = res.headers()[header::SET_COOKIE].to_str().unwrap();
    app.cookie = set_cookie.split(';').next().unwrap().trim().to_string();
    let overview = app.get("/ui/").await;
    app.csrf = overview
        .attr("meta[name=csrf-token]", "content")
        .expect("csrf meta");
    app
}

impl App {
    async fn send(&self, req: Request<Body>) -> Page {
        let res = self.router.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let location = res
            .headers()
            .get(header::LOCATION)
            .map(|v| v.to_str().unwrap().to_string());
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        Page {
            status,
            location,
            body: String::from_utf8(bytes.to_vec()).unwrap(),
        }
    }

    async fn get(&self, path: &str) -> Page {
        self.send(
            Request::get(path)
                .header(header::COOKIE, &self.cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }

    /// Posts `fields` with the session's CSRF token (unless `csrf` is false).
    async fn post(&self, path: &str, fields: &[(&str, &str)], csrf: bool) -> Page {
        let mut all: Vec<(&str, &str)> = vec![];
        if csrf {
            all.push(("csrf", &self.csrf));
        }
        all.extend_from_slice(fields);
        self.send(
            Request::post(path)
                .header(header::COOKIE, &self.cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(serde_urlencoded::to_string(&all).unwrap()))
                .unwrap(),
        )
        .await
    }

    async fn agent(&self, project: &str) -> Resolved {
        let (token, _) = self.state.auth.create("test").await.unwrap();
        IdentityService::resolve(
            &*self.state.store,
            &*self.state.clock,
            IdentityInput {
                project_key: Some(project.into()),
                folder: None,
                host: "mac".into(),
                harness: "claude-code".into(),
                session: SessionId::new(),
                token,
            },
        )
        .await
        .unwrap()
    }

    async fn tasks(&self, by: &Resolved, n: usize) {
        for i in 0..n {
            self.state
                .tasks
                .create(
                    Caller::Agent(by),
                    NewTask {
                        project_id: by.agent.project_id.unwrap(),
                        title: format!("Task {i}"),
                        body: "body".into(),
                        ..NewTask::default()
                    },
                )
                .await
                .unwrap();
        }
    }
}

fn row(key: &str) -> String {
    format!("li[id=\"setting-{key}\"]")
}

#[tokio::test]
async fn the_page_lists_every_key_with_its_source() {
    let app = app().await;
    let agent = app.agent(INFRA).await;
    let project = agent.agent.project_id.unwrap();
    let page = app.get("/ui/settings").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(
        page.texts("nav.tabs a[aria-current=page]"),
        vec!["Settings"]
    );
    assert_eq!(page.texts("li.setting").len(), axle::settings::KEYS.len());
    // Scope navigation lives in the top bar, shared with every page.
    let scopes = page.texts(".scope-full select#scope-picker[name=project] option");
    assert_eq!(scopes, vec!["All projects", "acme › platform-infra"]);
    // The full selector uses a Set button as its no-script fallback.
    assert_eq!(
        page.texts(".scope-full select#scope-picker[data-autosubmit]")
            .len(),
        1
    );
    assert_eq!(
        page.texts(".scope-full select#scope-picker option[selected]"),
        vec!["All projects"]
    );
    assert_eq!(
        page.texts(&format!("{} .setting-source", row("ui.board_column_cap"))),
        vec!["Built-in default"]
    );
    assert_eq!(
        page.texts(&format!("{} .setting-value", row("ui.board_column_cap"))),
        vec!["12 cards"]
    );
    // Keys not acted on yet say so in words; the wired ones do not.
    assert_eq!(
        page.texts(&format!(
            "{} .setting-later",
            row("work.max_parallel_builds")
        )),
        vec!["Stored now; takes effect in a later release."]
    );
    assert!(
        page.texts(&format!("{} .setting-later", row("ui.theme")))
            .is_empty()
    );
    // Step 2 wired the work, done and needs-you keys, step 3 the review keys, step 4 the
    // UI merge, and delegation tracking the stall threshold.
    for wired in [
        "delivery.allow_ui_merge",
        "delivery.approval_max_growth",
        "review.max_rounds",
        "review.blocking_severity",
        "review.local",
        "review.local_rounds",
        "review.local_reviewer",
        "guardrails.enforce",
        "review.request_message",
        "review.request_as",
        "review.reviewer_login",
        "work.auto_start_peer_requests",
        "work.quiet_hours",
        "work.require_plan_default",
        "work.wake_on_new_task",
        "work.stall_minutes",
        "done.auto_ack_days",
        "needs_you.min_importance",
        "needs_you.conflict_after_hours",
    ] {
        assert!(
            page.texts(&format!("{} .setting-later", row(wired)))
                .is_empty(),
            "{wired}"
        );
    }
    assert_eq!(
        page.texts(&format!("{} .setting-value", row("work.stall_minutes"))),
        vec!["30 minutes"]
    );
    assert_eq!(
        page.texts(&format!("{} .setting-value", row("review.local_rounds"))),
        vec!["2 rounds"]
    );
    assert_eq!(
        page.texts(&format!("{} .setting-value", row("review.local_reviewer"))),
        vec!["Auto: the other vendor first"]
    );
    assert_eq!(
        page.texts(&format!(
            "{} .setting-value",
            row("needs_you.conflict_after_hours")
        )),
        vec!["6 hours"]
    );
    // `work.max_parallel_builds` and `work.schedules` are still later; the autonomy, handoff
    // and auto-merge keys act now.
    assert_eq!(page.texts(".setting-later").len(), 2);

    let tab = app.get(&format!("/ui/settings?scope={project}")).await;
    assert_eq!(tab.status, StatusCode::OK);
    assert_eq!(
        tab.texts(".settings-editing"),
        vec!["Editing: acme/platform-infra · change scope in the top bar"]
    );
    assert_eq!(
        tab.texts(".scope-full select#scope-picker option[selected]"),
        vec!["All projects"]
    );
    assert_eq!(
        tab.texts(&format!("{} .setting-source", row("ui.board_column_cap"))),
        vec!["Inherited: built-in default"]
    );
    // The theme and landing page are not per project: no form, a link to the defaults.
    assert_eq!(
        tab.texts(&format!("{} .setting-source", row("ui.theme"))),
        vec!["Set in your defaults only"]
    );
    assert!(tab.texts(&format!("{} form", row("ui.theme"))).is_empty());
    assert_eq!(
        tab.texts(&format!("{} .setting-defaults-link", row("ui.theme"))),
        vec!["Change in your defaults"]
    );
    // Delivery stages are not duplicated here: the tab links to the project's Delivery.
    assert_eq!(
        tab.attr("a.settings-stages-link", "href").as_deref(),
        Some(format!("/ui/projects/{project}#delivery").as_str())
    );
    assert!(
        app.get("/ui/settings")
            .await
            .texts("a.settings-stages-link")
            .is_empty()
    );
    assert_eq!(
        app.get("/ui/settings?scope=nope").await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn disabling_review_requests_keeps_values_and_respects_project_overrides() {
    let app = app().await;
    let agent = app.agent(INFRA).await;
    let project = agent.agent.project_id.unwrap().to_string();
    for (scope, key, value) in [
        ("user", "review.request_message", "@coderabbitai review"),
        ("user", "review.reviewer_login", "coderabbitai[bot]"),
        ("user", "review.max_rounds", "9"),
        ("user", "review.request_as", "none"),
    ] {
        let saved = app
            .post(
                "/ui/settings/set",
                &[("scope", scope), ("key", key), ("value", value)],
                true,
            )
            .await;
        assert_eq!(saved.status, StatusCode::SEE_OTHER, "{key}: {}", saved.body);
    }
    let defaults = app.get("/ui/settings?scope=user").await;
    for key in [
        "review.request_message",
        "review.reviewer_login",
        "review.max_rounds",
    ] {
        let selector = row(key);
        assert_eq!(
            defaults.attr(&selector, "aria-disabled"),
            Some("true".into()),
            "{key} should be disabled"
        );
        assert_eq!(
            defaults.texts(&format!("{} [data-review-request-disabled]", row(key))),
            vec!["Off because Post review requests is None"]
        );
    }
    assert_eq!(
        defaults.texts(&format!("{} textarea", row("review.request_message"))),
        vec!["@coderabbitai review"]
    );
    assert_eq!(
        defaults.attr(
            &format!(
                "{} input[name='review.max_rounds:value']",
                row("review.max_rounds")
            ),
            "disabled"
        ),
        Some("".into())
    );

    // The no-script section save omits disabled fields; their saved values remain intact.
    let saved = app
        .post(
            "/ui/settings/section",
            &[
                ("scope", "user"),
                ("section", "review"),
                ("review.request_as:value", "none"),
                ("review.blocking_severity:value", "P1"),
            ],
            true,
        )
        .await;
    assert_eq!(saved.status, StatusCode::SEE_OTHER, "{}", saved.body);
    let effective = axle::service::settings::effective(&*app.state.store, None)
        .await
        .unwrap();
    assert_eq!(effective.review_request_message(), "@coderabbitai review");
    assert_eq!(effective.reviewer_login(), "coderabbitai[bot]");
    assert_eq!(effective.review_max_rounds(), 9);

    // A project can turn requests off while the owner's default remains on.
    let switched_on = app
        .post(
            "/ui/settings/set",
            &[
                ("scope", "user"),
                ("key", "review.request_as"),
                ("value", "app"),
            ],
            true,
        )
        .await;
    assert_eq!(switched_on.status, StatusCode::SEE_OTHER);
    let override_none = app
        .post(
            "/ui/settings/set",
            &[
                ("scope", project.as_str()),
                ("key", "review.request_as"),
                ("value", "none"),
            ],
            true,
        )
        .await;
    assert_eq!(override_none.status, StatusCode::SEE_OTHER);
    let project_page = app.get(&format!("/ui/settings?scope={project}")).await;
    assert_eq!(
        project_page.attr(&row("review.request_message"), "aria-disabled"),
        Some("true".into())
    );
    let defaults = app.get("/ui/settings?scope=user").await;
    assert_eq!(
        defaults.attr(&row("review.request_message"), "aria-disabled"),
        Some("false".into())
    );
}

#[tokio::test]
async fn saving_needs_csrf_validates_and_resets_to_inherit() {
    let app = app().await;
    let agent = app.agent(INFRA).await;
    let project = agent.agent.project_id.unwrap().to_string();
    let set = |scope: &'static str, key: &'static str, value: &'static str| {
        [("scope", scope), ("key", key), ("value", value)]
    };
    let forged = app
        .post(
            "/ui/settings/set",
            &set("user", "ui.board_column_cap", "20"),
            false,
        )
        .await;
    assert_eq!(forged.status, StatusCode::FORBIDDEN);

    let saved = app
        .post(
            "/ui/settings/set",
            &set("user", "ui.board_column_cap", "20"),
            true,
        )
        .await;
    assert_eq!(saved.status, StatusCode::SEE_OTHER, "{}", saved.body);
    assert_eq!(
        saved.location.as_deref(),
        Some("/ui/settings?scope=user#setting-ui.board_column_cap")
    );
    for (key, value) in [
        ("ui.board_column_cap", "3"),
        ("ui.board_column_cap", "lots"),
        ("ui.theme", "blue"),
        ("ui.nope", "1"),
    ] {
        let bad = app
            .post(
                "/ui/settings/set",
                &[("scope", "user"), ("key", key), ("value", value)],
                true,
            )
            .await;
        assert_eq!(
            bad.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{key}={value}"
        );
    }
    let page = app.get("/ui/settings").await;
    assert_eq!(
        page.texts(&format!("{} .setting-source", row("ui.board_column_cap"))),
        vec!["Your default"]
    );
    assert_eq!(
        page.texts(&format!("{} button.link", row("ui.board_column_cap"))),
        vec!["Reset to built-in default"]
    );

    // A project override, then reset back to inheriting the owner's 20.
    let fields = [
        ("scope", project.as_str()),
        ("key", "ui.board_column_cap"),
        ("value", "6"),
    ];
    let saved = app.post("/ui/settings/set", &fields, true).await;
    assert_eq!(saved.status, StatusCode::SEE_OTHER, "{}", saved.body);
    let theme = [
        ("scope", project.as_str()),
        ("key", "ui.theme"),
        ("value", "dark"),
    ];
    let refused = app.post("/ui/settings/set", &theme, true).await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    let tab = app.get(&format!("/ui/settings?scope={project}")).await;
    assert_eq!(
        tab.texts(&format!("{} .setting-source", row("ui.board_column_cap"))),
        vec!["Overridden for this project"]
    );
    assert_eq!(
        tab.texts(&format!("{} button.link", row("ui.board_column_cap"))),
        vec!["Reset to inherit"]
    );
    let reset = [("scope", project.as_str()), ("key", "ui.board_column_cap")];
    let done = app.post("/ui/settings/reset", &reset, true).await;
    assert_eq!(done.status, StatusCode::SEE_OTHER);
    let tab = app.get(&format!("/ui/settings?scope={project}")).await;
    assert_eq!(
        tab.texts(&format!("{} .setting-source", row("ui.board_column_cap"))),
        vec!["Inherited from your defaults"]
    );
    assert_eq!(
        tab.texts(&format!("{} .setting-value", row("ui.board_column_cap"))),
        vec!["20 cards"]
    );
    // Every write is in the change log.
    let events = app
        .state
        .store
        .setting_events(SettingScope::Project(agent.agent.project_id.unwrap()), 10)
        .await
        .unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].value, None);
    assert_eq!(events[0].previous, Some(json!(6)));
    assert!(events.iter().all(|e| e.by == "human"));
}

#[tokio::test]
async fn structured_values_save_from_their_fields() {
    let app = app().await;
    app.agent(INFRA).await;
    let quiet = app
        .post(
            "/ui/settings/set",
            &[
                ("scope", "user"),
                ("key", "work.quiet_hours"),
                ("ranges", "22:00-07:00, 12:00-13:00"),
                ("human_mail_only", "on"),
            ],
            true,
        )
        .await;
    assert_eq!(quiet.status, StatusCode::SEE_OTHER, "{}", quiet.body);
    let bad = app
        .post(
            "/ui/settings/set",
            &[
                ("scope", "user"),
                ("key", "work.quiet_hours"),
                ("ranges", "late"),
            ],
            true,
        )
        .await;
    assert_eq!(bad.status, StatusCode::UNPROCESSABLE_ENTITY);
    let page = app.get("/ui/settings").await;
    assert_eq!(
        page.texts(&format!("{} .setting-value", row("work.quiet_hours"))),
        vec!["22:00-07:00, 12:00-13:00 · your mail still wakes agents"]
    );
    assert_eq!(
        page.attr(
            &format!(
                "{} input[name=\"work.quiet_hours:ranges\"]",
                row("work.quiet_hours")
            ),
            "value"
        )
        .as_deref(),
        Some("22:00-07:00, 12:00-13:00")
    );
}

#[tokio::test]
async fn the_ui_keys_take_effect_on_the_next_page() {
    let app = app().await;
    let agent = app.agent(INFRA).await;
    let project = agent.agent.project_id.unwrap();
    app.tasks(&agent, 7).await;

    // Defaults: /ui lands on the board, 12 cards a column, system theme, full cards.
    assert_eq!(app.get("/ui").await.location.as_deref(), Some("/ui/board"));
    let board = app.get("/ui/board").await;
    assert_eq!(board.attr("html", "data-theme").as_deref(), Some("system"));
    assert_eq!(
        board.texts("section[data-status=open] article.card").len(),
        7
    );
    assert_eq!(
        board.texts("nav.density a[aria-current=true]"),
        vec!["Detailed"]
    );

    let set = |key: &'static str, value: &'static str| {
        let app = &app;
        async move {
            let page = app
                .post(
                    "/ui/settings/set",
                    &[("scope", "user"), ("key", key), ("value", value)],
                    true,
                )
                .await;
            assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
        }
    };
    set("ui.theme", "dark").await;
    set("ui.board_column_cap", "5").await;
    let page = app
        .post(
            "/ui/settings/set",
            &[
                ("scope", "user"),
                ("key", "ui.default_view"),
                ("page", "tasks"),
                ("layout", "compact"),
                ("project", INFRA),
            ],
            true,
        )
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);

    assert_eq!(
        app.get("/ui").await.location,
        Some(format!("/ui/activity?view=finished&project={project}"))
    );
    let board = app.get("/ui/board").await;
    assert_eq!(board.attr("html", "data-theme").as_deref(), Some("dark"));
    assert_eq!(
        board.texts("section[data-status=open] article.card").len(),
        5
    );
    assert_eq!(
        board.texts("section[data-status=open] a.show-more"),
        vec!["Show 2 more"]
    );
    assert_eq!(
        board.texts("nav.density a[aria-current=true]"),
        vec!["Compact"]
    );
    let expanded = app.get("/ui/board?expand=open").await;
    assert_eq!(
        expanded.texts("section[data-status=open] a.show-fewer"),
        vec!["Show top 5"]
    );
    // The density cookie still wins over the default layout.
    let detailed = app
        .send(
            Request::get("/ui/board")
                .header(
                    header::COOKIE,
                    format!("{}; axl_density=detailed", app.cookie),
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(
        detailed.texts("nav.density a[aria-current=true]"),
        vec!["Detailed"]
    );

    // A project override applies on that project's board only.
    let fields = [
        ("scope", project.to_string()),
        ("key", "ui.board_column_cap".to_string()),
        ("value", "6".to_string()),
    ];
    let fields: Vec<(&str, &str)> = fields.iter().map(|(k, v)| (*k, v.as_str())).collect();
    app.post("/ui/settings/set", &fields, true).await;
    let filtered = app.get(&format!("/ui/board?project={project}")).await;
    assert_eq!(
        filtered
            .texts("section[data-status=open] article.card")
            .len(),
        6
    );
    let all = app.get("/ui/board").await;
    assert_eq!(all.texts("section[data-status=open] article.card").len(), 5);

    // Other landing pages.
    for (page, to) in [("inbox", "/ui/activity"), ("needs-you", "/ui/#needs-you")] {
        let saved = app
            .post(
                "/ui/settings/set",
                &[
                    ("scope", "user"),
                    ("key", "ui.default_view"),
                    ("page", page),
                    ("layout", "full"),
                    ("project", "all"),
                ],
                true,
            )
            .await;
        assert_eq!(saved.status, StatusCode::SEE_OTHER);
        assert_eq!(app.get("/ui").await.location.as_deref(), Some(to));
    }
}

#[tokio::test]
async fn settings_page_labels_autonomy() {
    let app = app().await;
    let page = app.get("/ui/settings").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let text = |key: &str, part: &str| page.texts(&format!("{} {part}", row(key)));
    assert_eq!(text("work.autonomy", ".row-title"), vec!["Autonomy"]);
    assert_eq!(text("work.autonomy", ".setting-value"), vec!["Off"]);
    assert_eq!(
        text("work.autonomy", "select option"),
        vec![
            "Off",
            "Resume held tasks",
            "Resume and pick up",
            "Resume, pick up and chain"
        ]
    );
    assert_eq!(
        text("work.autonomy_idle_minutes", ".setting-value"),
        vec!["15 minutes"]
    );
    assert_eq!(
        text("work.autonomy_max_nudges", ".setting-value"),
        vec!["3 nudges"]
    );
    assert_eq!(
        text("work.autonomy_limit_percent", ".setting-value"),
        vec!["80% of a 5-hour or weekly limit"]
    );
    assert_eq!(
        text("work.autonomy_daily_budget", ".setting-value"),
        vec!["$20 a day, API-key sessions"]
    );
    assert_eq!(
        text("work.autonomy_daily_budget_all", ".setting-value"),
        vec!["none"]
    );
    for key in [
        "work.autonomy",
        "work.autonomy_idle_minutes",
        "work.autonomy_max_nudges",
        "work.autonomy_reminder_minutes",
        "work.autonomy_busy_minutes",
        "work.autonomy_limit_percent",
        "work.autonomy_daily_budget",
        "work.autonomy_daily_budget_all",
    ] {
        assert!(text(key, ".setting-later").is_empty(), "{key}");
    }
    // Set values read back in words too.
    let user = SettingScope::User;
    let now = datetime!(2026-11-28 9:00 UTC);
    for (key, value) in [
        ("work.autonomy", json!("chain")),
        ("work.autonomy_daily_budget_all", json!(50)),
        ("work.autonomy_max_nudges", json!(1)),
    ] {
        axle::service::settings::set(&*app.state.store, now, user, key, &value)
            .await
            .unwrap();
    }
    let page = app.get("/ui/settings").await;
    let text = |key: &str| page.texts(&format!("{} .setting-value", row(key)));
    assert_eq!(text("work.autonomy"), vec!["Resume, pick up and chain"]);
    assert_eq!(
        text("work.autonomy_daily_budget_all"),
        vec!["$50 a day, all projects' API-key sessions"]
    );
    assert_eq!(text("work.autonomy_max_nudges"), vec!["1 nudge"]);
}

#[tokio::test]
async fn settings_page_labels_handoff() {
    let app = app().await;
    let page = app.get("/ui/settings").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(
        page.texts(&format!("{} .setting-value", row("handoff.enabled"))),
        vec!["Off"]
    );
    assert_eq!(
        page.texts(&format!(
            "{} .setting-value",
            row("handoff.context_percent")
        )),
        vec!["70% context"]
    );
    assert_eq!(
        page.texts(&format!("{} .setting-value", row("handoff.driver"))),
        vec!["herdr"]
    );
    assert_eq!(
        page.texts(&format!("{} option", row("handoff.driver"))),
        vec!["herdr", "tmux (unverified)", "Nothing: I type /clear"]
    );
    // The same word in another setting has that setting's words, not the pane driver's.
    assert_eq!(
        page.texts(&format!("{} option", row("review.request_as"))),
        vec![
            "GitHub App",
            "Your own token (PAT)",
            "Nobody: don't request reviews"
        ]
    );
    for key in [
        "handoff.enabled",
        "handoff.context_percent",
        "handoff.on_context",
        "handoff.on_task_done",
        "handoff.driver",
    ] {
        assert!(
            page.texts(&format!("{} .setting-later", row(key)))
                .is_empty(),
            "{key}"
        );
    }
    assert!(
        page.body
            .contains("Hand off after each finished task (needs herdr or tmux)")
    );
}

#[tokio::test]
async fn a_saved_or_reset_setting_is_published_and_read_back_at_once() {
    use axle::events::Event;
    let app = app().await;
    let mut events = app.state.bus.subscribe();
    async fn cap(store: &dyn axle::store::Store) -> usize {
        axle::service::settings::effective(store, None)
            .await
            .unwrap()
            .board_column_cap()
    }
    assert_eq!(cap(&*app.state.store).await, 12);
    let saved = app
        .post(
            "/ui/settings/set",
            &[
                ("scope", "user"),
                ("key", "ui.board_column_cap"),
                ("value", "20"),
            ],
            true,
        )
        .await;
    assert_eq!(saved.status, StatusCode::SEE_OTHER, "{}", saved.body);
    assert_eq!(cap(&*app.state.store).await, 20);
    let changed = Event::SettingsChanged {
        scope: "user".into(),
        key: "ui.board_column_cap".into(),
    };
    assert_eq!(events.try_recv().unwrap(), changed);
    // Saving the same value changes nothing, so nothing is published.
    app.post(
        "/ui/settings/set",
        &[
            ("scope", "user"),
            ("key", "ui.board_column_cap"),
            ("value", "20"),
        ],
        true,
    )
    .await;
    assert!(events.try_recv().is_err());
    let reset = app
        .post(
            "/ui/settings/reset",
            &[("scope", "user"), ("key", "ui.board_column_cap")],
            true,
        )
        .await;
    assert_eq!(reset.status, StatusCode::SEE_OTHER, "{}", reset.body);
    assert_eq!(cap(&*app.state.store).await, 12);
    assert_eq!(events.try_recv().unwrap(), changed);
}

#[tokio::test]
async fn engine_rules_save_from_rule_owner_pairs() {
    let app = app().await;
    let page = app.get("/ui/settings").await;
    assert_eq!(
        page.texts(&format!("{} .setting-value", row("delivery.engine_rules"))),
        vec!["Built-in rules on the engine; embedder rules in shadow"]
    );
    let saved = app
        .post(
            "/ui/settings/set",
            &[
                ("scope", "user"),
                ("key", "delivery.engine_rules"),
                ("rules", "ci_note=engine, findings_note = shadow"),
            ],
            true,
        )
        .await;
    assert_eq!(saved.status, StatusCode::SEE_OTHER, "{}", saved.body);
    for bad in ["ci_note", "ci_note=maybe", "CI note=engine"] {
        let page = app
            .post(
                "/ui/settings/set",
                &[
                    ("scope", "user"),
                    ("key", "delivery.engine_rules"),
                    ("rules", bad),
                ],
                true,
            )
            .await;
        assert_eq!(page.status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
    }
    let page = app.get("/ui/settings").await;
    assert_eq!(
        page.texts(&format!("{} .setting-value", row("delivery.engine_rules"))),
        vec!["ci_note=engine, findings_note=shadow"]
    );
}

#[tokio::test]
async fn auto_merge_tiers_save_from_json() {
    let app = app().await;
    let key = "delivery.auto_merge_tiers";
    let page = app.get("/ui/settings").await;
    assert_eq!(
        page.texts(&format!("{} .setting-value", row(key))),
        vec!["11 high-risk globs · 0 low-risk globs · other paths high"]
    );
    assert!(
        page.texts(&format!("{} .setting-later", row(key)))
            .is_empty(),
        "auto-merge reads it now"
    );
    let saved = app
        .post(
            "/ui/settings/set",
            &[
                ("scope", "user"),
                ("key", key),
                (
                    "value",
                    r#"{"high": ["src/store/"], "low": ["docs/**"], "default": "low"}"#,
                ),
            ],
            true,
        )
        .await;
    assert_eq!(saved.status, StatusCode::SEE_OTHER, "{}", saved.body);
    for bad in [
        "not json",
        r#"{"high": ["src/[a"], "low": [], "default": "low"}"#,
        r#"{"high": [], "low": [], "default": "medium"}"#,
    ] {
        let page = app
            .post(
                "/ui/settings/set",
                &[("scope", "user"), ("key", key), ("value", bad)],
                true,
            )
            .await;
        assert_eq!(page.status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
    }
    let page = app.get("/ui/settings").await;
    assert_eq!(
        page.texts(&format!("{} .setting-value", row(key))),
        vec!["1 high-risk glob · 1 low-risk glob · other paths low"]
    );
    // The pause is set in your defaults only.
    let agent = app.agent(INFRA).await;
    let project = agent.agent.project_id.unwrap();
    let tab = app.get(&format!("/ui/settings?scope={project}")).await;
    assert_eq!(
        tab.texts(&format!(
            "{} .setting-source",
            row("delivery.auto_merge_paused")
        )),
        vec!["Set in your defaults only"]
    );
}
