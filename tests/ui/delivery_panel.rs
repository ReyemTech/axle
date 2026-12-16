//! The task page's delivery panel.

use super::*;
use axle::domain::DeliveryStage::{self, InPr, Merged, Released};
use axle::store::StageMove;

const WEB: &str = "github.com/acme/web";
const PR: &str = "https://github.com/acme/web/pull/12";

async fn setup(stages: &[DeliveryStage]) -> (App, String, String, Resolved) {
    let app = app().await;
    let cookie = app.login().await;
    let web = app.agent(WEB, "mac", "claude-code").await;
    let project = app
        .state
        .store
        .get_project(web.agent.project_id.unwrap())
        .await
        .unwrap()
        .unwrap();
    app.state
        .delivery
        .set_stages(&project, stages.to_vec())
        .await
        .unwrap();
    let csrf = csrf_for(&app, &cookie).await;
    (app, cookie, csrf, web)
}

async fn delivering(app: &App, by: &Resolved) -> Task {
    let task = app.task(by, "Ship it", None).await;
    app.claim(by, task.id).await;
    app.state
        .delivery
        .link_pr(Caller::Agent(by), task.id, PR)
        .await
        .unwrap();
    app.state
        .tasks
        .complete(
            by,
            task.id,
            Completion {
                summary: "done".into(),
                ..Completion::default()
            },
        )
        .await
        .unwrap()
}

async fn move_to(app: &App, task: &Task, to: DeliveryStage, implied: Vec<DeliveryStage>) {
    app.state
        .store
        .advance_stage(&StageMove {
            task: task.id,
            to,
            implied,
            signal_id: None,
            detail: None,
            actor: Actor::Human,
            token: None,
            now: app.state.clock.now(),
            unblock: None,
        })
        .await
        .unwrap()
        .unwrap();
}

fn buttons(page: &Page) -> Vec<String> {
    select_texts(page, ".delivery-panel button")
}

const PR_LINK: &str = ".delivery-panel a[href=\"https://github.com/acme/web/pull/12\"]";

#[tokio::test]
async fn delivery_panel_timeline() {
    let (app, cookie, _csrf, web) = setup(&[InPr, Merged, Released]).await;
    let task = delivering(&app, &web).await;
    move_to(&app, &task, Released, vec![Merged]).await;
    let page = app
        .get(&format!("/ui/tasks/{}", task.id), Some(&cookie))
        .await;
    assert_eq!(
        select_texts(&page, ".delivery-panel .short-id"),
        [axle::domain::short_id(task.id)]
    );
    assert_eq!(
        select_texts(&page, ".delivery-panel .stage-label"),
        ["In PR", "Merged", "Released"]
    );
    assert_eq!(
        select_texts(&page, ".delivery-panel .stage-state"),
        ["reached", "implied", "reached"]
    );
    let notes = select_texts(&page, ".delivery-panel .stage-note");
    assert!(
        notes.iter().any(|n| n == "implied by Released"),
        "{notes:?}"
    );
    assert_eq!(select_texts(&page, PR_LINK), ["PR #12"]);
    // External links open in a new tab, so the task page stays open.
    let new_tab = format!("{PR_LINK}[target=\"_blank\"]");
    assert_eq!(select_texts(&page, &new_tab), ["PR #12"]);

    // A stage not yet reached reads waiting.
    let (app, cookie, _csrf, web) = setup(&[InPr, Merged]).await;
    let task = delivering(&app, &web).await;
    let page = app
        .get(&format!("/ui/tasks/{}", task.id), Some(&cookie))
        .await;
    assert_eq!(
        select_texts(&page, ".delivery-panel .stage-state"),
        ["reached", "waiting"]
    );
}

#[tokio::test]
async fn delivery_panel_shows_pr_without_in_pr_stage() {
    // Only later stages enabled: no In PR row carries the link, so it shows on its own,
    // once, on a delivering task and after it is done.
    let (app, cookie, _csrf, web) = setup(&[Merged, Released]).await;
    let task = delivering(&app, &web).await;
    let path = format!("/ui/tasks/{}", task.id);
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, ".delivery-panel .stage-label"),
        ["Merged", "Released"]
    );
    assert_eq!(select_texts(&page, PR_LINK), ["PR #12"]);
    move_to(&app, &task, Released, vec![Merged]).await;
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(
        app.state
            .store
            .get_task(task.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        TaskStatus::Done
    );
    assert_eq!(select_texts(&page, PR_LINK), ["PR #12"]);
}

#[tokio::test]
async fn link_pr_form() {
    let (app, cookie, csrf, web) = setup(&[InPr, Merged]).await;
    let task = app.task(&web, "Ship it", None).await;
    app.claim(&web, task.id).await;
    let path = format!("/ui/tasks/{}", task.id);

    let page = app.get(&path, Some(&cookie)).await;
    assert!(buttons(&page).contains(&"Link PR".to_string()));

    // Without CSRF nothing happens.
    let denied = app
        .post_form(
            &format!("{path}/pr"),
            Some(&cookie),
            &serde_urlencoded::to_string([("url", PR)]).unwrap(),
        )
        .await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN);
    for action in ["pr/unlink", "advance", "mark-done"] {
        let denied = app
            .post_form(&format!("{path}/{action}"), Some(&cookie), "")
            .await;
        assert_eq!(denied.status, StatusCode::FORBIDDEN, "{action}");
    }

    // A bad URL shows the exact message in the panel.
    let bad = app
        .post_form(
            &format!("{path}/pr"),
            Some(&cookie),
            &form(&csrf, &[("url", "https://github.com/acme/web/issues/3")]),
        )
        .await;
    assert_eq!(bad.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", bad.body);
    assert_eq!(
        select_texts(&bad, ".delivery-panel .error"),
        ["pr must be a pull request in github.com/acme/web"]
    );

    let ok = app
        .post_form(
            &format!("{path}/pr"),
            Some(&cookie),
            &form(&csrf, &[("url", PR)]),
        )
        .await;
    assert_eq!(ok.status, StatusCode::SEE_OTHER, "{}", ok.body);
    assert_eq!(ok.location.as_deref(), Some(path.as_str()));
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(select_texts(&page, PR_LINK), ["PR #12"]);
    assert!(buttons(&page).contains(&"Unlink PR".to_string()));

    // Unlink removes it again.
    let un = app
        .post_form(
            &format!("{path}/pr/unlink"),
            Some(&cookie),
            &form(&csrf, &[]),
        )
        .await;
    assert_eq!(un.status, StatusCode::SEE_OTHER, "{}", un.body);
    assert!(app.state.store.task_pr(task.id).await.unwrap().is_none());
}

#[tokio::test]
async fn advance_and_mark_done_buttons() {
    let (app, cookie, csrf, web) = setup(&[InPr, Merged, Released]).await;
    let task = delivering(&app, &web).await;
    let path = format!("/ui/tasks/{}", task.id);
    let page = app.get(&path, Some(&cookie)).await;
    let b = buttons(&page);
    assert!(b.contains(&"Advance stage".to_string()), "{b:?}");
    assert!(b.contains(&"Mark done".to_string()), "{b:?}");

    let r = app
        .post_form(&format!("{path}/advance"), Some(&cookie), &form(&csrf, &[]))
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let t = app.state.store.get_task(task.id).await.unwrap().unwrap();
    assert_eq!(t.delivery_stage, Some(Merged));
    assert_eq!(t.status, TaskStatus::Delivering);

    let r = app
        .post_form(
            &format!("{path}/mark-done"),
            Some(&cookie),
            &form(&csrf, &[]),
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let t = app.state.store.get_task(task.id).await.unwrap().unwrap();
    assert_eq!(t.status, TaskStatus::Done);
    // Still the stage-skip path: a `delivered` event, the owner kept.
    let last = app
        .state
        .store
        .task_events(task.id)
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(last.kind, axle::domain::TaskEventKind::Delivered);
    assert_eq!(t.owner_agent_id, task.owner_agent_id);

    // Done: neither button, and a repeat is refused in the panel.
    let page = app.get(&path, Some(&cookie)).await;
    let b = buttons(&page);
    assert!(!b.contains(&"Advance stage".to_string()), "{b:?}");
    assert!(!b.contains(&"Mark done".to_string()), "{b:?}");
    let r = app
        .post_form(
            &format!("{path}/mark-done"),
            Some(&cookie),
            &form(&csrf, &[]),
        )
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    assert_eq!(
        select_texts(&r, ".delivery-panel .error"),
        ["this task is not delivering"]
    );
}

#[tokio::test]
async fn force_release_offered_while_delivering() {
    let (app, cookie, csrf, web) = setup(&[InPr, Merged]).await;
    let task = delivering(&app, &web).await;
    let path = format!("/ui/tasks/{}", task.id);
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(
        select_texts(
            &page,
            &format!("dialog form[action='{path}/force-release'] button[type=submit]")
        ),
        ["Force release"]
    );

    let r = app
        .post_form(
            &format!("{path}/force-release"),
            Some(&cookie),
            &form(&csrf, &[]),
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let t = app.state.store.get_task(task.id).await.unwrap().unwrap();
    assert_eq!(t.status, TaskStatus::Open);
}

#[tokio::test]
async fn unlink_hidden_after_merge() {
    let (app, cookie, _csrf, web) = setup(&[InPr, Merged]).await;
    let unlink = "Unlink PR".to_string();

    // Delivering: the store refuses an unlink, so the button is not offered.
    let task = delivering(&app, &web).await;
    let path = format!("/ui/tasks/{}", task.id);
    let page = app.get(&path, Some(&cookie)).await;
    assert!(!buttons(&page).contains(&unlink));

    // Force release reopens it, keeping its stage: open, PR linked, stage In PR.
    app.state.tasks.force_release(task.id).await.unwrap();
    let t = app.state.store.get_task(task.id).await.unwrap().unwrap();
    assert_eq!(t.status, TaskStatus::Open);
    assert_eq!(t.delivery_stage, Some(InPr));
    let page = app.get(&path, Some(&cookie)).await;
    assert!(buttons(&page).contains(&unlink), "positive control");

    // The same open task once its stage is Merged: the store would refuse, so no button.
    let (app, cookie, _csrf, web) = setup(&[InPr, Merged, Released]).await;
    let task = delivering(&app, &web).await;
    move_to(&app, &task, Merged, vec![]).await;
    app.state.tasks.force_release(task.id).await.unwrap();
    let t = app.state.store.get_task(task.id).await.unwrap().unwrap();
    assert_eq!(t.status, TaskStatus::Open);
    assert_eq!(t.delivery_stage, Some(Merged));
    let page = app
        .get(&format!("/ui/tasks/{}", task.id), Some(&cookie))
        .await;
    assert!(!buttons(&page).contains(&unlink));
}

#[tokio::test]
async fn advance_follows_the_parents_own_stage() {
    let (app, cookie, _csrf, web) = setup(&[InPr, Merged, Released]).await;
    let parent = app.task(&web, "Parent", None).await;
    app.claim(&web, parent.id).await;
    let child = app.task(&web, "Child", Some(parent.id)).await;
    app.claim(&web, child.id).await;
    app.state
        .delivery
        .link_pr(Caller::Agent(&web), child.id, PR)
        .await
        .unwrap();
    app.state
        .delivery
        .link_pr(
            Caller::Agent(&web),
            parent.id,
            "https://github.com/acme/web/pull/13",
        )
        .await
        .unwrap();
    let done = Completion {
        summary: "done".into(),
        ..Completion::default()
    };
    app.state
        .tasks
        .complete(&web, child.id, done.clone())
        .await
        .unwrap();
    let p = app
        .state
        .tasks
        .complete(&web, parent.id, done)
        .await
        .unwrap();
    assert_eq!(p.status, TaskStatus::Delivering);

    // The parent's own PR reaches the last stage; the child holds its shown In PR.
    move_to(&app, &p, Released, vec![Merged]).await;
    let t = app.state.store.get_task(parent.id).await.unwrap().unwrap();
    assert_eq!(t.status, TaskStatus::Delivering);
    assert_eq!(t.delivery_stage, Some(InPr));

    // Its own PR has no next stage: Advance stage is not offered, Mark done still is.
    let path = format!("/ui/tasks/{}", parent.id);
    let page = app.get(&path, Some(&cookie)).await;
    let shown = buttons(&page);
    assert!(!shown.contains(&"Advance stage".to_string()), "{shown:?}");
    assert!(shown.contains(&"Mark done".to_string()), "{shown:?}");
    // The child, at In PR, can still advance.
    let page = app
        .get(&format!("/ui/tasks/{}", child.id), Some(&cookie))
        .await;
    assert!(buttons(&page).contains(&"Advance stage".to_string()));
}

#[tokio::test]
async fn unlink_follows_the_parents_own_stage() {
    let (app, cookie, _csrf, web) = setup(&[InPr, Merged, Released]).await;
    let parent = app.task(&web, "Parent", None).await;
    app.claim(&web, parent.id).await;
    let child = app.task(&web, "Child", Some(parent.id)).await;
    app.claim(&web, child.id).await;
    app.state
        .delivery
        .link_pr(Caller::Agent(&web), child.id, PR)
        .await
        .unwrap();
    let done = Completion {
        summary: "done".into(),
        ..Completion::default()
    };
    let child = app
        .state
        .tasks
        .complete(&web, child.id, done.clone())
        .await
        .unwrap();
    move_to(&app, &child, Merged, vec![]).await;
    let p = app
        .state
        .tasks
        .complete(&web, parent.id, done)
        .await
        .unwrap();
    assert_eq!(p.status, TaskStatus::Delivering);
    assert_eq!(p.delivery_stage, Some(Merged));

    // The parent's own PR is only In PR, while its shown stage stays the child's Merged.
    app.state
        .delivery
        .link_pr(
            Caller::Agent(&web),
            parent.id,
            "https://github.com/acme/web/pull/13",
        )
        .await
        .unwrap();
    app.state.tasks.force_release(parent.id).await.unwrap();
    let t = app.state.store.get_task(parent.id).await.unwrap().unwrap();
    assert_eq!(t.status, TaskStatus::Open);
    assert_eq!(t.delivery_stage, Some(Merged));

    // Its own PR is not merged, so Unlink PR is offered, and the store agrees.
    let path = format!("/ui/tasks/{}", parent.id);
    let page = app.get(&path, Some(&cookie)).await;
    assert!(buttons(&page).contains(&"Unlink PR".to_string()));
    app.state
        .delivery
        .unlink_pr(parent.id, None, axle::domain::Actor::Human, None)
        .await
        .unwrap();
    assert!(app.state.store.task_pr(parent.id).await.unwrap().is_none());
}

/// The panel lists each open follow-up on the task's PR and who holds it; a finished one
/// leaves the panel and shows in the history.
#[tokio::test]
async fn delivery_panel_lists_open_followups_and_their_holders() {
    let (app, cookie, _, _) = setup(&[InPr, Merged]).await;
    let web = app.agent(WEB_APP, "mac", "claude-code").await;
    let other = app.agent(WEB_APP, "mini", "codex").await;
    // A claimed task with a PR: its follow-ups go beside it, under a parent put above it.
    let task = super::needs::claimed_with(&app, &web, "Ship the page", 12).await;
    let ci = followup(&app, &task, "ci", 12).await;
    let review = followup(&app, &task, "review", 12).await;
    app.claim(&other, review.id).await;
    let conflict = followup(&app, &task, "conflict", 12).await;
    app.complete(&other, conflict.id).await;

    let page = app
        .get(&format!("/ui/tasks/{}", task.id), Some(&cookie))
        .await;
    assert_eq!(
        select_texts(&page, ".delivery-panel .followup-lines li"),
        [
            "Follow-up on PR #12 (CI): open, not claimed yet",
            "Follow-up on PR #12 (review): claimed by codex@mini",
        ]
    );
    assert_eq!(
        page.attrs(".followup-lines li a", "href"),
        [
            format!("/ui/tasks/{}", ci.id),
            format!("/ui/tasks/{}", review.id)
        ]
    );
    assert_eq!(
        page.attrs(".followup-lines li", "data-followup"),
        ["open", "claimed"]
    );
    // The finished one leaves the panel; its parent's history records it.
    assert!(
        !page
            .body
            .contains(&format!("/ui/tasks/{}\">Follow-up", conflict.id))
    );
    let above = app
        .state
        .store
        .get_task(conflict.id)
        .await
        .unwrap()
        .unwrap()
        .parent_id
        .unwrap();
    let parent = app.get(&format!("/ui/tasks/{above}"), Some(&cookie)).await;
    assert!(
        parent.body.contains("Fix conflict on PR #12"),
        "{}",
        parent.body
    );
}
