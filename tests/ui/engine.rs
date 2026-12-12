//! The Engine page: the Health tab, Activity and Shadow tabs over the engine's decision log,
//! and "What Axle did and why" on the task page.

use super::*;
use axle::store::{
    ActionMode, ActionOutcome, DecisionKind, EngineActionWrite, PrKey, ShadowDiffWrite,
    ShadowVerdict,
};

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
    outcome: ActionOutcome,
    credential: Option<&'a str>,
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
            outcome: ActionOutcome::Skipped,
            credential: None,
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
            mode: ActionMode::Shadow,
            outcome: r.outcome,
            error_class: None,
            credential: r.credential,
            detail: &detail,
            now: r.at,
        })
        .await
        .unwrap();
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
        ("/ui/engine/shadow", "Shadow"),
    ] {
        let page = app.get(path, Some(&cookie)).await;
        assert_eq!(page.status, StatusCode::OK, "{path}");
        assert_eq!(
            select_texts(&page, "nav[aria-label='Engine views'] a"),
            ["Health", "Activity", "Shadow"]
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
    let text = app.get("/ui/engine/shadow", Some(&cookie)).await.text();
    assert!(text.contains("No comparisons yet"));
    for label in [
        "Match",
        "Both acted, differently",
        "Engine only",
        "Old only",
    ] {
        assert!(text.contains(label), "missing {label}");
    }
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
        "app:installation/7",
        "acme/api#9",
        "CI note",
        "Skip",
        "skipped",
    ] {
        assert!(text.contains(want), "missing {want}");
    }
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

async fn diff(app: &App, number: i64, verdict: ShadowVerdict, engine: &str, old: &str) {
    let k = key("acme/web", number);
    app.state
        .store
        .upsert_shadow_diff(&ShadowDiffWrite {
            key: &k,
            head_sha: "aaaaaaaa1",
            rule: "ci_note",
            task_id: None,
            verdict,
            engine_decision: DecisionKind::Action,
            engine_reason: engine,
            old_reason: old,
            engine_kind: None,
            old_kind: None,
            engine_action_id: None,
            now: datetime!(2026-11-27 09:00 UTC),
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn engine_shadow_shows_counts_and_both_reasons() {
    let app = app().await;
    let cookie = app.login().await;
    diff(
        &app,
        7,
        ShadowVerdict::EngineOnly,
        "CI failing on head aaaaaaa: lint",
        "no \"CI failing on PR #7\" note since then",
    )
    .await;
    diff(
        &app,
        8,
        ShadowVerdict::Match,
        "CI failing on head aaaaaaa: test",
        "noted \"CI failing on PR #8\"",
    )
    .await;
    let page = app.get("/ui/engine/shadow", Some(&cookie)).await;
    let text = page.text();
    for want in [
        "acme/web#7",
        "engine only",
        "CI failing on head aaaaaaa: lint",
        "no \"CI failing on PR #7\" note since then",
        "acme/web#8",
        "match",
    ] {
        assert!(text.contains(want), "missing {want}");
    }
    let counters = select_texts(&page, ".counter .value");
    assert_eq!(counters, ["1", "0", "1", "0"]);
    let text = app
        .get("/ui/engine/shadow?verdict=engine_only", Some(&cookie))
        .await
        .text();
    assert!(text.contains("acme/web#7"));
    assert!(!text.contains("acme/web#8"));
    let text = app
        .get("/ui/engine/shadow?verdict=old_only", Some(&cookie))
        .await
        .text();
    assert!(text.contains("No comparisons match this filter"));
}

#[tokio::test]
async fn engine_shadow_says_when_the_engine_decided_and_when_it_compared() {
    // The engine decided at 09:00; the comparison was written again at 09:14. The row says
    // both, not only the last comparison.
    let app = app().await;
    let cookie = app.login().await;
    let k = key("acme/web", 7);
    let detail = serde_json::json!({});
    let act = app
        .state
        .store
        .record_engine_action(&EngineActionWrite {
            key: &k,
            head_sha: "aaaaaaaa1",
            rule: "ci_note",
            task_id: None,
            decision: DecisionKind::Action,
            action_kind: Some("note_ci_failing"),
            idempotency_key: Some("ci_note:acme/web#7@aaaaaaaa1"),
            reason: "CI failing on head aaaaaaa: lint",
            mode: ActionMode::Shadow,
            outcome: ActionOutcome::Pending,
            error_class: None,
            credential: None,
            detail: &detail,
            now: datetime!(2026-11-27 09:00 UTC),
        })
        .await
        .unwrap();
    for (n, action) in [(7, Some(act.id)), (8, None)] {
        app.state
            .store
            .upsert_shadow_diff(&ShadowDiffWrite {
                key: &key("acme/web", n),
                head_sha: "aaaaaaaa1",
                rule: "ci_note",
                task_id: None,
                verdict: ShadowVerdict::EngineOnly,
                engine_decision: DecisionKind::Action,
                engine_reason: "CI failing on head aaaaaaa: lint",
                old_reason: "no note",
                engine_kind: Some("note_ci_failing"),
                old_kind: None,
                engine_action_id: action,
                now: datetime!(2026-11-27 09:14 UTC),
            })
            .await
            .unwrap();
    }
    let diffs = app
        .state
        .store
        .list_shadow_diffs(&axle::store::ShadowDiffFilter::default())
        .await
        .unwrap();
    let decided = |n: i64| diffs.iter().find(|d| d.key.number == n).unwrap().decided_at;
    assert_eq!(decided(7), Some(datetime!(2026-11-27 09:00 UTC)));
    assert_eq!(decided(8), None);
    let page = app.get("/ui/engine/shadow", Some(&cookie)).await;
    assert!(select_texts(&page, "thead th").iter().any(|h| h == "When"));
    let cells = select_texts(&page, "td.engine-when");
    assert_eq!(cells.len(), 2, "{cells:?}");
    let with = cells
        .iter()
        .find(|c| c.contains("decided"))
        .expect("a decided cell");
    assert!(
        with.starts_with("decided ") && with.contains(" · compared "),
        "{with}"
    );
    assert!(
        cells
            .iter()
            .any(|c| c.starts_with("compared ") && !c.contains("decided")),
        "{cells:?}"
    );
}

#[tokio::test]
async fn engine_shadow_shows_mismatch_with_both_kinds() {
    let app = app().await;
    let cookie = app.login().await;
    let k = key("acme/web", 9);
    app.state
        .store
        .upsert_shadow_diff(&ShadowDiffWrite {
            key: &k,
            head_sha: "aaaaaaaa1",
            rule: "review_round",
            task_id: None,
            verdict: ShadowVerdict::Mismatch,
            engine_decision: DecisionKind::Action,
            engine_reason: "request round 2 of 3",
            old_reason: "told the owner a round is needed on head aaaaaaa",
            engine_kind: Some("request_review"),
            old_kind: Some("note_review_wanted"),
            engine_action_id: None,
            now: datetime!(2026-11-27 09:00 UTC),
        })
        .await
        .unwrap();
    let page = app
        .get("/ui/engine/shadow?verdict=mismatch", Some(&cookie))
        .await;
    assert_eq!(page.status, StatusCode::OK);
    let rows = select_texts(&page, ".engine-table:not(.engine-owners) tbody tr");
    assert_eq!(rows.len(), 1, "{rows:?}");
    for want in [
        "both acted, differently",
        "request_review",
        "request round 2 of 3",
        "note_review_wanted",
        "told the owner a round is needed on head aaaaaaa",
    ] {
        assert!(rows[0].contains(want), "missing {want}: {rows:?}");
    }
    assert_eq!(select_texts(&page, ".counter .value"), ["0", "1", "0", "0"]);
}

#[tokio::test]
async fn engine_shadow_rejects_bad_verdict() {
    let app = app().await;
    let cookie = app.login().await;
    assert_eq!(
        app.get("/ui/engine/shadow?verdict=maybe", Some(&cookie))
            .await
            .status,
        StatusCode::BAD_REQUEST
    );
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
                reserved: 1,
            }],
            backoff: None,
        }]
    }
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
    assert!(text.contains("off: no GitHub credential"), "{text}");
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
        "running · acts for every delivery rule",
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
        "3m ago (4 repos)",
        "2h ago",
        "on this server",
    ] {
        assert!(text.contains(want), "missing {want:?} in {text}");
    }
    assert!(
        text.contains("<b>pull_requests=read</b>"),
        "escaped, shown as text"
    );
    assert!(!page.body.contains("<b>pull_requests"));
    assert!(!page.body.contains("ghp_"), "never token text");
    chips_have_words(&page);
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
    for other in ["/ui/engine/activity", "/ui/engine/shadow"] {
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
    // Every built-in rule runs on the engine, in words.
    assert!(
        owners
            .iter()
            .all(|o| o.contains("engine") && o.contains("Engine acts")),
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
async fn health_says_the_engine_acts_for_every_rule() {
    let app = app().await;
    app.state.engine.attach(
        NOW - time::Duration::hours(2),
        "github.com".into(),
        Arc::new(FakeBudget),
    );
    let cookie = app.login().await;
    let status = |page: &Page| select_texts(page, "dl.engine-status div:first-child dd");
    let page = app.get("/ui/engine", Some(&cookie)).await;
    assert_eq!(status(&page), ["running · acts for every delivery rule"]);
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
    assert!(
        text.contains("1 missing (run axl github app sync)"),
        "{text}"
    );
    report.diff.events.clear();
    app.state.app_drift.record(&report, NOW);
    let text = app
        .get("/ui/engine/health/panel", Some(&cookie))
        .await
        .text();
    assert!(text.contains("in sync"), "{text}");
}
