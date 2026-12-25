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
