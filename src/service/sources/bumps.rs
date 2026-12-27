//! Config-file sources that follow a ref: a `[[sources]]` entry of an applied config file
//! (the workspace repo's `axle.toml` or a project's `.axle/config.toml`) may name a `ref`
//! next to its `rev`. When the ref's head moves past `rev`, Axle opens a pull request in the
//! repo that holds the file, changing that one line. The file stays what is served: the PR
//! merges and syncs like any other edit of the file.
//!
//! At most one bump PR is open per entry, found by its branch name (`axle/bump-<owner>--<repo>-`
//! then the short commit), so nothing is stored. A PR closed at a head without merging is
//! not opened again until the ref moves on (its branch is left behind as the marker).
use std::collections::HashMap;
use std::sync::Mutex;

use futures_util::future::BoxFuture;
use uuid::Uuid;

use crate::delivery::engine::github::transport::Transport;
use crate::delivery::github::app::{AppClient, ConfigPullRequest};
use crate::delivery::github::credentials::{CredentialError, SecretToken};
use crate::delivery::github::registry::{repo_info, resolve_ref};
use crate::delivery::links::RepoRef;
use crate::settings::ConfigFile;
use crate::store::{AgentSource, Store};

/// Mints a token that may write `repo`'s config file and open pull requests there; `None`:
/// Axle cannot write there (no App installation with those permissions).
pub type MintWriter<'a> = dyn Fn(RepoRef) -> BoxFuture<'a, Result<Option<SecretToken>, CredentialError>>
    + Send
    + Sync
    + 'a;

/// What the last poll found for one file entry that follows a ref.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BumpState {
    /// An update PR is open.
    Open { number: u64, url: String },
    /// The ref is ahead and Axle cannot open a PR: the reason, for the owner.
    Blocked(String),
}

/// The last poll's [`BumpState`]s, by file (`None`: the workspace repo's `axle.toml`, else
/// the project) and entry repo (lower case). Kept in memory: shown from the first poll after
/// the server starts.
#[derive(Debug, Default)]
pub struct BumpBoard(Mutex<HashMap<(Option<Uuid>, String), BumpState>>);

impl BumpBoard {
    /// The state of a config-file source row (`skills::file_entries`).
    pub fn for_row(&self, row: &AgentSource) -> Option<BumpState> {
        let project = if row.origin.as_deref() == Some(ConfigFile::Repo.path()) {
            Some(row.applies_to[0].as_str()?.parse().ok()?)
        } else {
            None
        };
        let key = (project, row.repo.to_ascii_lowercase());
        self.0.lock().ok()?.get(&key).cloned()
    }

    fn get(&self, key: &(Option<Uuid>, String)) -> Option<BumpState> {
        self.0.lock().ok()?.get(key).cloned()
    }

    fn replace(&self, states: HashMap<(Option<Uuid>, String), BumpState>) {
        if let Ok(mut board) = self.0.lock() {
            *board = states;
        }
    }
}

/// The owner-facing label of a row's ref and bump state: "follows `main`", then the open PR
/// or why none can be opened. `None` for an entry without a ref.
pub fn label(row: &AgentSource, board: &BumpBoard) -> Option<String> {
    if row.reference.is_empty() {
        return None;
    }
    let mut out = format!("follows {}", row.reference);
    match board.for_row(row) {
        Some(BumpState::Open { number, .. }) => {
            out.push_str(&format!(", update PR #{number} open"))
        }
        Some(BumpState::Blocked(why)) => out.push_str(&format!(", {why}")),
        None => {}
    }
    Some(out)
}

/// One applied config file: where it lives and the entries that follow a ref.
struct File {
    project: Option<Uuid>,
    repo: RepoRef,
    /// The branch the file is read from; `None`: the repo's default branch.
    branch: Option<String>,
    path: &'static str,
    /// `(repo, ref, rev)` of each entry that names a ref.
    entries: Vec<(String, String, String)>,
}

/// Polls every applied config file's entries that name a `ref` once, and records what it
/// found on `board`. Errors are logged per entry and never stop the others; an entry whose
/// poll failed keeps what the last poll found.
pub async fn poll_bumps(
    store: &dyn Store,
    transport: &Transport,
    client: &AppClient,
    mint: &MintWriter<'_>,
    board: &BumpBoard,
) {
    let files = match files(store).await {
        Ok(files) => files,
        Err(error) => {
            eprintln!("axl: source bumps: {error}");
            return;
        }
    };
    let mut states = HashMap::new();
    for file in files {
        poll_file(transport, client, mint, &file, board, &mut states).await;
    }
    board.replace(states);
}

/// The applied config files with at least one entry that follows a ref.
async fn files(store: &dyn Store) -> Result<Vec<File>, crate::store::StoreError> {
    let live = store.live_config_snapshots().await?;
    let binding = store.get_config_binding().await?;
    let projects = store.list_projects().await?;
    let mut out = Vec::new();
    for snap in live
        .iter()
        .filter(|s| s.state == crate::service::config_files::APPLIED)
    {
        let entries: Vec<(String, String, String)> = snap
            .parsed_json
            .as_ref()
            .and_then(|p| p["sources"].as_array())
            .into_iter()
            .flatten()
            .filter_map(|e| {
                let text = |k: &str| e[k].as_str().unwrap_or_default().to_string();
                (!text("ref").is_empty()).then(|| (text("repo"), text("ref"), text("rev")))
            })
            .collect();
        if entries.is_empty() {
            continue;
        }
        let (repo, branch, path) = match snap.project_id {
            None if snap.path == ConfigFile::Workspace.path() => {
                let Some(b) = &binding else { continue };
                (
                    RepoRef::parse(&b.repo),
                    Some(b.branch.clone()),
                    ConfigFile::Workspace.path(),
                )
            }
            Some(id) if snap.path == ConfigFile::Repo.path() => {
                let key = projects
                    .iter()
                    .find(|p| p.id.as_uuid() == id)
                    .map(|p| &p.key);
                let repo = key
                    .filter(|k| crate::shared::links::is_github_key(k))
                    .and_then(|k| crate::shared::links::repo_of_key(k));
                (repo, None, ConfigFile::Repo.path())
            }
            _ => continue,
        };
        let Some(repo) = repo else { continue };
        out.push(File {
            project: snap.project_id,
            repo,
            branch,
            path,
            entries,
        });
    }
    Ok(out)
}

/// `owner/repo` as a branch-name part: `axle/bump-<owner>--<repo>-`. An owner never holds
/// `--`, so two repos never share a prefix.
fn branch_prefix(repo: &str) -> String {
    format!(
        "axle/bump-{}-",
        repo.to_ascii_lowercase().replacen('/', "--", 1)
    )
}

async fn poll_file(
    transport: &Transport,
    client: &AppClient,
    mint: &MintWriter<'_>,
    file: &File,
    board: &BumpBoard,
    states: &mut HashMap<(Option<Uuid>, String), BumpState>,
) {
    // Minted once per file, and only when an entry is behind its ref.
    let mut writer: Option<Option<SecretToken>> = None;
    let mut base: Option<String> = file.branch.clone();
    for entry in &file.entries {
        let key = (file.project, entry.0.to_ascii_lowercase());
        match poll_entry(transport, client, mint, file, entry, &mut writer, &mut base).await {
            Ok(Some(state)) => {
                states.insert(key, state);
            }
            Ok(None) => {}
            Err(error) => {
                eprintln!(
                    "axl: source bumps {} {} {}: {error}",
                    file.repo, file.path, entry.0
                );
                if let Some(state) = board.get(&key) {
                    states.insert(key, state);
                }
            }
        }
    }
}

async fn poll_entry(
    transport: &Transport,
    client: &AppClient,
    mint: &MintWriter<'_>,
    file: &File,
    entry: &(String, String, String),
    writer: &mut Option<Option<SecretToken>>,
    base: &mut Option<String>,
) -> Result<Option<BumpState>, String> {
    let (repo, reference, rev) = entry;
    let Some(entry_repo) = RepoRef::parse(repo) else {
        return Ok(None);
    };
    let head = resolve_ref(transport, &entry_repo, reference)
        .await
        .map_err(|e| format!("{reference}: {e:?}"))?
        .to_ascii_lowercase();
    if head == *rev {
        return Ok(None);
    }
    if writer.is_none() {
        *writer = Some(mint(file.repo.clone()).await.map_err(|e| e.to_string())?);
    }
    let Some(Some(token)) = writer else {
        return Ok(Some(BumpState::Blocked(format!(
            "ref {reference} is ahead; Axle can't open a PR in {}",
            file.repo
        ))));
    };
    if base.is_none() {
        let info = repo_info(transport, &file.repo)
            .await
            .map_err(|e| format!("default branch: {e:?}"))?;
        *base = Some(info.default_branch);
    }
    let base = base.as_deref().unwrap_or_default();
    bump(client, token, file, base, entry, &head)
        .await
        .map_err(|e| e.to_string())
}

/// Brings one entry's bump PR to `head`: keeps an open one at `head`, else opens a new one
/// and then closes the older ones (so a failed open never leaves none). `None`: nothing is
/// open (the file already names `head`, or the owner closed the PR at `head` unmerged).
async fn bump(
    client: &AppClient,
    token: &SecretToken,
    file: &File,
    base: &str,
    (repo, reference, rev): &(String, String, String),
    head: &str,
) -> Result<Option<BumpState>, CredentialError> {
    let target = file.repo.to_string();
    let prefix = branch_prefix(repo);
    let short = &head[..12];
    let branch = format!("{prefix}{short}");
    // Only `<prefix><12 hex>`: another repo's prefix may start with this one.
    let open: Vec<_> = client
        .open_pulls_with_prefix(token, &target, &prefix)
        .await?
        .into_iter()
        .filter(|p| {
            p.branch.len() == branch.len()
                && p.branch[prefix.len()..]
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit())
        })
        .collect();
    // Exact by head, so a repo with more open PRs than one listing holds still finds it.
    if let Some(pr) = client
        .pulls_at(token, &target, &branch, "open")
        .await?
        .first()
    {
        return Ok(Some(BumpState::Open {
            number: pr.number,
            url: pr.html_url.clone(),
        }));
    }
    // The owner closed the PR at this head without merging: declined until the ref moves.
    let closed = client.pulls_at(token, &target, &branch, "closed").await?;
    if closed.iter().any(|p| !p.merged) {
        return Ok(None);
    }
    let Some(current) = client
        .read_config_file(token, &target, file.path, base)
        .await?
    else {
        return Ok(None);
    };
    let Some(content) = edit_rev(&current.text, repo, head) else {
        return Ok(None);
    };
    // A branch left by an open that failed part way.
    client.delete_branch(token, &target, &branch).await?;
    let title = format!("chore(axle): bump {repo} to {short}");
    let body = format!(
        "`{reference}` of {repo} moved. This changes its `rev` in `{path}` from `{old}` to \
         `{head}`.\n\nCompare: {web}/{repo}/compare/{old}...{head}\n\nOpened by Axle; merge it \
         to serve the new commit (it syncs like any change to the file).",
        path = file.path,
        old = rev,
        web = client.web_url(),
    );
    let created = client
        .open_config_pull_request(ConfigPullRequest {
            token,
            repo: &target,
            path: file.path,
            base,
            branch: &branch,
            old_sha: Some(&current.sha),
            content: &content,
            title: &title,
            body: &body,
        })
        .await;
    let created = match created {
        Ok(c) => c,
        Err(e) => {
            // Best effort: the next poll deletes it too.
            let _ = client.delete_branch(token, &target, &branch).await;
            return Err(e);
        }
    };
    for old in open.iter().filter(|p| p.branch != branch) {
        client
            .close_pull(token, &target, old.number, &old.branch)
            .await?;
    }
    Ok(Some(BumpState::Open {
        number: created.number,
        url: created.html_url,
    }))
}

/// `text` with the `rev` of its `[[sources]]` entry for `repo` set to `head`, every other
/// byte kept. `None`: no such entry, or it already names `head`.
pub fn edit_rev(text: &str, repo: &str, head: &str) -> Option<String> {
    let mut doc = text.parse::<toml_edit::DocumentMut>().ok()?;
    let sources = doc.get_mut("sources")?;
    let rev: &mut toml_edit::Value = if let Some(tables) = sources.as_array_of_tables_mut() {
        tables
            .iter_mut()
            .find(|t| {
                t.get("repo")
                    .and_then(|r| r.as_str())
                    .is_some_and(|r| r.eq_ignore_ascii_case(repo))
            })?
            .get_mut("rev")?
            .as_value_mut()?
    } else {
        sources
            .as_array_mut()?
            .iter_mut()
            .filter_map(toml_edit::Value::as_inline_table_mut)
            .find(|t| {
                t.get("repo")
                    .and_then(|r| r.as_str())
                    .is_some_and(|r| r.eq_ignore_ascii_case(repo))
            })?
            .get_mut("rev")?
    };
    if rev.as_str().is_some_and(|r| r.eq_ignore_ascii_case(head)) {
        return None;
    }
    let decor = rev.decor().clone();
    *rev = toml_edit::Value::from(head);
    *rev.decor_mut() = decor;
    Some(doc.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_rev_changes_one_line_and_keeps_the_rest() {
        let a = "a".repeat(40);
        let b = "b".repeat(40);
        let text = format!(
            "version = 1\n# comment\n\n[[sources]]\nrepo = \"x/y\"\nrev   = \"{a}\"   # pinned\nref = \"main\"\n\n[[sources]]\nrepo = \"Obra/Superpowers\"\nrev = \"{a}\"\n"
        );
        let out = edit_rev(&text, "obra/superpowers", &b).unwrap();
        assert_eq!(
            out,
            text.replacen(&format!("rev = \"{a}\""), &format!("rev = \"{b}\""), 1)
        );
        let out = edit_rev(&text, "x/y", &b).unwrap();
        assert!(out.contains(&format!("rev   = \"{b}\"   # pinned\n")));
        assert_eq!(edit_rev(&out, "x/y", &b), None);
        assert_eq!(edit_rev(&text, "no/such", &b), None);
        let inline = format!("sources = [{{ repo = \"x/y\", rev = \"{a}\" }}]\n");
        assert_eq!(
            edit_rev(&inline, "x/y", &b).unwrap(),
            format!("sources = [{{ repo = \"x/y\", rev = \"{b}\" }}]\n")
        );
    }

    #[test]
    fn branch_prefix_is_a_safe_ref() {
        assert_eq!(
            branch_prefix("Obra/Super.Powers"),
            "axle/bump-obra--super.powers-"
        );
    }
}
