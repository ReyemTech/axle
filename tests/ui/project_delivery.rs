//! A project's delivery stages settings.

use super::*;
use axle::domain::DeliveryStage::{self, InPr, Merged};

const WEB: &str = "github.com/acme/web";

async fn setup() -> (App, String, String, Resolved, String) {
    let app = app().await;
    let cookie = app.login().await;
    let web = app.agent(WEB, "mac", "claude-code").await;
    let project = web.agent.project_id.unwrap();
    let csrf = csrf_for(&app, &cookie).await;
    let path = format!("/ui/projects/{project}/delivery");
    (app, cookie, csrf, web, path)
}

async fn stored(app: &App, web: &Resolved) -> Vec<DeliveryStage> {
    let project = app
        .state
        .store
        .get_project(web.agent.project_id.unwrap())
        .await
        .unwrap()
        .unwrap();
    app.state.delivery.settings(&project).await.unwrap().stages
}

#[tokio::test]
async fn delivery_settings_save() {
    let (app, cookie, csrf, web, path) = setup().await;
    let project = web.agent.project_id.unwrap();
    let detail = format!("/ui/projects/{project}");
    let page = app.get(&detail, Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, ".delivery-stages .checks label"),
        ["In PR", "Merged", "Released", "Deployed"]
    );
    assert!(page.text().contains(
        "Tasks with a PR move through these after the agent completes them. Done means the last one ticked."
    ));
    assert_eq!(
        select_texts(&page, ".delivery-stages button"),
        ["Save delivery"]
    );

    let body = format!("csrf={csrf}&stage=in_pr&stage=merged");
    let r = app.post_form(&path, Some(&cookie), &body).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(r.location.as_deref(), Some("/ui/projects"));
    assert_eq!(stored(&app, &web).await, [InPr, Merged]);
    // From the project's page, the form comes back to its Delivery section.
    let back = format!("{detail}#delivery");
    assert_eq!(
        input_value(&page, ".delivery-stages input[name=back]"),
        back
    );
    let body = format!(
        "csrf={csrf}&stage=in_pr&stage=merged&back=%2Fui%2Fprojects%2F{project}%23delivery"
    );
    let r = app.post_form(&path, Some(&cookie), &body).await;
    assert_eq!(r.location.as_deref(), Some(back.as_str()));

    let page = app.get(&detail, Some(&cookie)).await;
    let checked = Html::parse_document(&page.body)
        .select(&Selector::parse(".delivery-stages input[checked]").unwrap())
        .count();
    assert_eq!(checked, 2);
}

#[tokio::test]
async fn delivery_settings_csrf() {
    let (app, cookie, _csrf, web, path) = setup().await;
    let r = app.post_form(&path, Some(&cookie), "stage=in_pr").await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert!(stored(&app, &web).await.is_empty());
}

#[tokio::test]
async fn unknown_stage_rejected() {
    let (app, cookie, csrf, web, path) = setup().await;
    let body = format!("csrf={csrf}&stage=in_pr&stage=shipped");
    let r = app.post_form(&path, Some(&cookie), &body).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    assert!(stored(&app, &web).await.is_empty());
}

#[tokio::test]
async fn unticking_all_moves_delivering_to_done() {
    let (app, cookie, csrf, web, path) = setup().await;
    let project = app
        .state
        .store
        .get_project(web.agent.project_id.unwrap())
        .await
        .unwrap()
        .unwrap();
    app.state
        .delivery
        .set_stages(&project, vec![InPr, Merged])
        .await
        .unwrap();
    let task = app.task(&web, "Ship it", None).await;
    app.claim(&web, task.id).await;
    app.state
        .delivery
        .link_pr(
            Caller::Agent(&web),
            task.id,
            "https://github.com/acme/web/pull/12",
        )
        .await
        .unwrap();
    app.state
        .tasks
        .complete(
            &web,
            task.id,
            Completion {
                summary: "done".into(),
                ..Completion::default()
            },
        )
        .await
        .unwrap();
    let t = app.state.store.get_task(task.id).await.unwrap().unwrap();
    assert_eq!(t.status, TaskStatus::Delivering);

    let r = app
        .post_form(&path, Some(&cookie), &format!("csrf={csrf}"))
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(stored(&app, &web).await.is_empty());
    let t = app.state.store.get_task(task.id).await.unwrap().unwrap();
    assert_eq!(t.status, TaskStatus::Done);

    let page = app
        .get(&format!("/ui/tasks/{}", task.id), Some(&cookie))
        .await;
    assert!(
        select_texts(&page, ".event-note")
            .iter()
            .any(|n| n.contains("delivery stages turned off")),
        "{}",
        page.body
    );
}

/// A task of `web`'s with PR `n`, delivering at In PR.
async fn delivering(app: &App, web: &Resolved, title: &str, n: i64) -> Task {
    let task = app.task(web, title, None).await;
    app.claim(web, task.id).await;
    app.state
        .delivery
        .link_pr(
            Caller::Agent(web),
            task.id,
            &format!("https://github.com/acme/web/pull/{n}"),
        )
        .await
        .unwrap();
    app.state
        .tasks
        .complete(
            web,
            task.id,
            Completion {
                summary: "done".into(),
                ..Completion::default()
            },
        )
        .await
        .unwrap();
    task
}

#[tokio::test]
async fn released_off_moves_merged_tasks_and_is_idempotent() {
    use axle::domain::DeliveryStage::Released;
    let (app, cookie, csrf, web, _) = setup().await;
    let project = app
        .state
        .store
        .get_project(web.agent.project_id.unwrap())
        .await
        .unwrap()
        .unwrap();
    app.state
        .delivery
        .set_stages(&project, vec![InPr, Merged, Released])
        .await
        .unwrap();
    // No release source: the card shows at once.
    let mut d = app
        .state
        .store
        .get_project_delivery(project.id)
        .await
        .unwrap()
        .unwrap();
    d.release_source = axle::domain::ReleaseSource::None;
    app.state
        .store
        .set_project_delivery(&d, None, None)
        .await
        .unwrap();
    let a = delivering(&app, &web, "Merged one", 12).await;
    let b = delivering(&app, &web, "Merged two", 13).await;
    let open = delivering(&app, &web, "Still in PR", 14).await;
    for t in [&a, &b] {
        app.state.delivery.advance(t.id).await.unwrap();
    }
    let needs = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(
        select_texts(
            &needs,
            "#needs-you .need-card[data-need=no-releases] .card-title"
        ),
        ["2 merged tasks wait for a release"]
    );
    let path = format!("/ui/projects/{}/released-off", project.id);
    assert!(
        !needs
            .attrs(
                &format!("#needs-you .need-card[data-need=no-releases] form[action='{path}'] input[name=csrf]"),
                "value"
            )
            .is_empty()
    );

    // Without CSRF: refused, nothing changes.
    let r = app
        .post_form(&path, Some(&cookie), "back=%2Fui%2Fneeds")
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(stored(&app, &web).await, [InPr, Merged, Released]);

    let body = form(&csrf, &[("back", "/ui/needs")]);
    let r = app.post_form(&path, Some(&cookie), &body).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(r.location.as_deref(), Some("/ui/needs"));
    assert_eq!(stored(&app, &web).await, [InPr, Merged]);
    let status = |id: TaskId| {
        let state = app.state.clone();
        async move { state.store.get_task(id).await.unwrap().unwrap().status }
    };
    assert_eq!(status(a.id).await, TaskStatus::Done);
    assert_eq!(status(b.id).await, TaskStatus::Done);
    assert_eq!(status(open.id).await, TaskStatus::Delivering);
    let needs = app.get("/ui/needs", Some(&cookie)).await;
    assert!(
        select_texts(&needs, "#needs-you .need-card[data-need=no-releases]").is_empty(),
        "the card is gone"
    );

    // Again: nothing changes.
    let r = app.post_form(&path, Some(&cookie), &body).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(stored(&app, &web).await, [InPr, Merged]);
    assert_eq!(status(open.id).await, TaskStatus::Delivering);
}
