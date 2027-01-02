//! Projects (UI rework 5/6): the list with each project's state, the detail page with its
//! sections, the dialogs for short acts (with and without script), deep links, and the
//! adopt notice ("Move tasks and history to it") and "Move into another project…" on both
//! pages.

use super::*;
use crate::github_stub::{GithubStub, StubResponse};

const WEB: &str = "github.com/acme/web-app";

fn detail(id: impl std::fmt::Display) -> String {
    format!("/ui/projects/{id}")
}

#[tokio::test]
async fn the_list_gives_each_project_its_state_and_opens_its_page() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let web = app.agent(WEB, "mac", "codex").await;
    app.task(&infra, "Rotate the certs", None).await;
    let claimed = app.task(&infra, "Patch the kernel", None).await;
    app.claim(&infra, claimed.id).await;
    let id = infra.agent.project_id.unwrap();
    let project = app.state.store.get_project(id).await.unwrap().unwrap();
    app.state
        .delivery
        .set_stages(
            &project,
            vec![
                axle::domain::DeliveryStage::InPr,
                axle::domain::DeliveryStage::Merged,
            ],
        )
        .await
        .unwrap();

    let page = app.get("/ui/projects", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let row = format!("#project-{id}");
    // The name opens the page; so does the labelled Open link at the end of the row.
    assert_eq!(
        page.attrs(&format!("{row} a.row-title"), "href"),
        [detail(id)]
    );
    assert_eq!(
        select_texts(&page, &format!("{row} a.row-open")),
        ["Open acme/platform-infra →"]
    );
    // Tasks by state, each a word with its glyph and a link to the board.
    let counts = select_texts(&page, &format!("{row} .project-count"));
    assert!(counts.contains(&"open 1".to_string()), "{counts:?}");
    assert!(counts.contains(&"claimed 1".to_string()), "{counts:?}");
    assert!(counts.contains(&"blocked 0".to_string()), "{counts:?}");
    assert_eq!(
        page.attrs(&format!("{row} .project-count[data-count=open]"), "href"),
        [format!("/ui/board?project={id}&expand=open")]
    );
    let facts = select_texts(&page, &format!("{row} .project-fact"));
    assert_eq!(facts.len(), 4, "{facts:?}");
    assert_eq!(facts[0], "Stages: In PR · Merged");
    assert_eq!(facts[1], "Autonomy: off");
    assert!(facts[2].starts_with("Delivery: "), "{facts:?}");
    assert_eq!(facts[3], "Auto-start peer requests: off");
    let web_row = format!("#project-{}", web.agent.project_id.unwrap());
    assert_eq!(
        select_texts(&page, &format!("{web_row} [data-fact=stages]")),
        ["Stages: off"]
    );
    // No disclosures on the list: the forms live on each project's page.
    assert!(select_texts(&page, "details:not(.more):not(.key)").is_empty());
    assert!(select_texts(&page, ".delivery-stages, .autonomy-panel").is_empty());
}

#[tokio::test]
async fn search_narrows_the_list_with_and_without_script() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    app.agent(WEB, "mac", "codex").await;
    let page = app.get("/ui/projects", Some(&cookie)).await;
    // With script the box filters the list in place by each row's data-search ...
    assert_eq!(
        page.attrs("input#projects-q", "data-filter-list"),
        ["project-list"]
    );
    // Enter filters in place too: the form is not boosted, so htmx does not swap the
    // page for the server-filtered `?q=` list (which clearing the box could not undo).
    assert_eq!(
        page.attrs("form.list-search:has(#projects-q)", "hx-boost"),
        ["false"]
    );
    let searchable = page.attrs("#project-list > li", "data-search");
    assert_eq!(searchable.len(), 2);
    assert!(
        searchable.iter().any(|s| s.contains(INFRA)),
        "{searchable:?}"
    );
    // ... and without it the form asks the server (`?q=`).
    let narrowed = app.get("/ui/projects?q=INFRA", Some(&cookie)).await;
    assert_eq!(
        narrowed.attrs("#project-list > li", "id"),
        [format!("project-{}", infra.agent.project_id.unwrap())]
    );
    assert_eq!(select_texts(&narrowed, ".list-search a"), ["Show all 2"]);
    let none = app
        .get("/ui/projects?q=nothing-like-it", Some(&cookie))
        .await;
    assert!(select_texts(&none, "#project-list > li").is_empty());
    let empty = Selector::parse("[data-filter-empty=project-list]").unwrap();
    let html = none.html();
    let empty = html.select(&empty).next().unwrap();
    assert_eq!(empty.value().attr("hidden"), None, "says nothing matched");
    assert!(
        empty
            .text()
            .collect::<String>()
            .contains("No project matches \"nothing-like-it\"")
    );
}

#[tokio::test]
async fn the_page_has_every_section_and_links_out() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let id = infra.agent.project_id.unwrap();
    let page = app.get(&detail(id), Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(select_texts(&page, "h1"), ["acme/platform-infra"]);
    assert_eq!(
        page.attrs("nav.page-index a", "href"),
        [
            "#summary",
            "#knowledge",
            "#findings",
            "#docs",
            "#sources",
            "#delivery",
            "#webhook",
            "#autonomy",
            "#wake-ups",
            "#overrides"
        ]
    );
    for section in [
        "summary",
        "delivery",
        "webhook",
        "autonomy",
        "wake-ups",
        "overrides",
    ] {
        assert_eq!(
            select_texts(&page, &format!("h2#{section}")).len(),
            1,
            "{section}"
        );
    }
    assert_eq!(
        page.attrs(".project-actions a", "href"),
        [
            format!("/ui/board?project={id}"),
            format!("/ui/projects/{id}/jobs"),
            format!("/ui/settings?scope={id}")
        ]
    );
    assert_eq!(
        select_texts(&page, ".project-actions a"),
        [
            "Open board",
            "Standing jobs",
            "Settings for acme/platform-infra"
        ]
    );
    // The Autonomy section refreshes itself, and waits while a dialog in it is open.
    let panel = format!("#autonomy-{id}");
    assert_eq!(
        page.attrs(&panel, "hx-get"),
        [format!("/ui/projects/{id}/autonomy")]
    );
    assert!(page.attrs(&panel, "hx-trigger")[0].contains("axl:refresh"));
    assert_eq!(page.attrs(&panel, "data-keep-drafts").len(), 1);
    // No disclosures: only the no-script fallbacks of the dialogs, inside <noscript>.
    assert!(select_texts(&page, "details:not(.more):not(.key)").is_empty());
    for bad in [
        "/ui/projects/nope",
        "/ui/projects/0190b5a0-0000-7000-8000-000000000001",
    ] {
        assert_eq!(
            app.get(bad, Some(&cookie)).await.status,
            StatusCode::NOT_FOUND,
            "{bad}"
        );
    }
}

#[tokio::test]
async fn rename_is_a_dialog_that_works_without_script() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let id = infra.agent.project_id.unwrap();
    let csrf = csrf_for(&app, &cookie).await;
    let page = app.get(&detail(id), Some(&cookie)).await;
    let dialog = format!("rename-{id}");
    // With script: a labelled opener and a native <dialog> naming the consequence.
    assert_eq!(
        select_texts(&page, &format!("button[data-dialog-open={dialog}]")),
        ["Rename…"]
    );
    let form_sel = format!("dialog#{dialog} form");
    assert_eq!(
        page.attrs(&form_sel, "action"),
        [format!("/ui/projects/{id}/rename")]
    );
    assert_eq!(
        input_value(&page, &format!("{form_sel} input[name=display_name]")),
        "acme/platform-infra"
    );
    assert_eq!(
        select_texts(&page, &format!("dialog#{dialog} label")),
        ["Display name"]
    );
    assert!(
        select_texts(&page, &format!("dialog#{dialog} .dialog-consequence"))[0]
            .contains("The key (github.com/acme/platform-infra) stays as it is.")
    );
    // Without script: the same form in a disclosure (inside <noscript>).
    assert!(page.body.contains(&format!(
        "<label for=\"{dialog}-fallback\">Display name</label>"
    )));
    // Either way it posts the name and comes back to the page.
    let body = form(
        &csrf,
        &[("back", &detail(id)), ("display_name", "Infra as Code")],
    );
    let r = app
        .post_form(&format!("/ui/projects/{id}/rename"), Some(&cookie), &body)
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(r.location, Some(detail(id)));
    let page = app.get(&detail(id), Some(&cookie)).await;
    assert_eq!(select_texts(&page, "h1"), ["Infra as Code"]);
    // A back URL off the Projects pages is ignored.
    let body = form(&csrf, &[("back", "//evil.example/"), ("display_name", "x")]);
    let r = app
        .post_form(&format!("/ui/projects/{id}/rename"), Some(&cookie), &body)
        .await;
    assert_eq!(r.location.as_deref(), Some("/ui/projects"));
}

#[tokio::test]
async fn autonomy_off_is_a_dialog_in_the_live_section() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let id = infra.agent.project_id.unwrap();
    axle::service::settings::set(
        &*app.state.store,
        app.state.clock.now(),
        axle::settings::SettingScope::Project(id),
        "work.autonomy",
        &serde_json::json!("pickup"),
    )
    .await
    .unwrap();
    let page = app.get(&detail(id), Some(&cookie)).await;
    let dialog = format!("autonomy-off-{id}");
    assert_eq!(
        select_texts(&page, &format!("button[data-dialog-open={dialog}]")),
        ["Turn autonomy off…"]
    );
    assert_eq!(
        page.attrs(&format!("dialog#{dialog} form"), "action"),
        [format!("/ui/projects/{id}/autonomy/off")]
    );
    // The live fragment carries the same dialog.
    let frag = app
        .get(&format!("/ui/projects/{id}/autonomy"), Some(&cookie))
        .await;
    assert_eq!(
        frag.attrs(&format!("dialog#{dialog} form"), "action"),
        [format!("/ui/projects/{id}/autonomy/off")]
    );
}

#[tokio::test]
async fn deleting_the_webhook_returns_to_its_section() {
    let app = app_with(|c| {
        // Any 32 bytes, base64.
        c.secret_key = Some(
            axle::delivery::seal::SecretKey::from_base64(
                "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=",
            )
            .unwrap(),
        );
        c.public_url = Some("https://axle.example.com".into());
    })
    .await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let id = infra.agent.project_id.unwrap();
    let csrf = csrf_for(&app, &cookie).await;
    let made = app
        .post_form(
            &format!("/ui/projects/{id}/hook"),
            Some(&cookie),
            &form(&csrf, &[]),
        )
        .await;
    assert_eq!(made.status, StatusCode::OK, "{}", made.body);
    // The secret is shown on the project's page, once.
    assert_eq!(select_texts(&made, "h1"), ["acme/platform-infra"]);
    assert_eq!(select_texts(&made, ".webhook-secret code").len(), 1);
    let gone = app
        .post_form(
            &format!("/ui/projects/{id}/hook/delete"),
            Some(&cookie),
            &form(&csrf, &[]),
        )
        .await;
    assert_eq!(gone.status, StatusCode::SEE_OTHER);
    assert_eq!(gone.location, Some(format!("{}#webhook", detail(id))));
}

#[tokio::test]
async fn overrides_list_what_the_project_sets() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let id = infra.agent.project_id.unwrap();
    let page = app.get(&detail(id), Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, "nav.page-index a[href=\"#overrides\"] .count"),
        ["0"]
    );
    assert!(
        page.text()
            .contains("No overrides: every setting comes from your defaults.")
    );
    axle::service::settings::set(
        &*app.state.store,
        app.state.clock.now(),
        axle::settings::SettingScope::Project(id),
        "ui.board_column_cap",
        &serde_json::json!(6),
    )
    .await
    .unwrap();
    let page = app.get(&detail(id), Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, ".override-row .setting-value"),
        ["6 cards"]
    );
    assert_eq!(
        page.attrs(".override-row a", "href"),
        [format!(
            "/ui/settings?scope={id}#setting-ui.board_column_cap"
        )]
    );
}

/// The hard requirement: a local project whose folder found its git remote offers "Move
/// tasks and history to it" on the list and on its page, and the button posts the move.
#[tokio::test]
async fn move_tasks_and_history_renders_on_both_pages_and_posts() {
    const FOLDER: &str = "a1b2c3d4e5f60718";
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let existing = app
        .agent_in("github.com/reyemtech/iac", None, "macmini", "claude-code")
        .await;
    let local = app
        .agent_in(
            "local/macmini/iac-axl-0bd1e5b7",
            Some(FOLDER),
            "macmini",
            "codex",
        )
        .await;
    app.task(&local, "drain the old node pool", None).await;
    let id = local.agent.project_id.unwrap();
    app.agent_in("github.com/reyemtech/iac", Some(FOLDER), "macmini", "codex")
        .await;

    let action = format!("/ui/projects/{id}/adopt");
    for path in ["/ui/projects".to_string(), detail(id)] {
        let page = app.get(&path, Some(&cookie)).await;
        let form_sel = format!(".adopt form[action=\"{action}\"]");
        assert_eq!(
            select_texts(&page, &format!("{form_sel} button[type=submit]")),
            ["Move tasks and history to it"],
            "{path}"
        );
        assert_eq!(
            page.attrs(&format!("{form_sel} input[name=csrf]"), "value"),
            std::slice::from_ref(&csrf),
            "{path}"
        );
        let notice = select_texts(&page, ".adopt").join(" ");
        assert!(
            notice.contains("that project already exists; this one merges into it"),
            "{notice}"
        );
    }
    let r = app
        .post_form(&action, Some(&cookie), &form(&csrf, &[]))
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let survivor = existing.agent.project_id.unwrap();
    assert_eq!(r.location, Some(detail(survivor)));
    let page = app.get(&detail(survivor), Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(select_texts(&page, ".adopt").is_empty());
    let board = app.get("/ui/board", Some(&cookie)).await.text();
    assert!(board.contains("drain the old node pool"), "{board}");
}

#[tokio::test]
async fn deep_links_name_the_project_section() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let id = infra.agent.project_id.unwrap();
    let csrf = csrf_for(&app, &cookie).await;
    // The kill switch returns to the Autonomy section.
    let r = app
        .post_form(
            &format!("/ui/projects/{id}/autonomy/off"),
            Some(&cookie),
            &form(&csrf, &[]),
        )
        .await;
    assert_eq!(r.location, Some(format!("{}#autonomy", detail(id))));
    // Settings links to the project's Delivery, and the old row anchors still land on a
    // row that links to the page (app.js follows them there).
    let settings = app
        .get(&format!("/ui/settings?scope={id}"), Some(&cookie))
        .await;
    assert_eq!(
        settings.attrs("a.settings-stages-link", "href"),
        [format!("{}#delivery", detail(id))]
    );
    let list = app.get("/ui/projects", Some(&cookie)).await;
    assert_eq!(
        list.attrs(&format!("li#project-{id} a.row-open"), "href"),
        [detail(id)]
    );
}

#[tokio::test]
async fn move_into_another_project_lists_git_projects_and_moves() {
    const FOLDER: &str = "a1b2c3d4e5f60718";
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let web = app.agent(WEB, "mac", "codex").await;
    // A clone of the infra repo whose folder never recorded its remote: no adopt notice.
    let local = app
        .agent_in(
            "local/macmini/iac-axl-3b16c77e-ghmain",
            Some(FOLDER),
            "macmini",
            "codex",
        )
        .await;
    let other_local = app
        .agent_in(
            "local/macmini/scratch",
            Some("0f1e2d3c4b5a6978"),
            "macmini",
            "codex",
        )
        .await;
    app.task(&local, "drain the old node pool", None).await;
    let id = local.agent.project_id.unwrap();
    let target = infra.agent.project_id.unwrap();
    let web_id = web.agent.project_id.unwrap();
    let scratch = other_local.agent.project_id.unwrap();
    let action = format!("/ui/projects/{id}/move");

    // The button is on local projects only, on both pages.
    let opener = format!("button[data-dialog-open=\"move-{id}\"]");
    for path in ["/ui/projects".to_string(), detail(id)] {
        let page = app.get(&path, Some(&cookie)).await;
        assert_eq!(
            select_texts(&page, &opener),
            ["Move into another project…"],
            "{path}"
        );
        assert!(select_texts(&page, ".adopt").is_empty(), "{path}");
        // The dialog names what moves and that this project is removed, and posts with
        // CSRF to the move route.
        let dialog = select_texts(&page, &format!("dialog#move-{id}")).join(" ");
        assert!(dialog.contains("tasks, messages, history"), "{dialog}");
        assert!(dialog.contains("is then removed"), "{dialog}");
        let form_sel = format!("dialog#move-{id} form[action=\"{action}\"]");
        assert_eq!(
            page.attrs(&format!("{form_sel} input[name=csrf]"), "value"),
            std::slice::from_ref(&csrf),
            "{path}"
        );
        assert_eq!(
            select_texts(&page, &format!("{form_sel} button[type=submit]")),
            ["Move project"]
        );
        // The picker lists the scope's git projects, not local ones (itself included).
        let mut values = page.attrs(
            &format!("{form_sel} select[data-picker][name=target] option"),
            "value",
        );
        values.sort();
        let mut want = vec![String::new(), target.to_string(), web_id.to_string()];
        want.sort();
        assert_eq!(values, want, "{path}");
        assert_eq!(
            select_texts(&page, &format!("label[for=\"move-{id}-choice\"]")),
            ["Move into"]
        );
    }
    for git in [target, web_id] {
        let page = app.get(&detail(git), Some(&cookie)).await;
        assert!(
            select_texts(&page, &format!("button[data-dialog-open=\"move-{git}\"]")).is_empty()
        );
    }
    let list = app.get("/ui/projects", Some(&cookie)).await;
    assert!(
        select_texts(
            &list,
            &format!("button[data-dialog-open=\"move-{target}\"]")
        )
        .is_empty()
    );
    assert_eq!(
        select_texts(
            &list,
            &format!("button[data-dialog-open=\"move-{scratch}\"]")
        ),
        ["Move into another project…"]
    );

    // CSRF is required.
    let target_s = target.to_string();
    let r = app
        .post_form(&action, Some(&cookie), &format!("target={target}"))
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    // No choice, or a local project, is refused on the page.
    let r = app
        .post_form(&action, Some(&cookie), &form(&csrf, &[("target", "")]))
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);
    assert!(
        r.body.contains("Choose a project to move into."),
        "{}",
        r.body
    );
    let r = app
        .post_form(
            &action,
            Some(&cookie),
            &form(&csrf, &[("target", &scratch.to_string())]),
        )
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);
    // A git project cannot be moved by hand.
    let r = app
        .post_form(
            &format!("/ui/projects/{web_id}/move"),
            Some(&cookie),
            &form(&csrf, &[("target", &target_s)]),
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.body);

    // The move lands on the target's page with the local project's work.
    let r = app
        .post_form(
            &action,
            Some(&cookie),
            &form(&csrf, &[("target", &target_s)]),
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(r.location, Some(detail(target)));
    let page = app.get(&detail(target), Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK);
    let tasks = app
        .state
        .store
        .list_tasks(&axle::store::TaskFilter {
            project: Some(target),
            ..axle::store::TaskFilter::default()
        })
        .await
        .unwrap();
    assert!(
        tasks.iter().any(|t| t.title == "drain the old node pool"),
        "{tasks:?}"
    );
    let list = app.get("/ui/projects", Some(&cookie)).await;
    assert!(list.attrs(&format!("li#project-{id}"), "id").is_empty());
    // A second post has nothing to move.
    let r = app
        .post_form(
            &action,
            Some(&cookie),
            &form(&csrf, &[("target", &target_s)]),
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.body);
}

// Switching filters keeps the search. Without script the server writes the submitted `q`
// into every filter link; with script, typing filters in place, so app.js copies the box's
// live text into the links (`data-search-links`), also after the filters re-read in place.
#[tokio::test]
async fn project_filters_keep_the_search() {
    let app = app().await;
    app.agent(INFRA, "mbp", "claude-code").await;
    let cookie = app.login().await;
    let page = app.get("/ui/projects?q=infra", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(
        page.attrs("#project-filters", "data-search-links"),
        ["projects-q"]
    );
    let hrefs = page.attrs("#project-filters a", "href");
    assert!(!hrefs.is_empty());
    assert!(hrefs.iter().all(|h| h.contains("q=infra")), "{hrefs:?}");
    let js = include_str!("../../static/app.js");
    assert!(js.contains("[data-search-links]"));
    assert!(js.contains("syncSearchLinks();"));
    assert!(js.contains("url.searchParams.set(\"q\", q)"));
    assert!(js.contains("htmx:oobAfterSwap\", syncSearchLinks"));
}

#[tokio::test]
async fn source_form_saves_every_new_issue_and_keeps_the_standing_job() {
    use axle::store::{StandingJobDraft, StandingJobWrite, TaskSourceConfig};
    let app = app().await;
    let cookie = app.login().await;
    let web = app.agent(WEB, "mac", "claude-code").await;
    let project = web.agent.project_id.unwrap();
    let csrf = csrf_for(&app, &cookie).await;
    let store = &app.state.store;
    let StandingJobWrite::Saved(job) = store
        .create_standing_job(&StandingJobDraft {
            id: axle::domain::StandingJobId::new(),
            project,
            name: "Issue intake",
            instructions: "",
            pin_host: None,
            pin_harness: None,
            sources: None,
            close_issue_on_cancel: false,
            now: app.state.clock.now(),
        })
        .await
        .unwrap()
    else {
        panic!("job not saved");
    };
    let host = axle::delivery::engine::github::github_host(&app.state.config.github.api_url);
    store
        .set_task_source_config(&TaskSourceConfig {
            project_id: project,
            source: "github".into(),
            host: host.clone(),
            external_project_id: String::new(),
            enabled: false,
            trigger: "label:axle".into(),
            config_json: r#"{"repo":"acme/web-app"}"#.into(),
            updated_at: app.state.clock.now(),
            standing_job_id: Some(job.id),
        })
        .await
        .unwrap();
    let body = format!(
        "csrf={csrf}&repo=acme%2Fweb-app&mode=any&label=axle&project_node_id=&status_field=Status&todo_value=Todo"
    );
    let r = app
        .post_form(
            &format!("/ui/projects/{project}/sources"),
            Some(&cookie),
            &body,
        )
        .await;
    assert!(r.status.is_redirection(), "{}", r.status);
    let saved = store
        .get_task_source_config(project, "github", &host)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(saved.trigger, "any");
    assert_eq!(saved.standing_job_id, Some(job.id));
    let page = app.get(&detail(project), Some(&cookie)).await;
    assert!(
        page.body
            .contains(r#"<option value="any" selected>Every new issue</option>"#),
        "the saved mode shows as chosen"
    );
}

/// Standing jobs (step 3): the project's page lists its jobs and creates, edits, disables
/// and enables them, pinning an agent through the agent picker and attaching task sources.
#[tokio::test]
async fn standing_jobs_page_creates_edits_disables_and_enables() {
    let app = app().await;
    let cookie = app.login().await;
    let me = app.agent(WEB, "mac", "claude-code").await;
    let other = app.agent(INFRA, "mac", "codex").await;
    let id = me.agent.project_id.unwrap();
    let store = &app.state.store;
    store
        .set_task_source_config(&axle::store::TaskSourceConfig {
            project_id: id,
            source: "github".into(),
            host: "github.com".into(),
            external_project_id: String::new(),
            enabled: true,
            trigger: "label:axle".into(),
            config_json: "{}".into(),
            updated_at: datetime!(2026-11-27 9:00 UTC),
            standing_job_id: None,
        })
        .await
        .unwrap();
    let jobs = format!("/ui/projects/{id}/jobs");

    // The project page links to it.
    let detail_page = app.get(&detail(id), Some(&cookie)).await;
    assert!(
        detail_page
            .attrs(".project-actions a", "href")
            .contains(&jobs),
        "{}",
        detail_page.body
    );

    let page = app.get(&jobs, Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.text().contains("No standing jobs yet"));
    assert!(page.text().contains("grants no permissions"));
    // The pin is chosen in the agent picker, over this project's agents.
    assert_eq!(
        page.attrs("#job-agent-new", "data-picker-src"),
        [format!("/ui/options/agents?project={id}&q=")]
    );
    assert!(select_texts(&page, "#job-agent-new option").contains(&"claude-code@mac".into()));
    let csrf = csrf_of(&page);

    // Without the CSRF field the write is refused.
    let refused = app
        .post_form(&jobs, Some(&cookie), "name=Issue+intake")
        .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);

    let agent = me.agent.id.to_string();
    let created = app
        .post_form(
            &jobs,
            Some(&cookie),
            &form(
                &csrf,
                &[
                    ("name", " Issue intake "),
                    ("instructions", "Label, link duplicates, or close."),
                    ("agent", &agent),
                    ("source", "github:github.com"),
                    ("close_issue_on_cancel", "on"),
                ],
            ),
        )
        .await;
    assert_eq!(created.status, StatusCode::SEE_OTHER, "{}", created.body);
    let job = store.list_standing_jobs(id).await.unwrap().remove(0);
    assert_eq!(
        (
            job.name.as_str(),
            job.pin_host.as_deref(),
            job.pin_harness.as_deref(),
            job.close_issue_on_cancel,
        ),
        ("Issue intake", Some("mac"), Some("claude-code"), true)
    );
    assert_eq!(
        created.location.as_deref(),
        Some(format!("{jobs}#job-{}", job.id).as_str())
    );
    let sources = store.list_standing_job_sources(id).await.unwrap();
    assert_eq!(sources[0].standing_job_id, Some(job.id));

    let page = app.get(&jobs, Some(&cookie)).await;
    let row = select_texts(&page, ".job-row .row-main").join(" ");
    for words in [
        "Issue intake",
        "Enabled",
        "Agent: claude-code@mac",
        "GitHub issues (github.com)",
    ] {
        assert!(row.contains(words), "{words}: {row}");
    }
    assert_eq!(
        page.attrs(
            &format!("#job-{} input[name='close_issue_on_cancel']", job.id),
            "checked"
        ),
        [""],
        "a bare `checked` reads as an empty value; unchecked reads as none"
    );
    assert_eq!(
        select_texts(&page, ".job-row button"),
        ["Disable Issue intake", "Save standing job"]
    );

    // A second job of the same name is refused in place, keeping what was typed.
    let taken = app
        .post_form(
            &jobs,
            Some(&cookie),
            &form(
                &csrf,
                &[("name", "Issue intake"), ("instructions", "Keep me")],
            ),
        )
        .await;
    assert_eq!(taken.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        taken
            .text()
            .contains("already has a standing job named Issue intake")
    );
    assert_eq!(select_texts(&taken, "#job-instructions-new"), ["Keep me"]);
    // So is an agent of another project, and a blank name.
    let foreign = other.agent.id.to_string();
    for fields in [
        vec![("name", "Release captain"), ("agent", foreign.as_str())],
        vec![("name", "  ")],
    ] {
        let page = app
            .post_form(&jobs, Some(&cookie), &form(&csrf, &fields))
            .await;
        assert_eq!(page.status, StatusCode::UNPROCESSABLE_ENTITY, "{fields:?}");
    }
    assert_eq!(store.list_standing_jobs(id).await.unwrap().len(), 1);

    // Edit: rename, unpin, detach the source.
    let edited = app
        .post_form(
            &format!("{jobs}/{}", job.id),
            Some(&cookie),
            &form(&csrf, &[("name", "Intake"), ("agent", "")]),
        )
        .await;
    assert_eq!(edited.status, StatusCode::SEE_OTHER, "{}", edited.body);
    let job = store.get_standing_job(job.id).await.unwrap().unwrap();
    assert_eq!(
        (job.name.as_str(), job.pin_host.as_deref()),
        ("Intake", None)
    );
    assert!(!job.close_issue_on_cancel);
    assert_eq!(
        store.list_standing_job_sources(id).await.unwrap()[0].standing_job_id,
        None
    );

    // Disable, then enable.
    let toggle = format!("{jobs}/{}/enabled", job.id);
    let off = app
        .post_form(&toggle, Some(&cookie), &form(&csrf, &[("enabled", "off")]))
        .await;
    assert_eq!(off.status, StatusCode::SEE_OTHER);
    assert!(
        !store
            .get_standing_job(job.id)
            .await
            .unwrap()
            .unwrap()
            .enabled
    );
    let page = app.get(&jobs, Some(&cookie)).await;
    assert!(
        select_texts(&page, ".job-row .row-main")
            .join(" ")
            .contains("Disabled")
    );
    assert!(select_texts(&page, ".job-row button").contains(&"Enable Intake".into()));
    app.post_form(&toggle, Some(&cookie), &form(&csrf, &[("enabled", "on")]))
        .await;
    assert!(
        store
            .get_standing_job(job.id)
            .await
            .unwrap()
            .unwrap()
            .enabled
    );

    // A job of another project is not this page's to edit.
    let theirs = standing_job(&app, &other, "Release captain").await;
    let wrong = app
        .post_form(
            &format!("{jobs}/{}", theirs.id),
            Some(&cookie),
            &form(&csrf, &[("name", "Mine now")]),
        )
        .await;
    assert_eq!(wrong.status, StatusCode::NOT_FOUND);
}

/// A refused save keeps the agent it pinned even when the page's capped agent list leaves it
/// out (one picked through the picker's server search).
#[tokio::test]
async fn a_refused_save_keeps_an_agent_beyond_the_capped_list() {
    let app = app().await;
    let cookie = app.login().await;
    let mut agents = Vec::new();
    for n in 0..55 {
        agents.push(app.agent(WEB, &format!("host{n:02}"), "claude-code").await);
    }
    let id = agents[0].agent.project_id.unwrap();
    let jobs = format!("/ui/projects/{id}/jobs");
    let page = app.get(&jobs, Some(&cookie)).await;
    let listed = page.attrs("#job-agent-new option", "value");
    let beyond = agents
        .iter()
        .map(|a| a.agent.id.to_string())
        .find(|a| !listed.contains(a))
        .expect("an agent beyond the capped list");
    let refused = app
        .post_form(
            &jobs,
            Some(&cookie),
            &form(&csrf_of(&page), &[("name", " "), ("agent", &beyond)]),
        )
        .await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        refused.attrs("#job-agent-new option[selected]", "value"),
        [beyond]
    );
}

/// Each standing job lists the `work.schedules` entries that name it, read-only: cadence,
/// next run and a link to the schedule editor; a job no schedule names says so.
#[tokio::test]
async fn standing_jobs_page_lists_each_jobs_schedules() {
    let app = app().await;
    let cookie = app.login().await;
    let me = app.agent(WEB, "mac", "claude-code").await;
    let id = me.agent.project_id.unwrap();
    let intake = standing_job(&app, &me, "Issue intake").await;
    let release = standing_job(&app, &me, "Release captain").await;
    axle::service::settings::set(
        &*app.state.store,
        app.state.clock.now(),
        axle::settings::SettingScope::Project(id),
        "work.schedules",
        &serde_json::json!({
            "triage": {"title": "Triage", "when": "daily 10:00", "job": "Issue intake"},
            "sweep": {"title": "Sweep", "when": "0 6 * * mon", "job": "Issue intake"},
            "cut": {"title": "Cut a release", "when": "weekly fri 15:00", "job": "Release captain"},
        }),
    )
    .await
    .unwrap();
    let page = app
        .get(&format!("/ui/projects/{id}/jobs"), Some(&cookie))
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let rows = |job: &axle::store::StandingJob| {
        select_texts(&page, &format!("#job-{} .job-schedule", job.id))
    };
    let intake_rows = rows(&intake);
    assert_eq!(intake_rows.len(), 2, "{intake_rows:?}");
    assert!(intake_rows[0].contains("sweep"), "{intake_rows:?}");
    assert!(intake_rows[0].contains("Cron 0 6 * * mon"));
    assert!(intake_rows[0].contains("Next run: Monday 30 November 2026, 06:00"));
    assert!(intake_rows[1].contains("triage"));
    assert!(intake_rows[1].contains("Repeats daily 10:00"));
    assert!(intake_rows[1].contains("Next run: Friday 27 November 2026, 10:00"));
    assert!(
        intake_rows.iter().all(|r| !r.contains("cut")),
        "another job's schedule"
    );
    let links = page.attrs(&format!("#job-{} .job-schedule a", intake.id), "href");
    assert_eq!(
        links,
        vec![format!("/ui/settings?scope={id}#setting-work.schedules"); 2]
    );
    assert!(
        select_texts(&page, &format!("#job-{} .job-schedule a", intake.id))
            .iter()
            .all(|t| t.contains("Edit in settings"))
    );
    assert_eq!(rows(&release).len(), 1);

    // A job no schedule names.
    let idle = standing_job(&app, &me, "Docs").await;
    let page = app
        .get(&format!("/ui/projects/{id}/jobs"), Some(&cookie))
        .await;
    let schedules = select_texts(&page, &format!("#job-{} .job-schedules", idle.id)).join(" ");
    assert!(schedules.contains("No schedules"), "{schedules}");
}

/// The saved repository of `project`'s GitHub source, if one is saved.
async fn saved_source_repo(app: &App, project: axle::domain::ProjectId) -> Option<String> {
    let host = axle::delivery::engine::github::github_host(&app.state.config.github.api_url);
    let config = app
        .state
        .store
        .get_task_source_config(project, "github", &host)
        .await
        .unwrap()?;
    let raw: serde_json::Value = serde_json::from_str(&config.config_json).unwrap();
    raw["repo"].as_str().map(str::to_string)
}

fn source_body(csrf: &str, fields: &[(&str, &str)]) -> String {
    let mut all = vec![
        ("repo", ""),
        ("mode", "label"),
        ("label", "axle"),
        ("project_node_id", ""),
        ("status_field", "Status"),
        ("todo_value", "Todo"),
    ];
    for (k, v) in fields {
        match all.iter_mut().find(|(n, _)| n == k) {
            Some(slot) => slot.1 = v,
            None => all.push((k, v)),
        }
    }
    form(csrf, &all)
}

#[tokio::test]
async fn source_form_defaults_repo_to_the_project() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let web = app.agent(WEB, "mac", "claude-code").await;
    let project = web.agent.project_id.unwrap();
    let page = app.get(&detail(project), Some(&cookie)).await;
    assert_eq!(page.attrs("input[name=repo]", "value"), ["acme/web-app"]);
    assert_eq!(
        page.attrs("input[name=repo]", "placeholder"),
        ["acme/web-app"]
    );
    assert!(page.attrs("input[name=repo]", "required").is_empty());
    // The mode toggle's hooks (static/app.js hides the fields another mode uses).
    assert_eq!(page.attrs("select[data-source-mode]", "name"), ["mode"]);
    assert_eq!(
        page.attrs("[data-source-for]", "data-source-for"),
        [
            "label",
            "project_status",
            "project_status",
            "project_status"
        ]
    );
    let js = include_str!("../../static/app.js");
    assert!(js.contains("[data-source-for]") && js.contains("updateSourceModeFields();"));

    let url = format!("/ui/projects/{project}/sources");
    let r = app
        .post_form(&url, Some(&cookie), &source_body(&csrf, &[]))
        .await;
    assert!(r.status.is_redirection(), "{} {}", r.status, r.body);
    assert_eq!(
        saved_source_repo(&app, project).await.as_deref(),
        Some("acme/web-app")
    );
    let r = app
        .post_form(
            &url,
            Some(&cookie),
            &source_body(&csrf, &[("repo", "acme/other")]),
        )
        .await;
    assert!(r.status.is_redirection(), "{}", r.status);
    assert_eq!(
        saved_source_repo(&app, project).await.as_deref(),
        Some("acme/other")
    );

    // A local project has no repository to default to.
    let local = app
        .agent_in("local/macmini/scratch", None, "macmini", "codex")
        .await;
    let local_id = local.agent.project_id.unwrap();
    let page = app.get(&detail(local_id), Some(&cookie)).await;
    assert_eq!(page.attrs("input[name=repo]", "value"), [""]);
    let r = app
        .post_form(
            &format!("/ui/projects/{local_id}/sources"),
            Some(&cookie),
            &source_body(&csrf, &[]),
        )
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);
    assert!(r.text().contains("Enter the repository as owner/name."));
    assert_eq!(
        r.attrs("input[aria-invalid=true]", "name"),
        ["repo"],
        "the repository field is marked"
    );
}

#[tokio::test]
async fn source_form_refusal_renders_inline_and_keeps_values() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let web = app.agent(WEB, "mac", "claude-code").await;
    let project = web.agent.project_id.unwrap();
    let r = app
        .post_form(
            &format!("/ui/projects/{project}/sources"),
            Some(&cookie),
            &source_body(
                &csrf,
                &[
                    ("mode", "project_status"),
                    ("project_node_id", "PVT_kw1"),
                    ("status_field", " "),
                    ("todo_value", "Ready"),
                ],
            ),
        )
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);
    let text = r.text();
    assert!(text.contains("Enter the status field."), "{text}");
    assert!(
        !text.contains("Back to the overview"),
        "the project page, not the error page"
    );
    assert_eq!(r.attrs("p.error[role=alert]", "id"), ["source-error"]);
    assert_eq!(
        r.attrs("input[aria-invalid=true]", "name"),
        ["status_field"]
    );
    assert_eq!(
        r.attrs("input[aria-invalid=true]", "aria-describedby"),
        ["source-error"]
    );
    assert_eq!(r.attrs("input[name=project_node_id]", "value"), ["PVT_kw1"]);
    assert_eq!(r.attrs("input[name=todo_value]", "value"), ["Ready"]);
    assert_eq!(
        r.attrs("select[name=mode] option[selected]", "value"),
        ["project_status"]
    );
    assert_eq!(
        saved_source_repo(&app, project).await,
        None,
        "nothing stored"
    );
}

/// An app whose GitHub API is `stub`, with read and write tokens (or an env App with
/// installation 7 on `acme/web-app` granting `issues`), and the WEB project.
async fn source_fx(stub: &GithubStub, app_issues: Option<&str>) -> (App, String, String, String) {
    let url = stub.url.clone();
    let with_app = app_issues.is_some();
    let app = app_with(move |c| {
        *c = ServerConfig::from_lookup(|k| match k {
            // These tests read the classic pages.
            "AXL_UI_REACT" => Some("off".into()),
            "DATABASE_URL" => Some("sqlite::memory:".into()),
            "AXL_ADMIN_SECRET" => Some(SECRET.into()),
            "AXL_GITHUB_TOKEN" if !with_app => Some("r0k".into()),
            "AXL_GITHUB_MERGE_TOKEN" if !with_app => Some("w0k".into()),
            "AXL_GITHUB_APP_ID" if with_app => Some("123".into()),
            "AXL_GITHUB_APP_PRIVATE_KEY" if with_app => Some(crate::app_key::test_pem()),
            "AXL_GITHUB_API_URL" => Some(url.clone()),
            _ => None,
        })
        .unwrap();
    })
    .await;
    if let Some(issues) = app_issues {
        let host = axle::delivery::engine::github::github_host(&stub.url);
        app.state
            .store
            .upsert_forge_account(&axle::store::ForgeAccountWrite {
                forge: "github",
                host: &host,
                external_id: "7",
                account_login: "acme",
                account_kind: "organization",
                app_id: "123",
                selection: axle::store::RepoSelection::Selected,
                repositories: &["acme/web-app".to_string()],
                permissions: &serde_json::json!({"issues": issues, "metadata": "read"}),
                events: &[],
                status: axle::store::AccountStatus::Active,
                binding: axle::store::AccountBinding::Auto,
                now: axle::clock::Clock::now(&*app.clock),
            })
            .await
            .unwrap();
        stub.on(
            "POST",
            "/app/installations/7/access_tokens",
            vec![StubResponse::json(
                201,
                serde_json::json!({"token": "ghs_x", "expires_at": "2099-01-01T00:00:00Z"}),
            )],
        );
    }
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let web = app.agent(WEB, "mac", "claude-code").await;
    let url = format!("/ui/projects/{}/sources", web.agent.project_id.unwrap());
    (app, cookie, csrf, url)
}

const ISSUES_PROBE: &str = "/repos/acme/web-app/issues?state=open&per_page=1&page=1";

async fn enable(app: &App, cookie: &str, csrf: &str, url: &str) -> Page {
    app.post_form(
        url,
        Some(cookie),
        &source_body(csrf, &[("repo", "acme/web-app"), ("enabled", "on")]),
    )
    .await
}

#[tokio::test]
async fn source_form_names_the_real_probe_failure() {
    // A mistyped or unreadable repository.
    let stub = GithubStub::start().await;
    let (app, cookie, csrf, url) = source_fx(&stub, None).await;
    let r = enable(&app, &cookie, &csrf, &url).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);
    let text = select_texts(&r, "#source-error").join(" ");
    assert!(
        text.contains("GitHub cannot read Issues in acme/web-app (no access, or Issues are off)."),
        "{text}"
    );
    assert!(!text.contains("Issues: write"), "{text}");
    assert_eq!(r.attrs("input[aria-invalid=true]", "name"), ["repo"]);

    // A rate limit is named as one.
    let stub = GithubStub::start().await;
    stub.get(ISSUES_PROBE, vec![StubResponse::ok(serde_json::json!([]))]);
    stub.get(
        "/repos/acme/web-app",
        vec![StubResponse::rate_limited(4_102_444_800)],
    );
    let (app, cookie, csrf, url) = source_fx(&stub, None).await;
    let r = enable(&app, &cookie, &csrf, &url).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);
    let text = select_texts(&r, "#source-error").join(" ");
    assert!(text.contains("acme/web-app: GitHub rate limited"), "{text}");
    assert!(!text.contains("Issues: write"), "{text}");

    // A token whose role is below triage.
    let stub = GithubStub::start().await;
    stub.get(ISSUES_PROBE, vec![StubResponse::ok(serde_json::json!([]))]);
    stub.get(
        "/repos/acme/web-app",
        vec![StubResponse::ok(
            serde_json::json!({"permissions": {"pull": true}}),
        )],
    );
    let (app, cookie, csrf, url) = source_fx(&stub, None).await;
    let r = enable(&app, &cookie, &csrf, &url).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);
    assert!(
        select_texts(&r, "#source-error").join(" ").contains(
            "AXL_GITHUB_MERGE_TOKEN has read access to acme/web-app; Issues: write needs the triage role or higher."
        ),
        "{:?}",
        select_texts(&r, "#source-error")
    );

    // A token whose role is enough saves, with a note: the role is its user's, so GitHub
    // does not confirm the token's own Issues: write.
    let stub = GithubStub::start().await;
    stub.get(ISSUES_PROBE, vec![StubResponse::ok(serde_json::json!([]))]);
    stub.get(
        "/repos/acme/web-app",
        vec![StubResponse::ok(
            serde_json::json!({"permissions": {"triage": true, "pull": true}}),
        )],
    );
    let (app, cookie, csrf, url) = source_fx(&stub, None).await;
    let r = enable(&app, &cookie, &csrf, &url).await;
    assert!(r.status.is_redirection(), "{} {}", r.status, r.body);
    let page = app.get(&url.replace("/sources", ""), Some(&cookie)).await;
    let note = select_texts(&page, "#source-note").join(" ");
    assert!(note.contains("Issues: write is not confirmed"), "{note}");

    // An App is decided by its installation's grant, without asking for a role.
    let stub = GithubStub::start().await;
    stub.get(ISSUES_PROBE, vec![StubResponse::ok(serde_json::json!([]))]);
    let (app, cookie, csrf, url) = source_fx(&stub, Some("read")).await;
    let r = enable(&app, &cookie, &csrf, &url).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);
    assert!(
        select_texts(&r, "#source-error").join(" ").contains(
            "The GitHub App's installation on acme does not grant Issues: write for acme/web-app. Give the GitHub App Issues: write and accept it for its installation on acme; see GitHub in Settings."
        ),
        "{:?}",
        select_texts(&r, "#source-error")
    );
    assert!(
        !stub
            .requests()
            .iter()
            .any(|q| q.path_and_query == "/repos/acme/web-app"),
        "no role probe for an App"
    );
    let stub = GithubStub::start().await;
    stub.get(ISSUES_PROBE, vec![StubResponse::ok(serde_json::json!([]))]);
    let (app, cookie, csrf, url) = source_fx(&stub, Some("write")).await;
    let r = enable(&app, &cookie, &csrf, &url).await;
    assert!(r.status.is_redirection(), "{} {}", r.status, r.body);
}

#[tokio::test]
async fn reprioritize_files_one_plan_first_task() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let id = infra.agent.project_id.unwrap();

    // One task is nothing to order: text, no button.
    let first = app.task(&infra, "Rotate the certs", None).await;
    let page = app.get(&detail(id), Some(&cookie)).await;
    assert!(
        page.html()
            .select(&sel(".project-reorder"))
            .next()
            .is_none()
    );
    assert!(page.text().contains("Reprioritizing needs at least 2"));

    let second = app.task(&infra, "Patch the kernel", None).await;
    let page = app.get(&detail(id), Some(&cookie)).await;
    assert!(
        page.text().contains("Reprioritize backlog"),
        "{}",
        page.body
    );
    let path = format!("/ui/projects/{id}/reprioritize");
    let res = app
        .post_form(&path, Some(&cookie), &form(&csrf_of(&page), &[]))
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let to = res.location.clone().unwrap();
    let again = app
        .post_form(&path, Some(&cookie), &form(&csrf_of(&page), &[]))
        .await;
    assert_eq!(
        again.location.as_deref(),
        Some(to.as_str()),
        "the same task"
    );

    let filed: Vec<Task> = app
        .state
        .store
        .list_tasks(&axle::store::TaskFilter {
            project: Some(id),
            title: Some(axle::service::tasks::REPRIORITIZE_TITLE.into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(filed.len(), 1);
    let t = &filed[0];
    assert_eq!(to, format!("/ui/tasks/{}", t.id));
    assert_eq!(t.created_by, axle::domain::Actor::Human);
    assert!(t.requires_plan);
    assert_eq!(t.priority, axle::domain::Priority::High);
    for listed in [&first, &second] {
        assert!(t.body.contains(&listed.id.to_string()), "{}", t.body);
        assert!(t.body.contains(&listed.title));
    }
    assert!(t.body.contains("task_propose_plan"));
}

fn sel(css: &str) -> Selector {
    Selector::parse(css).unwrap()
}
