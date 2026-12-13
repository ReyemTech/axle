//! GitHub App projects, phase 5 (docs/superpowers/specs/2026-12-12-github-app-projects-design.md):
//! the Projects list's source chip and its filters (Active, Hidden, No longer visible,
//! Archived on GitHub), and the project page's Hide / Unhide and "last seen via" line.

use super::*;

use axle::clock::Clock;
use axle::domain::Project;
use axle::store::{
    AccountBinding, AccountStatus, ForgeAccountWrite, ForgeRepoSeen, ForgeRepoSync, RepoSelection,
};
use time::OffsetDateTime;

fn seen(name: &str, id: i64, archived: bool) -> ForgeRepoSeen {
    ForgeRepoSeen {
        key: format!("github.com/acme/{name}"),
        display_name: format!("acme/{name}"),
        repo_id: id,
        full_name: format!("acme/{name}"),
        archived,
    }
}

/// Binds installation 7 of the organization `acme` on github.com.
async fn install(app: &App) {
    app.state
        .store
        .upsert_forge_account(&ForgeAccountWrite {
            forge: "github",
            host: "github.com",
            external_id: "7",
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

/// A complete listing of installation 7, at `at`.
async fn list(app: &App, repos: &[ForgeRepoSeen], at: OffsetDateTime) {
    app.state
        .store
        .sync_forge_repos(ForgeRepoSync {
            forge: "github",
            host: "github.com",
            account_external_id: "7",
            repos,
            complete: true,
            run_started: at,
            now: at,
        })
        .await
        .unwrap();
}

async fn project(app: &App, key: &str) -> Project {
    app.state
        .store
        .get_project_by_key(key)
        .await
        .unwrap()
        .unwrap()
}

/// Four projects, one per filter: `web` (active), `old` (hidden), `gone` (no longer
/// visible) and `attic` (archived on GitHub); plus the agent checkout `INFRA` (active).
async fn four_states(app: &App) -> [Project; 4] {
    install(app).await;
    app.agent(INFRA, "mac", "claude-code").await;
    let t0 = app.clock.now();
    list(
        app,
        &[
            seen("web", 1, false),
            seen("old", 2, false),
            seen("gone", 3, false),
            seen("attic", 4, true),
        ],
        t0,
    )
    .await;
    let t1 = t0 + time::Duration::hours(1);
    list(
        app,
        &[
            seen("web", 1, false),
            seen("old", 2, false),
            seen("attic", 4, true),
        ],
        t1,
    )
    .await;
    let old = project(app, "github.com/acme/old").await;
    app.state
        .store
        .set_project_hidden(old.id, true, t1)
        .await
        .unwrap();
    [
        project(app, "github.com/acme/web").await,
        project(app, "github.com/acme/old").await,
        project(app, "github.com/acme/gone").await,
        project(app, "github.com/acme/attic").await,
    ]
}

fn row_ids(page: &Page) -> Vec<String> {
    let mut ids = page.attrs("#project-list > li", "id");
    ids.sort();
    ids
}

fn row(p: &Project) -> String {
    format!("project-{}", p.id)
}

#[tokio::test]
async fn rows_carry_a_source_chip_beside_local_to() {
    let app = app().await;
    let cookie = app.login().await;
    install(&app).await;
    list(&app, &[seen("web", 1, false)], app.clock.now()).await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let local = app
        .agent_in(
            "local/mac/scratch",
            Some("a1b2c3d4e5f60718"),
            "mac",
            "codex",
        )
        .await;
    let web = project(&app, "github.com/acme/web").await;

    let page = app.get("/ui/projects", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let chip = |id: String| select_texts(&page, &format!("#project-{id} [data-chip=source]"));
    assert_eq!(chip(web.id.to_string()), ["GitHub App · acme"]);
    assert_eq!(
        chip(infra.agent.project_id.unwrap().to_string()),
        ["agent checkout"]
    );
    // A local project says "local to mac" already; it gets no source chip.
    let local_id = local.agent.project_id.unwrap();
    assert!(chip(local_id.to_string()).is_empty());
    assert_eq!(
        select_texts(&page, &format!("#project-{local_id} .row-local")),
        ["local to mac"]
    );
    // Active projects carry no state chip.
    assert!(select_texts(&page, "[data-chip=project-state]").is_empty());
}

#[tokio::test]
async fn each_filter_lists_its_projects_with_a_count() {
    let app = app().await;
    let cookie = app.login().await;
    let [web, old, gone, attic] = four_states(&app).await;
    let infra = project(&app, INFRA).await;

    let page = app.get("/ui/projects", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    // Every filter is a word and its count, a plain link (no script needed).
    assert_eq!(
        select_texts(&page, ".project-filters a"),
        [
            "Active 2",
            "Hidden 1",
            "No longer visible 1",
            "Archived on GitHub 1"
        ]
    );
    assert_eq!(
        page.attrs(".project-filters a", "href"),
        [
            "/ui/projects",
            "/ui/projects?show=hidden",
            "/ui/projects?show=gone",
            "/ui/projects?show=archived"
        ]
    );
    assert_eq!(
        page.attrs(".project-filters a[aria-current=page]", "data-filter"),
        ["active"]
    );
    let mut active = vec![row(&web), row(&infra)];
    active.sort();
    assert_eq!(row_ids(&page), active);

    for (show, p, word) in [
        ("hidden", &old, "hidden"),
        ("gone", &gone, "no longer visible to the GitHub App"),
        ("archived", &attic, "archived on GitHub"),
    ] {
        let page = app
            .get(&format!("/ui/projects?show={show}"), Some(&cookie))
            .await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        assert_eq!(row_ids(&page), [row(p)], "{show}");
        assert_eq!(
            page.attrs(".project-filters a[aria-current=page]", "data-filter"),
            [show]
        );
        // The row says its state in words.
        assert_eq!(
            select_texts(&page, &format!("#{} [data-chip=project-state]", row(p))),
            [word],
            "{show}"
        );
        // The search keeps the filter.
        assert_eq!(page.attrs(".list-search input[name=show]", "value"), [show]);
    }
    // An unknown filter is Active.
    let page = app.get("/ui/projects?show=nope", Some(&cookie)).await;
    assert_eq!(row_ids(&page), active);
}

#[tokio::test]
async fn filters_keep_the_search_and_say_when_empty() {
    let app = app().await;
    let cookie = app.login().await;
    let [_, old, ..] = four_states(&app).await;

    let page = app
        .get("/ui/projects?show=hidden&q=old", Some(&cookie))
        .await;
    assert_eq!(row_ids(&page), [row(&old)]);
    assert_eq!(
        page.attrs(".project-filters a[data-filter=gone]", "href"),
        ["/ui/projects?show=gone&q=old"]
    );
    // "Show all" clears the search, not the filter.
    assert_eq!(select_texts(&page, ".list-search a"), ["Show all 1"]);
    assert_eq!(
        page.attrs(".list-search a", "href"),
        ["/ui/projects?show=hidden"]
    );

    // Unhidden, Hidden is empty and says so.
    app.state
        .store
        .set_project_hidden(old.id, false, app.clock.now())
        .await
        .unwrap();
    let page = app.get("/ui/projects?show=hidden", Some(&cookie)).await;
    assert!(row_ids(&page).is_empty());
    assert_eq!(
        select_texts(&page, ".empty"),
        ["No hidden projects. Hide one from its page to keep it out of this list and the pickers."]
    );
    assert_eq!(
        select_texts(&page, ".project-filters a[data-filter=hidden]"),
        ["Hidden 0"]
    );
}

#[tokio::test]
async fn hide_and_unhide_from_the_project_page() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let id = infra.agent.project_id.unwrap();
    let path = format!("/ui/projects/{id}");

    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(
        page.attrs(".project-hide", "action"),
        [format!("/ui/projects/{id}/hidden")]
    );
    assert_eq!(
        page.attrs(".project-hide input[name=hidden]", "value"),
        ["on"]
    );
    assert_eq!(
        select_texts(&page, ".project-hide button"),
        ["Hide acme/platform-infra"]
    );
    assert!(select_texts(&page, ".project-hidden").is_empty());
    let csrf = csrf_of(&page);

    // Without the CSRF token, nothing changes.
    let refused = app
        .post_form(
            &format!("/ui/projects/{id}/hidden"),
            Some(&cookie),
            "hidden=on",
        )
        .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    let refused = app
        .post_form(
            &format!("/ui/projects/{id}/hidden"),
            Some(&cookie),
            &form("not-the-token", &[("hidden", "on")]),
        )
        .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    // Nor without a session.
    let refused = app
        .post_form(
            &format!("/ui/projects/{id}/hidden"),
            None,
            &form(&csrf, &[("hidden", "on")]),
        )
        .await;
    assert_ne!(refused.location.as_deref(), Some(path.as_str()));
    let p = app.state.store.get_project(id).await.unwrap().unwrap();
    assert!(p.hidden_at.is_none());

    // Hide: back to the page, which says it is hidden and offers Unhide.
    let done = app
        .post_form(
            &format!("/ui/projects/{id}/hidden"),
            Some(&cookie),
            &form(&csrf, &[("hidden", "on")]),
        )
        .await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    assert_eq!(done.location.as_deref(), Some(path.as_str()));
    let p = app.state.store.get_project(id).await.unwrap().unwrap();
    assert_eq!(p.hidden_at, Some(app.clock.now()));
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, ".project-hide button"),
        ["Unhide acme/platform-infra"]
    );
    assert_eq!(
        page.attrs(".project-hide input[name=hidden]", "value"),
        ["off"]
    );
    let hidden = select_texts(&page, ".project-hidden");
    assert_eq!(hidden.len(), 1);
    assert!(hidden[0].starts_with("hidden Hidden 0s ago"), "{hidden:?}");
    // The list moved it from Active to Hidden.
    let list = app.get("/ui/projects", Some(&cookie)).await;
    assert!(row_ids(&list).is_empty());
    let list = app.get("/ui/projects?show=hidden", Some(&cookie)).await;
    assert_eq!(row_ids(&list), [format!("project-{id}")]);

    // Unhide.
    let done = app
        .post_form(
            &format!("/ui/projects/{id}/hidden"),
            Some(&cookie),
            &form(&csrf, &[("hidden", "off")]),
        )
        .await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    let p = app.state.store.get_project(id).await.unwrap().unwrap();
    assert!(p.hidden_at.is_none());
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, ".project-hide button"),
        ["Hide acme/platform-infra"]
    );

    // An unknown project is a 404.
    let missing = app
        .post_form(
            &format!("/ui/projects/{}/hidden", axle::domain::ProjectId::new()),
            Some(&cookie),
            &form(&csrf, &[("hidden", "on")]),
        )
        .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_project_page_says_when_the_app_last_saw_the_repository() {
    let app = app().await;
    let cookie = app.login().await;
    let [web, _, gone, attic] = four_states(&app).await;
    // Seen an hour ago: the clock moves on two hours after the first listing.
    app.clock.advance(time::Duration::hours(2));

    let page = app
        .get(&format!("/ui/projects/{}", web.id), Some(&cookie))
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(
        select_texts(&page, ".project-app-link"),
        [
            "Last seen via the GitHub App installation acme (installation settings, opens in a new tab) 1h ago as acme/web."
        ]
    );
    assert_eq!(
        page.attrs(".project-app-link a", "href"),
        ["https://github.com/organizations/acme/settings/installations/7"]
    );
    assert!(select_texts(&page, ".project-app-state").is_empty());

    let page = app
        .get(&format!("/ui/projects/{}", gone.id), Some(&cookie))
        .await;
    let line = select_texts(&page, ".project-app-link");
    assert_eq!(line.len(), 1);
    assert!(
        line[0].starts_with("No longer listed; last seen via the GitHub App installation acme"),
        "{line:?}"
    );
    assert!(
        line[0].contains("2h ago as acme/gone; gone since 1h ago."),
        "{line:?}"
    );
    assert_eq!(
        select_texts(&page, ".project-app-state"),
        ["no longer visible to the GitHub App"]
    );

    let page = app
        .get(&format!("/ui/projects/{}", attic.id), Some(&cookie))
        .await;
    let line = select_texts(&page, ".project-app-link");
    assert!(
        line[0].contains("as acme/attic (archived on GitHub)."),
        "{line:?}"
    );
    assert_eq!(
        select_texts(&page, ".project-app-state"),
        ["archived on GitHub"]
    );

    // An agent checkout no installation listed has no such line.
    let infra = project(&app, INFRA).await;
    let page = app
        .get(&format!("/ui/projects/{}", infra.id), Some(&cookie))
        .await;
    assert!(select_texts(&page, ".project-app-link").is_empty());
}

#[tokio::test]
async fn hiding_tells_open_lists_to_refresh() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let id = infra.agent.project_id.unwrap();

    // The list re-reads its rows (and, out of band, the filters) on the `projects` frame.
    let page = app.get("/ui/projects?show=hidden", Some(&cookie)).await;
    assert_eq!(
        page.attrs("#project-rows", "hx-trigger"),
        ["sse:projects delay:500ms"]
    );
    assert_eq!(
        page.attrs("#project-rows", "hx-get"),
        ["/ui/projects?show=hidden"]
    );
    assert_eq!(
        page.attrs("#project-rows", "hx-select-oob"),
        ["#project-filters"]
    );
    // Every row of the filter re-reads, not only those matching the query the page opened
    // with: the search box narrows them in the browser.
    let searched = app
        .get("/ui/projects?show=hidden&q=web", Some(&cookie))
        .await;
    assert_eq!(
        searched.attrs("#project-rows", "hx-get"),
        ["/ui/projects?show=hidden"]
    );

    let csrf = csrf_for(&app, &cookie).await;
    let mut stream = open_live(&app, &cookie).await;
    let done = app
        .post_form(
            &format!("/ui/projects/{id}/hidden"),
            Some(&cookie),
            &form(&csrf, &[("hidden", "on")]),
        )
        .await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    assert!(
        wait_for_event(&mut stream, "projects", Duration::from_secs(2))
            .await
            .is_some(),
        "no projects frame after Hide"
    );
}

// Opened before the first import, the empty Projects page still listens for the `projects`
// frame, and re-reads the whole page content (filters, search and rows) when it comes.
#[tokio::test]
async fn the_empty_projects_page_still_refreshes_on_an_import() {
    let app = app().await;
    let cookie = app.login().await;
    let page = app.get("/ui/projects", Some(&cookie)).await;
    assert!(page.text().contains("No projects yet"), "{}", page.body);
    assert_eq!(
        page.attrs("#project-rows", "hx-trigger"),
        ["sse:projects delay:500ms"]
    );
    assert_eq!(page.attrs("#project-rows", "hx-get"), ["/ui/projects"]);
    assert_eq!(page.attrs("#project-rows", "hx-target"), ["#main"]);
    assert_eq!(page.attrs("#project-rows", "hx-select"), ["#main"]);
    assert_eq!(
        select_texts(&page, "#project-rows .empty").len(),
        1,
        "the empty message sits inside the region"
    );
}
