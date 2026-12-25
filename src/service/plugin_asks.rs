//! Asking a machine's user to install an expected plugin (docs/sources.md, "Installing
//! expected plugins"). A plugin is asked about when its source applies to the session's
//! project, the owner approved its install at the commit Axle serves, and this machine's last
//! report (`service::plugin_installs`) says it is missing. The question and the exact install
//! command go into the SessionStart text and `whoami`; the `plugin_answer` tool records the
//! user's answer. Axle runs nothing: the agent runs the command after the user says yes.
use serde::Serialize;
use time::{Duration, OffsetDateTime};

use crate::domain::Project;
use crate::service::skills;
use crate::service::sources::layout::ContentEntry;
use crate::store::{AgentSource, PendingChange, PluginAnswer, Store, StoreResult};

/// At most this many questions a session.
pub const MAX_ASKS: usize = 3;
/// A `later` or `installed` answer is asked again after this long (or at a new commit).
pub const ASK_AGAIN: Duration = Duration::days(7);
/// The answers `plugin_answer` takes.
pub const ANSWERS: [&str; 3] = ["installed", "later", "never"];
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
    /// `machine`: the source applies to every project, so one answer covers the machine;
    /// `project`: it lists projects, so the answer is for this project only.
    pub scope: &'static str,
    /// What the source runs, counted by kind, in Axle's words.
    pub summary: String,
    pub question: String,
    pub options: [&'static str; 3],
    /// The exact command to run on the first option.
    pub command: String,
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
}

/// A GitHub `owner/repo`: each part ASCII letters, digits, `-`, `_` and `.`, not starting
/// with `-` or `.`. Nothing else ever reaches a command line.
pub fn valid_repo(repo: &str) -> bool {
    let mut parts = repo.split('/');
    let ok = |p: Option<&str>| p.is_some_and(|p| valid_name(p) && p.len() <= 100);
    ok(parts.next()) && ok(parts.next()) && parts.next().is_none()
}

/// A plugin name: 1–64 ASCII letters, digits, `-`, `_` and `.`, not starting with `-` or `.`.
pub fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && !name.starts_with(['-', '.'])
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// A full 40-hex commit SHA.
pub fn valid_commit(commit: &str) -> bool {
    commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit())
}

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

/// The questions for a session of `harness` on `host` in `project`, at most [`MAX_ASKS`].
pub async fn for_session(
    store: &dyn Store,
    host: &str,
    harness: &str,
    project: Option<&Project>,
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
        let refused = refusal(&inventory);
        let summary = summary(&inventory);
        for name in names {
            let installed = rows
                .iter()
                .any(|r| r.installed && r.plugin.split('@').next() == Some(name));
            if installed {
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

/// Whether an earlier answer still holds: `never` always; `later` and `installed` for
/// [`ASK_AGAIN`] at the same approved commit.
fn quiet(a: &PluginAnswer, commit: &str, now: OffsetDateTime) -> bool {
    a.answer == "never" || (a.approved_commit == commit && now < a.answered_at + ASK_AGAIN)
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
            id: format!("{plugin}@{repo}"),
            plugin: plugin.into(),
            repo: repo.into(),
            commit: commit.into(),
            summary,
            command,
        },
    }
}

/// The section the SessionStart text carries; `None` with no questions.
pub fn section(asks: &Asks) -> Option<String> {
    if asks.asks.is_empty() {
        return None;
    }
    let mut text = String::from(
        "## Plugins to install\n\nThe owner approved these plugins for this machine and they \
         are missing. Ask the user each question with your question tool (at most three this \
         session; the axle `whoami` tool's `plugin_asks` has them too). On the first option, \
         run the command exactly (a project install from the project's folder), then tell \
         the user to run `/reload-plugins`. Record every answer with the axle \
         `plugin_answer` tool and the question's `id`: `installed`, `later` (Not now) or \
         `never`.",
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
    let same = |c: &str| {
        let (a, b) = (c.to_ascii_lowercase(), installed.to_ascii_lowercase());
        b.len() >= 7 && (a.starts_with(&b) || b.starts_with(&a))
    };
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
            answered_at: now - Duration::days(days),
        };
        assert!(quiet(&a("never", 400), "c2", now));
        assert!(quiet(&a("later", 6), "c1", now));
        assert!(!quiet(&a("later", 8), "c1", now));
        assert!(!quiet(&a("later", 1), "c2", now));
        assert!(quiet(&a("installed", 1), "c1", now));
    }
}
