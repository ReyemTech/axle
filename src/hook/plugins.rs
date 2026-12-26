//! SessionStart (Claude Code, Codex): report the harness's installed plugins
//! (`POST /v1/plugin-installs`), so the server records which expected plugins this machine
//! has (`service::plugin_installs`). Claude Code: reads `~/.claude/plugins/
//! installed_plugins.json` and `known_marketplaces.json` only; starts no process. A `project`
//! or `local` install is sent only for the session's own folder, and its path never leaves
//! the machine. Codex: runs `codex plugin list --json` (its plugins are machine-wide). The
//! OpenCode bridge reports OpenCode's `plugin` list ([`read_opencode`]). Any failure sends
//! nothing.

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
                    package: None,
                });
            }
        }
    }
    out.truncate(MAX_REPORTED);
    Some(out)
}

/// A marketplace source as Codex records it (`owner/repo[@ref]`, an HTTPS or SSH GitHub URL)
/// as its GitHub `owner/repo`; `None` for a local path or another host.
pub fn github_repo(source: &str) -> Option<String> {
    let rest = source
        .strip_prefix("https://github.com/")
        .or_else(|| source.strip_prefix("git@github.com:"))
        .or_else(|| {
            (!source.contains(':') && !source.starts_with(['/', '.', '~'])).then_some(source)
        })?;
    let rest = rest.split(['@', '#']).next()?;
    let rest = rest.trim_end_matches('/');
    let rest = rest.strip_suffix(".git").unwrap_or(rest);
    crate::shared::plugin_installs::valid_repo(rest).then(|| rest.to_owned())
}

/// The installed plugins in `codex plugin list --json` output; `None` when it does not parse.
/// Codex installs are machine-wide (`user`), report a manifest version and no commit.
pub fn parse_codex(json: &[u8]) -> Option<Vec<InstalledPlugin>> {
    let value: Value = serde_json::from_slice(json).ok()?;
    let text = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
    let mut out: Vec<InstalledPlugin> = value
        .get("installed")?
        .as_array()?
        .iter()
        // A plugin installed but switched off machine-wide does not count as installed.
        .filter(|p| {
            p.get("installed").and_then(Value::as_bool) != Some(false)
                && p.get("enabled").and_then(Value::as_bool) != Some(false)
        })
        .filter_map(|p| {
            let source = p.get("marketplaceSource");
            let repo = source
                .filter(|s| s.get("sourceType").and_then(Value::as_str) == Some("git"))
                .and_then(|s| text(s, "source"))
                .and_then(|s| github_repo(&s));
            Some(InstalledPlugin {
                plugin: text(p, "pluginId")?,
                marketplace_repo: repo,
                scope: "user".into(),
                version: text(p, "version"),
                git_commit_sha: None,
                auto_update: None,
                package: None,
            })
        })
        .collect();
    out.truncate(MAX_REPORTED);
    Some(out)
}

/// The packages in OpenCode's global config (`~/.config/opencode/opencode.jsonc`, else
/// `opencode.json`) `plugin` list; `None` when the file is missing or does not parse. Only
/// npm specs are kept: a path or URL entry names no package.
pub fn read_opencode(home: &Path) -> Option<Vec<InstalledPlugin>> {
    let dir = home.join(".config").join("opencode");
    let text = std::fs::read_to_string(dir.join("opencode.jsonc"))
        .or_else(|_| std::fs::read_to_string(dir.join("opencode.json")))
        .ok()?;
    let ast = jsonc_parser::parse_to_ast(&text, &Default::default(), &Default::default()).ok()?;
    let value: Value = ast.value?.into();
    let mut out: Vec<InstalledPlugin> = value
        .get("plugin")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter_map(|spec| {
            let (package, version) = crate::shared::plugin_installs::split_package(spec)?;
            Some(InstalledPlugin {
                plugin: package.into(),
                marketplace_repo: None,
                scope: "user".into(),
                version: version.filter(|v| !v.is_empty()).map(str::to_owned),
                git_commit_sha: None,
                auto_update: None,
                package: Some(package.into()),
            })
        })
        .collect();
    out.truncate(MAX_REPORTED);
    Some(out)
}

/// `codex plugin list --json`, killed when the caller's deadline drops it; `None` on any
/// failure.
async fn list_codex() -> Option<Vec<InstalledPlugin>> {
    let out = tokio::process::Command::new("codex")
        .args(["plugin", "list", "--json"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .ok()?;
    out.status.success().then(|| parse_codex(&out.stdout))?
}

/// Send the report; errors are dropped (fail-open), and a server without the route is fine.
pub(super) async fn report(
    client: &reqwest::Client,
    info: &SessionInfo,
    token: &str,
    home: &Path,
    folder: Option<&Path>,
    codex: bool,
) {
    let plugins = if codex {
        list_codex().await
    } else {
        read(home, folder)
    };
    let Some(plugins) = plugins else {
        return;
    };
    let body = serde_json::json!({"session_id": info.session_id, "plugins": plugins});
    let _ = super::post_json(client, info, token, "plugin-installs", &body).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_list_output_is_read_with_github_marketplaces() {
        let json = br#"{"installed":[
            {"pluginId":"tail@tail","name":"tail","marketplaceName":"tail","version":"5.4.0",
             "installed":true,"enabled":true,
             "marketplaceSource":{"sourceType":"git","source":"https://github.com/Acme/tail.git"}},
            {"pluginId":"pdf@bundled","name":"pdf","version":"26.1","installed":true,
             "marketplaceSource":{"sourceType":"local","source":"/Users/x/.codex/bundled"}},
            {"pluginId":"gone@tail","installed":false},
            {"pluginId":"off@tail","installed":true,"enabled":false}],"available":[]}"#;
        let got = parse_codex(json).unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].plugin, "tail@tail");
        assert_eq!(got[0].marketplace_repo.as_deref(), Some("Acme/tail"));
        assert_eq!(got[0].version.as_deref(), Some("5.4.0"));
        assert_eq!(got[0].scope, "user");
        assert_eq!(got[1].marketplace_repo, None);
        assert!(parse_codex(b"not json").is_none());
        assert!(parse_codex(b"{}").is_none());
        for (source, want) in [
            ("acme/tail", Some("acme/tail")),
            ("acme/tail@v1", Some("acme/tail")),
            ("git@github.com:acme/tail.git", Some("acme/tail")),
            ("https://github.com/acme/tail/", Some("acme/tail")),
            ("https://gitlab.com/acme/tail.git", None),
            ("/local/path", None),
            ("./rel/x", None),
        ] {
            assert_eq!(github_repo(source).as_deref(), want, "{source}");
        }
    }

    #[test]
    fn opencode_plugin_list_keeps_npm_specs_only() {
        let home = std::env::temp_dir().join(format!("axl-oc-{}", uuid::Uuid::now_v7()));
        let dir = home.join(".config/opencode");
        std::fs::create_dir_all(&dir).unwrap();
        assert!(read_opencode(&home).is_none());
        std::fs::write(
            dir.join("opencode.jsonc"),
            r#"{
              // comments are fine
              "plugin": ["@acme/js@1.2.0", "bare", "./local.js", "file:../x", "git+https://x/y"],
            }"#,
        )
        .unwrap();
        let got = read_opencode(&home).unwrap();
        let names: Vec<_> = got
            .iter()
            .map(|p| (p.package.as_deref().unwrap(), p.version.as_deref()))
            .collect();
        assert_eq!(names, [("@acme/js", Some("1.2.0")), ("bare", None)]);
        let _ = std::fs::remove_dir_all(&home);
    }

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
