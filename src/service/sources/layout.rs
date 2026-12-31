//! Recognizes text-only skills and inventory entries in Claude Code and Codex plugin layouts.
use std::collections::BTreeMap;

use super::{DroppedPart, Skill, SourceContents, inspect_files};

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ExternalGitEntry {
    pub repo: String,
    pub path: Option<String>,
    pub reference: Option<String>,
    pub resolved_sha: Option<String>,
    /// The marketplace entry's plugin name: its approved commit is this entry's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LayoutContents {
    pub contents: SourceContents,
    pub external: Vec<ExternalGitEntry>,
    /// A file or external repository could not be read this time (a transient failure, not
    /// a cap): the read is not a complete snapshot of the commit.
    pub incomplete: bool,
    /// Everything the plugin runs or pulls in, for the contents card (`inventory`).
    pub inventory: Vec<ContentEntry>,
    /// The plugin names the manifests declare (`plugin.json`'s and each marketplace entry's
    /// `name`), as written: `service::plugin_asks` validates one before building a command.
    pub plugins: Vec<String>,
    /// Each plugin's manifest `version`, where its manifest sets one: what an update is
    /// compared by (`service::plugin_asks`), before the commit.
    pub versions: BTreeMap<String, String>,
    /// The approved commit of each plugin that lives in another repository (its marketplace
    /// entry's resolved SHA): what its installed `gitCommitSha` is compared with.
    pub commits: BTreeMap<String, String>,
    /// The npm package spec (`package@version`, or `package`) of each plugin whose
    /// marketplace entry fetches it from npm: what an OpenCode install adds.
    pub packages: BTreeMap<String, String>,
    /// The marketplace's `name`, as Codex names it once added: `.agents/plugins/
    /// marketplace.json`'s when the tree has one, else the first `marketplace.json`'s.
    pub marketplace: Option<String>,
}

/// One thing a plugin runs or pulls in: a hook, MCP or LSP server, `bin/` file, monitor, mod,
/// agent, dependency plugin or npm package, with the file that declares it. `repo` and
/// `commit` say where that file is (set by the fetch; empty from `inspect_layout` alone).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub struct ContentEntry {
    pub kind: String,
    pub name: String,
    pub detail: String,
    pub path: String,
    #[serde(default)]
    pub repo: String,
    #[serde(default)]
    pub commit: String,
}

impl ContentEntry {
    fn new(kind: &str, name: &str, detail: String, path: &str) -> Self {
        ContentEntry {
            kind: kind.into(),
            name: name.into(),
            detail,
            path: path.into(),
            repo: String::new(),
            commit: String::new(),
        }
    }

    /// What identifies the entry across commits: everything but where its file is.
    fn key(&self) -> (&str, &str, &str, &str) {
        (&self.kind, &self.name, &self.detail, &self.path)
    }

    /// The entry's file on GitHub at its commit, when the fetch recorded one.
    pub fn url(&self) -> Option<String> {
        (!self.repo.is_empty() && !self.commit.is_empty()).then(|| {
            format!(
                "https://github.com/{}/blob/{}/{}",
                self.repo, self.commit, self.path
            )
        })
    }
}

/// What an update changes in the contents list: entries only in `new`, then only in `old`.
pub fn inventory_changes(
    old: &[ContentEntry],
    new: &[ContentEntry],
) -> (Vec<ContentEntry>, Vec<ContentEntry>) {
    let had = |list: &[ContentEntry], e: &ContentEntry| list.iter().any(|x| x.key() == e.key());
    (
        new.iter().filter(|e| !had(old, e)).cloned().collect(),
        old.iter().filter(|e| !had(new, e)).cloned().collect(),
    )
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
        inventory: inventory(&files),
        plugins: Vec::new(),
        versions: BTreeMap::new(),
        commits: BTreeMap::new(),
        packages: BTreeMap::new(),
        marketplace: None,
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
    result.plugins.sort();
    result.plugins.dedup();
    result
}

fn out_drop(result: &mut LayoutContents, path: &str, reason: &str) {
    result.contents.dropped.push(DroppedPart {
        path: path.into(),
        reason: reason.into(),
    });
}

fn inventory_manifest(path: &str, value: &serde_json::Value, out: &mut LayoutContents) {
    let name = |v: &serde_json::Value| v.get("name").and_then(|n| n.as_str()).map(str::to_owned);
    // Manifests are read in path order, so a plugin's own `plugin.json` version, read after
    // the marketplace entry, wins, as in the harness.
    let version = |v: &serde_json::Value, out: &mut LayoutContents| {
        if let (Some(n), Some(ver)) = (name(v), v.get("version").and_then(|n| n.as_str())) {
            out.versions.insert(n, ver.to_owned());
        }
    };
    if path.ends_with("plugin.json") {
        out.plugins.extend(name(value));
        version(value, out);
    }
    if path.ends_with("marketplace.json")
        && (out.marketplace.is_none() || path.ends_with(".agents/plugins/marketplace.json"))
        && let Some(n) = name(value)
    {
        out.marketplace = Some(n);
    }
    if let Some(plugins) = value.get("plugins").and_then(serde_json::Value::as_array) {
        for plugin in plugins {
            out.plugins.extend(name(plugin));
            version(plugin, out);
            let src = plugin.get("source").unwrap_or(plugin);
            if src.get("source").and_then(serde_json::Value::as_str) == Some("npm")
                && let (Some(n), Some(package)) =
                    (name(plugin), src.get("package").and_then(|p| p.as_str()))
            {
                let spec = match src.get("version").and_then(|v| v.as_str()) {
                    Some(v) => format!("{package}@{v}"),
                    None => package.to_owned(),
                };
                out.packages.insert(n, spec);
            }
            if src.get("source").and_then(serde_json::Value::as_str) == Some("github")
                && let Some(repo) = src.get("repo").and_then(serde_json::Value::as_str)
            {
                out.external.push(ExternalGitEntry {
                    plugin: name(plugin),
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

/// The contents list of a tree: every hook, server, `bin/` file, monitor, mod, agent,
/// dependency plugin and npm package, read from the files and manifests, sorted, deduped.
fn inventory(files: &BTreeMap<String, Vec<u8>>) -> Vec<ContentEntry> {
    let json = |path: &str| {
        files
            .get(path)
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(b).ok())
    };
    let mut out = Vec::new();
    for (path, bytes) in files {
        let parts: Vec<&str> = path.split('/').collect();
        let file = parts.last().copied().unwrap_or("");
        let dirs = &parts[..parts.len().saturating_sub(1)];
        let in_dir = |d: &str| dirs.contains(&d);
        if in_dir("bin") {
            out.push(ContentEntry::new("bin", file, String::new(), path));
        }
        if in_dir("agents") && file.ends_with(".md") {
            out.push(ContentEntry::new(
                "agent",
                file.trim_end_matches(".md"),
                String::new(),
                path,
            ));
        }
        for (dir, kind) in [("monitors", "monitor"), ("mods", "mod")] {
            if in_dir(dir) && !file.ends_with(".json") {
                out.push(ContentEntry::new(kind, file, String::new(), path));
            }
        }
        let Some(value) = serde_json::from_slice::<serde_json::Value>(bytes).ok() else {
            continue;
        };
        if has_key(&value, "headersHelper", 0) {
            out.push(ContentEntry::new(
                "headers_helper",
                "",
                "runs a command for request headers".into(),
                path,
            ));
        }
        if file == "hooks.json" && in_dir("hooks") {
            hooks(&value, path, &mut out);
        } else if file == ".mcp.json" {
            servers(
                "mcp_server",
                value.get("mcpServers").unwrap_or(&value),
                path,
                &mut out,
            );
        } else if file == ".lsp.json" {
            servers(
                "lsp_server",
                value.get("lspServers").unwrap_or(&value),
                path,
                &mut out,
            );
        } else if file == "package.json" {
            for key in ["dependencies", "optionalDependencies", "peerDependencies"] {
                for (name, version) in value
                    .get(key)
                    .and_then(|v| v.as_object())
                    .into_iter()
                    .flatten()
                {
                    out.push(ContentEntry::new("npm_package", name, text(version), path));
                }
            }
        } else if file == "plugin.json" {
            let root = plugin_root(path);
            plugin_entry(&value, path, &root, &json, &mut out);
        } else if file == "marketplace.json" {
            let root = plugin_root(path);
            for plugin in value
                .get("plugins")
                .and_then(|v| v.as_array())
                .into_iter()
                .flatten()
            {
                let src = plugin.get("source");
                // A source that runs a command to fetch the plugin: Axle cannot read it.
                if src.and_then(|s| s.get("source")).and_then(|s| s.as_str()) == Some("command")
                    || src.and_then(|s| s.get("command")).is_some()
                {
                    let name = plugin.get("name").and_then(|n| n.as_str()).unwrap_or("");
                    let run = src.map(command).unwrap_or_default();
                    out.push(ContentEntry::new("command_source", name, run, path));
                }
                if src.and_then(|s| s.get("source")).and_then(|s| s.as_str()) == Some("npm")
                    && let Some(package) =
                        src.and_then(|s| s.get("package")).and_then(|s| s.as_str())
                {
                    let version = src
                        .and_then(|s| s.get("version"))
                        .map(text)
                        .unwrap_or_default();
                    out.push(ContentEntry::new("npm_package", package, version, path));
                }
                // An entry may declare its plugin's parts inline (`strict: false`).
                plugin_entry(plugin, path, &root, &json, &mut out);
            }
        }
    }
    out.sort();
    out.dedup_by(|a, b| a.key() == b.key());
    out
}

/// The parts one plugin manifest (or marketplace entry) declares inline or by path.
fn plugin_entry(
    value: &serde_json::Value,
    path: &str,
    root: &str,
    json: &dyn Fn(&str) -> Option<serde_json::Value>,
    out: &mut Vec<ContentEntry>,
) {
    // A string names a file relative to the plugin root; it is read when the tree has it.
    let referenced = |v: &serde_json::Value| -> Option<(String, Option<serde_json::Value>)> {
        let rel = v.as_str()?.trim_start_matches("./");
        let full = if root.is_empty() {
            rel.to_owned()
        } else {
            format!("{root}/{rel}")
        };
        let read = json(&full);
        Some((full, read))
    };
    if let Some(h) = value.get("hooks") {
        match referenced(h) {
            Some((file, Some(v))) => hooks(&v, &file, out),
            Some((file, None)) => out.push(ContentEntry::new(
                "hook",
                "",
                "referenced file".into(),
                &file,
            )),
            None => hooks(h, path, out),
        }
    }
    for (key, kind) in [("mcpServers", "mcp_server"), ("lspServers", "lsp_server")] {
        let Some(v) = value.get(key) else { continue };
        match referenced(v) {
            Some((file, Some(read))) => servers(kind, read.get(key).unwrap_or(&read), &file, out),
            Some((file, None)) => {
                out.push(ContentEntry::new(kind, "", "referenced file".into(), &file))
            }
            None => servers(kind, v, path, out),
        }
    }
    for (key, kind) in [
        ("monitors", "monitor"),
        ("mods", "mod"),
        ("agents", "agent"),
    ] {
        match value.get(key) {
            Some(serde_json::Value::Object(map)) => {
                for (name, v) in map {
                    out.push(ContentEntry::new(kind, name, command(v), path));
                }
            }
            Some(serde_json::Value::Array(list)) => {
                for v in list {
                    let name = v
                        .as_str()
                        .or_else(|| v.get("name").and_then(|n| n.as_str()));
                    out.push(ContentEntry::new(
                        kind,
                        name.unwrap_or(""),
                        command(v),
                        path,
                    ));
                }
            }
            Some(v @ serde_json::Value::String(_)) => {
                out.push(ContentEntry::new(kind, "", text(v), path));
            }
            _ => {}
        }
    }
    for dep in value
        .get("dependencies")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
    {
        let name = dep
            .as_str()
            .or_else(|| dep.get("name").and_then(|n| n.as_str()));
        let detail = dep.get("version").map(text).unwrap_or_default();
        out.push(ContentEntry::new(
            "plugin_dependency",
            name.unwrap_or(""),
            detail,
            path,
        ));
    }
}

/// Claude Code hooks: `{"hooks": {"<Event>": [{"matcher": "...", "hooks": [{"command": "..."}]}]}}`
/// (the outer `hooks` key is optional inline in a manifest).
fn hooks(value: &serde_json::Value, path: &str, out: &mut Vec<ContentEntry>) {
    let events = value.get("hooks").unwrap_or(value);
    for (event, groups) in events.as_object().into_iter().flatten() {
        for group in groups.as_array().into_iter().flatten() {
            let matcher = group.get("matcher").and_then(|m| m.as_str()).unwrap_or("");
            for hook in group
                .get("hooks")
                .and_then(|h| h.as_array())
                .into_iter()
                .flatten()
            {
                let run = command(hook);
                let detail = if matcher.is_empty() {
                    run
                } else {
                    format!("matcher {matcher}: {run}")
                };
                out.push(ContentEntry::new("hook", event, detail, path));
            }
        }
    }
}

fn servers(kind: &str, value: &serde_json::Value, path: &str, out: &mut Vec<ContentEntry>) {
    for (name, server) in value.as_object().into_iter().flatten() {
        out.push(ContentEntry::new(kind, name, command(server), path));
    }
}

/// The command line (or URL, or prompt) an entry runs, as one line.
fn command(v: &serde_json::Value) -> String {
    if let Some(cmd) = v.get("command").and_then(|c| c.as_str()) {
        let args = v
            .get("args")
            .and_then(|a| a.as_array())
            .into_iter()
            .flatten()
            .map(text);
        return std::iter::once(cmd.to_owned())
            .chain(args)
            .collect::<Vec<_>>()
            .join(" ");
    }
    ["url", "prompt", "type"]
        .iter()
        .find_map(|k| v.get(*k).and_then(|x| x.as_str()))
        .unwrap_or("")
        .to_owned()
}

/// Whether `key` is an object key anywhere in `v` (nesting bounded).
fn has_key(v: &serde_json::Value, key: &str, depth: usize) -> bool {
    depth < 16
        && match v {
            serde_json::Value::Object(map) => {
                map.contains_key(key) || map.values().any(|x| has_key(x, key, depth + 1))
            }
            serde_json::Value::Array(list) => list.iter().any(|x| has_key(x, key, depth + 1)),
            _ => false,
        }
}

fn text(v: &serde_json::Value) -> String {
    v.as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| v.to_string())
}

/// The folder a manifest describes: its own, or its parent's for `.claude-plugin/` and
/// `.codex-plugin/`.
fn plugin_root(manifest: &str) -> String {
    let dir = manifest.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
    match dir.rsplit_once('/') {
        Some((parent, ".claude-plugin" | ".codex-plugin")) => parent.to_owned(),
        None if matches!(dir, ".claude-plugin" | ".codex-plugin") => String::new(),
        _ => dir.to_owned(),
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
        assert_eq!(result.external[0].plugin.as_deref(), Some("extra"));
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

    #[test]
    fn inventory_lists_what_a_plugin_runs_and_diffs_an_update() {
        let plugin = br#"{"name":"p","hooks":"./hooks/hooks.json","mcpServers":{"db":{"command":"npx","args":["db-mcp"]}},"lspServers":{"rust":{"command":"rust-analyzer"}},"monitors":{"watch":{"command":"tail"}},"mods":["theme"],"dependencies":["helper@market"]}"#;
        let hooks = br#"{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"./bin/guard"}]}]}}"#;
        let files = [
            (
                "plug/.claude-plugin/plugin.json".to_owned(),
                plugin.to_vec(),
            ),
            ("plug/hooks/hooks.json".to_owned(), hooks.to_vec()),
            ("plug/bin/guard".to_owned(), b"#!/bin/sh".to_vec()),
            ("plug/agents/reviewer.md".to_owned(), b"Review".to_vec()),
            (
                "plug/package.json".to_owned(),
                br#"{"dependencies":{"left-pad":"1.0.0"}}"#.to_vec(),
            ),
            (
                "plug/skills/a/SKILL.md".to_owned(),
                b"---\nname: a\n---\nA".to_vec(),
            ),
        ];
        let got = inspect_layout(files.clone()).inventory;
        let seen: Vec<(&str, &str, &str)> = got
            .iter()
            .map(|e| (e.kind.as_str(), e.name.as_str(), e.detail.as_str()))
            .collect();
        for want in [
            ("hook", "PreToolUse", "matcher Bash: ./bin/guard"),
            ("mcp_server", "db", "npx db-mcp"),
            ("lsp_server", "rust", "rust-analyzer"),
            ("monitor", "watch", "tail"),
            ("mod", "theme", ""),
            ("plugin_dependency", "helper@market", ""),
            ("bin", "guard", ""),
            ("agent", "reviewer", ""),
            ("npm_package", "left-pad", "1.0.0"),
        ] {
            assert!(seen.contains(&want), "{want:?} missing from {seen:?}");
        }
        assert!(
            got.iter()
                .any(|e| e.kind == "hook" && e.path == "plug/hooks/hooks.json")
        );

        let mut next = files.to_vec();
        next.retain(|(p, _)| !p.ends_with("package.json"));
        next.push(("plug/bin/extra".into(), b"x".to_vec()));
        let (added, removed) = inventory_changes(&got, &inspect_layout(next).inventory);
        assert_eq!(
            added.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
            ["extra"]
        );
        assert_eq!(
            removed.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
            ["left-pad"]
        );
    }

    #[test]
    fn npm_packages_and_the_codex_marketplace_name_are_recorded() {
        let claude = br#"{"name":"claude-name","plugins":[{"name":"js","source":{"source":"npm","package":"@acme/js","version":"1.2.0"}},{"name":"bare","source":{"source":"npm","package":"bare"}},{"name":"local","source":"./local"}]}"#;
        let codex = br#"{"name":"codex-name","plugins":[]}"#;
        let result = inspect_layout([
            (".agents/plugins/marketplace.json".into(), codex.to_vec()),
            (".claude-plugin/marketplace.json".into(), claude.to_vec()),
        ]);
        let packages: Vec<_> = result
            .packages
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        assert_eq!(packages, [("bare", "bare"), ("js", "@acme/js@1.2.0")]);
        assert_eq!(result.marketplace.as_deref(), Some("codex-name"));
        let only = inspect_layout([(".claude-plugin/marketplace.json".into(), claude.to_vec())]);
        assert_eq!(only.marketplace.as_deref(), Some("claude-name"));
    }

    #[test]
    fn plugin_names_and_refused_parts_are_recorded() {
        let marketplace = br#"{"plugins":[{"name":"good","source":"./good","version":"0.9"},{"name":"fetched","version":"2.0","source":{"source":"command","command":"curl"}}]}"#;
        let mcp = br#"{"mcpServers":{"api":{"type":"http","url":"https://x","headersHelper":"./bin/h"}}}"#;
        let result = inspect_layout([
            (
                ".claude-plugin/marketplace.json".into(),
                marketplace.to_vec(),
            ),
            (
                "good/.claude-plugin/plugin.json".into(),
                br#"{"name":"good","version":"1.0.0"}"#.to_vec(),
            ),
            ("good/.mcp.json".into(), mcp.to_vec()),
        ]);
        assert_eq!(result.plugins, ["fetched", "good"]);
        // The plugin's own manifest version wins over its marketplace entry's.
        let versions: Vec<_> = result.versions.iter().collect();
        assert_eq!(
            versions,
            [
                (&"fetched".into(), &"2.0".into()),
                (&"good".into(), &"1.0.0".into())
            ]
        );
        let kinds: Vec<(&str, &str)> = result
            .inventory
            .iter()
            .map(|e| (e.kind.as_str(), e.name.as_str()))
            .collect();
        assert!(kinds.contains(&("command_source", "fetched")), "{kinds:?}");
        assert!(kinds.contains(&("headers_helper", "")), "{kinds:?}");
    }

    #[test]
    fn either_command_source_shape_is_refused() {
        // Each shape on its own: a `command` key, or `"source": "command"`.
        for source in [r#"{"command":"curl"}"#, r#"{"source":"command"}"#] {
            let marketplace = format!(r#"{{"plugins":[{{"name":"fetched","source":{source}}}]}}"#);
            let result = inspect_layout([(
                ".claude-plugin/marketplace.json".into(),
                marketplace.into_bytes(),
            )]);
            assert!(
                result
                    .inventory
                    .iter()
                    .any(|e| e.kind == "command_source" && e.name == "fetched"),
                "{source}: {:?}",
                result.inventory
            );
        }
    }

    #[test]
    fn skill_only_plugin_has_an_empty_inventory() {
        let result = inspect_layout([
            (
                ".claude-plugin/plugin.json".into(),
                br#"{"name":"s"}"#.to_vec(),
            ),
            ("skills/a/SKILL.md".into(), b"---\nname: a\n---\nA".to_vec()),
        ]);
        assert!(result.inventory.is_empty());
        assert_eq!(plugin_root(".claude-plugin/plugin.json"), "");
        assert_eq!(plugin_root("x/.codex-plugin/plugin.json"), "x");
        assert_eq!(
            plugin_root(".agents/plugins/pack/plugin.json"),
            ".agents/plugins/pack"
        );
    }
}
