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
                repo: "acme/web".into(),
                codex_commits: vec![],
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
                task: task.id,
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
                repo: "acme/web".into(),
                codex_commits: vec!["aa1".into()],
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
async fn task_page_shows_the_live_merge_queue_state() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let app = axum::Router::new().route(
            "/graphql",
            axum::routing::post(|| async {
                axum::Json(serde_json::json!({
                    "data": { "repository": { "pullRequest": {
                        "mergeQueueEntry": { "state": "AWAITING_CHECKS" }
                    } } }
                }))
            }),
        );
        axum::serve(listener, app).await.unwrap();
    });
    let app = app_with(|c| {
        c.github.token = Some(SecretToken::new("ghp_READ".into()));
        c.github.merge_token = Some(SecretToken::new("ghp_WRITE".into()));
        c.github.api_url = api_url;
    })
    .await;
    let cookie = app.login().await;
    let (_, task) = linked(&app).await;
    read_by_github(&app, &task, "change", CiState::Passing).await;
    let page = app
        .get(&format!("/ui/tasks/{}", task.id), Some(&cookie))
        .await;
    assert!(
        flat(&page).contains("Merge queue: Awaiting checks"),
        "{}",
        page.body
    );
    server.abort();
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
        flat(&page)
            .contains("GitHub accepted the merge request. Press Merge PR to check its status."),
        "{}",
        page.body
    );
    assert_eq!(merge_button(&page), Some((false, vec![])));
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
async fn task_page_says_why_a_pr_did_not_auto_merge() {
    let app = with_token().await;
    let cookie = app.login().await;
    let (agent, task) = linked(&app).await;
    read_by_github(&app, &task, "change", CiState::Passing).await;
    let why = vec![
        "GitHub: the PR is behind its base.".to_string(),
        "CI is still running.".to_string(),
    ];
    app.state
        .store
        .set_auto_merge_blockers(task.id, 12, Some(&why))
        .await
        .unwrap();
    let path = format!("/ui/tasks/{}", task.id);
    // Off (the default): nothing is said.
    let page = app.get(&path, Some(&cookie)).await;
    assert!(texts(&page, ".auto-merge-why li").is_empty());
    set_setting(
        &app,
        &agent,
        "delivery.auto_merge",
        serde_json::json!("all"),
    )
    .await;
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(
        texts(&page, ".auto-merge-why h3"),
        ["Why PR #12 did not auto-merge"]
    );
    assert_eq!(texts(&page, ".auto-merge-why li"), why);
    // Nothing in the way: nothing to explain.
    app.state
        .store
        .set_auto_merge_blockers(task.id, 12, Some(&[]))
        .await
        .unwrap();
    let page = app.get(&path, Some(&cookie)).await;
    assert!(texts(&page, ".auto-merge-why").is_empty());
}

#[tokio::test]
async fn task_page_lists_receipts_and_pauses_auto_merge_per_pr() {
    let app = with_token().await;
    let cookie = app.login().await;
    let (agent, task) = linked(&app).await;
    read_by_github(&app, &task, "change", CiState::Passing).await;
    let path = format!("/ui/tasks/{}", task.id);
    let pause = format!("/ui/tasks/{}/prs/12/auto-merge", task.id);
    // Off (the default): no auto-merge controls.
    let page = app.get(&path, Some(&cookie)).await;
    assert!(texts(&page, ".auto-merge-pause button").is_empty());
    set_setting(
        &app,
        &agent,
        "delivery.auto_merge",
        serde_json::json!("all"),
    )
    .await;
    // Not checked yet: the button, no receipts list.
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(
        texts(&page, ".auto-merge-pause button"),
        ["Pause auto-merge"]
    );
    assert!(texts(&page, ".auto-merge-receipts").is_empty());
    // Checked with nothing counted: said so.
    app.state
        .store
        .set_auto_merge_receipts(task.id, 12, Some(&[]))
        .await
        .unwrap();
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(
        texts(&page, ".auto-merge-receipts .empty"),
        ["No qualifying review counts for the head yet."]
    );
    // The proofs the gate counted: source, reviewer, commit and link.
    let receipts = [
        axle::store::AutoMergeReceipt {
            source: "GitHub review".into(),
            reviewer: "coderabbitai".into(),
            sha: "aa11bb22cc33".into(),
            url: Some("https://github.com/acme/web-app/pull/12#pullrequestreview-9".into()),
        },
        axle::store::AutoMergeReceipt {
            source: "check run".into(),
            reviewer: "review-bot".into(),
            sha: "aa11bb22cc33".into(),
            url: None,
        },
    ];
    app.state
        .store
        .set_auto_merge_receipts(task.id, 12, Some(&receipts))
        .await
        .unwrap();
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(
        texts(&page, ".auto-merge-receipts h3"),
        ["Reviews counted for PR #12's head 2"]
    );
    assert_eq!(
        texts(&page, ".auto-merge-receipts li"),
        [
            "GitHub review by coderabbitai on aa11bb2 Open on GitHub",
            "check run by review-bot on aa11bb2",
        ]
    );
    // CSRF guards the button.
    let no_csrf = app.post_form(&pause, Some(&cookie), "paused=true").await;
    assert_eq!(no_csrf.status, StatusCode::FORBIDDEN);
    // Pause: the store says so, the page offers Resume.
    let csrf = csrf_for(&app, &cookie).await;
    let paused = app
        .post_form(&pause, Some(&cookie), &form(&csrf, &[("paused", "true")]))
        .await;
    assert_eq!(paused.status, StatusCode::SEE_OTHER, "{}", paused.body);
    assert!(app.state.store.auto_merge_rows(task.id).await.unwrap()[0].paused);
    let page = app
        .get(paused.location.as_deref().unwrap(), Some(&cookie))
        .await;
    assert_eq!(
        texts(&page, ".auto-merge-pause button"),
        ["Resume auto-merge"]
    );
    assert!(texts(&page, ".notice")[0].starts_with("Auto-merge paused"));
    // Resume.
    let resumed = app
        .post_form(&pause, Some(&cookie), &form(&csrf, &[("paused", "false")]))
        .await;
    assert_eq!(resumed.status, StatusCode::SEE_OTHER);
    assert!(!app.state.store.auto_merge_rows(task.id).await.unwrap()[0].paused);
    // A PR the task does not hold: refused.
    let other = app
        .post_form(
            &format!("/ui/tasks/{}/prs/99/auto-merge", task.id),
            Some(&cookie),
            &form(&csrf, &[("paused", "true")]),
        )
        .await;
    assert_eq!(other.status, StatusCode::CONFLICT);
}

/// A GitHub stand-in for the pause button: answers the PR id query, the auto-merge
/// cancellation (`ok`: or refuses it) and `axle/gate` statuses, recording every body.
async fn pause_github(ok: bool) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_url = format!("http://{}", listener.local_addr().unwrap());
    let (g, st) = (seen.clone(), seen.clone());
    let app = axum::Router::new()
        .route(
            "/graphql",
            axum::routing::post(move |body: String| {
                let seen = g.clone();
                async move {
                    seen.lock().unwrap().push(body.clone());
                    if body.contains("disablePullRequestAutoMerge") {
                        if ok {
                            axum::Json(serde_json::json!({ "data": {
                                "disablePullRequestAutoMerge": { "pullRequest": { "id": "PR_1" } }
                            } }))
                        } else {
                            axum::Json(serde_json::json!({ "data": null, "errors": [
                                { "type": "UNPROCESSABLE", "message": "nope" }
                            ] }))
                        }
                    } else {
                        axum::Json(serde_json::json!({ "data": { "repository": {
                            "pullRequest": { "id": "PR_1", "headRefOid": "aa1" }
                        } } }))
                    }
                }
            }),
        )
        .route(
            "/repos/acme/web/statuses/aa1",
            axum::routing::post(move |body: String| {
                let seen = st.clone();
                async move {
                    seen.lock().unwrap().push(format!("status {body}"));
                    (
                        StatusCode::CREATED,
                        axum::Json(serde_json::json!({ "id": 1 })),
                    )
                }
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (api_url, seen)
}

#[tokio::test]
async fn pausing_turns_off_github_auto_merge_first() {
    for ok in [false, true] {
        let (api_url, seen) = pause_github(ok).await;
        let app = app_with(|c| {
            c.github.token = Some(SecretToken::new("ghp_READ".into()));
            c.github.merge_token = Some(SecretToken::new("ghp_WRITE".into()));
            c.github.api_url = api_url;
        })
        .await;
        let cookie = app.login().await;
        let (agent, task) = linked(&app).await;
        read_by_github(&app, &task, "change", CiState::Pending).await;
        set_setting(
            &app,
            &agent,
            "delivery.auto_merge",
            serde_json::json!("all"),
        )
        .await;
        // Axle turned GitHub's auto-merge on at the head.
        let store = &app.state.store;
        assert!(
            store
                .mark_auto_merge(task.id, 12, "aa1", &axle::store::AutoMergeMark::Native)
                .await
                .unwrap()
        );
        let csrf = csrf_for(&app, &cookie).await;
        let page = app
            .post_form(
                &format!("/ui/tasks/{}/prs/12/auto-merge", task.id),
                Some(&cookie),
                &form(&csrf, &[("paused", "true")]),
            )
            .await;
        let row = store.auto_merge_rows(task.id).await.unwrap().remove(0);
        let bodies = seen.lock().unwrap().clone();
        assert!(
            bodies
                .iter()
                .any(|b| b.contains("disablePullRequestAutoMerge")),
            "{bodies:?}"
        );
        if ok {
            // Turned off on GitHub, `axle/gate` failure on the head, then paused.
            assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
            assert!(row.paused);
            assert!(row.native_error.unwrap().contains("paused"));
            assert!(
                bodies
                    .iter()
                    .any(|b| b.starts_with("status ") && b.contains("\"failure\"")),
                "{bodies:?}"
            );
        } else {
            // GitHub refused: nothing changed, and the page says GitHub may still merge it.
            assert_eq!(page.status, StatusCode::CONFLICT);
            assert!(
                page.text()
                    .contains("Could not turn off GitHub's auto-merge")
            );
            assert!(page.text().contains("auto-merge is not paused"));
            assert!(!row.paused);
            assert_eq!(row.native_error, None);
        }
    }
}
