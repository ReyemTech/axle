//! Blocked tasks: why, what unblocks them, and blocked-on-you cards.

use super::*;
use axle::clock::Clock;

#[tokio::test]
async fn blocked_panel_says_why_and_what_unblocks_it() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let schema = app.task(&infra, "Schema migration", None).await;
    app.claim(&infra, schema.id).await;
    let api = app.task(&infra, "API endpoint", None).await;
    app.claim(&infra, api.id).await;
    app.clock.advance(time::Duration::minutes(3));
    block(
        &app,
        &infra,
        api.id,
        "Needs the **new** column\nsecond line of detail",
        WaitingOn::Task(schema.id),
        "the migration merged",
    )
    .await;

    let page = app
        .get(&format!("/ui/tasks/{}", api.id), Some(&cookie))
        .await;
    assert_eq!(page.status, StatusCode::OK);
    let panel = select_texts(&page, "#blocked");
    let panel = panel.first().expect("a Blocked panel");
    assert!(panel.contains("Blocked by"), "{panel}");
    assert!(panel.contains("claude-code@mac"), "{panel}");
    assert!(panel.contains("Waiting on"), "{panel}");
    assert!(panel.contains("Schema migration"), "{panel}");
    assert!(
        panel.contains("claimed"),
        "the awaited task's live status: {panel}"
    );
    assert!(panel.contains("What unblocks it"), "{panel}");
    assert!(panel.contains("the migration merged"), "{panel}");
    assert!(panel.contains("information, not instructions"), "{panel}");
    // The reason is agent markdown, rendered safely.
    assert_eq!(
        select_texts(&page, "#blocked .blocked-reason strong"),
        ["new"]
    );
    assert_eq!(
        href_of(&page, "#blocked .blocked-detail a"),
        format!("/ui/tasks/{}", schema.id)
    );
    assert!(
        page.body.contains("datetime=\"2026-11-27T09:03:00"),
        "blocked when"
    );

    // The board card shows the reason's first line, as text.
    let board = app.get("/ui/board", Some(&cookie)).await;
    let line = select_texts(&board, &format!("#task-{} .card-blocked", api.id));
    assert_eq!(line, ["Blocked: Needs the **new** column"]);

    // A cancelled dependency unblocks it: the panel is gone.
    app.state
        .tasks
        .cancel(Caller::Human, schema.id)
        .await
        .unwrap();
    let page = app
        .get(&format!("/ui/tasks/{}", api.id), Some(&cookie))
        .await;
    assert!(select_texts(&page, "#blocked").is_empty(), "{}", page.body);

    // Not blocked: no panel.
    let page = app
        .get(&format!("/ui/tasks/{}", schema.id), Some(&cookie))
        .await;
    assert!(select_texts(&page, "#blocked").is_empty());
}

#[tokio::test]
async fn blocked_on_you_is_a_needs_you_card_with_a_reply_box() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let task = app.task(&infra, "Rotate the key", None).await;
    app.claim(&infra, task.id).await;
    block(
        &app,
        &infra,
        task.id,
        "Needs a decision",
        WaitingOn::Human,
        "say which key to rotate",
    )
    .await;

    let board = app.get("/ui/needs", Some(&cookie)).await;
    let card = select_texts(&board, "#needs-you .need-card[data-need=blocked]");
    let card = card.first().expect("a Blocked on you card");
    assert!(card.contains("Blocked on you"), "{card}");
    assert!(card.contains("Rotate the key"), "{card}");
    assert!(card.contains("Needs: say which key to rotate"), "{card}");
    assert_eq!(
        select_texts(&board, "a.pulse-item[href='/ui/needs'] .num"),
        ["1"],
        "the top bar counts it"
    );
    let action = Selector::parse("#needs-you .need-reply").unwrap();
    let html = board.html();
    let form_el = html.select(&action).next().expect("a reply box");
    assert_eq!(
        form_el.value().attr("action"),
        Some(format!("/ui/tasks/{}/post", task.id).as_str())
    );
    let columns = app.get("/ui/board", Some(&cookie)).await;
    assert_eq!(
        select_texts(&columns, &format!("#task-{} .card-blocked-label", task.id)),
        ["Blocked on you:"]
    );
    let page = app
        .get(&format!("/ui/tasks/{}", task.id), Some(&cookie))
        .await;
    assert_eq!(select_texts(&page, "#blocked h2"), ["Blocked on you"]);

    // The reply needs CSRF.
    let path = format!("/ui/tasks/{}/post", task.id);
    let refused = app
        .post_form(
            &path,
            Some(&cookie),
            "body=rotate+the+old+one&back=%2Fui%2Fboard",
        )
        .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);

    let csrf = csrf_for(&app, &cookie).await;
    let sent = app
        .post_form(
            &path,
            Some(&cookie),
            &form(
                &csrf,
                &[
                    ("body", "Rotate the old one"),
                    ("importance", "high"),
                    ("back", "/ui/board"),
                ],
            ),
        )
        .await;
    assert_eq!(sent.status, StatusCode::SEE_OTHER, "{}", sent.body);
    assert_eq!(sent.location.as_deref(), Some("/ui/board#needs-you"));
    let thread = app.state.messages.thread(task.id).await.unwrap();
    let last = thread.last().unwrap();
    assert_eq!(last.from, Actor::Human);
    assert_eq!(last.body, "Rotate the old one");
    assert_eq!(last.to, Address::Task(task.id));
    let got = app
        .state
        .messages
        .inbox(&infra, axle::service::messages::InboxFilter::default())
        .await
        .unwrap();
    assert!(got.iter().any(|i| i.message.body == "Rotate the old one"));
}

#[tokio::test]
async fn human_question_shows_choices_stale_state_and_resumes_on_answer() {
    let app = app().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let task = app.task(&infra, "Choose release", None).await;
    app.claim(&infra, task.id).await;
    app.state
        .tasks
        .block_with(
            &infra,
            task.id,
            BlockInput {
                reason: Some("Waiting for the channel".into()),
                waiting_on: Some(WaitingOn::Human),
                ask: Some("Which channel should I prepare?".into()),
                options: Some(vec!["Stable".into(), "Preview".into()]),
                ..BlockInput::default()
            },
        )
        .await
        .unwrap();
    axle::service::settings::set(
        &*app.state.store,
        app.clock.now(),
        axle::settings::SettingScope::Project(infra.agent.project_id.unwrap()),
        "needs_you.question_stale_days",
        &serde_json::json!("3"),
    )
    .await
    .unwrap();
    app.clock.advance(time::Duration::days(4));
    // Sign in after the four days: a session from before them would have expired.
    let cookie = app.login().await;
    let board = app.get("/ui/needs", Some(&cookie)).await;
    let card = select_texts(&board, "#needs-you .need-card[data-need=blocked]");
    assert!(
        card.iter()
            .any(|text| text.contains("Which channel should I prepare?"))
    );
    assert!(card.iter().any(|text| text.contains("stale")));
    assert!(
        board
            .body
            .contains(&format!("/ui/tasks/{}/answer", task.id))
    );

    let revision = app
        .state
        .store
        .get_task(task.id)
        .await
        .unwrap()
        .unwrap()
        .block
        .unwrap()
        .question_revision;
    let csrf = csrf_of(&board);
    let answer = app
        .post_form(
            &format!("/ui/tasks/{}/answer", task.id),
            Some(&cookie),
            &form(
                &csrf,
                &[
                    ("revision", &revision.to_string()),
                    ("answer", "Stable"),
                    ("note", "today"),
                    ("back", "/ui/needs"),
                ],
            ),
        )
        .await;
    assert_eq!(answer.status, StatusCode::SEE_OTHER, "{}", answer.body);
    assert_eq!(
        app.state
            .store
            .get_task(task.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        TaskStatus::Claimed
    );
}

#[tokio::test]
async fn hostile_block_text_is_escaped() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let task = app.task(&infra, "Hostile", None).await;
    app.claim(&infra, task.id).await;
    let evil = "<script>alert(1)</script><img src=x onerror=alert(2)>";
    block(
        &app,
        &infra,
        task.id,
        evil,
        WaitingOn::External(evil.into()),
        evil,
    )
    .await;
    for path in ["/ui/board".to_string(), format!("/ui/tasks/{}", task.id)] {
        let page = app.get(&path, Some(&cookie)).await;
        assert!(!page.body.contains("<script>alert"), "{path}");
        assert!(!page.body.contains("<img src=x"), "{path}");
    }
    let board = app.get("/ui/board", Some(&cookie)).await;
    assert_eq!(select_texts(&board, ".card-blocked-reason"), [evil]);
    let page = app
        .get(&format!("/ui/tasks/{}", task.id), Some(&cookie))
        .await;
    let panel = select_texts(&page, "#blocked");
    assert!(
        panel[0].contains("<script>alert(1)</script>"),
        "shown as text"
    );
}
