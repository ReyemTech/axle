//! The board's Queue view: open tasks grouped by priority in pick order with their reasons,
//! and ranking a task within its priority (drag's POST, Move up / Move down, Clear rank).

use super::*;
use axle::domain::Priority;
use sha2::{Digest, Sha256};

fn sel(css: &str) -> Selector {
    Selector::parse(css).unwrap()
}

/// Each group's id and its rows' titles, top to bottom.
fn groups(page: &Page) -> Vec<(String, Vec<String>)> {
    let doc = page.html();
    doc.select(&sel(".queue-group"))
        .map(|g| {
            let titles = g
                .select(&sel(".queue-title"))
                .map(|a| a.text().collect::<String>())
                .collect();
            (g.value().attr("id").unwrap().to_string(), titles)
        })
        .collect()
}

/// The reason shown on the row titled `title`.
fn reason(page: &Page, title: &str) -> String {
    let doc = page.html();
    doc.select(&sel(".queue-row"))
        .find(|r| {
            r.select(&sel(".queue-title"))
                .any(|a| a.text().collect::<String>() == title)
        })
        .and_then(|r| r.select(&sel(".queue-reason")).next())
        .map(|e| e.text().collect())
        .unwrap_or_default()
}

/// The hidden fields of the form whose button is `data-queue-key="<task>:<what>"`.
fn rank_form(page: &Page, task: TaskId, what: &str) -> Option<Vec<(String, String)>> {
    let doc = page.html();
    let key = format!("{task}:{what}");
    doc.select(&sel("form"))
        .find(|f| {
            f.select(&sel("button[data-queue-key]"))
                .any(|b| b.value().attr("data-queue-key") == Some(key.as_str()))
        })
        .map(|f| {
            f.select(&sel("input[type=hidden]"))
                .map(|i| {
                    (
                        i.value().attr("name").unwrap().to_string(),
                        i.value().attr("value").unwrap_or("").to_string(),
                    )
                })
                .collect()
        })
}

async fn three(app: &App) -> (Task, Task, Task) {
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    let old = app.task(&a, "old normal", None).await;
    app.clock.advance(time::Duration::minutes(1));
    let new = app.task(&a, "new normal", None).await;
    let high = app.task(&a, "high one", None).await;
    app.state
        .tasks
        .set_priority(Caller::Human, high.id, Priority::High)
        .await
        .unwrap();
    (old, new, high)
}

#[tokio::test]
async fn queue_groups_open_tasks_in_pick_order_with_reasons() {
    let app = app().await;
    let cookie = app.login().await;
    let (old, new, _) = three(&app).await;
    let page = app.get("/ui/board/queue", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(
        groups(&page),
        [
            ("queue-high".to_string(), vec!["high one".to_string()]),
            (
                "queue-normal".to_string(),
                vec!["old normal".to_string(), "new normal".to_string()]
            ),
        ]
    );
    assert_eq!(reason(&page, "high one"), "high priority");
    assert_eq!(reason(&page, "old normal"), "oldest open");
    // The first row has no Move up, the last no Move down; nothing ranked, no Clear rank.
    assert!(rank_form(&page, old.id, "up").is_none());
    assert!(rank_form(&page, old.id, "down").is_some());
    assert!(rank_form(&page, new.id, "down").is_none());
    assert!(rank_form(&page, new.id, "clear").is_none());
    // Each move button names its task.
    assert!(
        page.attrs("button[data-queue-key]", "aria-label")
            .contains(&"Move up: new normal".to_string())
    );
    // A ranked task comes before the unranked, and says why.
    app.state
        .store
        .set_task_ranks(&[(new.id, Some("V".into()))], &[], None)
        .await
        .unwrap();
    let page = app.get("/ui/board/queue", Some(&cookie)).await;
    assert_eq!(groups(&page)[1].1, ["new normal", "old normal"]);
    assert_eq!(reason(&page, "new normal"), "ranked by hand");
    assert!(rank_form(&page, new.id, "clear").is_some());
    // One project's Queue keeps it in its links; every project is an explicit blank filter.
    let project = new.project_id;
    let scoped = app
        .get(&format!("/ui/board/queue?project={project}"), Some(&cookie))
        .await;
    assert!(
        scoped
            .attrs("nav[aria-label='Board view'] a", "href")
            .contains(&format!("/ui/board?project={project}"))
    );
    assert!(
        page.attrs("nav[aria-label='Board view'] a", "href")
            .contains(&"/ui/board?project=".to_string())
    );
    // The board links the Queue, keeping its project filter.
    let board = app.get("/ui/board", Some(&cookie)).await;
    assert!(
        board
            .attrs("nav[aria-label='Board view'] a", "href")
            .contains(&"/ui/board/queue?project=".to_string()),
        "{}",
        board.body
    );
}

#[tokio::test]
async fn rank_post_reorders_and_rerenders_the_group() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let (old, new, _) = three(&app).await;
    let post = |fields: Vec<(&'static str, String)>, csrf: Option<&str>| {
        let mut body: Vec<(&str, String)> = Vec::new();
        if let Some(c) = csrf {
            body.push(("csrf", c.to_string()));
        }
        body.extend(fields);
        Request::post(format!("/ui/tasks/{}/rank", new.id))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(header::COOKIE, &cookie)
            .header("hx-request", "true")
            .body(Body::from(serde_urlencoded::to_string(&body).unwrap()))
            .unwrap()
    };
    // Without the CSRF token: refused, nothing moves.
    let refused = app
        .send(post(vec![("before", old.id.to_string())], None))
        .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert_eq!(
        app.state
            .store
            .get_task(new.id)
            .await
            .unwrap()
            .unwrap()
            .rank,
        None
    );

    // Dropped above the old one: the group comes back re-rendered, in the new order, and
    // other open Queues hear of it.
    let mut events = app.state.bus.subscribe();
    let frag = app
        .send(post(
            vec![
                ("after", String::new()),
                ("before", old.id.to_string()),
                ("project", String::new()),
            ],
            Some(&csrf),
        ))
        .await;
    assert_eq!(frag.status, StatusCode::OK, "{}", frag.body);
    assert_eq!(
        groups(&frag),
        [(
            "queue-normal".to_string(),
            vec!["new normal".to_string(), "old normal".to_string()]
        )]
    );
    assert!(frag.body.contains("hx-swap-oob"), "{}", frag.body);
    // The answer holds what the forms target (`#queue-normal`), not the refresh region.
    let page = app.get("/ui/board/queue", Some(&cookie)).await;
    let targets = page.attrs("form[hx-post]", "hx-target");
    assert!(
        targets.contains(&"#queue-normal".to_string()),
        "{targets:?}"
    );
    assert_eq!(frag.attrs("section#queue-normal", "id"), ["queue-normal"]);
    assert!(!frag.body.contains("queue-groups"), "{}", frag.body);
    let mut heard = false;
    while let Ok(e) = events.try_recv() {
        heard |= e == axle::events::Event::QueueRanked { ranked: new.id };
    }
    assert!(heard, "QueueRanked published");
    assert!(
        frag.body
            .contains("Moved “new normal”: now 1 of 2 in normal priority."),
        "{}",
        frag.body
    );
    assert!(
        app.state
            .store
            .get_task(new.id)
            .await
            .unwrap()
            .unwrap()
            .rank
            .is_some()
    );
    // A neighbour that is not in the group: the queue changed, a toast, nothing swapped.
    let stale = app
        .send(post(
            vec![("after", TaskId::new().to_string())],
            Some(&csrf),
        ))
        .await;
    assert_eq!(stale.status, StatusCode::OK);
    assert!(stale.body.is_empty(), "{}", stale.body);
}

#[tokio::test]
async fn move_up_move_down_and_clear_rank_without_script() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let (old, new, _) = three(&app).await;
    let submit = |page: Page, task: TaskId, what: &'static str| {
        let csrf = csrf.clone();
        let cookie = cookie.clone();
        let app = &app;
        async move {
            let fields = rank_form(&page, task, what).unwrap_or_else(|| panic!("{what}"));
            let fields: Vec<(&str, &str)> = fields
                .iter()
                .filter(|(k, _)| k != "csrf")
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            let res = app
                .post_form(
                    &format!("/ui/tasks/{task}/rank"),
                    Some(&cookie),
                    &form(&csrf, &fields),
                )
                .await;
            assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
            assert_eq!(res.location.as_deref(), Some("/ui/board/queue?project="));
            app.get("/ui/board/queue", Some(&cookie)).await
        }
    };
    let page = app.get("/ui/board/queue", Some(&cookie)).await;
    let page = submit(page, new.id, "up").await;
    assert_eq!(groups(&page)[1].1, ["new normal", "old normal"]);
    // Move the old one up past it: both ranked now, in the new order.
    let page = submit(page, old.id, "up").await;
    assert_eq!(groups(&page)[1].1, ["old normal", "new normal"]);
    let page = submit(page, old.id, "down").await;
    assert_eq!(groups(&page)[1].1, ["new normal", "old normal"]);
    // Clear rank: back among the unranked, oldest first.
    let page = submit(page, new.id, "clear").await;
    assert_eq!(
        app.state
            .store
            .get_task(new.id)
            .await
            .unwrap()
            .unwrap()
            .rank,
        None
    );
    assert_eq!(reason(&page, "new normal"), "oldest open");
    // A done task is not ranked.
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    let done = app.task(&a, "finished", None).await;
    app.complete(&a, done.id).await;
    let res = app
        .post_form(
            &format!("/ui/tasks/{}/rank", done.id),
            Some(&cookie),
            &form(&csrf, &[]),
        )
        .await;
    assert_eq!(res.status, StatusCode::CONFLICT, "{}", res.body);
}

#[tokio::test]
async fn queue_keeps_the_csp_and_ships_the_vendored_sortable() {
    let app = app().await;
    let cookie = app.login().await;
    let csp = |path: &'static str| {
        let cookie = cookie.clone();
        let app = &app;
        async move {
            let res = app
                .router
                .clone()
                .oneshot(
                    Request::get(path)
                        .header(header::COOKIE, cookie)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            res.headers()[header::CONTENT_SECURITY_POLICY]
                .to_str()
                .unwrap()
                .to_string()
        }
    };
    let queue = csp("/ui/board/queue").await;
    assert_eq!(queue, csp("/ui/board").await);
    assert!(queue.contains("script-src 'self';"), "{queue}");
    // No inline script or style on the page.
    let page = app.get("/ui/board/queue", Some(&cookie)).await;
    assert!(
        page.html()
            .select(&sel("script:not([src]), style, [style]"))
            .next()
            .is_none()
    );
    // Both scripts are linked, hashed.
    let scripts = page.attrs("script[src]", "src");
    for f in ["sortable.min.js", "queue.js"] {
        assert!(scripts.contains(&axle::ui::assets::url(f)), "{scripts:?}");
    }
    // The embedded SortableJS is the pinned, checksummed file; its licence is vendored, not served.
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(root.join("static/vendor.json")).unwrap())
            .unwrap();
    let entry = &manifest["sortablejs"];
    assert_eq!(entry["version"], entry["vendoredVersion"]);
    for file in ["sortable.min.js", "sortable.LICENSE"] {
        let bytes = std::fs::read(root.join("static").join(file)).unwrap();
        assert_eq!(
            entry["files"][file].as_str().unwrap(),
            Sha256::digest(&bytes)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>(),
            "{file}"
        );
    }
    let served = app.get("/ui/static/sortable.min.js", None).await;
    assert_eq!(served.status, StatusCode::OK);
    assert!(served.body.starts_with("/*! Sortable 1.15.7"));
    let licence = app.get("/ui/static/sortable.LICENSE", None).await;
    assert_eq!(licence.status, StatusCode::NOT_FOUND);
    // The Queue's styles use the theme tokens only, so both themes carry them.
    let css = std::fs::read_to_string(root.join("static/app.css")).unwrap();
    let queue_css = &css[css.find("queue view").unwrap()..];
    assert!(!queue_css.contains('#'), "{queue_css}");
}

#[tokio::test]
async fn a_move_next_to_an_unblocker_lands_where_it_was_dropped() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_for(&app, &cookie).await;
    let (_old, _new, _) = three(&app).await;
    let a = app.agent(WEB_APP, "mac", "claude-code").await;
    app.clock.advance(time::Duration::minutes(1));
    let parent = app.task(&a, "parent", None).await;
    // Its parent waits on the child: the child leads the group whatever the ranks.
    let child = app.task(&a, "child", Some(parent.id)).await;
    let page = app.get("/ui/board/queue", Some(&cookie)).await;
    assert_eq!(
        groups(&page)[1].1,
        ["child", "old normal", "new normal", "parent"]
    );
    assert_eq!(reason(&page, "child"), "unblocks 1 task");
    // Dropped between the child and the oldest: it goes first among the rest.
    let rows = page.attrs("[data-queue-row]", "data-queue-row");
    let res = app
        .post_form(
            &format!("/ui/tasks/{}/rank", parent.id),
            Some(&cookie),
            &form(
                &csrf,
                &[("after", &child.id.to_string()), ("before", &rows[2])],
            ),
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let page = app.get("/ui/board/queue", Some(&cookie)).await;
    assert_eq!(
        groups(&page)[1].1,
        ["child", "parent", "old normal", "new normal"]
    );
}

#[tokio::test]
async fn the_queue_refreshes_live_like_the_board() {
    let app = app().await;
    let cookie = app.login().await;
    three(&app).await;
    let board = app.get("/ui/board", Some(&cookie)).await;
    let board_trigger = board.attrs("#columns", "hx-trigger").pop().unwrap();
    let page = app.get("/ui/board/queue", Some(&cookie)).await;
    let trigger = page
        .attrs("#queue-groups", "hx-trigger")
        .pop()
        .expect("live region");
    // The board's SSE event and debounce, and its periodic re-read.
    assert!(
        board_trigger.starts_with(&trigger),
        "{board_trigger} / {trigger}"
    );
    assert_eq!(trigger, "sse:board delay:300ms, every 60s");
    assert_eq!(
        page.attrs("#queue-groups", "hx-get"),
        ["/ui/board/queue?project=&classic=1"]
    );
    assert_eq!(page.attrs("#queue-groups", "hx-select"), ["#queue-groups"]);
    assert_eq!(page.attrs("#queue-groups", "hx-swap"), ["outerHTML"]);
    // Its select and swap stay off the rank forms and task links inside it: each form names
    // its own target, the group the rank POST answers with.
    assert_eq!(page.attrs("#queue-groups", "hx-disinherit"), ["*"]);
    for form in page.html().select(&sel("#queue-groups form[hx-post]")) {
        let target = form.value().attr("hx-target").expect("own target");
        assert!(target.starts_with("#queue-"), "{target}");
        assert_eq!(form.value().attr("hx-swap"), Some("outerHTML"));
        assert_eq!(form.value().attr("hx-select"), None);
    }
    // Every group sits inside it; the status region stays outside, so it keeps announcing.
    let doc = page.html();
    assert_eq!(doc.select(&sel("#queue-groups .queue-group")).count(), 2);
    assert_eq!(doc.select(&sel("#queue-groups #queue-status")).count(), 0);
    assert_eq!(doc.select(&sel("#queue-status")).count(), 1);
}

// Filter this page (static/app.js applySearch) hides queue rows by text and a priority group
// with its last row: rows are `data-nav`, groups `data-filter-group`.
#[tokio::test]
async fn filter_this_page_reaches_queue_rows() {
    let app = app().await;
    let cookie = app.login().await;
    three(&app).await;
    let page = app.get("/ui/board/queue", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(page.attrs(".queue-row[data-nav]", "id").len(), 3);
    assert_eq!(
        page.attrs(".queue-group[data-filter-group]", "data-filter-group"),
        ["queue-high", "queue-normal"]
    );
    assert_eq!(
        page.attrs("[data-filter-empty=search][hidden]", "class")
            .len(),
        1
    );
}
