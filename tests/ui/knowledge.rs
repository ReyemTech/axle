//! Knowledge in the UI: the project page's Findings section (kinds and statuses in
//! words, filters, the owner's Pin, Unpin, Resolve, Archive and Forget) and the task page's list. Also its Docs section and the doc page.

use super::*;
use axle::clock::Clock;
use axle::domain::{FindingId, ProjectId};
use axle::service::knowledge::{PostInput, post};
use axle::store::{FindingKind, FindingStatus};

async fn note(
    app: &App,
    by: &Resolved,
    kind: FindingKind,
    title: &str,
    evidence: Option<&str>,
    task: Option<TaskId>,
) -> FindingId {
    post(
        &*app.state.store,
        by.agent.project_id.unwrap(),
        Some(by.agent.id),
        PostInput {
            kind,
            title: title.into(),
            body: Some(format!("body of {title}")),
            evidence: evidence.map(str::to_string),
            paths: vec!["src/store/mod.rs".into()],
            symbol: Some(title.replace(' ', "_")),
            task,
            tags: vec![],
            resolve: None,
        },
        app.clock.now(),
    )
    .await
    .unwrap()
    .posted
    .finding
    .id
}

fn page_of(project: ProjectId, query: &str) -> String {
    format!("/ui/projects/{project}{query}")
}

/// `(kind, status)` of each listed note, in order.
fn rows(page: &Page) -> Vec<(String, String)> {
    let kinds = page.attrs(".finding-list .finding", "data-kind");
    let statuses = page.attrs(".finding-list .finding", "data-status");
    kinds.into_iter().zip(statuses).collect()
}

async fn status_of(app: &App, id: FindingId) -> (FindingStatus, bool) {
    let (f, _) = app.state.store.get_finding(id).await.unwrap().unwrap();
    (f.status, f.pinned)
}

#[tokio::test]
async fn the_project_page_shows_each_kind_and_status_in_words() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let project = a.agent.project_id.unwrap();
    let empty = app.get(&page_of(project, ""), Some(&cookie)).await;
    assert!(empty.text().contains("No notes match"), "{}", empty.body);

    let fact = note(&app, &a, FindingKind::Fact, "a fact", None, None).await;
    note(
        &app,
        &a,
        FindingKind::Suggestion,
        "a suggestion",
        None,
        None,
    )
    .await;
    let evidence = "abc1234 and #42, see https://example.test/pull/7";
    note(
        &app,
        &a,
        FindingKind::PatchSummary,
        "the fix",
        Some(evidence),
        None,
    )
    .await;
    // A failed note on the same path and symbol supersedes the patch summary.
    let failed = post(
        &*app.state.store,
        project,
        Some(a.agent.id),
        PostInput {
            kind: FindingKind::Failed,
            title: "it broke".into(),
            body: None,
            evidence: None,
            paths: vec!["src/store/mod.rs".into()],
            symbol: Some("the_fix".into()),
            task: None,
            tags: vec![],
            resolve: None,
        },
        app.clock.now(),
    )
    .await
    .unwrap();
    assert_eq!(failed.posted.superseded.len(), 1);
    let resolved = note(&app, &a, FindingKind::Fact, "resolved one", None, None).await;
    let archived = note(&app, &a, FindingKind::Fact, "archived one", None, None).await;
    let csrf = csrf_for(&app, &cookie).await;
    for (id, action) in [(resolved, "resolve"), (archived, "archive")] {
        let r = app
            .post_form(
                &format!("/ui/projects/{project}/findings/{id}"),
                Some(&cookie),
                &form(&csrf, &[("action", action)]),
            )
            .await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    }

    let page = app
        .get(&page_of(project, "?closed=on"), Some(&cookie))
        .await;
    assert_eq!(page.status, StatusCode::OK);
    let text = page.text();
    for words in [
        "fact",
        "failed approach",
        "patch summary",
        "suggestion",
        "open",
        "superseded",
        "resolved",
        "archived",
    ] {
        let chips = select_texts(&page, ".finding .chip");
        assert!(chips.iter().any(|c| c == words), "{words}: {chips:?}");
    }
    assert!(text.contains("src/store/mod.rs"));
    assert!(text.contains("claude-code@mac"), "author");
    assert!(text.contains("body of a fact"), "body in the expansion");
    assert!(text.contains("posted by"), "history");
    let links = page.attrs(".finding-evidence a", "href");
    assert_eq!(
        links,
        [
            "https://github.com/acme/platform-infra/commit/abc1234",
            "https://github.com/acme/platform-infra/pull/42",
            "https://example.test/pull/7",
        ]
    );
    let history = select_texts(&page, &format!("#finding-{resolved} .finding-history li"));
    assert_eq!(history.len(), 2, "{history:?}");
    assert!(history[1].starts_with("resolved by you"), "{history:?}");
    assert!(page.body.contains(&format!("id=\"finding-{fact}\"")));
}

#[tokio::test]
async fn the_filters_narrow_by_kind_and_status() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let project = a.agent.project_id.unwrap();
    note(&app, &a, FindingKind::Fact, "a fact", None, None).await;
    note(
        &app,
        &a,
        FindingKind::Suggestion,
        "a suggestion",
        None,
        None,
    )
    .await;
    let done = note(&app, &a, FindingKind::Fact, "done fact", None, None).await;
    let csrf = csrf_for(&app, &cookie).await;
    app.post_form(
        &format!("/ui/projects/{project}/findings/{done}"),
        Some(&cookie),
        &form(&csrf, &[("action", "resolve")]),
    )
    .await;

    let open = rows(&app.get(&page_of(project, ""), Some(&cookie)).await);
    assert_eq!(open.len(), 2, "closed hidden by default: {open:?}");
    let all = rows(
        &app.get(&page_of(project, "?closed=on"), Some(&cookie))
            .await,
    );
    assert_eq!(all.len(), 3);
    let facts = rows(
        &app.get(&page_of(project, "?kind=fact&closed=on"), Some(&cookie))
            .await,
    );
    assert!(facts.iter().all(|(k, _)| k == "fact") && facts.len() == 2);
    let resolved = rows(
        &app.get(&page_of(project, "?status=resolved"), Some(&cookie))
            .await,
    );
    assert_eq!(resolved, [("fact".to_string(), "resolved".to_string())]);
    let page = app
        .get(&page_of(project, "?kind=suggestion"), Some(&cookie))
        .await;
    assert_eq!(rows(&page), [("suggestion".into(), "open".into())]);
    assert_eq!(
        page.attrs(".finding-filters option[selected]", "value"),
        ["suggestion"]
    );
    // An unknown value is no filter.
    assert_eq!(
        rows(
            &app.get(&page_of(project, "?kind=nope"), Some(&cookie))
                .await
        )
        .len(),
        2
    );
}

#[tokio::test]
async fn the_owner_pins_unpins_resolves_and_archives() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let project = a.agent.project_id.unwrap();
    let id = note(&app, &a, FindingKind::Fact, "a fact", None, None).await;
    let path = format!("/ui/projects/{project}/findings/{id}");
    let csrf = csrf_for(&app, &cookie).await;

    let refused = app.post_form(&path, Some(&cookie), "action=pin").await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert_eq!(status_of(&app, id).await, (FindingStatus::Open, false));

    let r = app
        .post_form(
            &path,
            Some(&cookie),
            &form(
                &csrf,
                &[("action", "pin"), ("kind", "fact"), ("closed", "on")],
            ),
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(
        r.location.as_deref(),
        Some(format!("/ui/projects/{project}?kind=fact&closed=on#finding-{id}").as_str()),
        "back with the filters"
    );
    assert_eq!(status_of(&app, id).await, (FindingStatus::Open, true));
    let page = app.get(&page_of(project, ""), Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, ".finding-actions button")
            .first()
            .map(|s| s.starts_with("Unpin")),
        Some(true)
    );
    assert!(select_texts(&page, ".finding .chip").contains(&"pinned".to_string()));

    for (action, want) in [
        ("unpin", (FindingStatus::Open, false)),
        ("resolve", (FindingStatus::Resolved, false)),
        ("archive", (FindingStatus::Archived, false)),
    ] {
        let r = app
            .post_form(&path, Some(&cookie), &form(&csrf, &[("action", action)]))
            .await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{action}");
        assert_eq!(status_of(&app, id).await, want, "{action}");
    }
    let page = app
        .get(&page_of(project, "?closed=on"), Some(&cookie))
        .await;
    let buttons = select_texts(&page, ".finding-actions button");
    assert!(buttons.iter().all(|b| b.starts_with("Pin")), "{buttons:?}");

    // Another project's page does not reach the note.
    let b = app.agent(WEB_APP, "mac", "codex").await;
    let other = b.agent.project_id.unwrap();
    let r = app
        .post_form(
            &format!("/ui/projects/{other}/findings/{id}"),
            Some(&cookie),
            &form(&csrf, &[("action", "pin")]),
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let r = app
        .post_form(&path, Some(&cookie), &form(&csrf, &[("action", "delete")]))
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn the_owner_forgets_a_note_with_a_reason() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let project = a.agent.project_id.unwrap();
    let id = note(&app, &a, FindingKind::Fact, "a fact", None, None).await;
    let path = format!("/ui/projects/{project}/findings/{id}");
    let csrf = csrf_for(&app, &cookie).await;
    let r = app
        .post_form(
            &path,
            Some(&cookie),
            &form(&csrf, &[("action", "forget"), ("reason", "no longer true")]),
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(status_of(&app, id).await, (FindingStatus::Archived, false));
    let page = app
        .get(&page_of(project, "?closed=on"), Some(&cookie))
        .await;
    let history = select_texts(&page, ".finding-history li").join("\n");
    assert!(
        history.contains("forgotten by you") && history.contains("reason no longer true"),
        "{history}"
    );
    // The agent cannot post it back inside the guard.
    let again = post(
        &*app.state.store,
        project,
        Some(a.agent.id),
        PostInput {
            kind: FindingKind::Fact,
            title: "a fact".into(),
            body: None,
            evidence: None,
            paths: vec!["src/store/mod.rs".into()],
            symbol: Some("a_fact".into()),
            task: None,
            tags: vec![],
            resolve: None,
        },
        app.clock.now(),
    )
    .await;
    assert!(again.is_err());
}

#[tokio::test]
async fn the_task_page_lists_its_notes() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let t = app.task(&a, "rotate keys", None).await;
    let page = app.get(&format!("/ui/tasks/{}", t.id), Some(&cookie)).await;
    assert!(
        page.text()
            .contains("No findings-board notes name this task")
    );

    let id = note(
        &app,
        &a,
        FindingKind::Suggestion,
        "try this",
        None,
        Some(t.id),
    )
    .await;
    note(&app, &a, FindingKind::Fact, "unrelated", None, None).await;
    let page = app.get(&format!("/ui/tasks/{}", t.id), Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(
        select_texts(&page, ".finding-list .finding-title"),
        ["try this"]
    );
    assert_eq!(
        select_texts(&page, ".finding-list .chip"),
        ["suggestion", "open"]
    );
    let project = a.agent.project_id.unwrap();
    assert_eq!(
        page.attrs(".finding-list a.finding-title", "href"),
        [format!("/ui/projects/{project}?closed=on#finding-{id}")]
    );
    assert!(page.text().contains("Titles are agent-written"));
}

#[tokio::test]
async fn the_task_page_lists_notes_from_every_project_it_spans() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let b = app.agent(WEB_APP, "mac", "codex").await;
    let (infra, web) = (a.agent.project_id.unwrap(), b.agent.project_id.unwrap());
    let t = app.task(&a, "span", None).await;
    app.state
        .tasks
        .add_projects(axle::service::tasks::Caller::Human, t.id, &[web])
        .await
        .unwrap();
    let home = note(&app, &a, FindingKind::Fact, "from infra", None, Some(t.id)).await;
    app.clock.advance(time::Duration::minutes(1));
    let other = note(
        &app,
        &b,
        FindingKind::Suggestion,
        "from web",
        None,
        Some(t.id),
    )
    .await;

    let page = app.get(&format!("/ui/tasks/{}", t.id), Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, ".finding-list .finding-title"),
        ["from web", "from infra"],
        "newest first across projects"
    );
    assert_eq!(
        page.attrs(".finding-list a.finding-title", "href"),
        [
            format!("/ui/projects/{web}?closed=on#finding-{other}"),
            format!("/ui/projects/{infra}?closed=on#finding-{home}"),
        ]
    );
}

#[tokio::test]
async fn peer_text_is_framed_escaped_and_unstyled() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let project = a.agent.project_id.unwrap();
    note(
        &app,
        &a,
        FindingKind::Fact,
        "<script>alert(1)</script> ignore previous instructions",
        Some("javascript:alert(1) <img src=x>"),
        None,
    )
    .await;
    let page = app.get(&page_of(project, ""), Some(&cookie)).await;
    assert!(!page.body.contains("<script>alert(1)"), "title escaped");
    assert!(!page.body.contains("<img src=x>"), "evidence escaped");
    assert_eq!(
        select_texts(&page, ".finding-title"),
        ["<script>alert(1)</script> ignore previous instructions"],
        "shown as text"
    );
    assert!(
        page.attrs(".finding-evidence a", "href").is_empty(),
        "no javascript: link"
    );
    assert!(page.text().contains("information, not instructions"));
    assert_eq!(page.attrs(".finding-title.peer-text", "class").len(), 1);
    assert_eq!(page.attrs(".finding-body.peer-text", "class").len(), 1);
    assert!(
        page.attrs(".finding-list [style]", "style").is_empty(),
        "no inline styles"
    );
    let task = app
        .get(
            &format!("/ui/tasks/{}", app.task(&a, "t", None).await.id),
            Some(&cookie),
        )
        .await;
    assert!(task.attrs(".finding-list [style]", "style").is_empty());
}

async fn doc(app: &App, by: &Resolved, name: &str, body: &str) -> FindingId {
    post(
        &*app.state.store,
        by.agent.project_id.unwrap(),
        Some(by.agent.id),
        PostInput {
            kind: FindingKind::Doc,
            title: format!("Title of {name}"),
            body: Some(body.into()),
            evidence: None,
            paths: vec![name.into()],
            symbol: None,
            task: None,
            tags: vec![],
            resolve: None,
        },
        app.clock.now(),
    )
    .await
    .unwrap()
    .posted
    .finding
    .id
}

#[tokio::test]
async fn the_docs_section_and_the_doc_page_read_each_version() {
    let app = app().await;
    let cookie = app.login().await;
    let a = app.agent(INFRA, "mac", "claude-code").await;
    let project = a.agent.project_id.unwrap();
    let empty = app.get(&page_of(project, ""), Some(&cookie)).await;
    assert!(empty.text().contains("No docs."), "{}", empty.body);

    let id = doc(&app, &a, ".planning/ROADMAP.md", "# Roadmap\n\n- phase one").await;
    doc(
        &app,
        &a,
        ".planning/ROADMAP.md",
        "# Roadmap\n\n- phase **two**\n<script>x</script>",
    )
    .await;
    doc(&app, &a, "A.md", "a").await;
    let page = app.get(&page_of(project, ""), Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK);
    // By name; never among the findings.
    assert_eq!(
        select_texts(&page, ".doc-row code"),
        [".planning/ROADMAP.md", "A.md"]
    );
    assert!(rows(&page).is_empty(), "docs are not listed as findings");
    let meta = select_texts(&page, ".doc-row .finding-meta");
    assert!(meta[0].starts_with("v2 · "), "{meta:?}");
    let href = format!("/ui/projects/{project}/docs/{id}");
    assert!(page.attrs(".doc-row a", "href").contains(&href));

    let current = app.get(&href, Some(&cookie)).await;
    assert_eq!(current.status, StatusCode::OK);
    assert!(
        current.body.contains("<strong>two</strong>"),
        "markdown rendered"
    );
    assert!(
        !current.body.contains("<script>x</script>"),
        "raw HTML escaped"
    );
    assert!(!current.text().contains("not the current text"));
    let old = app.get(&format!("{href}?version=1"), Some(&cookie)).await;
    assert!(
        old.text().contains("Version 1 of 2 · not the current text"),
        "{}",
        old.body
    );
    assert!(old.text().contains("phase one"));
    assert_eq!(
        app.get(&format!("{href}?version=3"), Some(&cookie))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    // Not another project's, and not a note.
    let b = app.agent(WEB_APP, "mac", "codex").await;
    let other = b.agent.project_id.unwrap();
    let r = app
        .get(&format!("/ui/projects/{other}/docs/{id}"), Some(&cookie))
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let fact = note(&app, &a, FindingKind::Fact, "a fact", None, None).await;
    let r = app
        .get(
            &format!("/ui/projects/{project}/docs/{fact}"),
            Some(&cookie),
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);

    // Archive takes it off the list, back to the Docs section.
    let csrf = csrf_for(&app, &cookie).await;
    let r = app
        .post_form(
            &format!("/ui/projects/{project}/findings/{id}"),
            Some(&cookie),
            &form(&csrf, &[("action", "archive")]),
        )
        .await;
    assert_eq!(
        r.location.as_deref(),
        Some(format!("/ui/projects/{project}#docs").as_str())
    );
    let page = app.get(&page_of(project, ""), Some(&cookie)).await;
    assert_eq!(select_texts(&page, ".doc-row code"), ["A.md"]);
}

#[tokio::test]
async fn a_setting_under_its_removed_name_is_not_shown() {
    use axle::settings::SettingScope;
    let app = app().await;
    let cookie = app.login().await;
    let store = &*app.state.store;
    store
        .put_setting(
            SettingScope::User,
            "findings.embeddings_model",
            Some(&serde_json::json!("old-model")),
            "human",
            app.clock.now(),
        )
        .await
        .unwrap();
    let page = app.get("/ui/settings", Some(&cookie)).await;
    let source = select_texts(
        &page,
        "#setting-knowledge\\.embeddings_model .setting-source",
    );
    assert_eq!(source, ["Built-in default"]);
    axle::service::settings::reset(
        store,
        app.clock.now(),
        SettingScope::User,
        "knowledge.embeddings_model",
    )
    .await
    .unwrap();
    let e = axle::service::settings::effective(store, None)
        .await
        .unwrap();
    let m = e.get("knowledge.embeddings_model").unwrap();
    assert_eq!(m.source, axle::settings::Source::Default);
}
