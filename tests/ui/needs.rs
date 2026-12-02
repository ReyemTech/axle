//! The "Needs you" strip: Axle's own notes to a task's agent stay out of it, and a PR that
//! has conflicted with its base for `needs_you.conflict_after_hours` gets a card.

use super::*;
use axle::clock::Clock;
use axle::domain::{Message, MessageId, MessageKind, TaskEvent, TaskEventKind};
use axle::settings::SettingScope;

/// A claimed, human-created task in `by`'s project with GitHub PR #12 linked.
async fn claimed_with_pr(app: &App, by: &Resolved, title: &str) -> Task {
    let task = app
        .state
        .tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: by.agent.project_id.unwrap(),
                title: title.into(),
                body: "b".into(),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    app.claim(by, task.id).await;
    app.state
        .delivery
        .link_pr(
            Caller::Agent(by),
            task.id,
            "https://github.com/acme/web-app/pull/12",
        )
        .await
        .unwrap();
    task
}

/// What the GitHub source records when PR #12 starts or stops conflicting with `main`.
async fn conflict(app: &App, task: &Task, conflicting: bool) {
    app.state
        .store
        .append_task_event(&TaskEvent {
            id: uuid::Uuid::now_v7(),
            task_id: task.id,
            at: app.clock.now(),
            actor: Actor::Human,
            kind: TaskEventKind::PrConflict,
            note: None,
            payload: Some(serde_json::json!({
                "conflicting": conflicting,
                "head_sha": "abc1234",
                "number": 12,
                "base": "main",
            })),
        })
        .await
        .unwrap();
}

/// A note like the ones the GitHub source writes into a task's thread for its agent.
async fn axle_note(app: &App, task: &Task, subject: &str) {
    let note = Message {
        id: MessageId::new(),
        project_id: Some(task.project_id),
        from: Actor::Human,
        to: Address::Task(task.id),
        subject: Some(subject.into()),
        body: "rebase onto it, then push".into(),
        importance: Importance::High,
        task_id: Some(task.id),
        reply_to: None,
        created_at: app.clock.now(),
        kind: MessageKind::System,
        options: Vec::new(),
    };
    app.state.store.insert_message(&note, None).await.unwrap();
}

async fn conflict_previews(app: &App, cookie: &str) -> Vec<String> {
    let board = app.get("/ui/board", Some(cookie)).await;
    select_texts(
        &board,
        "#needs-you .need-card[data-need=pr-conflict] .need-preview",
    )
}

#[tokio::test]
async fn axle_notes_to_the_agent_stay_out_but_agent_mail_shows() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    let t = claimed_with_pr(&app, &a, "Ship it").await;
    for subject in [
        "PR #12 conflicts with main",
        "CI failing on PR #12",
        "Back to claimed: new review findings on PR #12",
    ] {
        axle_note(&app, &t, subject).await;
    }
    assert_eq!(need_titles(&app, &cookie).await.0, Vec::<String>::new());
    // The notes are still in the thread.
    let page = app.get(&format!("/ui/tasks/{}", t.id), Some(&cookie)).await;
    assert!(page.text().contains("PR #12 conflicts with main"));

    app.state
        .messages
        .send(
            &Actor::Agent(a.agent.id, a.session.id),
            NewMessage {
                to: Address::Task(t.id),
                subject: Some("Which goes first?".into()),
                body: "PR #12 and #13 overlap".into(),
                importance: Importance::High,
                reply_to: None,
            },
        )
        .await
        .unwrap();
    urgent_to_human(&app, &a, "Need a token").await;
    question(&app, &a, "Rebase or wait?", &["Rebase", "Wait"]).await;
    assert_eq!(
        need_titles(&app, &cookie).await.0,
        vec!["Which goes first?", "Need a token", "Rebase or wait?"]
    );
}

#[tokio::test]
async fn a_long_conflict_shows_after_six_hours_until_it_clears() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    let t = claimed_with_pr(&app, &a, "Ship it").await;
    conflict(&app, &t, true).await;
    axle_note(&app, &t, "PR #12 conflicts with main").await;
    app.clock
        .advance(time::Duration::hours(5) + time::Duration::minutes(59));
    assert!(conflict_previews(&app, &cookie).await.is_empty());

    app.clock.advance(time::Duration::minutes(1));
    assert_eq!(
        conflict_previews(&app, &cookie).await,
        ["PR #12 has conflicted with main for 6h"]
    );
    let board = app.get("/ui/board", Some(&cookie)).await;
    assert_eq!(
        select_texts(
            &board,
            "#needs-you .need-card[data-need=pr-conflict] .need-what"
        ),
        ["PR conflict"]
    );
    assert_eq!(
        select_texts(
            &board,
            "#needs-you .need-card[data-need=pr-conflict] .card-title"
        ),
        ["Ship it"]
    );
    assert_eq!(
        href_of(
            &board,
            "#needs-you .need-card[data-need=pr-conflict] a.button-like"
        ),
        "https://github.com/acme/web-app/pull/12"
    );
    // The card, not the note to the agent (the quiet claimed task is also Stalled).
    assert!(select_texts(&board, "#needs-you .need-card[data-need=reply]").is_empty());

    app.clock.advance(time::Duration::hours(1));
    assert_eq!(
        conflict_previews(&app, &cookie).await,
        ["PR #12 has conflicted with main for 7h"]
    );
    conflict(&app, &t, false).await;
    assert!(conflict_previews(&app, &cookie).await.is_empty());
}

#[tokio::test]
async fn the_conflict_card_follows_the_project_setting() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    let project = a.agent.project_id.unwrap();
    let t = claimed_with_pr(&app, &a, "Ship it").await;
    conflict(&app, &t, true).await;
    app.clock.advance(time::Duration::hours(2));
    let set = |scope: SettingScope, hours: i64| {
        let state = app.state.clone();
        async move {
            axle::service::settings::set(
                &*state.store,
                state.clock.now(),
                scope,
                "needs_you.conflict_after_hours",
                &serde_json::json!(hours),
            )
            .await
            .unwrap();
        }
    };
    assert!(conflict_previews(&app, &cookie).await.is_empty());
    set(SettingScope::User, 1).await;
    assert_eq!(
        conflict_previews(&app, &cookie).await,
        ["PR #12 has conflicted with main for 2h"]
    );
    // The project's own value wins; 0 never shows the card.
    set(SettingScope::Project(project), 0).await;
    assert!(conflict_previews(&app, &cookie).await.is_empty());
    app.clock.advance(time::Duration::days(3));
    assert!(conflict_previews(&app, &cookie).await.is_empty());
}
