//! The GitHub delivery source in the UI.

use super::*;
use axle::clock::Clock;
use axle::delivery::github::credentials::SecretToken;
use axle::domain::DeliveryStage::{InPr, Merged};
use axle::domain::{CiState, HealthState, PrState};
use axle::store::{CiWrite, PrSnapshot};

const WEB: &str = "github.com/acme/web";
const PR: &str = "https://github.com/acme/web/pull/12";

async fn with_token() -> App {
    app_with(|c| c.github.token = Some(SecretToken::new("ghp_SECRET123".into()))).await
}

/// An agent in WEB with stages on and a claimed task linked to PR #12.
async fn linked(app: &App) -> (Resolved, Task) {
    let agent = app.agent(WEB, "mac", "claude-code").await;
    let project = app
        .state
        .store
        .get_project(agent.agent.project_id.unwrap())
        .await
        .unwrap()
        .unwrap();
    app.state
        .delivery
        .set_stages(&project, vec![InPr, Merged])
        .await
        .unwrap();
    let task = app.task(&agent, "ship it", None).await;
    app.claim(&agent, task.id).await;
    app.state
        .delivery
        .link_pr(Caller::Agent(&agent), task.id, PR)
        .await
        .unwrap();
    (agent, task)
}

async fn read_by_github(app: &App, task: &Task, title: &str, ci: CiState) {
    let store = &app.state.store;
    store
        .update_pr_snapshot(
            &PrSnapshot {
                repo: "acme/web".into(),
                number: 12,
                state: PrState::Open,
                title: title.into(),
                head_ref: "feat/x".into(),
                head_sha: "aa1".into(),
                base_ref: "main".into(),
                default_branch: Some("main".into()),
                merged_at: None,
                merge_commit_sha: None,
                mergeable: Some("clean".into()),
                opened_at: None,
            },
            app.clock.now(),
        )
        .await
        .unwrap();
    store
        .set_ci(&CiWrite {
            task: task.id,
            repo: "acme/web".into(),
            number: 12,
            head_sha: "aa1".into(),
            state: ci,
            failing: vec![],
            note: None,
            now: app.clock.now(),
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn banner_states() {
    // No stages anywhere: nothing to say.
    let app = with_token().await;
    let cookie = app.login().await;
    let page = app.get("/ui/delivery/banner", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.text().trim().is_empty(), "{}", page.body);

    linked(&app).await;
    let store = &app.state.store;
    let at = datetime!(2026-11-27 10:02 UTC);
    store
        .set_github_health("token", HealthState::Rejected, None, at)
        .await
        .unwrap();
    let page = app.get("/ui/delivery/banner", Some(&cookie)).await;
    assert!(
        page.text()
            .contains("GitHub token rejected since 10:02 — delivery stages are paused."),
        "{}",
        page.body
    );
    assert!(!page.body.contains("SECRET"));
    store
        .set_github_health(
            "token",
            HealthState::RateLimited,
            Some(datetime!(2026-11-27 10:40 UTC)),
            at,
        )
        .await
        .unwrap();
    let page = app.get("/ui/delivery/banner", Some(&cookie)).await;
    assert!(page.text().contains("GitHub rate limited until 10:40"));
    store
        .set_github_health("token", HealthState::Ok, None, at)
        .await
        .unwrap();
    let page = app.get("/ui/delivery/banner", Some(&cookie)).await;
    assert!(page.text().trim().is_empty(), "the banner clears");

    // No token at all, with a project that uses GitHub.
    let bare = app_with(|_| {}).await;
    let cookie = bare.login().await;
    linked(&bare).await;
    let page = bare.get("/ui/delivery/banner", Some(&cookie)).await;
    assert!(
        page.text()
            .contains("GitHub token missing — delivery stages are paused.")
    );
}

#[tokio::test]
async fn project_page_names_the_credential_whose_expiry_it_shows() {
    let app = with_token().await;
    let cookie = app.login().await;
    let (agent, _) = linked(&app).await;
    let store = &app.state.store;
    store
        .set_github_health("token", HealthState::Ok, None, app.clock.now())
        .await
        .unwrap();
    store
        .set_github_token_expiry(Some((
            datetime!(2027-01-10 0:00 UTC),
            "stored read token …abcd",
        )))
        .await
        .unwrap();
    let path = format!("/ui/projects/{}", agent.agent.project_id.unwrap());
    let page = app.get(&path, Some(&cookie)).await;
    assert!(
        page.text()
            .contains("GitHub token (stored read token …abcd) expires 2027-01-10"),
        "{}",
        page.body
    );
}

#[tokio::test]
async fn task_page_review_status_and_chips() {
    let app = with_token().await;
    let cookie = app.login().await;
    let (_, task) = linked(&app).await;
    // Before GitHub has read the PR, no CI word is guessed.
    let path = format!("/ui/tasks/{}", task.id);
    let page = app.get(&path, Some(&cookie)).await;
    assert!(!page.text().contains("Open PR to merge"));
    read_by_github(&app, &task, "<script>alert(1)</script>", CiState::Passing).await;
    let page = app.get(&path, Some(&cookie)).await;
    assert!(page.text().contains("Open PR to merge"), "{}", page.body);
    assert!(
        page.text()
            .contains("CI passing · mergeable · no reviews yet"),
        "{}",
        page.body
    );
    assert!(page.body.contains("Recheck now"));
    let board = app.get("/ui/board", Some(&cookie)).await;
    let sel = Selector::parse("a.chip[data-chip=ci-ok]").unwrap();
    let html = board.html();
    let chip = html.select(&sel).next().expect("CI chip on the card");
    assert_eq!(chip.text().collect::<String>(), "CI passing");
    assert_eq!(
        chip.value().attr("href"),
        Some("https://github.com/acme/web/pull/12/checks")
    );
    assert!(!board.body.contains("<script>alert"));
}

#[tokio::test]
async fn stalled_chip_on_rejected_token() {
    let app = with_token().await;
    let cookie = app.login().await;
    let (_, task) = linked(&app).await;
    read_by_github(&app, &task, "change", CiState::Failing).await;
    app.state
        .store
        .set_github_health("token", HealthState::Rejected, None, app.clock.now())
        .await
        .unwrap();
    let board = app.get("/ui/board", Some(&cookie)).await;
    assert!(
        board.text().contains("stalled · GitHub token rejected"),
        "{}",
        board.body
    );
    assert!(board.text().contains("CI failing"));
}

#[tokio::test]
async fn recheck_requires_csrf_and_nudges() {
    let app = with_token().await;
    let cookie = app.login().await;
    let (_, task) = linked(&app).await;
    let path = format!("/ui/tasks/{}/recheck", task.id);
    let refused = app.post_form(&path, Some(&cookie), "").await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    let csrf = csrf_for(&app, &cookie).await;
    let r = app
        .post_form(&path, Some(&cookie), &format!("csrf={csrf}"))
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let back = format!("/ui/tasks/{}?rechecked=1", task.id);
    assert_eq!(r.location.as_deref(), Some(back.as_str()));
    let page = app.get(&back, Some(&cookie)).await;
    assert!(page.text().contains("Recheck requested"));
    let payload: Option<String> = sqlx::query_scalar(
        "SELECT payload FROM outbox WHERE kind = 'EngineNudge' ORDER BY seq DESC LIMIT 1",
    )
    .fetch_optional(&app.pool)
    .await
    .unwrap();
    let payload: serde_json::Value = serde_json::from_str(
        payload
            .as_deref()
            .expect("recheck persists a nudge for the elected engine"),
    )
    .unwrap();
    assert_eq!(payload["repo"], "acme/web");

    // Without a token there is nothing to nudge.
    let bare = app_with(|_| {}).await;
    let cookie = bare.login().await;
    let (_, task) = linked(&bare).await;
    let csrf = csrf_for(&bare, &cookie).await;
    let r = bare
        .post_form(
            &format!("/ui/tasks/{}/recheck", task.id),
            Some(&cookie),
            &format!("csrf={csrf}"),
        )
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    assert!(r.text().contains("AXL_GITHUB_TOKEN"));
}

/// The text of each element `sel` matches, whitespace folded.
fn texts(page: &Page, sel: &str) -> Vec<String> {
    let sel = Selector::parse(sel).unwrap();
    page.html()
        .select(&sel)
        .map(|e| {
            e.text()
                .collect::<String>()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect()
}

/// Folded page text, for phrases that span elements.
fn flat(page: &Page) -> String {
    page.text().split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Records `rounds` review rounds and `findings` (comment id, severity) on PR #12.
async fn reviewed(
    app: &App,
    task: &Task,
    rounds: i64,
    findings: &[(i64, axle::domain::Severity)],
    settled: Vec<(i64, axle::domain::FindingState)>,
) {
    use axle::store::{NewFinding, ReviewWrite};
    assert!(
        app.state
            .store
            .record_review(&ReviewWrite {
                task: task.id,
                number: 12,
                review_state: axle::domain::ReviewState::Commented,
                comment_cursor: 0,
                review_cursor: 0,
                rounds: Some(rounds),
                next_counted: None,
                recount: None,
                repo: "acme/web".into(),
                codex_commits: vec![],
                codex_clean_commits: vec![],
                findings: findings
                    .iter()
                    .map(|(id, s)| NewFinding {
                        comment_id: *id,
                        severity: *s,
                        author: "codex".into(),
                        title: format!("Finding {id} <b>bold</b>"),
                        path: Some("src/a.rs".into()),
                        line: Some(*id),
                        url: Some(format!("{PR}#discussion_r{id}")),
                    })
                    .collect(),
                settled,
                note: None,
                now: app.clock.now(),
            })
            .await
            .unwrap()
    );
}

async fn set_setting(app: &App, agent: &Resolved, key: &str, value: serde_json::Value) {
    use axle::settings::SettingScope;
    axle::service::settings::set(
        &*app.state.store,
        app.clock.now(),
        SettingScope::Project(agent.agent.project_id.unwrap()),
        key,
        &value,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn task_page_shows_review_rounds_and_findings_by_blocking_severity() {
    use axle::domain::{FindingState, Severity};
    let app = with_token().await;
    let cookie = app.login().await;
    let (agent, task) = linked(&app).await;
    read_by_github(&app, &task, "change", CiState::Passing).await;
    let path = format!("/ui/tasks/{}", task.id);
    let page = app.get(&path, Some(&cookie)).await;
    assert!(
        flat(&page).contains("no reviews yet · 0 of 5 review rounds"),
        "{}",
        page.body
    );
    assert!(
        texts(&page, ".review-findings").is_empty(),
        "no findings yet"
    );

    reviewed(
        &app,
        &task,
        2,
        &[
            (5, Severity::P3),
            (6, Severity::P1),
            (7, Severity::P2),
            (8, Severity::P1),
        ],
        vec![(8, FindingState::Answered)],
    )
    .await;
    let page = app.get(&path, Some(&cookie)).await;
    let text = flat(&page);
    assert!(text.contains("2 of 5 review rounds"), "{}", page.body);
    let blocking = texts(&page, "ul[data-findings=blocking] li");
    assert_eq!(blocking.len(), 2, "{blocking:?}");
    assert!(blocking[0].starts_with("P1 Finding 6"), "{blocking:?}");
    assert!(blocking[1].starts_with("P2 Finding 7"), "{blocking:?}");
    let other = texts(&page, "ul[data-findings=other] li");
    assert_eq!(other.len(), 1);
    assert!(other[0].contains("Finding 5"));
    assert!(other[0].contains("src/a.rs:5"));
    assert!(text.contains("1 more answered in their thread or outdated."));
    assert!(text.contains("Blocking means P2 or more severe"));
    assert!(
        !page.body.contains("<b>bold</b>"),
        "finding text is escaped"
    );

    // A stricter cutoff moves P2 out of the blocking list.
    set_setting(
        &app,
        &agent,
        "review.blocking_severity",
        serde_json::json!("P1"),
    )
    .await;
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(texts(&page, "ul[data-findings=blocking] li").len(), 1);
    assert_eq!(texts(&page, "ul[data-findings=other] li").len(), 2);
}

#[tokio::test]
async fn task_page_does_not_show_a_review_cap_when_requests_are_off() {
    let app = with_token().await;
    let cookie = app.login().await;
    let (agent, task) = linked(&app).await;
    read_by_github(&app, &task, "change", CiState::Passing).await;
    reviewed(&app, &task, 2, &[], vec![]).await;
    set_setting(&app, &agent, "review.request_as", serde_json::json!("none")).await;

    let page = app
        .get(&format!("/ui/tasks/{}", task.id), Some(&cookie))
        .await;
    let text = flat(&page);
    assert!(text.contains("2 review rounds"), "{}", page.body);
    assert!(!text.contains("review cap reached"), "{}", page.body);
    assert!(!text.contains("0 review rounds"), "{}", page.body);
}

#[tokio::test]
async fn review_cap_shows_in_needs_you_until_the_cap_is_raised() {
    let app = with_token().await;
    let cookie = app.login().await;
    let (agent, task) = linked(&app).await;
    read_by_github(&app, &task, "change", CiState::Passing).await;
    let needs = |page: &Page| texts(page, "article[data-need=review-cap]");

    reviewed(&app, &task, 4, &[], vec![]).await;
    let board = app.get("/ui/needs", Some(&cookie)).await;
    assert!(needs(&board).is_empty(), "4 of 5 is under the cap");

    reviewed(&app, &task, 5, &[], vec![]).await;
    let board = app.get("/ui/needs", Some(&cookie)).await;
    let cards = needs(&board);
    assert_eq!(cards.len(), 1, "{}", board.body);
    assert!(cards[0].contains("Review cap reached"));
    assert!(cards[0].contains("5 of 5 review rounds on PR #12"));
    let html = board.html();
    let link = Selector::parse("article[data-need=review-cap] a.button-like").unwrap();
    assert_eq!(
        html.select(&link)
            .next()
            .and_then(|a| a.value().attr("href")),
        Some(PR)
    );
    // Shown once, however often it is read.
    let again = app.get("/ui/needs-you?back=/ui/needs", Some(&cookie)).await;
    assert_eq!(needs(&again).len(), 1);
    let page = app
        .get(&format!("/ui/tasks/{}", task.id), Some(&cookie))
        .await;
    assert!(flat(&page).contains("review cap reached (5 of 5 rounds)"));

    // Raising the cap above the count clears it; lowering it again brings it back.
    set_setting(&app, &agent, "review.max_rounds", serde_json::json!(6)).await;
    let board = app.get("/ui/needs", Some(&cookie)).await;
    assert!(needs(&board).is_empty(), "{}", board.body);
    set_setting(&app, &agent, "review.max_rounds", serde_json::json!(3)).await;
    let board = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(needs(&board).len(), 1);
    assert!(needs(&board)[0].contains("5 of 3 review rounds"));
}

#[tokio::test]
async fn a_clean_round_at_the_cap_is_no_review_cap() {
    use axle::store::ReviewWrite;
    let app = with_token().await;
    let cookie = app.login().await;
    let (agent, task) = linked(&app).await;
    read_by_github(&app, &task, "change", CiState::Passing).await;
    set_setting(&app, &agent, "review.max_rounds", serde_json::json!(1)).await;
    // One clean review: the next round is a re-check, which Axle still requests.
    assert!(
        app.state
            .store
            .record_review(&ReviewWrite {
                task: task.id,
                number: 12,
                review_state: axle::domain::ReviewState::Commented,
                comment_cursor: 0,
                review_cursor: 0,
                rounds: Some(1),
                next_counted: None,
                recount: None,
                repo: "acme/web".into(),
                codex_commits: vec!["aaaaaaa1".into()],
                codex_clean_commits: vec!["aaaaaaa1".into()],
                findings: Vec::new(),
                settled: Vec::new(),
                note: None,
                now: app.clock.now(),
            })
            .await
            .unwrap()
    );
    let board = app.get("/ui/needs", Some(&cookie)).await;
    assert!(
        texts(&board, "article[data-need=review-cap]").is_empty(),
        "{}",
        board.body
    );
    let page = app
        .get(&format!("/ui/tasks/{}", task.id), Some(&cookie))
        .await;
    assert!(!flat(&page).contains("review cap reached"), "{}", page.body);
}

#[tokio::test]
async fn a_recheck_round_without_a_write_token_says_not_counted() {
    use axle::store::{ReviewMark, ReviewMarkWrite, ReviewWrite};
    let app = with_token().await;
    let cookie = app.login().await;
    let (_agent, task) = linked(&app).await;
    read_by_github(&app, &task, "change", CiState::Passing).await;
    assert!(
        app.state
            .store
            .record_review(&ReviewWrite {
                task: task.id,
                number: 12,
                review_state: axle::domain::ReviewState::Commented,
                comment_cursor: 0,
                review_cursor: 0,
                rounds: Some(1),
                repo: "acme/web".into(),
                codex_commits: vec!["aaaaaaa1".into()],
                codex_clean_commits: vec!["aaaaaaa1".into()],
                findings: Vec::new(),
                settled: Vec::new(),
                note: None,
                next_counted: None,
                recount: None,
                now: app.clock.now(),
            })
            .await
            .unwrap()
    );
    assert!(
        app.state
            .store
            .mark_review(&ReviewMarkWrite {
                at: time::OffsetDateTime::now_utc(),
                task: task.id,
                repo: "acme/web".into(),
                number: 12,
                mark: ReviewMark::Wanted { head: "aa1".into() },
                note: None,
            })
            .await
            .unwrap()
    );
    let board = app.get("/ui/needs", Some(&cookie)).await;
    let cards = texts(&board, "article[data-need=review-round]");
    assert_eq!(cards.len(), 1, "{}", board.body);
    assert!(cards[0].contains("re-check (not counted; 1 of 5 rounds used)"));
    assert!(!cards[0].contains("round 2 of 5"));
}

#[tokio::test]
async fn a_review_round_without_a_write_token_shows_in_needs_you() {
    use axle::store::{ReviewMark, ReviewMarkWrite};
    let app = with_token().await;
    let cookie = app.login().await;
    let (_agent, task) = linked(&app).await;
    read_by_github(&app, &task, "change", CiState::Passing).await;
    let needs = |page: &Page| texts(page, "article[data-need=review-round]");
    reviewed(&app, &task, 1, &[], vec![]).await;
    let board = app.get("/ui/needs", Some(&cookie)).await;
    assert!(needs(&board).is_empty());

    assert!(
        app.state
            .store
            .mark_review(&ReviewMarkWrite {
                at: time::OffsetDateTime::now_utc(),
                task: task.id,
                repo: "acme/web".into(),
                number: 12,
                mark: ReviewMark::Wanted { head: "aa1".into() },
                note: None,
            })
            .await
            .unwrap()
    );
    let board = app.get("/ui/needs", Some(&cookie)).await;
    let cards = needs(&board);
    assert_eq!(cards.len(), 1, "{}", board.body);
    assert!(cards[0].contains("Review round needed"));
    assert!(cards[0].contains("Review round 2 of 5 needed on PR #12 at aa1"));
    assert!(cards[0].contains("no write token"));
    let html = board.html();
    let link = Selector::parse("article[data-need=review-round] a.button-like").unwrap();
    assert_eq!(
        html.select(&link)
            .next()
            .and_then(|a| a.value().attr("href")),
        Some(PR)
    );
    // Its hint points at the Tokens page's GitHub section to add a write token.
    let hint = Selector::parse("article[data-need=review-round] .hint a").unwrap();
    let hint: Vec<_> = html.select(&hint).collect();
    assert_eq!(hint.len(), 1);
    assert_eq!(
        hint[0].value().attr("href"),
        Some("/ui/tokens#github-credentials")
    );
    assert!(
        hint[0]
            .text()
            .collect::<String>()
            .contains("add a write token in Tokens › GitHub")
    );

    // Once Codex reviews the head, the card goes away.
    use axle::store::ReviewWrite;
    assert!(
        app.state
            .store
            .record_review(&ReviewWrite {
                task: task.id,
                number: 12,
                review_state: axle::domain::ReviewState::Commented,
                comment_cursor: 0,
                review_cursor: 0,
                rounds: Some(2),
                next_counted: None,
                recount: None,
                repo: "acme/web".into(),
                codex_commits: vec!["aa1".into()],
                codex_clean_commits: vec![],
                findings: vec![],
                settled: vec![],
                note: None,
                now: app.clock.now(),
            })
            .await
            .unwrap()
    );
    let board = app.get("/ui/needs", Some(&cookie)).await;
    assert!(needs(&board).is_empty(), "{}", board.body);
}

async fn with_merge_token() -> App {
    app_with(|c| {
        c.github.token = Some(SecretToken::new("ghp_READ".into()));
        c.github.merge_token = Some(SecretToken::new("ghp_WRITE".into()));
        c.github.api_url = "http://127.0.0.1:1".into();
    })
    .await
}

#[tokio::test]
async fn a_rejected_round_at_the_cap_is_no_review_cap() {
    use axle::store::ReviewWrite;
    let app = with_token().await;
    let cookie = app.login().await;
    let (agent, task) = linked(&app).await;
    read_by_github(&app, &task, "change", CiState::Passing).await;
    set_setting(&app, &agent, "review.max_rounds", serde_json::json!(1)).await;
    // One round with findings, all rejected: not clean, but the engine says the next round
    // is a re-check.
    let write = |next_counted| ReviewWrite {
        task: task.id,
        number: 12,
        review_state: axle::domain::ReviewState::Commented,
        comment_cursor: 0,
        review_cursor: 0,
        rounds: Some(1),
        next_counted,
        recount: None,
        repo: "acme/web".into(),
        codex_commits: vec!["aaaaaaa1".into()],
        codex_clean_commits: Vec::new(),
        findings: Vec::new(),
        settled: Vec::new(),
        note: None,
        now: app.clock.now(),
    };
    let caps = || async {
        let board = app.get("/ui/needs", Some(&cookie)).await;
        texts(&board, "article[data-need=review-cap]").len()
    };
    assert!(
        app.state
            .store
            .record_review(&write(Some(false)))
            .await
            .unwrap()
    );
    assert_eq!(caps().await, 0);
    // A counted next round at the cap is the cap.
    assert!(
        app.state
            .store
            .record_review(&write(Some(true)))
            .await
            .unwrap()
    );
    assert_eq!(caps().await, 1);
}

/// A recount that turns a counted round into a re-check (its findings all rejected later)
/// lowers the stored count: the cap card clears and the task page shows the lower count.
#[tokio::test]
async fn a_lowered_recount_clears_the_review_cap() {
    use axle::store::{RecountBase, ReviewWrite};
    let app = with_token().await;
    let cookie = app.login().await;
    let (agent, task) = linked(&app).await;
    read_by_github(&app, &task, "change", CiState::Passing).await;
    set_setting(&app, &agent, "review.max_rounds", serde_json::json!(2)).await;
    let write = |rounds, base: &axle::domain::TaskPr| ReviewWrite {
        task: task.id,
        number: 12,
        review_state: axle::domain::ReviewState::Commented,
        comment_cursor: 0,
        review_cursor: 0,
        rounds: Some(rounds),
        next_counted: Some(true),
        recount: Some(RecountBase {
            rounds: base.review_rounds,
            requested_head: base.review_marks.requested_head.clone(),
            codex_commits: base.review_marks.codex_commits.clone(),
        }),
        repo: "acme/web".into(),
        codex_commits: vec!["aaaaaaa1".into(), "bbbbbbb2".into()],
        codex_clean_commits: Vec::new(),
        findings: Vec::new(),
        settled: Vec::new(),
        note: None,
        now: app.clock.now(),
    };
    let pr = || async { app.state.store.task_pr(task.id).await.unwrap().unwrap() };
    let caps = || async {
        let board = app.get("/ui/needs", Some(&cookie)).await;
        texts(&board, "article[data-need=review-cap]").len()
    };
    let page = || async {
        flat(
            &app.get(&format!("/ui/tasks/{}", task.id), Some(&cookie))
                .await,
        )
    };
    assert!(
        app.state
            .store
            .record_review(&write(2, &pr().await))
            .await
            .unwrap()
    );
    assert_eq!(caps().await, 1);
    assert!(page().await.contains("review cap reached (2 of 2 rounds)"));
    assert!(
        app.state
            .store
            .record_review(&write(1, &pr().await))
            .await
            .unwrap()
    );
    assert_eq!(caps().await, 0);
    let text = page().await;
    assert!(text.contains("1 of 2 review rounds"), "{text}");
    assert!(!text.contains("review cap reached"), "{text}");
}

/// The task page and the card show the merge-queue entry the delivery engine recorded on
/// the PR row, with no GitHub read of their own; a push or a dequeue clears it.
#[tokio::test]
async fn task_page_and_card_show_the_engine_merge_queue_entry() {
    use axle::domain::PrQueue;
    use axle::store::PrQueueWrite;
    let app = with_token().await;
    let cookie = app.login().await;
    let (_, task) = linked(&app).await;
    read_by_github(&app, &task, "change", CiState::Passing).await;
    let write = |queue: Option<PrQueue>, head: &str| PrQueueWrite {
        task: task.id,
        repo: "acme/web".into(),
        number: 12,
        head_sha: head.into(),
        queue,
        observed_at: app.clock.now(),
    };
    let queued = Some(PrQueue {
        state: "awaiting_checks".into(),
        position: 2,
    });
    assert_eq!(
        app.state
            .store
            .set_pr_queue(&write(queued.clone(), "aa1"))
            .await
            .unwrap(),
        Some(true)
    );
    let page_path = format!("/ui/tasks/{}", task.id);
    let card_path = format!("/ui/tasks/{}/card", task.id);
    let page = app.get(&page_path, Some(&cookie)).await;
    assert!(
        flat(&page).contains("Merge queue: Queued #2 · awaiting checks"),
        "{}",
        page.body
    );
    let card = app.get(&card_path, Some(&cookie)).await;
    assert_eq!(
        texts(&card, "[data-chip=queued]"),
        ["Queued #2"],
        "{}",
        card.body
    );

    // Dequeued: gone from both.
    app.state
        .store
        .set_pr_queue(&write(None, "aa1"))
        .await
        .unwrap();
    assert!(!flat(&app.get(&page_path, Some(&cookie)).await).contains("Merge queue:"));
    let card = app.get(&card_path, Some(&cookie)).await;
    assert!(texts(&card, "[data-chip=queued]").is_empty());

    // Queued again, then a push moves the head: the entry was for the old head.
    app.state
        .store
        .set_pr_queue(&write(queued, "aa1"))
        .await
        .unwrap();
    app.state
        .store
        .update_pr_snapshot(
            &PrSnapshot {
                repo: "acme/web".into(),
                number: 12,
                state: PrState::Open,
                title: "change".into(),
                head_ref: "feat/x".into(),
                head_sha: "bb2".into(),
                base_ref: "main".into(),
                default_branch: Some("main".into()),
                merged_at: None,
                merge_commit_sha: None,
                mergeable: Some("clean".into()),
                opened_at: None,
            },
            app.clock.now(),
        )
        .await
        .unwrap();
    assert!(!flat(&app.get(&page_path, Some(&cookie)).await).contains("Merge queue:"));
    let card = app.get(&card_path, Some(&cookie)).await;
    assert!(texts(&card, "[data-chip=queued]").is_empty());
}

fn merge_button(page: &Page) -> Option<(bool, Vec<String>)> {
    let html = page.html();
    let button = Selector::parse(".merge-pr button").unwrap();
    let b = html.select(&button).next()?;
    Some((
        b.value().attr("disabled").is_some(),
        texts(page, ".merge-pr .merge-why li"),
    ))
}

#[tokio::test]
async fn merge_button_shows_only_with_the_setting_and_a_merge_token() {
    let app = with_merge_token().await;
    let cookie = app.login().await;
    let (agent, task) = linked(&app).await;
    read_by_github(&app, &task, "change", CiState::Passing).await;
    let path = format!("/ui/tasks/{}", task.id);
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(merge_button(&page), None, "off by default");

    set_setting(
        &app,
        &agent,
        "delivery.allow_ui_merge",
        serde_json::json!(true),
    )
    .await;
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(merge_button(&page), Some((false, vec![])), "{}", page.body);
    assert!(flat(&page).contains(
        "Ready: GitHub will merge this PR directly or add it to the merge queue according to the branch rules."
    ));

    // After Merge PR added the PR to a merge queue, the page says so.
    let page = app.get(&format!("{path}?queued=1"), Some(&cookie)).await;
    assert!(
        flat(&page).contains("Added to the merge queue."),
        "{}",
        page.body
    );
    assert!(!flat(&page).contains("Merged on GitHub."));

    let pr = app.state.store.task_pr(task.id).await.unwrap().unwrap();
    assert!(
        app.state
            .store
            .start_pr_merge(
                task.id,
                &axle::store::PendingPrMerge {
                    pr_url: pr.url,
                    uuid: "00000000-0000-4000-8000-000000000790".into(),
                    head_sha: pr.head_sha.unwrap(),
                    method: axle::domain::MergeMethod::Merge,
                },
            )
            .await
            .unwrap()
    );
    let page = app.get(&path, Some(&cookie)).await;
    assert!(
        flat(&page).contains(
            "GitHub accepted the merge request and is still processing it; this page updates \
             when it's queued or merged."
        ),
        "{}",
        page.body
    );
    assert_eq!(merge_button(&page), Some((true, vec![])));
    assert_eq!(texts(&page, ".merge-pr button"), ["Merge in progress"]);
    assert!(!flat(&page).contains("Merged on GitHub."));

    // A read token alone can merge nothing, so there is no button.
    let read_only = with_token().await;
    let cookie = read_only.login().await;
    let (agent, task) = linked(&read_only).await;
    read_by_github(&read_only, &task, "change", CiState::Passing).await;
    set_setting(
        &read_only,
        &agent,
        "delivery.allow_ui_merge",
        serde_json::json!(true),
    )
    .await;
    let page = read_only
        .get(&format!("/ui/tasks/{}", task.id), Some(&cookie))
        .await;
    assert_eq!(merge_button(&page), None);
}

/// GitHub accepts **Merge PR** but has not finished it: the first click says so, records
/// a thread note and disables the button; the background check then records the enqueue
/// and clears the pending request, with no second click.
#[tokio::test]
async fn first_merge_click_says_requested_and_the_background_check_resolves_it() {
    use crate::github_stub::{GithubStub, StubResponse};
    use axle::domain::TaskEventKind;
    use serde_json::json;
    let stub = GithubStub::start().await;
    let url = stub.url.clone();
    let app = app_with(move |c| {
        *c = ServerConfig::from_lookup(|k| match k {
            // These tests read the classic pages.
            "AXL_UI_REACT" => Some("off".into()),
            "DATABASE_URL" => Some("sqlite::memory:".into()),
            "AXL_ADMIN_SECRET" => Some(SECRET.into()),
            "AXL_GITHUB_TOKEN" => Some("r0k".into()),
            "AXL_GITHUB_MERGE_TOKEN" => Some("w0k".into()),
            "AXL_GITHUB_API_URL" => Some(url.clone()),
            _ => None,
        })
        .unwrap();
    })
    .await;
    let cookie = app.login().await;
    let (agent, task) = linked(&app).await;
    read_by_github(&app, &task, "change", CiState::Passing).await;
    set_setting(
        &app,
        &agent,
        "delivery.allow_ui_merge",
        serde_json::json!(true),
    )
    .await;
    let uuid = "00000000-0000-4000-8000-000000000795";
    stub.get(
        "/repos/acme/web/pulls/12",
        vec![StubResponse::ok(json!({
            "number": 12, "state": "open", "title": "change",
            "html_url": PR, "merged_at": null, "merge_commit_sha": null,
            "head": { "ref": "feat/x", "sha": "aa1" },
            "base": { "ref": "main", "repo": { "default_branch": "main" } },
            "mergeable": true, "mergeable_state": "clean", "draft": false,
            "node_id": "PR_kwDOacme12",
        }))],
    );
    stub.get(
        "/repos/acme/web",
        vec![StubResponse::ok(json!({ "allow_merge_commit": true }))],
    );
    stub.on(
        "PUT",
        "/repos/acme/web/pulls/12/merge-async",
        vec![StubResponse::json(202, json!({ "uuid": uuid }))],
    );
    stub.get(
        &format!("/repos/acme/web/pulls/12/merge-async/{uuid}"),
        vec![
            StubResponse::ok(json!({ "status": "pending" })),
            StubResponse::ok(json!({
                "status": "enqueued", "details": { "state": "QUEUED", "position": 1 }
            })),
        ],
    );

    let csrf = csrf_for(&app, &cookie).await;
    let r = app
        .post_form(
            &format!("/ui/tasks/{}/merge", task.id),
            Some(&cookie),
            &format!("csrf={csrf}"),
        )
        .await;
    let to = r.location.clone().unwrap();
    assert_eq!(to, format!("/ui/tasks/{}?merge_requested=1", task.id));
    let page = app.get(&to, Some(&cookie)).await;
    assert!(
        flat(&page).contains(
            "Merge requested. GitHub is still processing it; this page updates when it's \
             queued or merged."
        ),
        "{}",
        page.body
    );
    assert_eq!(merge_button(&page), Some((true, vec![])), "{}", page.body);
    assert_eq!(texts(&page, ".merge-pr button"), ["Merge in progress"]);
    let kinds = |events: Vec<axle::domain::TaskEvent>| {
        events.into_iter().map(|e| e.kind).collect::<Vec<_>>()
    };
    let events = kinds(app.state.store.task_events(task.id).await.unwrap());
    assert!(!events.contains(&TaskEventKind::QueuedFromUi), "{events:?}");
    // The request goes on the thread as a system note.
    assert!(
        flat(&page).contains("Merge requested from the UI for #12; GitHub is still processing it."),
        "{}",
        page.body
    );

    // The background check, not a second click, finds the request enqueued.
    app.state
        .delivery
        .check_pending_merges(app.state.merger.as_deref())
        .await
        .unwrap();
    assert!(
        app.state
            .store
            .pending_pr_merge(task.id)
            .await
            .unwrap()
            .is_none()
    );
    let events = kinds(app.state.store.task_events(task.id).await.unwrap());
    assert!(events.contains(&TaskEventKind::QueuedFromUi), "{events:?}");
    assert_eq!(
        stub.requests().iter().filter(|r| r.method == "PUT").count(),
        1,
        "one merge request, never a second"
    );
    let page = app
        .get(&format!("/ui/tasks/{}", task.id), Some(&cookie))
        .await;
    assert!(!flat(&page).contains("Merge in progress"), "{}", page.body);
    // Nothing pending: another pass checks nothing.
    app.state
        .delivery
        .check_pending_merges(app.state.merger.as_deref())
        .await
        .unwrap();
    assert_eq!(
        stub.requests().iter().filter(|r| r.method == "PUT").count(),
        1
    );
}

/// A PR stacked on another open PR (its base is that PR's head branch) would merge into the
/// parent's branch, not the default one: Merge PR waits until the parent merged and GitHub
/// retargeted the child to the default branch.
#[tokio::test]
async fn merge_waits_for_the_open_parent_of_a_stacked_pr() {
    let app = with_merge_token().await;
    let cookie = app.login().await;
    let (agent, task) = linked(&app).await;
    read_by_github(&app, &task, "change", CiState::Passing).await;
    set_setting(
        &app,
        &agent,
        "delivery.allow_ui_merge",
        serde_json::json!(true),
    )
    .await;
    let parent = app.task(&agent, "the parent", None).await;
    app.state
        .delivery
        .link_pr(
            Caller::Agent(&agent),
            parent.id,
            "https://github.com/acme/web/pull/11",
        )
        .await
        .unwrap();
    let snapshot = |number: i64, state: PrState, head: &str, base: &str| PrSnapshot {
        repo: "acme/web".into(),
        number,
        state,
        title: "change".into(),
        head_ref: head.into(),
        head_sha: "aa1".into(),
        base_ref: base.into(),
        default_branch: Some("main".into()),
        merged_at: None,
        merge_commit_sha: None,
        mergeable: Some("clean".into()),
        opened_at: None,
    };
    let store = &app.state.store;
    store
        .update_pr_snapshot(
            &snapshot(11, PrState::Open, "feat/parent", "main"),
            app.clock.now(),
        )
        .await
        .unwrap();
    // An earlier, merged PR from the same (reused) branch does not hide the open one.
    app.state
        .delivery
        .link_pr(
            Caller::Agent(&agent),
            parent.id,
            "https://github.com/acme/web/pull/10",
        )
        .await
        .unwrap();
    store
        .update_pr_snapshot(
            &snapshot(10, PrState::Merged, "feat/parent", "main"),
            app.clock.now(),
        )
        .await
        .unwrap();
    store
        .update_pr_snapshot(
            &snapshot(12, PrState::Open, "feat/x", "feat/parent"),
            app.clock.now(),
        )
        .await
        .unwrap();
    let path = format!("/ui/tasks/{}", task.id);
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(
        merge_button(&page),
        Some((
            true,
            vec!["Stacked on #11, which hasn't merged yet. Merge that one first.".to_string()]
        )),
        "{}",
        page.body
    );
    // A stale page's press is refused the same way, before any GitHub call.
    let csrf = csrf_for(&app, &cookie).await;
    let r = app
        .post_form(
            &format!("/ui/tasks/{}/merge", task.id),
            Some(&cookie),
            &format!("csrf={csrf}"),
        )
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    assert!(
        flat(&r).contains("Not ready to merge: Stacked on #11, which hasn't merged yet."),
        "{}",
        r.body
    );

    store
        .update_pr_snapshot(
            &snapshot(11, PrState::Merged, "feat/parent", "main"),
            app.clock.now(),
        )
        .await
        .unwrap();
    // Finished PRs whose head is the base, with no recorded stack, are a long-lived branch's
    // history (a `release` branch), not a parent: offered.
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(merge_button(&page), Some((false, vec![])), "{}", page.body);
    // The engine recorded #11 as the parent: it merged, but the child still targets its
    // branch, so not yet.
    assert!(store.set_pr_stack_parent(PR, parent.id, 11).await.unwrap());
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(
        merge_button(&page),
        Some((
            true,
            vec![
                "Stacked on #11, which merged; wait until GitHub retargets this PR to the \
                 default branch."
                    .to_string()
            ]
        )),
        "{}",
        page.body
    );
    // GitHub retargeted the child to main: offered again.
    store
        .update_pr_snapshot(
            &snapshot(12, PrState::Open, "feat/x", "main"),
            app.clock.now(),
        )
        .await
        .unwrap();
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(merge_button(&page), Some((false, vec![])), "{}", page.body);
}

#[tokio::test]
async fn blocked_passing_pr_keeps_merge_action_and_explains_branch_rules() {
    let app = with_merge_token().await;
    let cookie = app.login().await;
    let (agent, task) = linked(&app).await;
    set_setting(
        &app,
        &agent,
        "delivery.allow_ui_merge",
        serde_json::json!(true),
    )
    .await;
    read_by_github(&app, &task, "change", CiState::Passing).await;
    app.state
        .store
        .update_pr_snapshot(
            &PrSnapshot {
                repo: "acme/web".into(),
                number: 12,
                state: PrState::Open,
                title: "change".into(),
                head_ref: "feat/x".into(),
                head_sha: "aa1".into(),
                base_ref: "main".into(),
                default_branch: Some("main".into()),
                merged_at: None,
                merge_commit_sha: None,
                mergeable: Some("blocked".into()),
                opened_at: None,
            },
            app.clock.now(),
        )
        .await
        .unwrap();

    let page = app
        .get(&format!("/ui/tasks/{}", task.id), Some(&cookie))
        .await;
    assert_eq!(merge_button(&page), Some((false, vec![])), "{}", page.body);
    let text = flat(&page);
    assert!(
        text.contains("GitHub may queue or reject this request under branch rules."),
        "{text}"
    );
    assert!(!text.contains("Ready:"), "{text}");
}

#[tokio::test]
async fn merge_button_is_disabled_with_the_reasons_in_words() {
    use axle::domain::Severity;
    let app = with_merge_token().await;
    let cookie = app.login().await;
    let (agent, task) = linked(&app).await;
    set_setting(
        &app,
        &agent,
        "delivery.allow_ui_merge",
        serde_json::json!(true),
    )
    .await;
    let path = format!("/ui/tasks/{}", task.id);
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(
        merge_button(&page),
        Some((true, vec!["GitHub has not read the PR yet.".to_string()]))
    );

    read_by_github(&app, &task, "change", CiState::Failing).await;
    reviewed(
        &app,
        &task,
        1,
        &[(5, Severity::P1), (6, Severity::P3)],
        vec![],
    )
    .await;
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(
        merge_button(&page),
        Some((
            true,
            vec![
                "CI is failing.".to_string(),
                "1 open review finding at P2 or above.".to_string()
            ]
        ))
    );

    // Pressing it anyway merges nothing and says why.
    let csrf = csrf_for(&app, &cookie).await;
    let r = app
        .post_form(
            &format!("/ui/tasks/{}/merge", task.id),
            Some(&cookie),
            &format!("csrf={csrf}"),
        )
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    assert!(
        flat(&r).contains("Not ready to merge: CI is failing."),
        "{}",
        r.body
    );
    assert!(
        !app.state
            .store
            .task_events(task.id)
            .await
            .unwrap()
            .iter()
            .any(|e| e.kind == axle::domain::TaskEventKind::MergedFromUi)
    );
}

#[tokio::test]
async fn merge_needs_the_signed_in_owner_and_csrf() {
    let app = with_merge_token().await;
    let cookie = app.login().await;
    let (agent, task) = linked(&app).await;
    read_by_github(&app, &task, "change", CiState::Passing).await;
    set_setting(
        &app,
        &agent,
        "delivery.allow_ui_merge",
        serde_json::json!(true),
    )
    .await;
    let path = format!("/ui/tasks/{}/merge", task.id);
    let anonymous = app.post_form(&path, None, "").await;
    assert!(
        anonymous.status == StatusCode::UNAUTHORIZED
            || anonymous.status == StatusCode::FORBIDDEN
            || anonymous
                .location
                .as_deref()
                .is_some_and(|l| l.starts_with("/ui/login")),
        "{:?} {:?}",
        anonymous.status,
        anonymous.location
    );
    let no_csrf = app.post_form(&path, Some(&cookie), "").await;
    assert_eq!(no_csrf.status, StatusCode::FORBIDDEN);
    let wrong = app
        .post_form(&path, Some(&cookie), "csrf=not-the-token")
        .await;
    assert_eq!(wrong.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn the_projects_page_says_when_review_rounds_cannot_be_requested() {
    let note = "[data-source=github-writes]";
    // A read token only: the project that uses GitHub says Axle cannot ask for rounds.
    let app = with_token().await;
    let cookie = app.login().await;
    let (agent, _) = linked(&app).await;
    let page = app.get("/ui/projects", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK);
    let lines = texts(&page, note);
    assert_eq!(lines.len(), 1, "{}", page.body);
    assert!(
        lines[0].contains("Review rounds not requested"),
        "{lines:?}"
    );
    assert!(lines[0].contains("AXL_GITHUB_MERGE_TOKEN"), "{lines:?}");
    assert!(!page.body.contains("ghp_SECRET123"));

    set_setting(&app, &agent, "review.request_as", serde_json::json!("none")).await;
    let page = app.get("/ui/projects", Some(&cookie)).await;
    assert!(texts(&page, note).is_empty(), "{}", page.body);
    let project = agent.agent.project_id.unwrap();
    let detail = app
        .get(&format!("/ui/projects/{project}"), Some(&cookie))
        .await;
    assert!(texts(&detail, note).is_empty(), "{}", detail.body);

    // With a merge token, nothing to say.
    let app = with_merge_token().await;
    let cookie = app.login().await;
    linked(&app).await;
    let page = app.get("/ui/projects", Some(&cookie)).await;
    assert!(texts(&page, note).is_empty(), "{}", page.body);
}

async fn record_webhook(app: &App, source: &str, outcome: axle::store::WebhookOutcome) {
    app.state
        .store
        .record_webhook(&axle::store::WebhookRecord {
            forge: "github",
            host: "github.com",
            source,
            event: Some("pull_request"),
            outcome,
            now: app.clock.now(),
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn webhook_block_hidden_without_github() {
    let app = app().await;
    let cookie = app.login().await;
    let page = app.get("/ui/projects", Some(&cookie)).await;
    assert!(!page.text().contains("GitHub webhooks"), "{}", page.body);
}

#[tokio::test]
async fn webhook_block_shows_counts_and_state() {
    let app = with_token().await;
    linked(&app).await;
    record_webhook(&app, "77", axle::store::WebhookOutcome::Accepted).await;
    record_webhook(&app, "78", axle::store::WebhookOutcome::Accepted).await;
    app.clock.advance(time::Duration::minutes(1));
    record_webhook(&app, "", axle::store::WebhookOutcome::BadSignature).await;
    // Installation 77 is bound to `acme`; 78 is not known.
    {
        use axle::store::{AccountBinding, AccountStatus, ForgeAccountWrite, RepoSelection};
        app.state
            .store
            .upsert_forge_account(&ForgeAccountWrite {
                forge: "github",
                host: "github.com",
                external_id: "77",
                account_login: "acme",
                account_kind: "organization",
                app_id: "123",
                selection: RepoSelection::All,
                repositories: &[],
                permissions: &serde_json::json!({}),
                events: &[],
                status: AccountStatus::Active,
                binding: AccountBinding::Auto,
                now: app.clock.now(),
            })
            .await
            .unwrap();
    }
    let cookie = app.login().await;
    let page = app.get("/ui/projects", Some(&cookie)).await;
    let text = page.text();
    assert!(text.contains("GitHub webhooks"), "{text}");
    assert!(text.contains("Webhooks not healthy"), "{text}");
    assert!(
        text.contains("bad signature (check the webhook secret)"),
        "{text}"
    );
    assert!(text.contains("Installation 77 · acme"), "{text}");
    assert!(text.contains("Installation 78"), "{text}");
    assert!(!text.contains("Installation 78 ·"), "{text}");
    assert!(text.contains("1 accepted"), "{text}");
    assert!(text.contains("Unverified requests"), "{text}");
    assert!(text.contains("1 bad signature"), "{text}");
    assert!(
        text.contains("Reconcile every 90 s while webhooks are not healthy (10 min once they are)"),
        "{text}"
    );
}

#[tokio::test]
async fn webhook_block_healthy_words() {
    let app = with_token().await;
    record_webhook(&app, "77", axle::store::WebhookOutcome::Accepted).await;
    let cookie = app.login().await;
    let page = app.get("/ui/projects", Some(&cookie)).await;
    let text = page.text();
    assert!(text.contains("Webhooks healthy."), "{text}");
    assert!(text.contains("Reconcile every 10 min."), "{text}");
    assert!(
        text.contains("last delivery 0s ago (pull_request)"),
        "{text}"
    );
    // No delivery yet with a credential: the block explains the setup.
    let fresh = with_token().await;
    let cookie = fresh.login().await;
    let text = fresh.get("/ui/projects", Some(&cookie)).await.text();
    assert!(
        text.contains("No webhook deliveries in the last day"),
        "{text}"
    );
}
