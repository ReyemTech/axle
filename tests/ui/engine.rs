//! The Engine page: the Health tab, the Activity tab over the engine's decision log, the old
//! Shadow tab's redirect, and "What Axle did and why" on the task page.

use super::*;
use axle::store::{ActionMode, ActionOutcome, DecisionKind, EngineActionWrite, PrKey};

fn key(repo: &str, number: i64) -> PrKey {
    PrKey {
        forge: "github".into(),
        host: "github.com".into(),
        repo_path: repo.into(),
        number,
    }
}

struct Row<'a> {
    repo: &'a str,
    number: i64,
    rule: &'a str,
    decision: DecisionKind,
    kind: Option<&'a str>,
    reason: &'a str,
    mode: ActionMode,
    outcome: ActionOutcome,
    credential: Option<&'a str>,
    error_class: Option<&'a str>,
    task: Option<uuid::Uuid>,
    at: time::OffsetDateTime,
}

impl<'a> Row<'a> {
    fn skip(repo: &'a str, number: i64, rule: &'a str, reason: &'a str) -> Self {
        Self {
            repo,
            number,
            rule,
            decision: DecisionKind::Skip,
            kind: None,
            reason,
            mode: ActionMode::Shadow,
            outcome: ActionOutcome::Skipped,
            credential: None,
            error_class: None,
            task: None,
            at: datetime!(2026-11-27 09:00 UTC),
        }
    }
}

async fn seed(app: &App, r: Row<'_>) {
    let k = key(r.repo, r.number);
    let detail = serde_json::json!({});
    app.state
        .store
        .record_engine_action(&EngineActionWrite {
            key: &k,
            head_sha: "aaaaaaaa1",
            rule: r.rule,
            task_id: r.task,
            decision: r.decision,
            action_kind: r.kind,
            idempotency_key: None,
            reason: r.reason,
            mode: r.mode,
            outcome: r.outcome,
            error_class: r.error_class,
            credential: r.credential,
            detail: &detail,
            now: r.at,
            source: None,
        })
        .await
        .unwrap();
}

async fn seed_dequeue(app: &App, number: i64, reason: Option<&str>, at: time::OffsetDateTime) {
    let k = key("acme/web", number);
    let detail = serde_json::json!({
        "reason": reason,
        "at": at.format(&time::format_description::well_known::Rfc3339).unwrap(),
    });
    let idempotency_key = format!("dequeue_note:acme/web#{number}@removal-{number}");
    app.state
        .store
        .record_engine_action(&EngineActionWrite {
            key: &k,
            head_sha: "aaaaaaaa1",
            rule: "dequeue_note",
            task_id: None,
            decision: DecisionKind::Action,
            action_kind: Some("note_dequeued"),
            idempotency_key: Some(&idempotency_key),
            reason: "removed from merge queue",
            mode: ActionMode::Shadow,
            outcome: ActionOutcome::Pending,
            error_class: None,
            credential: None,
            detail: &detail,
            now: at,
            source: None,
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn engine_health_explains_missing_label_write_permission() {
    let app = app().await;
    let cookie = app.login().await;
    seed(
        &app,
        Row {
            decision: DecisionKind::Action,
            kind: Some("axle.pr_labels"),
            mode: ActionMode::Live,
            outcome: ActionOutcome::Failed,
            error_class: Some("missing_issues_write"),
            ..Row::skip("acme/web", 8, "pr_labels", "label update refused")
        },
    )
    .await;
    let page = app.get("/ui/engine", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let text = page.text();
    assert!(text.contains("Pull-request labels need GitHub permission"));
    assert!(text.contains("Issues: write"));
    assert!(text.contains(
        "approve the updated installation permissions; the engine will retry on a new push"
    ));
}

#[tokio::test]
async fn engine_activity_hides_no_op_label_checks_but_shows_label_changes() {
    let app = app().await;
    let cookie = app.login().await;
    let base = datetime!(2026-11-27 09:00 UTC);
    for offset in 0..200 {
        seed(
            &app,
            Row {
                decision: DecisionKind::Action,
                kind: Some("custom"),
                outcome: ActionOutcome::Skipped,
                at: base + time::Duration::seconds(offset + 1),
                ..Row::skip(
                    "acme/web",
                    100 + offset,
                    "pr_labels",
                    "Axle labels already match the desired set",
                )
            },
        )
        .await;
    }
    seed(
        &app,
        Row {
            decision: DecisionKind::Skip,
            outcome: ActionOutcome::Skipped,
            at: base + time::Duration::seconds(201),
            ..Row::skip(
                "acme/web",
                400,
                "pr_labels",
                "the desired Axle labels are unchanged",
            )
        },
    )
    .await;
    seed(
        &app,
        Row {
            decision: DecisionKind::Action,
            kind: Some("custom"),
            mode: ActionMode::Live,
            outcome: ActionOutcome::Done,
            at: base,
            ..Row::skip("acme/web", 9, "pr_labels", "Axle labels changed")
        },
    )
    .await;

    let page = app.get("/ui/engine/activity", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let rows = select_texts(&page, ".engine-table tbody tr");
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(rows[0].contains("acme/web#9"), "{rows:?}");
    assert!(rows[0].contains("Axle labels changed"), "{rows:?}");
    assert!(!page.text().contains("already match the desired set"));
    assert!(
        !page
            .text()
            .contains("the desired Axle labels are unchanged")
    );
}

#[tokio::test]
async fn engine_page_needs_sign_in_and_sits_in_the_nav() {
    let app = app().await;
    assert_eq!(
        app.get("/ui/engine", None).await.status,
        StatusCode::SEE_OTHER
    );
    let cookie = app.login().await;
    let page = app.get("/ui/engine", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let nav = select_texts(&page, "nav.tabs a");
    let metrics = nav.iter().position(|t| t == "Metrics").unwrap();
    assert_eq!(nav[metrics + 1], "Engine");
    assert_eq!(
        select_texts(&page, "nav.tabs a[aria-current='page']"),
        ["Engine"]
    );
}

#[tokio::test]
async fn engine_tabs_mark_the_current_one() {
    let app = app().await;
    let cookie = app.login().await;
    for (path, current) in [
        ("/ui/engine", "Health"),
        ("/ui/engine/health", "Health"),
        ("/ui/engine/activity", "Activity"),
        ("/ui/engine/registry", "Registry"),
    ] {
        let page = app.get(path, Some(&cookie)).await;
        assert_eq!(page.status, StatusCode::OK, "{path}");
        assert_eq!(
            select_texts(&page, "nav[aria-label='Engine views'] a"),
            ["Health", "Activity", "Registry", "Effects"]
        );
        assert_eq!(
            select_texts(
                &page,
                "nav[aria-label='Engine views'] a[aria-current='page']"
            ),
            [current],
            "{path}"
        );
    }
}

#[tokio::test]
async fn engine_pages_are_empty_safe() {
    let app = app().await;
    let cookie = app.login().await;
    let text = app.get("/ui/engine/activity", Some(&cookie)).await.text();
    assert!(text.contains("No engine decisions yet"), "{text}");
    assert!(text.contains("on whenever a GitHub credential is configured"));
}

#[tokio::test]
async fn old_shadow_url_redirects_to_activity() {
    let app = app().await;
    let cookie = app.login().await;
    // The Shadow tab is gone; its filters have no Activity equivalent, so the query drops.
    for from in [
        "/ui/engine/shadow",
        "/ui/engine/shadow?verdict=engine_only&repo=acme/web",
    ] {
        let page = app.get(from, Some(&cookie)).await;
        assert_eq!(page.status, StatusCode::PERMANENT_REDIRECT, "{from}");
        assert_eq!(
            page.location.as_deref(),
            Some("/ui/engine/activity"),
            "{from}"
        );
    }
}

#[tokio::test]
async fn engine_activity_labels_pending_by_mode() {
    // `pending` is a recorded-only (shadow) row that is never sent, or a live action the
    // executor retries (claim busy, deferred or lost). The words say which.
    let app = app().await;
    let cookie = app.login().await;
    seed(
        &app,
        Row {
            decision: DecisionKind::Action,
            kind: Some("note_ci_failing"),
            outcome: ActionOutcome::Pending,
            ..Row::skip("acme/web", 7, "ci_note", "recorded only")
        },
    )
    .await;
    seed(
        &app,
        Row {
            decision: DecisionKind::Action,
            kind: Some("request_review"),
            mode: ActionMode::Live,
            outcome: ActionOutcome::Pending,
            ..Row::skip("acme/web", 8, "review_round", "claim busy")
        },
    )
    .await;
    let page = app.get("/ui/engine/activity", Some(&cookie)).await;
    let rows = select_texts(&page, ".engine-table tbody tr");
    let row = |n: &str| rows.iter().find(|r| r.contains(n)).unwrap().clone();
    assert!(row("acme/web#7").contains("not sent (shadow)"), "{rows:?}");
    assert!(!row("acme/web#7").contains("retrying"), "{rows:?}");
    assert!(row("acme/web#8").contains("pending (retrying)"), "{rows:?}");
    assert!(!row("acme/web#8").contains("shadow"), "{rows:?}");
    // Both chips carry the stored word's class.
    assert_eq!(
        page.html()
            .select(&Selector::parse("[data-chip='outcome-pending']").unwrap())
            .count(),
        2
    );
    // The filter option covers both.
    let html = page.html();
    let option = Selector::parse("select[name='outcome'] option[value='pending']").unwrap();
    let label: String = html.select(&option).next().unwrap().text().collect();
    assert_eq!(label, "pending or not sent");
}

#[tokio::test]
async fn engine_activity_lists_and_filters() {
    let app = app().await;
    let cookie = app.login().await;
    seed(
        &app,
        Row {
            decision: DecisionKind::Action,
            kind: Some("request_review"),
            outcome: ActionOutcome::Pending,
            credential: Some("app:installation/7"),
            ..Row::skip("acme/web", 7, "review_round", "request round 2 of 3")
        },
    )
    .await;
    seed(
        &app,
        Row::skip("acme/api", 9, "ci_note", "CI is passing on head aaaaaaa"),
    )
    .await;

    let page = app.get("/ui/engine/activity", Some(&cookie)).await;
    let text = page.text();
    for want in [
        "acme/web#7",
        "aaaaaaa",
        "Review round",
        "Action: request_review",
        "request round 2 of 3",
        "not sent (shadow)",
        "App installation 7",
        "acme/api#9",
        "CI note",
        "Skip",
        "skipped",
    ] {
        assert!(text.contains(want), "missing {want}");
    }
    // The credential's full key is its title.
    assert!(page.body.contains(r#"title="app:installation/7""#));
    // Every chip says a word.
    assert!(
        select_texts(&page, "span.chip")
            .iter()
            .all(|t| !t.is_empty())
    );

    for (query, shown, hidden) in [
        ("repo=acme/web", "acme/web#7", "acme/api#9"),
        ("pr=9", "acme/api#9", "acme/web#7"),
        ("rule=ci_note", "acme/api#9", "acme/web#7"),
        ("outcome=pending", "acme/web#7", "acme/api#9"),
        ("credential=app:installation/7", "acme/web#7", "acme/api#9"),
    ] {
        let text = app
            .get(&format!("/ui/engine/activity?{query}"), Some(&cookie))
            .await
            .text();
        assert!(text.contains(shown), "{query}: missing {shown}");
        assert!(!text.contains(hidden), "{query}: shows {hidden}");
    }
    let page = app
        .get("/ui/engine/activity?rule=ci_note&repo=", Some(&cookie))
        .await;
    let html = page.html();
    let selected =
        Selector::parse("select[name='rule'] option[value='ci_note'][selected]").unwrap();
    assert!(html.select(&selected).next().is_some());
    let text = app
        .get("/ui/engine/activity?repo=acme/none", Some(&cookie))
        .await
        .text();
    assert!(text.contains("No engine decisions match these filters"));
}

#[tokio::test]
async fn engine_activity_escapes_reasons() {
    let app = app().await;
    let cookie = app.login().await;
    seed(
        &app,
        Row::skip(
            "acme/web",
            7,
            "ci_note",
            "CI failing on head aaaaaaa: <b>lint</b>",
        ),
    )
    .await;
    let page = app.get("/ui/engine/activity", Some(&cookie)).await;
    // Shown as text, never as markup.
    assert!(page.text().contains("<b>lint</b>"));
    assert!(!page.body.contains("<b>lint"));
}

#[tokio::test]
async fn engine_activity_summarises_long_reasons_and_shortens_credentials() {
    let app = app().await;
    let cookie = app.login().await;
    let long = "PR #390 is high risk: `src/delivery/engine/runner.rs` matches no glob and the \
                default is high, `src/events.rs` matches `src/events.rs`, `Cargo.toml` matches \
                `Cargo.toml`";
    seed(
        &app,
        Row {
            credential: Some("app:installation/7"),
            ..Row::skip("acme/web", 390, "auto_merge", long)
        },
    )
    .await;
    seed(&app, Row::skip("acme/web", 391, "ci_note", "CI is passing")).await;
    let page = app.get("/ui/engine/activity", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK);
    // The long reason: a summary, and the full text behind "Show all".
    let summary = select_texts(&page, "td.engine-reason details.reason-more summary");
    assert_eq!(summary.len(), 1, "{summary:?}");
    assert!(
        summary[0]
            .contains("High risk: 3 paths — `src/delivery/engine/runner.rs`, `src/events.rs`, +1")
            && summary[0].contains("Show all"),
        "{summary:?}"
    );
    let full = select_texts(&page, "td.engine-reason details.reason-more .reason-full");
    assert!(
        full[0].contains("`Cargo.toml` matches `Cargo.toml`"),
        "{full:?}"
    );
    // The short reason: plain text, no disclosure.
    let cells = select_texts(&page, "td.engine-reason");
    assert!(
        cells.iter().any(|c| c.trim() == "CI is passing"),
        "{cells:?}"
    );
    // The credential: short, the full key in `title`.
    let cred = select_texts(
        &page,
        "td.engine-credential span[title=\"app:installation/7\"]",
    );
    assert_eq!(cred, ["App installation 7"]);
    // The full key opens without hover (keyboard and touch): it is inside the disclosure.
    let full = select_texts(&page, "td.engine-credential details .credential-full");
    assert_eq!(full, ["app:installation/7"]);
}

/// Binds GitHub App installation `id` of the organization `login` on github.com.
async fn install(app: &App, id: &str, login: &str) {
    use axle::store::{AccountBinding, AccountStatus, ForgeAccountWrite, RepoSelection};
    app.state
        .store
        .upsert_forge_account(&ForgeAccountWrite {
            forge: "github",
            host: "github.com",
            external_id: id,
            account_login: login,
            account_kind: "organization",
            app_id: "123",
            selection: RepoSelection::All,
            repositories: &[],
            permissions: &serde_json::json!({}),
            events: &[],
            status: AccountStatus::Active,
            binding: AccountBinding::Auto,
            now: NOW,
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn engine_activity_names_the_installation_account() {
    let app = app().await;
    let cookie = app.login().await;
    install(&app, "191432113", "ReyemTech").await;
    for (number, credential) in [
        (1, "app:installation/191432113"),
        (2, "app:installation/192106203"),
        (3, "pat:stored/merge/01900000"),
    ] {
        seed(
            &app,
            Row {
                credential: Some(credential),
                ..Row::skip("acme/web", number, "ci_note", "CI is passing")
            },
        )
        .await;
    }
    let page = app.get("/ui/engine/activity", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK);
    // A known installation: its account.
    let known = select_texts(
        &page,
        "td.engine-credential span[title=\"app:installation/191432113\"]",
    );
    assert_eq!(known, ["App · ReyemTech"]);
    // An unknown one: its id.
    let unknown = select_texts(
        &page,
        "td.engine-credential span[title=\"app:installation/192106203\"]",
    );
    assert_eq!(unknown, ["App installation 192106203"]);
    // A token keeps its label.
    let pat = select_texts(
        &page,
        "td.engine-credential span[title=\"pat:stored/merge/01900000\"]",
    );
    assert_eq!(pat, ["PAT merge"]);
    // Every raw key stays reachable behind its disclosure.
    let mut full = select_texts(&page, "td.engine-credential details .credential-full");
    full.sort();
    assert_eq!(
        full,
        [
            "app:installation/191432113",
            "app:installation/192106203",
            "pat:stored/merge/01900000"
        ]
    );
}

#[tokio::test]
async fn task_page_summarises_long_engine_reasons() {
    let app = app().await;
    let cookie = app.login().await;
    let agent = app.agent(INFRA, "mac", "codex").await;
    let task = app.task(&agent, "ship it", None).await;
    let long = "x ".repeat(100);
    seed(
        &app,
        Row {
            task: Some(task.id.as_uuid()),
            ..Row::skip("acme/platform-infra", 5, "ci_note", long.trim())
        },
    )
    .await;
    let page = app
        .get(&format!("/ui/tasks/{}", task.id), Some(&cookie))
        .await;
    let summary = select_texts(
        &page,
        "table.engine-decisions td.engine-reason details summary",
    );
    assert_eq!(summary.len(), 1, "{summary:?}");
    assert!(summary[0].contains("Show all"), "{summary:?}");
}

#[tokio::test]
async fn engine_activity_rejects_bad_filters() {
    let app = app().await;
    let cookie = app.login().await;
    for q in ["pr=seven", "outcome=maybe", "rule=nope"] {
        assert_eq!(
            app.get(&format!("/ui/engine/activity?{q}"), Some(&cookie))
                .await
                .status,
            StatusCode::BAD_REQUEST,
            "{q}"
        );
    }
}

#[tokio::test]
async fn task_page_shows_what_axle_did_and_why() {
    let app = app().await;
    let cookie = app.login().await;
    let agent = app.agent(INFRA, "mac", "codex").await;
    let task = app.task(&agent, "ship it", None).await;
    let other = app.task(&agent, "other", None).await;
    let t = Some(task.id.as_uuid());
    seed(
        &app,
        Row {
            task: t,
            ..Row::skip("acme/platform-infra", 5, "ci_note", "old reason")
        },
    )
    .await;
    seed(
        &app,
        Row {
            task: t,
            at: datetime!(2026-11-27 09:05 UTC),
            ..Row::skip(
                "acme/platform-infra",
                5,
                "ci_note",
                "CI is passing on head aaaaaaa",
            )
        },
    )
    .await;
    seed(
        &app,
        Row {
            task: t,
            decision: DecisionKind::Action,
            kind: Some("request_review"),
            outcome: ActionOutcome::Pending,
            ..Row::skip(
                "acme/platform-infra",
                5,
                "review_round",
                "request round 2 of 3",
            )
        },
    )
    .await;
    seed(
        &app,
        Row {
            task: Some(other.id.as_uuid()),
            ..Row::skip("acme/platform-infra", 6, "ci_note", "someone else's")
        },
    )
    .await;
    let page = app
        .get(&format!("/ui/tasks/{}", task.id), Some(&cookie))
        .await;
    assert_eq!(page.status, StatusCode::OK);
    let text = page.text();
    assert!(text.contains("What Axle did and why"));
    let caption = select_texts(&page, "table.engine-decisions caption");
    assert_eq!(caption, ["What Axle did and why (delivery engine)"]);
    assert!(!caption[0].contains("shadow"), "{caption:?}");
    let rows = select_texts(&page, "table.engine-decisions tbody tr");
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(rows[0].contains("CI note") && rows[0].contains("CI is passing on head aaaaaaa"));
    assert!(rows[0].contains("acme/platform-infra#"), "{rows:?}");
    assert!(rows[1].contains("Action: request_review") && rows[1].contains("not sent (shadow)"));
    assert!(!text.contains("old reason"));
    assert!(!text.contains("someone else's"));

    let page = app
        .get(&format!("/ui/tasks/{}", other.id), Some(&cookie))
        .await;
    assert_eq!(
        select_texts(&page, "table.engine-decisions tbody tr").len(),
        1
    );
}

#[tokio::test]
async fn task_page_hides_engine_section_without_rows() {
    let app = app().await;
    let cookie = app.login().await;
    let agent = app.agent(INFRA, "mac", "codex").await;
    let task = app.task(&agent, "ship it", None).await;
    let text = app
        .get(&format!("/ui/tasks/{}", task.id), Some(&cookie))
        .await
        .text();
    assert!(!text.contains("What Axle did and why"));
}

// ---------------------------------------------------------------- Health

const NOW: time::OffsetDateTime = datetime!(2026-11-27 09:00 UTC);

async fn observation(
    app: &App,
    repo: &str,
    at: time::OffsetDateTime,
    failed: Option<&str>,
    truncated: bool,
) {
    use axle::store::{NewEngineObservation, ObserveOutcome, WorkReason};
    let k = key(repo, 0);
    app.state
        .store
        .record_engine_observation(&NewEngineObservation {
            id: uuid::Uuid::now_v7(),
            key: &k,
            reason: WorkReason::Reconcile,
            attempt: 0,
            started_at: at,
            finished_at: at,
            duration_ms: 1_200,
            outcome: if failed.is_some() {
                ObserveOutcome::Failed
            } else {
                ObserveOutcome::Ok
            },
            error_class: failed,
            error: failed.map(|_| "the credential lacks a permission"),
            prs_read: 100,
            written: 100,
            truncated,
            source: &axle::store::Source::new(axle::store::WorkOrigin::Reconcile, None),
        })
        .await
        .unwrap();
}

struct FakeBudget;

impl axle::delivery::engine::status::BudgetSource for FakeBudget {
    fn budgets(&self) -> Vec<axle::delivery::engine::status::CredentialBudget> {
        use axle::delivery::engine::status::{CredentialBudget, ShareView};
        vec![CredentialBudget {
            credential: "env:AXL_GITHUB_TOKEN".into(),
            shares: vec![ShareView {
                api: "graphql",
                percent: 20,
                window_reset: Some(NOW + time::Duration::minutes(41)),
                window_start: Some(1000),
                share: Some(200),
                spent: 37,
                spent_background: 30,
                reserved: 1,
            }],
            backoff: None,
            setting: None,
            conditional: 0,
            free_answers: 0,
        }]
    }
}

/// Two App installations' budgets, uncapped; the first asked 40 conditional REST requests,
/// 12 of them answered 304.
struct AppBudgets;

impl axle::delivery::engine::status::BudgetSource for AppBudgets {
    fn budgets(&self) -> Vec<axle::delivery::engine::status::CredentialBudget> {
        use axle::delivery::engine::status::CredentialBudget;
        ["app:installation/191432113", "app:installation/192106203"]
            .into_iter()
            .zip([(40, 12), (0, 0)])
            .map(|(c, (conditional, free_answers))| CredentialBudget {
                credential: c.into(),
                shares: Vec::new(),
                backoff: None,
                setting: None,
                conditional,
                free_answers,
            })
            .collect()
    }
}

#[tokio::test]
async fn budget_names_the_installation_account() {
    let app = app().await;
    install(&app, "191432113", "ReyemTech").await;
    app.state.engine.attach(
        NOW - time::Duration::hours(1),
        "github.com".into(),
        Arc::new(AppBudgets),
    );
    let cookie = app.login().await;
    let page = app.get("/ui/engine/health/panel", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    // The known installation: its account, "App installation <id>" muted beside it.
    let names = select_texts(&page, "th.engine-credential .credential-name");
    assert_eq!(names, ["ReyemTech", "App installation 192106203"]);
    let detail = select_texts(&page, "th.engine-credential .credential-detail");
    assert_eq!(detail, ["App installation 191432113"]);
    // The raw keys stay reachable: in `title` and behind the disclosure.
    assert!(page.body.contains(r#"title="app:installation/191432113""#));
    let full = select_texts(&page, "th.engine-credential details .credential-full");
    assert_eq!(
        full,
        ["app:installation/191432113", "app:installation/192106203"]
    );
    // Free answers (304) per credential, with the hit rate.
    let cells = select_texts(&page, "section[aria-labelledby='engine-budget'] tbody td");
    assert!(
        cells.iter().any(|c| c == "12 of 40 conditional (30%)"),
        "{cells:?}"
    );
    assert!(cells.iter().any(|c| c == "none asked yet"), "{cells:?}");
}

fn chips_have_words(page: &Page) {
    let html = page.html();
    let sel = Selector::parse("span.chip").unwrap();
    for c in html.select(&sel) {
        assert!(
            !c.text().collect::<String>().trim().is_empty(),
            "an empty chip"
        );
    }
}

#[tokio::test]
async fn engine_off_explains_how_to_turn_it_on() {
    let app = app().await;
    let cookie = app.login().await;
    let page = app.get("/ui/engine", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK);
    let text = page.text();
    assert!(text.contains("The delivery engine is off"), "{text}");
    assert!(text.contains("runs whenever a GitHub credential is configured"));
    assert!(text.contains("AXL_GITHUB_TOKEN"));
    assert!(!text.contains("Work queue"));
    // The panel re-reads on the engine hint and every 30 s.
    let html = page.html();
    let sel = Selector::parse("#engine-health").unwrap();
    let panel = html.select(&sel).next().expect("the live panel");
    assert_eq!(
        panel.value().attr("hx-trigger"),
        Some("sse:engine delay:500ms, every 30s")
    );
    assert_eq!(
        panel.value().attr("hx-get"),
        Some("/ui/engine/health/panel?window=24h")
    );
}

#[tokio::test]
async fn engine_off_with_stored_rows_shows_them() {
    let app = app().await;
    observation(
        &app,
        "acme/web",
        NOW - time::Duration::minutes(3),
        None,
        false,
    )
    .await;
    let cookie = app.login().await;
    let text = app.get("/ui/engine", Some(&cookie)).await.text();
    assert!(
        text.contains("Not running. Showing what it stored before."),
        "{text}"
    );
    assert!(text.contains("acme/web"));
    assert!(text.contains("Repos"));
    assert!(!text.contains("Budget"));
}

#[tokio::test]
async fn engine_without_a_credential_says_why() {
    let app = app().await;
    let cookie = app.login().await;
    let text = app.get("/ui/engine", Some(&cookie)).await.text();
    assert!(
        text.contains("Off here: this process has no GitHub credential; no engine pass recorded"),
        "{text}"
    );
    assert!(text.contains("AXL_GITHUB_TOKEN"));
}

#[tokio::test]
async fn health_shows_queue_repos_failures_and_budget() {
    use axle::store::{NewEngineWork, WorkEnd, WorkReason};
    let app = app().await;
    app.state.engine.attach(
        NOW - time::Duration::hours(2),
        "github.com".into(),
        Arc::new(FakeBudget),
    );
    app.state
        .engine
        .note_reconcile(NOW - time::Duration::minutes(3), 4);
    let infra = key("acme/infra", 0);
    app.state
        .store
        .enqueue_engine_work(&NewEngineWork {
            key: &infra,
            reason: WorkReason::Reconcile,
            not_before: NOW - time::Duration::minutes(1),
            now: NOW - time::Duration::minutes(1),
            origin: axle::store::WorkOrigin::Reconcile,
            origin_detail: None,
        })
        .await
        .unwrap();
    let w = app
        .state
        .store
        .claim_engine_work(NOW, time::Duration::minutes(5))
        .await
        .unwrap()
        .unwrap();
    app.state
        .store
        .finish_engine_work(
            w.id,
            w.lease_token.unwrap(),
            WorkEnd::Retry {
                not_before: NOW + time::Duration::minutes(12),
                error_class: "missing_permission",
                error: "<b>pull_requests=read</b> missing",
            },
            NOW,
        )
        .await
        .unwrap();
    for repo in ["acme/api", "acme/infra"] {
        let p = app
            .state
            .store
            .upsert_project(&format!("github.com/{repo}"), repo, NOW)
            .await
            .unwrap();
        let mut d = axle::domain::ProjectDelivery::defaults(&p, NOW);
        d.stages = vec![
            axle::domain::DeliveryStage::InPr,
            axle::domain::DeliveryStage::Merged,
        ];
        d.github_enabled = true;
        app.state
            .store
            .set_project_delivery(&d, None, None)
            .await
            .unwrap();
    }
    observation(
        &app,
        "acme/api",
        NOW - time::Duration::minutes(3),
        None,
        true,
    )
    .await;
    observation(
        &app,
        "acme/infra",
        NOW - time::Duration::minutes(15),
        Some("missing_permission"),
        false,
    )
    .await;
    let cookie = app.login().await;
    let page = app.get("/ui/engine", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let text = page.text();
    for want in [
        "acts for every applicable delivery rule",
        "this server",
        "Work queue",
        "retrying",
        "in 12m",
        "missing_permission",
        "acme/api",
        "truncated",
        "rotating",
        "Failures",
        "1 of 2 observes failed",
        "Budget",
        "env:AXL_GITHUB_TOKEN",
        "200 (20% of 1000)",
        "162",
        "in 41m",
        "2h ago",
        "on this server",
    ] {
        assert!(text.contains(want), "missing {want:?} in {text}");
    }
    // Relative times are `<time>`s with an RFC 3339 `datetime` the browser can count from.
    assert!(
        page.body.contains(r#"<time datetime="2026-11-27T08:57:00Z" title="2026-11-27T08:57:00Z">3m ago</time> (4 repos)"#),
        "{}",
        page.body
    );
    assert!(
        text.contains("<b>pull_requests=read</b>"),
        "escaped, shown as text"
    );
    assert!(!page.body.contains("<b>pull_requests"));
    assert!(!page.body.contains("ghp_"), "never token text");
    chips_have_words(&page);
}

#[tokio::test]
async fn health_shows_recent_queue_removals_grouped_by_reason() {
    let app = app().await;
    seed_dequeue(
        &app,
        7,
        Some("FAILED_CHECKS"),
        NOW - time::Duration::hours(2),
    )
    .await;
    seed_dequeue(
        &app,
        8,
        Some("FAILED_CHECKS"),
        NOW - time::Duration::hours(3),
    )
    .await;
    seed_dequeue(
        &app,
        9,
        Some("MERGE_CONFLICT"),
        NOW - time::Duration::hours(4),
    )
    .await;
    seed_dequeue(
        &app,
        10,
        Some("FAILED_CHECKS"),
        NOW - time::Duration::hours(25),
    )
    .await;

    let cookie = app.login().await;
    let page = app.get("/ui/engine/health/panel", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.text().contains("3 in the last 24 hours"));
    assert_eq!(
        select_texts(
            &page,
            "section[aria-labelledby='engine-queue-removals'] tbody th[scope='row']"
        ),
        ["failed checks", "merge conflict"]
    );
    assert_eq!(
        select_texts(
            &page,
            "section[aria-labelledby='engine-queue-removals'] tbody td.num"
        ),
        ["2", "1"]
    );
}

#[tokio::test]
async fn window_filters_failures_and_rejects_bad_values() {
    let app = app().await;
    observation(
        &app,
        "acme/web",
        NOW - time::Duration::hours(2),
        Some("missing_permission"),
        false,
    )
    .await;
    let cookie = app.login().await;
    let text = app.get("/ui/engine?window=1h", Some(&cookie)).await.text();
    assert!(
        text.contains("No failures in the last hour (0 observes)"),
        "{text}"
    );
    let page = app.get("/ui/engine?window=24h", Some(&cookie)).await;
    assert!(page.text().contains("missing_permission"));
    assert_eq!(
        select_texts(
            &page,
            "nav[aria-label='Failure window'] a[aria-current='page']"
        ),
        ["Last 24 hours"]
    );
    assert_eq!(
        app.get("/ui/engine?window=5m", Some(&cookie)).await.status,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        app.get("/ui/engine/health/panel?window=5m", Some(&cookie))
            .await
            .status,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn health_panel_fragment_renders_without_the_page_shell() {
    let app = app().await;
    assert_eq!(
        app.get("/ui/engine/health/panel", None).await.status,
        StatusCode::SEE_OTHER
    );
    let cookie = app.login().await;
    let page = app.get("/ui/engine/health/panel", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.text().contains("Engine"));
    assert!(!page.body.contains("<nav class=\"tabs\""));
    assert!(!page.body.contains("<html"));
}

#[tokio::test]
async fn a_failed_read_degrades_only_its_section() {
    let (app, store) = app_pausing().await;
    observation(
        &app,
        "acme/web",
        NOW - time::Duration::minutes(3),
        None,
        false,
    )
    .await;
    store.fail_once("list_engine_work");
    let cookie = app.login().await;
    let page = app.get("/ui/engine", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK);
    let text = page.text();
    assert!(text.contains("Work queue unavailable"), "{text}");
    assert!(text.contains("acme/web"), "the repos still show");
    assert!(text.contains("Failures"));
}

#[tokio::test]
async fn engine_activity_is_an_engine_frame() {
    let app = app().await;
    let e = axle::events::Event::EngineActivity {
        enqueued: 1,
        finished: 1,
        failed: 0,
    };
    let frames = axle::ui::views::live_frames(&app.state, &e).await;
    assert_eq!(
        frames.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
        ["engine"]
    );
}

#[tokio::test]
async fn engine_page_lists_rule_owners() {
    let app = app().await;
    let cookie = app.login().await;
    // Only on the Health tab, under the tab strip: the other tabs start with their content.
    for other in ["/ui/engine/activity"] {
        let page = app.get(other, Some(&cookie)).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        assert!(!page.body.contains("engine-owners"), "{other}");
    }
    let page = app.get("/ui/engine", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let tabs_at = page
        .body
        .find("aria-label=\"Engine views\"")
        .expect("tab strip");
    let owners_at = page.body.find("engine-owners").expect("owners");
    assert!(tabs_at < owners_at, "the owners come after the tab strip");
    let owners = select_texts(&page, "table.engine-owners tbody td:nth-child(2)");
    assert_eq!(
        owners.len(),
        axle::delivery::engine::owners::BUILTIN_RULES.len(),
        "{owners:?}"
    );
    // Label management defaults to shadow; the other built-in rules act on the engine.
    assert_eq!(
        owners.iter().filter(|o| o.contains("Engine acts")).count(),
        axle::delivery::engine::owners::BUILTIN_RULES.len() - 1,
        "{owners:?}"
    );
    assert_eq!(
        owners
            .iter()
            .filter(|o| o.contains("Engine records only"))
            .count(),
        1,
        "{owners:?}"
    );
    // A project with its own value is listed with it.
    let p = app
        .state
        .store
        .upsert_project(
            "github.com/acme/web",
            "web",
            time::OffsetDateTime::now_utc(),
        )
        .await
        .unwrap();
    axle::service::settings::set(
        &*app.state.store,
        time::OffsetDateTime::now_utc(),
        axle::settings::SettingScope::User,
        "delivery.engine_rules",
        &serde_json::json!({"ci_note": "poller"}),
    )
    .await
    .unwrap();
    axle::service::settings::set(
        &*app.state.store,
        time::OffsetDateTime::now_utc(),
        axle::settings::SettingScope::Project(p.id),
        "delivery.engine_rules",
        &serde_json::json!({"review_round": "engine"}),
    )
    .await
    .unwrap();
    let page = app.get("/ui/engine", Some(&cookie)).await;
    let ci = select_texts(&page, "tr[data-rule='ci_note'] td:nth-child(2)");
    assert_eq!(ci, ["engine Engine acts"]);
    let text = page.text();
    assert!(text.contains("the setting `poller` is ignored"), "{text}");
    assert!(text.contains("review_round=engine"), "{text}");
}

#[tokio::test]
async fn engine_registry_lists_builtins_with_descriptions_settings_and_state() {
    let app = app().await;
    let cookie = app.login().await;
    let page = app.get("/ui/engine/registry", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("Registry"));
    assert!(page.body.contains("CI note (built-in)"));
    let ci = page.body.find("ci_note").expect("CI note row");
    let auto_merge = page.body.find("auto_merge").expect("auto-merge row");
    assert!(
        ci < auto_merge,
        "built-ins retain engine registration order"
    );
    assert!(page.body[ci..].contains("Reports failed or pending CI checks"));
    assert!(page.body.contains("Project configuration"));
    assert!(page.body.contains("review threads"));
    assert!(page.body.contains("Project delivery stages"));
    assert!(page.body.contains("delivery.auto_merge"));
    assert!(page.body[ci..].contains("Engine acts"));
}

#[tokio::test]
async fn engine_registry_shows_third_party_registries_under_the_builtins() {
    let app = app().await;
    let cookie = app.login().await;
    let page = app.get("/ui/engine/registry", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let builtins = page.body.find("Built-in rules").expect("built-in section");
    let third = page
        .body
        .find("Third-party registries")
        .expect("third-party section");
    assert!(
        builtins < third,
        "third-party registries follow the built-ins"
    );
    assert_eq!(
        select_texts(&page, "form[action='/ui/engine/registry/add'] button"),
        ["Add registry"]
    );
    assert!(page.body.contains("No registry actions recorded."));
}

#[tokio::test]
async fn health_says_the_engine_acts_for_every_applicable_rule() {
    let app = app().await;
    app.state.engine.attach(
        NOW - time::Duration::hours(2),
        "github.com".into(),
        Arc::new(FakeBudget),
    );
    let cookie = app.login().await;
    let status = |page: &Page| select_texts(page, "dl.engine-status div:first-child dd");
    // Started two hours ago and never reconciled since: stale, even in this process.
    let line = status(&app.get("/ui/engine", Some(&cookie)).await).join(" ");
    assert!(
        line.starts_with("stale No engine pass since 2h ago"),
        "{line}"
    );
    app.state
        .engine
        .note_reconcile(NOW - time::Duration::minutes(1), 2);
    let page = app.get("/ui/engine", Some(&cookie)).await;
    let line = status(&page).join(" ");
    assert!(line.starts_with("Running on "), "{line}");
    assert!(
        line.contains("· acts for every applicable delivery rule (this page: "),
        "{line}"
    );
}

#[tokio::test]
async fn health_reports_a_worker_engine_on_a_server_without_one() {
    // A credential, but no engine in this process (a web pod or a non-leader replica).
    let app = app_with(|c| {
        c.github.token = Some(axle::delivery::github::credentials::SecretToken::new(
            "ghp_READ".into(),
        ))
    })
    .await;
    let cookie = app.login().await;
    let status = |page: &Page| select_texts(page, "dl.engine-status div:first-child dd").join(" ");
    let line = status(&app.get("/ui/engine", Some(&cookie)).await);
    assert!(line.starts_with("No engine pass recorded yet"), "{line}");
    assert!(!line.contains("not started in this process"), "{line}");
    // The worker's engine stored a pass a minute ago.
    let pass = |at| axle::store::EnginePass {
        at,
        host: "axl-worker-0".into(),
        role: "worker".into(),
    };
    app.state
        .store
        .record_engine_pass(&pass(NOW - time::Duration::minutes(1)))
        .await
        .unwrap();
    let line = status(&app.get("/ui/engine", Some(&cookie)).await);
    assert!(
        line.starts_with("Running on axl-worker-0 (worker), last pass 1m ago"),
        "{line}"
    );
    assert!(line.contains("(this page: all process)"), "{line}");
    // A day old: stale, said in words.
    app.state
        .store
        .record_engine_pass(&pass(NOW - time::Duration::days(1)))
        .await
        .unwrap();
    let line = status(&app.get("/ui/engine", Some(&cookie)).await);
    assert!(
        line.starts_with("stale No engine pass since 1d ago (expected every "),
        "{line}"
    );
    assert!(line.contains("last on axl-worker-0 (worker)"), "{line}");
}

/// A project, with its delivery stages set when `stages` is `Some`.
async fn staged_project(
    app: &App,
    key: &str,
    name: &str,
    stages: Option<&[axle::domain::DeliveryStage]>,
) -> axle::domain::Project {
    let project = app
        .state
        .store
        .upsert_project(key, name, NOW)
        .await
        .unwrap();
    if let Some(stages) = stages {
        axle::service::delivery::DeliveryService::new(
            app.state.store.clone(),
            app.state.clock.clone(),
        )
        .set_stages(&project, stages.to_vec())
        .await
        .unwrap();
    }
    project
}

/// The stage rule groups' summaries, one per closed `<details>`.
fn stage_groups(page: &Page) -> Vec<String> {
    select_texts(page, ".engine-stage-rules details:not([open]) > summary")
}

#[tokio::test]
async fn engine_page_lists_stage_rules_not_used_by_each_project() {
    use axle::domain::DeliveryStage::{InPr, Merged};
    let app = app().await;
    staged_project(&app, "github.com/acme/web", "web", Some(&[InPr, Merged])).await;

    let cookie = app.login().await;
    let page = app.get("/ui/engine", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(
        stage_groups(&page),
        ["Released, Deployed: not used by 1 project. Stages end at Merged."]
    );
    assert_eq!(
        select_texts(&page, ".engine-stage-rules details li"),
        ["web"]
    );
    assert_eq!(
        select_texts(&page, ".engine-stage-rules .section-head .section-title"),
        ["Stage rules not used"]
    );
}

/// Projects missing the same stages for the same reason share one closed group, which
/// names the reason once and lists them when opened; in both themes.
#[tokio::test]
async fn engine_stage_rules_group_projects_by_missing_stages_and_reason() {
    use axle::domain::DeliveryStage::{InPr, Merged, Released};
    for theme in ["light", "dark"] {
        let app = themed_app(theme).await;
        staged_project(&app, "github.com/acme/web", "web", Some(&[InPr, Merged])).await;
        staged_project(&app, "github.com/acme/api", "api", Some(&[InPr, Merged])).await;
        staged_project(&app, "github.com/acme/lib", "lib", None).await;
        staged_project(
            &app,
            "github.com/acme/cli",
            "cli",
            Some(&[InPr, Merged, Released]),
        )
        .await;
        let cookie = app.login().await;
        let page = app.get("/ui/engine", Some(&cookie)).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        assert_theme(&page, theme);
        assert_eq!(
            stage_groups(&page),
            [
                "Deployed: not used by 1 project. Stages end at Released.",
                "Released, Deployed: not used by 1 project. No delivery stages are configured.",
                "Released, Deployed: not used by 2 projects. Stages end at Merged.",
            ],
            "{theme}"
        );
        let lists = select_texts(&page, ".engine-stage-rules details ul");
        assert_eq!(lists, ["cli", "lib", "apiweb"], "{theme}");
        // The project filter is the shared picker, with every project on offer.
        let sel = Selector::parse(
            ".engine-stage-rules select[name='stage_project'][data-component='project-picker']",
        )
        .unwrap();
        assert!(page.html().select(&sel).next().is_some(), "{theme}");
        assert!(
            select_texts(&page, ".engine-stage-hidden").is_empty(),
            "{theme}"
        );
    }
}

/// `?stage_project=` keeps only that project's group; an unknown project is a 404.
#[tokio::test]
async fn engine_stage_rules_filter_by_project() {
    use axle::domain::DeliveryStage::{InPr, Merged};
    let app = app().await;
    let web = staged_project(&app, "github.com/acme/web", "web", Some(&[InPr, Merged])).await;
    staged_project(&app, "github.com/acme/api", "api", Some(&[InPr, Merged])).await;
    staged_project(&app, "github.com/acme/lib", "lib", None).await;
    let cookie = app.login().await;

    let page = app
        .get(
            &format!("/ui/engine?stage_project={}", web.id),
            Some(&cookie),
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(
        stage_groups(&page),
        ["Released, Deployed: not used by 1 project. Stages end at Merged."]
    );
    assert_eq!(
        select_texts(&page, ".engine-stage-rules details li"),
        ["web"]
    );
    let sel = Selector::parse(&format!(
        "select[name='stage_project'] option[value='{}'][selected]",
        web.id
    ))
    .unwrap();
    assert!(page.html().select(&sel).next().is_some());
    // Changing the window, or the live refresh, keeps the filter.
    let keep = format!("stage_project={}", web.id);
    let sel = Selector::parse(".engine-windows a").unwrap();
    let html = page.html();
    let links: Vec<_> = html
        .select(&sel)
        .filter_map(|a| a.value().attr("href"))
        .collect();
    assert!(!links.is_empty());
    assert!(links.iter().all(|h| h.ends_with(&keep)), "{links:?}");
    let sel = Selector::parse("#engine-health").unwrap();
    let refresh = html.select(&sel).next().unwrap().value().attr("hx-get");
    assert!(refresh.is_some_and(|h| h.ends_with(&keep)), "{refresh:?}");

    // The key works too; a project using every stage says so.
    staged_project(
        &app,
        "github.com/acme/ops",
        "ops",
        Some(&axle::domain::DeliveryStage::ALL),
    )
    .await;
    let page = app
        .get(
            "/ui/engine?stage_project=github.com/acme/ops",
            Some(&cookie),
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(stage_groups(&page).is_empty());
    assert!(
        page.text()
            .contains("Every stage rule runs for this project.")
    );

    let bad = app
        .get("/ui/engine?stage_project=nope", Some(&cookie))
        .await;
    assert_eq!(bad.status, StatusCode::NOT_FOUND);
}

/// Hidden projects are left out of the groups and their counts, and counted on their own.
#[tokio::test]
async fn engine_stage_rules_leave_out_hidden_projects() {
    use axle::domain::DeliveryStage::{InPr, Merged};
    let app = app().await;
    staged_project(&app, "github.com/acme/web", "web", Some(&[InPr, Merged])).await;
    for (key, name) in [
        ("github.com/acme/old", "old"),
        ("github.com/acme/gone", "gone"),
    ] {
        let p = staged_project(&app, key, name, Some(&[InPr, Merged])).await;
        app.state
            .store
            .set_project_hidden(p.id, true, NOW)
            .await
            .unwrap();
    }
    let cookie = app.login().await;
    let page = app.get("/ui/engine", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(
        stage_groups(&page),
        ["Released, Deployed: not used by 1 project. Stages end at Merged."]
    );
    assert_eq!(
        select_texts(&page, ".engine-stage-rules details li"),
        ["web"]
    );
    assert_eq!(
        select_texts(&page, ".engine-stage-hidden"),
        ["2 hidden projects not shown"]
    );
    let options = select_texts(&page, "select[name='stage_project'] option");
    assert!(!options.iter().any(|o| o.contains("old")), "{options:?}");
}

#[tokio::test]
async fn health_names_the_github_app_settings_once_checked() {
    let app = app().await;
    let cookie = app.login().await;
    let page = app.get("/ui/engine/health/panel", Some(&cookie)).await;
    assert!(
        !page.text().contains("App settings"),
        "no line before a check"
    );
    let mut report = axle::service::github_app_sync::AppSyncReport {
        app_id: "4242".into(),
        slug: "axle-acme".into(),
        permissions_url: "https://github.com/settings/apps/axle-acme/permissions".into(),
        diff: Default::default(),
        pushed: Vec::new(),
        webhook_url: None,
        installations: Vec::new(),
    };
    report.diff.events = vec!["merge_group".into()];
    app.state.app_drift.record(&report, NOW);
    let text = app
        .get("/ui/engine/health/panel", Some(&cookie))
        .await
        .text();
    assert!(text.contains("App settings"), "{text}");
    assert!(text.contains("1 missing"), "{text}");
    // The same checklist as the Needs you card: where to act, in GitHub's words.
    let page = app.get("/ui/engine/health/panel", Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, ".app-checklist li"),
        ["Subscribe to events › Merge group"]
    );
    assert_eq!(
        select_texts(&page, ".app-checklist-head"),
        ["On the App's Permissions & events page"]
    );
    report.diff.events.clear();
    app.state.app_drift.record(&report, NOW);
    let text = app
        .get("/ui/engine/health/panel", Some(&cookie))
        .await
        .text();
    assert!(text.contains("in sync"), "{text}");
}

/// One credential's budget at a percent from `source`.
struct SetBudget(axle::delivery::engine::budget::EffectivePercent);

impl axle::delivery::engine::status::BudgetSource for SetBudget {
    fn budgets(&self) -> Vec<axle::delivery::engine::status::CredentialBudget> {
        use axle::delivery::engine::status::{CredentialBudget, ShareView};
        vec![CredentialBudget {
            credential: "env:AXL_GITHUB_TOKEN".into(),
            shares: vec![ShareView {
                api: "rest",
                percent: self.0.percent,
                window_reset: Some(NOW + time::Duration::minutes(20)),
                window_start: Some(5000),
                share: Some(5000 * u32::from(self.0.percent) / 100),
                spent: 0,
                spent_background: 30,
                reserved: 0,
            }],
            backoff: None,
            setting: Some(self.0.clone()),
            conditional: 0,
            free_answers: 0,
        }]
    }
}

/// The Budget table says where each credential's percent comes from and links to the
/// setting; a repo capped by the share links to it too.
#[tokio::test]
async fn budget_shows_the_share_setting_and_capped_repos_link_to_it() {
    use axle::delivery::engine::budget::{EffectivePercent, PercentSource};
    let app = app().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let id = infra.agent.project_id.unwrap();
    let cookie = app.login().await;
    let href = "/ui/settings?scope=user#setting-delivery.github_budget_percent";
    for (source, text, link) in [
        (
            PercentSource::Default,
            "built-in default, 60%",
            href.to_string(),
        ),
        (
            PercentSource::Workspace,
            "your defaults (workspace), 60%",
            href.to_string(),
        ),
        (
            PercentSource::Project {
                id,
                repo: "acme/web".into(),
            },
            "project acme/web, 60%",
            format!("/ui/settings?scope={id}#setting-delivery.github_budget_percent"),
        ),
    ] {
        app.state.engine.attach(
            NOW - time::Duration::hours(1),
            "github.com".into(),
            Arc::new(SetBudget(EffectivePercent {
                percent: 60,
                source,
            })),
        );
        let page = app.get("/ui/engine/health/panel", Some(&cookie)).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        assert_eq!(select_texts(&page, "td.engine-budget-source a"), [text]);
        assert_eq!(page.attrs("td.engine-budget-source a", "href"), [link]);
        assert!(
            page.text().contains("3000 (60% of 5000)"),
            "{}",
            page.text()
        );
    }
    for repo in ["acme/web", "acme/api"] {
        let p = app
            .state
            .store
            .upsert_project(&format!("github.com/{repo}"), repo, NOW)
            .await
            .unwrap();
        let mut d = axle::domain::ProjectDelivery::defaults(&p, NOW);
        d.stages = vec![axle::domain::DeliveryStage::InPr];
        d.github_enabled = true;
        app.state
            .store
            .set_project_delivery(&d, None, None)
            .await
            .unwrap();
    }
    observation(
        &app,
        "acme/web",
        NOW - time::Duration::minutes(2),
        Some("budget_capped"),
        false,
    )
    .await;
    observation(
        &app,
        "acme/api",
        NOW - time::Duration::minutes(2),
        Some("missing_permission"),
        false,
    )
    .await;
    let page = app.get("/ui/engine/health/panel", Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, "a.engine-budget-setting"),
        ["See the GitHub budget share that applies"],
        "only the capped repo links to the share"
    );
    // To the Budget table, whose "Percent set by" links the setting that caps it.
    assert_eq!(
        page.attrs("a.engine-budget-setting", "href"),
        ["#engine-budget"]
    );
}

/// An app whose owner chose `theme` (`light` or `dark`).
async fn themed_app(theme: &str) -> App {
    let app = app().await;
    app.state
        .store
        .put_setting(
            axle::settings::SettingScope::User,
            "ui.theme",
            Some(&serde_json::json!(theme)),
            "human",
            axle::clock::Clock::now(&*app.clock),
        )
        .await
        .unwrap();
    app
}

fn assert_theme(page: &Page, theme: &str) {
    let html = page.html();
    let sel = Selector::parse(&format!("html[data-theme='{theme}']")).unwrap();
    assert!(html.select(&sel).next().is_some(), "{theme}");
}

/// Each Activity row names where its data came from (the origin, its detail and the read
/// paths, as text chips), in both themes, and the Source filter narrows by any of them.
#[tokio::test]
async fn engine_activity_shows_and_filters_the_source() {
    use axle::store::{ReadPath, Source, WorkOrigin};
    for theme in ["light", "dark"] {
        let app = themed_app(theme).await;
        let cookie = app.login().await;
        let hook = Source {
            origin: WorkOrigin::Webhook,
            detail: Some("pull_request delivery 72d3".into()),
            reads: vec![ReadPath::Graphql, ReadPath::Rest],
        };
        let reconcile = Source {
            origin: WorkOrigin::Reconcile,
            detail: None,
            reads: vec![ReadPath::Graphql],
        };
        let detail = serde_json::json!({});
        for (number, source) in [(7, Some(&hook)), (8, Some(&reconcile)), (9, None)] {
            let k = key("acme/web", number);
            app.state
                .store
                .record_engine_action(&EngineActionWrite {
                    key: &k,
                    head_sha: "aaaaaaaa1",
                    rule: "ci_note",
                    task_id: None,
                    decision: DecisionKind::Skip,
                    action_kind: None,
                    idempotency_key: None,
                    reason: "nothing to note",
                    mode: ActionMode::Shadow,
                    outcome: ActionOutcome::Skipped,
                    error_class: None,
                    credential: None,
                    detail: &detail,
                    source,
                    now: NOW,
                })
                .await
                .unwrap();
        }
        let page = app.get("/ui/engine/activity", Some(&cookie)).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        assert_theme(&page, theme);
        let mut cells: Vec<String> = select_texts(&page, "td.engine-source-cell")
            .iter()
            .map(|c| c.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect();
        cells.sort();
        assert_eq!(
            cells,
            [
                "not recorded",
                "reconcile graphql",
                "webhook pull_request delivery 72d3 graphql rest",
            ]
        );
        chips_have_words(&page);
        for (word, shown, hidden) in [
            ("webhook", "acme/web#7", "acme/web#8"),
            ("reconcile", "acme/web#8", "acme/web#7"),
            ("rest", "acme/web#7", "acme/web#8"),
        ] {
            let page = app
                .get(&format!("/ui/engine/activity?source={word}"), Some(&cookie))
                .await;
            let text = page.text();
            assert!(text.contains(shown), "{word}: missing {shown}");
            assert!(!text.contains(hidden), "{word}: shows {hidden}");
            assert!(
                !text.contains("acme/web#9"),
                "{word}: shows an unrecorded row"
            );
            let sel = Selector::parse(&format!(
                "select[name='source'] option[value='{word}'][selected]"
            ))
            .unwrap();
            assert!(page.html().select(&sel).next().is_some(), "{word} selected");
        }
        let bad = app
            .get("/ui/engine/activity?source=carrier-pigeon", Some(&cookie))
            .await;
        assert_eq!(bad.status, StatusCode::BAD_REQUEST);
    }
}

/// Health splits the budget by class with the reserve left, names each queued item's origin
/// and counts the window's observes by origin, in both themes.
#[tokio::test]
async fn health_shows_origins_and_the_budget_split() {
    use axle::store::{NewEngineWork, WorkOrigin, WorkReason};
    for theme in ["light", "dark"] {
        let app = themed_app(theme).await;
        app.state.engine.attach(
            NOW - time::Duration::hours(2),
            "github.com".into(),
            Arc::new(FakeBudget),
        );
        let web = key("acme/web", 7);
        app.state
            .store
            .enqueue_engine_work(&NewEngineWork {
                key: &web,
                reason: WorkReason::Nudge,
                origin: WorkOrigin::Webhook,
                origin_detail: Some("check_run delivery 9f1"),
                not_before: NOW + time::Duration::minutes(1),
                now: NOW,
            })
            .await
            .unwrap();
        observation(
            &app,
            "acme/api",
            NOW - time::Duration::minutes(3),
            None,
            false,
        )
        .await;
        let cookie = app.login().await;
        let page = app.get("/ui/engine", Some(&cookie)).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        assert_theme(&page, theme);
        let text = page.text();
        for want in [
            "Origin",
            "check_run delivery 9f1",
            "Observes by origin",
            "Spent by class",
            // 37 spent, 30 of it background; background stops at 150 of 200.
            "7 webhook, rule and manual · 30 reconcile and secondary (stops at 150)",
            "Reserve left",
        ] {
            assert!(text.contains(want), "{theme}: missing {want:?}");
        }
        let origins = select_texts(
            &page,
            "section[aria-labelledby='engine-queue'] td.engine-source-cell .chip",
        );
        assert!(origins.iter().any(|o| o == "webhook"), "{origins:?}");
        // The observation's source on the repo row, and the origin count.
        let repo = select_texts(&page, "td .engine-source .chip");
        assert!(repo.iter().any(|o| o == "reconcile"), "{repo:?}");
        let rows = select_texts(&page, "section[aria-labelledby='engine-origins'] tbody tr");
        assert_eq!(rows, ["reconcile1"]);
        // 200 − max(37 + 1, 150): what only webhook, rule and manual work may still spend.
        let cells = select_texts(&page, "section[aria-labelledby='engine-budget'] tbody td");
        assert!(cells.iter().any(|c| c == "50"), "{cells:?}");
        chips_have_words(&page);
    }
}

#[tokio::test]
async fn health_shows_webhook_patch_drift_by_field_and_event() {
    let app = app().await;
    let day = axle::store::webhook_day(NOW);
    app.state
        .store
        .record_patch_drift(&[
            axle::store::PatchDriftWrite {
                day,
                field: "state",
                event: "pull_request",
                patched: 3,
                confirmed: 2,
                corrected: 1,
            },
            // Older than the 7 days shown.
            axle::store::PatchDriftWrite {
                day: day - time::Duration::days(8),
                field: "head",
                event: "pull_request",
                patched: 9,
                confirmed: 0,
                corrected: 0,
            },
        ])
        .await
        .unwrap();
    let cookie = app.login().await;
    let page = app.get("/ui/engine/health/panel", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let sel = "section[aria-labelledby='engine-patch-drift'] tbody";
    assert_eq!(
        select_texts(&page, &format!("{sel} th[scope='row']")),
        ["state"]
    );
    assert_eq!(
        select_texts(&page, &format!("{sel} td.num")),
        ["3", "2", "1"]
    );
}

/// The Health tab's auto-merge follow-up guard: one row per project with auto-merge and the
/// guard on, with its rate, threshold, sample and state; none says so.
#[tokio::test]
async fn engine_health_shows_the_auto_merge_guard() {
    use axle::clock::Clock;
    use axle::settings::SettingScope;
    use serde_json::json;
    let app = app().await;
    let cookie = app.login().await;
    let page = app.get("/ui/engine", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(
        page.text()
            .contains("No project runs auto-merge with the guard on."),
        "{}",
        page.body
    );
    let alice = app.agent(INFRA, "mac", "codex").await;
    let project = alice.project.as_ref().unwrap().id;
    let now = app.clock.now();
    for (key, value) in [
        ("delivery.auto_merge", json!("on")),
        ("delivery.auto_merge_guard", json!("pause")),
        ("delivery.auto_merge_guard_rate", json!(150)),
    ] {
        app.state
            .store
            .put_setting(
                SettingScope::Project(project),
                key,
                Some(&value),
                "human",
                now,
            )
            .await
            .unwrap();
    }
    let page = app.get("/ui/engine", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let row = select_texts(&page, &format!("tr[data-guard-project=\"{project}\"] td"));
    assert_eq!(
        row,
        [
            alice.project.as_ref().unwrap().display_name.clone(),
            "pause".to_string(),
            "no merges".to_string(),
            "above 150 per 1,000, at least 20 merges".to_string(),
            "Not judged: 0 of the 20 merges it needs".to_string(),
        ]
    );
    assert!(
        page.text().contains("Pause auto-merge is off"),
        "{}",
        page.body
    );
}

#[tokio::test]
async fn engine_activity_lists_dependency_notices() {
    use axle::domain::{Actor, DeliveryStage, LinkKind};
    use axle::store::{StageMove, UnblockRule};
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let lib = app.task(&infra, "Publish the library", None).await;
    let app_task = app.task(&infra, "Use the library", None).await;
    app.state
        .tasks
        .relate(
            Caller::Human,
            app_task.id,
            &[(lib.id, LinkKind::Relates)],
            &[],
        )
        .await
        .unwrap();
    let url = "https://github.com/acme/lib/releases/tag/v2.0.0";
    let now = app.state.clock.now();
    let released = |task| StageMove {
        task,
        to: DeliveryStage::Released,
        implied: vec![DeliveryStage::InPr, DeliveryStage::Merged],
        signal_id: None,
        detail: None,
        actor: Actor::Human,
        token: None,
        now,
        unblock: Some(UnblockRule {
            live_since: now - time::Duration::seconds(90),
            default_ttl: time::Duration::minutes(15),
        }),
    };
    app.state
        .store
        .advance_stage(&StageMove {
            detail: Some(serde_json::json!({ "version": "v2.0.0", "url": url })),
            ..released(lib.id)
        })
        .await
        .unwrap();

    let page = app.get("/ui/engine/activity", Some(&cookie)).await;
    let rows = select_texts(&page, "table.engine-notices tbody tr");
    assert_eq!(rows.len(), 1, "{rows:?}");
    let row = &rows[0];
    for want in [
        axle::domain::short_id(lib.id).as_str(),
        axle::domain::short_id(app_task.id).as_str(),
        "released",
        "v2.0.0",
        "fyi (no wake)",
    ] {
        assert!(row.contains(want), "missing {want}: {row}");
    }
    assert_eq!(page.attrs("table.engine-notices a[rel]", "href"), [url]);

    // A URL the ledger cut at its cap is shown as text, not linked: it would lead elsewhere.
    let cli = app.task(&infra, "Publish the cli", None).await;
    app.state
        .tasks
        .relate(
            Caller::Human,
            app_task.id,
            &[(cli.id, LinkKind::Relates)],
            &[],
        )
        .await
        .unwrap();
    let long = format!(
        "https://github.com/acme/cli/releases/tag/{}",
        "v".repeat(400)
    );
    app.state
        .store
        .advance_stage(&StageMove {
            detail: Some(serde_json::json!({ "version": "v9", "url": long })),
            ..released(cli.id)
        })
        .await
        .unwrap();
    let page = app.get("/ui/engine/activity", Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, "table.engine-notices tbody tr").len(),
        2
    );
    assert_eq!(page.attrs("table.engine-notices a[rel]", "href"), [url]);

    // `rule=dependents` lists the notices alone; a filter they have no field for hides them.
    let page = app
        .get("/ui/engine/activity?rule=dependents", Some(&cookie))
        .await;
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(
        select_texts(&page, "table.engine-notices tbody tr").len(),
        2
    );
    let page = app
        .get("/ui/engine/activity?repo=acme/web", Some(&cookie))
        .await;
    assert!(select_texts(&page, "table.engine-notices").is_empty());
}

#[tokio::test]
async fn registry_pack_shows_diff_and_requires_gated_confirmation() {
    use axle::store::{ConfigSnapshotWrite, ExtensionRegistryWrite};
    let app = app().await;
    let cookie = app.login().await;
    let p = app
        .agent("github.com/acme/infra", "mac", "claude-code")
        .await
        .agent
        .project_id
        .unwrap();
    let csrf = csrf_for(&app, &cookie).await;
    let (_, cookies) = super::nav::post_cookies(
        &app,
        "/ui/scope",
        &cookie,
        &form(&csrf, &[("project", &p.to_string())]),
        "http://localhost/ui/engine/registry",
    )
    .await;
    let cookie = format!("{cookie}; {}", super::nav::scope_pair(&cookies));
    let id = uuid::Uuid::new_v4();
    let commit = "a".repeat(40);
    app.state
        .store
        .put_extension_registry(&ExtensionRegistryWrite {
            id,
            forge: "github".into(),
            host: "github.com".into(),
            repo: "acme/packs".into(),
            commit_sha: Some(commit.clone()),
            rev: None,
            state: "active".into(),
            now: NOW,
        })
        .await
        .unwrap();
    let entries = axle::service::registry::parse_index(b"version=1\n[[extension]]\nname='acme.review'\nversion='1'\nkind='settings'\nset={'review.max_rounds'=3}").unwrap();
    app.state
        .store
        .put_config_snapshot(&ConfigSnapshotWrite {
            id: uuid::Uuid::new_v4(),
            project_id: None,
            source_id: Some(id),
            commit_sha: commit,
            path: "axle-registry.toml".into(),
            blob_sha: None,
            parsed_json: Some(serde_json::json!({"entries":entries})),
            errors: serde_json::json!([]),
            state: "valid".into(),
            created_at: NOW,
        })
        .await
        .unwrap();
    let reg = id.to_string();
    let project = p.to_string();
    let mut fields = vec![
        ("registry_id", reg.as_str()),
        ("name", "acme.review"),
        ("version", "1"),
        ("checksum", entries[0].checksum.as_str()),
        ("project", project.as_str()),
    ];
    let path = "/ui/engine/registry/approve";
    let post = app
        .post_form(path, Some(&cookie), &form(&csrf, &fields))
        .await;
    assert_eq!(post.status, StatusCode::SEE_OTHER, "{}", post.body);
    let page = app.get("/ui/engine/registry", Some(&cookie)).await;
    assert!(page.body.contains("review.max_rounds"));
    assert!(page.body.contains("Confirm gated changes"));
    let tokens = page.attrs("input[name=pack_review]", "value");
    fields.push(("pack_review", &tokens[0]));
    let denied = app
        .post_form(path, Some(&cookie), &form(&csrf, &fields))
        .await;
    assert!(denied.status.is_client_error(), "{}", denied.body);
    fields.push(("confirm_gated", "true"));
    let accepted = app
        .post_form(path, Some(&cookie), &form(&csrf, &fields))
        .await;
    assert_eq!(accepted.status, StatusCode::SEE_OTHER, "{}", accepted.body);
    assert_eq!(
        axle::service::settings::effective(&*app.state.store, Some(p))
            .await
            .unwrap()
            .review_max_rounds(),
        3
    );
}

/// Seeds a live config snapshot of `project`'s file (the workspace's when `None`) that
/// declares `registries`, as an approved earlier review would have left it.
async fn registry_layer(app: &App, project: Option<uuid::Uuid>, registries: serde_json::Value) {
    config_layer(app, project, registries, serde_json::json!({})).await;
}

async fn config_layer(
    app: &App,
    project: Option<uuid::Uuid>,
    registries: serde_json::Value,
    extensions: serde_json::Value,
) {
    let snapshot = axle::store::ConfigSnapshotWrite {
        id: uuid::Uuid::now_v7(),
        project_id: project,
        source_id: None,
        commit_sha: "seed000000".into(),
        path: if project.is_some() {
            ".axle/config.toml"
        } else {
            "axle.toml"
        }
        .into(),
        blob_sha: None,
        parsed_json: Some(serde_json::json!({
            "settings": {}, "lock": [], "trusted": false,
            "registries": registries, "extensions": extensions,
        })),
        errors: serde_json::json!([]),
        state: "applied".into(),
        created_at: app.state.clock.now(),
    };
    let stored = app
        .state
        .store
        .apply_config_snapshot(&snapshot, None, None, &[], None)
        .await
        .unwrap();
    assert!(stored.is_some());
}

/// The id of the open pending change of `kind`.
async fn open_change(app: &App, kind: &str) -> String {
    let open = app.state.store.open_pending_changes().await.unwrap();
    let found: Vec<_> = open.iter().filter(|c| c.kind == kind).collect();
    assert_eq!(found.len(), 1, "{open:?}");
    found[0].id.to_string()
}

async fn config_text(
    app: &App,
    project: Option<axle::domain::ProjectId>,
    commit: &str,
    text: &str,
) {
    axle::service::config_files::apply(
        &*app.state.store,
        app.state.clock.now(),
        &axle::service::config_files::FetchedFile {
            project,
            commit,
            blob_sha: commit,
            text,
            trusted: false,
            fence: None,
        },
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn a_registry_dropped_by_one_config_layer_stays_while_another_declares_it() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let now = app.state.clock.now();
    let p = app
        .state
        .store
        .upsert_project("github.com/acme/web", "web", now)
        .await
        .unwrap()
        .id;
    let registry = app
        .state
        .store
        .put_extension_registry(&axle::store::ExtensionRegistryWrite {
            id: uuid::Uuid::now_v7(),
            forge: "github".into(),
            host: "github.com".into(),
            repo: "acme/registry".into(),
            commit_sha: Some("0123456789abcdef0123456789abcdef01234567".into()),
            rev: Some("0123456789abcdef0123456789abcdef01234567".into()),
            state: "active".into(),
            now,
        })
        .await
        .unwrap();
    let declared = serde_json::json!([
        {"repo": "acme/registry", "rev": "0123456789abcdef0123456789abcdef01234567"}
    ]);
    registry_layer(&app, None, declared.clone()).await;
    registry_layer(&app, Some(p.as_uuid()), declared).await;
    async fn state_of(app: &App, id: uuid::Uuid) -> String {
        app.state
            .store
            .list_extension_registries()
            .await
            .unwrap()
            .into_iter()
            .find(|r| r.id == id)
            .unwrap()
            .state
    }
    async fn approve(app: &App, cookie: &str, csrf: &str, id: &str) -> Page {
        let body = form(csrf, &[("id", id), ("decision", "approve")]);
        app.post_form("/ui/engine/registry/review-pending", Some(cookie), &body)
            .await
    }

    // The project file drops it; the workspace file still declares it.
    config_text(&app, Some(p), "p2aaaaaaaa", "version = 1\n").await;
    let id = open_change(&app, "registry_subscription").await;
    let page = approve(&app, &cookie, &csrf, &id).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert_eq!(state_of(&app, registry.id).await, "active");
    let audit = app.state.store.extension_audit(10).await.unwrap();
    let kept = audit
        .iter()
        .find(|a| a.action == "registry.dropped_from_config_layer")
        .expect("the dropping layer is recorded");
    assert_eq!(kept.project_id, Some(p.as_uuid()));
    assert!(
        kept.outcome
            .as_deref()
            .unwrap()
            .contains("axle.toml still declares it"),
        "{kept:?}"
    );

    // Now the workspace file drops it too: no layer declares it, so it is removed.
    config_text(&app, None, "w2aaaaaaaa", "version = 1\n").await;
    let id = open_change(&app, "registry_subscription").await;
    let page = approve(&app, &cookie, &csrf, &id).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert_eq!(state_of(&app, registry.id).await, "removed");
}

#[tokio::test]
async fn a_registry_kept_for_a_layer_replaced_since_is_refused() {
    // Two layers drop the same registry at once: each review read the other's old
    // snapshot, so each would keep it for the other. The second to apply must be refused.
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let now = app.state.clock.now();
    let p = app
        .state
        .store
        .upsert_project("github.com/acme/web", "web", now)
        .await
        .unwrap()
        .id;
    let registry = app
        .state
        .store
        .put_extension_registry(&axle::store::ExtensionRegistryWrite {
            id: uuid::Uuid::now_v7(),
            forge: "github".into(),
            host: "github.com".into(),
            repo: "acme/registry".into(),
            commit_sha: Some("0123456789abcdef0123456789abcdef01234567".into()),
            rev: Some("0123456789abcdef0123456789abcdef01234567".into()),
            state: "active".into(),
            now,
        })
        .await
        .unwrap();
    let declared = serde_json::json!([
        {"repo": "acme/registry", "rev": "0123456789abcdef0123456789abcdef01234567"}
    ]);
    registry_layer(&app, None, declared.clone()).await;
    registry_layer(&app, Some(p.as_uuid()), declared).await;
    config_text(&app, Some(p), "p2aaaaaaaa", "version = 1\n").await;
    let project_change = open_change(&app, "registry_subscription").await;
    config_text(&app, None, "w2aaaaaaaa", "version = 1\n").await;
    let open = app.state.store.open_pending_changes().await.unwrap();
    let workspace_change = open
        .iter()
        .find(|c| c.kind == "registry_subscription" && c.id.to_string() != project_change)
        .unwrap()
        .id
        .to_string();
    // The live layers both reviews read before either applied.
    let live = app.state.store.live_config_snapshots().await.unwrap();
    let workspace = live
        .iter()
        .find(|s| s.project_id.is_none())
        .unwrap()
        .clone();
    let project = live
        .iter()
        .find(|s| s.project_id.is_some())
        .unwrap()
        .clone();
    let body = form(&csrf, &[("id", &workspace_change), ("decision", "approve")]);
    let page = app
        .post_form("/ui/engine/registry/review-pending", Some(&cookie), &body)
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);

    // The project review, from its stale view, keeps the registry for the old workspace file.
    let refused = app
        .state
        .store
        .approve_registry_config_change(&axle::store::RegistryConfigReviewWrite {
            pending_id: project_change.parse().unwrap(),
            actor: "owner".into(),
            now,
            snapshot: axle::store::ConfigSnapshotWrite {
                id: uuid::Uuid::now_v7(),
                project_id: project.project_id,
                source_id: None,
                commit_sha: project.commit_sha.clone(),
                path: project.path.clone(),
                blob_sha: None,
                parsed_json: Some(serde_json::json!({"registries": []})),
                errors: serde_json::json!([]),
                state: "applied".into(),
                created_at: app.state.clock.now() + time::Duration::seconds(1),
            },
            replaces: project.id,
            live_layers: vec![workspace.id, project.id],
            reads: vec![],
            removals: vec![],
            audits: vec![],
        })
        .await;
    assert!(refused.is_err(), "{refused:?}");

    // Through the UI it re-reads the live layers: none declares it now, so it is removed.
    let body = form(&csrf, &[("id", &project_change), ("decision", "approve")]);
    let page = app
        .post_form("/ui/engine/registry/review-pending", Some(&cookie), &body)
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    let state = app
        .state
        .store
        .list_extension_registries()
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.id == registry.id)
        .unwrap()
        .state;
    assert_eq!(state, "removed");
}

#[tokio::test]
async fn approving_extension_choices_reviewed_before_a_registry_change_is_refused() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    config_text(
        &app,
        None,
        "w1aaaaaaaa",
        "version = 1\n[extensions]\nenable = [\"lint\"]\n",
    )
    .await;
    let id = open_change(&app, "extension_enable").await;
    // The page's token is one line of hex: a browser rewrites line breaks in a hidden
    // field to CRLF on submit, which would make every honest approval look stale.
    let page = app.get("/ui/engine/registry", Some(&cookie)).await;
    let tokens = page.attrs(
        "form[action='/ui/engine/registry/review-pending'] input[name=reviewed]",
        "value",
    );
    assert_eq!(tokens.len(), 1, "{tokens:?}");
    let token = tokens[0].clone();
    assert!(
        token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit()),
        "{token:?}"
    );
    async fn decide(app: &App, cookie: &str, csrf: &str, id: &str, reviewed: &str) -> Page {
        let body = form(
            csrf,
            &[("id", id), ("reviewed", reviewed), ("decision", "approve")],
        );
        app.post_form("/ui/engine/registry/review-pending", Some(cookie), &body)
            .await
    }
    // A token from before a registry change is refused, and the change stays open.
    let refused = decide(&app, &cookie, &csrf, &id, &"0".repeat(64)).await;
    assert_eq!(
        refused.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        refused.body
    );
    assert!(
        refused
            .body
            .contains("changed since you opened this review")
    );
    // The page's own token passes the guard: what refuses it now is that no project has
    // approved "lint", not the review token.
    let current = decide(&app, &cookie, &csrf, &id, &token).await;
    assert!(
        !current
            .body
            .contains("changed since you opened this review"),
        "{}",
        current.body
    );
    assert!(
        current
            .body
            .contains("no projects to receive the per-project approvals"),
        "{}",
        current.body
    );
    assert_eq!(
        open_change(&app, "extension_enable").await,
        id,
        "still open"
    );
}

#[tokio::test]
async fn config_review_disables_an_extension_its_registry_no_longer_lists() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let now = app.state.clock.now();
    let p = app
        .state
        .store
        .upsert_project("github.com/acme/web", "web", now)
        .await
        .unwrap()
        .id;
    // The registry no longer lists "gone", but the project still has it approved and on.
    let registry = app
        .state
        .store
        .put_extension_registry(&axle::store::ExtensionRegistryWrite {
            id: uuid::Uuid::now_v7(),
            forge: "github".into(),
            host: "github.com".into(),
            repo: "acme/registry".into(),
            commit_sha: None,
            rev: None,
            state: "active".into(),
            now,
        })
        .await
        .unwrap();
    app.state
        .store
        .put_extension_approval(&axle::store::ExtensionApprovalWrite {
            project_id: p.as_uuid(),
            registry_id: registry.id,
            name: "gone".into(),
            version: "1.0.0".into(),
            checksum: "sha256-old".into(),
            permissions: serde_json::json!([]),
            mode: "shadow".into(),
            state: "enabled".into(),
            now,
            clears_pin: true,
        })
        .await
        .unwrap();
    config_layer(
        &app,
        Some(p.as_uuid()),
        serde_json::json!([]),
        serde_json::json!({"enable": ["gone"]}),
    )
    .await;
    config_text(
        &app,
        Some(p),
        "p2aaaaaaaa",
        "version = 1\n[extensions]\ndisable = [\"gone\"]\n",
    )
    .await;
    let id = open_change(&app, "extension_enable").await;
    let page = app.get("/ui/engine/registry", Some(&cookie)).await;
    let token = page.attrs(
        "form[action='/ui/engine/registry/review-pending'] input[name=reviewed]",
        "value",
    )[0]
    .clone();
    let body = form(
        &csrf,
        &[("id", &id), ("reviewed", &token), ("decision", "approve")],
    );
    let done = app
        .post_form("/ui/engine/registry/review-pending", Some(&cookie), &body)
        .await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    let approvals = app
        .state
        .store
        .extension_approvals(p.as_uuid())
        .await
        .unwrap();
    assert_eq!(approvals.len(), 1, "{approvals:?}");
    assert_eq!(approvals[0].state, "disabled");
}

#[tokio::test]
async fn registry_tab_lists_local_rules_with_their_mode_and_open_change() {
    let app = app().await;
    let cookie = app.login().await;
    let p = app
        .agent("github.com/acme/infra", "mac", "claude-code")
        .await
        .agent
        .project_id
        .unwrap();
    let csrf = csrf_for(&app, &cookie).await;
    let (_, cookies) = super::nav::post_cookies(
        &app,
        "/ui/scope",
        &cookie,
        &form(&csrf, &[("project", &p.to_string())]),
        "http://localhost/ui/engine/registry",
    )
    .await;
    let cookie = format!("{cookie}; {}", super::nav::scope_pair(&cookies));
    let file = |live: &str| {
        format!(
            "version = 1\n[extensions]\nenable = [\"local.note\"]\n{live}\n\
             [[extension]]\nname = \"local.note\"\nkind = \"rule\"\n\
             permissions = [\"task.note\"]\nwhen = {{ \"change.files\" = {{ gt = 1 }} }}\n\
             action = {{ kind = \"task.note\", body = \"x\" }}\n"
        )
    };
    async fn approve(app: &App, cookie: &str, csrf: &str) {
        let id = open_change(app, "extension_enable").await;
        let page = app.get("/ui/engine/registry", Some(cookie)).await;
        let token = page.attrs(
            "form[action='/ui/engine/registry/review-pending'] input[name=reviewed]",
            "value",
        )[0]
        .clone();
        let body = form(
            csrf,
            &[("id", &id), ("reviewed", &token), ("decision", "approve")],
        );
        let done = app
            .post_form("/ui/engine/registry/review-pending", Some(cookie), &body)
            .await;
        assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    }
    let rows = |page: &Page| -> Vec<String> {
        let sel = Selector::parse("section[aria-labelledby=registry-local] tbody tr").unwrap();
        page.html()
            .select(&sel)
            .map(|r| r.text().collect::<Vec<_>>().join(" "))
            .collect()
    };
    config_text(&app, Some(p), "l1aaaaaaaa", &file("")).await;
    approve(&app, &cookie, &csrf).await;
    let page = app.get("/ui/engine/registry", Some(&cookie)).await;
    let row = rows(&page).join(" | ");
    assert!(
        row.contains("local.note") && row.contains("shadow"),
        "{row}"
    );

    // The `live` edit is open: the rule is still shadow and links to the change.
    config_text(
        &app,
        Some(p),
        "l2aaaaaaaa",
        &file("live = [\"local.note\"]"),
    )
    .await;
    let id = open_change(&app, "extension_enable").await;
    let page = app.get("/ui/engine/registry", Some(&cookie)).await;
    assert!(rows(&page).join(" | ").contains("shadow"));
    assert_eq!(
        page.attrs("a[href^='#pending-']", "href"),
        vec![format!("#pending-{id}")]
    );
    assert_eq!(
        page.attrs(&format!("article[id='pending-{id}']"), "id")
            .len(),
        1
    );

    // Approved on the Registry tab, it acts.
    approve(&app, &cookie, &csrf).await;
    let page = app.get("/ui/engine/registry", Some(&cookie)).await;
    let row = rows(&page).join(" | ");
    assert!(row.contains("live: acts"), "{row}");
    let rules = axle::service::registry::rules::project_rules(&*app.state.store, p)
        .await
        .unwrap();
    assert_eq!(rules[0]["live"], true);
}

/// A live repo-local rule's pending change shows the rule's text now and after approval, on
/// the Registry tab, Settings and Needs you: what a body edit changes, and which rules a
/// `live` list change adds and removes.
#[tokio::test]
async fn a_live_rule_change_shows_the_rule_text_before_and_after() {
    let app = app().await;
    let cookie = app.login().await;
    let p = app
        .agent("github.com/acme/infra", "mac", "claude-code")
        .await
        .agent
        .project_id
        .unwrap();
    let csrf = csrf_for(&app, &cookie).await;
    let (_, cookies) = super::nav::post_cookies(
        &app,
        "/ui/scope",
        &cookie,
        &form(&csrf, &[("project", &p.to_string())]),
        "http://localhost/ui/engine/registry",
    )
    .await;
    let cookie = format!("{cookie}; {}", super::nav::scope_pair(&cookies));
    let file = |live: &str, gt: u32, body: &str| {
        format!(
            "version = 1\n[extensions]\nenable = [\"local.note\"]\n{live}\n\
             [[extension]]\nname = \"local.note\"\nkind = \"rule\"\n\
             permissions = [\"task.note\"]\nwhen = {{ \"change.files\" = {{ gt = {gt} }} }}\n\
             action = {{ kind = \"task.note\", body = \"{body}\" }}\n"
        )
    };
    let approve = async |app: &App| {
        let id = open_change(app, "extension_enable").await;
        let page = app.get("/ui/engine/registry", Some(&cookie)).await;
        let token = page.attrs(
            "form[action='/ui/engine/registry/review-pending'] input[name=reviewed]",
            "value",
        )[0]
        .clone();
        let body = form(
            &csrf,
            &[("id", &id), ("reviewed", &token), ("decision", "approve")],
        );
        let done = app
            .post_form("/ui/engine/registry/review-pending", Some(&cookie), &body)
            .await;
        assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    };
    // Each surface's rule changes: `name change | Last approved ... | Proposed ...`.
    let shown = async |app: &App, url: &str, scope: &str| -> Vec<String> {
        let page = app.get(url, Some(&cookie)).await;
        page.html()
            .select(&Selector::parse(&format!("{scope} .rule-change")).unwrap())
            .map(|e| {
                let side = |s: &str| {
                    e.select(&Selector::parse(&format!("[data-side='{s}']")).unwrap())
                        .flat_map(|d| d.text())
                        .collect::<Vec<_>>()
                        .join(" ")
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                };
                format!(
                    "{} {} | {} | {}",
                    e.value().attr("data-rule").unwrap(),
                    e.value().attr("data-rule-change").unwrap(),
                    side("Last approved"),
                    side("Proposed"),
                )
            })
            .collect()
    };
    let surfaces = [
        ("/ui/engine/registry".to_string(), "article[id^='pending-']"),
        (format!("/ui/settings?scope={p}"), "#config-files"),
        (
            "/ui/needs".to_string(),
            "#needs-you .need-card[data-need=config-change]",
        ),
    ];

    config_text(&app, Some(p), "r1aaaaaaaa", &file("", 1, "x")).await;
    approve(&app).await;

    // Going live: added, with its text after approval only.
    config_text(
        &app,
        Some(p),
        "r2aaaaaaaa",
        &file("live = [\"local.note\"]", 1, "x"),
    )
    .await;
    let after = "Proposed When { \"change.files\" = { gt = 1 } } \
                 Action { body = \"x\", kind = \"task.note\" } Permissions \"task.note\"";
    for (url, scope) in &surfaces {
        assert_eq!(
            shown(&app, url, scope).await,
            [format!(
                "local.note added | Last approved Not in the live list. | {after}"
            )],
            "{url}"
        );
    }
    approve(&app).await;

    // A body edit: the approved text stays visible beside the edited one.
    config_text(
        &app,
        Some(p),
        "r3aaaaaaaa",
        &file("live = [\"local.note\"]", 2, "<b>y</b>"),
    )
    .await;
    for (url, scope) in &surfaces {
        assert_eq!(
            shown(&app, url, scope).await,
            [format!(
                "local.note changed | {} | Proposed When {{ \"change.files\" = {{ gt = 2 }} }} \
                 Action {{ body = \"<b>y</b>\", kind = \"task.note\" }} Permissions \"task.note\"",
                after.replace("Proposed", "Last approved")
            )],
            "{url}"
        );
    }
    // Escaped, never markup.
    let page = app.get("/ui/engine/registry", Some(&cookie)).await;
    assert!(
        page.body.contains("&#60;b&#62;y&#60;/b&#62;") && !page.body.contains("<b>y"),
        "{}",
        page.body
    );
    // Needs you sends an extension change to the Registry tab to approve it there.
    let page = app.get("/ui/needs", Some(&cookie)).await;
    let id = open_change(&app, "extension_enable").await;
    assert_eq!(
        page.attrs(
            "#needs-you .need-card[data-need=config-change] .need-actions a.button-like",
            "href"
        ),
        [format!("/ui/engine/registry#pending-{id}")]
    );
    approve(&app).await;

    // Leaving live: removed, with the text it acts by now.
    config_text(&app, Some(p), "r4aaaaaaaa", &file("", 2, "<b>y</b>")).await;
    let shown_now = shown(&app, "/ui/engine/registry", "article[id^='pending-']").await;
    assert_eq!(shown_now.len(), 1);
    assert!(
        shown_now[0].starts_with("local.note removed | Last approved When")
            && shown_now[0].contains("gt = 2")
            && shown_now[0].ends_with("| Proposed Not in the live list."),
        "{shown_now:?}"
    );
}

/// An event sink's entry names its event types and the metadata it sends; a stopped sink
/// says why on the Registry tab and shows a Needs you card; a retrying one says so in words.
#[tokio::test]
async fn registry_event_sink_shows_events_status_and_needs_card() {
    use axle::store::{
        ConfigSnapshotWrite, EventSinkClaim, EventSinkSettle, ExtensionApprovalWrite,
        ExtensionRegistryWrite,
    };
    let app = app().await;
    let cookie = app.login().await;
    let p = app
        .agent("github.com/acme/infra", "mac", "claude-code")
        .await
        .agent
        .project_id
        .unwrap();
    let csrf = csrf_for(&app, &cookie).await;
    let (_, cookies) = super::nav::post_cookies(
        &app,
        "/ui/scope",
        &cookie,
        &form(&csrf, &[("project", &p.to_string())]),
        "http://localhost/ui/engine/registry",
    )
    .await;
    let cookie = format!("{cookie}; {}", super::nav::scope_pair(&cookies));
    let id = uuid::Uuid::new_v4();
    let commit = "b".repeat(40);
    let store = &app.state.store;
    store
        .put_extension_registry(&ExtensionRegistryWrite {
            id,
            forge: "github".into(),
            host: "github.com".into(),
            repo: "acme/sinks".into(),
            commit_sha: Some(commit.clone()),
            rev: None,
            state: "active".into(),
            now: NOW,
        })
        .await
        .unwrap();
    let entries = axle::service::registry::parse_index(
        b"version=1\n[[extension]]\nname='acme.hook'\nversion='1'\nkind='event-sink'\n\
          source='https://hooks.acme.dev/axle'\npermissions=['net:hooks.acme.dev']\n\
          events=['task.changed','message.created']",
    )
    .unwrap();
    store
        .put_config_snapshot(&ConfigSnapshotWrite {
            id: uuid::Uuid::new_v4(),
            project_id: None,
            source_id: Some(id),
            commit_sha: commit,
            path: "axle-registry.toml".into(),
            blob_sha: None,
            parsed_json: Some(serde_json::json!({"entries": entries})),
            errors: serde_json::json!([]),
            state: "valid".into(),
            created_at: NOW,
        })
        .await
        .unwrap();
    let approve = |state: &'static str| ExtensionApprovalWrite {
        project_id: p.as_uuid(),
        registry_id: id,
        name: "acme.hook".into(),
        version: "1".into(),
        checksum: entries[0].checksum.clone(),
        permissions: serde_json::json!(["net:hooks.acme.dev"]),
        mode: "live".into(),
        state: state.into(),
        now: NOW,
        clears_pin: true,
    };
    store
        .put_extension_approval(&approve("enabled"))
        .await
        .unwrap();
    let sink = store
        .claim_event_sink(&EventSinkClaim {
            project_id: p.as_uuid(),
            registry_id: id,
            name: "acme.hook".into(),
            start_after: NOW,
            holder: "w".into(),
            until: NOW + time::Duration::minutes(2),
            now: NOW,
        })
        .await
        .unwrap()
        .unwrap();
    store
        .settle_event_sink(&EventSinkSettle {
            project_id: p.as_uuid(),
            registry_id: id,
            name: "acme.hook".into(),
            holder: "w".into(),
            lease_token: sink.lease_token.unwrap(),
            cursor_seq: 0,
            failures: 2,
            next_attempt_at: Some(NOW + time::Duration::minutes(2)),
            last_error: Some("timeout".into()),
            delivered_at: None,
            stop: None,
            audit: None,
            now: NOW,
        })
        .await
        .unwrap();

    let page = app.get("/ui/engine/registry", Some(&cookie)).await;
    assert!(page.body.contains("Task status changes"), "{}", page.body);
    assert!(
        page.body
            .contains("New messages: message id and recipient kind")
    );
    assert!(page.body.contains(
        "This sends task, request and message ids and states for this project to hooks.acme.dev."
    ));
    assert!(
        page.body
            .contains("Retrying after 2 failed deliveries (timeout), next attempt"),
        "{}",
        page.body
    );

    store
        .put_extension_approval(&approve("stopped"))
        .await
        .unwrap();
    let page = app.get("/ui/engine/registry", Some(&cookie)).await;
    assert!(
        page.body
            .contains("Stopped after 10 failed deliveries in a row (last error: timeout)."),
        "{}",
        page.body
    );
    assert!(!page.body.contains("tool list changed"));
    assert!(page.body.contains("Approve again"));

    let needs = app.get("/ui/needs", Some(&cookie)).await;
    let card = "#needs-you .need-card[data-need=sink-stopped]";
    assert_eq!(select_texts(&needs, card).len(), 1, "{}", needs.body);
    assert!(needs.body.contains("Event sink stopped"));
    assert!(needs.body.contains("Open the Registry tab"));

    // The registry lists version 2 and the owner approves it: v1's stopped approval is
    // superseded (the sink row is shared), so no card stays for it.
    let v2 = axle::service::registry::parse_index(
        b"version=1\n[[extension]]\nname='acme.hook'\nversion='2'\nkind='event-sink'\n\
          source='https://hooks.acme.dev/axle'\npermissions=['net:hooks.acme.dev']\n\
          events=['task.changed']",
    )
    .unwrap();
    store
        .put_config_snapshot(&ConfigSnapshotWrite {
            id: uuid::Uuid::new_v4(),
            project_id: None,
            source_id: Some(id),
            commit_sha: "b".repeat(40),
            path: "axle-registry.toml".into(),
            blob_sha: None,
            parsed_json: Some(serde_json::json!({"entries": v2})),
            errors: serde_json::json!([]),
            state: "valid".into(),
            created_at: NOW + time::Duration::minutes(1),
        })
        .await
        .unwrap();
    store
        .put_extension_approval(&ExtensionApprovalWrite {
            version: "2".into(),
            checksum: v2[0].checksum.clone(),
            state: "enabled".into(),
            ..approve("stopped")
        })
        .await
        .unwrap();
    let needs = app.get("/ui/needs", Some(&cookie)).await;
    assert!(select_texts(&needs, card).is_empty(), "{}", needs.body);
}
