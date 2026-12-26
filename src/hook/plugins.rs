//! SessionStart (Claude Code): report the harness's installed plugins
//! (`POST /v1/plugin-installs`), so the server records which expected plugins this machine
//! has (`service::plugin_installs`). Reads `~/.claude/plugins/installed_plugins.json` and
//! `known_marketplaces.json` only; starts no process. A `project` or `local` install is sent
//! only for the session's own folder, and its path never leaves the machine. Any failure
//! sends nothing.

use std::path::Path;

use serde_json::Value;

use crate::bridge::session_file::SessionInfo;
use crate::shared::plugin_installs::{InstalledPlugin, MAX_REPORTED};

/// The installed plugins under `home` for a session in `folder`; `None` when the plugin
/// files are missing or unreadable.
pub fn read(home: &Path, folder: Option<&Path>) -> Option<Vec<InstalledPlugin>> {
    let dir = home.join(".claude").join("plugins");
    let load = |name: &str| -> Option<Value> {
        serde_json::from_slice(&std::fs::read(dir.join(name)).ok()?).ok()
    };
    let installed = load("installed_plugins.json")?;
    // Without the marketplaces nothing can be matched to a source: send no report at all,
    // rather than one that says every expected plugin is missing.
    let markets = load("known_marketplaces.json").filter(Value::is_object)?;
    let text = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
    let mut out = Vec::new();
    for (plugin, entries) in installed.get("plugins")?.as_object()? {
        let market = plugin.rsplit_once('@').map(|(_, m)| m).unwrap_or("");
        let source = markets.get(market).and_then(|m| m.get("source"));
        let auto_update = markets
            .get(market)
            .and_then(|m| m.get("autoUpdate"))
            .and_then(Value::as_bool);
        let repo = source
            .filter(|s| s.get("source").and_then(Value::as_str) == Some("github"))
            .and_then(|s| text(s, "repo"));
        for e in entries.as_array().into_iter().flatten() {
            let Some(scope) = text(e, "scope") else {
                continue;
            };
            let here = scope == "user"
                || matches!(
                    (text(e, "projectPath"), folder),
                    (Some(p), Some(f)) if f.starts_with(&p)
                );
            if here {
                out.push(InstalledPlugin {
                    plugin: plugin.clone(),
                    marketplace_repo: repo.clone(),
                    scope,
                    version: text(e, "version"),
                    git_commit_sha: text(e, "gitCommitSha"),
                    auto_update,
                });
            }
        }
    }
    out.truncate(MAX_REPORTED);
    Some(out)
}

/// Send the report; errors are dropped (fail-open), and a server without the route is fine.
pub(super) async fn report(
    client: &reqwest::Client,
    info: &SessionInfo,
    token: &str,
    home: &Path,
    folder: Option<&Path>,
) {
    let Some(plugins) = read(home, folder) else {
        return;
    };
    let body = serde_json::json!({"session_id": info.session_id, "plugins": plugins});
    let _ = super::post_json(client, info, token, "plugin-installs", &body).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_user_installs_and_local_ones_for_this_folder_only() {
        let home = std::env::temp_dir().join(format!("axl-plugins-{}", uuid::Uuid::now_v7()));
        let dir = home.join(".claude/plugins");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("installed_plugins.json"),
            r#"{"version":2,"plugins":{
                "tool@market":[{"scope":"user","version":"1.0.0","gitCommitSha":"abc"}],
                "near@market":[{"scope":"local","projectPath":"/work/app","version":"2"}],
                "far@market":[{"scope":"local","projectPath":"/work/other"}],
                "odd@nowhere":[{"scope":"user"}]}}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("known_marketplaces.json"),
            r#"{"market":{"source":{"source":"github","repo":"Acme/market"},"autoUpdate":true}}"#,
        )
        .unwrap();
        let mut got = read(home.as_path(), Some(Path::new("/work/app/sub"))).unwrap();
        got.sort_by(|a, b| a.plugin.cmp(&b.plugin));
        let names: Vec<&str> = got.iter().map(|p| p.plugin.as_str()).collect();
        assert_eq!(names, ["near@market", "odd@nowhere", "tool@market"]);
        assert_eq!(got[2].marketplace_repo.as_deref(), Some("Acme/market"));
        assert_eq!(got[2].git_commit_sha.as_deref(), Some("abc"));
        assert_eq!(got[2].auto_update, Some(true));
        assert_eq!(got[1].auto_update, None);
        assert_eq!(got[1].marketplace_repo, None);
        // `Path::starts_with` compares whole components: a sibling folder is not inside.
        let sibling = read(home.as_path(), Some(Path::new("/work/application"))).unwrap();
        assert!(!sibling.iter().any(|p| p.plugin == "near@market"));
        assert!(read(home.as_path(), None).is_some());
        assert!(read(&home.join("missing"), None).is_none());
        std::fs::write(dir.join("known_marketplaces.json"), "not json").unwrap();
        assert!(read(home.as_path(), None).is_none());
        std::fs::remove_file(dir.join("known_marketplaces.json")).unwrap();
        assert!(read(home.as_path(), None).is_none());
        let _ = std::fs::remove_dir_all(&home);
    }
}
