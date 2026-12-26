//! Which expected plugins a machine has installed, as its SessionStart hook reports them
//! (`hook::plugins`). The hook sends the harness's installed plugins with each one's
//! marketplace repository; only those from an expected source are kept. An expected source
//! is one whose mode may install (`auto` or `install`) and that applies to the session's
//! project. A source with nothing installed gets one `installed = false` row, global when it
//! applies to every project, else for the project. An installed commit the owner did not
//! approve raises a card on Needs you (`plugin_asks::check_commit`).
use time::OffsetDateTime;

use crate::domain::Project;
use crate::store::{PluginInstall, PluginInstallReport, Store, StoreResult};

pub use crate::shared::plugin_installs::{InstalledPlugin, MAX_REPORTED};
/// Longer fields mark an entry as bogus, and it is skipped.
const MAX_FIELD: usize = 200;

/// Record one report: the machine's rows for `project` and its global rows are replaced,
/// for the sources expected for `project` only.
pub async fn record(
    store: &dyn Store,
    host: &str,
    harness: &str,
    project: Option<&Project>,
    installed: &[InstalledPlugin],
    now: OffsetDateTime,
) -> StoreResult<usize> {
    let project_id = project.map(|p| p.id.as_uuid());
    let fits = |s: &str| s.len() <= MAX_FIELD;
    let installed: Vec<&InstalledPlugin> = installed
        .iter()
        .take(MAX_REPORTED)
        .filter(|p| {
            fits(&p.plugin)
                && fits(&p.scope)
                && [&p.marketplace_repo, &p.version, &p.git_commit_sha]
                    .iter()
                    .all(|v| v.as_deref().is_none_or(fits))
        })
        .collect();
    let mut rows = Vec::new();
    let mut repos = Vec::new();
    // Installed commits to check against the approved one, after the report is stored.
    let mut checks = Vec::new();
    for source in store.list_sources().await? {
        let everywhere = source.applies_to == serde_json::json!("all");
        let applies = everywhere
            || project.is_some_and(|p| {
                source.applies_to.as_array().is_some_and(|list| {
                    list.iter().any(|v| {
                        v.as_str()
                            .is_some_and(|v| v == p.id.to_string() || v == p.key)
                    })
                })
            });
        if source.mode == "serve" || !applies {
            continue;
        }
        repos.push(source.repo.clone());
        let row = |plugin: &str, installed: bool, project_id, p: Option<&InstalledPlugin>| {
            PluginInstall {
                host: host.into(),
                harness: harness.into(),
                project_id,
                repo: source.repo.clone(),
                plugin: plugin.into(),
                installed,
                install_scope: p.map(|p| p.scope.clone()),
                version: p.and_then(|p| p.version.clone()),
                git_commit_sha: p.and_then(|p| p.git_commit_sha.clone()),
                auto_update: p.and_then(|p| p.auto_update),
                reported_at: now,
            }
        };
        let before = rows.len();
        // OpenCode installs name a package, not a marketplace: each is matched to the plugin
        // whose approved marketplace entry fetches that package, and recorded by its name.
        if harness == "opencode" {
            let commit = crate::service::skills::commit_of(&source);
            let packages = crate::service::plugin_asks::approved_install(store, &source, commit)
                .await?
                .and_then(|c| c.to_value?.get("packages").cloned());
            for (name, spec) in packages
                .as_ref()
                .and_then(|v| v.as_object())
                .into_iter()
                .flatten()
            {
                let want = spec
                    .as_str()
                    .and_then(crate::shared::plugin_installs::split_package)
                    .map(|(package, _)| package);
                if !crate::shared::plugin_installs::valid_name(name) {
                    continue;
                }
                if let Some(p) = installed
                    .iter()
                    .find(|p| want.is_some() && p.package.as_deref() == want)
                {
                    rows.push(row(name, true, None, Some(p)));
                }
            }
        }
        for p in installed.iter().filter(|p| {
            p.marketplace_repo
                .as_deref()
                .is_some_and(|r| r.eq_ignore_ascii_case(&source.repo))
        }) {
            match (p.scope.as_str(), project_id) {
                ("user", _) => rows.push(row(&p.plugin, true, None, Some(p))),
                (_, Some(id)) => rows.push(row(&p.plugin, true, Some(id), Some(p))),
                // A project-scoped install the server cannot tie to a project.
                (_, None) => continue,
            }
            if let Some(sha) = &p.git_commit_sha {
                checks.push((source.clone(), p.plugin.clone(), sha.clone()));
            }
        }
        if rows.len() == before {
            let at = if everywhere { None } else { project_id };
            rows.push(row("", false, at, None));
        }
    }
    let count = rows.len();
    store
        .replace_plugin_installs(&PluginInstallReport {
            host: host.into(),
            harness: harness.into(),
            project_id,
            repos,
            rows,
            now,
        })
        .await?;
    for (source, plugin, sha) in checks {
        crate::service::plugin_asks::check_commit(
            store, &source, host, harness, &plugin, &sha, now,
        )
        .await?;
    }
    Ok(count)
}
