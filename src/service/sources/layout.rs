//! Recognizes text-only skills and inventory entries in Claude Code and Codex plugin layouts.
use std::collections::BTreeMap;

use super::{DroppedPart, Skill, SourceContents, inspect_files};

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ExternalGitEntry {
    pub repo: String,
    pub path: Option<String>,
    pub reference: Option<String>,
    pub resolved_sha: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LayoutContents {
    pub contents: SourceContents,
    pub external: Vec<ExternalGitEntry>,
    /// A file or external repository could not be read this time (a transient failure, not
    /// a cap): the read is not a complete snapshot of the commit.
    pub incomplete: bool,
}

/// Detect a standalone Agent Skill, Claude marketplace/plugin, or Codex plugin tree.
/// External git sources are surfaced as references and must be fetched at a resolved SHA by
/// the caller; branches and tags are never followed as mutable inputs.
pub fn inspect_layout(files: impl IntoIterator<Item = (String, Vec<u8>)>) -> LayoutContents {
    let files: BTreeMap<_, _> = files.into_iter().collect();
    let mut result = LayoutContents {
        contents: inspect_files(files.iter().map(|(p, b)| (p.clone(), b.clone()))),
        external: Vec::new(),
        incomplete: false,
    };
    for (path, bytes) in &files {
        if (path.contains("/commands/") || path.starts_with("commands/"))
            && let Ok(text) = std::str::from_utf8(bytes)
        {
            if text.lines().any(|line| {
                let reference = line.trim_start().strip_prefix('@').unwrap_or("").trim();
                reference.starts_with('/')
                    || reference.starts_with("../")
                    || reference.starts_with("~/")
            }) {
                out_drop(
                    &mut result,
                    path,
                    "command has an external @ include and was refused",
                );
                continue;
            }
            let name = path
                .rsplit('/')
                .next()
                .unwrap_or(path)
                .trim_end_matches(".md");
            if !text.trim().is_empty() {
                result.contents.skills.push(Skill {
                    name: name.to_owned(),
                    description: text
                        .lines()
                        .find(|l| !l.trim().is_empty())
                        .unwrap_or("")
                        .trim()
                        .to_owned(),
                    body: text.trim().to_owned(),
                    always: false,
                    path: path.clone(),
                    files: BTreeMap::new(),
                });
            }
        }
        if path.ends_with("marketplace.json") || path.ends_with("plugin.json") {
            let Some(value) = std::str::from_utf8(bytes)
                .ok()
                .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
            else {
                result.contents.dropped.push(DroppedPart {
                    path: path.clone(),
                    reason: "invalid plugin manifest".into(),
                });
                continue;
            };
            inventory_manifest(path, &value, &mut result);
        }
    }
    result
        .external
        .sort_by(|a, b| a.repo.cmp(&b.repo).then(a.reference.cmp(&b.reference)));
    result
}

fn out_drop(result: &mut LayoutContents, path: &str, reason: &str) {
    result.contents.dropped.push(DroppedPart {
        path: path.into(),
        reason: reason.into(),
    });
}

fn inventory_manifest(path: &str, value: &serde_json::Value, out: &mut LayoutContents) {
    if let Some(plugins) = value.get("plugins").and_then(serde_json::Value::as_array) {
        for plugin in plugins {
            let src = plugin.get("source").unwrap_or(plugin);
            if src.get("source").and_then(serde_json::Value::as_str) == Some("github")
                && let Some(repo) = src.get("repo").and_then(serde_json::Value::as_str)
            {
                out.external.push(ExternalGitEntry {
                    repo: repo.to_owned(),
                    path: src
                        .get("path")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned),
                    reference: src
                        .get("ref")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned),
                    resolved_sha: src
                        .get("sha")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned),
                });
            }
        }
    }
    // Manifests describe executable plugin surfaces. Their names are inventoried for owner
    // approval; the manifest itself is never interpreted as executable configuration.
    out.contents.requires_install_approval = true;
    if !out.contents.dropped.iter().any(|d| d.path == path) {
        out.contents.dropped.push(DroppedPart {
            path: path.into(),
            reason: "plugin manifest needs owner approval".into(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marketplace_external_entry_is_inventory_only() {
        let marketplace = br#"{"plugins":[{"name":"extra","source":{"source":"github","repo":"team/extra","ref":"v1","sha":"0123456789012345678901234567890123456789"}}]}"#;
        let result = inspect_layout([
            (
                ".claude-plugin/marketplace.json".into(),
                marketplace.to_vec(),
            ),
            (
                "skills/guide/SKILL.md".into(),
                b"---\nname: guide\n---\nGuide body".to_vec(),
            ),
        ]);
        assert_eq!(result.contents.skills.len(), 1);
        assert!(result.contents.requires_install_approval);
        assert_eq!(result.external[0].repo, "team/extra");
        assert_eq!(
            result.external[0].resolved_sha.as_deref(),
            Some("0123456789012345678901234567890123456789")
        );
    }

    #[test]
    fn claude_and_codex_plugin_layouts_surface_text_skills() {
        let plugin = br#"{"name":"sample","skills":["skills/check/SKILL.md"]}"#;
        let result = inspect_layout([
            (".claude-plugin/plugin.json".into(), plugin.to_vec()),
            (
                "skills/check/SKILL.md".into(),
                b"---\nname: check\n---\nCheck this.".to_vec(),
            ),
            (".agents/plugins/pack/plugin.json".into(), plugin.to_vec()),
            (
                ".agents/plugins/pack/skills/verify/SKILL.md".into(),
                b"---\nname: verify\n---\nVerify this.".to_vec(),
            ),
        ]);
        assert!(result.contents.requires_install_approval);
        assert_eq!(
            result
                .contents
                .skills
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>(),
            ["check", "verify"]
        );
    }

    #[test]
    fn refuses_command_with_outside_at_include_and_maps_self_contained_command() {
        let result = inspect_layout([
            ("commands/build.md".into(), b"Build checklist".to_vec()),
            ("commands/refuse.md".into(), b"@../outside.md".to_vec()),
        ]);
        assert!(result.contents.skills.iter().any(|s| s.name == "build"));
        assert!(!result.contents.skills.iter().any(|s| s.name == "refuse"));
        assert!(
            result
                .contents
                .dropped
                .iter()
                .any(|d| d.path.ends_with("refuse.md"))
        );
    }
}
