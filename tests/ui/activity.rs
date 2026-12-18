//! Activity (Inbox and History merged): its tabs, scope, redirects from the old URLs, finished tasks and acknowledging done tasks from them and from the board.

use super::*;

fn hidden_values(page: &Page, css: &str) -> Vec<String> {
    let sel = Selector::parse(css).unwrap();
    page.html()
        .select(&sel)
        .map(|e| e.value().attr("value").unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn history_lists_done_and_cancelled_tasks_in_one_paged_order() {
    let app = app().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let mut last = None;
    let mut cancelled_id = None;
    for i in 0..=50 {
        let t = app.task(&infra, &format!("t{i}"), None).await;
        if i == 50 {
            app.state.tasks.cancel(Caller::Human, t.id).await.unwrap();
            cancelled_id = Some(t.id);
        } else {
            app.complete(&infra, t.id).await;
        }
        app.clock.advance(time::Duration::minutes(1));
        last = Some(t);
    }
    // A subtask finishing last: History includes subtasks.
    let parent = last.unwrap();
    let child = app.task(&infra, "child", Some(parent.id)).await;
    app.complete(&infra, child.id).await;
    let cookie = app.login().await;

    let p1 = app.get("/ui/activity?view=finished", Some(&cookie)).await;
    assert_eq!(p1.status, StatusCode::OK);
    let titles = select_texts(&p1, ".history-row .title");
    assert_eq!(titles.len(), 50);
    assert_eq!(titles[0], "child");
    assert_eq!(titles[1], "t50");
    let mut outcomes = vec!["done".to_string(); 50];
    outcomes[1] = "cancelled".to_string();
    assert_eq!(
        select_texts(&p1, ".history-row .finished-outcome"),
        outcomes
    );
    let next = href_of(&p1, "a[rel=next]");
    let p2 = app.get(&next, Some(&cookie)).await;
    assert_eq!(p2.status, StatusCode::OK);
    assert_eq!(select_texts(&p2, ".history-row .title"), ["t1", "t0"]);
    assert!(select_texts(&p2, "a[rel=next]").is_empty());

    // A cancelled row is a valid cursor into the same order as done rows.
    let after_cancelled = app
        .get(
            &format!("/ui/activity?view=finished&after={}", cancelled_id.unwrap()),
            Some(&cookie),
        )
        .await;
    assert_eq!(after_cancelled.status, StatusCode::OK);
    assert_eq!(
        select_texts(&after_cancelled, ".history-row .title")[0],
        "t49"
    );

    let bad = app
        .get("/ui/activity?view=finished&after=nope", Some(&cookie))
        .await;
    assert_eq!(bad.status, StatusCode::NOT_FOUND);
    let unknown = app
        .get(
            &format!("/ui/activity?view=finished&after={}", TaskId::new()),
            Some(&cookie),
        )
        .await;
    assert_eq!(unknown.status, StatusCode::NOT_FOUND);

    // A cursor at a task that exists but is not done is as unknown as a missing one.
    let open = app.task(&infra, "still open", None).await;
    let not_done = app
        .get(
            &format!("/ui/activity?view=finished&after={}", open.id),
            Some(&cookie),
        )
        .await;
    assert_eq!(not_done.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn history_shows_ack_state() {
    let app = app().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let old = app.task(&infra, "old", None).await;
    app.complete(&infra, old.id).await;
    app.clock.advance(time::Duration::days(8));
    let acked = app.task(&infra, "acked", None).await;
    app.complete(&infra, acked.id).await;
    app.state.tasks.ack_done(&[acked.id]).await.unwrap();
    app.clock.advance(time::Duration::minutes(1));
    let recent = app.task(&infra, "recent", None).await;
    app.complete(&infra, recent.id).await;
    let cookie = app.login().await;
    let page = app.get("/ui/activity?view=finished", Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, ".history-row .title"),
        ["recent", "acked", "old"]
    );
    assert_eq!(
        select_texts(&page, ".history-row .ack-state"),
        ["unseen", "acked", "auto-acked"]
    );
    assert!(!page.text().contains("7 days"));
}

#[tokio::test]
async fn history_filters_by_project_and_title() {
    let app = app().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let web = app.agent("github.com/acme/web", "mac", "codex").await;
    for (who, title) in [
        (&infra, "infra work"),
        (&web, "fix the flaky test"),
        (&web, "100% sure_thing"),
    ] {
        let t = app.task(who, title, None).await;
        app.complete(who, t.id).await;
        app.clock.advance(time::Duration::minutes(1));
    }
    let cookie = app.login().await;
    let titles = |p: &Page| select_texts(p, ".history-row .title");
    let by_key = app
        .get(
            &format!("/ui/activity?view=finished&project={INFRA}"),
            Some(&cookie),
        )
        .await;
    assert_eq!(titles(&by_key), ["infra work"]);
    let by_id = app
        .get(
            &format!(
                "/ui/activity?view=finished&project={}",
                infra.agent.project_id.unwrap()
            ),
            Some(&cookie),
        )
        .await;
    assert_eq!(titles(&by_id), ["infra work"]);
    let by_title = app
        .get("/ui/activity?view=finished&q=FLAKY", Some(&cookie))
        .await;
    assert_eq!(titles(&by_title), ["fix the flaky test"]);
    let literal = app
        .get("/ui/activity?view=finished&q=%25+sure_", Some(&cookie))
        .await;
    assert_eq!(titles(&literal), ["100% sure_thing"]);
    let blank = app
        .get("/ui/activity?view=finished&q=+", Some(&cookie))
        .await;
    assert_eq!(titles(&blank).len(), 3);
    let missing = app
        .get("/ui/activity?view=finished&project=nope", Some(&cookie))
        .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn history_next_link_keeps_filters() {
    let app = app().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    for i in 0..51 {
        let t = app.task(&infra, &format!("a&b {i}"), None).await;
        app.complete(&infra, t.id).await;
        app.clock.advance(time::Duration::minutes(1));
    }
    let cookie = app.login().await;
    let pid = infra.agent.project_id.unwrap();
    let page = app
        .get(
            &format!("/ui/activity?view=finished&project={pid}&q=a%26b"),
            Some(&cookie),
        )
        .await;
    let next = href_of(&page, "a[rel=next]");
    assert!(next.starts_with("/ui/activity?view=finished&"), "{next}");
    assert!(next.contains(&format!("project={pid}")), "{next}");
    assert!(next.contains("q=a%26b"), "{next}");
    assert!(next.contains("after="), "{next}");
    let p2 = app.get(&next, Some(&cookie)).await;
    assert_eq!(select_texts(&p2, ".history-row .title"), ["a&b 0"]);
}

#[tokio::test]
async fn ack_these_clears_the_auto_acked_count() {
    let app = app().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    for title in ["old one", "old two"] {
        let t = app.task(&infra, title, None).await;
        app.complete(&infra, t.id).await;
    }
    let cancelled = app.task(&infra, "cancelled", None).await;
    app.state
        .tasks
        .cancel(Caller::Human, cancelled.id)
        .await
        .unwrap();
    app.clock.advance(time::Duration::days(8));
    let recent = app.task(&infra, "recent", None).await;
    app.complete(&infra, recent.id).await;
    let cookie = app.login().await;

    let all = app.get("/ui/activity?view=finished", Some(&cookie)).await;
    assert!(select_texts(&all, "form.ack-these").is_empty());

    let page = app
        .get("/ui/activity?view=finished&unseen=auto", Some(&cookie))
        .await;
    assert_eq!(select_texts(&page, ".history-row .title").len(), 2);
    assert_eq!(select_texts(&page, "form.ack-these button"), ["Ack these"]);
    let ids = hidden_values(&page, "form.ack-these input[name=id]");
    assert_eq!(ids.len(), 2);
    let back = hidden_values(&page, "form.ack-these input[name=back]");
    assert_eq!(back, ["/ui/activity?view=finished&unseen=auto"]);
    let csrf = csrf_of(&page);
    let mut fields = vec![("csrf", csrf.as_str()), ("back", back[0].as_str())];
    fields.extend(ids.iter().map(|i| ("id", i.as_str())));
    let post = app
        .post_form(
            "/ui/done/ack",
            Some(&cookie),
            &serde_urlencoded::to_string(&fields).unwrap(),
        )
        .await;
    assert_eq!(post.status, StatusCode::SEE_OTHER);
    assert_eq!(
        post.location.as_deref(),
        Some("/ui/activity?view=finished&unseen=auto")
    );

    let board = app.get("/ui/board", Some(&cookie)).await;
    assert!(select_texts(&board, ".auto-acked").is_empty());
    assert_eq!(
        select_texts(&board, ".column[data-status=done] .card-title"),
        ["recent"]
    );
    let after = app
        .get("/ui/activity?view=finished&unseen=auto", Some(&cookie))
        .await;
    assert!(select_texts(&after, ".history-row").is_empty());
    assert!(select_texts(&after, "form.ack-these").is_empty());
}

#[tokio::test]
async fn auto_acked_count_skips_subtasks_like_the_done_column() {
    let app = app().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let old = app.task(&infra, "old top", None).await;
    app.complete(&infra, old.id).await;
    let open = app.task(&infra, "open parent", None).await;
    let child = app.task(&infra, "old child", Some(open.id)).await;
    app.complete(&infra, child.id).await;
    app.clock.advance(time::Duration::days(8));
    let cookie = app.login().await;

    let board = app.get("/ui/board", Some(&cookie)).await;
    assert_eq!(
        select_texts(&board, ".auto-acked"),
        ["1 auto-acked, unseen →"]
    );
    let page = app
        .get("/ui/activity?view=finished&unseen=auto", Some(&cookie))
        .await;
    assert_eq!(select_texts(&page, ".history-row .title"), ["old top"]);
}

#[tokio::test]
async fn board_finished_links_keep_an_explicit_all_projects() {
    let app = app().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let web = app.agent("github.com/acme/web", "mac", "codex").await;
    for (who, title) in [(&infra, "infra old"), (&web, "web old")] {
        let t = app.task(who, title, None).await;
        app.complete(who, t.id).await;
    }
    app.clock.advance(time::Duration::days(8));
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let pid = infra.agent.project_id.unwrap();
    let (_, cookies) = super::nav::post_cookies(
        &app,
        "/ui/scope",
        &cookie,
        &form(&csrf, &[("project", &pid.to_string())]),
        "http://localhost/ui/board",
    )
    .await;
    let scoped = format!("{cookie}; {}", super::nav::scope_pair(&cookies));
    let hrefs = |page: &Page, css: &str| -> Vec<String> {
        page.html()
            .select(&Selector::parse(css).unwrap())
            .filter_map(|a| a.value().attr("href").map(str::to_string))
            .collect()
    };
    // The Board opened with `?project=` (All) while a project is remembered: Finished tasks
    // and the auto-acked count keep the explicit All, so Activity shows every project.
    let board = app.get("/ui/board?project=", Some(&scoped)).await;
    assert_eq!(
        hrefs(&board, "a.history-link"),
        ["/ui/activity?view=finished&project="]
    );
    assert_eq!(
        hrefs(&board, ".auto-acked a"),
        ["/ui/activity?view=finished&unseen=auto&project="]
    );
    let page = app
        .get(
            "/ui/activity?view=finished&unseen=auto&project=",
            Some(&scoped),
        )
        .await;
    let mut titles = select_texts(&page, ".history-row .title");
    titles.sort();
    assert_eq!(titles, ["infra old", "web old"]);
    // The remembered scope alone: the links name that project.
    let remembered = app.get("/ui/board", Some(&scoped)).await;
    assert_eq!(
        hrefs(&remembered, "a.history-link"),
        [format!("/ui/activity?view=finished&project={pid}")]
    );
    assert_eq!(
        hrefs(&remembered, ".auto-acked a"),
        [format!(
            "/ui/activity?view=finished&unseen=auto&project={pid}"
        )]
    );
    // No scope at all: no `project=`.
    let plain = app.get("/ui/board", Some(&cookie)).await;
    assert_eq!(
        hrefs(&plain, "a.history-link"),
        ["/ui/activity?view=finished"]
    );
}

#[tokio::test]
async fn auto_unseen_honours_the_project_filter() {
    let app = app().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let web = app.agent("github.com/acme/web", "mac", "codex").await;
    for (who, title) in [(&infra, "infra old"), (&web, "web old")] {
        let t = app.task(who, title, None).await;
        app.complete(who, t.id).await;
    }
    app.clock.advance(time::Duration::days(8));
    let cookie = app.login().await;
    let pid = infra.agent.project_id.unwrap();
    let page = app
        .get(
            &format!("/ui/activity?view=finished&unseen=auto&project={pid}"),
            Some(&cookie),
        )
        .await;
    assert_eq!(select_texts(&page, ".history-row .title"), ["infra old"]);
    let back = hidden_values(&page, "form.ack-these input[name=back]");
    assert_eq!(
        back,
        [format!(
            "/ui/activity?view=finished&unseen=auto&project={pid}"
        )]
    );
}

#[tokio::test]
async fn activity_is_in_the_nav_and_requires_login() {
    let app = app().await;
    let signed_out = app.get("/ui/activity?view=finished", None).await;
    assert!(
        signed_out
            .location
            .as_deref()
            .unwrap()
            .starts_with("/ui/login")
    );
    let cookie = app.login().await;
    let board = app.get("/ui/board", Some(&cookie)).await;
    assert!(select_texts(&board, "nav.tabs a").contains(&"Activity".to_string()));
    assert!(!select_texts(&board, "nav.tabs a").contains(&"History".to_string()));
    let history = app.get("/ui/activity?view=finished", Some(&cookie)).await;
    assert_eq!(
        select_texts(&history, "nav.tabs a[aria-current=page]"),
        ["Activity"]
    );
    assert_eq!(
        select_texts(
            &history,
            "nav[aria-label='Activity views'] a[aria-current=page]"
        ),
        ["Finished tasks"]
    );
}

#[tokio::test]
async fn bulk_ack_forms_link_each_id_to_its_card_for_the_filter() {
    let app = app().await;
    let (_, cookie, _) = board_with_done(&app, &["a", "b"]).await;
    let board = app.get("/ui/board", Some(&cookie)).await;
    assert_eq!(
        select_texts(
            &board,
            ".column[data-status=done] form.ack-all[data-bulk-ack]"
        )
        .len(),
        1
    );
    let ids = hidden_values(&board, "form.ack-all input[name=id]");
    let linked = hidden_values(&board, "form.ack-all input[name=id][data-ack-for]");
    assert_eq!(ids.len(), 2);
    assert_eq!(ids, linked);
    for id in &ids {
        assert_eq!(
            hidden_values(
                &board,
                &format!("form.ack-all input[data-ack-for=\"{id}\"]")
            )
            .len(),
            1
        );
        assert_eq!(select_texts(&board, &format!("article#task-{id}")).len(), 1);
    }
}

#[tokio::test]
async fn history_bulk_ack_links_each_id_to_its_row() {
    let app = app().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let t = app.task(&infra, "old", None).await;
    app.complete(&infra, t.id).await;
    app.clock.advance(time::Duration::days(8));
    let recent = app.task(&infra, "recent", None).await;
    app.complete(&infra, recent.id).await;
    let cookie = app.login().await;
    let page = app
        .get("/ui/activity?view=finished&unseen=auto", Some(&cookie))
        .await;
    let ids = hidden_values(&page, "form.ack-these[data-bulk-ack] input[name=id]");
    assert!(!ids.is_empty());
    assert_eq!(
        ids,
        hidden_values(&page, "form.ack-these input[name=id][data-ack-for]")
    );
    for id in &ids {
        assert_eq!(select_texts(&page, &format!("li#task-{id}")).len(), 1);
    }
}

#[tokio::test]
async fn per_card_ack_forms_link_to_their_card_for_the_filter() {
    let app = app().await;
    let (_, cookie, _) = board_with_done(&app, &["a", "b"]).await;
    let board = app.get("/ui/board", Some(&cookie)).await;
    let ids = hidden_values(&board, "form.ack-all input[name=id]");
    assert_eq!(ids.len(), 2);
    assert_eq!(select_texts(&board, "form.ack[data-ack-for]").len(), 2);
    for id in &ids {
        assert_eq!(
            select_texts(&board, &format!("form.ack[data-ack-for=\"{id}\"]")).len(),
            1
        );
        assert_eq!(select_texts(&board, &format!("article#task-{id}")).len(), 1);
    }
}

#[test]
fn app_js_hides_per_card_ack_with_its_card_and_reapplies_on_swap() {
    let js = include_str!("../../static/app.js");
    assert!(js.contains("form.ack[data-ack-for]"));
    assert!(js.contains("form.hidden = "));
    assert!(js.contains("htmx:afterSwap"));
    assert!(js.contains("htmx:oobAfterSwap"));
}

#[test]
fn app_js_filters_bulk_ack_ids() {
    let js = include_str!("../../static/app.js");
    assert!(js.contains("form[data-bulk-ack]"));
    assert!(js.contains("input[data-ack-for]"));
    assert!(js.contains("addEventListener(\"submit\""));
    assert!(js.contains("updateBulkAck("));
}

/// `done.auto_ack_days` per project: each done task ages out by its own project's setting,
/// on History and the board's Done column; 0 keeps it unseen.
#[tokio::test]
async fn auto_ack_follows_each_projects_setting() {
    use axle::settings::SettingScope;
    let app = app().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let web = app.agent("github.com/acme/web", "mac", "codex").await;
    let t = app.task(&infra, "infra work", None).await;
    app.complete(&infra, t.id).await;
    let t = app.task(&web, "web work", None).await;
    app.complete(&web, t.id).await;
    let set = |scope: SettingScope, days: i64| {
        let state = app.state.clone();
        async move {
            axle::service::settings::set(
                &*state.store,
                state.clock.now(),
                scope,
                "done.auto_ack_days",
                &serde_json::json!(days),
            )
            .await
            .unwrap();
        }
    };
    set(SettingScope::Project(web.agent.project_id.unwrap()), 2).await;
    app.clock.advance(time::Duration::days(3));
    let cookie = app.login().await;

    let page = app.get("/ui/activity?view=finished", Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, ".history-row .title"),
        ["web work", "infra work"]
    );
    assert_eq!(
        select_texts(&page, ".history-row .ack-state"),
        ["auto-acked", "unseen"]
    );
    let auto = app
        .get("/ui/activity?view=finished&unseen=auto", Some(&cookie))
        .await;
    assert_eq!(select_texts(&auto, ".history-row .title"), ["web work"]);
    let board = app.get("/ui/board", Some(&cookie)).await;
    let titles = select_texts(&board, ".card-title");
    assert!(titles.contains(&"infra work".to_string()), "{titles:?}");
    assert!(!titles.contains(&"web work".to_string()), "{titles:?}");

    // The owner's default turned off: infra's work stays unseen however old it is.
    set(SettingScope::User, 0).await;
    app.clock.advance(time::Duration::days(30));
    let cookie = app.login().await;
    let page = app.get("/ui/activity?view=finished", Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, ".history-row .ack-state"),
        ["auto-acked", "unseen"]
    );
}

// ---------------------------------------------------------------- Activity

async fn to_human(app: &App, from: &Resolved, subject: &str) -> axle::domain::Message {
    app.state
        .messages
        .send(
            &Actor::Agent(from.agent.id, from.session.id),
            NewMessage {
                to: Address::Human,
                subject: Some(subject.into()),
                body: "hello".into(),
                importance: Importance::Normal,
                reply_to: None,
            },
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn old_inbox_and_history_urls_redirect_with_their_query() {
    let app = app().await;
    let cookie = app.login().await;
    for (from, to) in [
        ("/ui/inbox", "/ui/activity"),
        ("/ui/inbox?view=all", "/ui/activity?view=all"),
        (
            "/ui/inbox?view=all&before=b1&m=m1",
            "/ui/activity?view=all&before=b1&m=m1",
        ),
        ("/ui/inbox?q=a%26b+c", "/ui/activity?q=a%26b+c"),
        ("/ui/history", "/ui/activity?view=finished"),
        (
            "/ui/history?project=p1&q=a%26b&unseen=auto&after=t1",
            "/ui/activity?view=finished&project=p1&q=a%26b&unseen=auto&after=t1",
        ),
        (
            "/ui/history?project=",
            "/ui/activity?view=finished&project=",
        ),
        // History never had a view: one in its URL does not override Finished tasks.
        ("/ui/history?view=all&q=x", "/ui/activity?view=finished&q=x"),
    ] {
        let page = app.get(from, Some(&cookie)).await;
        assert_eq!(page.status, StatusCode::PERMANENT_REDIRECT, "{from}");
        assert_eq!(page.location.as_deref(), Some(to), "{from}");
    }
    // The old inbox's own view name still reads as For you.
    let old = app.get("/ui/activity?view=inbox", Some(&cookie)).await;
    assert_eq!(old.status, StatusCode::OK);
    assert_eq!(
        select_texts(
            &old,
            "nav[aria-label='Activity views'] a[aria-current=page]"
        ),
        ["For you"]
    );
}

#[tokio::test]
async fn activity_tabs_filters_and_empty_states() {
    let app = app().await;
    let cookie = app.login().await;
    let page = app.get("/ui/activity", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(select_texts(&page, "h1"), ["Activity"]);
    assert_eq!(
        select_texts(&page, "nav[aria-label='Activity views'] a"),
        ["For you", "All messages", "Finished tasks", "Events"]
    );
    assert_eq!(
        select_texts(&page, "nav.tabs a[aria-current=page]"),
        ["Activity"]
    );
    assert!(page.text().contains("Nothing for you."), "{}", page.text());
    // The filter bar is a plain GET form: it works without JavaScript.
    assert_eq!(page.attrs(".activity-bar form", "method"), ["get"]);
    assert_eq!(page.attrs(".activity-bar form", "action"), ["/ui/activity"]);

    let all = app.get("/ui/activity?view=all", Some(&cookie)).await;
    assert!(all.text().contains("No messages yet."));
    assert_eq!(
        all.attrs(".activity-bar input[name=view]", "value"),
        ["all"]
    );
    let finished = app.get("/ui/activity?view=finished", Some(&cookie)).await;
    assert!(finished.text().contains("No finished tasks yet."));
    let none = app
        .get("/ui/activity?view=finished&q=nothing", Some(&cookie))
        .await;
    assert!(none.text().contains("No finished tasks match."));
    let search = app.get("/ui/activity?q=nothing", Some(&cookie)).await;
    assert!(search.text().contains("No message matches."));
}

#[tokio::test]
async fn activity_follows_the_project_scope() {
    let app = app().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let web = app.agent(WEB_APP, "mini", "codex").await;
    to_human(&app, &infra, "infra note").await;
    to_human(&app, &web, "web note").await;
    let a = app.task(&infra, "infra done", None).await;
    app.complete(&infra, a.id).await;
    let b = app.task(&web, "web done", None).await;
    app.complete(&web, b.id).await;
    let cookie = app.login().await;
    let pid = infra.agent.project_id.unwrap();

    let all = app.get("/ui/activity", Some(&cookie)).await;
    assert_eq!(select_texts(&all, ".msg-subject").len(), 2);
    assert!(select_texts(&all, "nav[aria-label='Activity views'] a")[0].contains("2 unread"));
    let mine = app
        .get(&format!("/ui/activity?project={pid}"), Some(&cookie))
        .await;
    assert_eq!(select_texts(&mine, ".msg-subject"), ["infra note"]);
    assert_eq!(
        select_texts(&mine, "[data-activity-scope]"),
        ["acme/platform-infra"]
    );
    // Its tabs and message links keep the scope.
    for h in mine.attrs("nav[aria-label='Activity views'] a", "href") {
        assert!(h.contains(&format!("project={pid}")), "{h}");
    }
    for h in mine.attrs(".msg-link", "href") {
        assert!(h.contains(&format!("project={pid}")), "{h}");
    }
    let feed = app
        .get(
            &format!("/ui/activity?view=all&project={pid}"),
            Some(&cookie),
        )
        .await;
    let subjects = select_texts(&feed, ".msg-subject");
    assert!(subjects.contains(&"infra note".to_string()), "{subjects:?}");
    assert!(!subjects.iter().any(|s| s.contains("web")), "{subjects:?}");
    let found = app
        .get(&format!("/ui/activity?q=note&project={pid}"), Some(&cookie))
        .await;
    assert_eq!(select_texts(&found, ".msg-subject"), ["infra note"]);
    let done = app
        .get(
            &format!("/ui/activity?view=finished&project={pid}"),
            Some(&cookie),
        )
        .await;
    assert_eq!(select_texts(&done, ".history-row .title"), ["infra done"]);
    // An explicit All projects shows both.
    let both = app
        .get("/ui/activity?view=finished&project=", Some(&cookie))
        .await;
    assert_eq!(select_texts(&both, ".history-row .title").len(), 2);
}

#[tokio::test]
async fn all_messages_page_by_cursor_and_lists_refresh_live() {
    let app = app().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let pid = infra.agent.project_id.unwrap();
    for i in 0..51 {
        to_human(&app, &infra, &format!("m{i}")).await;
        app.clock.advance(time::Duration::seconds(1));
    }
    let cookie = app.login().await;
    let p1 = app
        .get(
            &format!("/ui/activity?view=all&project={pid}"),
            Some(&cookie),
        )
        .await;
    assert_eq!(select_texts(&p1, ".msg-subject").len(), 50);
    let older = href_of(&p1, "a.older");
    assert!(
        older.starts_with("/ui/activity?view=all&project="),
        "{older}"
    );
    assert!(older.contains("before="), "{older}");
    let p2 = app.get(&older, Some(&cookie)).await;
    assert_eq!(select_texts(&p2, ".msg-subject"), ["m0"]);
    // Message lists re-fetch on `inbox`, finished tasks on `board`, each its own URL.
    assert!(p1.attrs("#activity-list", "hx-trigger")[0].contains("sse:inbox"));
    assert_eq!(
        p1.attrs("#activity-list", "hx-get"),
        [format!("/ui/activity?view=all&project={pid}")]
    );
    let done = app.get("/ui/activity?view=finished", Some(&cookie)).await;
    assert!(done.attrs("#activity-list", "hx-trigger")[0].contains("sse:board"));
    // Finished rows say who finished them.
    let t = app.task(&infra, "shipped", None).await;
    app.complete(&infra, t.id).await;
    let done = app.get("/ui/activity?view=finished", Some(&cookie)).await;
    assert!(
        select_texts(&done, ".history-row")[0].contains("by claude-code@mac"),
        "{}",
        done.body
    );
}

#[tokio::test]
async fn finished_rows_show_the_replacement_pr_not_the_superseded_one() {
    use super::needs::{claimed_with, pr_read};
    let app = app().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    // #40 was closed unmerged and replaced by #41, which merged. The stack order puts the
    // closed #40 last although it was linked first.
    let task = claimed_with(&app, &a, "Replaced PR", 40).await;
    app.state
        .delivery
        .link_pr(
            Caller::Agent(&a),
            task.id,
            "https://github.com/acme/web-app/pull/41",
        )
        .await
        .unwrap();
    app.complete(&a, task.id).await;
    app.state
        .store
        .update_pr_snapshot(
            &axle::store::PrSnapshot {
                repo: "acme/web-app".into(),
                number: 40,
                state: axle::domain::PrState::Closed,
                title: "PR 40".into(),
                head_ref: "feat/old".into(),
                head_sha: "40aa".into(),
                base_ref: "main".into(),
                default_branch: Some("main".into()),
                merged_at: None,
                merge_commit_sha: None,
                mergeable: None,
                opened_at: None,
            },
            axle::clock::Clock::now(&*app.clock),
        )
        .await
        .unwrap();
    pr_read(&app, 41, "feat/new", "main", Some(1)).await;
    let cookie = app.login().await;
    let want = ["PR #41 merged"];
    let finished = app.get("/ui/activity?view=finished", Some(&cookie)).await;
    assert_eq!(select_texts(&finished, ".history-row [data-chip=pr]"), want);
    // Home's Recent reads the same rows.
    let home = app.get("/ui/", Some(&cookie)).await;
    assert_eq!(
        select_texts(&home, ".recent-row [data-chip=pr]"),
        want,
        "{}",
        home.body
    );
}

#[tokio::test]
async fn archiving_a_message_keeps_the_activity_scope() {
    let app = app().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let web = app.agent(WEB_APP, "mini", "codex").await;
    let one = to_human(&app, &infra, "infra note").await;
    let two = to_human(&app, &web, "web note").await;
    let three = to_human(&app, &infra, "another").await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let pid = infra.agent.project_id.unwrap();
    // A remembered scope (infra), and Activity opened with an explicit All projects.
    let (_, cookies) = super::nav::post_cookies(
        &app,
        "/ui/scope",
        &cookie,
        &form(&csrf, &[("project", &pid.to_string())]),
        "http://localhost/ui/activity",
    )
    .await;
    let scoped = format!("{cookie}; {}", super::nav::scope_pair(&cookies));
    let archive_scope =
        |page: &Page| hidden_values(page, "form[action$='/archive'] input[name=project]");
    let all = app
        .get(
            &format!("/ui/activity?project=&m={}", two.id),
            Some(&scoped),
        )
        .await;
    assert_eq!(archive_scope(&all), [""]);
    let done = app
        .post_form(
            &format!("/ui/inbox/{}/archive", two.id),
            Some(&scoped),
            &form(&csrf, &[("project", "")]),
        )
        .await;
    assert_eq!(done.status, StatusCode::SEE_OTHER);
    assert_eq!(done.location.as_deref(), Some("/ui/activity?project="));
    // A project scope comes back as that project.
    let mine = app
        .get(
            &format!("/ui/activity?project={pid}&m={}", one.id),
            Some(&scoped),
        )
        .await;
    assert_eq!(archive_scope(&mine), [pid.to_string()]);
    let done = app
        .post_form(
            &format!("/ui/inbox/{}/archive", one.id),
            Some(&scoped),
            &form(&csrf, &[("project", &pid.to_string())]),
        )
        .await;
    assert_eq!(
        done.location.as_deref(),
        Some(format!("/ui/activity?project={pid}").as_str())
    );
    // Without a scope field, or with one that is not a project label, it is plain Activity.
    for fields in [vec![], vec![("project", "//evil.example/x?y")]] {
        let done = app
            .post_form(
                &format!("/ui/inbox/{}/archive", three.id),
                Some(&scoped),
                &form(&csrf, &fields),
            )
            .await;
        assert_eq!(done.location.as_deref(), Some("/ui/activity"));
    }
}

#[tokio::test]
async fn sending_from_activity_keeps_the_activity_scope() {
    let app = app().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let web = app.agent(WEB_APP, "mini", "codex").await;
    let note = to_human(&app, &web, "web note").await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let pid = infra.agent.project_id.unwrap();
    let web_pid = web.agent.project_id.unwrap();
    // A remembered scope (infra) that the Activity URL overrides.
    let (_, cookies) = super::nav::post_cookies(
        &app,
        "/ui/scope",
        &cookie,
        &form(&csrf, &[("project", &pid.to_string())]),
        "http://localhost/ui/activity",
    )
    .await;
    let scoped = format!("{cookie}; {}", super::nav::scope_pair(&cookies));
    for scope in [String::new(), web_pid.to_string()] {
        let page = app
            .get(
                &format!("/ui/activity?project={scope}&m={}", note.id),
                Some(&scoped),
            )
            .await;
        // Both send forms carry the scope.
        assert_eq!(
            hidden_values(&page, "form.reply input[name=project]"),
            [scope.as_str()]
        );
        assert_eq!(
            hidden_values(&page, "details.compose form input[name=project]"),
            [scope.as_str()]
        );
        let q = serde_urlencoded::to_string([("project", scope.as_str())]).unwrap();
        // A reply returns to the message in that scope.
        let reply = app
            .post_form(
                "/ui/messages",
                Some(&scoped),
                &form(
                    &csrf,
                    &[
                        ("to", &format!("agent:{}", web.agent.id)),
                        ("reply_to", &note.id.to_string()),
                        ("body", "ok"),
                        ("project", &scope),
                    ],
                ),
            )
            .await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
        assert_eq!(
            reply.location,
            Some(format!("/ui/activity?m={}&{q}", note.id))
        );
        // A new message opens in All messages in that scope.
        let sent = app
            .post_form(
                "/ui/messages",
                Some(&scoped),
                &form(
                    &csrf,
                    &[
                        ("to", &format!("project:{web_pid}")),
                        ("body", "hello"),
                        ("project", &scope),
                    ],
                ),
            )
            .await;
        let at = sent.location.unwrap();
        assert!(
            at.starts_with("/ui/activity?view=all&m=") && at.ends_with(&format!("&{q}")),
            "{at}"
        );
    }
    // No scope field, or a bad one: the redirects stay as they were.
    for fields in [vec![], vec![("project", "//evil.example/x?y")]] {
        let mut f = vec![
            ("to", format!("agent:{}", web.agent.id)),
            ("reply_to", note.id.to_string()),
            ("body", "ok".to_string()),
        ];
        f.extend(fields.iter().map(|(k, v)| (*k, v.to_string())));
        let f: Vec<(&str, &str)> = f.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let reply = app
            .post_form("/ui/messages", Some(&scoped), &form(&csrf, &f))
            .await;
        assert_eq!(reply.location, Some(format!("/ui/activity?m={}", note.id)));
    }
}

#[tokio::test]
async fn the_unread_count_stays_live_after_an_archive() {
    let app = app().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let m = to_human(&app, &infra, "one").await;
    let two = to_human(&app, &infra, "two").await;
    let cookie = app.login().await;
    let page = app.get("/ui/activity", Some(&cookie)).await;
    assert_eq!(select_texts(&page, "#activity-unread"), ["· 2 unread"]);
    let csrf = csrf_of(&page);
    // Archived (here, or in another tab): the counters the page re-fetches on the pushed
    // pulse carry the new count.
    let archived = app
        .post_form(
            &format!("/ui/inbox/{}/archive", m.id),
            Some(&cookie),
            &form(&csrf, &[]),
        )
        .await;
    assert_eq!(archived.status, StatusCode::SEE_OTHER);
    let c = counters_from(&app, &cookie, "/ui/activity").await;
    assert_eq!(oob(&c, "activity-unread").as_deref(), Some("· 1 unread"));
    // At 0 the note is empty and hidden, not "0 unread".
    app.post_form(
        &format!("/ui/inbox/{}/archive", two.id),
        Some(&cookie),
        &form(&csrf, &[]),
    )
    .await;
    let c = counters_from(&app, &cookie, "/ui/activity").await;
    assert_eq!(oob(&c, "activity-unread").as_deref(), Some(""));
    assert_eq!(c.attrs("#activity-unread", "hidden").len(), 1);
    let page = app.get("/ui/activity", Some(&cookie)).await;
    assert_eq!(
        page.attrs("#activity-unread[data-empty]", "hidden").len(),
        1
    );
}
