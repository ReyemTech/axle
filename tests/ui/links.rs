//! Related links and moving a task under a parent.

use super::*;
use serde_json::json;

const EXTENSION_LINK_PR: &str = "https://github.com/acme/platform-infra/pull/12";

#[tokio::test]
async fn approved_registry_links_render_as_safe_task_and_pr_links() {
    use axle::store::{ConfigSnapshotWrite, ExtensionApprovalWrite, ExtensionRegistryWrite};
    let app = app().await;
    let cookie = app.login().await;
    let agent = app.agent(INFRA, "mac", "claude-code").await;
    let task = app.task(&agent, "Extension links", None).await;
    let project = agent.agent.project_id.unwrap();
    let registry = uuid::Uuid::new_v4();
    let commit = "b".repeat(40);
    app.state
        .store
        .put_extension_registry(&ExtensionRegistryWrite {
            id: registry,
            forge: "github".into(),
            host: "github.com".into(),
            repo: "acme/links".into(),
            commit_sha: Some(commit.clone()),
            rev: None,
            state: "active".into(),
            now: app.state.clock.now(),
        })
        .await
        .unwrap();
    app.state.store.put_config_snapshot(&ConfigSnapshotWrite {
        id: uuid::Uuid::new_v4(), project_id: None, source_id: Some(registry),
        commit_sha: commit, path: "axle-registry.toml".into(), blob_sha: None,
        parsed_json: Some(json!({"entries":[
            {"name":"acme.docs","version":"1","kind":"link","source":"https://docs.example/task","description":"Open documentation","checksum":"sha256:link"},
            {"name":"acme.help","version":"1","kind":"link","source":"https://docs.example/help","checksum":"sha256:help"}
        ]})),
        errors: json!([]), state: "valid".into(), created_at: app.state.clock.now(),
    }).await.unwrap();
    app.state
        .store
        .put_extension_approval(&ExtensionApprovalWrite {
            project_id: project.as_uuid(),
            registry_id: registry,
            name: "acme.docs".into(),
            version: "1".into(),
            checksum: "sha256:link".into(),
            permissions: json!([]),
            mode: "live".into(),
            state: "enabled".into(),
            now: app.state.clock.now(),
            clears_pin: false,
        })
        .await
        .unwrap();
    app.state
        .store
        .put_extension_approval(&ExtensionApprovalWrite {
            project_id: project.as_uuid(),
            registry_id: registry,
            name: "acme.help".into(),
            version: "1".into(),
            checksum: "sha256:help".into(),
            permissions: json!([]),
            mode: "live".into(),
            state: "enabled".into(),
            now: app.state.clock.now(),
            clears_pin: false,
        })
        .await
        .unwrap();
    app.claim(&agent, task.id).await;
    app.state
        .delivery
        .link_pr(Caller::Agent(&agent), task.id, EXTENSION_LINK_PR)
        .await
        .unwrap();

    let page = app
        .get(&format!("/ui/tasks/{}", task.id), Some(&cookie))
        .await;
    assert_eq!(page.status, StatusCode::OK);
    let doc = Html::parse_document(&page.body);
    let links = Selector::parse(".task-extension-links a").unwrap();
    let rendered: Vec<_> = doc.select(&links).collect();
    assert_eq!(rendered.len(), 4, "two task links and two PR-context links");
    assert_eq!(
        rendered[0].text().collect::<String>().trim(),
        "Open documentation (opens in a new tab)"
    );
    assert_eq!(
        rendered[0].value().attr("href"),
        Some("https://docs.example/task")
    );
    assert_eq!(rendered[0].value().attr("target"), Some("_blank"));
    assert_eq!(rendered[0].value().attr("rel"), Some("noopener noreferrer"));
    let fallback: Vec<_> = rendered
        .iter()
        .filter(|link| link.text().collect::<String>().trim() == "acme.help (opens in a new tab)")
        .collect();
    assert_eq!(
        fallback.len(),
        2,
        "the entry name labels both link contexts"
    );
    assert!(
        fallback
            .iter()
            .all(|link| { link.value().attr("href") == Some("https://docs.example/help") })
    );
}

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
        select_texts(&page, "#task-actions form[action$='/parent'] button"),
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

// ---------------------------------------------------------------- blocked-by

#[tokio::test]
async fn task_page_lists_dependencies_and_the_link_form_offers_both_kinds() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let schema = app.task(&infra, "Migrate the schema", None).await;
    let api = app.task(&infra, "Ship the api", None).await;
    let client = app.task(&infra, "Build the client", None).await;
    let spike = app.task(&infra, "Spike", None).await;
    let csrf = csrf_for(&app, &cookie).await;
    let page_of = |id: TaskId| format!("/ui/tasks/{id}");

    // The form offers both new kinds.
    let page = app.get(&page_of(client.id), Some(&cookie)).await;
    let sel = Selector::parse("#related-kind option").unwrap();
    let kinds: Vec<String> = page
        .html()
        .select(&sel)
        .filter_map(|o| o.value().attr("value").map(str::to_string))
        .collect();
    assert!(
        kinds.contains(&"blocked-by".to_string()) && kinds.contains(&"blocks".to_string()),
        "{kinds:?}"
    );
    assert!(select_texts(&page, "[aria-label=Dependencies]").is_empty());

    // client blocked by schema and spike (from its page); api blocks client (from api's).
    for (from, to, kind) in [
        (client.id, schema.id, "blocked-by"),
        (client.id, spike.id, "blocked-by"),
        (api.id, client.id, "blocks"),
    ] {
        app.clock.advance(time::Duration::seconds(1));
        let res = app
            .post_form(
                &format!("{}/related", page_of(from)),
                Some(&cookie),
                &form(&csrf, &[("task", &to.to_string()), ("kind", kind)]),
            )
            .await;
        assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    }

    // States in words: done, merged, cancelled, waiting.
    app.complete(&infra, schema.id).await;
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
    let page = app.get(&page_of(client.id), Some(&cookie)).await;
    assert_eq!(select_texts(&page, ".dep-head"), ["Blocked by 3"]);
    let rows = select_texts(&page, "[data-deps=blocked-by] .dep .child-title");
    assert_eq!(rows.len(), 3, "{rows:?}");
    let short = axle::domain::short_id;
    assert!(rows[0].starts_with(&short(schema.id)) && rows[0].ends_with("Migrate the schema"));
    // Oldest link first.
    assert!(rows[1].ends_with("Spike"), "{rows:?}");
    assert!(rows[2].ends_with("Ship the api"), "{rows:?}");
    assert_eq!(
        select_texts(&page, "[data-deps=blocked-by] .dep-state"),
        ["done", "waiting", "merged"]
    );
    // Each links to the other task, and the Related list leaves them out.
    let sel = Selector::parse("[data-deps=blocked-by] .dep a.child-title").unwrap();
    let hrefs: Vec<String> = page
        .html()
        .select(&sel)
        .map(|a| a.value().attr("href").unwrap().to_string())
        .collect();
    assert_eq!(hrefs[1], page_of(spike.id));
    assert_eq!(select_texts(&page, "[aria-label=Related] .count"), ["0"]);

    app.state
        .tasks
        .cancel(Caller::Human, spike.id)
        .await
        .unwrap();
    let page = app.get(&page_of(client.id), Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, "[data-deps=blocked-by] .dep-state"),
        ["done", "cancelled", "merged"]
    );

    // From the blocker's side: Blocks, with this task's own state.
    let page = app.get(&page_of(api.id), Some(&cookie)).await;
    assert_eq!(select_texts(&page, ".dep-head"), ["Blocks 1"]);
    assert!(
        select_texts(&page, "[data-deps=blocks] .child-title")[0].ends_with("Build the client")
    );
    assert_eq!(
        select_texts(&page, "[data-deps=blocks] .dep-state"),
        ["merged"]
    );
    let page = app.get(&page_of(spike.id), Some(&cookie)).await;
    assert_eq!(
        select_texts(&page, "[data-deps=blocks] .dep-state"),
        ["cancelled"]
    );

    // Unlink removes the dependency from both pages.
    let res = app
        .post_form(
            &format!("{}/related/{}/remove", page_of(client.id), spike.id),
            Some(&cookie),
            &form(&csrf, &[]),
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    let page = app.get(&page_of(client.id), Some(&cookie)).await;
    assert_eq!(select_texts(&page, "[data-deps=blocked-by] .dep").len(), 2);
    let page = app.get(&page_of(spike.id), Some(&cookie)).await;
    assert!(select_texts(&page, "[aria-label=Dependencies]").is_empty());
}

#[tokio::test]
async fn a_refused_link_shows_its_reason_in_the_form() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let api = app.task(&infra, "Ship the api", None).await;
    let client = app.task(&infra, "Build the client", None).await;
    let docs = app.task(&infra, "Write the docs", None).await;
    let csrf = csrf_for(&app, &cookie).await;
    // docs waits on client, which waits on api.
    for (task, blocker) in [(client.id, api.id), (docs.id, client.id)] {
        app.state
            .tasks
            .relate(
                Caller::Human,
                task,
                &[(blocker, axle::domain::LinkKind::BlockedBy)],
                &[],
            )
            .await
            .unwrap();
    }

    // api blocked by docs would close a cycle: the page comes back with the reason in the
    // form and what was typed kept.
    let path = format!("/ui/tasks/{}/related", api.id);
    let page = app
        .post_form(
            &path,
            Some(&cookie),
            &form(
                &csrf,
                &[("task", &docs.id.to_string()), ("kind", "blocked-by")],
            ),
        )
        .await;
    assert_eq!(
        page.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        page.body
    );
    let error = select_texts(&page, "form[action$='/related'] #related-error");
    assert_eq!(error.len(), 1, "{}", page.body);
    assert!(error[0].contains("would make a cycle"), "{error:?}");
    assert!(
        error[0].contains(&axle::domain::short_id(docs.id)),
        "{error:?}"
    );
    assert_eq!(
        page.attrs("select#related-task option[selected]", "value"),
        [docs.id.to_string()]
    );
    assert_eq!(
        select_texts(&page, "#related-kind option[selected]"),
        [select_texts(&page, "#related-kind option[value=blocked-by]")[0].clone()]
    );
    // Nothing was written.
    assert_eq!(app.state.store.task_links(api.id).await.unwrap().len(), 1);

    // An unknown task and a bad id show in the form too.
    for task in [TaskId::new().to_string(), "not-a-task".to_string()] {
        let page = app
            .post_form(
                &path,
                Some(&cookie),
                &form(&csrf, &[("task", &task), ("kind", "blocks")]),
            )
            .await;
        assert_eq!(page.status, StatusCode::UNPROCESSABLE_ENTITY, "{task}");
        assert_eq!(
            select_texts(&page, "#related-error").len(),
            1,
            "{task}: {}",
            page.body
        );
        assert_eq!(
            page.attrs("select#related-task option[selected]", "value"),
            std::slice::from_ref(&task)
        );
    }
}

#[tokio::test]
async fn a_dependency_shows_the_stage_it_waits_for_and_the_form_sets_it() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let lib = app.task(&infra, "Publish the lib", None).await;
    let app_task = app.task(&infra, "Use the lib", None).await;
    let other = app.task(&infra, "Notes", None).await;
    let csrf = csrf_for(&app, &cookie).await;
    let path = format!("/ui/tasks/{}", app_task.id);

    // The form offers each stage, and the default.
    let page = app.get(&path, Some(&cookie)).await;
    let sel = Selector::parse("#related-until option").unwrap();
    let stages: Vec<String> = page
        .html()
        .select(&sel)
        .filter_map(|o| o.value().attr("value").map(str::to_string))
        .collect();
    assert_eq!(stages, ["", "merged", "released", "deployed", "done"]);

    // A stage with a link that is not a dependency is refused, with the values kept.
    let res = app
        .post_form(
            &format!("{path}/related"),
            Some(&cookie),
            &form(
                &csrf,
                &[
                    ("task", &other.id.to_string()),
                    ("kind", "relates"),
                    ("until", "released"),
                ],
            ),
        )
        .await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", res.body);
    assert!(
        select_texts(&res, "#related-error")[0].contains("blocked by or blocking"),
        "{}",
        res.body
    );

    let res = app
        .post_form(
            &format!("{path}/related"),
            Some(&cookie),
            &form(
                &csrf,
                &[
                    ("task", &lib.id.to_string()),
                    ("kind", "blocked-by"),
                    ("until", "released"),
                ],
            ),
        )
        .await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    app.state
        .store
        .advance_stage(&axle::store::StageMove {
            task: lib.id,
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
    let page = app.get(&path, Some(&cookie)).await;
    let short = axle::domain::short_id;
    assert_eq!(
        select_texts(&page, "[data-deps=blocked-by] .dep-until"),
        [format!(
            "Waits for {} to be released (merged now)",
            short(lib.id)
        )]
    );
    assert_eq!(
        select_texts(&page, "[data-deps=blocked-by] .dep-state"),
        ["waiting"]
    );
    let page = app
        .get(&format!("/ui/tasks/{}", lib.id), Some(&cookie))
        .await;
    assert_eq!(
        select_texts(&page, "[data-deps=blocks] .dep-until"),
        [format!(
            "Waits for {} to be released (merged now)",
            short(lib.id)
        )]
    );
}
