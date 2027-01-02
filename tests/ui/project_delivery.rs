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

/// Dual write, form to settings: a Project page save writes the keys it changes as the
/// project's own settings, beside the `project_delivery` row.
#[tokio::test]
async fn delivery_form_writes_settings() {
    use axle::settings::SettingScope;
    let (app, cookie, csrf, web, path) = setup().await;
    let project = web.agent.project_id.unwrap();
    let body = format!(
        "csrf={csrf}&stage=in_pr&stage=merged&release_source=github_tags&deploy_source=github_deployments&tag_pattern=v*&required_environment=production"
    );
    let r = app.post_form(&path, Some(&cookie), &body).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let mut rows: Vec<(String, serde_json::Value)> = app
        .state
        .store
        .list_settings(SettingScope::Project(project))
        .await
        .unwrap()
        .into_iter()
        .map(|r| (r.key, r.value))
        .collect();
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        rows,
        [
            (
                "delivery.release_source".into(),
                serde_json::json!("github_tags")
            ),
            (
                "delivery.stages".into(),
                serde_json::json!(["in_pr", "merged"])
            ),
            ("delivery.tag_pattern".into(), serde_json::json!("v*")),
        ],
        "only the changed keys"
    );
    let row = app
        .state
        .store
        .get_project_delivery(project)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.stages, [InPr, Merged]);
    assert_eq!(row.tag_pattern.as_deref(), Some("v*"));
}

/// Dual write, settings to table: an All projects default reaches every project's
/// `project_delivery` row on the next sync, `auto` resolved by each key, and a project's own
/// override wins.
#[tokio::test]
async fn delivery_settings_sync_rows() {
    use axle::domain::{DeploySource, ReleaseSource};
    use axle::settings::SettingScope;
    let (app, _cookie, _csrf, web, _path) = setup().await;
    let local = app.agent("local/mac/notes", "mac", "claude-code").await;
    let (web, local) = (
        web.agent.project_id.unwrap(),
        local.agent.project_id.unwrap(),
    );
    let store = &*app.state.store;
    assert_eq!(app.state.delivery.sync_release_settings().await.unwrap(), 0);
    assert!(store.get_project_delivery(web).await.unwrap().is_none());
    let now = app.state.clock.now();
    let write = |scope, key: &'static str, v: serde_json::Value| {
        let bus = app.state.bus.clone();
        async move {
            axle::service::settings::write(store, &bus, now, scope, key, Some(&v))
                .await
                .unwrap();
        }
    };
    write(
        SettingScope::User,
        "delivery.stages",
        serde_json::json!(["merged"]),
    )
    .await;
    write(
        SettingScope::Project(local),
        "delivery.required_environment",
        serde_json::json!("prod"),
    )
    .await;
    assert_eq!(app.state.delivery.sync_release_settings().await.unwrap(), 2);
    let web_row = store.get_project_delivery(web).await.unwrap().unwrap();
    assert_eq!(web_row.stages, [Merged]);
    assert_eq!(web_row.release_source, ReleaseSource::GithubReleases);
    assert_eq!(web_row.deploy_source, DeploySource::GithubDeployments);
    assert_eq!(web_row.required_environment, "production");
    let local_row = store.get_project_delivery(local).await.unwrap().unwrap();
    assert_eq!(local_row.stages, [Merged]);
    assert_eq!(local_row.release_source, ReleaseSource::Generic);
    assert_eq!(local_row.deploy_source, DeploySource::Generic);
    assert_eq!(local_row.required_environment, "prod");
    // In step: a second sync writes nothing.
    assert_eq!(app.state.delivery.sync_release_settings().await.unwrap(), 0);
}

/// A save before the sync caught up with an All projects value leaves that value inherited:
/// only the field the save changes becomes the project's own.
#[tokio::test]
async fn delivery_save_keeps_inherited_values() {
    use axle::domain::{DeploySource, ReleaseSource};
    use axle::settings::SettingScope;
    let (app, _cookie, _csrf, web, _path) = setup().await;
    let id = web.agent.project_id.unwrap();
    let store = &*app.state.store;
    let now = app.state.clock.now();
    axle::service::settings::write(
        store,
        &app.state.bus,
        now,
        SettingScope::User,
        "delivery.release_source",
        Some(&serde_json::json!("github_tags")),
    )
    .await
    .unwrap();
    axle::service::settings::write(
        store,
        &app.state.bus,
        now,
        SettingScope::User,
        "delivery.stages",
        Some(&serde_json::json!(["in_pr", "merged"])),
    )
    .await
    .unwrap();
    // No sync yet: the row still holds GitHub releases and no stages.
    let project = store.get_project(id).await.unwrap().unwrap();
    app.state
        .delivery
        .set_sources(
            &project,
            ReleaseSource::GithubTags,
            DeploySource::GithubDeployments,
            None,
            "staging",
        )
        .await
        .unwrap();
    let keys: Vec<String> = store
        .list_settings(SettingScope::Project(id))
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.key)
        .collect();
    assert_eq!(keys, ["delivery.required_environment"]);
    // The row took the inherited stages, not the stale row's.
    let row = store.get_project_delivery(id).await.unwrap().unwrap();
    assert_eq!(row.stages, [InPr, Merged]);
    assert_eq!(row.release_source, ReleaseSource::GithubTags);
    assert_eq!(row.required_environment, "staging");
}
