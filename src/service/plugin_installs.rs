//! Which expected plugins a machine has installed, as its SessionStart hook reports them
//! (`hook::plugins`). The hook sends the harness's installed plugins with each one's
//! marketplace repository; only those from an expected source are kept. An expected source
//! is one whose mode may install (`auto` or `install`) and that applies to the session's
//! project. A source with nothing installed gets one `installed = false` row, global when it
//! applies to every project, else for the project.
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::domain::Project;
use crate::store::{PluginInstall, PluginInstallReport, Store, StoreResult};

/// At most this many installed plugins are read from one report.
pub const MAX_REPORTED: usize = 500;
/// Longer fields mark an entry as bogus, and it is skipped.
const MAX_FIELD: usize = 200;

/// One installed plugin as the hook reads it from the harness's plugin files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledPlugin {
    /// `name@marketplace`.
    pub plugin: String,
    /// The marketplace's GitHub `owner/repo`, when it is a GitHub marketplace.
    #[serde(default)]
    pub marketplace_repo: Option<String>,
    /// `user`, `project` or `local`; a `project` or `local` entry is only sent for the
    /// session's own folder.
    pub scope: String,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub git_commit_sha: Option<String>,
}

/// Record one report: the machine's rows for `project` and its global rows are replaced.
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
                reported_at: now,
            }
        };
        let before = rows.len();
        for p in installed.iter().filter(|p| {
            p.marketplace_repo
                .as_deref()
                .is_some_and(|r| r.eq_ignore_ascii_case(&source.repo))
        }) {
            match (p.scope.as_str(), project_id) {
                ("user", _) => rows.push(row(&p.plugin, true, None, Some(p))),
                (_, Some(id)) => rows.push(row(&p.plugin, true, Some(id), Some(p))),
                // A project-scoped install the server cannot tie to a project.
                (_, None) => {}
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
            rows,
            now,
        })
        .await?;
    Ok(count)
}
