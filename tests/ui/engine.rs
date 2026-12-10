//! The Engine page: Activity and Shadow tabs over the engine's decision log, and "What Axle
//! did and why" on the task page.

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
        ("/ui/engine", "Activity"),
        ("/ui/engine/activity", "Activity"),
        ("/ui/engine/shadow", "Shadow"),
    ] {
        let page = app.get(path, Some(&cookie)).await;
        assert_eq!(page.status, StatusCode::OK, "{path}");
        assert_eq!(
            select_texts(&page, "nav[aria-label='Engine views'] a"),
            ["Activity", "Shadow"]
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
    assert!(text.contains("AXL_ENGINE_SHADOW=true"));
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
    let rows = select_texts(&page, ".engine-table tbody tr");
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
