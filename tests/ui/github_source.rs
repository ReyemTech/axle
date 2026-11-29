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
