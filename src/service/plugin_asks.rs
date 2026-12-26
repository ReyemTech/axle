//! Asking a machine's user to install an expected plugin (docs/sources.md, "Installing
//! expected plugins"). A plugin is asked about when its source applies to the session's
//! project, the owner approved its install at the commit Axle serves, and this machine's last
//! report (`service::plugin_installs`) says it is missing. The question and the exact install
//! command go into the SessionStart text and `whoami`; the `plugin_answer` tool records the
//! user's answer. Axle runs nothing: the agent runs the command after the user says yes.
//!
//! An installed plugin whose version differs from the approved one (the manifest version
//! when the approval recorded one, else the commit) is asked about too: Update, Not now
//! (asked again next session) or Skip this version (remembered per machine, project, plugin
//! and version). When the harness updates the plugin's marketplace on its own, nothing is
//! asked: the update is only reported.
use serde::Serialize;
use time::{Duration, OffsetDateTime};

use crate::domain::Project;
use crate::service::skills;
use crate::service::sources::layout::ContentEntry;
use crate::store::{AgentSource, PendingChange, PluginAnswer, PluginInstall, Store, StoreResult};

/// At most this many questions a session.
pub const MAX_ASKS: usize = 3;
/// A `later` or `installed` answer is asked again after this long (or at a new commit).
pub const ASK_AGAIN: Duration = Duration::days(7);
/// The answers `plugin_answer` takes: an install question's, then an update question's.
pub const ANSWERS: [&str; 5] = ["installed", "later", "never", "updated", "skip"];
/// The pending-change kind of the "installed commit not approved" card on Needs you.
pub const COMMIT_KIND: &str = "plugin_commit";
/// The only harness whose installs are detected and whose command Axle builds (Codex and
/// OpenCode are a later step).
const HARNESS: &str = "claude-code";

/// One question for the user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Ask {
    /// The question's identity, `<plugin>@<owner/repo>`: what `plugin_answer` takes, so two
    /// sources offering the same plugin name stay apart.
    pub id: String,
    pub plugin: String,
    pub repo: String,
    /// The commit the owner approved, which Axle serves.
    pub commit: String,
    /// `install` (the plugin is missing) or `update` (an approved update is not installed).
    pub kind: &'static str,
    /// For an update: the installed version (manifest version or commit) and the approved
    /// one, which "Skip this version" remembers.
    pub installed: Option<String>,
    pub version: Option<String>,
    /// `machine`: the source applies to every project, so one answer covers the machine;
    /// `project`: it lists projects, so the answer is for this project only.
    pub scope: &'static str,
    /// What the source runs, counted by kind, in Axle's words.
    pub summary: String,
    pub question: String,
    pub options: [&'static str; 3],
    /// The exact command to run on the first option.
    pub command: String,
    /// The project the answer is stored for (`None`: the whole machine).
    #[serde(skip)]
    pub at: Option<uuid::Uuid>,
}

/// An approved update the harness installs on its own: reported, not asked about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Updating {
    pub id: String,
    pub plugin: String,
    pub repo: String,
    pub installed: String,
    pub version: String,
}

/// An expected plugin Axle will not ask about, with why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Refused {
    pub plugin: String,
    pub repo: String,
    pub reason: &'static str,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Asks {
    pub asks: Vec<Ask>,
    pub refused: Vec<Refused>,
    pub updating: Vec<Updating>,
}

pub use crate::shared::plugin_installs::{valid_commit, valid_name, valid_repo};

/// The install command, from validated names only, with the marketplace pinned to the
/// approved commit (`owner/repo#<sha>`, the CLI's GitHub source with a ref); `None` when any
/// part fails validation, so an unpinned command is never built. The source is quoted: `#`
/// is a glob operator under zsh's `extendedglob`, and every part is already plain ASCII.
pub fn command(plugin: &str, repo: &str, commit: &str, everywhere: bool) -> Option<String> {
    (valid_name(plugin) && valid_repo(repo) && valid_commit(commit)).then(|| {
        let scope = if everywhere { "user" } else { "local" };
        format!(
            "claude plugin install {plugin} --marketplace '{repo}#{commit}' --scope {scope} --json"
        )
    })
}

/// The update commands: add the marketplace again pinned at the approved commit (as the
/// install does), then update the plugin at the scope it is installed at; `None` when any
/// part fails validation. A plain `marketplace update` would keep a pinned marketplace at its
/// old commit and move a branch-tracking one to the branch head, past the approval. Claude
/// Code refuses the add while the marketplace's `extraKnownMarketplaces` entry in user
/// settings names another source, so [`settings_edit`] comes first.
pub fn update_command(
    plugin: &str,
    market: &str,
    repo: &str,
    commit: &str,
    scope: &str,
) -> Option<String> {
    (valid_name(plugin)
        && valid_name(market)
        && valid_repo(repo)
        && valid_commit(commit)
        && ["user", "project", "local"].contains(&scope))
    .then(|| {
        format!(
            "claude plugin marketplace add '{repo}#{commit}' --json && \
             claude plugin update {plugin}@{market} --scope {scope} --json"
        )
    })
}

/// The settings change an update needs before its command: the marketplace's declared source
/// pinned at the approved commit (`market` is validated by [`update_command`]).
pub fn settings_edit(market: &str, commit: &str) -> String {
    format!(
        "in `~/.claude/settings.json` (`$CLAUDE_CONFIG_DIR/settings.json` when that is set), set \
         `extraKnownMarketplaces.{market}.source.ref` to `{commit}` (add `ref` when it is \
         missing; change nothing else)"
    )
}

/// Whether two commits are the same, either one possibly abbreviated (7 or more digits).
fn same_commit(a: &str, b: &str) -> bool {
    let (a, b) = (a.to_ascii_lowercase(), b.to_ascii_lowercase());
    a.len().min(b.len()) >= 7 && (a.starts_with(&b) || b.starts_with(&a))
}

/// The installed and the approved version when they differ: the manifest versions when the
/// approval recorded one and the harness reports one, else the commits. `None` when the
/// install is current or nothing comparable is reported.
pub fn outdated(
    row: &PluginInstall,
    approved_version: Option<&str>,
    commit: &str,
) -> Option<(String, String)> {
    if let (Some(want), Some(have)) = (approved_version, row.version.as_deref()) {
        return older(have, want).then(|| (have.to_owned(), want.to_owned()));
    }
    let have = row.git_commit_sha.as_deref()?;
    (!same_commit(commit, have)).then(|| (have.to_owned(), commit.to_owned()))
}

/// Whether version `have` is behind `want`: by numeric dot-separated parts when both parse
/// (`1.10.0` is after `1.9.2`, and a newer install is not asked to go back), else whenever
/// they differ.
fn older(have: &str, want: &str) -> bool {
    let parts = |v: &str| -> Option<Vec<u64>> {
        v.trim_start_matches('v')
            .split('.')
            .map(|p| p.parse().ok())
            .collect()
    };
    match (parts(have), parts(want)) {
        (Some(h), Some(w)) => h < w,
        _ => have != want,
    }
}

/// The source's approved install decision at `commit`, when the owner approved one.
pub async fn approved_install(
    store: &dyn Store,
    source: &AgentSource,
    commit: &str,
) -> StoreResult<Option<PendingChange>> {
    let subject = format!("{} @ {commit}", source.repo);
    Ok(store
        .find_pending_change("source_install", &subject)
        .await?
        .filter(|c| c.state == "approved"))
}

/// The questions for a session of `harness` on `host` in `project`, at most [`MAX_ASKS`];
/// `since` is when the session started (a "Not now" to an update holds until then).
pub async fn for_session(
    store: &dyn Store,
    host: &str,
    harness: &str,
    project: Option<&Project>,
    since: Option<OffsetDateTime>,
    now: OffsetDateTime,
) -> StoreResult<Asks> {
    let mut out = Asks::default();
    if harness != HARNESS {
        return Ok(out);
    }
    let installs: Vec<_> = store
        .list_plugin_installs()
        .await?
        .into_iter()
        .filter(|r| r.host == host && r.harness == harness)
        .collect();
    // Without a report from this machine nothing is known to be missing.
    if installs.is_empty() {
        return Ok(out);
    }
    let answers = store.plugin_answers(host, harness).await?;
    let project_id = project.map(|p| p.id.as_uuid());
    let disables = match project_id {
        Some(id) => store.source_disables(id).await?,
        None => Vec::new(),
    };
    for source in store.list_sources().await? {
        let Some(layer) = skills::layer(&source, project) else {
            continue;
        };
        // Axle's own marketplace: `axl install` sets up its plugin, so it is not asked about.
        let built_in = source.origin.as_deref() == Some(crate::service::sources::ORIGIN_OFFICIAL);
        let disabled = disables
            .iter()
            .any(|d| d.kind == skills::KIND_SOURCE && d.target.eq_ignore_ascii_case(&source.repo));
        if source.mode == "serve" || built_in || disabled {
            continue;
        }
        let everywhere = layer == "workspace";
        let commit = skills::commit_of(&source).to_owned();
        let Some(change) = approved_install(store, &source, &commit).await? else {
            continue;
        };
        let rows: Vec<_> = installs
            .iter()
            .filter(|r| {
                r.repo.eq_ignore_ascii_case(&source.repo)
                    && (r.project_id.is_none() || r.project_id == project_id)
            })
            .collect();
        // This machine has not reported on this source for this project yet.
        if rows.is_empty() {
            continue;
        }
        let value = change.to_value.unwrap_or_default();
        let inventory: Vec<ContentEntry> = value
            .get("inventory")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        let mut names: Vec<&str> = value
            .get("plugins")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str())
            .collect();
        names.sort_unstable();
        names.dedup();
        let versions = value.get("versions");
        let commits = value.get("commits");
        let refused = refusal(&inventory);
        let summary = summary(&inventory);
        for name in names {
            // A project install wins over a user one, as in the harness.
            let installed = rows
                .iter()
                .filter(|r| r.installed && r.plugin.split('@').next() == Some(name))
                .max_by_key(|r| r.project_id.is_some());
            if let Some(row) = installed {
                let want = versions.and_then(|v| v.get(name)).and_then(|v| v.as_str());
                // A plugin from another repository is approved at its entry's commit.
                let approved = commits
                    .and_then(|c| c.get(name))
                    .and_then(|c| c.as_str())
                    .unwrap_or(&commit);
                let Some((have, want)) = outdated(row, want, approved) else {
                    continue;
                };
                let id = format!("{name}@{}", source.repo);
                if row.auto_update == Some(true) {
                    out.updating.push(Updating {
                        id,
                        plugin: name.into(),
                        repo: source.repo.clone(),
                        installed: have,
                        version: want,
                    });
                    continue;
                }
                if let Some(reason) = refused {
                    out.refused.push(Refused {
                        plugin: name.into(),
                        repo: source.repo.clone(),
                        reason,
                    });
                    continue;
                }
                let market = row.plugin.split_once('@').map_or("", |(_, m)| m);
                let scope = row.install_scope.as_deref().unwrap_or_default();
                let Some(command) = update_command(name, market, &source.repo, &commit, scope)
                else {
                    continue;
                };
                let answered = answers.iter().find(|a| {
                    a.project_id == project_id
                        && a.plugin == name
                        && a.repo.eq_ignore_ascii_case(&source.repo)
                });
                if answered.is_some_and(|a| quiet_update(a, &want, since, now)) {
                    continue;
                }
                if out.asks.len() < MAX_ASKS {
                    let question = format!(
                        "**{name}** ({}) has an update the owner approved: from {} to {}. \
                         {summary} Update it? It updates the {} install. Before the command, \
                         {}.",
                        source.repo,
                        label(&have),
                        label(&want),
                        if row.project_id.is_some() {
                            "project's"
                        } else {
                            "machine-wide"
                        },
                        settings_edit(market, &commit),
                    );
                    out.asks.push(Ask {
                        id,
                        plugin: name.into(),
                        repo: source.repo.clone(),
                        commit: commit.clone(),
                        kind: "update",
                        installed: Some(have),
                        version: Some(want),
                        scope: if row.project_id.is_some() {
                            "project"
                        } else {
                            "machine"
                        },
                        summary: summary.clone(),
                        question,
                        options: ["Update", "Not now", "Skip this version"],
                        command,
                        at: project_id,
                    });
                }
                continue;
            }
            if let Some(reason) = refused {
                out.refused.push(Refused {
                    plugin: name.into(),
                    repo: source.repo.clone(),
                    reason,
                });
                continue;
            }
            // A name that could carry shell text is never asked about.
            let Some(command) = command(name, &source.repo, &commit, everywhere) else {
                continue;
            };
            let at = if everywhere { None } else { project_id };
            let answered = answers.iter().find(|a| {
                a.project_id == at && a.plugin == name && a.repo.eq_ignore_ascii_case(&source.repo)
            });
            if answered.is_some_and(|a| quiet(a, &commit, now)) {
                continue;
            }
            if out.asks.len() < MAX_ASKS {
                out.asks.push(ask(
                    name,
                    &source.repo,
                    &commit,
                    project.filter(|_| !everywhere),
                    summary.clone(),
                    command,
                ));
            }
        }
    }
    Ok(out)
}

/// The plugins a fleet run in `project` installs itself: those of workspace sources the owner
/// set to `auto_install`, approved at the commit Axle serves, with names that validate and no
/// refusal. A source the project turned off is left out.
pub async fn auto_installs(
    store: &dyn Store,
    project: Option<&Project>,
) -> StoreResult<Vec<crate::shared::fleet::AutoPlugin>> {
    let disables = match project {
        Some(p) => store.source_disables(p.id.as_uuid()).await?,
        None => Vec::new(),
    };
    let mut out = Vec::new();
    for source in store.list_sources().await? {
        let disabled = disables
            .iter()
            .any(|d| d.kind == skills::KIND_SOURCE && d.target.eq_ignore_ascii_case(&source.repo));
        if !source.auto_install
            || source.applies_to != serde_json::json!("all")
            || source.mode == "serve"
            || disabled
        {
            continue;
        }
        let commit = skills::commit_of(&source).to_owned();
        let Some(change) = approved_install(store, &source, &commit).await? else {
            continue;
        };
        let value = change.to_value.unwrap_or_default();
        let inventory: Vec<ContentEntry> = value
            .get("inventory")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        if refusal(&inventory).is_some() {
            continue;
        }
        let mut allowed = vec![commit.clone()];
        allowed.extend(
            value["external"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|e| e["resolved_sha"].as_str())
                .filter(|s| valid_commit(s))
                .map(str::to_string),
        );
        let mut names: Vec<&str> = value["plugins"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str())
            .collect();
        names.sort_unstable();
        names.dedup();
        for name in names {
            if command(name, &source.repo, &commit, true).is_some() {
                out.push(crate::shared::fleet::AutoPlugin {
                    plugin: name.into(),
                    repo: source.repo.clone(),
                    commit: commit.clone(),
                    allowed: allowed.clone(),
                });
            }
        }
    }
    Ok(out)
}

/// Whether an earlier answer still holds: `never` always; `later` and `installed` for
/// [`ASK_AGAIN`] at the same approved commit.
fn quiet(a: &PluginAnswer, commit: &str, now: OffsetDateTime) -> bool {
    // An update answer (it names a version) says nothing about installing.
    a.version.is_none()
        && (a.answer == "never"
            || (["later", "installed"].contains(&a.answer.as_str())
                && a.approved_commit == commit
                && now < a.answered_at + ASK_AGAIN))
}

/// Whether an earlier answer to an update question still holds: `skip` for that approved
/// version; `updated` for [`ASK_AGAIN`] at that version; `later` for the rest of the session
/// it was given in.
fn quiet_update(
    a: &PluginAnswer,
    version: &str,
    since: Option<OffsetDateTime>,
    now: OffsetDateTime,
) -> bool {
    let same = a.version.as_deref() == Some(version);
    if a.version.is_none() {
        // An install answer says nothing about updating.
        return false;
    }
    match a.answer.as_str() {
        "skip" => same,
        "updated" => same && now < a.answered_at + ASK_AGAIN,
        "later" => since.is_some_and(|s| a.answered_at >= s),
        _ => false,
    }
}

/// A version as the question shows it: a commit abbreviated to 7 digits.
pub fn label(v: &str) -> &str {
    if valid_commit(v) { &v[..7] } else { v }
}

/// Why a source's plugins are refused for install, from its contents list.
fn refusal(inventory: &[ContentEntry]) -> Option<&'static str> {
    if inventory.iter().any(|e| e.kind == "command_source") {
        Some("its marketplace entry fetches it with a command Axle cannot read")
    } else if inventory.iter().any(|e| e.kind == "headers_helper") {
        Some("it runs a headersHelper command")
    } else {
        None
    }
}

/// What the source runs, counted by kind: "It runs 3 hooks and a binary."
pub fn summary(inventory: &[ContentEntry]) -> String {
    const KINDS: [(&str, &str, &str); 9] = [
        ("hook", "a hook", "hooks"),
        ("mcp_server", "an MCP server", "MCP servers"),
        ("lsp_server", "an LSP server", "LSP servers"),
        ("bin", "a binary", "binaries"),
        ("monitor", "a monitor", "monitors"),
        ("mod", "a mod", "mods"),
        ("agent", "an agent", "agents"),
        (
            "plugin_dependency",
            "a dependency plugin",
            "dependency plugins",
        ),
        ("npm_package", "an npm package", "npm packages"),
    ];
    let parts: Vec<String> = KINDS
        .iter()
        .filter_map(|(kind, one, many)| {
            match inventory.iter().filter(|e| e.kind == *kind).count() {
                0 => None,
                1 => Some((*one).to_string()),
                n => Some(format!("{n} {many}")),
            }
        })
        .collect();
    match parts.as_slice() {
        [] => "It lists nothing that runs code.".into(),
        [one] => format!("It runs {one}."),
        [rest @ .., last] => format!("It runs {} and {last}.", rest.join(", ")),
    }
}

fn ask(
    plugin: &str,
    repo: &str,
    commit: &str,
    project: Option<&Project>,
    summary: String,
    command: String,
) -> Ask {
    let short = &commit[..commit.len().min(7)];
    let head = format!("**{plugin}** ({repo} @ {short}, approved by the owner)");
    let check = "The command pins that commit, and Axle checks the installed commit at the next \
                 session start.";
    match project {
        None => Ask {
            question: format!(
                "{head} is set for all your projects. {summary} Install it? It will load in \
                 every repository on this machine, including ones Axle does not know. {check}"
            ),
            options: [
                "Install for all your projects on this machine",
                "Not now",
                "Never",
            ],
            scope: "machine",
            kind: "install",
            installed: None,
            version: None,
            at: None,
            id: format!("{plugin}@{repo}"),
            plugin: plugin.into(),
            repo: repo.into(),
            commit: commit.into(),
            summary,
            command,
        },
        Some(p) => Ask {
            question: format!(
                "{head} is set for this project ({}). {summary} Install it? {check}",
                p.key
            ),
            options: ["Install for this project", "Not now", "Never"],
            scope: "project",
            kind: "install",
            installed: None,
            version: None,
            at: Some(p.id.as_uuid()),
            id: format!("{plugin}@{repo}"),
            plugin: plugin.into(),
            repo: repo.into(),
            commit: commit.into(),
            summary,
            command,
        },
    }
}

/// The section the SessionStart text carries; `None` with nothing to ask or report.
pub fn section(asks: &Asks) -> Option<String> {
    if asks.asks.is_empty() && asks.updating.is_empty() {
        return None;
    }
    let mut text = String::from(
        "## Plugins to install or update\n\nThe owner approved these plugins for this machine: \
         each is missing or has an approved update. Ask the user each question with your \
         question tool (at most three this session; the axle `whoami` tool's `plugin_asks` has \
         them too). On the first option, run the command exactly (a project install or update \
         from the project's folder; an update question names a settings change to make first, \
         with your file edit tool), then tell the user to run `/reload-plugins`. Record every \
         answer with the axle `plugin_answer` tool and the question's `id`: for an install \
         `installed`, `later` (Not now) or `never`; for an update `updated`, `later` (Not \
         now) or `skip` (Skip this version).",
    );
    for (i, a) in asks.asks.iter().enumerate() {
        text.push_str(&format!(
            "\n\n{}. {}\n   id: `{}`\n   Options: 1. {} 2. {} 3. {}\n   Command: `{}`",
            i + 1,
            a.question,
            a.id,
            a.options[0],
            a.options[1],
            a.options[2],
            a.command
        ));
    }
    if !asks.updating.is_empty() {
        text.push_str(
            "\n\nThese approved updates install on their own (the harness auto-updates their \
             marketplace). Tell the user; ask nothing:",
        );
        for u in &asks.updating {
            text.push_str(&format!(
                "\n- **{}** ({}): from {} to {}",
                u.plugin,
                u.repo,
                label(&u.installed),
                label(&u.version)
            ));
        }
    }
    Some(text)
}

/// The commit check after a report: an installed plugin whose `gitCommitSha` is neither the
/// approved commit nor an external entry's pinned commit raises "installed commit not
/// approved" on Needs you, once per machine, plugin and installed commit.
pub async fn check_commit(
    store: &dyn Store,
    source: &AgentSource,
    host: &str,
    harness: &str,
    plugin: &str,
    installed: &str,
    now: OffsetDateTime,
) -> StoreResult<()> {
    let commit = skills::commit_of(source);
    let Some(change) = approved_install(store, source, commit).await? else {
        return Ok(());
    };
    let same = |c: &str| same_commit(c, installed);
    let externals = change
        .to_value
        .as_ref()
        .and_then(|v| v.get("external"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let pinned = externals
        .iter()
        .filter_map(|e| e.get("resolved_sha").and_then(|s| s.as_str()));
    if same(commit) || pinned.into_iter().any(same) {
        return Ok(());
    }
    // A commit the owner approved earlier is only behind: the update question covers it.
    if valid_commit(installed)
        && approved_install(store, source, &installed.to_ascii_lowercase())
            .await?
            .is_some()
    {
        return Ok(());
    }
    let subject = format!(
        "{}: {plugin} on {host}/{harness} @ {installed}",
        source.repo
    );
    if store
        .find_pending_change(COMMIT_KIND, &subject)
        .await?
        .is_some()
    {
        return Ok(());
    }
    store
        .create_pending_change(&crate::store::PendingChangeWrite {
            id: uuid::Uuid::now_v7(),
            kind: COMMIT_KIND.into(),
            subject,
            from_value: None,
            to_value: Some(serde_json::json!({
                "repo": source.repo,
                "plugin": plugin,
                "host": host,
                "harness": harness,
                "installed_commit": installed,
                "approved_commit": commit,
            })),
            snapshot_id: None,
            created_at: now,
        })
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(kind: &str) -> ContentEntry {
        ContentEntry {
            kind: kind.into(),
            name: String::new(),
            detail: String::new(),
            path: String::new(),
            repo: String::new(),
            commit: String::new(),
        }
    }

    #[test]
    fn the_command_is_built_from_validated_names_only_and_pins_the_commit() {
        let sha = "3f2a91c0123456789abcdef0123456789abcdef0";
        assert_eq!(
            command("impeccable", "pbakaus/impeccable", sha, true).as_deref(),
            Some(
                "claude plugin install impeccable --marketplace \
                 'pbakaus/impeccable#3f2a91c0123456789abcdef0123456789abcdef0' --scope user --json"
            )
        );
        assert!(
            command("p", "a/b", sha, false)
                .unwrap()
                .contains("--scope local")
        );
        for bad in [
            "x; rm -rf ~",
            "$(id)",
            "-flag",
            "a b",
            "",
            "`x`",
            ".hidden",
            "é",
            "a'b",
        ] {
            assert_eq!(command(bad, "a/b", sha, true), None, "{bad:?}");
            assert_eq!(
                command("p", &format!("{bad}/b"), sha, true),
                None,
                "{bad:?}"
            );
        }
        assert_eq!(command("p", "a/b/c", sha, true), None);
        assert_eq!(command("p", "a", sha, true), None);
        // Never unpinned: no command without a full commit SHA.
        let not_hex = "g".repeat(40);
        for bad in ["", "main", "3f2a91c", "x' ; id; '", not_hex.as_str()] {
            assert_eq!(command("p", "a/b", bad, true), None, "{bad:?}");
        }
    }

    #[test]
    fn a_version_is_older_by_its_numeric_parts() {
        assert!(older("1.9.2", "1.10.0"));
        assert!(!older("1.10.0", "1.9.2"));
        assert!(!older("2.0.0", "2.0.0"));
        assert!(older("v1.2", "1.3"));
        assert!(older("1.2.0-beta", "1.2.0"));
    }

    #[test]
    fn summary_counts_kinds_and_refusals_win() {
        let inv = [entry("hook"), entry("hook"), entry("hook"), entry("bin")];
        assert_eq!(summary(&inv), "It runs 3 hooks and a binary.");
        assert_eq!(summary(&[]), "It lists nothing that runs code.");
        let three = [entry("mcp_server"), entry("agent"), entry("npm_package")];
        assert_eq!(
            summary(&three),
            "It runs an MCP server, an agent and an npm package."
        );
        assert_eq!(refusal(&inv), None);
        assert!(refusal(&[entry("headers_helper")]).is_some());
        assert!(refusal(&[entry("command_source")]).is_some());
    }

    #[test]
    fn answers_hold_until_they_lapse_or_the_commit_moves() {
        let now = OffsetDateTime::UNIX_EPOCH + Duration::days(100);
        let a = |answer: &str, days: i64| PluginAnswer {
            host: "h".into(),
            harness: HARNESS.into(),
            project_id: None,
            repo: "a/b".into(),
            plugin: "p".into(),
            answer: answer.into(),
            approved_commit: "c1".into(),
            version: None,
            answered_at: now - Duration::days(days),
        };
        assert!(quiet(&a("never", 400), "c2", now));
        assert!(quiet(&a("later", 6), "c1", now));
        assert!(!quiet(&a("later", 8), "c1", now));
        assert!(!quiet(&a("later", 1), "c2", now));
        assert!(quiet(&a("installed", 1), "c1", now));
    }
}
