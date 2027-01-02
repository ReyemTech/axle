//! The board: columns, progress, leases, the done column and acknowledging done tasks, project
//! filters.

use super::*;
use axle::clock::Clock;

#[tokio::test]
async fn board_fragment_cache_uses_event_generation_and_session_csrf() {
    let app = app().await;
    let first_cookie = app.login().await;
    let second_cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let done = app.task(&infra, "cached done task", None).await;
    app.complete(&infra, done.id).await;

    let first = app.get("/ui/board/columns", Some(&first_cookie)).await;
    let second = app.get("/ui/board/columns", Some(&second_cookie)).await;
    assert_eq!(first.status, StatusCode::OK);
    assert_eq!(second.status, StatusCode::OK);
    assert!(first.body.contains("cached done task"));
    let csrf = |page: &Page| page.attrs("input[name=csrf]", "value");
    let first_tokens = csrf(&first);
    let second_tokens = csrf(&second);
    assert!(!first_tokens.is_empty());
    assert_eq!(first_tokens.len(), second_tokens.len());
    assert_ne!(first_tokens[0], second_tokens[0]);
    assert!(!first.body.contains("__AXL_BOARD_CSRF_PLACEHOLDER__"));

    // A committed task event changes the generation and forces a fresh shared rendering.
    app.task(&infra, "visible after event", None).await;
    let refreshed = app.get("/ui/board/columns", Some(&first_cookie)).await;
    assert!(refreshed.body.contains("visible after event"));
}

#[tokio::test]
async fn board_fragment_cache_keys_density_and_expanded_columns() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    app.task(&infra, "density card", None).await;

    let detailed = app
        .get("/ui/board/columns?expand=open", Some(&cookie))
        .await;
    let compact_set = app
        .get("/ui/board/density?set=compact", Some(&cookie))
        .await;
    let compact_cookie = format!(
        "{cookie}; {}",
        cookie_pair(&compact_set.set_cookie.unwrap())
    );
    let compact = app
        .get("/ui/board/columns?expand=open", Some(&compact_cookie))
        .await;
    let collapsed = app.get("/ui/board/columns", Some(&cookie)).await;

    assert!(!detailed.body.contains("data-density=\"compact\""));
    assert!(compact.body.contains("data-density=\"compact\""));
    assert!(detailed.body.contains("data-expanded"));
    assert!(!collapsed.body.contains("data-expanded"));
}

#[tokio::test]
async fn source_link_is_visible_on_board_cards_and_task_detail() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let task = app.task(&infra, "source-backed board task", None).await;
    app.state
        .store
        .insert_external_ref(&axle::store::ExternalRef {
            source: "github".into(),
            host: "github.com".into(),
            external_id: "I_source".into(),
            task_id: task.id,
            project_id: task.project_id,
            canonical_url: "https://github.com/acme/web/issues/42".into(),
            metadata_json: r#"{"repository":"acme/web","number":42}"#.into(),
            created_at: app.clock.now(),
            updated_at: app.clock.now(),
        })
        .await
        .unwrap();
    let board = app.get("/ui/board/columns", Some(&cookie)).await;
    assert!(board.body.contains("class=\"task-source-link\""));
    assert!(board.body.contains("https://github.com/acme/web/issues/42"));
    let detail = app
        .get(&format!("/ui/tasks/{}", task.id), Some(&cookie))
        .await;
    assert!(detail.body.contains("Open source issue"));
}

#[tokio::test]
async fn board_fragment_cache_refreshes_time_dependent_cards_without_events() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let task = app.task(&infra, "countdown", None).await;
    app.claim(&infra, task.id).await;

    let first = app.get("/ui/board/columns", Some(&cookie)).await;
    let first_left: i64 = first.attrs(".lease-meter", "data-lease-left")[0]
        .parse()
        .unwrap();
    app.clock.advance(time::Duration::seconds(31));
    let refreshed = app.get("/ui/board/columns", Some(&cookie)).await;
    let refreshed_left: i64 = refreshed.attrs(".lease-meter", "data-lease-left")[0]
        .parse()
        .unwrap();
    assert_eq!(first_left - refreshed_left, 31);
}

#[tokio::test]
async fn board_columns_and_progress() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let codex = app.agent(INFRA, "build-01", "codex").await;
    let parent = app.task(&infra, "Rotate DB creds", None).await;
    let a = app
        .task(&infra, "update Pulumi secret", Some(parent.id))
        .await;
    let b = app.task(&infra, "roll CNPG users", Some(parent.id)).await;
    let _c = app
        .task(&infra, "update ExternalSecret", Some(parent.id))
        .await;
    app.complete(&codex, a.id).await;
    app.claim(&infra, b.id).await;
    app.claim(&infra, parent.id).await;

    let page = app.get("/ui/board", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(
        select_texts(&page, ".column > header h2"),
        ["Open", "Claimed", "Blocked", "Review", "Done"]
    );
    assert_eq!(
        select_texts(&page, ".card .ratio-text"),
        ["1 of 3 subtasks done"]
    );
    assert!(
        select_texts(&page, ".card .badge-blocked").is_empty(),
        "no badge without a blocked child"
    );
    // Children are not cards of their own; the parent sits in Claimed with its owner.
    let claimed = select_texts(&page, ".column[data-status=claimed] .card-title");
    assert_eq!(claimed, ["Rotate DB creds"]);
    assert!(
        select_texts(&page, ".column[data-status=done] .card").is_empty(),
        "a done child is not a top-level card"
    );
    let owners = select_texts(&page, ".card .owners");
    assert!(
        owners.iter().any(|o| o.contains("claude-code@mac")),
        "{owners:?}"
    );

    let children = app
        .get(&format!("/ui/tasks/{}/children", parent.id), Some(&cookie))
        .await;
    assert_eq!(children.status, StatusCode::OK);
    let rows = select_texts(&children, ".child");
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert!(rows[0].contains("update Pulumi secret") && rows[0].contains("codex@build-01"));
    assert!(rows[1].contains("roll CNPG users") && rows[1].contains("claude-code@mac"));
    assert!(rows[2].ends_with("open"), "{rows:?}");
    assert_eq!(
        select_texts(&children, ".child-owner")[2],
        "open",
        "an unclaimed subtask names its state once"
    );

    // A blocked child shows on the parent card without expanding it.
    app.state
        .tasks
        .block(&infra, b.id, "waiting")
        .await
        .unwrap();
    let page = app.get("/ui/board", Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, ".column[data-status=claimed] .card .badge-blocked"),
        ["1 blocked"]
    );
    // The parent's children are stations on its line, in order, each naming its state.
    assert_eq!(
        select_texts(&page, ".card .stations .station"),
        ["done", "blocked", "open"]
    );
    // The blocked child also has a card of its own in Blocked, naming its parent, so the
    // board and the top bar's pulse count the same tasks.
    assert_eq!(
        select_texts(&page, ".column[data-status=blocked] .card-title"),
        ["roll CNPG users"]
    );
    assert_eq!(
        select_texts(&page, ".column[data-status=blocked] .card-parent"),
        ["Subtask of Rotate DB creds"]
    );
    assert_eq!(select_texts(&page, "#pulse .pulse-item")[1], "1 blocked");
    // The top bar's pulse fragment counts the blocked child.
    let pulse = app.get("/ui/pulse", Some(&cookie)).await;
    assert_eq!(pulse.status, StatusCode::OK);
    assert!(!pulse.body.contains("<html"));
    assert_eq!(
        select_texts(&pulse, ".pulse-item"),
        ["2 live", "1 blocked", "0 need you"]
    );

    let missing = app
        .get(
            &format!("/ui/tasks/{}/children", SessionId::new()),
            Some(&cookie),
        )
        .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
}

/// The `data-lease-*` attributes and text of the first lease meter on a page.
fn lease_meter(page: &Page) -> (i64, i64, String, String) {
    let html = page.html();
    let sel = Selector::parse(".lease-meter").unwrap();
    let el = html.select(&sel).next().expect("a lease meter");
    let attr = |name: &str| el.value().attr(name).unwrap().to_string();
    (
        attr("data-lease-left").parse().unwrap(),
        attr("data-lease-ttl").parse().unwrap(),
        attr("data-lease-state"),
        el.text().collect::<String>().trim().to_string(),
    )
}

#[tokio::test]
async fn claimed_card_draws_its_lease() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let task = app.task(&infra, "Hold me", None).await;
    let open = app.get("/ui/board", Some(&cookie)).await;
    assert!(
        select_texts(&open, ".lease-meter").is_empty(),
        "no lease while open"
    );

    app.claim(&infra, task.id).await;
    let page = app.get("/ui/board", Some(&cookie)).await;
    assert_eq!(
        lease_meter(&page),
        (900, 900, "ok".into(), "lease 15m left".into())
    );
    assert_eq!(select_texts(&page, ".card .presence"), ["live"]);
    let detail = app
        .get(&format!("/ui/tasks/{}", task.id), Some(&cookie))
        .await;
    assert_eq!(lease_meter(&detail).0, 900);

    // Under a fifth of the lease left reads as caution; past expiry, as expired.
    app.clock.advance(time::Duration::minutes(13));
    let page = app.get("/ui/board", Some(&cookie)).await;
    assert_eq!(
        lease_meter(&page),
        (120, 900, "low".into(), "lease 2m left".into())
    );
    assert_eq!(
        select_texts(&page, ".card .presence"),
        ["stale"],
        "no heartbeat for 13 minutes"
    );
    app.clock.advance(time::Duration::minutes(5));
    let page = app.get("/ui/board", Some(&cookie)).await;
    assert_eq!(
        lease_meter(&page),
        (0, 900, "expired".into(), "lease expired".into())
    );
}

#[tokio::test]
async fn board_done_column_shows_unseen_newest_first() {
    let app = app().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let old = app.task(&infra, "old", None).await;
    app.complete(&infra, old.id).await;
    app.clock.advance(time::Duration::days(8));
    let parent = app.task(&infra, "parent", None).await;
    let child = app.task(&infra, "child", Some(parent.id)).await;
    let first = app.task(&infra, "first", None).await;
    app.complete(&infra, first.id).await;
    app.clock.advance(time::Duration::minutes(1));
    let second = app.task(&infra, "second", None).await;
    app.complete(&infra, second.id).await;
    app.complete(&infra, child.id).await;
    let cancelled = app.task(&infra, "dropped", None).await;
    app.state
        .tasks
        .cancel(Caller::Human, cancelled.id)
        .await
        .unwrap();

    let cookie = app.login().await;
    let page = app.get("/ui/board", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(
        select_texts(&page, ".column[data-status=done] .card-title"),
        ["second", "first"]
    );
    assert!(
        select_texts(&page, ".column[data-status=done] header")
            .join(" ")
            .contains("2 unseen")
    );
    assert_eq!(
        select_texts(&page, ".column[data-status=done] .auto-acked a"),
        ["1 auto-acked, unseen \u{2192}"]
    );
    assert!(
        page.body
            .contains("href=\"/ui/activity?view=finished&#38;unseen=auto\"")
    );
    assert!(page.body.contains("href=\"/ui/activity?view=finished\""));
    // Each per-card Ack button is named for its card.
    assert!(page.body.contains("aria-label=\"Ack second\""));
    assert!(page.body.contains("aria-label=\"Ack first\""));
    assert!(!page.text().contains("dropped"));
    assert!(!page.text().contains("7 days"));
}

#[tokio::test]
async fn auto_acked_line_hidden_at_zero() {
    let app = app().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let t = app.task(&infra, "recent", None).await;
    app.complete(&infra, t.id).await;
    let cookie = app.login().await;
    let page = app.get("/ui/board", Some(&cookie)).await;
    assert!(select_texts(&page, ".column[data-status=done] .auto-acked").is_empty());
}

#[tokio::test]
async fn auto_acked_link_carries_the_project_filter() {
    let app = app().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let pid = infra.agent.project_id.unwrap();
    let old = app.task(&infra, "old", None).await;
    app.complete(&infra, old.id).await;
    app.clock.advance(time::Duration::days(8));
    let cookie = app.login().await;
    let page = app
        .get(&format!("/ui/board?project={pid}"), Some(&cookie))
        .await;
    assert!(
        page.body.contains(&format!(
            "href=\"/ui/activity?view=finished&#38;unseen=auto&#38;project={pid}\""
        )),
        "{}",
        page.body
    );
    // History keeps the filter too.
    assert!(
        page.body.contains(&format!(
            "href=\"/ui/activity?view=finished&#38;project={pid}\""
        )),
        "{}",
        page.body
    );
    // The fragment the board re-fetches renders the same head and Ack forms.
    let frag = app
        .get(&format!("/ui/board/columns?project={pid}"), Some(&cookie))
        .await;
    assert!(
        frag.body.contains(&format!("project={pid}\"")),
        "{}",
        frag.body
    );
}

#[tokio::test]
async fn ack_removes_card_and_redirects_back() {
    let app = app().await;
    let (tasks, cookie, csrf) = board_with_done(&app, &["one"]).await;
    let t = &tasks[0];
    let pid = t.project_id;
    let page = app
        .post_form(
            &format!("/ui/tasks/{}/ack", t.id),
            Some(&cookie),
            &format!("csrf={csrf}&back=%2Fui%2Fboard%3Fproject%3D{pid}"),
        )
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER);
    assert_eq!(
        page.location.as_deref(),
        Some(&*format!("/ui/board?project={pid}"))
    );
    let board = app.get("/ui/board", Some(&cookie)).await;
    assert!(select_texts(&board, ".column[data-status=done] .card-title").is_empty());
    assert_eq!(
        app.state
            .store
            .get_task(t.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        TaskStatus::Done
    );
}

#[tokio::test]
async fn ack_forms_sit_outside_the_card() {
    let app = app().await;
    let (_, cookie, _) = board_with_done(&app, &["one"]).await;
    let board = app.get("/ui/board", Some(&cookie)).await;
    let col = ".column[data-status=done]";
    assert_eq!(
        select_texts(&board, &format!("{col} form.ack button")),
        ["Ack"]
    );
    assert!(select_texts(&board, &format!("{col} .card form")).is_empty());
    assert_eq!(
        select_texts(&board, &format!("{col} form.ack-all button")),
        ["Ack all"]
    );
}

#[tokio::test]
async fn ack_all_says_how_many_it_acks_when_unseen_exceeds_the_cards() {
    let app = app().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    for i in 0..=50 {
        let t = app.task(&infra, &format!("t{i}"), None).await;
        app.complete(&infra, t.id).await;
    }
    let cookie = app.login().await;
    let board = app.get("/ui/board", Some(&cookie)).await;
    let col = ".column[data-status=done]";
    assert_eq!(
        select_texts(&board, &format!("{col} form.ack-all button")),
        ["Ack 50 shown"]
    );
    assert_eq!(
        select_texts(&board, &format!("{col} .count")),
        ["51 unseen"]
    );
}

#[tokio::test]
async fn ack_all_acks_only_the_cards_shown() {
    let app = app().await;
    let (_, cookie, csrf) = board_with_done(&app, &["a", "b"]).await;
    let board = app.get("/ui/board", Some(&cookie)).await;
    let sel = Selector::parse(".column[data-status=done] form.ack-all input[name=id]").unwrap();
    let ids: Vec<String> = board
        .html()
        .select(&sel)
        .map(|e| e.value().attr("value").unwrap().to_string())
        .collect();
    assert_eq!(ids.len(), 2);
    // "c" finishes between the render and the click.
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let c = app.task(&infra, "c", None).await;
    app.complete(&infra, c.id).await;
    let mut fields = vec![("csrf", csrf.as_str()), ("back", "/ui/board")];
    fields.extend(ids.iter().map(|i| ("id", i.as_str())));
    let page = app
        .post_form(
            "/ui/done/ack",
            Some(&cookie),
            &serde_urlencoded::to_string(&fields).unwrap(),
        )
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER);
    assert_eq!(page.location.as_deref(), Some("/ui/board"));
    let board = app.get("/ui/board", Some(&cookie)).await;
    assert_eq!(
        select_texts(&board, ".column[data-status=done] .card-title"),
        ["c"]
    );
}

#[tokio::test]
async fn ack_back_never_leaves_the_ui() {
    let app = app().await;
    let (tasks, cookie, csrf) = board_with_done(&app, &["one"]).await;
    let path = format!("/ui/tasks/{}/ack", tasks[0].id);
    for back in [
        "//evil.example",
        "/\\evil.example",
        "https://evil.example",
        "/ui/tokens",
        "/ui/boardx",
        "/ui/board?x=\n",
        "/ui/board?q=caf\u{e9}",
        "",
    ] {
        let page = app
            .post_form(&path, Some(&cookie), &form(&csrf, &[("back", back)]))
            .await;
        assert_eq!(page.status, StatusCode::SEE_OTHER, "{back}");
        assert_eq!(page.location.as_deref(), Some("/ui/board"), "{back}");
    }
    for back in [
        "/ui/activity?view=finished&unseen=auto",
        "/ui/activity?view=finished",
        "/ui/board?project=x",
    ] {
        let page = app
            .post_form(&path, Some(&cookie), &form(&csrf, &[("back", back)]))
            .await;
        assert_eq!(page.location.as_deref(), Some(back));
    }
}

#[tokio::test]
async fn ack_rejects_bad_ids_and_missing_csrf() {
    let app = app().await;
    let (tasks, cookie, csrf) = board_with_done(&app, &["one"]).await;
    let id = tasks[0].id.to_string();
    let acked = |app: &App| {
        let store = app.state.store.clone();
        let tid = tasks[0].id;
        async move {
            store
                .get_task(tid)
                .await
                .unwrap()
                .unwrap()
                .acked_at
                .is_some()
        }
    };
    let bad = app
        .post_form(
            "/ui/done/ack",
            Some(&cookie),
            &form(&csrf, &[("id", &id), ("id", "garbage")]),
        )
        .await;
    assert_eq!(bad.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(!acked(&app).await);

    let single = format!("/ui/tasks/{id}/ack");
    for (path, body) in [
        ("/ui/done/ack", format!("id={id}")),
        ("/ui/done/ack", format!("csrf=wrong&id={id}")),
        (single.as_str(), String::new()),
        (single.as_str(), "csrf=wrong".to_string()),
    ] {
        let page = app.post_form(path, Some(&cookie), &body).await;
        assert_eq!(page.status, StatusCode::FORBIDDEN, "{path} {body}");
    }
    assert!(!acked(&app).await);

    let unknown = format!("/ui/tasks/{}/ack", TaskId::new());
    let page = app
        .post_form(&unknown, Some(&cookie), &form(&csrf, &[]))
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER);
    let page = app
        .post_form("/ui/tasks/garbage/ack", Some(&cookie), &form(&csrf, &[]))
        .await;
    assert_eq!(page.status, StatusCode::NOT_FOUND);
    let empty = app
        .post_form("/ui/done/ack", Some(&cookie), &form(&csrf, &[]))
        .await;
    assert_eq!(empty.status, StatusCode::SEE_OTHER);
    assert!(!acked(&app).await);
}

#[tokio::test]
async fn ack_updates_the_board_live() {
    let app = app().await;
    let (tasks, cookie, csrf) = board_with_done(&app, &["one"]).await;
    let mut events = app.state.bus.subscribe();
    let page = app
        .post_form(
            &format!("/ui/tasks/{}/ack", tasks[0].id),
            Some(&cookie),
            &form(&csrf, &[]),
        )
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER);
    let event = tokio::time::timeout(Duration::from_secs(1), events.recv())
        .await
        .expect("a live event")
        .unwrap();
    let frames = axle::ui::views::live_frames(&app.state, &event).await;
    assert!(frames.iter().any(|(name, _)| name == "board"), "{frames:?}");
}

#[tokio::test]
async fn board_filters_by_project() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let web_app = app
        .agent("github.com/acme/web-app", "mac", "claude-code")
        .await;
    app.task(&infra, "infra work", None).await;
    app.task(&web_app, "web_app work", None).await;

    let all = app.get("/ui/board", Some(&cookie)).await;
    let titles = select_texts(&all, ".card-title");
    assert_eq!(titles.len(), 2, "{titles:?}");

    for filter in [
        INFRA.to_string(),
        infra.agent.project_id.unwrap().to_string(),
    ] {
        let page = app
            .get(&format!("/ui/board?project={filter}"), Some(&cookie))
            .await;
        assert_eq!(page.status, StatusCode::OK);
        assert_eq!(
            select_texts(&page, ".card-title"),
            ["infra work"],
            "{filter}"
        );
    }
    let unknown = app
        .get("/ui/board?project=github.com/nobody/nothing", Some(&cookie))
        .await;
    assert_eq!(unknown.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn display_name_not_key() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let parent = app.task(&infra, "Rotate DB creds", None).await;
    let child = app
        .task(&infra, "update Pulumi secret", Some(parent.id))
        .await;
    app.claim(&infra, child.id).await;

    for path in [
        "/ui/board".to_string(),
        format!("/ui/board?project={INFRA}"),
        "/ui/".to_string(),
        format!("/ui/tasks/{}/children", parent.id),
    ] {
        let page = app.get(&path, Some(&cookie)).await;
        assert_eq!(page.status, StatusCode::OK, "{path}");
        assert!(
            page.text().contains("› platform-infra"),
            "{path}: {}",
            page.body
        );
        // The key may only appear in `title` attributes (shown on hover).
        let html = page.html();
        let mut keyed_titles = 0;
        for node in html.root_element().descendants() {
            if let Some(text) = node.value().as_text() {
                assert!(!text.contains(INFRA), "{path}: text {:?}", &**text);
            }
            if let Some(el) = node.value().as_element() {
                for (name, value) in el.attrs() {
                    if name == "title" {
                        keyed_titles += usize::from(value.contains(INFRA));
                    } else {
                        assert!(!value.contains(INFRA), "{path}: {name}={value:?}");
                    }
                }
            }
        }
        assert!(keyed_titles > 0, "{path}: the key is on hover");
    }
}

#[tokio::test]
async fn peer_content_is_escaped() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let parent = app
        .task(&infra, "<script>alert(1)</script><b>x</b>", None)
        .await;
    app.task(&infra, "<img src=x onerror=alert(2)>", Some(parent.id))
        .await;
    app.claim(&infra, parent.id).await;
    for path in [
        "/ui/board".to_string(),
        "/ui/".to_string(),
        format!("/ui/tasks/{}/children", parent.id),
    ] {
        let page = app.get(&path, Some(&cookie)).await;
        assert!(!page.body.contains("<script>alert"), "{path}");
        assert!(!page.body.contains("<b>x"), "{path}");
        assert!(!page.body.contains("<img src=x"), "{path}");
    }
    // Rendered as text, exactly.
    let board = app.get("/ui/board", Some(&cookie)).await;
    assert_eq!(
        select_texts(&board, ".card-title"),
        ["<script>alert(1)</script><b>x</b>"]
    );
    let children = app
        .get(&format!("/ui/tasks/{}/children", parent.id), Some(&cookie))
        .await;
    assert!(select_texts(&children, ".child-title")[0].ends_with("<img src=x onerror=alert(2)>"));
}

// ---------------------------------------------------------------- Shipping column

mod shipping {
    use super::super::stage_board::{deliver, delivering, set_stages};
    use super::*;
    use axle::domain::DeliveryStage::{Deployed, InPr, Merged, Released};

    const WEB: &str = "github.com/acme/web";
    const SHIPPING: &str = "section.column[data-shipping]";

    fn pr(n: usize) -> String {
        format!("https://github.com/acme/web/pull/{n}")
    }

    /// What GitHub says of `task`'s PR `n` of acme/web: its merge state word, CI and reviews.
    async fn read_pr(
        app: &App,
        task: TaskId,
        n: i64,
        mergeable: &str,
        ci: axle::domain::CiState,
        review: axle::domain::ReviewState,
    ) {
        let store = &app.state.store;
        let head = format!("{n:0>7}");
        store
            .update_pr_snapshot(
                &axle::store::PrSnapshot {
                    repo: "acme/web".into(),
                    number: n,
                    state: axle::domain::PrState::Open,
                    title: "t".into(),
                    head_ref: format!("feat/{n}"),
                    head_sha: head.clone(),
                    base_ref: "main".into(),
                    default_branch: Some("main".into()),
                    merged_at: None,
                    merge_commit_sha: None,
                    mergeable: Some(mergeable.into()),
                    opened_at: None,
                },
                axle::clock::Clock::now(&*app.clock),
            )
            .await
            .unwrap()
            .expect("a task holds the PR");
        store
            .set_ci(&axle::store::CiWrite {
                task,
                repo: "acme/web".into(),
                number: n,
                head_sha: head,
                state: ci,
                failing: vec![],
                note: None,
                now: axle::clock::Clock::now(&*app.clock),
            })
            .await
            .unwrap();
        if review != axle::domain::ReviewState::None {
            // `false` when the same reviews were already recorded.
            store
                .record_review(&axle::store::ReviewWrite {
                    task,
                    number: n,
                    review_state: review,
                    comment_cursor: 0,
                    review_cursor: 1,
                    rounds: None,
                    next_counted: None,
                    recount: None,
                    repo: "acme/web".into(),
                    codex_commits: vec![],
                    codex_clean_commits: vec![],
                    findings: Vec::new(),
                    settled: Vec::new(),
                    note: None,
                    now: axle::clock::Clock::now(&*app.clock),
                })
                .await
                .unwrap();
        }
    }

    /// The titles and tags of the Shipping column's cards, in order.
    fn shipping(page: &Page) -> (Vec<String>, Vec<String>) {
        (
            select_texts(page, &format!("{SHIPPING} .card-title")),
            select_texts(page, &format!("{SHIPPING} .ship-tag")),
        )
    }

    #[tokio::test]
    async fn one_shipping_column_by_default_needs_you_first_then_stage_order() {
        let app = app().await;
        let cookie = app.login().await;
        let web = app.agent(WEB, "mac", "claude-code").await;
        set_stages(&app, &web, &[InPr, Merged, Released, Deployed]).await;
        // Created furthest-first, so the order below is the sort, not creation order.
        let released = delivering(&app, &web, "released work", &pr(1)).await;
        app.state.delivery.advance(released.id).await.unwrap();
        app.state.delivery.advance(released.id).await.unwrap();
        let merged = delivering(&app, &web, "merged work", &pr(2)).await;
        app.state.delivery.advance(merged.id).await.unwrap();
        // A human-created task with urgent mail in its thread, already merged.
        let urgent = app
            .state
            .tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id: web.agent.project_id.unwrap(),
                    title: "urgent merged work".into(),
                    body: "body".into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        let urgent = deliver(&app, &web, urgent, &pr(3)).await;
        app.state.delivery.advance(urgent.id).await.unwrap();
        app.state
            .messages
            .send(
                &Actor::Agent(web.agent.id, web.session.id),
                NewMessage {
                    to: Address::Task(urgent.id),
                    subject: Some("Rollback?".into()),
                    body: "Need you now".into(),
                    importance: Importance::Urgent,
                    reply_to: None,
                },
            )
            .await
            .unwrap();
        delivering(&app, &web, "in PR work", &pr(4)).await;
        // Read by GitHub: one ready to merge, one with CI failing.
        use axle::domain::{CiState, ReviewState};
        let failing = delivering(&app, &web, "failing work", &pr(8)).await;
        read_pr(
            &app,
            failing.id,
            8,
            "clean",
            CiState::Failing,
            ReviewState::Approved,
        )
        .await;
        let ready = delivering(&app, &web, "ready work", &pr(7)).await;
        read_pr(
            &app,
            ready.id,
            7,
            "clean",
            CiState::Passing,
            ReviewState::Approved,
        )
        .await;
        // Claimed with an open PR (review rounds): Shipping, not Claimed. Blocked with one
        // stays in Blocked.
        let working = app.task(&web, "under review", None).await;
        app.claim(&web, working.id).await;
        app.state
            .delivery
            .link_pr(Caller::Agent(&web), working.id, &pr(5))
            .await
            .unwrap();
        let stuck = app.task(&web, "blocked with PR", None).await;
        app.claim(&web, stuck.id).await;
        app.state
            .delivery
            .link_pr(Caller::Agent(&web), stuck.id, &pr(6))
            .await
            .unwrap();
        block(&app, &web, stuck.id, "waiting", WaitingOn::Human, "say").await;

        let page = app.get("/ui/board", Some(&cookie)).await;
        assert_eq!(
            select_texts(&page, ".column > header h2"),
            ["Open", "Claimed", "Blocked", "Review", "Shipping", "Done"]
        );
        assert!(
            select_texts(&page, "section.column[data-stage]").is_empty(),
            "no stage columns"
        );
        let (titles, tags) = shipping(&page);
        assert_eq!(
            titles,
            [
                "ready work",
                "failing work",
                "in PR work",
                "urgent merged work",
                "under review",
                "merged work",
                "released work"
            ]
        );
        assert_eq!(
            tags,
            [
                "Ready to merge",
                "needs your merge · CI failing",
                "needs your merge",
                "merged · waiting for release",
                "PR open · agent working",
                "merged · waiting for release",
                "released · waiting for deploy"
            ]
        );
        assert_eq!(
            select_texts(&page, &format!("{SHIPPING} > header .count")),
            ["7"]
        );
        assert_eq!(
            select_texts(&page, &format!("{SHIPPING} [data-chip=ship-ready]")),
            ["Ready to merge"]
        );
        assert!(
            select_texts(&page, "section.column[data-status=claimed] .card").is_empty(),
            "the claimed task with an open PR left Claimed"
        );
        assert_eq!(
            select_texts(&page, "section.column[data-status=blocked] .card-title"),
            ["blocked with PR"]
        );
        // The Key explains the tags.
        let key = select_texts(&page, ".key-list dt");
        for tag in [
            "Ready to merge",
            "needs your merge",
            "Removed from queue",
            "PR open · agent working",
            "merged · waiting for release",
            "released · waiting for deploy",
            "deployed",
            "shipping",
        ] {
            assert!(key.iter().any(|k| k.contains(tag)), "{tag}: {key:?}");
        }

        // Compact rows keep the tag.
        let set = app
            .get("/ui/board/density?set=compact", Some(&cookie))
            .await;
        let both = format!("{cookie}; {}", cookie_pair(&set.set_cookie.unwrap()));
        let page = app.get("/ui/board", Some(&both)).await;
        assert_eq!(
            select_texts(
                &page,
                &format!("{SHIPPING} article.card[data-density=\"compact\"] .ship-tag")
            )
            .len(),
            7
        );
    }

    /// A stack is ready only when every open PR is: the card names the first one that is
    /// not, with its number when it is not the card's own PR.
    #[tokio::test]
    async fn ready_to_merge_badge_needs_every_stacked_pr_clean() {
        use axle::domain::{CiState, ReviewState};
        let app = app().await;
        let cookie = app.login().await;
        let web = app.agent(WEB, "mac", "claude-code").await;
        set_stages(&app, &web, &[InPr, Merged]).await;
        // Two PRs linked in turn: #21, the later one, is the card's own.
        let task = app.task(&web, "stacked", None).await;
        app.claim(&web, task.id).await;
        for n in [20, 21] {
            app.state
                .delivery
                .link_pr(Caller::Agent(&web), task.id, &pr(n))
                .await
                .unwrap();
            app.clock.advance(time::Duration::minutes(1));
        }
        app.state
            .tasks
            .complete(
                &web,
                task.id,
                Completion {
                    summary: "done".into(),
                    ..Completion::default()
                },
            )
            .await
            .unwrap();
        read_pr(
            &app,
            task.id,
            20,
            "clean",
            CiState::Pending,
            ReviewState::Approved,
        )
        .await;
        read_pr(
            &app,
            task.id,
            21,
            "clean",
            CiState::Passing,
            ReviewState::Approved,
        )
        .await;
        let tags = || async { shipping(&app.get("/ui/board", Some(&cookie)).await).1 };
        assert_eq!(tags().await, ["needs your merge · PR #20: CI running"]);
        // The live re-render of the card alone says the same.
        let card = app
            .get(&format!("/ui/tasks/{}/card", task.id), Some(&cookie))
            .await;
        assert_eq!(
            select_texts(&card, ".ship-tag"),
            ["needs your merge · PR #20: CI running"]
        );
        read_pr(
            &app,
            task.id,
            20,
            "clean",
            CiState::Passing,
            ReviewState::Approved,
        )
        .await;
        assert_eq!(tags().await, ["Ready to merge"]);
        let card = app
            .get(&format!("/ui/tasks/{}/card", task.id), Some(&cookie))
            .await;
        assert_eq!(
            select_texts(&card, "[data-chip=ship-ready]"),
            ["Ready to merge"]
        );
    }

    #[tokio::test]
    async fn a_current_queue_removal_shows_diagnostics_and_stacked_attribution() {
        use axle::delivery::engine::model::PrSnapshot as EngineSnapshot;
        use axle::domain::{CiState, ReviewState};
        use axle::store::{
            ActionMode, ActionOutcome, DecisionKind, EngineActionWrite, PrKey, SnapshotWrite,
        };

        let app = app().await;
        let cookie = app.login().await;
        let web = app.agent(WEB, "mac", "claude-code").await;
        set_stages(&app, &web, &[InPr, Merged]).await;
        let task = app.task(&web, "removed from queue", None).await;
        app.claim(&web, task.id).await;
        for n in [80, 81] {
            app.state
                .delivery
                .link_pr(Caller::Agent(&web), task.id, &pr(n))
                .await
                .unwrap();
            app.clock.advance(time::Duration::minutes(1));
        }
        app.state
            .tasks
            .complete(
                &web,
                task.id,
                Completion {
                    summary: "done".into(),
                    ..Completion::default()
                },
            )
            .await
            .unwrap();
        for n in [80, 81] {
            read_pr(
                &app,
                task.id,
                n,
                "clean",
                CiState::Passing,
                ReviewState::Approved,
            )
            .await;
        }

        let at = axle::clock::Clock::now(&*app.clock);
        let at_text = at
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap();
        let snapshot: EngineSnapshot = serde_json::from_value(serde_json::json!({
            "repo": {"forge": "github", "host": "github.com", "path": "acme/web"},
            "change": {
                "number": 81, "state": "open", "draft": false, "title": "t",
                "author": {"login": "octo", "bot": false},
                "source_branch": "feat/81", "target_branch": "main", "default_branch": "main",
                "head_sha": "0000081", "base_sha": "base", "mergeable": true,
                "merge_state": "clean", "commits": [], "commits_complete": true, "files": [],
                "files_complete": true, "patch_hash": null, "merge_commit_sha": null,
                "merged_at": null, "merge_method": null
            },
            "checks": {"rollup": "passing", "complete": true, "items": []},
            "reviews": {"items": []},
            "threads": {"items": [], "complete": true},
            "conversation": {"comments": [], "complete": true},
            "taken_at": at_text,
            "observed_with": "env:AXL_GITHUB_TOKEN",
            "merge_queue": {
                "entry": null,
                "removed": {
                    "id": "RFMQ_81", "at": at_text, "reason": "merge group checks failed",
                    "head_sha": "0000081", "failed_jobs": ["lint", "build-tests"],
                    "failed_test": "tests::queue_failure"
                }
            }
        }))
        .unwrap();
        let key = snapshot.key();
        let snapshot_json = snapshot.to_json();
        app.state
            .store
            .upsert_pr_snapshot(&SnapshotWrite {
                key: &key,
                head_sha: "0000081",
                base_sha: "base",
                state: "open",
                draft: false,
                ci: "passing",
                merge_state: "clean",
                patch_hash: None,
                snapshot: &snapshot_json,
                credential: "env:AXL_GITHUB_TOKEN",
                taken_at: at,
            })
            .await
            .unwrap();
        let detail = serde_json::json!({
            "reason": "merge group checks failed", "at": at_text,
            "failed_lower_pr": 80, "failed_jobs": ["lint", "build-tests"],
            "failed_test": "tests::queue_failure"
        });
        let action_key = PrKey {
            forge: "github".into(),
            host: "github.com".into(),
            repo_path: "acme/web".into(),
            number: 81,
        };
        app.state
            .store
            .record_engine_action(&EngineActionWrite {
                key: &action_key,
                head_sha: "0000081",
                rule: "dequeue_note",
                task_id: Some(task.id.as_uuid()),
                decision: DecisionKind::Action,
                action_kind: Some("note_dequeued"),
                idempotency_key: Some("dequeue_note:github.com/acme/web#81@RFMQ_81"),
                reason: "PR was removed from merge queue",
                mode: ActionMode::Live,
                outcome: ActionOutcome::Done,
                error_class: None,
                credential: None,
                detail: &detail,
                now: at,
                source: None,
            })
            .await
            .unwrap();

        let page = app.get("/ui/board", Some(&cookie)).await;
        assert_eq!(
            select_texts(&page, &format!("{SHIPPING} [data-chip=ship-removed]")),
            ["Removed from queue · below it, #80 failed"]
        );
        let tip = page.tips(&format!("{SHIPPING} [data-chip=ship-removed]"));
        assert_eq!(tip.len(), 1);
        assert!(tip[0].contains("GitHub reason: merge group checks failed"));
        assert!(tip[0].contains("Failed jobs: lint, build-tests"));
        assert!(tip[0].contains("First failed test/panic: tests::queue_failure"));

        let card = app
            .get(&format!("/ui/tasks/{}/card", task.id), Some(&cookie))
            .await;
        assert_eq!(
            select_texts(&card, "[data-chip=ship-removed]"),
            ["Removed from queue · below it, #80 failed"]
        );
    }

    /// #402: Codex reviewed the head through its summary comment only (no PR review, so
    /// `review_state` stays None). The engine called it clean; the badge does too, and names
    /// the risk tier auto-merge decided for the PR at its head.
    #[tokio::test]
    async fn a_codex_round_without_a_review_is_ready_with_the_auto_merge_risk() {
        use axle::domain::{CiState, ReviewState};
        use axle::store::{ActionMode, ActionOutcome, DecisionKind, EngineActionWrite, PrKey};

        let app = app().await;
        let cookie = app.login().await;
        let web = app.agent(WEB, "mac", "claude-code").await;
        set_stages(&app, &web, &[InPr, Merged]).await;
        let task = app.task(&web, "summary only", None).await;
        app.claim(&web, task.id).await;
        app.state
            .delivery
            .link_pr(Caller::Agent(&web), task.id, &pr(40))
            .await
            .unwrap();
        app.state
            .tasks
            .complete(
                &web,
                task.id,
                Completion {
                    summary: "done".into(),
                    ..Completion::default()
                },
            )
            .await
            .unwrap();
        read_pr(
            &app,
            task.id,
            40,
            "clean",
            CiState::Passing,
            ReviewState::None,
        )
        .await;
        let head = "0000040";
        let tags = || async { shipping(&app.get("/ui/board", Some(&cookie)).await).1 };
        let card_tags = || async {
            select_texts(
                &app.get(&format!("/ui/tasks/{}/card", task.id), Some(&cookie))
                    .await,
                ".ship-tag",
            )
        };
        // No review and no Codex round yet: pending.
        assert_eq!(tags().await, ["needs your merge · review pending"]);
        // Codex's round on the head, from its summary comment.
        let round = |clean: bool| axle::store::ReviewWrite {
            task: task.id,
            number: 40,
            review_state: ReviewState::None,
            comment_cursor: 1,
            review_cursor: 0,
            rounds: None,
            next_counted: None,
            recount: None,
            repo: "acme/web".into(),
            codex_commits: vec![head.into()],
            codex_clean_commits: if clean { vec![head.into()] } else { vec![] },
            findings: Vec::new(),
            settled: Vec::new(),
            note: None,
            now: axle::clock::Clock::now(&*app.clock),
        };
        // A summary that reports findings (no review threads) is no review of the head.
        app.state.store.record_review(&round(false)).await.unwrap();
        assert_eq!(tags().await, ["needs your merge · review pending"]);
        // A clean round on the head is.
        app.state.store.record_review(&round(true)).await.unwrap();
        // No auto-merge decision yet: plain Ready.
        assert_eq!(tags().await, ["Ready to merge"]);
        assert_eq!(card_tags().await, ["Ready to merge"]);

        let key = PrKey {
            forge: "github".into(),
            host: "github.com".into(),
            repo_path: "acme/web".into(),
            number: 40,
        };
        let decide = |head: &'static str,
                      kind: Option<&'static str>,
                      reason: &'static str,
                      detail: serde_json::Value| {
            let app = &app;
            let key = key.clone();
            async move {
                app.clock.advance(time::Duration::minutes(1));
                app.state
                    .store
                    .record_engine_action(&EngineActionWrite {
                        key: &key,
                        head_sha: head,
                        rule: "auto_merge",
                        task_id: Some(task.id.as_uuid()),
                        decision: if kind.is_some() {
                            DecisionKind::Action
                        } else {
                            DecisionKind::Skip
                        },
                        action_kind: kind,
                        idempotency_key: kind.map(|_| reason),
                        reason,
                        mode: ActionMode::Live,
                        outcome: if kind.is_some() {
                            ActionOutcome::Pending
                        } else {
                            ActionOutcome::Skipped
                        },
                        error_class: None,
                        credential: None,
                        detail: &detail,
                        now: axle::clock::Clock::now(&*app.clock),
                        source: None,
                    })
                    .await
                    .unwrap();
            }
        };
        // Auto-merge classed it high risk: the owner merges.
        decide(
            head,
            Some("note_auto_merge_blocked"),
            "auto-merge waits: PR #40 is high risk: `src/store/a.rs` matches `src/store/**`",
            serde_json::json!({
                "reason": "PR #40 is high risk: `src/store/a.rs` matches `src/store/**`"
            }),
        )
        .await;
        assert_eq!(
            tags().await,
            ["Ready to merge · high risk · approval needed again"]
        );
        assert_eq!(
            card_tags().await,
            ["Ready to merge · high risk · approval needed again"]
        );
        let page = app.get("/ui/board", Some(&cookie)).await;
        let tip = page.tips(&format!("{SHIPPING} [data-chip=ship-ready]"));
        assert_eq!(tip.len(), 1);
        assert!(
            tip[0].contains("High risk; the owner needs to approve the current changes"),
            "{tip:?}"
        );

        // A newer decision at the head: it cleared every gate, auto-merge takes it.
        auto_merge_mode(&app, &task, "on").await;
        decide(
            head,
            Some("merge_pr"),
            "merge PR #40",
            serde_json::Value::Null,
        )
        .await;
        assert_eq!(tags().await, ["Ready to merge · low risk"]);
        assert_eq!(card_tags().await, ["Ready to merge · low risk"]);
        // Auto-merge switched to shadow since: it will not take it, so no tier is claimed.
        auto_merge_mode(&app, &task, "shadow").await;
        assert_eq!(tags().await, ["Ready to merge"]);
        assert_eq!(card_tags().await, ["Ready to merge"]);
        auto_merge_mode(&app, &task, "on").await;

        // The newest decision is about another head: no tier is known for this one.
        decide(
            "0000999",
            None,
            "PR #40 is high risk: `Cargo.toml` matches `Cargo.toml`",
            serde_json::Value::Null,
        )
        .await;
        assert_eq!(tags().await, ["Ready to merge"]);

        // A decision that stopped before the risk gate says nothing of it either.
        decide(
            head,
            None,
            "delivery.auto_merge is off",
            serde_json::Value::Null,
        )
        .await;
        assert_eq!(tags().await, ["Ready to merge"]);
    }

    /// Sets `delivery.auto_merge` to `mode` for the project of `task`.
    async fn auto_merge_mode(app: &App, task: &Task, mode: &str) {
        axle::service::settings::set(
            &*app.state.store,
            axle::clock::Clock::now(&*app.clock),
            axle::settings::SettingScope::Project(task.project_id),
            "delivery.auto_merge",
            &serde_json::json!(mode),
        )
        .await
        .unwrap();
    }

    /// Records auto-merge's decision on `task`'s PR `n` of acme/web at `head`, a minute on.
    async fn auto_merge_decision(
        app: &App,
        task: TaskId,
        n: i64,
        head: &str,
        kind: Option<&str>,
        reason: &str,
    ) {
        use axle::store::{ActionMode, ActionOutcome, DecisionKind, EngineActionWrite, PrKey};
        app.clock.advance(time::Duration::minutes(1));
        app.state
            .store
            .record_engine_action(&EngineActionWrite {
                key: &PrKey {
                    forge: "github".into(),
                    host: "github.com".into(),
                    repo_path: "acme/web".into(),
                    number: n,
                },
                head_sha: head,
                rule: "auto_merge",
                task_id: Some(task.as_uuid()),
                decision: if kind.is_some() {
                    DecisionKind::Action
                } else {
                    DecisionKind::Skip
                },
                action_kind: kind,
                idempotency_key: kind.map(|_| reason),
                reason,
                mode: ActionMode::Live,
                outcome: if kind.is_some() {
                    ActionOutcome::Pending
                } else {
                    ActionOutcome::Skipped
                },
                error_class: None,
                credential: None,
                detail: &serde_json::Value::Null,
                now: axle::clock::Clock::now(&*app.clock),
                source: None,
            })
            .await
            .unwrap();
    }

    /// A stack merges together: its tag names the stack's tier, read in the same batched
    /// read as every other card's. A stacked PR "covered by" the bottom's decision is low
    /// risk only when the bottom's own decision is.
    #[tokio::test]
    async fn a_ready_stack_names_the_risk_of_every_open_pr() {
        use axle::domain::{CiState, ReviewState};
        let app = app().await;
        let cookie = app.login().await;
        let web = app.agent(WEB, "mac", "claude-code").await;
        set_stages(&app, &web, &[InPr, Merged]).await;
        let task = app.task(&web, "stacked risk", None).await;
        app.claim(&web, task.id).await;
        for n in [60, 61] {
            app.state
                .delivery
                .link_pr(Caller::Agent(&web), task.id, &pr(n))
                .await
                .unwrap();
            app.clock.advance(time::Duration::minutes(1));
        }
        app.state
            .tasks
            .complete(
                &web,
                task.id,
                Completion {
                    summary: "done".into(),
                    ..Completion::default()
                },
            )
            .await
            .unwrap();
        for n in [60, 61] {
            read_pr(
                &app,
                task.id,
                n,
                "clean",
                CiState::Passing,
                ReviewState::Approved,
            )
            .await;
        }
        let tags = || async { shipping(&app.get("/ui/board", Some(&cookie)).await).1 };
        auto_merge_decision(
            &app,
            task.id,
            61,
            "0000061",
            None,
            "ready: covered by PR #60's decision, which merges the stack up to here",
        )
        .await;
        // The bottom cannot merge (no write credential): no tier for the stack.
        auto_merge_decision(
            &app,
            task.id,
            60,
            "0000060",
            None,
            "would merge #60, #61, but no write credential covers this repository",
        )
        .await;
        assert_eq!(tags().await, ["Ready to merge"]);
        // The bottom merges the stack: low risk.
        auto_merge_mode(&app, &task, "on").await;
        auto_merge_decision(
            &app,
            task.id,
            60,
            "0000060",
            Some("merge_stack"),
            "merge #60, #61 (up to #61) as one GitHub stack",
        )
        .await;
        assert_eq!(tags().await, ["Ready to merge · low risk"]);
        // Auto-merge paused on the bottom PR since: it will not take the stack.
        app.state
            .store
            .put_engine_mark(&axle::store::EngineMarkWrite {
                key: &axle::store::PrKey {
                    forge: "github".into(),
                    host: "github.com".into(),
                    repo_path: "acme/web".into(),
                    number: 60,
                },
                head_sha: axle::delivery::engine::decide::auto_merge::PAUSE_MARK_HEAD,
                rule: axle::delivery::engine::decide::auto_merge::PAUSE_MARK_RULE,
                detail: &serde_json::json!({ "paused": true }),
                now: axle::clock::Clock::now(&*app.clock),
            })
            .await
            .unwrap();
        assert_eq!(tags().await, ["Ready to merge"]);
        // The bottom is high risk: the owner merges the stack.
        auto_merge_decision(
            &app,
            task.id,
            60,
            "0000060",
            None,
            "PR #60 is high risk: `Cargo.toml` matches `Cargo.toml`",
        )
        .await;
        assert_eq!(tags().await, ["Ready to merge · high risk"]);
        let card = app
            .get(&format!("/ui/tasks/{}/card", task.id), Some(&cookie))
            .await;
        assert_eq!(
            select_texts(&card, ".ship-tag"),
            ["Ready to merge · high risk"]
        );
    }

    /// A PR stacked on another task's PR is "covered by" that PR's decision: its card is low
    /// risk only while the deciding PR's own decision is an actionable low-risk one (a merge
    /// sent, which needs a write credential), never while that PR cannot merge.
    #[tokio::test]
    async fn a_cross_task_stack_is_low_risk_only_when_the_deciding_pr_merges() {
        use axle::domain::{CiState, ReviewState};
        let app = app().await;
        let cookie = app.login().await;
        let web = app.agent(WEB, "mac", "claude-code").await;
        set_stages(&app, &web, &[InPr, Merged]).await;
        // The bottom PR's task is another project's.
        let api = app.agent("github.com/acme/api", "mac", "claude-code").await;
        set_stages(&app, &api, &[InPr, Merged]).await;
        let lower = app.task(&api, "lower", None).await;
        let upper = app.task(&web, "upper", None).await;
        let top = app.task(&web, "top", None).await;
        for (agent, task, n) in [(&api, &lower, 70_i64), (&web, &upper, 71), (&web, &top, 72)] {
            app.claim(agent, task.id).await;
            app.state
                .delivery
                .link_pr(Caller::Agent(agent), task.id, &pr(n as usize))
                .await
                .unwrap();
            app.state
                .tasks
                .complete(
                    agent,
                    task.id,
                    Completion {
                        summary: "done".into(),
                        ..Completion::default()
                    },
                )
                .await
                .unwrap();
            read_pr(
                &app,
                task.id,
                n,
                "clean",
                CiState::Passing,
                ReviewState::Approved,
            )
            .await;
            app.clock.advance(time::Duration::minutes(1));
        }
        assert!(
            app.state
                .store
                .set_pr_stack_parent(&pr(71), lower.id, 70)
                .await
                .unwrap()
        );
        assert!(
            app.state
                .store
                .set_pr_stack_parent(&pr(72), upper.id, 71)
                .await
                .unwrap()
        );
        auto_merge_mode(&app, &lower, "on").await;
        auto_merge_mode(&app, &upper, "on").await;
        let tag_of = |page: &Page, title: &str| {
            let (titles, tags) = shipping(page);
            let i = titles.iter().position(|t| t == title).expect("the card");
            tags[i].clone()
        };
        let card_tag = |task: TaskId| {
            let app = &app;
            let cookie = &cookie;
            async move {
                select_texts(
                    &app.get(&format!("/ui/tasks/{task}/card"), Some(cookie))
                        .await,
                    ".ship-tag",
                )
            }
        };
        // The upper PR cleared its gates and those of the PR below it: covered by #70.
        auto_merge_decision(
            &app,
            upper.id,
            71,
            "0000071",
            None,
            "ready: covered by PR #70's decision, which merges the stack up to here",
        )
        .await;
        // Two tasks up, the top PR is covered by the same bottom PR.
        auto_merge_decision(
            &app,
            top.id,
            72,
            "0000072",
            None,
            "ready: covered by PR #70's decision, which merges the stack up to here",
        )
        .await;
        // The deciding PR has no decision yet: no tier.
        let page = app.get("/ui/board", Some(&cookie)).await;
        assert_eq!(tag_of(&page, "upper"), "Ready to merge");
        // The deciding PR cannot merge: no write credential covers the repository.
        auto_merge_decision(
            &app,
            lower.id,
            70,
            "0000070",
            None,
            "would merge #70, #71, but no write credential covers this repository",
        )
        .await;
        let page = app.get("/ui/board", Some(&cookie)).await;
        assert_eq!(tag_of(&page, "upper"), "Ready to merge");
        assert_eq!(tag_of(&page, "lower"), "Ready to merge");
        assert_eq!(card_tag(upper.id).await, ["Ready to merge"]);
        // The deciding PR merges the stack: low risk, on the board and the card alone.
        auto_merge_decision(
            &app,
            lower.id,
            70,
            "0000070",
            Some("merge_stack"),
            "merge #70, #71, #72 (up to #72) as one GitHub stack",
        )
        .await;
        let page = app.get("/ui/board", Some(&cookie)).await;
        assert_eq!(tag_of(&page, "upper"), "Ready to merge · low risk");
        assert_eq!(tag_of(&page, "lower"), "Ready to merge · low risk");
        assert_eq!(tag_of(&page, "top"), "Ready to merge · low risk");
        assert_eq!(card_tag(upper.id).await, ["Ready to merge · low risk"]);
        // The card alone reads the tasks below it, two levels down.
        assert_eq!(card_tag(top.id).await, ["Ready to merge · low risk"]);
        // Auto-merge switched to shadow for the bottom PR's project since: it will not take
        // the stack, whatever the upper cards' project says.
        auto_merge_mode(&app, &lower, "shadow").await;
        let page = app.get("/ui/board", Some(&cookie)).await;
        assert_eq!(tag_of(&page, "upper"), "Ready to merge");
        assert_eq!(card_tag(top.id).await, ["Ready to merge"]);
        auto_merge_mode(&app, &lower, "on").await;
        // The deciding PR's run stops below the top PR since: the top is not taken.
        auto_merge_decision(
            &app,
            lower.id,
            70,
            "0000070",
            Some("merge_stack"),
            "merge #70, #71 (up to #71) as one GitHub stack",
        )
        .await;
        let page = app.get("/ui/board", Some(&cookie)).await;
        assert_eq!(tag_of(&page, "upper"), "Ready to merge · low risk");
        assert_eq!(tag_of(&page, "top"), "Ready to merge");
        assert_eq!(card_tag(top.id).await, ["Ready to merge"]);
        // The deciding PR's decision is about an older head: not this head's, no tier.
        auto_merge_decision(
            &app,
            lower.id,
            70,
            "0000999",
            Some("merge_stack"),
            "merge #70, #71 (up to #71) as one GitHub stack",
        )
        .await;
        let page = app.get("/ui/board", Some(&cookie)).await;
        assert_eq!(tag_of(&page, "upper"), "Ready to merge");
        assert_eq!(card_tag(top.id).await, ["Ready to merge"]);
        // The deciding PR is high risk: so is the stack above it.
        auto_merge_decision(
            &app,
            lower.id,
            70,
            "0000070",
            None,
            "PR #70 is high risk: `Cargo.toml` matches `Cargo.toml`",
        )
        .await;
        let page = app.get("/ui/board", Some(&cookie)).await;
        assert_eq!(tag_of(&page, "upper"), "Ready to merge · high risk");
        assert_eq!(card_tag(upper.id).await, ["Ready to merge · high risk"]);
        assert_eq!(card_tag(top.id).await, ["Ready to merge · high risk"]);
    }

    /// Review threads are not on the PR rows: only a delivering task (past the engine's
    /// clean check, threads included) is judged. A claimed task whose PR looks clean is still
    /// the agent's, on the board and on its card alone.
    #[tokio::test]
    async fn a_claimed_task_with_a_clean_looking_pr_is_never_ready() {
        use axle::domain::{CiState, ReviewState};
        let app = app().await;
        let cookie = app.login().await;
        let web = app.agent(WEB, "mac", "claude-code").await;
        set_stages(&app, &web, &[InPr, Merged]).await;
        let task = app.task(&web, "still claimed", None).await;
        app.claim(&web, task.id).await;
        app.state
            .delivery
            .link_pr(Caller::Agent(&web), task.id, &pr(50))
            .await
            .unwrap();
        read_pr(
            &app,
            task.id,
            50,
            "clean",
            CiState::Passing,
            ReviewState::Approved,
        )
        .await;
        let page = app.get("/ui/board", Some(&cookie)).await;
        assert_eq!(shipping(&page).1, ["PR open · agent working"]);
        assert!(select_texts(&page, &format!("{SHIPPING} [data-chip=ship-ready]")).is_empty());
        let card = app
            .get(&format!("/ui/tasks/{}/card", task.id), Some(&cookie))
            .await;
        assert_eq!(
            select_texts(&card, ".ship-tag"),
            ["PR open · agent working"]
        );
    }

    /// New unresolved threads after completion: the engine's Reopen sends the task back to
    /// claimed, and its card leaves Ready.
    #[tokio::test]
    async fn a_task_reopened_for_new_threads_drops_ready() {
        use axle::domain::{CiState, ReviewState, TaskStatus};
        let app = app().await;
        let cookie = app.login().await;
        let web = app.agent(WEB, "mac", "claude-code").await;
        set_stages(&app, &web, &[InPr, Merged]).await;
        let task = delivering(&app, &web, "reopened", &pr(60)).await;
        read_pr(
            &app,
            task.id,
            60,
            "clean",
            CiState::Passing,
            ReviewState::Approved,
        )
        .await;
        let page = app.get("/ui/board", Some(&cookie)).await;
        assert_eq!(shipping(&page).1, ["Ready to merge"]);

        let task = app.state.store.get_task(task.id).await.unwrap().unwrap();
        let row = app.state.store.task_pr(task.id).await.unwrap().unwrap();
        app.state
            .delivery
            .engine_reopen(
                &task,
                &row,
                "0000060",
                &axle::delivery::engine::decide::ReopenFindings::after_completion(1),
            )
            .await
            .unwrap();
        let task = app.state.store.get_task(task.id).await.unwrap().unwrap();
        assert_eq!(task.status, TaskStatus::Claimed, "the Reopen rule's effect");
        let page = app.get("/ui/board", Some(&cookie)).await;
        assert_eq!(shipping(&page).1, ["PR open · agent working"]);
        assert!(select_texts(&page, &format!("{SHIPPING} [data-chip=ship-ready]")).is_empty());
        let card = app
            .get(&format!("/ui/tasks/{}/card", task.id), Some(&cookie))
            .await;
        assert!(select_texts(&card, "[data-chip=ship-ready]").is_empty());
    }

    /// axl-02087c0b: the agent completed the task itself while its PR already had an
    /// unresolved review thread (its own `task_complete` never ran the engine's clean check).
    /// The PR row looks clean, but the engine's Reopen rule now sends the task back to
    /// claimed on that older thread too, so its card never says Ready.
    #[tokio::test]
    async fn a_task_completed_with_threads_already_open_is_not_ready() {
        use axle::delivery::engine::model::PrSnapshot as EngineSnapshot;
        use axle::delivery::engine::perform::ServicePerformer;
        use axle::delivery::engine::registry::ActionHandlers;
        use axle::delivery::engine::review::Codex;
        use axle::delivery::engine::rules::RulePass;
        use axle::domain::{CiState, ReviewState, TaskStatus};
        let app = app().await;
        let cookie = app.login().await;
        let web = app.agent(WEB, "mac", "claude-code").await;
        set_stages(&app, &web, &[InPr, Merged]).await;
        let task = delivering(&app, &web, "completed with a thread open", &pr(61)).await;
        read_pr(
            &app,
            task.id,
            61,
            "clean",
            CiState::Passing,
            ReviewState::Approved,
        )
        .await;
        // The bug this guards: the rows alone say Ready.
        let page = app.get("/ui/board", Some(&cookie)).await;
        assert_eq!(shipping(&page).1, ["Ready to merge"]);
        // The engine's read of PR #61: clean but for a thread opened before the completion.
        let opened = axle::clock::Clock::now(&*app.clock) - time::Duration::minutes(10);
        let snap: EngineSnapshot = serde_json::from_value(serde_json::json!({
            "repo": {"forge": "github", "host": "github.com", "path": "acme/web"},
            "change": {
                "number": 61, "state": "open", "draft": false, "title": "t",
                "author": {"login": "octo", "bot": false},
                "source_branch": "feat/61", "target_branch": "main", "default_branch": "main",
                "head_sha": "0000061", "base_sha": "base", "mergeable": true,
                "merge_state": "clean", "commits": [], "commits_complete": true, "files": [],
                "files_complete": true, "patch_hash": null, "merge_commit_sha": null,
                "merged_at": null, "merge_method": null
            },
            "checks": {"rollup": "passing", "complete": true, "items": []},
            "reviews": {"items": [{
                "reviewer": {"login": "rev", "bot": false}, "access": "collaborator",
                "verdict": "approved", "head_sha": "0000061",
                "submitted_at": "2026-12-09T08:30:00Z", "comments": 0
            }]},
            "threads": {"items": [{
                "resolved": false, "outdated": false, "path": "src/app.rs", "line": 12,
                "first": {
                    "id": "t1", "author": {"login": "rev", "bot": false}, "body": "fix this",
                    "created_at": opened
                        .format(&time::format_description::well_known::Rfc3339)
                        .unwrap(),
                    "url": null
                }
            }], "complete": true},
            "conversation": {"comments": [], "complete": true},
            "taken_at": "2026-12-09T09:00:00Z",
            "observed_with": "env:AXL_GITHUB_TOKEN"
        }))
        .unwrap();
        // Read after the completion.
        app.clock.advance(time::Duration::minutes(1));
        let mut snap = snap;
        snap.taken_at = axle::clock::Clock::now(&*app.clock);
        let k = snap.key();
        let json = snap.to_json();
        let now = axle::clock::Clock::now(&*app.clock);
        app.state
            .store
            .upsert_pr_snapshot(&axle::store::SnapshotWrite {
                key: &k,
                head_sha: "0000061",
                base_sha: "base",
                state: "open",
                draft: false,
                ci: "passing",
                merge_state: "clean",
                patch_hash: None,
                snapshot: &json,
                credential: "env:AXL_GITHUB_TOKEN",
                taken_at: now,
            })
            .await
            .unwrap();
        let log: axle::delivery::engine::log::LogSink = Arc::new(|_| {});
        RulePass::new(
            app.state.store.clone(),
            app.clock.clone(),
            "github.com".into(),
            None,
            Arc::new(Codex),
            log,
        )
        .with_live(Arc::new(ServicePerformer::new(
            app.state.delivery.clone(),
            None,
            Arc::new(ActionHandlers::new()),
        )))
        .run()
        .await;
        let task = app.state.store.get_task(task.id).await.unwrap().unwrap();
        assert_eq!(task.status, TaskStatus::Claimed, "the Reopen rule's effect");
        let page = app.get("/ui/board", Some(&cookie)).await;
        assert!(select_texts(&page, &format!("{SHIPPING} [data-chip=ship-ready]")).is_empty());
        assert!(!shipping(&page).1.contains(&"Ready to merge".to_string()));
        let card = app
            .get(&format!("/ui/tasks/{}/card", task.id), Some(&cookie))
            .await;
        assert!(select_texts(&card, "[data-chip=ship-ready]").is_empty());
    }

    /// Of several problems, the card names the most important: a conflict over failing CI.
    #[tokio::test]
    async fn merge_reason_names_the_most_important_problem() {
        use axle::domain::{CiState, ReviewState};
        let app = app().await;
        let cookie = app.login().await;
        let web = app.agent(WEB, "mac", "claude-code").await;
        set_stages(&app, &web, &[InPr, Merged]).await;
        let task = delivering(&app, &web, "both", &pr(30)).await;
        read_pr(
            &app,
            task.id,
            30,
            "dirty",
            CiState::Failing,
            ReviewState::ChangesRequested,
        )
        .await;
        let page = app.get("/ui/board", Some(&cookie)).await;
        assert_eq!(shipping(&page).1, ["needs your merge · conflicts"]);
    }

    /// A PR in its merge queue is not for the owner to merge: the card says where it is.
    #[tokio::test]
    async fn merge_reason_names_the_merge_queue_position() {
        use axle::domain::{CiState, PrQueue, ReviewState};
        let app = app().await;
        let cookie = app.login().await;
        let web = app.agent(WEB, "mac", "claude-code").await;
        set_stages(&app, &web, &[InPr, Merged]).await;
        let task = delivering(&app, &web, "queued", &pr(40)).await;
        read_pr(
            &app,
            task.id,
            40,
            "clean",
            CiState::Passing,
            ReviewState::Approved,
        )
        .await;
        app.state
            .store
            .set_pr_queue(&axle::store::PrQueueWrite {
                task: task.id,
                repo: "acme/web".into(),
                number: 40,
                head_sha: "0000040".into(),
                queue: Some(PrQueue {
                    state: "queued".into(),
                    position: 2,
                }),
                observed_at: axle::clock::Clock::now(&*app.clock),
            })
            .await
            .unwrap();
        let page = app.get("/ui/board", Some(&cookie)).await;
        assert_eq!(shipping(&page).1, ["needs your merge · in merge queue #2"]);
    }

    #[tokio::test]
    async fn empty_shipping_column_says_what_it_holds() {
        let app = app().await;
        let cookie = app.login().await;
        let web = app.agent(WEB, "mac", "claude-code").await;
        set_stages(&app, &web, &[InPr, Merged]).await;
        let page = app.get("/ui/board", Some(&cookie)).await;
        assert_eq!(
            select_texts(&page, &format!("{SHIPPING} .empty")),
            [
                "Nothing shipping. Work with a linked PR waits here until it is merged, released and deployed."
            ]
        );
    }

    #[tokio::test]
    async fn stages_layout_keeps_one_column_per_stage() {
        let app = app().await;
        let cookie = app.login().await;
        let web = app.agent(WEB, "mac", "claude-code").await;
        set_stages(&app, &web, &[InPr, Merged]).await;
        delivering(&app, &web, "in PR work", &pr(1)).await;
        // Claimed with an open PR: the In PR column, not Claimed (its status is unchanged).
        let working = app.task(&web, "under review", None).await;
        app.claim(&web, working.id).await;
        app.state
            .delivery
            .link_pr(Caller::Agent(&web), working.id, &pr(2))
            .await
            .unwrap();
        // Claimed without a PR stays in Claimed.
        let plain = app.task(&web, "no PR yet", None).await;
        app.claim(&web, plain.id).await;

        // The Settings form refuses a value that is not a layout.
        let csrf = csrf_for(&app, &cookie).await;
        let set = |value: &str| {
            form(
                &csrf,
                &[
                    ("scope", "user"),
                    ("key", "ui.board_delivery_layout"),
                    ("value", value),
                ],
            )
        };
        let bad = app
            .post_form("/ui/settings/set", Some(&cookie), &set("columns"))
            .await;
        assert_eq!(bad.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", bad.body);
        let ok = app
            .post_form("/ui/settings/set", Some(&cookie), &set("stages"))
            .await;
        assert_eq!(ok.status, StatusCode::SEE_OTHER, "{}", ok.body);

        let page = app.get("/ui/board", Some(&cookie)).await;
        assert_eq!(
            select_texts(&page, ".column > header h2"),
            [
                "Open", "Claimed", "Blocked", "Review", "In PR", "Merged", "Done"
            ]
        );
        assert!(select_texts(&page, SHIPPING).is_empty());
        assert!(select_texts(&page, ".ship-tag").is_empty(), "no tags");
        assert_eq!(
            select_texts(&page, "section.column[data-stage=in_pr] .card-title"),
            ["in PR work", "under review"]
        );
        assert_eq!(
            select_texts(&page, "section.column[data-status=claimed] .card-title"),
            ["no PR yet"]
        );
        assert_eq!(
            select_texts(
                &page,
                &format!(
                    "section.column[data-stage=in_pr] #task-{} .state .status",
                    working.id
                )
            ),
            ["claimed"],
            "board placement only: the task stays claimed"
        );

        // A project's own value wins on its filtered board.
        let project = web.agent.project_id.unwrap();
        axle::service::settings::set(
            &*app.state.store,
            axle::clock::Clock::now(&*app.clock),
            axle::settings::SettingScope::Project(project),
            "ui.board_delivery_layout",
            &serde_json::json!("single"),
        )
        .await
        .unwrap();
        let filtered = app
            .get(&format!("/ui/board?project={project}"), Some(&cookie))
            .await;
        assert_eq!(
            shipping(&filtered),
            (
                vec!["in PR work".into(), "under review".into()],
                vec!["needs your merge".into(), "PR open · agent working".into()]
            )
        );
    }

    #[tokio::test]
    async fn stranded_delivering_task_sits_in_shipping() {
        let app = app().await;
        let cookie = app.login().await;
        let web = app.agent(WEB, "mac", "claude-code").await;
        let task = app.task(&web, "stranded", None).await;
        // Stages are off, so no path produces this; force the row.
        sqlx::query("UPDATE tasks SET status = 'delivering' WHERE id = ?")
            .bind(task.id.to_string())
            .execute(&app.pool)
            .await
            .unwrap();
        let page = app.get("/ui/board", Some(&cookie)).await;
        assert_eq!(
            shipping(&page),
            (vec!["stranded".into()], vec!["shipping".into()])
        );
        assert!(
            select_texts(&page, "section.column[data-status=review] .card").is_empty(),
            "not in Review"
        );
    }

    #[tokio::test]
    async fn shipping_column_is_capped_with_show_more() {
        let app = app().await;
        let cookie = app.login().await;
        let web = app.agent(WEB, "mac", "claude-code").await;
        set_stages(&app, &web, &[InPr, Merged]).await;
        for i in 1..=14 {
            delivering(&app, &web, &format!("PR work {i:02}"), &pr(i)).await;
        }
        let page = app.get("/ui/board", Some(&cookie)).await;
        let (titles, _) = shipping(&page);
        assert_eq!(titles.len(), 12);
        assert_eq!(titles[0], "PR work 01", "ties keep the column's order");
        assert_eq!(
            select_texts(&page, &format!("{SHIPPING} > header .count")),
            ["14"]
        );
        assert_eq!(
            select_texts(&page, &format!("{SHIPPING} .show-more")),
            ["Show 2 more"]
        );
        let more = Selector::parse(&format!("{SHIPPING} .show-more")).unwrap();
        let href = page
            .html()
            .select(&more)
            .next()
            .and_then(|a| a.value().attr("href").map(str::to_string));
        assert_eq!(href.as_deref(), Some("/ui/board?expand=delivering"));

        let all = app.get("/ui/board?expand=delivering", Some(&cookie)).await;
        assert_eq!(shipping(&all).0.len(), 14);
        assert_eq!(
            select_texts(&all, &format!("{SHIPPING} .show-fewer")),
            ["Show top 12"]
        );
        let expanded = Selector::parse(&format!("{SHIPPING}[data-expanded]")).unwrap();
        assert_eq!(all.html().select(&expanded).count(), 1);
    }
}

mod priority {
    use super::*;
    use axle::domain::Priority;

    const WEB: &str = "acme/web";

    async fn with_priority(app: &App, by: &Resolved, title: &str, p: Priority) -> Task {
        let task = app.task(by, title, None).await;
        app.state
            .tasks
            .set_priority(Caller::Human, task.id, p)
            .await
            .unwrap()
    }

    async fn compact_cookie(app: &App, cookie: &str) -> String {
        let set = app.get("/ui/board/density?set=compact", Some(cookie)).await;
        format!("{cookie}; {}", cookie_pair(&set.set_cookie.unwrap()))
    }

    /// The chip's explanation is a tip, not a `title`: focusable in both densities and
    /// described by an element holding the words, each id unique on the board.
    #[tokio::test]
    async fn priority_chip_tip_is_focusable_and_described() {
        let app = app().await;
        let cookie = app.login().await;
        let web = app.agent(WEB, "mac", "claude-code").await;
        with_priority(&app, &web, "u", Priority::Urgent).await;
        with_priority(&app, &web, "h", Priority::High).await;
        let compact = compact_cookie(&app, &cookie).await;
        for c in [&cookie, &compact] {
            let page = app.get("/ui/board", Some(c)).await;
            let chip = ".card [data-chip^=priority-]";
            assert_eq!(page.attrs(chip, "tabindex"), ["0", "0"], "{c}");
            assert!(page.attrs(chip, "title").is_empty(), "{c}");
            for tip in page.tips(chip) {
                assert_eq!(tip, "Task priority: agents pick higher priority work first");
            }
            let ids = page.attrs(chip, "aria-describedby");
            assert_ne!(ids[0], ids[1], "{c}");
        }
    }

    #[tokio::test]
    async fn priority_chip_words() {
        let app = app().await;
        let cookie = app.login().await;
        let web = app.agent(WEB, "mac", "claude-code").await;
        with_priority(&app, &web, "u", Priority::Urgent).await;
        with_priority(&app, &web, "h", Priority::High).await;
        with_priority(&app, &web, "l", Priority::Low).await;
        let compact = compact_cookie(&app, &cookie).await;
        for c in [&cookie, &compact] {
            let page = app.get("/ui/board", Some(c)).await;
            let mut words = select_texts(&page, ".card [data-chip^=priority-]");
            words.sort();
            assert_eq!(
                words,
                ["high priority", "low priority", "urgent priority"],
                "{c}"
            );
            for (chip, word) in [
                ("priority-urgent", "urgent priority"),
                ("priority-high", "high priority"),
                ("priority-low", "low priority"),
            ] {
                assert_eq!(
                    select_texts(&page, &format!(".card [data-chip={chip}]")),
                    [word]
                );
            }
        }
    }

    #[tokio::test]
    async fn normal_has_no_chip() {
        let app = app().await;
        let cookie = app.login().await;
        let web = app.agent(WEB, "mac", "claude-code").await;
        app.task(&web, "plain", None).await;
        let compact = compact_cookie(&app, &cookie).await;
        for c in [&cookie, &compact] {
            let page = app.get("/ui/board", Some(c)).await;
            assert_eq!(select_texts(&page, ".card-title"), ["plain"]);
            assert!(select_texts(&page, ".card [data-chip^=priority-]").is_empty());
        }
    }

    #[tokio::test]
    async fn urgent_mail_and_priority_distinct() {
        let app = app().await;
        let cookie = app.login().await;
        let web = app.agent(WEB, "mac", "claude-code").await;
        // Urgent mail counts for a task the human created.
        let task = app
            .state
            .tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id: web.agent.project_id.unwrap(),
                    title: "both".into(),
                    body: "body".into(),
                    priority: Some(Priority::Urgent),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        app.state
            .messages
            .send(
                &Actor::Agent(web.agent.id, web.session.id),
                NewMessage {
                    to: Address::Task(task.id),
                    subject: Some("Now".into()),
                    body: "Need you".into(),
                    importance: Importance::Urgent,
                    reply_to: None,
                },
            )
            .await
            .unwrap();
        let compact = compact_cookie(&app, &cookie).await;
        let page = app.get("/ui/board", Some(&compact)).await;
        assert_eq!(select_texts(&page, ".card [data-chip=urgent]"), ["urgent"]);
        assert_eq!(
            select_texts(&page, ".card [data-chip=priority-urgent]"),
            ["urgent priority"]
        );
    }

    #[tokio::test]
    async fn key_lists_priority() {
        let app = app().await;
        let cookie = app.login().await;
        let page = app.get("/ui/board", Some(&cookie)).await;
        assert_eq!(
            select_texts(&page, ".key-list [data-chip^=priority-]"),
            ["urgent priority", "high priority", "low priority"]
        );
    }

    const OPEN: &str = ".column[data-status=open] .card-title";

    /// A human-created task with urgent mail from `by` in its thread.
    async fn with_urgent_mail(app: &App, by: &Resolved, title: &str) -> Task {
        let task = app
            .state
            .tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id: by.agent.project_id.unwrap(),
                    title: title.into(),
                    body: "body".into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        app.state
            .messages
            .send(
                &Actor::Agent(by.agent.id, by.session.id),
                NewMessage {
                    to: Address::Task(task.id),
                    subject: Some("Now".into()),
                    body: "Need you".into(),
                    importance: Importance::Urgent,
                    reply_to: None,
                },
            )
            .await
            .unwrap();
        task
    }

    #[tokio::test]
    async fn column_sorts_priority_after_attention() {
        let app = app().await;
        let cookie = app.login().await;
        let web = app.agent(WEB, "mac", "claude-code").await;
        with_priority(&app, &web, "low", Priority::Low).await;
        with_priority(&app, &web, "normal", Priority::Normal).await;
        with_priority(&app, &web, "high", Priority::High).await;
        with_priority(&app, &web, "urgent", Priority::Urgent).await;
        with_urgent_mail(&app, &web, "mail").await;
        let page = app.get("/ui/board", Some(&cookie)).await;
        assert_eq!(
            select_texts(&page, OPEN),
            ["mail", "urgent", "high", "normal", "low"]
        );
    }

    #[tokio::test]
    async fn cap_keeps_urgent_visible() {
        let app = app().await;
        let cookie = app.login().await;
        let web = app.agent(WEB, "mac", "claude-code").await;
        for i in 1..=13 {
            app.task(&web, &format!("normal {i:02}"), None).await;
        }
        with_priority(&app, &web, "urgent", Priority::Urgent).await;
        let page = app.get("/ui/board", Some(&cookie)).await;
        let titles = select_texts(&page, OPEN);
        assert_eq!(titles.len(), 12);
        assert_eq!(titles[0], "urgent");
        assert_eq!(titles[1], "normal 01", "ties keep the column's order");
    }

    #[tokio::test]
    async fn done_column_ignores_priority() {
        let app = app().await;
        let cookie = app.login().await;
        let web = app.agent(WEB, "mac", "claude-code").await;
        let high = with_priority(&app, &web, "high", Priority::High).await;
        let low = with_priority(&app, &web, "low", Priority::Low).await;
        app.complete(&web, high.id).await;
        app.clock.advance(time::Duration::seconds(5));
        app.complete(&web, low.id).await;
        let page = app.get("/ui/board", Some(&cookie)).await;
        assert_eq!(
            select_texts(&page, ".column[data-status=done] .card-title"),
            ["low", "high"],
            "newest first, whatever the priority"
        );
    }

    #[tokio::test]
    async fn all_normal_board_unchanged() {
        let app = app().await;
        let cookie = app.login().await;
        let web = app.agent(WEB, "mac", "claude-code").await;
        for t in ["one", "two", "three"] {
            app.task(&web, t, None).await;
        }
        let page = app.get("/ui/board", Some(&cookie)).await;
        assert_eq!(select_texts(&page, OPEN), ["one", "two", "three"]);
    }

    #[tokio::test]
    async fn shipping_priority_tiebreak() {
        use super::super::stage_board::{deliver, set_stages};
        use axle::domain::DeliveryStage::{InPr, Merged};
        let app = app().await;
        let cookie = app.login().await;
        let web = app.agent("github.com/acme/web", "mac", "claude-code").await;
        set_stages(&app, &web, &[InPr, Merged]).await;
        let pr = |n: u32| format!("https://github.com/acme/web/pull/{n}");
        let a = app.task(&web, "normal", None).await;
        deliver(&app, &web, a, &pr(1)).await;
        let b = with_priority(&app, &web, "high", Priority::High).await;
        deliver(&app, &web, b, &pr(2)).await;
        let page = app.get("/ui/board", Some(&cookie)).await;
        assert_eq!(
            select_texts(&page, "section.column[data-shipping] .card-title"),
            ["high", "normal"]
        );
    }

    fn attr_of(page: &Page, css: &str, attr: &str) -> String {
        let sel = Selector::parse(css).unwrap();
        page.html()
            .select(&sel)
            .next()
            .and_then(|e| e.value().attr(attr).map(str::to_string))
            .unwrap_or_else(|| panic!("no {css}[{attr}]"))
    }

    #[tokio::test]
    async fn board_priority_filter() {
        let app = app().await;
        let cookie = app.login().await;
        let web = app.agent(WEB, "mac", "claude-code").await;
        with_priority(&app, &web, "open high", Priority::High).await;
        app.task(&web, "open normal", None).await;
        let held = with_priority(&app, &web, "held high", Priority::High).await;
        app.claim(&web, held.id).await;
        let other = with_priority(&app, &web, "held urgent", Priority::Urgent).await;
        app.claim(&web, other.id).await;

        let page = app.get("/ui/board?priority=high", Some(&cookie)).await;
        assert_eq!(page.status, StatusCode::OK);
        assert_eq!(select_texts(&page, OPEN), ["open high"]);
        assert_eq!(
            select_texts(&page, ".column[data-status=claimed] .card-title"),
            ["held high"]
        );
        assert_eq!(
            select_texts(&page, ".column[data-status=open] > header .count"),
            ["1"]
        );
        assert_eq!(
            select_texts(&page, ".column[data-status=claimed] > header .count"),
            ["1"]
        );
        // The chip row names every choice; the current one is marked.
        assert_eq!(
            select_texts(&page, "nav.priority-filter a"),
            ["Any", "Urgent", "High", "Normal", "Low"]
        );
        assert_eq!(
            select_texts(&page, "nav.priority-filter a[aria-current]"),
            ["High"]
        );
        // The columns re-fetch keeps the filter.
        let hx = attr_of(&page, "#columns", "hx-get");
        assert_eq!(hx, "/ui/board/columns?priority=high");
        let cols = app.get(&hx, Some(&cookie)).await;
        assert_eq!(select_texts(&cols, OPEN), ["open high"]);

        let any = app.get("/ui/board", Some(&cookie)).await;
        assert_eq!(
            select_texts(&any, "nav.priority-filter a[aria-current]"),
            ["Any"]
        );
        assert_eq!(select_texts(&any, OPEN), ["open high", "open normal"]);
    }

    #[tokio::test]
    async fn priority_filter_survives_expand_links() {
        let app = app().await;
        let cookie = app.login().await;
        let web = app.agent(WEB, "mac", "claude-code").await;
        for i in 1..=13 {
            with_priority(&app, &web, &format!("high {i:02}"), Priority::High).await;
        }
        app.task(&web, "normal", None).await;
        let page = app.get("/ui/board?priority=high", Some(&cookie)).await;
        assert_eq!(select_texts(&page, OPEN).len(), 12);
        let more = ".column[data-status=open] .show-more";
        assert_eq!(select_texts(&page, more), ["Show 1 more"]);
        assert_eq!(
            attr_of(&page, more, "href"),
            "/ui/board?priority=high&expand=open"
        );
        let all = app
            .get("/ui/board?priority=high&expand=open", Some(&cookie))
            .await;
        assert_eq!(select_texts(&all, OPEN).len(), 13);
        // The density links come back to the same filter.
        let density = attr_of(&page, "a[data-density-link]", "href");
        assert!(density.contains("priority=high"), "{density}");
        let back = app.get(&density, Some(&cookie)).await;
        assert_eq!(back.location.as_deref(), Some("/ui/board?priority=high"));
    }

    #[tokio::test]
    async fn priority_filter_with_project() {
        let app = app().await;
        let cookie = app.login().await;
        let web = app.agent(WEB, "mac", "claude-code").await;
        let shop = app.agent("acme/shop", "mac", "claude-code").await;
        with_priority(&app, &web, "web high", Priority::High).await;
        with_priority(&app, &web, "web low", Priority::Low).await;
        with_priority(&app, &shop, "shop high", Priority::High).await;
        let project = web.agent.project_id.unwrap();
        let page = app
            .get(
                &format!("/ui/board?project={project}&priority=high"),
                Some(&cookie),
            )
            .await;
        assert_eq!(select_texts(&page, OPEN), ["web high"]);
        // Switching project keeps the priority; switching priority keeps the project.
        let low = format!("/ui/board?project={project}&priority=low");
        let sel = Selector::parse("nav.priority-filter a").unwrap();
        let hrefs: Vec<String> = page
            .html()
            .select(&sel)
            .filter_map(|a| a.value().attr("href").map(str::to_string))
            .collect();
        assert!(hrefs.contains(&low), "{hrefs:?}");
        assert!(
            hrefs.contains(&format!("/ui/board?project={project}")),
            "{hrefs:?}"
        );
        // The board has no project picker of its own: the top bar's scope is the one.
        assert!(select_texts(&page, "#board-project-switcher, #board-project").is_empty());
        assert_eq!(select_texts(&page, "#scope-picker").len(), 1);
    }

    #[tokio::test]
    async fn bad_priority_is_400() {
        let app = app().await;
        let cookie = app.login().await;
        for path in ["/ui/board?priority=p0", "/ui/board/columns?priority=URGENT"] {
            let page = app.get(path, Some(&cookie)).await;
            assert_eq!(page.status, StatusCode::BAD_REQUEST, "{path}");
            assert!(
                page.text()
                    .contains("Priority is low, normal, high or urgent."),
                "{path}"
            );
        }
        // Blank reads as Any.
        let page = app.get("/ui/board?priority=", Some(&cookie)).await;
        assert_eq!(page.status, StatusCode::OK);
    }

    #[tokio::test]
    async fn new_task_form_priority() {
        let app = app().await;
        let cookie = app.login().await;
        let web = app.agent(WEB, "mac", "claude-code").await;
        let page = app.get("/ui/board", Some(&cookie)).await;
        let select = ".new-task-fallback form[action='/ui/tasks'] select[name=priority]";
        assert_eq!(
            select_texts(&page, &format!("{select} option")),
            ["urgent", "high", "normal", "low"]
        );
        assert_eq!(
            select_texts(&page, &format!("{select} option[selected]")),
            ["normal"]
        );
        let project = web.agent.project_id.unwrap().to_string();
        let csrf = csrf_of(&page);
        let created = app
            .post_form(
                "/ui/tasks",
                Some(&cookie),
                &form(
                    &csrf,
                    &[
                        ("project", &project),
                        ("title", "hot fix"),
                        ("body", "now"),
                        ("priority", "urgent"),
                    ],
                ),
            )
            .await;
        assert_eq!(created.status, StatusCode::SEE_OTHER, "{}", created.body);
        let tasks = app
            .state
            .store
            .list_tasks(&axle::store::TaskFilter::default())
            .await
            .unwrap();
        let hot = tasks.iter().find(|t| t.title == "hot fix").unwrap();
        assert_eq!(hot.priority, Priority::Urgent);
        // A blank or missing priority is normal; an unknown word is refused.
        let plain = app
            .post_form(
                "/ui/tasks",
                Some(&cookie),
                &form(&csrf, &[("project", &project), ("title", "plain")]),
            )
            .await;
        assert_eq!(plain.status, StatusCode::SEE_OTHER);
        let bad = app
            .post_form(
                "/ui/tasks",
                Some(&cookie),
                &form(
                    &csrf,
                    &[("project", &project), ("title", "bad"), ("priority", "p0")],
                ),
            )
            .await;
        assert_eq!(bad.status, StatusCode::UNPROCESSABLE_ENTITY);
        let tasks = app
            .state
            .store
            .list_tasks(&axle::store::TaskFilter::default())
            .await
            .unwrap();
        let plain = tasks.iter().find(|t| t.title == "plain").unwrap();
        assert_eq!(plain.priority, Priority::Normal);
        assert!(!tasks.iter().any(|t| t.title == "bad"));
    }
}

/// The stalled chips with a link on task `id`'s card in `page` (not the GitHub source's):
/// `(text, href)`.
fn stalled_chips(page: &Page, id: TaskId) -> Vec<(String, Option<String>)> {
    let sel = Selector::parse(&format!("#task-{id} a[data-chip=\"stalled\"]")).unwrap();
    page.html()
        .select(&sel)
        .map(|c| {
            (
                c.text().collect::<String>().trim().to_string(),
                c.value().attr("href").map(str::to_string),
            )
        })
        .collect()
}

#[tokio::test]
async fn a_stuck_stacked_pr_gets_its_own_chip_on_the_card() {
    use super::needs::{claimed_with, pr_read};
    let app = app().await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    let project = app
        .state
        .store
        .get_project(a.agent.project_id.unwrap())
        .await
        .unwrap()
        .unwrap();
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
    let _parent = claimed_with(&app, &a, "Parent", 20).await;
    // #30 stacks on the parent's branch; #31, linked after it, merges straight into main and
    // so is the task's current PR.
    let two = claimed_with(&app, &a, "Two PRs", 30).await;
    app.state
        .delivery
        .link_pr(
            Caller::Agent(&a),
            two.id,
            "https://github.com/acme/web-app/pull/31",
        )
        .await
        .unwrap();
    app.state
        .tasks
        .complete(
            &a,
            two.id,
            Completion {
                summary: "done".into(),
                ..Completion::default()
            },
        )
        .await
        .unwrap();
    pr_read(&app, 30, "feat/t1", "feat/p", Some(1)).await;
    pr_read(&app, 31, "feat/t2", "main", Some(2)).await;
    app.state
        .store
        .update_pr_snapshot(
            &axle::store::PrSnapshot {
                repo: "acme/web-app".into(),
                number: 20,
                state: axle::domain::PrState::Closed,
                title: "PR 20".into(),
                head_ref: "feat/p".into(),
                head_sha: "20aa".into(),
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
    let cookie = app.login().await;
    let stuck = vec![(
        "PR #30: stack closed at #20".to_string(),
        Some("https://github.com/acme/web-app/pull/30".to_string()),
    )];
    // The card keeps its current PR chip and adds one for the stuck PR, linking to it.
    let board = app.get("/ui/board", Some(&cookie)).await;
    assert_eq!(
        select_texts(&board, &format!("#task-{} .pr-chip", two.id)),
        ["PR #31"]
    );
    assert_eq!(stalled_chips(&board, two.id), stuck);
    // The live single-card refresh shows the same.
    let card = app
        .get(&format!("/ui/tasks/{}/card", two.id), Some(&cookie))
        .await;
    assert_eq!(
        select_texts(&card, &format!("#task-{} .pr-chip", two.id)),
        ["PR #31"]
    );
    assert_eq!(stalled_chips(&card, two.id), stuck);
    // Past Merged, the stack no longer holds the task back: no chip.
    app.state
        .store
        .advance_stage(&axle::store::StageMove {
            task: two.id,
            to: axle::domain::DeliveryStage::Merged,
            implied: vec![],
            signal_id: None,
            detail: None,
            actor: Actor::Human,
            token: None,
            now: axle::clock::Clock::now(&*app.clock),
            unblock: None,
        })
        .await
        .unwrap()
        .unwrap();
    let board = app.get("/ui/board", Some(&cookie)).await;
    assert!(stalled_chips(&board, two.id).is_empty(), "{}", board.body);
    let card = app
        .get(&format!("/ui/tasks/{}/card", two.id), Some(&cookie))
        .await;
    assert!(stalled_chips(&card, two.id).is_empty(), "{}", card.body);
}

// ---------------------------------------------------------------- blocked-by

use axle::domain::short_id;

/// The `title` of every element matching `css`.
#[tokio::test]
async fn open_work_its_blockers_gate_sits_in_a_blocked_lane_until_they_finish() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let schema = app.task(&infra, "Migrate the schema", None).await;
    let api = app.task(&infra, "Ship the api", None).await;
    let client = app
        .state
        .tasks
        .create(
            Caller::Agent(&infra),
            NewTask {
                project_id: infra.agent.project_id.unwrap(),
                title: "Build the client".into(),
                body: "body".into(),
                blocked_by: vec![schema.id, api.id],
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    let free = app.task(&infra, "Free work", None).await;

    let board = app.get("/ui/board", Some(&cookie)).await;
    let open = ".column[data-status=open]";
    // Gated work sits in its own lane, below and apart from what can be claimed now.
    assert_eq!(
        select_texts(
            &board,
            &format!("{open} [data-lane=blocked-by] .card-title")
        ),
        ["Build the client"]
    );
    let claimable = select_texts(&board, &format!("{open} > .cards .card-title"));
    assert_eq!(claimable.len(), 3, "{claimable:?}");
    assert!(!claimable.iter().any(|t| t == "Build the client"));
    assert!(claimable.iter().any(|t| t == "Free work"));
    assert_eq!(
        select_texts(
            &board,
            &format!("{open} [data-lane=blocked-by] .lane-head .count")
        ),
        ["1"]
    );
    assert_eq!(
        select_texts(&board, &format!("{open} > header .count")),
        ["4"]
    );
    // The badge names the oldest blocker by short id, "+1" for the other; its tip (hover,
    // focus or tap) has both titles.
    let chip = format!("#task-{} .chip[data-chip=blocked-by]", client.id);
    assert_eq!(
        select_texts(&board, &chip),
        [format!("Blocked by {} +1", short_id(schema.id))]
    );
    let tip = &board.tips(&chip)[0];
    assert!(
        tip.contains("Migrate the schema") && tip.contains("Ship the api"),
        "{tip}"
    );
    assert!(
        select_texts(
            &board,
            &format!("#task-{} .chip[data-chip=blocked-by]", free.id)
        )
        .is_empty()
    );

    // One blocker done: the badge names the other alone.
    app.complete(&infra, schema.id).await;
    let board = app.get("/ui/board", Some(&cookie)).await;
    assert_eq!(
        select_texts(&board, &chip),
        [format!("Blocked by {}", short_id(api.id))]
    );
    // The single-card fragment (compact cards re-fetch it) agrees.
    let card = app
        .get(&format!("/ui/tasks/{}/card", client.id), Some(&cookie))
        .await;
    assert_eq!(
        select_texts(&card, &chip),
        [format!("Blocked by {}", short_id(api.id))]
    );

    // The last one done: the live stream re-renders the card without its badge, and the board
    // re-fetches its columns; the task is back with the claimable work.
    let mut stream = open_live(&app, &cookie).await;
    app.complete(&infra, api.id).await;
    let frame = wait_for_event(
        &mut stream,
        &format!("task-{}", client.id),
        Duration::from_secs(2),
    )
    .await
    .expect("the unblocked card's frame");
    assert!(frame.contains("Build the client"), "{frame}");
    assert!(!frame.contains("data-chip=\"blocked-by\""), "{frame}");
    assert!(
        wait_for_event(&mut stream, "board", Duration::from_secs(2))
            .await
            .is_some()
    );
    let board = app.get("/ui/board", Some(&cookie)).await;
    assert!(select_texts(&board, "[data-lane=blocked-by]").is_empty());
    assert!(select_texts(&board, &chip).is_empty());
    let claimable = select_texts(&board, &format!("{open} > .cards .card-title"));
    assert!(
        claimable.iter().any(|t| t == "Build the client"),
        "{claimable:?}"
    );
}

#[tokio::test]
async fn a_merged_blocker_clears_the_badge_and_the_key_explains_it() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let api = app.task(&infra, "Ship the api", None).await;
    let client = app.task(&infra, "Build the client", None).await;
    app.state
        .tasks
        .relate(
            Caller::Human,
            client.id,
            &[(api.id, axle::domain::LinkKind::BlockedBy)],
            &[],
        )
        .await
        .unwrap();
    let chip = format!("#task-{} .chip[data-chip=blocked-by]", client.id);
    let board = app.get("/ui/board", Some(&cookie)).await;
    assert_eq!(select_texts(&board, &chip).len(), 1);
    assert!(
        select_texts(&board, ".key-list dt")
            .iter()
            .any(|t| t == "blocked by other tasks")
    );

    // Its blocker's own stage reaches Merged: code that landed is enough.
    app.state
        .store
        .advance_stage(&axle::store::StageMove {
            task: api.id,
            to: axle::domain::DeliveryStage::Merged,
            implied: vec![],
            signal_id: None,
            detail: None,
            actor: Actor::Human,
            token: None,
            now: axle::clock::Clock::now(&*app.clock),
            unblock: None,
        })
        .await
        .unwrap()
        .unwrap();
    let board = app.get("/ui/board", Some(&cookie)).await;
    assert!(select_texts(&board, &chip).is_empty(), "{}", board.body);
    assert!(select_texts(&board, "[data-lane=blocked-by]").is_empty());
}

#[tokio::test]
async fn the_blocked_by_lane_is_capped_like_its_column() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    app.state
        .store
        .put_setting(
            axle::settings::SettingScope::User,
            "ui.board_column_cap",
            Some(&serde_json::json!(5)),
            "human",
            axle::clock::Clock::now(&*app.clock),
        )
        .await
        .unwrap();
    let blocker = app.task(&infra, "Ship the api", None).await;
    for i in 1..=8 {
        app.state
            .tasks
            .create(
                Caller::Agent(&infra),
                NewTask {
                    project_id: infra.agent.project_id.unwrap(),
                    title: format!("Gated {i:02}"),
                    body: "body".into(),
                    blocked_by: vec![blocker.id],
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
    }
    let lane = ".column[data-status=open] [data-lane=blocked-by]";
    let page = app.get("/ui/board", Some(&cookie)).await;
    assert_eq!(select_texts(&page, &format!("{lane} .card")).len(), 5);
    assert_eq!(
        select_texts(&page, &format!("{lane} .lane-head .count")),
        ["8"]
    );
    assert_eq!(
        select_texts(&page, ".column[data-status=open] > header .count"),
        ["9"]
    );
    let more = format!("{lane} .show-more");
    assert_eq!(select_texts(&page, &more), ["Show 3 more"]);
    // The column's own cards are not capped by the lane, and have no Show more of their own.
    assert_eq!(
        select_texts(&page, ".column[data-status=open] > .cards > .show-more"),
        Vec::<String>::new()
    );
    let sel = Selector::parse(&more).unwrap();
    let html = page.html();
    let link = html.select(&sel).next().unwrap().value();
    assert_eq!(link.attr("href"), Some("/ui/board?expand=blocked-by"));
    assert_eq!(
        link.attr("hx-get"),
        Some("/ui/board/columns?expand=blocked-by")
    );

    // Expanded: all 8, marked for the live re-fetch, with Show top 5 back.
    for path in [
        "/ui/board?expand=blocked-by",
        "/ui/board/columns?expand=blocked-by",
    ] {
        let all = app.get(path, Some(&cookie)).await;
        assert_eq!(
            select_texts(&all, &format!("{lane} .card")).len(),
            8,
            "{path}"
        );
        assert_eq!(
            select_texts(&all, &format!("{lane} .show-fewer")),
            ["Show top 5"]
        );
        assert!(select_texts(&all, &more).is_empty());
        assert_eq!(
            select_texts(
                &all,
                &format!("{lane}[data-expanded][data-expand-key=blocked-by]")
            )
            .len(),
            1
        );
    }
}

/// UI rework 6/6: the board has one h1, one filter row (Priority, View, Key, New task) and
/// no project picker of its own; the Key's states each carry their word.
#[tokio::test]
async fn board_has_a_title_and_one_filter_row() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    app.task(&infra, "Some work", None).await;
    let page = app.get("/ui/board", Some(&cookie)).await;
    assert_eq!(select_texts(&page, "h1"), ["Board"]);
    assert_eq!(
        select_texts(&page, "[data-component=filter-bar] .filter-label"),
        ["Priority", "View"]
    );
    assert_eq!(
        select_texts(&page, "[data-component=filter-bar] nav.priority-filter a").len(),
        5
    );
    assert_eq!(
        select_texts(&page, "[data-component=filter-bar] details.key summary"),
        ["Key"]
    );
    assert_eq!(
        select_texts(
            &page,
            "[data-component=filter-bar] .new-task > button[data-dialog-open=new-task-dialog]"
        ),
        ["New task"]
    );
    assert_eq!(
        select_texts(
            &page,
            "[data-component=filter-bar] details.new-task-fallback > summary"
        ),
        ["New task"]
    );
    assert_eq!(
        select_texts(
            &page,
            "[data-component=filter-bar] #new-task-dialog .dialog-title"
        ),
        ["New task"]
    );
    assert!(select_texts(&page, "#board-project-switcher, select#board-project").is_empty());
    // Never glyph alone: every state mark in the Key is followed by its word.
    for dt in select_texts(&page, "details.key dt") {
        assert!(!dt.trim().is_empty(), "a Key entry without words");
    }
    // The column fragment carries no picker out of band any more.
    let cols = app.get("/ui/board/columns", Some(&cookie)).await;
    assert!(!cols.body.contains("hx-swap-oob"), "{}", cols.body);
}

#[tokio::test]
async fn ack_in_place_keeps_unseen_and_the_strip_count_right() {
    let app = app().await;
    let (tasks, cookie, csrf) = board_with_done(&app, &["one", "two"]).await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let t = app.task(&a, "Waiting", None).await;
    app.claim(&a, t.id).await;
    block(&app, &a, t.id, "which?", WaitingOn::Human, "say").await;
    let mut tab = open_live(&app, &cookie).await;
    pulse_needing(&mut tab, "1").await;
    let board = app.get("/ui/board", Some(&cookie)).await;
    assert_eq!(select_texts(&board, "#needs-strip-count"), ["1"]);
    assert_eq!(select_texts(&board, "#done-unseen"), ["2 unseen"]);
    let done = hx_from(
        &app,
        "POST",
        &format!("/ui/tasks/{}/ack", tasks[0].id),
        &cookie,
        "/ui/board",
        Some(form(&csrf, &[("back", "/ui/board")])),
    )
    .await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.body);
    assert_eq!(oob(&done, "done-unseen").as_deref(), Some("1 unseen"));
    assert_eq!(oob(&done, "needs-strip-count").as_deref(), Some("1"));
    assert_eq!(oob(&done, "tab-need-count").as_deref(), Some("1"));
}

#[tokio::test]
async fn the_strip_count_goes_to_zero_while_its_push_waits_on_a_draft() {
    let app = app().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let t = app.task(&a, "Waiting", None).await;
    app.claim(&a, t.id).await;
    block(&app, &a, t.id, "which?", WaitingOn::Human, "say").await;
    let cookie = app.login().await;
    let mut tab = open_live(&app, &cookie).await;
    pulse_needing(&mut tab, "1").await;
    // The board's strip tells the sink it shows a count (a hidden input the sink includes).
    let board = app.get("/ui/board", Some(&cookie)).await;
    assert_eq!(
        board.attrs("#needs-you input[name=strip][data-counter]", "value"),
        ["1"]
    );
    assert_eq!(board.attrs("#counters", "hx-include"), ["[data-counter]"]);
    // With a row's Reply open, app.js defers the strip's push. The agent resolves the last
    // card: the sink still gets the strip's 0.
    past_the_pulse_gap().await;
    app.state
        .tasks
        .cancel(axle::service::tasks::Caller::Agent(&a), t.id)
        .await
        .unwrap();
    pulse_needing(&mut tab, "0").await;
    let c = hx_from(
        &app,
        "GET",
        "/ui/counters?kinds=&strip=1",
        &cookie,
        "/ui/board",
        None,
    )
    .await;
    assert_eq!(oob(&c, "needs-strip-count").as_deref(), Some("0"));
    assert_eq!(c.attrs("#needs-strip-count", "data-empty").len(), 1);
    // A board whose strip shows no count (nothing needed you when it rendered) gets none.
    let c = hx_from(
        &app,
        "GET",
        "/ui/counters?kinds=",
        &cookie,
        "/ui/board",
        None,
    )
    .await;
    assert!(oob(&c, "needs-strip-count").is_none(), "{}", c.body);
}

/// A parent's card says who fixes its PR: "follow-up open" while a follow-up is unclaimed,
/// "fixing: <agent>" once another agent holds one; the chip is text, styled from the theme
/// tokens only, so it reads in light and dark.
#[tokio::test]
async fn a_followup_shows_on_its_parents_card() {
    let app = app().await;
    let cookie = app.login().await;
    let owner = app.agent(WEB_APP, "mac", "claude-code").await;
    let other = app.agent(WEB_APP, "mini", "codex").await;
    // A claimed task with a PR: its follow-ups go beside it, under a parent put above it.
    let task = super::needs::claimed_with(&app, &owner, "Ship the infra", 7).await;
    let board = app.get("/ui/board", Some(&cookie)).await;
    assert!(select_texts(&board, ".card [data-chip=followup]").is_empty());

    let fix = followup(&app, &task, "ci", 7).await;
    // The card of the parent put above the task (the board's card for that work).
    let above = app
        .state
        .store
        .get_task(fix.id)
        .await
        .unwrap()
        .unwrap()
        .parent_id
        .unwrap();
    let chip = format!("#task-{above} [data-chip=followup]");
    let board = app.get("/ui/board", Some(&cookie)).await;
    assert_eq!(select_texts(&board, &chip), ["follow-up open"]);

    app.claim(&other, fix.id).await;
    let board = app.get("/ui/board", Some(&cookie)).await;
    assert_eq!(select_texts(&board, &chip), ["fixing: codex@mini"]);
    let card = app
        .get(&format!("/ui/tasks/{above}/card"), Some(&cookie))
        .await;
    assert_eq!(
        select_texts(&card, "[data-chip=followup]"),
        ["fixing: codex@mini"]
    );

    let css = include_str!("../../static/app.css");
    let rule = css
        .lines()
        .find(|l| l.contains(r#"[data-chip="followup"]"#))
        .expect("a followup chip rule");
    assert!(
        !rule.contains('#'),
        "colours come from the theme tokens: {rule}"
    );
    assert!(rule.contains("var(--"), "{rule}");
}

/// The store calls of `method` so far, from the metered store.
fn store_calls(app: &App, method: &str) -> u64 {
    let prefix = format!("axl_store_query_seconds_count{{method=\"{method}\"}} ");
    app.state
        .metrics
        .encode()
        .lines()
        .find_map(|l| l.strip_prefix(&prefix)?.trim().parse::<f64>().ok())
        .map_or(0, |v| v as u64)
}

#[tokio::test]
async fn a_full_board_render_reads_live_reservations_once() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    app.task(&infra, "a card", None).await;

    let pid = infra.project.as_ref().unwrap().id;
    for path in ["/ui/board".to_string(), format!("/ui/board?project={pid}")] {
        let before = store_calls(&app, "live_reservations");
        let page = app.get(&path, Some(&cookie)).await;
        assert_eq!(page.status, StatusCode::OK);
        assert!(page.body.contains("a card"), "{path}");
        assert_eq!(
            store_calls(&app, "live_reservations") - before,
            1,
            "the board and Needs you share one read: {path}"
        );
    }
}

/// Standing jobs (step 3): a card of a task that came through a job names it in words, in
/// both densities and in the card fragment; other cards say nothing.
#[tokio::test]
async fn a_card_names_the_standing_job_its_task_came_through() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let routed = app.task(&infra, "triage #42", None).await;
    app.task(&infra, "plain work", None).await;
    let job = standing_job(&app, &infra, "Issue intake").await;
    through_job(&app, routed.id, &job).await;
    let chips = |page: &Page| select_texts(page, "[data-chip='standing-job']");

    let detailed = app.get("/ui/board/columns", Some(&cookie)).await;
    assert_eq!(chips(&detailed), ["Standing job: Issue intake"]);
    assert_eq!(
        detailed.tips("[data-chip='standing-job']"),
        [
            "Came through this standing job: routed to its pinned agent with its standing instructions"
        ]
    );
    let compact_set = app
        .get("/ui/board/density?set=compact", Some(&cookie))
        .await;
    let compact_cookie = format!(
        "{cookie}; {}",
        cookie_pair(&compact_set.set_cookie.unwrap())
    );
    let compact = app.get("/ui/board/columns", Some(&compact_cookie)).await;
    assert_eq!(chips(&compact), ["Standing job: Issue intake"]);
    let card = app
        .get(&format!("/ui/tasks/{}/card", routed.id), Some(&cookie))
        .await;
    assert_eq!(chips(&card), ["Standing job: Issue intake"]);
}

/// The classic board and `GET /v1/operator/board` order every column alike
/// (`service::board`): a subtask's state lifts its parent, and Shipping goes by ship tag
/// before priority.
#[tokio::test]
async fn classic_and_api_boards_share_one_order() {
    use super::stage_board::{deliver, set_stages};
    use axle::domain::DeliveryStage::{InPr, Merged};
    use axle::domain::{EnrollmentPurpose, Priority};
    let app = app().await;
    let cookie = app.login().await;
    let web = app.agent("github.com/acme/web", "mac", "claude-code").await;
    set_stages(&app, &web, &[InPr, Merged]).await;
    let with = |title: &'static str, p: Priority| {
        let (app, web) = (&app, &web);
        async move {
            let t = app.task(web, title, None).await;
            app.state
                .tasks
                .set_priority(Caller::Human, t.id, p)
                .await
                .unwrap()
        }
    };
    // Open: same priority, the later one lifted by its blocked subtask.
    with("plain open", Priority::Normal).await;
    let parent = with("parent open", Priority::Normal).await;
    let child = app.task(&web, "blocked child", Some(parent.id)).await;
    sqlx::query("UPDATE tasks SET status = 'blocked' WHERE id = ?")
        .bind(child.id.to_string())
        .execute(&app.pool)
        .await
        .unwrap();
    // Shipping: the low-priority merge that needs you before the high-priority working PR.
    let working = with("working high", Priority::High).await;
    app.claim(&web, working.id).await;
    app.state
        .delivery
        .link_pr(
            Caller::Agent(&web),
            working.id,
            "https://github.com/acme/web/pull/7",
        )
        .await
        .unwrap();
    let merge = with("merge low", Priority::Low).await;
    deliver(&app, &web, merge, "https://github.com/acme/web/pull/8").await;

    let page = app.get("/ui/board", Some(&cookie)).await;
    let classic = |status: &str| {
        select_texts(
            &page,
            &format!("section.column[data-status={status}] .card-title"),
        )
    };
    let issued = app
        .state
        .enroll
        .issue_code_for("phone", EnrollmentPurpose::Operator)
        .await
        .unwrap();
    let enroll = app
        .send(
            Request::post("/v1/enroll")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({"code": issued.code, "host": "pixel", "purpose": "operator"})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await;
    let token = serde_json::from_str::<serde_json::Value>(&enroll.body).unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string();
    let api = app
        .send(
            Request::get("/v1/operator/board")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(api.status, StatusCode::OK, "{}", api.body);
    let board: serde_json::Value = serde_json::from_str(&api.body).unwrap();
    for column in board["columns"].as_array().unwrap() {
        let status = column["status"].as_str().unwrap();
        let titles: Vec<String> = ["requested", "cards", "gated"]
            .iter()
            .flat_map(|lane| column[lane].as_array().unwrap().clone())
            .map(|c| c["task"]["title"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(classic(status), titles, "{status}");
    }
    assert_eq!(classic("open"), ["parent open", "plain open"]);
    assert_eq!(classic("delivering"), ["merge low", "working high"]);
}
