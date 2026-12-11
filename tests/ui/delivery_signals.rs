//! Generic delivery signals in the UI: the project's sources and required environment, the
//! webhook secret block, the signal log, and the release / deploy chips and timeline rows.

use super::*;
use axle::delivery::signal::{DeploySignal, ReleaseSignal, TaskRef};
use axle::domain::{DeliveryStage, DeploySource, Project, ReleaseSource, SignalSource};

const WEB: &str = "gitlab.example.com/acme/web";
const KEY_B64: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";

async fn keyed_app() -> App {
    app_with(|c| {
        c.secret_key = Some(axle::delivery::seal::SecretKey::from_base64(KEY_B64).unwrap());
        c.public_url = Some("https://axle.example.com".into());
    })
    .await
}

struct Fx {
    app: App,
    cookie: String,
    csrf: String,
    web: Resolved,
    project: Project,
}

async fn fx(app: App) -> Fx {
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
        .set_stages(&project, DeliveryStage::ALL.to_vec())
        .await
        .unwrap();
    let csrf = csrf_for(&app, &cookie).await;
    Fx {
        app,
        cookie,
        csrf,
        web,
        project,
    }
}

impl Fx {
    fn path(&self, tail: &str) -> String {
        format!("/ui/projects/{}/{tail}", self.project.id)
    }

    async fn settings(&self) -> axle::domain::ProjectDelivery {
        self.app
            .state
            .delivery
            .settings(&self.project)
            .await
            .unwrap()
    }

    /// The project's page, where its Delivery and Webhook sections are.
    async fn projects(&self) -> Page {
        self.app
            .get(
                &format!("/ui/projects/{}", self.project.id),
                Some(&self.cookie),
            )
            .await
    }

    /// A delivering task with a link-only PR.
    async fn delivering(&self, title: &str, n: u32) -> Task {
        let task = self.app.task(&self.web, title, None).await;
        self.app.claim(&self.web, task.id).await;
        self.app
            .state
            .delivery
            .link_pr(
                Caller::Agent(&self.web),
                task.id,
                &format!("https://{WEB}/-/merge_requests/{n}"),
            )
            .await
            .unwrap();
        self.app
            .state
            .tasks
            .complete(
                &self.web,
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

    async fn release(&self, version: &str, task: &Task) {
        self.app
            .state
            .delivery
            .apply_release(ReleaseSignal {
                project: self.project.id,
                version: version.into(),
                sha: None,
                url: Some(format!("https://ci.example.com/release/{version}")),
                tasks: vec![TaskRef::Id(task.id)],
                merge_shas: vec![],
                source: SignalSource::Cli,
                delivery_id: None,
            })
            .await
            .unwrap();
    }

    async fn deploy(&self, environment: &str, version: &str) {
        self.app
            .state
            .delivery
            .apply_deploy(DeploySignal {
                project: self.project.id,
                environment: environment.into(),
                version: version.into(),
                sha: None,
                url: Some(format!("https://ci.example.com/deploy/{environment}")),
                tasks: vec![],
                source: SignalSource::Webhook,
                delivery_id: None,
            })
            .await
            .unwrap();
    }
}

fn selected(page: &Page, css: &str) -> Vec<String> {
    let sel = Selector::parse(css).unwrap();
    page.html()
        .select(&sel)
        .filter_map(|e| e.value().attr("value").map(str::to_string))
        .collect()
}

#[tokio::test]
async fn sources_and_environment_save() {
    let f = fx(app().await).await;
    let page = f.projects().await;
    assert_eq!(
        select_texts(&page, ".delivery-stages select[name=release_source] option"),
        ["Generic only", "None"]
    );
    assert_eq!(
        select_texts(&page, ".delivery-stages select[name=deploy_source] option"),
        ["Generic only", "None"]
    );
    assert_eq!(
        input_value(&page, ".delivery-stages input[name=required_environment]"),
        "production"
    );
    let body = form(
        &f.csrf,
        &[
            ("stage", "in_pr"),
            ("stage", "released"),
            ("release_source", "none"),
            ("deploy_source", "generic"),
            ("required_environment", "prod-eu"),
        ],
    );
    let r = f
        .app
        .post_form(&f.path("delivery"), Some(&f.cookie), &body)
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let d = f.settings().await;
    assert_eq!(d.release_source, ReleaseSource::None);
    assert_eq!(d.deploy_source, DeploySource::Generic);
    assert_eq!(d.required_environment, "prod-eu");
    assert_eq!(d.stages, [DeliveryStage::InPr, DeliveryStage::Released]);
    let page = f.projects().await;
    assert_eq!(
        selected(
            &page,
            ".delivery-stages select[name=release_source] option[selected]"
        ),
        ["none"]
    );
    assert_eq!(
        input_value(&page, ".delivery-stages input[name=required_environment]"),
        "prod-eu"
    );
    // A stages-only post (older form) keeps the sources.
    let body = form(&f.csrf, &[("stage", "in_pr")]);
    f.app
        .post_form(&f.path("delivery"), Some(&f.cookie), &body)
        .await;
    assert_eq!(f.settings().await.release_source, ReleaseSource::None);
}

/// A `github.com` project's Projects page, with the login cookie, CSRF token and project.
async fn github_fx() -> (App, String, String, Project) {
    let app = app().await;
    let cookie = app.login().await;
    let web = app.agent("github.com/acme/api", "mac", "claude-code").await;
    let project = app
        .state
        .store
        .get_project(web.agent.project_id.unwrap())
        .await
        .unwrap()
        .unwrap();
    let csrf = csrf_for(&app, &cookie).await;
    (app, cookie, csrf, project)
}

#[tokio::test]
async fn github_sources_shown_for_github_keys() {
    let (app, cookie, csrf, project) = github_fx().await;
    let page = app
        .get(&format!("/ui/projects/{}", project.id), Some(&cookie))
        .await;
    assert_eq!(
        select_texts(&page, ".delivery-stages select[name=release_source] option"),
        ["GitHub releases", "GitHub tags", "Generic only", "None"]
    );
    assert_eq!(
        selected(
            &page,
            ".delivery-stages select[name=release_source] option[selected]"
        ),
        ["github_releases"]
    );
    assert_eq!(
        select_texts(&page, ".delivery-stages select[name=deploy_source] option"),
        ["GitHub deployments", "Generic only", "None"]
    );
    assert_eq!(
        input_value(&page, ".delivery-stages input[name=tag_pattern]"),
        ""
    );
    let body = form(
        &csrf,
        &[
            ("stage", "in_pr"),
            ("stage", "merged"),
            ("stage", "released"),
            ("release_source", "github_tags"),
            ("tag_pattern", "web-v*"),
            ("deploy_source", "github_deployments"),
            ("required_environment", "production"),
        ],
    );
    let path = format!("/ui/projects/{}/delivery", project.id);
    let r = app.post_form(&path, Some(&cookie), &body).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let d = app.state.delivery.settings(&project).await.unwrap();
    assert_eq!(d.release_source, ReleaseSource::GithubTags);
    assert_eq!(d.tag_pattern.as_deref(), Some("web-v*"));
    assert_eq!(d.deploy_source, DeploySource::GithubDeployments);
    let page = app
        .get(&format!("/ui/projects/{}", project.id), Some(&cookie))
        .await;
    assert_eq!(
        input_value(&page, ".delivery-stages input[name=tag_pattern]"),
        "web-v*"
    );
    // A blank prefix clears it; a form without the field keeps it.
    let body = form(
        &csrf,
        &[("stage", "in_pr"), ("release_source", "github_releases")],
    );
    app.post_form(&path, Some(&cookie), &body).await;
    let d = app.state.delivery.settings(&project).await.unwrap();
    assert_eq!(d.tag_pattern.as_deref(), Some("web-v*"));
    let body = form(&csrf, &[("stage", "in_pr"), ("tag_pattern", " ")]);
    app.post_form(&path, Some(&cookie), &body).await;
    let d = app.state.delivery.settings(&project).await.unwrap();
    assert_eq!(d.tag_pattern, None);
    assert_eq!(d.release_source, ReleaseSource::GithubReleases);
}

#[tokio::test]
async fn github_sources_hidden_and_refused_elsewhere() {
    let f = fx(app().await).await;
    let page = f.projects().await;
    assert_eq!(
        select_texts(&page, ".delivery-stages select[name=release_source] option"),
        ["Generic only", "None"]
    );
    assert_eq!(
        select_texts(&page, ".delivery-stages select[name=deploy_source] option"),
        ["Generic only", "None"]
    );
    let prefix = Selector::parse(".delivery-stages input[name=tag_pattern]").unwrap();
    assert_eq!(page.html().select(&prefix).count(), 0);
    for (field, value) in [
        ("release_source", "github_releases"),
        ("release_source", "github_tags"),
        ("deploy_source", "github_deployments"),
    ] {
        let body = form(&f.csrf, &[("stage", "in_pr"), (field, value)]);
        let r = f
            .app
            .post_form(&f.path("delivery"), Some(&f.cookie), &body)
            .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{field}={value}");
    }
    let d = f.settings().await;
    assert_eq!(d.release_source, ReleaseSource::Generic);
    assert_eq!(d.deploy_source, DeploySource::Generic);
}

#[tokio::test]
async fn tag_prefix_validated() {
    let (app, cookie, csrf, project) = github_fx().await;
    let path = format!("/ui/projects/{}/delivery", project.id);
    let long = format!("{}*", "v".repeat(64));
    for bad in ["v*1", "*v", "v 1*", "v?*", "**", long.as_str()] {
        let body = form(
            &csrf,
            &[
                ("stage", "in_pr"),
                ("release_source", "github_tags"),
                ("tag_pattern", bad),
            ],
        );
        let r = app.post_form(&path, Some(&cookie), &body).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{bad:?}");
        assert!(r.body.contains("prefix"), "{}", r.body);
    }
    let d = app.state.delivery.settings(&project).await.unwrap();
    assert_eq!(
        d.release_source,
        ReleaseSource::GithubReleases,
        "nothing saved"
    );
    assert_eq!(d.tag_pattern, None);
    for good in ["v*", "web-v*", "release/2026.*", "stable", "*"] {
        let body = form(
            &csrf,
            &[
                ("stage", "in_pr"),
                ("release_source", "github_tags"),
                ("tag_pattern", good),
            ],
        );
        let r = app.post_form(&path, Some(&cookie), &body).await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{good:?}: {}", r.body);
        let d = app.state.delivery.settings(&project).await.unwrap();
        assert_eq!(d.tag_pattern.as_deref(), Some(good));
    }
}

#[tokio::test]
async fn environment_validated() {
    let f = fx(app().await).await;
    for bad in ["prod/eu", ""] {
        let body = form(
            &f.csrf,
            &[
                ("stage", "in_pr"),
                ("release_source", "generic"),
                ("deploy_source", "generic"),
                ("required_environment", bad),
            ],
        );
        let r = f
            .app
            .post_form(&f.path("delivery"), Some(&f.cookie), &body)
            .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{bad:?}");
        assert!(r.body.contains("environment"), "{}", r.body);
    }
    let body = form(&f.csrf, &[("release_source", "github_deployments")]);
    let r = f
        .app
        .post_form(&f.path("delivery"), Some(&f.cookie), &body)
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(f.settings().await.required_environment, "production");
}

#[tokio::test]
async fn secret_shown_once() {
    let f = fx(keyed_app().await).await;
    let page = f.projects().await;
    assert_eq!(
        select_texts(&page, ".delivery-webhook button"),
        ["Create signing secret"]
    );
    let r = f
        .app
        .post_form(&f.path("hook"), Some(&f.cookie), &form(&f.csrf, &[]))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let secret = select_texts(&r, ".webhook-secret code")[0].clone();
    assert!(secret.starts_with("axd_"), "{secret}");
    let url = select_texts(&r, ".webhook-url code")[0].clone();
    assert!(
        url.starts_with("https://axle.example.com/hooks/delivery/"),
        "{url}"
    );
    assert!(r.text().contains("Copy it now; it is not shown again."));
    let fp = axle::delivery::seal::fingerprint(&secret);
    // A reload shows only the fingerprint.
    let page = f.projects().await;
    assert!(!page.body.contains(&secret));
    assert!(page.text().contains(&fp), "{}", page.body);
    assert!(page.text().contains(&url));
    // Rotate and Delete are dialogs that say what happens before the POST.
    assert_eq!(
        select_texts(&page, ".delivery-webhook button[data-dialog-open]"),
        ["Rotate secret…", "Delete webhook…"]
    );
    let rotate = format!("rotate-{}", f.project.id);
    assert_eq!(
        select_texts(&page, &format!("dialog#{rotate} form button[type=submit]")),
        ["Rotate secret"]
    );
    assert!(
        select_texts(&page, &format!("dialog#{rotate} .dialog-consequence"))[0]
            .contains("refused until AXL_DELIVERY_SECRET is updated")
    );
    let delete = format!("delete-hook-{}", f.project.id);
    let actions: Vec<String> = page
        .html()
        .select(&Selector::parse(&format!("dialog#{delete} form")).unwrap())
        .map(|f| f.value().attr("action").unwrap().to_string())
        .collect();
    assert_eq!(actions, [f.path("hook/delete")]);
}

#[tokio::test]
async fn webhook_block_hidden_without_key() {
    let f = fx(app().await).await;
    let page = f.projects().await;
    assert!(
        page.text()
            .contains("Webhooks need AXL_SECRET_KEY on the server.")
    );
    assert!(select_texts(&page, ".delivery-webhook button").is_empty());
    let r = f
        .app
        .post_form(&f.path("hook"), Some(&f.cookie), &form(&f.csrf, &[]))
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(r.body.contains("AXL_SECRET_KEY"));
}

#[tokio::test]
async fn rotate_and_delete_csrf() {
    let f = fx(keyed_app().await).await;
    for tail in ["hook", "hook/rotate", "hook/delete"] {
        let r = f.app.post_form(&f.path(tail), Some(&f.cookie), "").await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{tail}");
    }
    assert!(
        f.app
            .state
            .store
            .hook_for_project(f.project.id)
            .await
            .unwrap()
            .is_none()
    );
    let first = f
        .app
        .post_form(&f.path("hook"), Some(&f.cookie), &form(&f.csrf, &[]))
        .await;
    let first = select_texts(&first, ".webhook-secret code")[0].clone();
    let url = select_texts(&f.projects().await, ".webhook-url code")[0].clone();
    let rotated = f
        .app
        .post_form(&f.path("hook/rotate"), Some(&f.cookie), &form(&f.csrf, &[]))
        .await;
    assert_eq!(rotated.status, StatusCode::OK);
    let second = select_texts(&rotated, ".webhook-secret code")[0].clone();
    assert_ne!(second, first);
    assert_eq!(select_texts(&rotated, ".webhook-url code")[0], url);
    let deleted = f
        .app
        .post_form(&f.path("hook/delete"), Some(&f.cookie), &form(&f.csrf, &[]))
        .await;
    assert_eq!(deleted.status, StatusCode::SEE_OTHER);
    assert!(
        f.app
            .state
            .store
            .hook_for_project(f.project.id)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        select_texts(&f.projects().await, ".delivery-webhook button"),
        ["Create signing secret"]
    );
}

#[tokio::test]
async fn signal_log_shows_outcome() {
    let f = fx(app().await).await;
    f.deploy("prod", "v1.4.2").await;
    let page = f.projects().await;
    let rows = select_texts(&page, ".signal-log li");
    assert_eq!(rows.len(), 1, "{}", page.body);
    let row = &rows[0];
    for word in [
        "deployed",
        "v1.4.2",
        "prod",
        "webhook",
        "unmatched",
        "0 tasks",
    ] {
        assert!(row.contains(word), "{word} in {row}");
    }
}

#[tokio::test]
async fn release_and_deploy_chips() {
    let f = fx(app().await).await;
    let task = f.delivering("Ship it", 1).await;
    f.release("v1.4.2", &task).await;
    f.deploy("staging", "v1.4.2").await;
    let board = f.app.get("/ui/board", Some(&f.cookie)).await;
    let card = format!("#task-{} ", task.id);
    let release = format!("{card}a[data-chip=release]");
    assert_eq!(select_texts(&board, &release), ["v1.4.2"]);
    assert_eq!(
        href_of(&board, &release),
        "https://ci.example.com/release/v1.4.2"
    );
    let sel = Selector::parse(&release).unwrap();
    let html = board.html();
    let a = html.select(&sel).next().unwrap();
    assert_eq!(a.value().attr("rel"), Some("noopener noreferrer"));
    assert_eq!(
        select_texts(&board, &format!("{card}[data-chip=deployed-other]")),
        ["deployed staging"]
    );
    // Deployed to production: the chip names it with its age and links the deploy.
    f.app.clock.advance(time::Duration::minutes(20));
    f.deploy("production", "v1.4.2").await;
    let page = f
        .app
        .get(&format!("/ui/tasks/{}/card", task.id), Some(&f.cookie))
        .await;
    let deployed = "a[data-chip=deployed]";
    assert_eq!(
        select_texts(&page, deployed),
        ["deployed production 0s ago"]
    );
    assert_eq!(
        href_of(&page, deployed),
        "https://ci.example.com/deploy/production"
    );
    assert!(select_texts(&page, "[data-chip=deployed-other]").is_empty());
    // The timeline names the version, the environment and links them.
    let page = f
        .app
        .get(&format!("/ui/tasks/{}", task.id), Some(&f.cookie))
        .await;
    let rows = select_texts(&page, ".stage-row");
    let released = rows.iter().find(|r| r.starts_with("Released")).unwrap();
    assert!(released.contains("v1.4.2"), "{released}");
    let deployed = rows.iter().find(|r| r.starts_with("Deployed")).unwrap();
    assert!(deployed.contains("production v1.4.2"), "{deployed}");
    assert_eq!(
        href_of(&page, ".stage-row[data-stage=deployed] a.signal-link"),
        "https://ci.example.com/deploy/production"
    );
    // The staging deploy is in the history.
    assert!(
        page.text().contains("deployed to staging (v1.4.2)"),
        "{}",
        page.body
    );
}

#[tokio::test]
async fn version_rendered_as_text() {
    let f = fx(app().await).await;
    let task = f.delivering("Ship it", 1).await;
    // Stored text that never passed the field rules (an older row, another source).
    f.app
        .state
        .store
        .advance_stage(&axle::store::StageMove {
            task: task.id,
            to: DeliveryStage::Released,
            implied: vec![DeliveryStage::Merged],
            signal_id: None,
            detail: Some(serde_json::json!({
                "version": "<b>v1</b>",
                "url": "javascript:alert(1)",
            })),
            actor: Actor::Human,
            token: None,
            now: axle::clock::Clock::now(&*f.app.clock),
            unblock: None,
        })
        .await
        .unwrap()
        .unwrap();
    let board = f.app.get("/ui/board", Some(&f.cookie)).await;
    assert!(!board.body.contains("<b>v1</b>"));
    assert!(
        board.body.contains("&#60;b&#62;v1&#60;/b&#62;"),
        "{}",
        board.body
    );
    // A URL that is not https is not linked.
    assert!(!board.body.contains("javascript:"));
    let chip = format!("#task-{} [data-chip=release]", task.id);
    assert_eq!(select_texts(&board, &chip), ["<b>v1</b>"]);
}

#[tokio::test]
async fn webhook_without_public_url_keeps_page() {
    // Bound beyond loopback with no AXL_PUBLIC_URL: the server cannot tell the hook's URL.
    let app = app_with(|c| {
        c.secret_key = Some(axle::delivery::seal::SecretKey::from_base64(KEY_B64).unwrap());
        c.public_url = None;
        c.bind = "0.0.0.0:7420".parse().unwrap();
    })
    .await;
    let f = fx(app).await;
    f.app
        .state
        .store
        .put_hook(&axle::store::DeliveryHook {
            project_id: f.project.id,
            hook_id: "0123456789abcdef0123456789abcdef".into(),
            secret_sealed: vec![0; 40],
            secret_fingerprint: "ba7816bf".into(),
            created_at: axle::clock::Clock::now(&*f.app.clock),
            rotated_at: None,
        })
        .await
        .unwrap();
    let page = f.projects().await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(
        page.text()
            .contains("Set AXL_PUBLIC_URL to show the webhook URL.")
    );
    assert!(page.text().contains("ba7816bf"));
    // Creating one says why it cannot, without failing the page.
    let r = f
        .app
        .post_form(&f.path("hook/rotate"), Some(&f.cookie), &form(&f.csrf, &[]))
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(r.body.contains("AXL_PUBLIC_URL"), "{}", r.body);
}

/// axl-b6f193f4: a delivering task with a done subtask (a review task) that a release
/// finishes keeps its version: the parent rule closes it at its project's last stage, and
/// the Done card still shows the release chip.
#[tokio::test]
async fn release_chip_on_parent_closed_by_release() {
    let f = fx(app().await).await;
    f.app
        .state
        .delivery
        .set_stages(
            &f.project,
            vec![
                DeliveryStage::InPr,
                DeliveryStage::Merged,
                DeliveryStage::Released,
            ],
        )
        .await
        .unwrap();
    let task = f.delivering("Ship it", 1).await;
    // A subtask added while it delivers, then finished (no PR of its own).
    let child = f.app.task(&f.web, "Review it", Some(task.id)).await;
    f.app.claim(&f.web, child.id).await;
    f.app
        .state
        .tasks
        .complete(
            &f.web,
            child.id,
            Completion {
                summary: "reviewed".into(),
                ..Completion::default()
            },
        )
        .await
        .unwrap();
    f.release("v1.4.2", &task).await;
    let after = f.app.state.store.get_task(task.id).await.unwrap().unwrap();
    assert_eq!(after.status, axle::domain::TaskStatus::Done);
    assert_eq!(
        after.delivery_stage,
        Some(DeliveryStage::Released),
        "the release closed it, so its stage is Released"
    );
    let board = f.app.get("/ui/board", Some(&f.cookie)).await;
    let chip = format!("#task-{} [data-chip=release]", task.id);
    assert_eq!(select_texts(&board, &chip), ["v1.4.2"], "{}", board.body);
}

impl Fx {
    /// A subtask of `parent` with PR `!n`, completed into `delivering`.
    async fn delivering_subtask(&self, parent: &Task, title: &str, n: u32) -> Task {
        let task = self.app.task(&self.web, title, Some(parent.id)).await;
        self.app.claim(&self.web, task.id).await;
        self.app
            .state
            .delivery
            .link_pr(
                Caller::Agent(&self.web),
                task.id,
                &format!("https://{WEB}/-/merge_requests/{n}"),
            )
            .await
            .unwrap();
        self.app
            .state
            .tasks
            .complete(
                &self.web,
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
}

/// axl-b6f193f4: the board shows top-level cards only, so a parent's card names the versions
/// its subtasks were released in: newest first, one per version, two and "and N more".
#[tokio::test]
async fn parent_card_shows_subtask_versions() {
    let f = fx(app().await).await;
    let parent = f.app.task(&f.web, "Epic", None).await;
    f.app.claim(&f.web, parent.id).await;
    for (i, version) in ["v0.1.7", "v0.1.8", "v0.1.9", "v0.1.9"]
        .into_iter()
        .enumerate()
    {
        let n = 10 + i as u32;
        let child = f.delivering_subtask(&parent, &format!("Part {n}"), n).await;
        f.app.clock.advance(time::Duration::minutes(5));
        f.release(version, &child).await;
    }
    let want = ["v0.1.9 (subtask)", "v0.1.8 (subtask)", "and 1 more"];
    let chip = format!("#task-{} [data-chip=subtask-release]", parent.id);
    let board = f.app.get("/ui/board", Some(&f.cookie)).await;
    assert_eq!(select_texts(&board, &chip), want, "{}", board.body);
    assert_eq!(
        href_of(&board, &format!("{chip}[href]")),
        "https://ci.example.com/release/v0.1.9"
    );
    // The card fragment a live update re-fetches says the same.
    let card = f
        .app
        .get(&format!("/ui/tasks/{}/card", parent.id), Some(&f.cookie))
        .await;
    assert_eq!(select_texts(&card, &chip), want, "{}", card.body);
    // The task page names each subtask's version in its subtask list.
    let page = f
        .app
        .get(&format!("/ui/tasks/{}", parent.id), Some(&f.cookie))
        .await;
    let mut released = select_texts(&page, ".child-list [data-chip=release]");
    released.sort();
    assert_eq!(
        released,
        [
            "released v0.1.7",
            "released v0.1.8",
            "released v0.1.9",
            "released v0.1.9"
        ],
        "{}",
        page.body
    );
}

/// A subtask released in the parent's own version adds no chip: the release chip says it.
#[tokio::test]
async fn subtask_version_same_as_parent_shows_once() {
    let f = fx(app().await).await;
    let parent = f.delivering("Epic", 1).await;
    let child = f.delivering_subtask(&parent, "Part", 2).await;
    f.release("v2.0.0", &child).await;
    f.release("v2.0.0", &parent).await;
    let board = f.app.get("/ui/board", Some(&f.cookie)).await;
    let card = format!("#task-{} ", parent.id);
    assert_eq!(
        select_texts(&board, &format!("{card}[data-chip=release]")),
        ["v2.0.0"],
        "{}",
        board.body
    );
    assert!(
        select_texts(&board, &format!("{card}[data-chip=subtask-release]")).is_empty(),
        "{}",
        board.body
    );
}
