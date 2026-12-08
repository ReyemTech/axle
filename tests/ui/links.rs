//! Related links and moving a task under a parent.

use super::*;

// ---------------------------------------------------------------- related links

#[tokio::test]
async fn task_page_lists_related_tasks_and_the_human_links_them() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let original = app.task(&infra, "Original work", None).await;
    let again = app.task(&infra, "Same work again", None).await;
    let later = app.task(&infra, "Later work", None).await;
    let csrf = csrf_for(&app, &cookie).await;
    let path = format!("/ui/tasks/{}", original.id);

    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(select_texts(&page, "[aria-label=Related] .count"), ["0"]);

    // Without the CSRF token nothing is linked.
    let page = app
        .post_form(
            &format!("{path}/related"),
            Some(&cookie),
            &format!("task={}&kind=relates", later.id),
        )
        .await;
    assert_eq!(page.status, StatusCode::FORBIDDEN);
    assert!(
        app.state
            .tasks
            .related(original.id)
            .await
            .unwrap()
            .is_empty()
    );

    // A pasted link works as well as an id.
    let page = app
        .post_form(
            &format!("/ui/tasks/{}/related", later.id),
            Some(&cookie),
            &form(
                &csrf,
                &[
                    ("task", &format!("http://axle.local{path}")),
                    ("kind", "follow-up"),
                ],
            ),
        )
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    app.clock.advance(time::Duration::seconds(1));
    let page = app
        .post_form(
            &format!("/ui/tasks/{}/related", again.id),
            Some(&cookie),
            &form(
                &csrf,
                &[("task", &original.id.to_string()), ("kind", "duplicate")],
            ),
        )
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    let again_now = app.state.store.get_task(again.id).await.unwrap().unwrap();
    assert_eq!(again_now.status, TaskStatus::Cancelled);

    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, ".related .related-kind"),
        ["follow-up", "duplicated by"]
    );
    let titles = select_texts(&page, ".related .child-title");
    assert!(titles[0].ends_with("Later work"), "{titles:?}");
    assert!(titles[1].ends_with("Same work again"), "{titles:?}");
    assert_eq!(
        select_texts(&page, ".related .child-state"),
        ["open", "cancelled"]
    );
    let other = app
        .get(&format!("/ui/tasks/{}", later.id), Some(&cookie))
        .await;
    assert_eq!(
        select_texts(&other, ".related .related-kind"),
        ["follow-up of"]
    );

    // Bad input is refused.
    for (task, kind) in [
        (original.id.to_string(), "relates".to_string()),
        ("not-a-task".into(), "relates".into()),
        (later.id.to_string(), "depends-on".into()),
    ] {
        let page = app
            .post_form(
                &format!("{path}/related"),
                Some(&cookie),
                &form(&csrf, &[("task", &task), ("kind", &kind)]),
            )
            .await;
        assert_eq!(
            page.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{task} {kind}"
        );
    }

    // Unlink from the target's side removes it from both.
    let page = app
        .post_form(
            &format!("{path}/related/{}/remove", later.id),
            Some(&cookie),
            &form(&csrf, &[]),
        )
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, ".related .related-kind"),
        ["duplicated by"]
    );
    assert!(app.state.tasks.related(later.id).await.unwrap().is_empty());
}

#[tokio::test]
async fn human_moves_a_task_under_a_parent() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let parent = app.task(&infra, "Parent", None).await;
    let loose = app.task(&infra, "Loose", None).await;
    let csrf = csrf_for(&app, &cookie).await;
    let path = format!("/ui/tasks/{}", loose.id);
    let page = app.get(&path, Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, "form[action$='/parent'] button"),
        ["Make it a subtask"]
    );

    let page = app
        .post_form(
            &format!("{path}/parent"),
            Some(&cookie),
            &format!("parent={}", parent.id),
        )
        .await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "CSRF is required");
    let page = app
        .post_form(
            &format!("{path}/parent"),
            Some(&cookie),
            &form(&csrf, &[("parent", &format!("/ui/tasks/{}", parent.id))]),
        )
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    let page = app.get(&path, Some(&cookie)).await;
    assert!(select_texts(&page, ".crumb")[0].contains("Parent"));
    assert!(select_texts(&page, "form[action$='/parent']").is_empty());
    assert!(
        select_texts(&page, ".event-kind")
            .iter()
            .any(|k| k == "moved under")
    );
    let page = app
        .get(&format!("/ui/tasks/{}", parent.id), Some(&cookie))
        .await;
    assert!(select_texts(&page, "[aria-label=Subtasks] .child-title")[0].ends_with("Loose"));

    // A second move is refused as a conflict.
    let other = app.task(&infra, "Other", None).await;
    let page = app
        .post_form(
            &format!("{path}/parent"),
            Some(&cookie),
            &form(&csrf, &[("parent", &other.id.to_string())]),
        )
        .await;
    assert_eq!(page.status, StatusCode::CONFLICT, "{}", page.body);
}

#[tokio::test]
async fn parent_above_a_running_task_shows_both_subtasks() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let x = app.task(&infra, "Build the api", None).await;
    app.claim(&infra, x.id).await;
    // Progress of its own, then a subtask: it goes beside the running task.
    app.clock.advance(time::Duration::seconds(1));
    app.state
        .messages
        .send(
            &Actor::Agent(infra.agent.id, infra.session.id),
            NewMessage {
                to: Address::Task(x.id),
                subject: None,
                body: "Endpoints half done.".into(),
                importance: Importance::Normal,
                reply_to: None,
            },
        )
        .await
        .unwrap();
    let child = app.task(&infra, "Write the docs", Some(x.id)).await;
    let p = child.parent_id.expect("a subtask");
    assert_ne!(p, x.id);

    // The board: the new parent, held by the same session, is a claimed card whose stations
    // are both subtasks; like any running subtask, the moved task is not a card of its own.
    let board = app.get("/ui/board", Some(&cookie)).await;
    assert_eq!(
        select_texts(&board, ".column[data-status=claimed] .card-title"),
        ["Build the api"]
    );
    assert_eq!(
        select_texts(
            &board,
            ".column[data-status=claimed] .card .stations .station"
        ),
        ["claimed", "open"]
    );
    assert!(select_texts(&board, ".column[data-status=open] .card").is_empty());

    // The new parent's page lists both subtasks.
    let children = app
        .get(&format!("/ui/tasks/{p}/children"), Some(&cookie))
        .await;
    let rows = select_texts(&children, ".child");
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(
        rows.iter()
            .any(|r| r.contains("Build the api") && r.contains("claimed"))
    );
    assert!(
        rows.iter()
            .any(|r| r.contains("Write the docs") && r.contains("open"))
    );

    // The running task's page shows its new parent and the move in its history.
    let page = app.get(&format!("/ui/tasks/{}", x.id), Some(&cookie)).await;
    assert!(
        select_texts(&page, ".crumb")[0].contains("Subtask of Build the api"),
        "{:?}",
        select_texts(&page, ".crumb")
    );
    assert!(
        select_texts(&page, ".event-kind")
            .iter()
            .any(|k| k == "moved under new parent"),
        "{:?}",
        select_texts(&page, ".event-kind")
    );
}
