//! The Backlog page, its nav count, and the owner's Plan this / Start / Move to backlog
//! (docs/superpowers/specs/2026-12-19-backlog-and-docs-design.md, Part 1).

use super::*;

/// A task `by` parks in the backlog.
async fn parked(app: &App, by: &Resolved, title: &str, parent: Option<TaskId>) -> Task {
    app.state
        .tasks
        .create(
            Caller::Agent(by),
            NewTask {
                project_id: by.agent.project_id.unwrap(),
                parent_id: parent,
                title: title.into(),
                body: "body".into(),
                requires_plan: Some(false),
                backlog: true,
                docs: vec![".planning/ROADMAP.md".into()],
                ..NewTask::default()
            },
        )
        .await
        .unwrap()
}

async fn task_of(app: &App, id: TaskId) -> Task {
    app.state.store.get_task(id).await.unwrap().unwrap()
}

#[tokio::test]
async fn the_backlog_lists_parked_work_off_the_board_with_a_quiet_count() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let epic = parked(&app, &infra, "phase 2 epic", None).await;
    parked(&app, &infra, "plan 2.1", Some(epic.id)).await;
    parked(&app, &infra, "phase 3", None).await;
    app.task(&infra, "ordinary open task", None).await;
    past_the_pulse_gap().await;

    let page = app.get("/ui/backlog", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let titles = select_texts(
        &page,
        ".backlog-list > .backlog-row > .backlog-line .queue-title",
    );
    assert_eq!(
        titles,
        ["phase 2 epic", "phase 3"],
        "created order before any rank"
    );
    let text = page.text();
    assert!(text.contains("Epic · 0 of 1 started"), "{text}");
    assert!(text.contains("plan 2.1"));
    assert!(text.contains("No plan"));
    assert!(text.contains(".planning/ROADMAP.md"), "doc links by name");
    assert!(
        !text.contains("ordinary open task"),
        "open work is the board's"
    );
    // Start on the epic asks first: it starts two tasks.
    assert!(text.contains("Start 2 tasks?"), "{text}");

    // The nav: Backlog after Board, with the quiet count (all backlog tasks) and its tip.
    let tabs = select_texts(&page, "nav.tabs > a");
    let board = tabs.iter().position(|t| t.starts_with("Board")).unwrap();
    assert!(tabs[board + 1].starts_with("Backlog"), "{tabs:?}");
    assert_eq!(select_texts(&page, "#tab-backlog-count"), ["3"]);
    assert_eq!(
        page.attrs("#tab-backlog-count", "class"),
        ["tab-count is-quiet"]
    );
    assert_eq!(
        page.tips("#tab-backlog-count"),
        ["Tasks parked in the backlog: agents do not start them until you press Start"]
    );

    // The board shows none of it.
    let board = app.get("/ui/board", Some(&cookie)).await;
    assert_eq!(board.status, StatusCode::OK);
    assert!(!board.body.contains("phase 3"), "no backlog cards");
    assert!(board.body.contains("ordinary open task"));
}

#[tokio::test]
async fn an_empty_backlog_says_how_to_fill_it() {
    let app = app().await;
    let cookie = app.login().await;
    let page = app.get("/ui/backlog", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(
        page.text().contains("Nothing in the backlog."),
        "{}",
        page.body
    );
    assert!(page.attrs("#tab-backlog-count", "hidden").len() == 1);
}

#[tokio::test]
async fn start_and_plan_this_are_the_owners_buttons() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let a = parked(&app, &infra, "start me", None).await;
    let b = parked(&app, &infra, "plan me", None).await;

    let started = app
        .post_form(
            &format!("/ui/tasks/{}/start", a.id),
            Some(&cookie),
            &form(&csrf, &[("back", "/ui/backlog?project=")]),
        )
        .await;
    assert_eq!(started.status, StatusCode::SEE_OTHER, "{}", started.body);
    assert_eq!(started.location.as_deref(), Some("/ui/backlog?project="));
    let a = task_of(&app, a.id).await;
    assert_eq!(a.status, TaskStatus::Open);
    assert!(a.sanctioned);

    let planned = app
        .post_form(
            &format!("/ui/tasks/{}/plan-this", b.id),
            Some(&cookie),
            &form(&csrf, &[]),
        )
        .await;
    assert_eq!(planned.status, StatusCode::SEE_OTHER, "{}", planned.body);
    assert_eq!(
        planned.location.as_deref(),
        Some(format!("/ui/tasks/{}", b.id).as_str())
    );
    let b = task_of(&app, b.id).await;
    assert!(b.plan_only && b.status == TaskStatus::Open);
    // The board marks it Plan only; the Backlog lists it as being planned.
    let board = app.get("/ui/board", Some(&cookie)).await;
    assert!(board.text().contains("Plan only"), "{}", board.body);
    let page = app.get("/ui/backlog", Some(&cookie)).await;
    assert!(
        page.text().contains("Started or being planned"),
        "{}",
        page.body
    );
    assert!(
        page.text()
            .contains("Waiting for an agent to write the plan")
    );
    // The task page offers Move to backlog, which ends the round.
    let task_page = app.get(&format!("/ui/tasks/{}", b.id), Some(&cookie)).await;
    assert!(
        task_page.text().contains("Move to backlog"),
        "{}",
        task_page.body
    );
    let moved = app
        .post_form(
            &format!("/ui/tasks/{}/backlog", b.id),
            Some(&cookie),
            &form(&csrf, &[]),
        )
        .await;
    assert_eq!(moved.status, StatusCode::SEE_OTHER, "{}", moved.body);
    assert_eq!(task_of(&app, b.id).await.status, TaskStatus::Backlog);

    // Without the CSRF token nothing moves.
    let refused = app
        .post_form(&format!("/ui/tasks/{}/start", b.id), Some(&cookie), "")
        .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert_eq!(task_of(&app, b.id).await.status, TaskStatus::Backlog);
}

#[tokio::test]
async fn a_backlog_task_page_shows_its_status_and_actions() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let t = parked(&app, &infra, "parked task", None).await;
    let page = app.get(&format!("/ui/tasks/{}", t.id), Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let text = page.text();
    assert!(text.contains("backlog"), "{text}");
    assert!(text.contains("In the backlog: no agent starts it until you press Start."));
    for action in ["Plan this", "Start", "Cancel task"] {
        assert!(text.contains(action), "{action}: {text}");
    }
    assert!(!text.contains("Move to backlog"));
    assert!(text.contains(".planning/ROADMAP.md"));
}

#[tokio::test]
async fn the_new_task_form_can_add_to_the_backlog() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let project = infra.project.as_ref().unwrap().id.to_string();
    let created = app
        .post_form(
            "/ui/tasks",
            Some(&cookie),
            &form(
                &csrf,
                &[
                    ("project", project.as_str()),
                    ("title", "later"),
                    ("start_now", "on"),
                    ("backlog", "on"),
                ],
            ),
        )
        .await;
    assert_eq!(created.status, StatusCode::SEE_OTHER, "{}", created.body);
    let id: TaskId = created
        .location
        .unwrap()
        .trim_start_matches("/ui/tasks/")
        .parse()
        .unwrap();
    let t = task_of(&app, id).await;
    assert_eq!(t.status, TaskStatus::Backlog);
    assert!(!t.sanctioned, "Start now is ignored for a backlog task");
}

#[tokio::test]
async fn ranking_a_backlog_task_rerenders_its_project() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let first = parked(&app, &infra, "first", None).await;
    app.clock.advance(time::Duration::minutes(1));
    let second = parked(&app, &infra, "second", None).await;
    let body = serde_urlencoded::to_string([
        ("csrf", csrf.as_str()),
        ("after", ""),
        ("before", &first.id.to_string()),
        ("project", ""),
    ])
    .unwrap();
    let frag = app
        .send(
            Request::post(format!("/ui/tasks/{}/rank", second.id))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::COOKIE, &cookie)
                .header("hx-request", "true")
                .body(Body::from(body))
                .unwrap(),
        )
        .await;
    assert_eq!(frag.status, StatusCode::OK, "{}", frag.body);
    let pid = first.project_id;
    assert_eq!(
        frag.attrs("section.backlog-project", "id"),
        [format!("backlog-{pid}")]
    );
    assert_eq!(
        select_texts(
            &frag,
            ".backlog-list > .backlog-row > .backlog-line .queue-title"
        ),
        ["second", "first"]
    );
    assert!(
        frag.body
            .contains("Moved “second”: now 1 of 2 in the backlog."),
        "{}",
        frag.body
    );
    assert!(task_of(&app, second.id).await.rank.is_some());
}

#[tokio::test]
async fn a_started_epic_keeps_a_start_for_its_parked_children() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let epic = parked(&app, &infra, "half-started epic", None).await;
    let first = parked(&app, &infra, "first step", Some(epic.id)).await;
    parked(&app, &infra, "second step", Some(epic.id)).await;
    app.state.tasks.start(first.id).await.unwrap();
    let page = app.get("/ui/backlog", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(
        page.text().contains("Epic · 1 of 2 started"),
        "{}",
        page.body
    );
    assert!(
        page.attrs("form", "action")
            .contains(&format!("/ui/tasks/{}/start", epic.id)),
        "the started epic still starts its parked child: {}",
        page.body
    );
}

#[tokio::test]
async fn a_project_backlog_lists_tasks_it_takes_part_in() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let web = app.agent(WEB_APP, "mac", "claude-code").await;
    let web_id = web.project.as_ref().unwrap().id;
    app.state
        .tasks
        .create(
            Caller::Agent(&infra),
            NewTask {
                project_id: infra.agent.project_id.unwrap(),
                extra_projects: vec![web_id],
                title: "spans both".into(),
                body: "body".into(),
                backlog: true,
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    let page = app
        .get(&format!("/ui/backlog?project={web_id}"), Some(&cookie))
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.text().contains("spans both"), "{}", page.body);
}

#[tokio::test]
async fn ranking_a_shared_task_keeps_the_section_it_was_ranked_in() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let web = app.agent(WEB_APP, "mac", "claude-code").await;
    let web_id = web.project.as_ref().unwrap().id;
    let shared = app
        .state
        .tasks
        .create(
            Caller::Agent(&infra),
            NewTask {
                project_id: infra.agent.project_id.unwrap(),
                extra_projects: vec![web_id],
                title: "spans both".into(),
                body: "body".into(),
                backlog: true,
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    app.clock.advance(time::Duration::minutes(1));
    let own = parked(&app, &web, "web only", None).await;
    parked(&app, &infra, "infra only", None).await;
    let web_s = web_id.to_string();
    let post = |fields: Vec<(&'static str, String)>| {
        let mut body = vec![("csrf", csrf.clone()), ("project", web_s.clone())];
        body.extend(fields);
        Request::post(format!("/ui/tasks/{}/rank", shared.id))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(header::COOKIE, &cookie)
            .header("hx-request", "true")
            .body(Body::from(serde_urlencoded::to_string(&body).unwrap()))
            .unwrap()
    };
    let titles = |page: &Page| {
        select_texts(
            page,
            ".backlog-list > .backlog-row > .backlog-line .queue-title",
        )
    };
    // Ranked on B's backlog, then unranked: both answers are B's section, with B's tasks.
    for fields in [
        vec![("after", String::new()), ("before", own.id.to_string())],
        vec![("clear", "1".to_string())],
    ] {
        let frag = app.send(post(fields)).await;
        assert_eq!(frag.status, StatusCode::OK, "{}", frag.body);
        assert_eq!(
            frag.attrs("section.backlog-project", "id"),
            [format!("backlog-{web_id}")]
        );
        let shown = titles(&frag);
        assert!(shown.contains(&"spans both".to_string()), "{shown:?}");
        assert!(shown.contains(&"web only".to_string()), "{shown:?}");
        assert!(!shown.contains(&"infra only".to_string()), "{shown:?}");
    }
}

#[tokio::test]
async fn ranking_a_subtask_of_a_shared_epic_keeps_its_section() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let web = app.agent(WEB_APP, "mac", "claude-code").await;
    let web_id = web.project.as_ref().unwrap().id;
    let epic = app
        .state
        .tasks
        .create(
            Caller::Agent(&infra),
            NewTask {
                project_id: infra.agent.project_id.unwrap(),
                extra_projects: vec![web_id],
                title: "shared epic".into(),
                body: "body".into(),
                backlog: true,
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    let a = parked(&app, &infra, "step a", Some(epic.id)).await;
    app.clock.advance(time::Duration::minutes(1));
    let b = parked(&app, &infra, "step b", Some(epic.id)).await;
    parked(&app, &infra, "infra only", None).await;
    let body = serde_urlencoded::to_string([
        ("csrf", csrf.as_str()),
        ("after", ""),
        ("before", &a.id.to_string()),
        ("project", &web_id.to_string()),
    ])
    .unwrap();
    let frag = app
        .send(
            Request::post(format!("/ui/tasks/{}/rank", b.id))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::COOKIE, &cookie)
                .header("hx-request", "true")
                .body(Body::from(body))
                .unwrap(),
        )
        .await;
    assert_eq!(frag.status, StatusCode::OK, "{}", frag.body);
    assert_eq!(
        frag.attrs("section.backlog-project", "id"),
        [format!("backlog-{web_id}")]
    );
    let text = frag.text();
    assert!(text.contains("shared epic"), "{text}");
    assert!(!text.contains("infra only"), "{text}");
    assert!(
        frag.body
            .contains("Moved “step b”: now 1 of 2 in the backlog."),
        "{}",
        frag.body
    );
}

// The topbar's Filter this page hides `[data-nav]` items by their text (static/app.js
// applySearch): every backlog row is one, each project section is a group that hides with its
// last row, and an empty line says when nothing matched.
#[tokio::test]
async fn filter_this_page_reaches_backlog_rows() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let epic = parked(&app, &infra, "phase 2 epic", None).await;
    parked(&app, &infra, "plan 2.1", Some(epic.id)).await;
    parked(&app, &infra, "phase 3", None).await;

    let page = app.get("/ui/backlog", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(
        select_texts(&page, ".backlog-row[data-nav] > .backlog-line .queue-title"),
        ["phase 2 epic", "phase 3"]
    );
    assert_eq!(
        page.attrs(".backlog-project[data-filter-group]", "id")
            .len(),
        1
    );
    assert_eq!(
        page.attrs("[data-filter-empty=search][hidden]", "class")
            .len(),
        1
    );
    let js = include_str!("../../static/app.js");
    assert!(
        js.contains("[data-filter-empty=\"search\"]"),
        "applySearch fills the empty line"
    );
}
