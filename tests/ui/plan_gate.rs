//! The plan gate and the needs-you list: plans, approvals, replies and live refreshes.

use super::*;

#[tokio::test]
async fn new_task_form_has_lead_also_and_plan_first() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let web_app = app.agent(WEB_APP, "mac", "claude-code").await;
    let (lead, other) = (
        infra.agent.project_id.unwrap(),
        web_app.agent.project_id.unwrap(),
    );
    let board = with_rows(&app, "/ui/board", &cookie).await;
    assert!(board.text().contains("Lead project"));
    assert!(board.text().contains("Also involves"));
    assert_eq!(
        select_texts(&board, ".new-task-fallback form input[name=also]").len(),
        2,
        "the no-JavaScript form lists each other project once"
    );
    assert_eq!(
        select_texts(&board, "#new-task-dialog form input[name=also]").len(),
        2,
        "the drawer form lists each other project once"
    );
    assert_eq!(
        select_texts(
            &board,
            ".new-task-fallback form input[name=plan_first][checked]"
        )
        .len(),
        1,
        "plan first is ticked by default in the no-JavaScript form"
    );
    assert_eq!(
        select_texts(
            &board,
            "#new-task-dialog form input[name=plan_first][checked]"
        )
        .len(),
        1,
        "plan first is ticked by default in the drawer form"
    );
    assert!(board.text().contains("Plan first"));

    let csrf = csrf_of(&board);
    let page = app
        .post_form(
            "/ui/tasks",
            Some(&cookie),
            &form(
                &csrf,
                &[
                    ("project", &lead.to_string()),
                    ("also", &other.to_string()),
                    ("also", &lead.to_string()),
                    ("title", "Cross-project"),
                    ("body", ""),
                    ("plan_first", "on"),
                ],
            ),
        )
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    let id: TaskId = page
        .location
        .unwrap()
        .strip_prefix("/ui/tasks/")
        .unwrap()
        .parse()
        .unwrap();
    let task = app.state.store.get_task(id).await.unwrap().unwrap();
    assert!(task.requires_plan);
    assert_eq!(task.project_id, lead);
    assert_eq!(
        app.state.store.task_projects(id).await.unwrap(),
        vec![other]
    );

    // Unticked: no gate.
    let page = app
        .post_form(
            "/ui/tasks",
            Some(&cookie),
            &form(&csrf, &[("project", &lead.to_string()), ("title", "Plain")]),
        )
        .await;
    let id: TaskId = page
        .location
        .unwrap()
        .strip_prefix("/ui/tasks/")
        .unwrap()
        .parse()
        .unwrap();
    assert!(
        !app.state
            .store
            .get_task(id)
            .await
            .unwrap()
            .unwrap()
            .requires_plan
    );
}

#[tokio::test]
async fn plan_is_approved_from_the_task_page() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let task = submitted_plan(&app, &infra, "Gated work").await;
    let path = format!("/ui/tasks/{}", task.id);

    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.text().contains("Plan awaiting your approval"));
    // The plan's markdown is rendered: a numbered list.
    assert_eq!(
        select_texts(&page, "#plan .plan-body ol > li"),
        ["platform-infra: add the bucket", "web-app: read it"]
    );
    assert_eq!(
        select_texts(&page, "#plan button"),
        ["Approve plan", "Request changes"]
    );
    assert_eq!(select_texts(&page, ".msg-kind"), ["plan"]);
    assert!(select_texts(&page, ".task-meta .status")[0].contains("plan awaiting you"));

    // CSRF is required; a note is required to request changes.
    let csrf = csrf_of(&page);
    let refused = app
        .post_form(&format!("{path}/plan/approve"), Some(&cookie), "")
        .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    let plan = input_value(&page, "#plan input[name=plan]");
    let refused = app
        .post_form(
            &format!("{path}/plan/changes"),
            Some(&cookie),
            &form(&csrf, &[("note", " "), ("plan", &plan)]),
        )
        .await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);

    let page = app
        .post_form(
            &format!("{path}/plan/changes"),
            Some(&cookie),
            &form(&csrf, &[("note", "Do web-app first"), ("plan", &plan)]),
        )
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    let t = app.state.store.get_task(task.id).await.unwrap().unwrap();
    assert_eq!(t.plan_state, axle::domain::PlanState::ChangesRequested);
    let page = app.get(&path, Some(&cookie)).await;
    assert!(
        select_texts(&page, "#plan button").is_empty(),
        "nothing to decide"
    );
    assert!(page.text().contains("Do web-app first"));

    // Resubmitted, then approved.
    app.state
        .tasks
        .propose_plan(
            &infra,
            task.id,
            "web-app first, then platform-infra".into(),
            None,
        )
        .await
        .unwrap();
    let plan = input_value(
        &app.get(&path, Some(&cookie)).await,
        "#plan input[name=plan]",
    );
    let page = app
        .post_form(
            &format!("{path}/plan/approve"),
            Some(&cookie),
            &form(&csrf, &[("plan", &plan)]),
        )
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert_eq!(page.location.as_deref(), Some(path.as_str()));
    let t = app.state.store.get_task(task.id).await.unwrap().unwrap();
    assert_eq!(t.status, axle::domain::TaskStatus::Claimed);
    // Approving again is a conflict.
    let page = app
        .post_form(
            &format!("{path}/plan/approve"),
            Some(&cookie),
            &form(&csrf, &[("plan", &plan)]),
        )
        .await;
    assert_eq!(page.status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn human_adds_projects_from_the_task_page() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let web_app = app.agent(WEB_APP, "mac", "claude-code").await;
    let other = web_app.agent.project_id.unwrap();
    let task = app.task(&infra, "Parent", None).await;
    let path = format!("/ui/tasks/{}", task.id);
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(select_texts(&page, "#add-project option").len(), 1);
    let csrf = csrf_of(&page);

    let without = app
        .post_form(
            &format!("{path}/projects"),
            Some(&cookie),
            &format!("project={other}"),
        )
        .await;
    assert_eq!(without.status, StatusCode::FORBIDDEN);
    let page = app
        .post_form(
            &format!("{path}/projects"),
            Some(&cookie),
            &form(&csrf, &[("project", &other.to_string())]),
        )
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert_eq!(
        app.state.store.task_projects(task.id).await.unwrap(),
        vec![other]
    );
    let page = app.get(&path, Some(&cookie)).await;
    assert!(
        page.text().contains("Added project acme/web-app"),
        "{}",
        page.text()
    );
    assert!(select_texts(&page, "#add-project option").is_empty());
    // A subtask can now go to the added project; a child cannot take projects.
    let child = app
        .post_form(
            "/ui/tasks",
            Some(&cookie),
            &form(
                &csrf,
                &[
                    ("project", &other.to_string()),
                    ("title", "web-app part"),
                    ("parent", &task.id.to_string()),
                ],
            ),
        )
        .await;
    assert_eq!(child.status, StatusCode::SEE_OTHER, "{}", child.body);
    let child_path = child.location.unwrap();
    let page = app
        .post_form(
            &format!("{child_path}/projects"),
            Some(&cookie),
            &form(
                &csrf,
                &[("project", &infra.agent.project_id.unwrap().to_string())],
            ),
        )
        .await;
    assert_eq!(page.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn needs_you_cards_match_the_count() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;

    // Nothing waiting: the strip is hidden and the count is zero.
    let board = with_rows(&app, "/ui/board", &cookie).await;
    assert_eq!(select_texts(&board, "#needs-you[hidden]").len(), 1);
    // Its summary is pushed on the live stream, computed once for every tab.
    assert_eq!(
        select_texts(
            &board,
            "#needs-you[sse-swap='needs-strip'][hx-get^='/ui/needs-you']"
        )
        .len(),
        1
    );
    assert!(
        select_texts(&board, "#pulse")
            .join(" ")
            .contains("0 need you")
    );

    // A plan, a review of the human's task, an urgent and a normal message.
    let plan = submitted_plan(&app, &infra, "Gated work").await;
    let review = app
        .state
        .tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: infra.agent.project_id.unwrap(),
                title: "Check my thing".into(),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    app.claim(&infra, review.id).await;
    app.state
        .tasks
        .to_review(&infra, review.id, None)
        .await
        .unwrap();
    for (importance, subject) in [
        (Importance::Urgent, "Prod is down"),
        (Importance::Normal, "fyi"),
    ] {
        app.state
            .messages
            .send(
                &Actor::Agent(infra.agent.id, infra.session.id),
                NewMessage {
                    to: Address::Human,
                    subject: Some(subject.into()),
                    body: "details".into(),
                    importance,
                    reply_to: None,
                },
            )
            .await
            .unwrap();
    }
    app.clock.advance(time::Duration::minutes(12));

    for path in ["/ui/board"] {
        let page = with_rows(&app, path, &cookie).await;
        assert_eq!(select_texts(&page, "#needs-you[hidden]").len(), 0, "{path}");
        let whats = select_texts(&page, "#needs-you .need-what");
        assert_eq!(whats.len(), 3, "{path}: {whats:?} {}", page.text());
        assert!(whats[0].starts_with("Approve plan"));
        assert!(whats[1].starts_with("Review"));
        assert!(whats[2].starts_with("Reply"));
        assert_eq!(
            select_texts(&page, "#needs-you .card-title"),
            ["Gated work", "Check my thing", "Prod is down"]
        );
        assert!(select_texts(&page, ".need-wait")[0].contains("12m"));
        assert!(
            select_texts(&page, "#pulse")
                .join(" ")
                .contains("3 need you")
        );
        let link = Selector::parse("#pulse a[href='/ui/needs']").unwrap();
        assert_eq!(page.html().select(&link).count(), 1);
    }
    // The board's Claimed column shows the planning task with its plan state in words.
    let board = with_rows(&app, "/ui/board", &cookie).await;
    assert_eq!(
        select_texts(&board, ".column[data-status=claimed] .card .status"),
        ["plan awaiting you"]
    );
    // The rows (loaded when the strip opens) are the same; approving inline returns to the
    // board.
    assert_eq!(select_texts(&board, ".need-row").len(), 3);
    let csrf = csrf_of(&board);
    let plan_id = input_value(&board, ".need-row input[name=plan]");
    let page = app
        .post_form(
            &format!("/ui/tasks/{}/plan/approve", plan.id),
            Some(&cookie),
            &form(&csrf, &[("back", "/ui/board"), ("plan", &plan_id)]),
        )
        .await;
    assert_eq!(page.location.as_deref(), Some("/ui/board#needs-you"));
    let board = with_rows(&app, "/ui/board", &cookie).await;
    assert_eq!(select_texts(&board, ".need-row").len(), 2);
    let pulse = app.get("/ui/pulse", Some(&cookie)).await;
    assert_eq!(select_texts(&pulse, ".pulse-item")[2], "2 need you");
}

#[tokio::test]
async fn a_stale_plan_decision_shows_the_new_plan() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let task = submitted_plan(&app, &infra, "Gated work").await;
    let path = format!("/ui/tasks/{}", task.id);
    let page = app.get(&path, Some(&cookie)).await;
    let csrf = csrf_of(&page);
    let seen = input_value(&page, "#plan input[name=plan]");
    let board = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(input_value(&board, ".need-card input[name=plan]"), seen);

    // The agent replaces the plan while the human is reading the old one.
    app.state
        .tasks
        .propose_plan(&infra, task.id, "A different plan".into(), None)
        .await
        .unwrap();
    for (action, extra) in [("approve", None), ("changes", Some("smaller"))] {
        let mut fields = vec![("plan", seen.as_str()), ("back", "/ui/board")];
        if let Some(note) = extra {
            fields.push(("note", note));
        }
        let page = app
            .post_form(
                &format!("{path}/plan/{action}"),
                Some(&cookie),
                &form(&csrf, &fields),
            )
            .await;
        assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
        assert_eq!(
            page.location.as_deref(),
            Some(format!("{path}?plan_changed=1#plan").as_str())
        );
    }
    let t = app.state.store.get_task(task.id).await.unwrap().unwrap();
    assert_eq!(t.plan_state, axle::domain::PlanState::Submitted);
    let page = app
        .get(&format!("{path}?plan_changed=1"), Some(&cookie))
        .await;
    assert!(
        select_texts(&page, "#plan .error")[0].contains("The plan changed"),
        "{}",
        page.text()
    );
    assert_eq!(
        select_texts(&page, "#plan .plan-body"),
        ["A different plan"]
    );
    assert_ne!(input_value(&page, "#plan input[name=plan]"), seen);
}

#[tokio::test]
async fn needs_you_shows_every_review_and_peeks_without_delivering() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let other = app.agent(INFRA, "linux", "codex").await;
    // A task an agent created, now in review: it waits on someone too.
    let t = app.task(&infra, "Agent-made work", None).await;
    app.claim(&other, t.id).await;
    app.state.tasks.to_review(&other, t.id, None).await.unwrap();
    let urgent = app
        .state
        .messages
        .send(
            &Actor::Agent(infra.agent.id, infra.session.id),
            NewMessage {
                to: Address::Human,
                subject: Some("Prod is down".into()),
                body: "details".into(),
                importance: Importance::Urgent,
                reply_to: None,
            },
        )
        .await
        .unwrap();
    // A review of an agent's task waits its grace period (`needs_you.escalate_after_hours`).
    app.clock.advance(time::Duration::hours(6));
    let board = with_rows(&app, "/ui/board", &cookie).await;
    assert_eq!(
        select_texts(&board, "#needs-you .card-title"),
        ["Agent-made work", "Prod is down"]
    );
    app.get("/ui/pulse", Some(&cookie)).await;
    app.get("/ui/needs-you", Some(&cookie)).await;
    let receipt = app
        .state
        .store
        .message_receipts(&[urgent.id])
        .await
        .unwrap();
    assert_eq!(
        receipt[0].delivered, 0,
        "showing the strip delivers nothing"
    );
}

#[tokio::test]
async fn replying_or_dismissing_clears_a_reply_card() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let other = app.agent(INFRA, "linux", "codex").await;
    let first = urgent_to_human(&app, &infra, "Prod is down").await;
    let second = urgent_to_human(&app, &infra, "Heads up").await;
    assert_eq!(
        need_titles(&app, &cookie).await,
        (
            vec!["Prod is down".to_string(), "Heads up".to_string()],
            "2 need you".to_string()
        )
    );
    let board = app.get("/ui/needs", Some(&cookie)).await;
    let csrf = csrf_of(&board);
    assert_eq!(
        select_texts(
            &board,
            ".need-card[data-need=reply] form[action$=\"/dismiss\"] button"
        ),
        ["Archive", "Archive"]
    );

    // A reply to someone other than the sender is refused and clears nothing.
    let page = app
        .post_form(
            "/ui/messages",
            Some(&cookie),
            &form(
                &csrf,
                &[
                    ("to_kind", "agent"),
                    ("to", &other.agent.id.to_string()),
                    ("reply_to", &first.id.to_string()),
                    ("body", "wrong person"),
                ],
            ),
        )
        .await;
    assert_eq!(
        page.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        page.body
    );
    assert_eq!(need_titles(&app, &cookie).await.0.len(), 2);

    // Replying to the sender archives the human's copy in the same write.
    let mut events = app.state.bus.subscribe();
    let page = app
        .post_form(
            "/ui/messages",
            Some(&cookie),
            &form(
                &csrf,
                &[
                    ("to_kind", "agent"),
                    ("to", &infra.agent.id.to_string()),
                    ("reply_to", &first.id.to_string()),
                    ("body", "on it"),
                ],
            ),
        )
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert!(
        tokio::time::timeout(Duration::from_secs(1), events.recv())
            .await
            .is_ok(),
        "the strip refreshes live"
    );
    assert_eq!(
        need_titles(&app, &cookie).await,
        (vec!["Heads up".to_string()], "1 need you".to_string())
    );
    let receipt = app.state.store.message_receipts(&[first.id]).await.unwrap();
    assert!(receipt[0].replied);
    let agent_mail = app
        .state
        .messages
        .inbox(&infra, axle::service::messages::InboxFilter::default())
        .await
        .unwrap();
    assert!(agent_mail.iter().any(|i| i.message.body == "on it"));

    // Dismiss archives for the human only; it needs CSRF and goes back to the board.
    let path = format!("/ui/inbox/{}/dismiss", second.id);
    let refused = app.post_form(&path, Some(&cookie), "back=/ui/board").await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    let mut events = app.state.bus.subscribe();
    let page = app
        .post_form(&path, Some(&cookie), &form(&csrf, &[("back", "/ui/board")]))
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert_eq!(page.location.as_deref(), Some("/ui/board#needs-you"));
    let event = tokio::time::timeout(Duration::from_secs(1), events.recv())
        .await
        .expect("a live event")
        .unwrap();
    let frames = axle::ui::views::live_frames(&app.state, &event).await;
    assert!(
        frames.iter().any(|(name, _)| name == "overview"),
        "{frames:?}"
    );
    assert_eq!(
        need_titles(&app, &cookie).await,
        (vec![], "0 need you".to_string())
    );
    let receipt = app
        .state
        .store
        .message_receipts(&[second.id])
        .await
        .unwrap();
    assert!(!receipt[0].replied);
}

#[tokio::test]
async fn live_refreshes_keep_drafts_and_leases_fresh() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let task = submitted_plan(&app, &infra, "Gated work").await;
    let board = with_rows(&app, "/ui/board", &cookie).await;
    // Leases renewed by heartbeat publish nothing, so lease and presence views re-render on
    // a timer as well as on events.
    assert_eq!(
        select_texts(&board, "#columns[hx-trigger*='every 60s']").len(),
        1
    );
    assert_eq!(
        select_texts(
            &board,
            "#needs-you[data-keep-drafts][hx-trigger*='axl:refresh']"
        )
        .len(),
        1
    );
    let page = app
        .get(&format!("/ui/tasks/{}", task.id), Some(&cookie))
        .await;
    assert_eq!(
        select_texts(
            &page,
            "#task-live[data-keep-drafts][hx-trigger*='every 60s'][hx-trigger*='axl:refresh']"
        )
        .len(),
        1,
        "the plan form inside the live section keeps its draft"
    );
    let js = include_str!("../../static/app.js");
    assert!(js.contains("[data-keep-drafts]") || js.contains("keepDrafts"));
    assert!(js.contains("hasDraft") && js.contains("axl:refresh"));
}

#[tokio::test]
async fn live_refresh_keeps_pagination_cursors() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let task = app.task(&infra, "Long", None).await;
    app.claim(&infra, task.id).await;
    for i in 0..60 {
        app.clock.advance(time::Duration::seconds(1));
        app.state.tasks.renew(&infra, task.id).await.unwrap();
        app.state
            .messages
            .send(
                &Actor::Agent(infra.agent.id, infra.session.id),
                NewMessage {
                    to: Address::Task(task.id),
                    subject: None,
                    body: format!("post {i}"),
                    importance: Importance::Normal,
                    reply_to: None,
                },
            )
            .await
            .unwrap();
    }
    let live = Selector::parse("#task-live").unwrap();
    let refresh = |page: &Page| {
        page.html()
            .select(&live)
            .next()
            .expect("live section")
            .value()
            .attr("hx-get")
            .unwrap()
            .to_string()
    };
    let link = |page: &Page, css: &str| {
        page.html()
            .select(&Selector::parse(css).unwrap())
            .next()
            .expect(css)
            .value()
            .attr("href")
            .unwrap()
            .to_string()
    };
    let path = format!("/ui/tasks/{}", task.id);
    let first = app.get(&path, Some(&cookie)).await;
    assert_eq!(refresh(&first), path, "the newest page refreshes as itself");

    // An earlier thread page and an older history page each refresh as themselves.
    let thread_href = link(&first, "a.earlier");
    let thread_page = app.get(&thread_href, Some(&cookie)).await;
    assert_eq!(refresh(&thread_page), thread_href);
    let history_href = link(&first, "a.older");
    let history_page = app.get(&history_href, Some(&cookie)).await;
    assert_eq!(refresh(&history_page), history_href);

    // Both cursors at once survive, and the refresh re-renders that same older page.
    let thread_cursor = thread_href.split_once('?').unwrap().1;
    let history_cursor = history_href.split_once('?').unwrap().1;
    let both = format!("{path}?{thread_cursor}&{history_cursor}");
    let both_page = app.get(&both, Some(&cookie)).await;
    let again = app.get(&refresh(&both_page), Some(&cookie)).await;
    assert_eq!(refresh(&again), both);
    let bodies = select_texts(&again, ".thread .peer-text");
    assert_eq!(
        bodies.last().unwrap(),
        "post 9",
        "still the earlier thread page"
    );
    assert_eq!(
        select_texts(&again, ".event-kind").last().unwrap(),
        "created",
        "still the older history page"
    );
}

#[tokio::test]
async fn live_refresh_updates_task_actions() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let task = app.task(&infra, "Actionable", None).await;
    let path = format!("/ui/tasks/{}", task.id);
    let page = app.get(&path, Some(&cookie)).await;
    assert!(
        select_texts(&page, "#task-actions").len() == 1,
        "the actions sidebar is addressable"
    );
    assert_eq!(
        select_texts(&page, "#task-live[hx-select='#task-live'] #task-actions").len(),
        1,
        "actions refresh as part of the live task section"
    );
    assert_eq!(
        select_texts(&page, "#task-live[data-keep-drafts] #task-actions").len(),
        1,
        "action drafts defer the live task refresh"
    );
    let js = include_str!("../../static/app.js");
    assert!(js.contains("[data-keep-drafts]") || js.contains("keepDrafts"));
    assert!(js.contains("hasDraft") && js.contains("axl:refresh"));
    let actions = |p: &Page| select_texts(p, "#task-actions").join(" ");
    assert!(!actions(&page).contains("Force release"), "open task");

    // An agent claims it: the refresh response now carries Force release.
    app.claim(&infra, task.id).await;
    let live = Selector::parse("#task-live").unwrap();
    let hx_get = page
        .html()
        .select(&live)
        .next()
        .unwrap()
        .value()
        .attr("hx-get")
        .unwrap()
        .to_string();
    let refreshed = app.get(&hx_get, Some(&cookie)).await;
    assert!(
        actions(&refreshed).contains("Force release"),
        "{}",
        actions(&refreshed)
    );

    // Completion removes the stale actions again.
    app.state
        .tasks
        .complete(
            &infra,
            task.id,
            Completion {
                summary: "done".into(),
                ..Completion::default()
            },
        )
        .await
        .unwrap();
    let done = app.get(&hx_get, Some(&cookie)).await;
    assert!(
        !actions(&done).contains("Force release"),
        "{}",
        actions(&done)
    );
    assert!(
        !actions(&done).contains("Cancel task"),
        "{}",
        actions(&done)
    );
}

#[tokio::test]
async fn cmd_enter_sends_message_forms() {
    let app = app().await;
    let cookie = app.login().await;

    // app.js carries the one delegated handler, and the CSP is unchanged.
    let js = app.get("/ui/static/app.js", None).await;
    assert!(js.body.contains("requestSubmit") && js.body.contains("isComposing"));
    assert!(js.body.contains("metaKey") && js.body.contains("ctrlKey"));
    let res = app
        .router
        .clone()
        .oneshot(
            Request::get("/ui/board")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let csp = res.headers()[header::CONTENT_SECURITY_POLICY]
        .to_str()
        .unwrap()
        .to_string();
    assert!(csp.contains("script-src 'self'") && !csp.contains("unsafe-inline"));

    // Every page with a textarea names the shortcut in words next to its send button.
    let agent = app.agent("proj", "host", "claude-code").await;
    let task = app.task(&agent, "Hinted", None).await;
    for path in [
        "/ui/board".to_string(),
        "/ui/activity".to_string(),
        format!("/ui/tasks/{}", task.id),
    ] {
        let page = app.get(&path, Some(&cookie)).await;
        let textareas = page
            .html()
            .select(&Selector::parse("textarea").unwrap())
            .count();
        let hints = select_texts(&page, "[data-send-hint]");
        assert!(textareas > 0, "{path}: no textarea");
        assert!(
            !hints.is_empty() && hints.iter().all(|h| h.contains("Enter to send")),
            "{path}: {hints:?}"
        );
    }
}

/// Only a plan that offers options needs one chosen: a plain approval of a plan without
/// options approves, with or without a note, and keeps the note.
#[tokio::test]
async fn plain_approval_with_a_note_works_on_a_plan_without_options() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let task = submitted_plan(&app, &infra, "Plain work").await;
    let path = format!("/ui/tasks/{}", task.id);
    let page = app.get(&path, Some(&cookie)).await;
    assert!(select_texts(&page, "#plan .plan-quick button").is_empty());
    let csrf = csrf_of(&page);
    let plan = input_value(&page, "#plan input[name=plan]");
    let done = app
        .post_form(
            &format!("{path}/plan/approve"),
            Some(&cookie),
            &form(&csrf, &[("plan", &plan), ("note", "go ahead")]),
        )
        .await;
    assert_eq!(done.location.as_deref(), Some(path.as_str()));
    let detail = app.state.tasks.get(task.id).await.unwrap();
    assert_eq!(detail.task.status, TaskStatus::Claimed);
    let approved = detail
        .events
        .iter()
        .rev()
        .find(|e| e.kind == axle::domain::TaskEventKind::PlanApproved)
        .unwrap();
    assert_eq!(approved.note.as_deref(), Some("go ahead"));

    // Without a note it approves too, recording no choice.
    let bare = submitted_plan(&app, &infra, "Bare work").await;
    let path = format!("/ui/tasks/{}", bare.id);
    let page = app.get(&path, Some(&cookie)).await;
    let plan = input_value(&page, "#plan input[name=plan]");
    app.post_form(
        &format!("{path}/plan/approve"),
        Some(&cookie),
        &form(&csrf_of(&page), &[("plan", &plan)]),
    )
    .await;
    let detail = app.state.tasks.get(bare.id).await.unwrap();
    assert_eq!(detail.task.status, TaskStatus::Claimed);
}

/// The task page shows where the work lives once the session has reported it.
#[tokio::test]
async fn task_page_shows_the_workspace() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let task = app.task(&infra, "Resume me", None).await;
    let path = format!("/ui/tasks/{}", task.id);
    let page = app.get(&path, Some(&cookie)).await;
    assert!(select_texts(&page, ".workspace-line").is_empty());
    app.claim(&infra, task.id).await;
    app.state
        .tasks
        .capture_workspace(
            &infra,
            &axle::service::tasks::WorkspaceInput::new("/Users/me/axle", Some("feat/x")).unwrap(),
        )
        .await
        .unwrap();
    let page = app.get(&path, Some(&cookie)).await;
    let line = select_texts(&page, ".workspace-line").join(" ");
    assert!(
        line.starts_with("Workspace mac:/Users/me/axle branch feat/x"),
        "{line}"
    );
    assert!(line.contains("reported by the session"), "{line}");
}

/// `needs_you.min_importance`: which mail to the human makes a Needs you card, by the
/// sending agent's project, the owner's default for the rest.
#[tokio::test]
async fn needs_you_follows_the_importance_threshold() {
    use axle::settings::SettingScope;
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let project = infra.agent.project_id.unwrap();
    for (subject, importance) in [
        ("normal mail", Importance::Normal),
        ("high mail", Importance::High),
        ("urgent mail", Importance::Urgent),
    ] {
        app.state
            .messages
            .send(
                &Actor::Agent(infra.agent.id, infra.session.id),
                NewMessage {
                    to: Address::Human,
                    subject: Some(subject.into()),
                    body: "please look".into(),
                    importance,
                    reply_to: None,
                },
            )
            .await
            .unwrap();
        app.clock.advance(time::Duration::seconds(1));
    }
    let set = |scope: SettingScope, value: &'static str| {
        let state = app.state.clone();
        async move {
            axle::service::settings::set(
                &*state.store,
                state.clock.now(),
                scope,
                "needs_you.min_importance",
                &serde_json::json!(value),
            )
            .await
            .unwrap();
        }
    };
    // The built-in default: high and above.
    assert_eq!(
        need_titles(&app, &cookie).await,
        (
            vec!["high mail".to_string(), "urgent mail".to_string()],
            "2 need you".to_string()
        )
    );
    set(SettingScope::User, "urgent").await;
    assert_eq!(
        need_titles(&app, &cookie).await.0,
        vec!["urgent mail".to_string()]
    );
    // The project's own threshold wins over the owner's.
    set(SettingScope::Project(project), "normal").await;
    assert_eq!(
        need_titles(&app, &cookie).await,
        (
            vec![
                "normal mail".to_string(),
                "high mail".to_string(),
                "urgent mail".to_string()
            ],
            "3 need you".to_string()
        )
    );
}

mod priority {
    use super::*;
    use axle::domain::Priority;

    #[tokio::test]
    async fn needs_card_shows_priority() {
        let app = app().await;
        let cookie = app.login().await;
        let a = app.agent(INFRA, "mac", "claude-code").await;
        let b = app.agent(INFRA, "linux", "codex").await;
        submitted_plan(&app, &a, "plain plan").await;
        let high = submitted_plan(&app, &b, "high plan").await;
        app.state
            .tasks
            .set_priority(Caller::Human, high.id, Priority::High)
            .await
            .unwrap();
        let board = app.get("/ui/needs", Some(&cookie)).await;
        assert_eq!(
            select_texts(&board, "#needs-you .need-card [data-chip^=priority-]"),
            ["high priority"]
        );
        assert_eq!(
            select_texts(&board, "#needs-you .need-card [data-chip=priority-high]"),
            ["high priority"]
        );
    }

    #[tokio::test]
    async fn needs_sorts_priority_within_kind() {
        let app = app().await;
        let cookie = app.login().await;
        let a = app.agent(INFRA, "mac", "claude-code").await;
        let b = app.agent(INFRA, "linux", "codex").await;
        let c = app.agent(INFRA, "pi", "opencode").await;
        submitted_plan(&app, &a, "older normal").await;
        app.clock.advance(time::Duration::minutes(1));
        let low = submitted_plan(&app, &b, "middle low").await;
        app.clock.advance(time::Duration::minutes(1));
        let urgent = submitted_plan(&app, &c, "newest urgent").await;
        for (t, p) in [(low.id, Priority::Low), (urgent.id, Priority::Urgent)] {
            app.state
                .tasks
                .set_priority(Caller::Human, t, p)
                .await
                .unwrap();
        }
        // A reply card stays after the plans, whatever their priority.
        urgent_to_human(&app, &a, "question").await;
        let (titles, _) = need_titles(&app, &cookie).await;
        assert_eq!(
            titles,
            ["newest urgent", "older normal", "middle low", "question"]
        );
    }
}

/// A plan's card and task page say which model it was written on, or that none was reported
/// (only a flag: the plan can still be approved).
#[tokio::test]
async fn plan_shows_the_model_it_was_written_on() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let task = submitted_plan(&app, &infra, "Split the bucket").await;
    let path = format!("/ui/tasks/{}", task.id);
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, "#needs-you .plan-model"),
        ["Model not reported"]
    );
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, "#plan .plan-model"),
        ["Model not reported"]
    );
    assert!(
        !select_texts(&page, "#plan button").is_empty(),
        "still decidable"
    );

    app.state
        .tasks
        .propose_plan_on(
            &infra,
            task.id,
            "the same plan, on the top model".into(),
            None,
            Some("claude-opus-5-5".into()),
            Vec::new(),
        )
        .await
        .unwrap();
    let page = app.get("/ui/needs", Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, "#needs-you .plan-model"),
        ["Planned on claude-opus-5-5"]
    );
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, "#plan .plan-model"),
        ["Planned on claude-opus-5-5"]
    );
}

// ---- automatic plan approval (`work.plan_auto_approve`) ----

async fn plan_auto_on(app: &App, mode: &str) {
    for (key, value) in [
        ("work.plan_auto_approve", serde_json::json!(mode)),
        ("work.plan_low", serde_json::json!(["docs/**"])),
    ] {
        app.state
            .store
            .put_setting(
                axle::settings::SettingScope::User,
                key,
                Some(&value),
                "human",
                axle::clock::Clock::now(&*app.clock),
            )
            .await
            .unwrap();
    }
}

/// A small owner task claimed by `by` with a docs path and a plan submitted for automatic
/// approval (`size` decides whether it is eligible).
async fn auto_plan(app: &App, by: &Resolved, size: axle::domain::TaskSize) -> (Task, String) {
    let task = app
        .state
        .tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: by.agent.project_id.unwrap(),
                title: "Fix the docs example".into(),
                requires_plan: Some(true),
                estimate: axle::service::sizing::NewEstimate {
                    size: Some(size),
                    ..Default::default()
                },
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    app.claim(by, task.id).await;
    app.state
        .tasks
        .declare_paths(by, task.id, &["docs/cli.md".to_string()])
        .await
        .unwrap();
    let (_, plan, _) = app
        .state
        .tasks
        .propose_plan_auto(
            by,
            task.id,
            "Correct the example in docs/cli.md.".into(),
            None,
            None,
            Vec::new(),
            Some("Corrects one example.".into()),
            Vec::new(),
        )
        .await
        .unwrap()
        .into_plan()
        .unwrap();
    (task, plan.id.to_string())
}

#[tokio::test]
async fn plan_auto_countdown_and_stop_on_every_surface() {
    let app = app().await;
    plan_auto_on(&app, "15m").await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let (task, plan) = auto_plan(&app, &infra, axle::domain::TaskSize::S).await;
    let path = format!("/ui/tasks/{}", task.id);
    let stop = format!("{path}/plan/stop");

    let page = app.get(&path, Some(&cookie)).await;
    let csrf = csrf_of(&page);
    assert_eq!(
        select_texts(&page, "#plan .plan-auto [data-chip=plan-auto]"),
        ["Auto-approves in 15 min"]
    );
    assert!(page.text().contains("2026-"), "the absolute deadline");
    assert!(page.text().contains(" UTC"), "in UTC");
    assert_eq!(
        input_value(&page, "#plan form.plan-auto-stop input[name=plan]"),
        plan
    );
    assert_eq!(
        input_value(&page, "#plan form.plan-auto-stop input[name=csrf]"),
        csrf
    );
    // Manual review stays available beside Stop.
    assert!(
        select_texts(&page, "#plan button")
            .iter()
            .any(|b| b == "Approve plan")
    );

    // Both board densities, the card refresh and Needs you, each with this session's token.
    let board = app.get("/ui/board", Some(&cookie)).await;
    assert!(board.body.contains("Auto-approves in 15 min"), "board");
    assert!(
        board.body.contains(&format!("action=\"{stop}\"")),
        "board Stop"
    );
    assert!(!board.body.contains("__AXL_BOARD_CSRF_PLACEHOLDER__"));
    for density in ["detailed", "compact"] {
        let set = app
            .get(&format!("/ui/board/density?set={density}"), Some(&cookie))
            .await;
        let with = format!("{cookie}; {}", cookie_pair(&set.set_cookie.unwrap()));
        let card = app.get(&format!("{path}/card"), Some(&with)).await;
        assert!(card.body.contains("Auto-approves in 15 min"), "{density}");
        assert_eq!(
            input_value(&card, "form.plan-auto-stop input[name=csrf]"),
            csrf,
            "{density}"
        );
        let columns = app.get("/ui/board/columns", Some(&with)).await;
        assert!(
            !columns.body.contains("__AXL_BOARD_CSRF_PLACEHOLDER__"),
            "{density}"
        );
    }
    let needs = app.get("/ui/needs", Some(&cookie)).await;
    assert!(needs.body.contains("Auto-approves in 15 min"), "Needs you");
    assert!(
        needs.body.contains(&format!("action=\"{stop}\"")),
        "Needs you Stop"
    );

    // Another owner session sees its own token, never this one's (cached fragments).
    let other = app.login().await;
    let theirs = app.get("/ui/board/columns", Some(&other)).await;
    let their_csrf = csrf_of(&app.get(&path, Some(&other)).await);
    assert_ne!(their_csrf, csrf);
    assert!(!theirs.body.contains(&csrf));

    // Due, then overdue.
    app.clock.advance(time::Duration::minutes(15));
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, "#plan [data-chip=plan-auto]"),
        ["Auto-approval due"]
    );
    app.clock.advance(time::Duration::minutes(1));
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, "#plan [data-chip=plan-auto]"),
        ["Auto-approval overdue"]
    );
    let _ = stop;
}

#[tokio::test]
async fn plan_auto_stop_applies_only_to_the_intended_plan() {
    let app = app().await;
    plan_auto_on(&app, "15m").await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let (task, plan) = auto_plan(&app, &infra, axle::domain::TaskSize::S).await;
    let path = format!("/ui/tasks/{}", task.id);
    let stop = format!("{path}/plan/stop");
    let csrf = csrf_of(&app.get(&path, Some(&cookie)).await);

    // No token: refused. A bad plan id: refused. Another plan: nothing pending.
    let refused = app
        .post_form(&stop, Some(&cookie), &format!("plan={plan}"))
        .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    let bad = app
        .post_form(&stop, Some(&cookie), &form(&csrf, &[("plan", "nope")]))
        .await;
    assert_eq!(bad.status, StatusCode::UNPROCESSABLE_ENTITY);
    let other = axle::domain::MessageId::new().to_string();
    let wrong = app
        .post_form(&stop, Some(&cookie), &form(&csrf, &[("plan", &other)]))
        .await;
    assert_eq!(wrong.status, StatusCode::SEE_OTHER);
    assert_eq!(
        wrong.location.as_deref(),
        Some(format!("{path}?auto=none#plan").as_str())
    );
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, "#plan [data-chip=plan-auto]"),
        ["Auto-approves in 15 min"]
    );

    // The real Stop, without JavaScript: a plain POST that returns to the task.
    let stopped = app
        .post_form(&stop, Some(&cookie), &form(&csrf, &[("plan", &plan)]))
        .await;
    assert_eq!(stopped.status, StatusCode::SEE_OTHER);
    assert_eq!(stopped.location.as_deref(), Some(path.as_str()));
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, "#plan [data-chip=plan-auto]"),
        ["Auto-approval stopped"]
    );
    assert!(page.text().contains("Review this plan manually"));
    assert!(select_texts(&page, "#plan form.plan-auto-stop button").is_empty());
    assert!(
        select_texts(&page, "#plan button")
            .iter()
            .any(|b| b == "Approve plan")
    );
    // Again: says nothing was pending.
    let again = app
        .post_form(&stop, Some(&cookie), &form(&csrf, &[("plan", &plan)]))
        .await;
    let page = app
        .get(again.location.as_deref().unwrap(), Some(&cookie))
        .await;
    assert!(page.text().contains("No automatic approval was pending"));
    // Past the deadline nothing approves it; the owner still can.
    app.clock.advance(time::Duration::hours(1));
    assert_eq!(app.state.tasks.tick_plan_auto().await.unwrap(), 0);
    let approved = app
        .post_form(
            &format!("{path}/plan/approve"),
            Some(&cookie),
            &form(&csrf, &[("plan", &plan)]),
        )
        .await;
    assert_eq!(approved.status, StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn plan_auto_manual_retrying_and_late_stop_say_why() {
    let app = app().await;
    plan_auto_on(&app, "5m").await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;

    // Ineligible: the plan panel lists why and offers no Stop.
    let (task, _) = auto_plan(&app, &infra, axle::domain::TaskSize::M).await;
    let page = app
        .get(&format!("/ui/tasks/{}", task.id), Some(&cookie))
        .await;
    assert_eq!(
        select_texts(&page, "#plan [data-chip=plan-auto]"),
        ["Needs manual review"]
    );
    assert!(
        select_texts(&page, "#plan .plan-auto-detail li")
            .iter()
            .any(|r| r.contains("XS or S"))
    );
    assert!(select_texts(&page, "#plan form.plan-auto-stop button").is_empty());

    // A transient failure shows the next try.
    let (task, plan) = auto_plan(&app, &infra, axle::domain::TaskSize::S).await;
    app.clock.advance(time::Duration::minutes(5));
    let now = axle::clock::Clock::now(&*app.clock);
    let claimed = app
        .state
        .store
        .claim_effects_of_kind(
            axle::service::plan_auto::KIND,
            axle::store::EffectClaim {
                now,
                lease: axle::service::plan_auto::LEASE,
                limit: 10,
            },
        )
        .await
        .unwrap();
    let job = claimed.iter().find(|e| e.effect_key == plan).unwrap();
    axle::service::effects::EffectsService::new(app.state.store.clone())
        .retry(job, now, "transient")
        .await
        .unwrap();
    let path = format!("/ui/tasks/{}", task.id);
    let page = app.get(&path, Some(&cookie)).await;
    assert!(page.text().contains("next try at"), "{}", page.text());
    assert!(!select_texts(&page, "#plan form.plan-auto-stop button").is_empty());

    // Approved before the Stop arrived: the page says so.
    app.clock.advance(time::Duration::minutes(1));
    assert_eq!(app.state.tasks.tick_plan_auto().await.unwrap(), 1);
    let csrf = csrf_of(&app.get(&path, Some(&cookie)).await);
    let late = app
        .post_form(
            &format!("{path}/plan/stop"),
            Some(&cookie),
            &form(&csrf, &[("plan", &plan)]),
        )
        .await;
    let page = app
        .get(late.location.as_deref().unwrap(), Some(&cookie))
        .await;
    assert!(
        page.text()
            .contains("already approved this plan automatically")
    );
}
