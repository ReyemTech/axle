//! The hook's plugin install reports: only expected sources are kept, user-scope installs are
//! global, and a report replaces the machine's rows for its project and its global rows.
use std::sync::Arc;

use axle::service::plugin_installs::{InstalledPlugin, record};
use axle::store::{AgentSourceWrite, Store};
use serde_json::json;

fn source(repo: &str, mode: &str, applies_to: serde_json::Value) -> AgentSourceWrite {
    AgentSourceWrite {
        id: uuid::Uuid::now_v7(),
        repo: repo.into(),
        path: "".into(),
        reference: "main".into(),
        revision: "0123456789012345678901234567890123456789".into(),
        policy: "review".into(),
        mode: mode.into(),
        applies_to,
        audience: json!([]),
        live_commit: None,
        seen_commit: None,
        origin: None,
        now: time::OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap(),
    }
}

fn installed(plugin: &str, repo: &str, scope: &str) -> InstalledPlugin {
    InstalledPlugin {
        plugin: plugin.into(),
        marketplace_repo: Some(repo.into()),
        scope: scope.into(),
        version: Some("1.2.0".into()),
        git_commit_sha: Some("abc123".into()),
    }
}

store_matrix!(
    plugin_install_reports_keep_expected_sources,
    |store: Arc<dyn Store>| async move {
        let now = time::OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
        let web = store
            .upsert_project("github.com/acme/web", "web", now)
            .await
            .unwrap();
        let api = store
            .upsert_project("github.com/acme/api", "api", now)
            .await
            .unwrap();
        store
            .put_source(&source("Acme/market", "auto", json!("all")))
            .await
            .unwrap();
        store
            .put_source(&source(
                "acme/web-only",
                "install",
                json!([web.id.to_string()]),
            ))
            .await
            .unwrap();
        store
            .put_source(&source("acme/served", "serve", json!("all")))
            .await
            .unwrap();

        let report = [
            installed("tool@market", "acme/market", "user"),
            installed("near@web-only", "acme/web-only", "local"),
            installed("served@served", "acme/served", "user"),
            installed("other@elsewhere", "someone/else", "user"),
        ];
        let rows = record(&*store, "mac", "claude-code", Some(&web), &report, now)
            .await
            .unwrap();
        assert_eq!(rows, 2);
        let got = store.list_plugin_installs().await.unwrap();
        let view: Vec<_> = got
            .iter()
            .map(|r| {
                (
                    r.repo.as_str(),
                    r.plugin.as_str(),
                    r.installed,
                    r.project_id,
                )
            })
            .collect();
        assert_eq!(
            view,
            [
                ("Acme/market", "tool@market", true, None),
                (
                    "acme/web-only",
                    "near@web-only",
                    true,
                    Some(web.id.as_uuid())
                ),
            ]
        );
        assert_eq!(got[0].version.as_deref(), Some("1.2.0"));
        assert_eq!(got[0].git_commit_sha.as_deref(), Some("abc123"));
        assert_eq!(got[0].install_scope.as_deref(), Some("user"));

        // Another project with nothing installed: the global row is replaced by "missing",
        // and the web project's row stays.
        record(&*store, "mac", "claude-code", Some(&api), &[], now)
            .await
            .unwrap();
        let view: Vec<_> = store
            .list_plugin_installs()
            .await
            .unwrap()
            .into_iter()
            .map(|r| (r.repo, r.plugin, r.installed, r.project_id))
            .collect();
        assert_eq!(
            view,
            [
                ("Acme/market".to_string(), String::new(), false, None),
                (
                    "acme/web-only".to_string(),
                    "near@web-only".to_string(),
                    true,
                    Some(web.id.as_uuid())
                ),
            ]
        );

        // Another machine's report leaves this one's rows alone.
        record(&*store, "linux", "claude-code", None, &[], now)
            .await
            .unwrap();
        assert_eq!(store.list_plugin_installs().await.unwrap().len(), 3);
    }
);

store_matrix!(
    another_projects_report_keeps_global_rows_of_sources_it_does_not_cover,
    |store: Arc<dyn Store>| async move {
        let now = time::OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
        let web = store
            .upsert_project("github.com/acme/web", "web", now)
            .await
            .unwrap();
        let api = store
            .upsert_project("github.com/acme/api", "api", now)
            .await
            .unwrap();
        store
            .put_source(&source(
                "acme/web-only",
                "install",
                json!([web.id.to_string()]),
            ))
            .await
            .unwrap();
        store
            .put_source(&source(
                "acme/api-only",
                "install",
                json!([api.id.to_string()]),
            ))
            .await
            .unwrap();

        // Web records a user-scope (global) install of its own source.
        let report = [installed("tool@web-only", "acme/web-only", "user")];
        record(&*store, "mac", "claude-code", Some(&web), &report, now)
            .await
            .unwrap();
        // Api reports from the same machine: it covers only acme/api-only.
        record(&*store, "mac", "claude-code", Some(&api), &report, now)
            .await
            .unwrap();
        let view: Vec<_> = store
            .list_plugin_installs()
            .await
            .unwrap()
            .into_iter()
            .map(|r| (r.repo, r.plugin, r.installed, r.project_id))
            .collect();
        assert_eq!(
            view,
            [
                (
                    "acme/api-only".to_string(),
                    String::new(),
                    false,
                    Some(api.id.as_uuid())
                ),
                (
                    "acme/web-only".to_string(),
                    "tool@web-only".to_string(),
                    true,
                    None
                ),
            ]
        );
    }
);

const LIVE: &str = "0123456789012345678901234567890123456789";

/// The owner's approved install decision for `repo` at [`LIVE`].
async fn approve(store: &dyn Store, repo: &str, plugins: &[&str], inventory: serde_json::Value) {
    let now = time::OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
    let change = store
        .create_pending_change(&axle::store::PendingChangeWrite {
            id: uuid::Uuid::now_v7(),
            kind: "source_install".into(),
            subject: format!("{repo} @ {LIVE}"),
            from_value: None,
            to_value: Some(json!({"repo": repo, "commit": LIVE, "plugins": plugins,
                "inventory": inventory, "external": []})),
            snapshot_id: None,
            created_at: now,
        })
        .await
        .unwrap();
    store
        .decide_pending_change(change.id, "approved", "owner", now)
        .await
        .unwrap();
}

fn hook() -> serde_json::Value {
    json!([{"kind": "hook", "name": "PreToolUse", "detail": "x", "path": "hooks/hooks.json"}])
}

store_matrix!(
    plugin_answers_replace_per_machine_project_and_plugin,
    |store: Arc<dyn Store>| async move {
        let now = time::OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
        let project = uuid::Uuid::now_v7();
        let answer = |project_id, answer: &str| axle::store::PluginAnswer {
            host: "mac".into(),
            harness: "claude-code".into(),
            project_id,
            repo: "acme/market".into(),
            plugin: "tool".into(),
            answer: answer.into(),
            approved_commit: LIVE.into(),
            answered_at: now,
        };
        store
            .put_plugin_answer(&answer(None, "later"))
            .await
            .unwrap();
        store
            .put_plugin_answer(&answer(Some(project), "never"))
            .await
            .unwrap();
        store
            .put_plugin_answer(&answer(None, "installed"))
            .await
            .unwrap();
        let got = store.plugin_answers("mac", "claude-code").await.unwrap();
        assert_eq!(
            got,
            [answer(None, "installed"), answer(Some(project), "never")]
        );
        assert!(
            store
                .plugin_answers("linux", "claude-code")
                .await
                .unwrap()
                .is_empty()
        );
    }
);

store_matrix!(
    missing_approved_plugins_are_asked_until_answered,
    |store: Arc<dyn Store>| async move {
        use axle::service::plugin_asks::for_session;
        let now = time::OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
        let web = store
            .upsert_project("github.com/acme/web", "web", now)
            .await
            .unwrap();
        store
            .put_source(&source("acme/market", "auto", json!("all")))
            .await
            .unwrap();
        store
            .put_source(&source(
                "acme/web-only",
                "install",
                json!([web.id.to_string()]),
            ))
            .await
            .unwrap();
        store
            .put_source(&source("acme/helper", "install", json!("all")))
            .await
            .unwrap();
        store
            .put_source(&source("acme/unapproved", "install", json!("all")))
            .await
            .unwrap();
        approve(&*store, "acme/market", &["tool", "other", "x;rm"], hook()).await;
        approve(&*store, "acme/web-only", &["near"], json!([])).await;
        let helper =
            json!([{"kind": "headers_helper", "name": "", "detail": "", "path": ".mcp.json"}]);
        approve(&*store, "acme/helper", &["auth"], helper).await;

        // Nothing reported from this machine yet: nothing is known to be missing.
        let none = for_session(&*store, "mac", "claude-code", Some(&web), now)
            .await
            .unwrap();
        assert!(none.asks.is_empty());

        let mut tool = installed("tool@market", "acme/market", "user");
        tool.git_commit_sha = Some(LIVE.into());
        record(&*store, "mac", "claude-code", Some(&web), &[tool], now)
            .await
            .unwrap();
        let got = for_session(&*store, "mac", "claude-code", Some(&web), now)
            .await
            .unwrap();
        let view: Vec<_> = got
            .asks
            .iter()
            .map(|a| (a.plugin.as_str(), a.scope))
            .collect();
        assert_eq!(view, [("other", "machine"), ("near", "project")]);
        assert_eq!(got.asks[0].id, "other@acme/market");
        assert!(
            got.asks[0]
                .question
                .contains("Axle checks the installed commit")
        );
        assert_eq!(
            got.asks[0].command,
            format!(
                "claude plugin install other --marketplace 'acme/market#{LIVE}' --scope user --json"
            )
        );
        assert_eq!(
            got.asks[0].options[0],
            "Install for all your projects on this machine"
        );
        assert!(got.asks[0].question.contains("It runs a hook."));
        assert!(got.asks[1].command.ends_with("--scope local --json"));
        assert_eq!(got.asks[1].options[0], "Install for this project");
        assert_eq!(got.refused.len(), 1);
        assert_eq!(got.refused[0].plugin, "auth");
        let text = axle::service::plugin_asks::section(&got).unwrap();
        assert!(text.contains("plugin_answer") && !text.contains("x;rm"));
        // An installed commit that matches the approved one raises no card.
        assert!(
            store
                .find_pending_change(
                    "plugin_commit",
                    &format!("acme/market: tool@market on mac/claude-code @ {LIVE}")
                )
                .await
                .unwrap()
                .is_none()
        );

        // Other harnesses are not asked (their detection is a later step).
        let codex = for_session(&*store, "mac", "codex", Some(&web), now)
            .await
            .unwrap();
        assert!(codex.asks.is_empty());

        // `later` holds for 7 days at the same commit; `never` for good.
        let answer = |plugin: &str, project_id, answer: &str, at| axle::store::PluginAnswer {
            host: "mac".into(),
            harness: "claude-code".into(),
            project_id,
            repo: if plugin == "near" {
                "acme/web-only"
            } else {
                "acme/market"
            }
            .into(),
            plugin: plugin.into(),
            answer: answer.into(),
            approved_commit: LIVE.into(),
            answered_at: at,
        };
        store
            .put_plugin_answer(&answer("other", None, "later", now))
            .await
            .unwrap();
        store
            .put_plugin_answer(&answer("near", Some(web.id.as_uuid()), "never", now))
            .await
            .unwrap();
        let quiet = for_session(&*store, "mac", "claude-code", Some(&web), now)
            .await
            .unwrap();
        assert!(quiet.asks.is_empty(), "{:?}", quiet.asks);
        let week = now + time::Duration::days(8);
        let again = for_session(&*store, "mac", "claude-code", Some(&web), week)
            .await
            .unwrap();
        let names: Vec<_> = again.asks.iter().map(|a| a.plugin.as_str()).collect();
        assert_eq!(names, ["other"]);
    }
);

store_matrix!(
    an_unapproved_installed_commit_raises_one_card,
    |store: Arc<dyn Store>| async move {
        let now = time::OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
        store
            .put_source(&source("acme/market", "install", json!("all")))
            .await
            .unwrap();
        approve(&*store, "acme/market", &["tool"], hook()).await;
        let report = [installed("tool@market", "acme/market", "user")];
        for _ in 0..2 {
            record(&*store, "mac", "claude-code", None, &report, now)
                .await
                .unwrap();
        }
        let cards: Vec<_> = store
            .open_pending_changes()
            .await
            .unwrap()
            .into_iter()
            .filter(|c| c.kind == "plugin_commit")
            .collect();
        assert_eq!(cards.len(), 1);
        assert_eq!(
            cards[0].subject,
            "acme/market: tool@market on mac/claude-code @ abc123"
        );
        assert_eq!(cards[0].to_value.as_ref().unwrap()["approved_commit"], LIVE);
    }
);

store_matrix!(concurrent_plugin_answers_leave_one_row, |store: Arc<
    dyn Store,
>| async move {
    let now = time::OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
    let project = uuid::Uuid::now_v7();
    let answer = |project_id, answer: &str, at: i64| axle::store::PluginAnswer {
        host: "mac".into(),
        harness: "claude-code".into(),
        project_id,
        repo: "acme/market".into(),
        plugin: "tool".into(),
        answer: answer.into(),
        approved_commit: LIVE.into(),
        answered_at: now + time::Duration::seconds(at),
    };
    let mut writes = Vec::new();
    for i in 0..8 {
        let store = store.clone();
        let a = answer(if i % 2 == 0 { None } else { Some(project) }, "later", i);
        writes.push(tokio::spawn(
            async move { store.put_plugin_answer(&a).await },
        ));
    }
    for w in writes {
        w.await.unwrap().unwrap();
    }
    let got = store.plugin_answers("mac", "claude-code").await.unwrap();
    assert_eq!(got.len(), 2, "{got:?}");
    // An upsert replaces the answer and its time; reads are newest first.
    store
        .put_plugin_answer(&answer(None, "never", 100))
        .await
        .unwrap();
    let got = store.plugin_answers("mac", "claude-code").await.unwrap();
    assert_eq!(got.len(), 2);
    assert_eq!(got[0], answer(None, "never", 100));
    assert_eq!(got[1].project_id, Some(project));
});
