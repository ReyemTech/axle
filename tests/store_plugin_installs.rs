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
        auto_update: None,
        package: None,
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
            version: None,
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
        let none = for_session(&*store, "mac", "claude-code", Some(&web), None, now)
            .await
            .unwrap();
        assert!(none.asks.is_empty());

        let mut tool = installed("tool@market", "acme/market", "user");
        tool.git_commit_sha = Some(LIVE.into());
        record(&*store, "mac", "claude-code", Some(&web), &[tool], now)
            .await
            .unwrap();
        let got = for_session(&*store, "mac", "claude-code", Some(&web), None, now)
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
        let codex = for_session(&*store, "mac", "codex", Some(&web), None, now)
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
            version: None,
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
        let quiet = for_session(&*store, "mac", "claude-code", Some(&web), None, now)
            .await
            .unwrap();
        assert!(quiet.asks.is_empty(), "{:?}", quiet.asks);
        let week = now + time::Duration::days(8);
        let again = for_session(&*store, "mac", "claude-code", Some(&web), None, week)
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
        version: None,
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

/// The owner's approved install decision for `repo` at `commit`, with manifest versions.
async fn approve_at(store: &dyn Store, repo: &str, commit: &str, versions: serde_json::Value) {
    let now = time::OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
    let change = store
        .create_pending_change(&axle::store::PendingChangeWrite {
            id: uuid::Uuid::now_v7(),
            kind: "source_install".into(),
            subject: format!("{repo} @ {commit}"),
            from_value: None,
            to_value: Some(json!({"repo": repo, "commit": commit, "plugins": ["tool"],
                "versions": versions, "inventory": [], "external": []})),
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

store_matrix!(
    installed_plugins_behind_the_approved_version_are_asked_to_update,
    |store: Arc<dyn Store>| async move {
        use axle::service::plugin_asks::for_session;
        let now = time::OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
        let web = store
            .upsert_project("github.com/acme/web", "web", now)
            .await
            .unwrap();
        // `bymanifest` sets a manifest version; `bycommit` does not.
        store
            .put_source(&source("acme/bymanifest", "install", json!("all")))
            .await
            .unwrap();
        store
            .put_source(&source("acme/bycommit", "install", json!("all")))
            .await
            .unwrap();
        approve_at(&*store, "acme/bymanifest", LIVE, json!({"tool": "1.3.0"})).await;
        approve_at(&*store, "acme/bycommit", LIVE, json!({})).await;
        let old = "fedcba9876543210fedcba9876543210fedcba98";
        let report = |manifest_version: &str, auto: Option<bool>| {
            let mut a = installed("tool@bymanifest", "acme/bymanifest", "user");
            a.version = Some(manifest_version.into());
            // A different commit, but the manifest version decides.
            a.git_commit_sha = Some(old.into());
            a.auto_update = auto;
            let mut b = installed("tool@bycommit", "acme/bycommit", "local");
            b.version = Some("1.3.0".into());
            b.git_commit_sha = Some(old[..12].into());
            [a, b]
        };
        record(
            &*store,
            "mac",
            "claude-code",
            Some(&web),
            &report("1.3.0", None),
            now,
        )
        .await
        .unwrap();
        let got = for_session(&*store, "mac", "claude-code", Some(&web), None, now)
            .await
            .unwrap();
        // Same manifest version: current. No manifest version: the commit decides.
        let view: Vec<_> = got
            .asks
            .iter()
            .map(|a| {
                (
                    a.id.as_str(),
                    a.kind,
                    a.installed.as_deref(),
                    a.version.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            view,
            [("tool@acme/bycommit", "update", Some(&old[..12]), Some(LIVE))]
        );
        let ask = &got.asks[0];
        assert_eq!(ask.options, ["Update", "Not now", "Skip this version"]);
        assert_eq!(ask.scope, "project");
        assert_eq!(
            ask.command,
            format!(
                "claude plugin marketplace add 'acme/bycommit#{LIVE}' --json && \
                 claude plugin update tool@bycommit --scope local --json"
            )
        );
        assert!(
            ask.question.contains(&format!(
                "`extraKnownMarketplaces.bycommit.source.ref` to `{LIVE}`"
            )),
            "{}",
            ask.question
        );
        assert!(
            ask.question.contains("from fedcba987654 to 0123456"),
            "{}",
            ask.question
        );

        // A manifest version behind the approved one is asked about; with the marketplace's
        // auto-update on it is only reported.
        record(
            &*store,
            "mac",
            "claude-code",
            Some(&web),
            &report("1.2.0", None),
            now,
        )
        .await
        .unwrap();
        let got = for_session(&*store, "mac", "claude-code", Some(&web), None, now)
            .await
            .unwrap();
        let ids: Vec<_> = got.asks.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, ["tool@acme/bycommit", "tool@acme/bymanifest"]);
        assert_eq!(got.asks[1].version.as_deref(), Some("1.3.0"));
        assert!(got.asks[1].command.ends_with("--scope user --json"));
        record(
            &*store,
            "mac",
            "claude-code",
            Some(&web),
            &report("1.2.0", Some(true)),
            now,
        )
        .await
        .unwrap();
        let got = for_session(&*store, "mac", "claude-code", Some(&web), None, now)
            .await
            .unwrap();
        let ids: Vec<_> = got.asks.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, ["tool@acme/bycommit"]);
        assert_eq!(got.updating.len(), 1);
        assert_eq!(
            (
                got.updating[0].installed.as_str(),
                got.updating[0].version.as_str()
            ),
            ("1.2.0", "1.3.0")
        );
        let text = axle::service::plugin_asks::section(&got).unwrap();
        assert!(text.contains("install on their own") && text.contains("from 1.2.0 to 1.3.0"));
        record(
            &*store,
            "mac",
            "claude-code",
            Some(&web),
            &report("1.2.0", None),
            now,
        )
        .await
        .unwrap();

        let answer = |repo: &str, answer: &str, version: &str, at| axle::store::PluginAnswer {
            host: "mac".into(),
            harness: "claude-code".into(),
            project_id: Some(web.id.as_uuid()),
            repo: repo.into(),
            plugin: "tool".into(),
            answer: answer.into(),
            approved_commit: LIVE.into(),
            version: Some(version.into()),
            answered_at: at,
        };
        // "Not now" holds for the session it was given in, not the next one.
        let session = now - time::Duration::minutes(5);
        store
            .put_plugin_answer(&answer("acme/bymanifest", "later", "1.3.0", now))
            .await
            .unwrap();
        // "Skip this version" holds across sessions, for that version only.
        store
            .put_plugin_answer(&answer("acme/bycommit", "skip", LIVE, now))
            .await
            .unwrap();
        let same = for_session(
            &*store,
            "mac",
            "claude-code",
            Some(&web),
            Some(session),
            now,
        )
        .await
        .unwrap();
        assert!(same.asks.is_empty(), "{:?}", same.asks);
        let next = now + time::Duration::hours(1);
        let later = for_session(&*store, "mac", "claude-code", Some(&web), Some(next), next)
            .await
            .unwrap();
        let ids: Vec<_> = later.asks.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, ["tool@acme/bymanifest"]);
        // Another project on the same machine has its own answers.
        let api = store
            .upsert_project("github.com/acme/api", "api", now)
            .await
            .unwrap();
        record(
            &*store,
            "mac",
            "claude-code",
            Some(&api),
            &report("1.2.0", None)[..1],
            now,
        )
        .await
        .unwrap();
        let other = for_session(&*store, "mac", "claude-code", Some(&api), Some(next), next)
            .await
            .unwrap();
        // (`bycommit` is installed for `web` only, so `api` is asked to install it.)
        let updates: Vec<_> = other.asks.iter().filter(|a| a.kind == "update").collect();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].at, Some(api.id.as_uuid()));
        // A newly approved version is asked about again despite the skip.
        let newer = "1111111111111111111111111111111111111111";
        let mut src = source("acme/bycommit", "install", json!("all"));
        src.revision = newer.into();
        store.put_source(&src).await.unwrap();
        approve_at(&*store, "acme/bycommit", newer, json!({})).await;
        let again = for_session(&*store, "mac", "claude-code", Some(&web), Some(next), next)
            .await
            .unwrap();
        let bycommit: Vec<_> = again
            .asks
            .iter()
            .filter(|a| a.repo == "acme/bycommit")
            .map(|a| a.version.as_deref())
            .collect();
        assert_eq!(bycommit, [Some(newer)]);
    }
);

store_matrix!(
    every_machines_answers_list_and_one_can_be_forgotten,
    |store: Arc<dyn Store>| async move {
        let now = time::OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
        let project = uuid::Uuid::now_v7();
        let answer = |host: &str, project_id| axle::store::PluginAnswer {
            host: host.into(),
            harness: "claude-code".into(),
            project_id,
            repo: "acme/market".into(),
            plugin: "tool".into(),
            answer: "skip".into(),
            approved_commit: LIVE.into(),
            version: Some("1.3.0".into()),
            answered_at: now,
        };
        for a in [
            answer("mac", None),
            answer("mac", Some(project)),
            answer("linux", None),
        ] {
            store.put_plugin_answer(&a).await.unwrap();
        }
        let all = store.list_plugin_answers().await.unwrap();
        assert_eq!(
            all,
            [
                answer("linux", None),
                answer("mac", None),
                answer("mac", Some(project))
            ]
        );
        let key = |project_id| axle::store::PluginAnswerKey {
            host: "mac".into(),
            harness: "claude-code".into(),
            project_id,
            repo: "acme/market".into(),
            plugin: "tool".into(),
        };
        assert!(store.delete_plugin_answer(&key(None)).await.unwrap());
        assert!(!store.delete_plugin_answer(&key(None)).await.unwrap());
        let left = store.list_plugin_answers().await.unwrap();
        assert_eq!(left, [answer("linux", None), answer("mac", Some(project))]);
        assert!(
            store
                .delete_plugin_answer(&key(Some(project)))
                .await
                .unwrap()
        );
        assert_eq!(store.list_plugin_answers().await.unwrap().len(), 1);
    }
);

/// The update commands, run by a shell as the agent runs them, reach `claude` with exactly
/// these arguments, in order: the marketplace added again pinned at the approved commit (one
/// argument, `#` and all), then the update. A refused add (the harness's settings still name
/// the old source) stops the update.
#[test]
fn the_update_commands_repin_the_marketplace_then_update() {
    let dir = std::env::temp_dir().join(format!("axl-plugin-update-{}", uuid::Uuid::now_v7()));
    crate::common::fake_bin::fake_bin(
        &dir,
        "claude",
        "#!/bin/sh\nd=\"$(dirname \"$0\")\"\nfor a in \"$@\"; do printf '[%s]' \"$a\" >> \"$d/calls\"; done\necho >> \"$d/calls\"\n[ \"$3\" = add ] && [ -e \"$d/refuse\" ] && exit 1\nexit 0\n",
    );
    let sha = "0123456789abcdef0123456789abcdef01234567";
    let command =
        axle::service::plugin_asks::update_command("tool", "market", "acme/market", sha, "project")
            .unwrap();
    let run = || {
        let path = format!("{}:{}", dir.display(), std::env::var("PATH").unwrap());
        std::process::Command::new("/bin/sh")
            .args(["-c", &command])
            .env("PATH", path)
            .status()
            .unwrap()
    };
    assert!(run().success());
    assert_eq!(
        std::fs::read_to_string(dir.join("calls")).unwrap(),
        format!(
            "[plugin][marketplace][add][acme/market#{sha}][--json]\n\
             [plugin][update][tool@market][--scope][project][--json]\n"
        )
    );
    std::fs::remove_file(dir.join("calls")).unwrap();
    std::fs::write(dir.join("refuse"), "").unwrap();
    assert!(!run().success());
    assert_eq!(
        std::fs::read_to_string(dir.join("calls")).unwrap(),
        format!("[plugin][marketplace][add][acme/market#{sha}][--json]\n")
    );
    for (p, m, r, c, s) in [
        ("t;id", "m", "a/b", sha, "user"),
        ("t", "$(id)", "a/b", sha, "user"),
        ("t", "m", "a/b';id", sha, "user"),
        ("t", "m", "a/b", "main", "user"),
        ("t", "m", "a/b", sha, "managed"),
    ] {
        assert_eq!(
            axle::service::plugin_asks::update_command(p, m, r, c, s),
            None
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

store_matrix!(
    external_plugins_compare_with_their_entry_commit_and_older_approvals_raise_no_card,
    |store: Arc<dyn Store>| async move {
        use axle::service::plugin_asks::for_session;
        let now = time::OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
        let ext = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
        let earlier = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        store
            .put_source(&source("acme/market", "install", json!("all")))
            .await
            .unwrap();
        for (commit, value) in [
            // An earlier approval of the same source.
            (
                earlier,
                json!({"plugins": ["tool"], "inventory": [], "external": []}),
            ),
            (
                LIVE,
                json!({"plugins": ["ext", "tool"], "inventory": [], "commits": {"ext": ext},
                    "external": [{"repo": "other/ext", "resolved_sha": ext, "plugin": "ext"}]}),
            ),
        ] {
            let change = store
                .create_pending_change(&axle::store::PendingChangeWrite {
                    id: uuid::Uuid::now_v7(),
                    kind: "source_install".into(),
                    subject: format!("acme/market @ {commit}"),
                    from_value: None,
                    to_value: Some(value),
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
        let plugin = |name: &str, sha: &str| {
            let mut p = installed(&format!("{name}@market"), "acme/market", "user");
            p.version = None;
            p.git_commit_sha = Some(sha.into());
            p
        };
        record(
            &*store,
            "mac",
            "claude-code",
            None,
            &[plugin("ext", ext), plugin("tool", earlier)],
            now,
        )
        .await
        .unwrap();
        let got = for_session(&*store, "mac", "claude-code", None, None, now)
            .await
            .unwrap();
        // The external plugin is current at its entry's commit; `tool` is behind.
        let ids: Vec<_> = got.asks.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, ["tool@acme/market"]);
        // An install at a commit the owner approved earlier is behind, not unapproved.
        let cards = store
            .open_pending_changes()
            .await
            .unwrap()
            .into_iter()
            .filter(|c| c.kind == "plugin_commit")
            .count();
        assert_eq!(cards, 0);
    }
);

store_matrix!(
    auto_install_is_for_workspace_sources_and_lists_approved_plugins,
    |store: Arc<dyn Store>| async move {
        let now = time::OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
        let web = store
            .upsert_project("github.com/acme/web", "web", now)
            .await
            .unwrap();
        let all = store
            .put_source(&source("acme/market", "install", json!("all")))
            .await
            .unwrap();
        let mine = store
            .put_source(&source("acme/mine", "install", json!([web.id.to_string()])))
            .await
            .unwrap();
        assert!(!all.auto_install);
        // Only a workspace source takes it on; turning off always works.
        assert!(store.set_source_auto_install(all.id, true).await.unwrap());
        assert!(!store.set_source_auto_install(mine.id, true).await.unwrap());
        assert!(store.set_source_auto_install(mine.id, false).await.unwrap());
        let by_repo = |list: Vec<axle::store::AgentSource>, repo: &str| {
            list.into_iter().find(|s| s.repo == repo).unwrap()
        };
        assert!(by_repo(store.list_sources().await.unwrap(), "acme/market").auto_install);
        assert!(!by_repo(store.list_sources().await.unwrap(), "acme/mine").auto_install);
        // A re-subscribe keeps the switch.
        let again = store
            .put_source(&source("acme/market", "install", json!("all")))
            .await
            .unwrap();
        assert!(again.auto_install);

        // Nothing is installed until the owner approved the commit.
        let project = store.get_project(web.id).await.unwrap();
        let list = |store: Arc<dyn Store>, project: Option<axle::domain::Project>| async move {
            axle::service::plugin_asks::auto_installs(&*store, project.as_ref())
                .await
                .unwrap()
        };
        assert!(list(store.clone(), project.clone()).await.is_empty());
        approve(&*store, "acme/market", &["tool", "$(id)"], hook()).await;
        let got = list(store.clone(), project.clone()).await;
        assert_eq!(got.len(), 1, "an invalid name is left out: {got:?}");
        assert_eq!(got[0].plugin, "tool");
        assert_eq!(got[0].commit, LIVE);
        assert_eq!(got[0].allowed, [LIVE]);
        // A project that turned the source off gets none of it.
        store
            .set_source_disable(web.id.as_uuid(), "source", "acme/market", true, now)
            .await
            .unwrap();
        assert!(list(store.clone(), project).await.is_empty());
        assert_eq!(list(store.clone(), None).await.len(), 1);
        store.set_source_auto_install(all.id, false).await.unwrap();
        assert!(list(store.clone(), None).await.is_empty());
    }
);

store_matrix!(
    a_machine_never_does_not_quiet_a_project_list_source,
    |store: Arc<dyn Store>| async move {
        use axle::service::plugin_asks::for_session;
        let now = time::OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
        let web = store
            .upsert_project("github.com/acme/web", "web", now)
            .await
            .unwrap();
        let market = store
            .put_source(&source("acme/market", "install", json!("all")))
            .await
            .unwrap();
        store
            .put_source(&source("acme/helper", "install", json!("all")))
            .await
            .unwrap();
        approve(&*store, "acme/market", &["tool"], json!([])).await;
        approve(&*store, "acme/helper", &["aid"], json!([])).await;
        record(&*store, "mac", "claude-code", Some(&web), &[], now)
            .await
            .unwrap();
        let never = |repo: &str, plugin: &str, project_id| axle::store::PluginAnswer {
            host: "mac".into(),
            harness: "claude-code".into(),
            project_id,
            repo: repo.into(),
            plugin: plugin.into(),
            answer: "never".into(),
            approved_commit: LIVE.into(),
            version: None,
            answered_at: now,
        };
        let asks = || async {
            for_session(&*store, "mac", "claude-code", Some(&web), None, now)
                .await
                .unwrap()
                .asks
                .into_iter()
                .map(|a| (a.plugin, a.scope, a.options[0]))
                .collect::<Vec<_>>()
        };
        let machine = "Install for all your projects on this machine";
        let project = "Install for this project";
        let web_id = Some(web.id.as_uuid());

        // A project Never does not quiet the machine-wide question.
        store
            .put_plugin_answer(&never("acme/helper", "aid", web_id))
            .await
            .unwrap();
        // A Never for all projects quiets it.
        store
            .put_plugin_answer(&never("acme/market", "tool", None))
            .await
            .unwrap();
        assert_eq!(asks().await, [("aid".to_string(), "machine", machine)]);

        // Narrowed to a project list (a re-put keeps "all", so remove and add it again):
        // the machine-wide Never does not cover it, so the project asks once.
        store.remove_source(market.id).await.unwrap();
        store
            .put_source(&source(
                "acme/market",
                "install",
                json!([web.id.to_string()]),
            ))
            .await
            .unwrap();
        assert_eq!(
            asks().await,
            [
                ("aid".to_string(), "machine", machine),
                ("tool".to_string(), "project", project)
            ]
        );
        // Until the project answers Never itself.
        store
            .put_plugin_answer(&never("acme/market", "tool", web_id))
            .await
            .unwrap();
        assert_eq!(asks().await, [("aid".to_string(), "machine", machine)]);
    }
);

store_matrix!(replacing_applies_to_narrows_a_source, |store: Arc<
    dyn Store,
>| async move {
    use axle::service::plugin_asks::for_session;
    let now = time::OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
    let web = store
        .upsert_project("github.com/acme/web", "web", now)
        .await
        .unwrap();
    let api = store
        .upsert_project("github.com/acme/api", "api", now)
        .await
        .unwrap();
    let market = store
        .put_source(&source("acme/market", "install", json!("all")))
        .await
        .unwrap();
    assert!(
        store
            .set_source_auto_install(market.id, true)
            .await
            .unwrap()
    );
    approve(&*store, "acme/market", &["tool"], json!([])).await;
    for p in [&web, &api] {
        record(&*store, "mac", "claude-code", Some(p), &[], now)
            .await
            .unwrap();
    }
    store
        .put_plugin_answer(&axle::store::PluginAnswer {
            host: "mac".into(),
            harness: "claude-code".into(),
            project_id: None,
            repo: "acme/market".into(),
            plugin: "tool".into(),
            answer: "never".into(),
            approved_commit: LIVE.into(),
            version: None,
            answered_at: now,
        })
        .await
        .unwrap();
    let asks = |p: axle::domain::Project| {
        let store = store.clone();
        async move {
            for_session(&*store, "mac", "claude-code", Some(&p), None, now)
                .await
                .unwrap()
                .asks
                .into_iter()
                .map(|a| (a.plugin, a.scope))
                .collect::<Vec<_>>()
        }
    };
    assert!(asks(web.clone()).await.is_empty());
    let only_web = json!([web.id.to_string()]);

    // A plain re-put merges: "all" wins.
    let again = store
        .put_source(&source("acme/market", "install", only_web.clone()))
        .await
        .unwrap();
    assert_eq!(again.applies_to, json!("all"));
    assert!(again.auto_install);

    // A replace narrows it and turns auto-install off.
    assert!(
        store
            .set_source_applies_to(market.id, &only_web)
            .await
            .unwrap()
    );
    let got = store
        .list_sources()
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.repo == "acme/market")
        .unwrap();
    assert_eq!(got.applies_to, only_web);
    assert!(!got.auto_install);
    // The install approval stands: web, no longer covered by the machine-wide Never, asks
    // once; api, dropped, gets nothing.
    assert_eq!(asks(web).await, [("tool".to_string(), "project")]);
    assert!(asks(api).await.is_empty());
    assert!(
        !store
            .set_source_applies_to(uuid::Uuid::now_v7(), &only_web)
            .await
            .unwrap()
    );
});
