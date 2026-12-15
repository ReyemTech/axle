//! Advisory file reservations in the UI: the task page's Paths panel with its Overlaps list,
//! the "overlaps N" chip on detailed and compact board cards, and the history entry.

use super::*;

async fn declare(app: &App, by: &Resolved, id: TaskId, paths: &[&str]) {
    let paths: Vec<String> = paths.iter().map(|s| s.to_string()).collect();
    app.state.tasks.declare_paths(by, id, &paths).await.unwrap();
}

#[tokio::test]
async fn the_task_page_lists_paths_and_links_overlapping_tasks() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let b = app.agent(INFRA, "linux", "codex").await;
    let mine = app.task(&a, "Store rework", None).await;
    let theirs = app.task(&b, "<b>Sqlite</b> fix", None).await;
    let unrelated = app.task(&b, "Docs pass", None).await;

    // No declared paths: no panel.
    let page = app
        .get(&format!("/ui/tasks/{}", mine.id), Some(&cookie))
        .await;
    assert!(select_texts(&page, "#paths").is_empty());

    app.claim(&a, mine.id).await;
    app.claim(&b, theirs.id).await;
    app.claim(&b, unrelated.id).await;
    declare(&app, &a, mine.id, &["src/store/**", "tests/ui.rs"]).await;
    declare(&app, &b, theirs.id, &["src/store/sqlite/tasks.rs"]).await;
    declare(&app, &b, unrelated.id, &["docs/**"]).await;

    let page = app
        .get(&format!("/ui/tasks/{}", mine.id), Some(&cookie))
        .await;
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(
        select_texts(&page, "#paths .path-list code"),
        ["src/store/**", "tests/ui.rs"]
    );
    let rows = select_texts(&page, "#paths .overlap");
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(rows[0].contains("src/store/sqlite/tasks.rs"), "{rows:?}");
    assert!(rows[0].contains("overlaps yours"), "{rows:?}");
    assert!(rows[0].contains("src/store/**"), "{rows:?}");
    assert!(rows[0].contains("held by"), "{rows:?}");
    // The overlapping task is linked; its agent-written title is escaped.
    let html = page.html();
    let link = Selector::parse(&format!("#paths a[href=\"/ui/tasks/{}\"]", theirs.id)).unwrap();
    assert_eq!(html.select(&link).count(), 1);
    assert!(!page.body.contains("<b>Sqlite</b>"));
    // The history names the declaration.
    assert!(page.text().contains("paths declared"), "history entry");

    // Once the other task is done, the overlap is gone.
    app.complete(&b, theirs.id).await;
    let page = app
        .get(&format!("/ui/tasks/{}", mine.id), Some(&cookie))
        .await;
    assert!(select_texts(&page, "#paths .overlap").is_empty());
    assert!(
        page.text()
            .contains("No other live task in this project reserves an overlapping path")
    );
}

#[tokio::test]
async fn board_cards_show_an_overlaps_chip_with_its_word() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let b = app.agent(INFRA, "linux", "codex").await;
    let one = app.task(&a, "One", None).await;
    let two = app.task(&b, "Two", None).await;
    let three = app.task(&b, "Three", None).await;
    for (by, t) in [(&a, &one), (&b, &two), (&b, &three)] {
        app.claim(by, t.id).await;
    }
    declare(&app, &a, one.id, &["src/**"]).await;
    declare(&app, &b, two.id, &["src/a.rs"]).await;
    declare(&app, &b, three.id, &["docs/**"]).await;

    let chip = |page: &Page, id: TaskId| {
        select_texts(page, &format!("#task-{id} .chip[data-chip=\"overlaps\"]"))
    };
    let page = app.get("/ui/board", Some(&cookie)).await;
    assert_eq!(chip(&page, one.id), ["overlaps 1"]);
    assert_eq!(chip(&page, two.id), ["overlaps 1"]);
    assert!(chip(&page, three.id).is_empty());

    let set = app
        .get("/ui/board/density?set=compact", Some(&cookie))
        .await;
    let both = format!("{cookie}; {}", cookie_pair(&set.set_cookie.unwrap()));
    let page = app.get("/ui/board", Some(&both)).await;
    assert_eq!(chip(&page, one.id), ["overlaps 1"]);
    assert!(chip(&page, three.id).is_empty());
    // The chip explains itself in words.
    let html = page.html();
    let sel = Selector::parse(&format!("#task-{} .chip[data-chip=\"overlaps\"]", one.id)).unwrap();
    let title = html
        .select(&sel)
        .next()
        .unwrap()
        .value()
        .attr("title")
        .unwrap()
        .to_string();
    assert!(
        title.contains("1 other live task in this project"),
        "{title}"
    );

    // The card fragment agrees.
    let page = app
        .get(&format!("/ui/tasks/{}/card", two.id), Some(&cookie))
        .await;
    assert_eq!(chip(&page, two.id), ["overlaps 1"]);
}

#[tokio::test]
async fn pr_paths_show_labelled_as_from_the_pr() {
    use axle::domain::{DeliveryStage, PrState};
    const WEB: &str = "github.com/acme/web";
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(WEB, "mac", "claude-code").await;
    let b = app.agent(WEB, "linux", "codex").await;
    let project = app
        .state
        .store
        .get_project(a.agent.project_id.unwrap())
        .await
        .unwrap()
        .unwrap();
    app.state
        .delivery
        .set_stages(&project, vec![DeliveryStage::InPr, DeliveryStage::Merged])
        .await
        .unwrap();
    let shipped = app.task(&a, "Ship it", None).await;
    app.claim(&a, shipped.id).await;
    app.state
        .delivery
        .link_pr(
            Caller::Agent(&a),
            shipped.id,
            "https://github.com/acme/web/pull/12",
        )
        .await
        .unwrap();
    app.state
        .store
        .update_pr_snapshot(
            &axle::store::PrSnapshot {
                repo: "acme/web".into(),
                number: 12,
                state: PrState::Open,
                title: "Change 12".into(),
                head_ref: "feat/x".into(),
                head_sha: "aa1".into(),
                base_ref: "main".into(),
                default_branch: Some("main".into()),
                merged_at: None,
                merge_commit_sha: None,
                mergeable: None,
                opened_at: None,
            },
            app.state.clock.now(),
        )
        .await
        .unwrap();
    let pr = app.state.store.task_pr(shipped.id).await.unwrap().unwrap();
    let files = ["src/lib.rs".to_string(), "docs/x.md".to_string()];
    let applied = app
        .state
        .delivery
        .apply_pr_files(&shipped, &pr, "aa1", &files, false, true)
        .await
        .unwrap();
    assert!(applied);
    let other = app.task(&b, "Lib work", None).await;
    app.claim(&b, other.id).await;
    declare(&app, &b, other.id, &["src/**"]).await;

    // The PR's task lists its files under the PR.
    let page = app
        .get(&format!("/ui/tasks/{}", shipped.id), Some(&cookie))
        .await;
    assert_eq!(
        select_texts(&page, "#paths [data-source=\"pr\"] .path-list code"),
        ["docs/x.md", "src/lib.rs"]
    );
    let summary = select_texts(&page, "#paths [data-source=\"pr\"] summary");
    assert!(summary[0].contains("From PR #12"), "{summary:?}");
    assert!(select_texts(&page, "#paths [data-source=\"declared\"]").is_empty());
    assert!(page.text().contains("pr paths"), "history entry");

    // The other task's overlap row says the paths are in the PR.
    let page = app
        .get(&format!("/ui/tasks/{}", other.id), Some(&cookie))
        .await;
    let rows = select_texts(&page, "#paths .overlap");
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(rows[0].contains("in PR #12"), "{rows:?}");
    assert!(rows[0].contains("src/lib.rs"), "{rows:?}");
    assert!(!rows[0].contains("docs/x.md"), "{rows:?}");
    let card = app
        .get(&format!("/ui/tasks/{}/card", other.id), Some(&cookie))
        .await;
    assert_eq!(
        select_texts(
            &card,
            &format!("#task-{} .chip[data-chip=\"overlaps\"]", other.id)
        ),
        ["overlaps 1"]
    );
}
