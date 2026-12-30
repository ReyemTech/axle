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

// Several at once: the Backlog's bulk bar, its review page and the result page.

/// A backlog task `by` parks with an approved plan (planned, then approved back to it).
async fn approved(app: &App, by: &Resolved, title: &str) -> Task {
    let t = parked(app, by, title, None).await;
    app.state.tasks.plan_this(t.id).await.unwrap();
    app.state.tasks.claim(by, t.id).await.unwrap();
    let (_, plan) = app
        .state
        .tasks
        .propose_plan(by, t.id, "1. build".into(), None)
        .await
        .unwrap();
    let back = app.state.tasks.approve_plan(t.id, plan.id).await.unwrap();
    assert_eq!(back.status, TaskStatus::Backlog);
    back
}

/// Each task's status and version, to show nothing changed.
async fn states(app: &App, ids: &[TaskId]) -> Vec<(TaskStatus, i64)> {
    let mut out = Vec::new();
    for id in ids {
        let t = task_of(app, *id).await;
        out.push((t.status, t.version));
    }
    out
}

fn bulk_query(action: &str, ids: &[String]) -> String {
    let mut q: Vec<(&str, &str)> = vec![("action", action)];
    q.extend(ids.iter().map(|i| ("id", i.as_str())));
    serde_urlencoded::to_string(&q).unwrap()
}

fn bulk_form(csrf: &str, action: &str, ids: &[String]) -> String {
    format!("csrf={csrf}&{}", bulk_query(action, ids))
}

#[tokio::test]
async fn bulk_rows_carry_a_checkbox_and_the_bar() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let a = parked(&app, &infra, "parked a", None).await;
    let b = parked(&app, &infra, "parked b", None).await;
    let planned = parked(&app, &infra, "being planned", None).await;
    app.state.tasks.plan_this(planned.id).await.unwrap();

    let page = app.get("/ui/backlog", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(page.attrs("form#backlog-bulk", "method"), ["get"]);
    assert_eq!(
        page.attrs("form#backlog-bulk", "action"),
        ["/ui/backlog/bulk"]
    );
    assert_eq!(
        page.attrs(
            "form#backlog-bulk button[type=submit][name=action]",
            "value"
        ),
        ["start", "plan"]
    );
    assert_eq!(
        page.attrs("form#backlog-bulk [data-bulk-count][role=status]", "role")
            .len(),
        1
    );
    let mut boxed = page.attrs("input[type=checkbox][name=id][form=backlog-bulk]", "value");
    boxed.sort();
    let mut want = vec![a.id.to_string(), b.id.to_string()];
    want.sort();
    assert_eq!(boxed, want, "only the parked rows");
    let actions = page.attrs("form", "action");
    for t in [&a, &b] {
        assert!(actions.contains(&format!("/ui/tasks/{}/plan-this", t.id)));
        assert!(actions.contains(&format!("/ui/tasks/{}/start", t.id)));
    }
    assert!(
        page.html()
            .select(&Selector::parse("#backlog-bulk select, #backlog-projects select").unwrap())
            .next()
            .is_none(),
        "no select: checkboxes and buttons only"
    );
}

/// Every row of a bulk list puts a cell in the 10px first column, so the title, short id
/// and note sit in the wide second one (else the title wraps one letter per line).
fn assert_bulk_rows_have_a_first_cell(page: &Page, list: &str) {
    let rows = page
        .html()
        .select(&Selector::parse(&format!("{list} > li.child")).unwrap())
        .count();
    assert!(rows > 0, "{list} has no rows");
    let first = page.attrs(&format!("{list} > li.child > :first-child"), "class");
    assert_eq!(first, vec!["child-gap"; rows], "{list}");
    // Only `.child-owner` is pinned to column 2; a loose short id would wrap into column 1.
    let loose = page.attrs(&format!("{list} > li.child > .short-id"), "class");
    assert!(loose.is_empty(), "{list}: short id outside .child-owner");
}

#[tokio::test]
async fn bulk_review_changes_nothing_and_names_each_task() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let a = parked(&app, &infra, "needs a plan", None).await;
    let b = approved(&app, &infra, "already approved").await;
    let c = app.task(&infra, "open task", None).await;
    let ids = [a.id, b.id, c.id];
    let before = states(&app, &ids).await;
    let strs: Vec<String> = ids.iter().map(|i| i.to_string()).collect();

    let page = app
        .get(
            &format!("/ui/backlog/bulk?{}", bulk_query("plan", &strs)),
            Some(&cookie),
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(
        select_texts(&page, "[data-bulk-acts] .child-title"),
        ["needs a plan"]
    );
    let skipped = select_texts(&page, "[data-bulk-skipped] li");
    assert_eq!(skipped.len(), 2, "{skipped:?}");
    assert!(
        skipped[0].contains("already approved")
            && skipped[0].contains("already approved: Start builds it"),
        "{skipped:?}"
    );
    assert!(
        skipped[1].contains("open task") && skipped[1].contains("Not in the backlog"),
        "{skipped:?}"
    );
    let post = "form[method=post][action='/ui/backlog/bulk']";
    assert_eq!(
        page.attrs(&format!("{post} input[name=csrf]"), "name")
            .len(),
        1
    );
    assert_eq!(
        page.attrs(&format!("{post} input[name=id]"), "value"),
        [a.id.to_string()]
    );
    assert_eq!(
        select_texts(&page, &format!("{post} button")),
        ["Request 1 plan"]
    );
    assert_eq!(states(&app, &ids).await, before, "a review changes nothing");
    assert_bulk_rows_have_a_first_cell(&page, "[data-bulk-acts]");
    assert_bulk_rows_have_a_first_cell(&page, "[data-bulk-skipped]");
}

#[tokio::test]
async fn bulk_start_reports_each_task() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let e = parked(&app, &infra, "epic e", None).await;
    let e1 = parked(&app, &infra, "child e1", Some(e.id)).await;
    let t = app
        .state
        .tasks
        .create(
            Caller::Agent(&infra),
            NewTask {
                project_id: infra.agent.project_id.unwrap(),
                title: "needs plan t".into(),
                body: "body".into(),
                requires_plan: Some(true),
                backlog: true,
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    let q = parked(&app, &infra, "plan-only parent", None).await;
    let p = parked(&app, &infra, "under plan p", Some(q.id)).await;
    app.state.tasks.plan_this(q.id).await.unwrap();
    let unknown = TaskId::new();
    let ids: Vec<String> = [e.id, e1.id, t.id, p.id, unknown]
        .iter()
        .map(|i| i.to_string())
        .collect();

    let page = app
        .post_form(
            "/ui/backlog/bulk",
            Some(&cookie),
            &bulk_form(&csrf, "start", &ids),
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let outcomes = select_texts(&page, "[data-bulk-outcome]");
    assert_eq!(outcomes[0], "Started (+1 subtask)");
    assert_eq!(
        outcomes[1],
        format!("Started with {}", axle::domain::short_id(e.id))
    );
    assert_eq!(outcomes[2], "Started");
    assert!(outcomes[3].starts_with("Skipped: "), "{outcomes:?}");
    assert_eq!(outcomes[4], "Skipped: Task not found");
    assert_eq!(select_texts(&page, "#bulk-title"), ["3 started, 2 skipped"]);
    assert_bulk_rows_have_a_first_cell(&page, "[data-bulk-results]");
    let t = task_of(&app, t.id).await;
    assert!(t.status == TaskStatus::Open && t.sanctioned && t.requires_plan);
    assert_eq!(task_of(&app, p.id).await.status, TaskStatus::Backlog);
}

#[tokio::test]
async fn bulk_plan_skips_an_approved_plan() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let a = parked(&app, &infra, "plan a", None).await;
    let b = parked(&app, &infra, "plan b", None).await;
    let d = approved(&app, &infra, "approved d").await;
    let ids: Vec<String> = [a.id, b.id, d.id].iter().map(|i| i.to_string()).collect();

    let before = states(&app, &[a.id, b.id, d.id]).await;
    let refused = app
        .post_form("/ui/backlog/bulk", Some(&cookie), &bulk_query("plan", &ids))
        .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert_eq!(states(&app, &[a.id, b.id, d.id]).await, before);

    let page = app
        .post_form(
            "/ui/backlog/bulk",
            Some(&cookie),
            &bulk_form(&csrf, "plan", &ids),
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let outcomes = select_texts(&page, "[data-bulk-outcome]");
    assert_eq!(outcomes[..2], ["Plan requested", "Plan requested"]);
    assert!(outcomes[2].contains("already approved"), "{outcomes:?}");
    for id in [a.id, b.id] {
        let t = task_of(&app, id).await;
        assert!(t.status == TaskStatus::Open && t.plan_only && t.sanctioned);
    }
    assert_eq!(task_of(&app, d.id).await.status, TaskStatus::Backlog);
}

#[tokio::test]
async fn bulk_refuses_more_than_the_cap() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let mut tasks = Vec::new();
    for i in 0..51 {
        tasks.push(parked(&app, &infra, &format!("task {i}"), None).await);
    }
    let all: Vec<TaskId> = tasks.iter().map(|t| t.id).collect();
    let ids: Vec<String> = all.iter().map(|i| i.to_string()).collect();
    let before = states(&app, &all).await;
    let get = app
        .get(
            &format!("/ui/backlog/bulk?{}", bulk_query("start", &ids)),
            Some(&cookie),
        )
        .await;
    assert_eq!(get.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", get.body);
    let post = app
        .post_form(
            "/ui/backlog/bulk",
            Some(&cookie),
            &bulk_form(&csrf, "start", &ids),
        )
        .await;
    assert_eq!(
        post.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        post.body
    );
    assert_eq!(states(&app, &all).await, before, "nothing changed");
    let none = app
        .get("/ui/backlog/bulk?action=start", Some(&cookie))
        .await;
    assert_eq!(none.status, StatusCode::UNPROCESSABLE_ENTITY);

    let mut fifty: Vec<String> = ids[..50].to_vec();
    fifty.push(ids[0].clone());
    let ok = app
        .get(
            &format!("/ui/backlog/bulk?{}", bulk_query("start", &fifty)),
            Some(&cookie),
        )
        .await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.body);
    assert_eq!(
        select_texts(&ok, "form[method=post][action='/ui/backlog/bulk'] button"),
        ["Start 50 tasks"]
    );
}

#[tokio::test]
async fn bulk_start_of_a_child_before_its_parent_still_starts_the_parent() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let parent = parked(&app, &infra, "parent", None).await;
    let first = parked(&app, &infra, "first child", Some(parent.id)).await;
    let second = parked(&app, &infra, "second child", Some(parent.id)).await;
    let ids = vec![first.id.to_string(), parent.id.to_string()];

    let page = app
        .post_form(
            "/ui/backlog/bulk",
            Some(&cookie),
            &bulk_form(&csrf, "start", &ids),
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(
        select_texts(&page, "[data-bulk-outcome]"),
        ["Started", "Started"],
        "the parent's own Start ran after the child lifted it"
    );
    for id in [parent.id, first.id, second.id] {
        assert_eq!(task_of(&app, id).await.status, TaskStatus::Open, "{id}");
    }
    assert!(task_of(&app, second.id).await.sanctioned);
}

#[tokio::test]
async fn an_empty_backlog_keeps_the_bulk_form_for_rows_a_refresh_brings() {
    let app = app().await;
    let cookie = app.login().await;
    let page = app.get("/ui/backlog", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(
        page.attrs("form#backlog-bulk[hidden]", "action"),
        ["/ui/backlog/bulk"]
    );
    let js = include_str!("../../static/queue.js");
    assert!(
        js.contains("bar.hidden = "),
        "queue.js shows it once rows arrive"
    );
}
