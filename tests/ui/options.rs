//! Server search for pickers (`GET /ui/options/{kind}`, `ui::options`): signed in only,
//! scoped like a page, ranked, capped, escaped, and wired as `data-picker-src` on the pickers
//! over lists that grow.

use super::*;
use axle::domain::ProjectId;

const WEB: &str = "github.com/acme/web";

/// `(value, label, group)` of every option in a fragment.
fn options(page: &Page) -> Vec<(String, String, Option<String>)> {
    let doc = Html::parse_fragment(&page.body);
    doc.select(&Selector::parse("option").unwrap())
        .map(|o| {
            let group = o
                .parent()
                .and_then(scraper::ElementRef::wrap)
                .filter(|p| p.value().name() == "optgroup")
                .and_then(|p| p.value().attr("label").map(str::to_string));
            (
                o.value().attr("value").unwrap_or_default().to_string(),
                o.text().collect::<String>(),
                group,
            )
        })
        .collect()
}

fn values(page: &Page) -> Vec<String> {
    options(page).into_iter().map(|(v, _, _)| v).collect()
}

async fn fetch(app: &App, cookie: &str, path: &str) -> Page {
    let page = app.get(path, Some(cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{path}: {}", page.body);
    assert!(
        !page.body.contains("<html") && !page.body.contains("<body"),
        "a fragment, not a page: {}",
        page.body
    );
    page
}

/// `cookie` with `project` remembered as the scope.
pub(super) async fn scoped(app: &App, cookie: &str, project: ProjectId) -> String {
    let csrf = csrf_for(app, cookie).await;
    let (_, cookies) = super::nav::post_cookies(
        app,
        "/ui/scope",
        cookie,
        &form(&csrf, &[("project", &project.to_string())]),
        "http://localhost/ui/board",
    )
    .await;
    format!("{cookie}; {}", super::nav::scope_pair(&cookies))
}

#[tokio::test]
async fn every_option_list_needs_a_session() {
    let app = app().await;
    for kind in ["agents", "recipients", "tasks", "repos", "projects"] {
        let path = format!("/ui/options/{kind}?q=a");
        let page = app.get(&path, None).await;
        assert_eq!(page.status, StatusCode::SEE_OTHER, "{path}");
        assert_eq!(page.location.as_deref(), Some("/ui/login"), "{path}");
        assert!(!page.body.contains("<option"), "{path}");
    }
    let cookie = app.login().await;
    let page = app.get("/ui/options/secrets?q=a", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn agents_are_grouped_by_project_ranked_and_scoped() {
    let app = app().await;
    let infra = app.agent(INFRA, "mac-studio", "claude-code").await;
    let web = app.agent(WEB, "studio-2", "codex").await;
    let cookie = app.login().await;

    // Blank text lists them; "studio" starts `web`'s host, so it ranks first.
    let page = fetch(&app, &cookie, "/ui/options/agents?project=&q=").await;
    assert_eq!(page.body.matches("<option").count(), 2, "{}", page.body);
    let page = fetch(&app, &cookie, "/ui/options/agents?project=&q=STUDIO").await;
    assert_eq!(
        options(&page),
        [
            (
                web.agent.id.to_string(),
                "codex@studio-2".into(),
                Some("acme/web".into())
            ),
            (
                infra.agent.id.to_string(),
                "claude-code@mac-studio".into(),
                Some("acme/platform-infra".into())
            ),
        ]
    );

    // No `project`: the remembered scope; `project=` blank: every project; a project by key.
    let in_infra = scoped(&app, &cookie, infra.agent.project_id.unwrap()).await;
    let page = fetch(&app, &in_infra, "/ui/options/agents?q=studio").await;
    assert_eq!(values(&page), [infra.agent.id.to_string()]);
    let page = fetch(&app, &in_infra, "/ui/options/agents?project=&q=studio").await;
    assert_eq!(values(&page).len(), 2);
    let page = fetch(
        &app,
        &cookie,
        &format!("/ui/options/agents?project={WEB}&q="),
    )
    .await;
    assert_eq!(values(&page), [web.agent.id.to_string()]);
    // A project that does not exist matches nothing.
    let page = fetch(&app, &cookie, "/ui/options/agents?project=nope&q=").await;
    assert_eq!(page.body.trim(), "");

    // The limit.
    let page = fetch(&app, &cookie, "/ui/options/agents?project=&q=&limit=1").await;
    assert_eq!(values(&page).len(), 1);
}

#[tokio::test]
async fn recipients_offer_projects_then_agents_as_compose_values() {
    let app = app().await;
    let infra = app.agent(INFRA, "mbp", "claude-code").await;
    app.agent(WEB, "studio", "codex").await;
    let cookie = app.login().await;

    let page = fetch(&app, &cookie, "/ui/options/recipients?project=&q=infra").await;
    let pid = infra.agent.project_id.unwrap();
    assert_eq!(
        options(&page),
        [
            (
                format!("project:{pid}"),
                "acme/platform-infra".into(),
                Some("Everyone in a project".into())
            ),
            (
                format!("agent:{}", infra.agent.id),
                "claude-code@mbp · acme/platform-infra".into(),
                Some("An agent".into())
            ),
        ]
    );
}

#[tokio::test]
async fn tasks_rank_prefixes_then_recent_and_respect_scope_limit_and_exclude() {
    let app = app().await;
    let infra = app.agent(INFRA, "mbp", "claude-code").await;
    let web = app.agent(WEB, "studio", "codex").await;
    let fix = app.task(&infra, "Fix the deploy", None).await;
    app.clock.advance(time::Duration::minutes(1));
    let docs = app.task(&infra, "Deploy the docs", None).await;
    app.clock.advance(time::Duration::minutes(1));
    let other = app.task(&web, "Web deploy", None).await;
    let cookie = app.login().await;

    let page = fetch(&app, &cookie, "/ui/options/tasks?project=&q=deploy").await;
    assert_eq!(
        values(&page),
        [docs.id, other.id, fix.id].map(|t| t.to_string())
    );
    let (_, label, group) = &options(&page)[0];
    assert_eq!(
        label,
        &format!(
            "Deploy the docs ({}, open)",
            axle::domain::short_id(docs.id)
        )
    );
    assert_eq!(group.as_deref(), Some("acme/platform-infra"));

    // The remembered scope narrows; `exclude` leaves the page's own task out; `limit` caps.
    let in_infra = scoped(&app, &cookie, infra.agent.project_id.unwrap()).await;
    let page = fetch(&app, &in_infra, "/ui/options/tasks?q=deploy").await;
    assert_eq!(values(&page), [docs.id, fix.id].map(|t| t.to_string()));
    let page = fetch(
        &app,
        &cookie,
        &format!("/ui/options/tasks?project=&exclude={}&q=deploy", docs.id),
    )
    .await;
    assert_eq!(values(&page), [other.id, fix.id].map(|t| t.to_string()));
    let page = fetch(&app, &cookie, "/ui/options/tasks?project=&limit=1&q=").await;
    assert_eq!(values(&page), [other.id.to_string()]);

    // A short id, and a pasted link (only within the scope).
    let short = axle::domain::short_id(fix.id);
    let page = fetch(
        &app,
        &cookie,
        &format!("/ui/options/tasks?project=&q={short}"),
    )
    .await;
    assert_eq!(values(&page)[0], fix.id.to_string());
    let link = format!("http://localhost/ui/tasks/{}", other.id);
    let q: String = url::form_urlencoded::byte_serialize(link.as_bytes()).collect();
    let page = fetch(&app, &cookie, &format!("/ui/options/tasks?project=&q={q}")).await;
    assert_eq!(values(&page), [other.id.to_string()]);
    let page = fetch(&app, &in_infra, &format!("/ui/options/tasks?q={q}")).await;
    assert!(!values(&page).contains(&other.id.to_string()));
}

#[tokio::test]
async fn option_labels_and_groups_are_escaped() {
    let app = app().await;
    let infra = app.agent(INFRA, "mbp", "claude-code").await;
    app.task(&infra, "<script>alert(1)</script> & \"quoted\"", None)
        .await;
    let pid = infra.agent.project_id.unwrap();
    app.state
        .store
        .rename_project(pid, "<b>Infra</b>")
        .await
        .unwrap();
    let cookie = app.login().await;

    for path in [
        "/ui/options/tasks?project=&q=%3Cscript",
        "/ui/options/projects?q=%3Cb",
        "/ui/options/agents?project=&q=",
    ] {
        let page = fetch(&app, &cookie, path).await;
        assert!(!page.body.contains("<script"), "{path}: {}", page.body);
        assert!(!page.body.contains("<b>"), "{path}: {}", page.body);
        assert_eq!(page.body.matches("<option").count(), 1, "{path}");
    }
    let page = fetch(&app, &cookie, "/ui/options/tasks?project=&q=%3Cscript").await;
    assert!(page.body.contains("&#60;script&#62;"), "{}", page.body);
    assert!(
        page.body.contains("label=\"&#60;b&#62;Infra&#60;/b&#62;\""),
        "{}",
        page.body
    );
    let doc = Html::parse_fragment(&page.body);
    let group = doc
        .select(&Selector::parse("optgroup").unwrap())
        .next()
        .and_then(|g| g.value().attr("label").map(str::to_string));
    assert_eq!(group.as_deref(), Some("<b>Infra</b>"));
    assert!(
        options(&page)[0]
            .1
            .starts_with("<script>alert(1)</script> & \"quoted\"")
    );
}

#[tokio::test]
async fn projects_and_repos_fold_accents_like_the_picker() {
    let app = app().await;
    let now = datetime!(2026-11-27 9:00 UTC);
    let store = &app.state.store;
    store
        .upsert_project("github.com/reyem/senal", "Señal", now)
        .await
        .unwrap();
    store
        .upsert_project(
            "github.com/acme/web",
            "Web",
            now + time::Duration::seconds(1),
        )
        .await
        .unwrap();
    store
        .upsert_project("local/mbp/scratch", "Scratch", now)
        .await
        .unwrap();
    // Two projects in one monorepo share its repository (`repo_of_key`), listed once.
    for (key, name) in [
        ("github.com/Acme/Mono/web", "Mono web"),
        ("github.com/acme/mono/api", "Mono api"),
    ] {
        store
            .upsert_project(key, name, now - time::Duration::seconds(1))
            .await
            .unwrap();
    }
    let cookie = app.login().await;

    let page = fetch(&app, &cookie, "/ui/options/projects?q=SENAL").await;
    let found = options(&page);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].1, "reyem › Señal");
    let page = fetch(&app, &cookie, "/ui/options/projects?q=se%C3%B1").await;
    assert_eq!(options(&page).len(), 1, "accents typed match too");

    // Repositories are the projects' `owner/name`, newest first; local projects have none.
    let page = fetch(&app, &cookie, "/ui/options/repos?q=").await;
    assert_eq!(values(&page), ["acme/web", "reyem/senal", "acme/mono"]);
    let page = fetch(&app, &cookie, "/ui/options/repos?q=mono").await;
    assert_eq!(values(&page), ["acme/mono"]);
    let page = fetch(&app, &cookie, "/ui/options/repos?q=SE%C3%91").await;
    assert_eq!(values(&page), ["reyem/senal"]);
    let page = fetch(&app, &cookie, "/ui/options/repos?q=zzz").await;
    assert_eq!(page.body.trim(), "");
}

#[tokio::test]
async fn pickers_over_growing_lists_search_the_server() {
    let app = app().await;
    let infra = app.agent(INFRA, "mbp", "claude-code").await;
    let task = app.task(&infra, "Parent me", None).await;
    let other = app.task(&infra, "Another", None).await;
    let cookie = app.login().await;

    let usage = app.get("/ui/usage", Some(&cookie)).await;
    assert_eq!(
        usage.attrs("select#usage-agent", "data-picker-src"),
        ["/ui/options/agents?project=&q="]
    );
    let activity = app.get("/ui/activity", Some(&cookie)).await;
    assert_eq!(
        activity.attrs("select#compose-to", "data-picker-src"),
        ["/ui/options/recipients?project=&q="]
    );
    let engine = app
        .get("/ui/engine/activity?repo=acme/elsewhere", Some(&cookie))
        .await;
    assert_eq!(engine.status, StatusCode::OK, "{}", engine.body);
    assert_eq!(
        engine.attrs("select#engine-repo", "data-picker-src"),
        ["/ui/options/repos?q="]
    );
    // "Any repository" and the chosen one (no project has it); typing searches the rest.
    assert_eq!(
        engine.attrs("select#engine-repo option", "value"),
        ["", "acme/elsewhere"]
    );
    assert_eq!(
        engine.attrs("select#engine-repo option[selected]", "value"),
        ["acme/elsewhere"]
    );

    // The task page's Link a task and Move under a parent pickers: required, only a blank
    // placeholder until you type (the server search leaves the page's own task out).
    let page = app
        .get(&format!("/ui/tasks/{}", task.id), Some(&cookie))
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let src = format!("/ui/options/tasks?project=&exclude={}&q=", task.id);
    for id in ["related-task", "move-parent"] {
        let css = format!("select#{id}");
        assert_eq!(
            page.attrs(&css, "data-picker-src"),
            std::slice::from_ref(&src),
            "{id}"
        );
        assert_eq!(page.attrs(&css, "required").len(), 1, "{id}");
        let values = page.attrs(&format!("{css} option"), "value");
        assert_eq!(values, [""], "{id}");
        assert_eq!(
            page.attrs(&format!("{css} option[selected]"), "value"),
            [""],
            "{id}: nothing chosen yet"
        );
    }
    // Its server search offers the other tasks, never the page's own.
    let page = fetch(&app, &cookie, &src).await;
    assert_eq!(values(&page), [other.id.to_string()]);
}
