//! Import agent-facing, text-only skills from a pinned repository snapshot.
//!
//! Source contents are untrusted. This module deliberately returns skill text and a list of
//! executable pieces which need owner approval; it never runs commands or loads plugin code.
use std::collections::BTreeMap;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use crate::store::{
    AgentSource, AgentSourceWrite, PendingChange, PendingChangeWrite, Store, StoreError,
    StoreResult,
};
use futures_util::stream::{self, StreamExt};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

pub mod bumps;
pub mod layout;
pub mod updates;

pub const MAX_SKILL_BYTES: usize = 65_536;
/// The most supporting files, and their total bytes, one skill keeps besides its `SKILL.md`.
pub const MAX_SKILL_FILES: usize = 32;
pub const MAX_SKILL_FILE_BYTES: usize = 1024 * 1024;
pub const MAX_SOURCE_BYTES: usize = 2 * 1024 * 1024;
const MAX_SOURCE_FILE_BYTES: usize = MAX_SKILL_BYTES + 32_768;
const MAX_SOURCE_FILE_CONCURRENCY: usize = 8;
/// Why a file a source lists was not read: a transient failure, unlike a cap.
const READ_FAILED: &str = "file could not be read as bounded text";
/// The default of `registry.official_repo`.
pub const OFFICIAL_MARKETPLACE_REPO: &str = "ReyemTech/axle-plugins";
/// The update policy and mode the official marketplace is subscribed with.
pub const OFFICIAL_POLICY: Policy = Policy::Review;
pub const OFFICIAL_MODE: Mode = Mode::Auto;

/// The official marketplace's repository from the workspace settings; `None` when
/// `registry.official` is off.
pub async fn official_repo(store: &dyn Store) -> Option<String> {
    crate::service::settings::effective_or_defaults(store, None)
        .await
        .official_marketplace()
}

/// [`AgentSource::origin`] of the subscription Axle makes to the official marketplace.
pub const ORIGIN_OFFICIAL: &str = "official";

/// Whether `repo` is the official marketplace (`official`, from [`official_repo`]).
pub fn is_official(repo: &str, official: Option<&str>) -> bool {
    official.is_some_and(|o| o.eq_ignore_ascii_case(repo))
}

/// Reconciles the official marketplace subscription with the workspace settings: subscribes
/// `registry.official_repo` at its default branch's head when `registry.official` is on and
/// it is not subscribed yet (marked [`ORIGIN_OFFICIAL`]), and removes a subscription so
/// marked that is no longer the official one and was never approved (no live commit), so a
/// marketplace nobody approved is never served as an ordinary source. Returns the official
/// subscription, if any.
pub async fn subscribe_builtins(
    store: &dyn Store,
    transport: &crate::delivery::engine::github::transport::Transport,
    settings: &crate::settings::Effective,
    now: OffsetDateTime,
) -> Result<Option<AgentSource>, Box<dyn std::error::Error + Send + Sync>> {
    let official = settings.official_marketplace();
    let existing = store.list_sources().await?;
    for s in &existing {
        // By the stored marker, not the setting: a repo named official earlier and never
        // approved goes, whatever the setting says now.
        if s.origin.as_deref() == Some(ORIGIN_OFFICIAL)
            && s.live_commit.is_none()
            && !is_official(&s.repo, official.as_deref())
        {
            remove(store, s.id, now).await?;
        }
    }
    let Some(official) = official else {
        return Ok(None);
    };
    // Once subscribed, the poll (`updates`) moves its commit under its policy; a restart
    // must not pin the branch head without review.
    if let Some(source) = existing
        .into_iter()
        .find(|s| is_official(&s.repo, Some(&official)))
    {
        return Ok(Some(source));
    }
    let repo = crate::delivery::links::RepoRef::parse(&official)
        .ok_or_else(|| StoreError::Invalid("invalid official marketplace repo".into()))?;
    let reference = crate::delivery::github::registry::repo_info(transport, &repo)
        .await?
        .default_branch;
    let revision =
        crate::delivery::github::registry::resolve_ref(transport, &repo, &reference).await?;
    Ok(Some(
        subscribe(
            store,
            &official,
            "",
            &reference,
            &revision,
            OFFICIAL_POLICY,
            OFFICIAL_MODE,
            serde_json::json!("all"),
            serde_json::json!([]),
            Some(ORIGIN_OFFICIAL),
            None,
            now,
        )
        .await?,
    ))
}
const MAX_EXTERNAL_DEPTH: usize = 2;
const MAX_EXTERNAL_REPOS: usize = 16;
const MAX_SOURCE_FILES: usize = 256;
/// The bytes of source files kept in process by git blob SHA, so a new commit reads only
/// the files it changed.
const BLOB_CACHE_BYTES: usize = 8 * 1024 * 1024;

/// Source file bytes keyed by (API URL, repository, blob SHA), with their total size.
type Blobs = (std::collections::HashMap<String, Arc<[u8]>>, usize);
static BLOBS: std::sync::LazyLock<std::sync::Mutex<Blobs>> =
    std::sync::LazyLock::new(Default::default);

fn blob_key(
    transport: &crate::delivery::engine::github::transport::Transport,
    repo: &crate::delivery::links::RepoRef,
    sha: &str,
) -> String {
    format!(
        "{}\n{}/{}\n{sha}",
        transport.api_url(),
        repo.owner,
        repo.name
    )
}

fn cached_blob(key: &str) -> Option<Vec<u8>> {
    let blobs = BLOBS.lock().unwrap_or_else(|e| e.into_inner());
    blobs.0.get(key).map(|b| b.to_vec())
}

fn keep_blob(key: String, bytes: &[u8]) {
    if bytes.len() > BLOB_CACHE_BYTES {
        return;
    }
    let mut blobs = BLOBS.lock().unwrap_or_else(|e| e.into_inner());
    // shortcut: drops every blob when full, like `SkillCache`; an LRU only if hit rates show it.
    if blobs.1 + bytes.len() > BLOB_CACHE_BYTES {
        *blobs = Default::default();
    }
    blobs.1 += bytes.len();
    if let Some(old) = blobs.0.insert(key, bytes.into()) {
        blobs.1 -= old.len();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Policy {
    Pin,
    Review,
    Auto,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Auto,
    Serve,
    Install,
}

impl Mode {
    /// The stored spelling.
    pub fn word(self) -> &'static str {
        match self {
            Mode::Auto => "auto",
            Mode::Serve => "serve",
            Mode::Install => "install",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AppliesTo {
    All(String),
    Projects(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub body: String,
    pub always: bool,
    pub path: String,
    /// The skill's other text files, by path relative to its folder (`skill_get`'s `file`).
    /// Not part of the approval card.
    #[serde(skip)]
    pub files: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DroppedPart {
    pub path: String,
    pub reason: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceContents {
    pub skills: Vec<Skill>,
    pub dropped: Vec<DroppedPart>,
    /// Presence of plugin hooks, servers, agents, or binaries requires a first-approval card.
    pub requires_install_approval: bool,
    /// The file scan hit its cap, so parts may be missing from the contents list.
    pub truncated: bool,
}

/// Whether a source at these contents goes to the owner as an install: never in `serve`
/// mode; in `auto` mode only when the plugin runs code (its contents list is not empty, or
/// the scan was cut short); in `install` mode whenever it has plugin parts.
pub fn wants_install(mode: &str, layout: &layout::LayoutContents) -> bool {
    match serde_json::from_value::<Mode>(serde_json::json!(mode)).unwrap_or(Mode::Auto) {
        Mode::Serve => false,
        Mode::Auto => !layout.inventory.is_empty() || layout.contents.truncated,
        Mode::Install => layout.contents.requires_install_approval,
    }
}

/// Adds or widens a repository subscription. `revision` must already be a resolved commit SHA.
/// With `guard` (the stored row as read), it saves only while that row still serves the same
/// commit under the same policy, else `Conflict`.
#[allow(clippy::too_many_arguments)]
pub async fn subscribe(
    store: &dyn Store,
    repo: &str,
    path: &str,
    reference: &str,
    revision: &str,
    policy: Policy,
    mode: Mode,
    applies_to: serde_json::Value,
    audience: serde_json::Value,
    origin: Option<&str>,
    guard: Option<&AgentSource>,
    now: OffsetDateTime,
) -> StoreResult<AgentSource> {
    if !valid_repo(repo)
        || !safe_source_path(path)
        || revision.len() != 40
        || !revision.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(StoreError::Invalid(
            "source repo, path, or resolved commit is invalid".into(),
        ));
    }
    if applies_to != serde_json::json!("all")
        && !applies_to
            .as_array()
            .is_some_and(|a| a.iter().all(serde_json::Value::is_string))
    {
        return Err(StoreError::Invalid(
            "applies_to must be 'all' or a project id list".into(),
        ));
    }
    let existing = match guard {
        Some(s) => Some(s.clone()),
        None => store
            .list_sources()
            .await?
            .into_iter()
            .find(|s| s.repo == repo),
    };
    // Saved again at the same commit, ref and path (a refresh), it keeps the head the poll
    // last saw, so a rejected or reverted update is not offered or applied again.
    let (id, applicability, seen) = match existing {
        Some(s) => {
            let same = s.revision == revision && s.path == path && s.reference == reference;
            let seen = same.then_some(s.seen_commit).flatten();
            // A guarded put widens against the live row in SQL; widening with the snapshot
            // here would restore what a `--replace` meanwhile narrowed.
            let applies_to = match guard {
                Some(_) => applies_to,
                None => widen(s.applies_to, applies_to),
            };
            (s.id, applies_to, seen)
        }
        None => (Uuid::now_v7(), applies_to, None),
    };
    let write = AgentSourceWrite {
        id,
        repo: repo.into(),
        path: path.into(),
        reference: reference.into(),
        revision: revision.into(),
        policy: match policy {
            Policy::Pin => "pin",
            Policy::Review => "review",
            Policy::Auto => "auto",
        }
        .into(),
        mode: mode.word().into(),
        applies_to: applicability,
        audience,
        live_commit: None,
        seen_commit: Some(seen.unwrap_or_else(|| revision.into())),
        origin: origin.map(str::to_owned),
        now,
    };
    match guard {
        Some(s) => {
            store
                .put_source_guarded(&write, &s.revision, &s.policy)
                .await
        }
        None => store.put_source(&write).await,
    }
}

/// Unsubscribes source `id` and supersedes its open cards: its update cards, and the install
/// cards of its repository (`<repo> @ <commit>`; a repository is subscribed once).
pub async fn remove(store: &dyn Store, id: Uuid, now: OffsetDateTime) -> StoreResult<()> {
    let repo = store
        .list_sources()
        .await?
        .into_iter()
        .find(|s| s.id == id)
        .map(|s| s.repo);
    store.remove_source(id).await?;
    let id_text = id.to_string();
    let install = repo.map(|r| format!("{r} @ "));
    let cards: Vec<Uuid> = store
        .open_pending_changes()
        .await?
        .into_iter()
        .filter(|c| match c.kind.as_str() {
            updates::KIND => c
                .to_value
                .as_ref()
                .is_some_and(|v| v["source_id"] == id_text.as_str()),
            "source_install" => install.as_ref().is_some_and(|p| c.subject.starts_with(p)),
            _ => false,
        })
        .map(|c| c.id)
        .collect();
    supersede(store, &cards, now).await
}

/// Fetch a bounded repository tree and its small text files from exactly `commit`, then inspect
/// the recognized skill and plugin layouts. No branch or tag is passed to the contents API.
pub async fn fetch_layout(
    transport: &crate::delivery::engine::github::transport::Transport,
    repo: &crate::delivery::links::RepoRef,
    commit: &str,
) -> Result<layout::LayoutContents, crate::delivery::engine::ObserveError> {
    let mut seen = std::collections::BTreeSet::new();
    fetch_layout_inner(
        transport,
        repo.clone(),
        String::new(),
        commit.to_owned(),
        0,
        false,
        &mut seen,
    )
    .await
}

pub async fn fetch_source_layout(
    transport: &crate::delivery::engine::github::transport::Transport,
    source: &AgentSource,
) -> Result<layout::LayoutContents, crate::delivery::engine::ObserveError> {
    fetch_source_layout_with(transport, source, false).await
}

/// What a source serves to sessions: like [`fetch_source_layout`], but a `pin` or `review`
/// source refuses a marketplace entry with no pinned `sha` (listed in `dropped` with
/// [`UNPINNED_EXTERNAL`]) instead of resolving its ref, so its served text cannot move.
pub async fn fetch_served_layout(
    transport: &crate::delivery::engine::github::transport::Transport,
    source: &AgentSource,
) -> Result<layout::LayoutContents, crate::delivery::engine::ObserveError> {
    fetch_source_layout_with(transport, source, pinned_only(source)).await
}

/// Whether a source serves pinned external entries only (`pin` and `review`; not `auto`).
pub fn pinned_only(source: &AgentSource) -> bool {
    source.policy != "auto"
}

/// Why a served `pin` or `review` source left out an external entry.
pub const UNPINNED_EXTERNAL: &str =
    "external entry has no pinned sha; a pin or review source serves pinned entries only";

async fn fetch_source_layout_with(
    transport: &crate::delivery::engine::github::transport::Transport,
    source: &AgentSource,
    pinned_only: bool,
) -> Result<layout::LayoutContents, crate::delivery::engine::ObserveError> {
    let repo = crate::delivery::links::RepoRef::parse(&source.repo)
        .ok_or(crate::delivery::engine::ObserveError::Decode)?;
    let mut seen = std::collections::BTreeSet::new();
    fetch_layout_inner(
        transport,
        repo,
        source.path.clone(),
        source.revision.clone(),
        0,
        pinned_only,
        &mut seen,
    )
    .await
}

fn fetch_layout_inner<'a>(
    transport: &'a crate::delivery::engine::github::transport::Transport,
    repo: crate::delivery::links::RepoRef,
    root_path: String,
    commit: String,
    depth: usize,
    pinned_only: bool,
    seen: &'a mut std::collections::BTreeSet<String>,
) -> std::pin::Pin<
    Box<
        dyn std::future::Future<
                Output = Result<layout::LayoutContents, crate::delivery::engine::ObserveError>,
            > + Send
            + 'a,
    >,
> {
    Box::pin(async move {
        let tree =
            crate::delivery::github::registry::list_tree(transport, &repo, &commit, 2_000).await?;
        let entries = tree
            .into_iter()
            .filter(|entry| entry.kind == "blob" && in_source_path(&entry.path, &root_path))
            .collect::<Vec<_>>();
        let scan_truncated = entries.len() > MAX_SOURCE_FILES;
        let remaining = Arc::new(AtomicUsize::new(MAX_SOURCE_BYTES));
        let fetched = stream::iter(entries.into_iter().take(MAX_SOURCE_FILES).map(|entry| {
            let remaining = Arc::clone(&remaining);
            let repo = repo.clone();
            let commit = commit.clone();
            async move {
                let path = entry.path;
                let reserve = entry
                    .size
                    .map(|size| usize::try_from(size).unwrap_or(usize::MAX))
                    .unwrap_or(MAX_SOURCE_FILE_BYTES);
                if reserve > MAX_SOURCE_FILE_BYTES {
                    return (
                        None,
                        Some(DroppedPart {
                            path,
                            reason: "file exceeds the source file cap".into(),
                        }),
                    );
                }
                // `try_update`, its new name, needs Rust 1.95; the MSRV is 1.94.
                #[allow(deprecated)]
                let reserved = remaining
                    .fetch_update(Ordering::AcqRel, Ordering::Acquire, |left| {
                        (reserve <= left).then_some(left - reserve)
                    })
                    .is_ok();
                if !reserved {
                    return (
                        None,
                        Some(DroppedPart {
                            path,
                            reason: "source exceeds 2 MiB aggregate cap".into(),
                        }),
                    );
                }
                let key = blob_key(transport, &repo, &entry.sha);
                let read = match cached_blob(&key) {
                    Some(bytes) => Ok(bytes),
                    None => crate::delivery::github::registry::read_file(
                        transport, &repo, &commit, &path, reserve,
                    )
                    .await
                    .map(|file| {
                        // Kept only when GitHub confirms the blob the tree listed.
                        if file.blob_sha == entry.sha {
                            keep_blob(key, &file.bytes);
                        }
                        file.bytes
                    }),
                };
                match read {
                    Ok(bytes) if bytes.len() <= reserve => {
                        remaining.fetch_add(reserve - bytes.len(), Ordering::AcqRel);
                        (Some((path, bytes)), None)
                    }
                    Ok(_) => {
                        remaining.fetch_add(reserve, Ordering::AcqRel);
                        (
                            None,
                            Some(DroppedPart {
                                path,
                                reason: "source exceeds 2 MiB aggregate cap".into(),
                            }),
                        )
                    }
                    Err(_) => {
                        remaining.fetch_add(reserve, Ordering::AcqRel);
                        (
                            None,
                            Some(DroppedPart {
                                path,
                                reason: READ_FAILED.into(),
                            }),
                        )
                    }
                }
            }
        }))
        .buffer_unordered(MAX_SOURCE_FILE_CONCURRENCY)
        .collect::<Vec<_>>()
        .await;
        let mut files = Vec::new();
        let mut skipped = Vec::new();
        for (file, dropped) in fetched {
            files.extend(file);
            skipped.extend(dropped);
        }
        skipped.sort_by(|a, b| a.path.cmp(&b.path));
        let mut result = layout::inspect_layout(files);
        result.incomplete = skipped.iter().any(|d| d.reason == READ_FAILED);
        for entry in &mut result.inventory {
            entry.repo = format!("{}/{}", repo.owner, repo.name);
            entry.commit.clone_from(&commit);
        }
        result.contents.dropped.extend(skipped);
        mark_scan_truncated(&mut result.contents, &root_path, scan_truncated);
        if depth < MAX_EXTERNAL_DEPTH {
            let external = result.external.clone();
            for entry in external.into_iter().take(MAX_EXTERNAL_REPOS) {
                if seen.len() >= MAX_EXTERNAL_REPOS {
                    result.contents.dropped.push(DroppedPart {
                        path: entry.repo,
                        reason: "external repository limit reached".into(),
                    });
                    continue;
                }
                let Some((owner, name)) = entry.repo.split_once('/') else {
                    result.contents.dropped.push(DroppedPart {
                        path: entry.repo,
                        reason: "external repository must use owner/repo".into(),
                    });
                    continue;
                };
                let external_repo = crate::delivery::links::RepoRef {
                    owner: owner.into(),
                    name: name.into(),
                };
                let external_commit = match entry.resolved_sha.as_deref() {
                    Some(sha) if sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()) => {
                        sha.to_owned()
                    }
                    Some(_) => {
                        result.contents.dropped.push(DroppedPart {
                            path: entry.repo,
                            reason: "external SHA is not a full commit".into(),
                        });
                        continue;
                    }
                    None if pinned_only => {
                        result.contents.dropped.push(DroppedPart {
                            path: entry.repo,
                            reason: UNPINNED_EXTERNAL.into(),
                        });
                        continue;
                    }
                    None => match entry.reference.as_deref() {
                        Some(reference) => match crate::delivery::github::registry::resolve_ref(
                            transport,
                            &external_repo,
                            reference,
                        )
                        .await
                        {
                            Ok(sha) => sha,
                            Err(_) => {
                                result.incomplete = true;
                                result.contents.dropped.push(DroppedPart {
                                    path: entry.repo,
                                    reason: "external ref could not be resolved".into(),
                                });
                                continue;
                            }
                        },
                        None => {
                            result.contents.dropped.push(DroppedPart {
                                path: entry.repo,
                                reason: "external Git entry has no ref or SHA".into(),
                            });
                            continue;
                        }
                    },
                };
                let key = format!(
                    "{}/{}@{}",
                    entry.repo,
                    entry.reference.as_deref().unwrap_or(""),
                    external_commit
                );
                if !seen.insert(key) {
                    result.contents.dropped.push(DroppedPart {
                        path: entry.repo,
                        reason: "external Git cycle or duplicate entry was skipped".into(),
                    });
                    continue;
                }
                if let Some(recorded) = result.external.iter_mut().find(|candidate| {
                    candidate.repo == entry.repo && candidate.reference == entry.reference
                }) {
                    recorded.resolved_sha = Some(external_commit.clone());
                }
                if let Some(plugin) = &entry.plugin {
                    result
                        .commits
                        .insert(plugin.clone(), external_commit.clone());
                }
                match fetch_layout_inner(
                    transport,
                    external_repo,
                    entry.path.unwrap_or_default(),
                    external_commit,
                    depth + 1,
                    pinned_only,
                    seen,
                )
                .await
                {
                    Ok(mut nested) => {
                        result.incomplete |= nested.incomplete;
                        result.contents.skills.append(&mut nested.contents.skills);
                        result.contents.dropped.append(&mut nested.contents.dropped);
                        result.contents.requires_install_approval |=
                            nested.contents.requires_install_approval;
                        result.contents.truncated |= nested.contents.truncated;
                        result.inventory.append(&mut nested.inventory);
                        result.plugins.append(&mut nested.plugins);
                        // The external repository's own manifest version wins, as it is
                        // read after the marketplace entry.
                        result.versions.append(&mut nested.versions);
                        result.commits.append(&mut nested.commits);
                        result.external.append(&mut nested.external);
                    }
                    Err(_) => {
                        result.incomplete = true;
                        result.contents.dropped.push(DroppedPart {
                            path: entry.repo,
                            reason: "external repository contents could not be fetched".into(),
                        });
                    }
                }
            }
        }
        Ok(result)
    })
}

fn mark_scan_truncated(contents: &mut SourceContents, root_path: &str, truncated: bool) {
    if !truncated {
        return;
    }
    contents.requires_install_approval = true;
    contents.truncated = true;
    contents.dropped.push(DroppedPart {
        path: if root_path.is_empty() {
            ".".into()
        } else {
            root_path.into()
        },
        reason: "source file scan reached its 256-file cap; omitted files need review".into(),
    });
}

fn in_source_path(path: &str, root: &str) -> bool {
    root.is_empty() || path == root || path.starts_with(&format!("{}/", root.trim_end_matches('/')))
}

/// `request_install_approval`'s `NotFound`: the official source no longer serves the commit.
const SOURCE_MOVED: &str = "official source at the card's commit";

/// Add the one-time owner decision to the same pending-change queue used by config approvals.
pub async fn request_install_approval(
    store: &dyn Store,
    source: &AgentSource,
    commit: &str,
    contents: &layout::LayoutContents,
    now: OffsetDateTime,
) -> StoreResult<PendingChange> {
    let subject = format!("{} @ {}", source.repo, commit);
    // A superseded card is no answer: the source moved away and back, so ask again.
    if let Some(existing) = store
        .find_pending_change("source_install", &subject)
        .await?
        .filter(|c| c.state != "superseded")
    {
        return Ok(existing);
    }
    // An update: the contents list of the live commit's decision, to show what changed.
    let previous = match source.live_commit.as_deref().filter(|c| *c != commit) {
        Some(live) => store
            .find_pending_change("source_install", &format!("{} @ {live}", source.repo))
            .await?
            .and_then(|c| c.to_value?.get("inventory").cloned())
            .and_then(|v| serde_json::from_value::<Vec<layout::ContentEntry>>(v).ok()),
        None => None,
    };
    let changes = previous.map(|old| {
        let (added, removed) = layout::inventory_changes(&old, &contents.inventory);
        serde_json::json!({"from": source.live_commit, "added": added, "removed": removed})
    });
    let official = is_official(&source.repo, official_repo(store).await.as_deref());
    let warning = if official {
        format!(
            "Official marketplace {}: approving enables it at the pinned commit {commit}, and \
             plugins install from this marketplace at that commit. Axle does not execute \
             plugin code.",
            source.repo
        )
    } else {
        format!(
            "Untrusted · from {}: approving trusts this repository and its executable plugin \
             parts for installation. Axle does not execute plugin code.",
            source.repo
        )
    };
    let change = PendingChangeWrite {
        id: Uuid::now_v7(),
        kind: "source_install".into(),
        subject,
        from_value: None,
        to_value: Some(serde_json::json!({
            "repo": &source.repo,
            "commit": commit,
            "trust": if official { "official" } else { "untrusted" },
            "warning": warning,
            "skills": &contents.contents.skills,
            "external": &contents.external,
            "dropped": &contents.contents.dropped,
            "inventory": &contents.inventory,
            "plugins": &contents.plugins,
            "versions": &contents.versions,
            "commits": &contents.commits,
            "packages": &contents.packages,
            "marketplace": &contents.marketplace,
            "changes": changes,
        })),
        snapshot_id: None,
        created_at: now,
    };
    // The official marketplace has one pinned commit to decide: a card for a commit it moved
    // away from is closed, not left open beside the new one. Only while the source still
    // serves `commit`: a reader that saw an older subscription writes nothing.
    if source.origin.as_deref() == Some(ORIGIN_OFFICIAL) {
        let replace = crate::store::PendingChangeReplace {
            prefix: format!("{} @ ", source.repo),
            source_id: source.id,
            expect_rev: commit.into(),
        };
        store
            .replace_pending_change(&change, &replace)
            .await?
            .ok_or(StoreError::NotFound(SOURCE_MOVED))
    } else {
        store.create_pending_change(&change).await
    }
}

/// Reconciles the official marketplace (at startup and with each hourly poll): subscribes
/// it as the settings say, and until its pinned commit is approved, queues one install card
/// for that commit. The card lists the contents whatever they are: approving it is what
/// starts serving the marketplace (nothing from it is enabled by default).
pub async fn bootstrap_builtin_sources(
    store: &dyn Store,
    transport: &crate::delivery::engine::github::transport::Transport,
    now: OffsetDateTime,
) -> StoreResult<()> {
    let settings = crate::service::settings::effective_or_defaults(store, None).await;
    let Some(source) = subscribe_builtins(store, transport, &settings, now)
        .await
        .map_err(|error| StoreError::Invalid(error.to_string()))?
    else {
        return Ok(());
    };
    let subject = format!("{} @ {}", source.repo, source.revision);
    // Approved (live), or already asked (open or decided, not superseded): nothing to read.
    if source.live_commit.is_some()
        || store
            .find_pending_change("source_install", &subject)
            .await?
            .is_some_and(|c| c.state != "superseded")
    {
        return Ok(());
    }
    let contents = fetch_source_layout(transport, &source)
        .await
        .map_err(|error| StoreError::Invalid(error.to_string()))?;
    match request_install_approval(store, &source, &source.revision, &contents, now).await {
        // The source moved while its layout was read: the next reconcile asks for its commit.
        Err(StoreError::NotFound(SOURCE_MOVED)) => Ok(()),
        other => other.map(drop),
    }
}

/// Decides an open `source_install` card. Approving the official marketplace's card also
/// makes its commit live, which is what starts serving it; that is one click, and only while
/// the source still serves the card's commit. `false`: the source moved and nothing was
/// written. `NotFound`: the card is not open.
pub async fn decide_install(
    store: &dyn Store,
    id: Uuid,
    approve: bool,
    actor: &str,
    now: OffsetDateTime,
) -> StoreResult<bool> {
    let change = store
        .open_pending_changes()
        .await?
        .into_iter()
        .find(|c| c.id == id && c.kind == "source_install")
        .ok_or(StoreError::NotFound("pending change"))?;
    let mut apply = None;
    if approve
        && let Some((repo, commit)) = change.subject.split_once(" @ ")
        && let Some(source) = find_source(store.list_sources().await?, repo)
        && source.origin.as_deref() == Some(ORIGIN_OFFICIAL)
    {
        apply = Some(crate::store::SourceMove {
            source_id: source.id,
            expect: commit.into(),
            revision: commit.into(),
            policy: None,
            follows: None,
        });
    }
    let state = if approve { "approved" } else { "rejected" };
    store
        .decide_source_change(id, state, actor, now, apply.as_ref())
        .await
}

/// Approve or Reject on a Needs you install card: a plugin-commit card
/// (`plugin_asks::COMMIT_KIND`) is only closed (its Mark resolved), any other is decided by
/// [`decide_install`]. `false`: the source moved and nothing was written; `NotFound`: the
/// card is not open.
pub async fn decide_install_card(
    store: &dyn Store,
    id: Uuid,
    approve: bool,
    actor: &str,
    now: OffsetDateTime,
) -> StoreResult<bool> {
    let decision = if approve { "approved" } else { "rejected" };
    if let Some(change) = store
        .open_pending_changes()
        .await?
        .into_iter()
        .find(|x| x.id == id && x.kind == crate::service::plugin_asks::COMMIT_KIND)
    {
        store
            .decide_pending_change(change.id, decision, actor, now)
            .await?;
        return Ok(true);
    }
    decide_install(store, id, approve, actor, now).await
}

/// Subscribes `project` to `repo` at exactly `commit` with the `pin` policy, as enabling a
/// registry `skill-source` entry does, and queues the install decision its contents need,
/// like an add on the Agent context page. The repository is read first, so a failed read
/// subscribes nothing. A repository already subscribed at another commit or path is refused:
/// its own subscription stays, as with a config-file source. So is one that follows its ref
/// (not `pin`): it could move past the approved commit.
#[allow(clippy::too_many_arguments)]
pub async fn subscribe_pinned(
    store: &dyn Store,
    transport: &crate::delivery::engine::github::transport::Transport,
    repo: &str,
    path: &str,
    reference: &str,
    commit: &str,
    mode: Mode,
    project: Uuid,
    now: OffsetDateTime,
) -> StoreResult<AgentSource> {
    let existing = find_source(store.list_sources().await?, repo);
    if let Some(s) = &existing
        && (s.revision != commit || s.path != path || s.policy != "pin")
    {
        return Err(StoreError::Invalid(format!(
            "{} is already subscribed at {} with the {} policy; remove it on the Agent context page to subscribe pinned at this entry's commit",
            s.repo,
            &s.revision[..s.revision.len().min(12)],
            s.policy
        )));
    }
    let repo_ref = crate::delivery::links::RepoRef::parse(repo)
        .ok_or_else(|| StoreError::Invalid("source repo is invalid".into()))?;
    let mut seen = std::collections::BTreeSet::new();
    let contents = fetch_layout_inner(
        transport,
        repo_ref,
        path.into(),
        commit.into(),
        0,
        true,
        &mut seen,
    )
    .await
    .map_err(|e| forge_error(repo, e))?;
    let (repo, audience) = match existing {
        Some(s) => (s.repo, s.audience),
        None => (repo.to_owned(), serde_json::json!([])),
    };
    let source = subscribe(
        store,
        &repo,
        path,
        reference,
        commit,
        Policy::Pin,
        mode,
        serde_json::json!([project.to_string()]),
        audience,
        None,
        None,
        now,
    )
    .await?;
    if wants_install(&source.mode, &contents) {
        request_install_approval(store, &source, commit, &contents, now).await?;
    }
    Ok(source)
}

/// A repository read at one commit and not saved: what `validate` answers and `add` stores.
#[derive(Debug, Clone)]
pub struct Checked {
    pub repo: String,
    pub path: String,
    pub reference: String,
    pub commit: String,
    pub contents: layout::LayoutContents,
    /// On a `review` refresh: the ref's newer head, which waits for the owner's review.
    pub newer_commit: Option<String>,
    /// When the refresh or re-add polled, what the poll's rules did
    /// (`updates::refresh_update`): `applied`, `review` (an update card is open), `at_head`,
    /// `unchanged_path`, `decided` or `gone`.
    pub update: Option<&'static str>,
    /// The licence GitHub reports (an SPDX id); `None` when it reports none or the read failed.
    pub license: Option<String>,
}

/// Splits `owner/repo[@ref][:path]` into the repo, the ref (empty: the default branch) and
/// the path. Git refs cannot hold `:`, so the first one starts the path.
pub fn parse_spec(spec: &str) -> StoreResult<(String, String, String)> {
    let (head, path) = spec.trim().split_once(':').unwrap_or((spec.trim(), ""));
    let (repo, reference) = head.split_once('@').unwrap_or((head, ""));
    let path = path.trim_matches('/');
    if !valid_repo(repo) || !safe_source_path(path) || head.ends_with('@') {
        return Err(StoreError::Invalid(format!(
            "{spec:?} is not owner/repo[@ref][:path]"
        )));
    }
    Ok((repo.into(), reference.into(), path.into()))
}

fn forge_error(repo: &str, error: impl std::fmt::Display) -> StoreError {
    StoreError::Invalid(format!("could not read {repo}: {error}"))
}

/// Resolves the spec's ref (the default branch when it names none) to a commit and reads the
/// source layout there. Saves nothing.
pub async fn check(
    transport: &crate::delivery::engine::github::transport::Transport,
    spec: &str,
) -> StoreResult<Checked> {
    let (repo, reference, path) = parse_spec(spec)?;
    let repo_ref = crate::delivery::links::RepoRef::parse(&repo)
        .ok_or_else(|| StoreError::Invalid("source repo is invalid".into()))?;
    let info = crate::delivery::github::registry::repo_info(transport, &repo_ref).await;
    let license = info
        .as_ref()
        .ok()
        .and_then(|i| i.license.as_ref()?.spdx_id.clone());
    let reference = if reference.is_empty() {
        info.map_err(|e| forge_error(&repo, e))?.default_branch
    } else {
        // The licence is best effort: an explicit ref needs no repository read.
        reference
    };
    let commit = crate::delivery::github::registry::resolve_ref(transport, &repo_ref, &reference)
        .await
        .map_err(|e| forge_error(&repo, e))?;
    let mut seen = std::collections::BTreeSet::new();
    let contents = fetch_layout_inner(
        transport,
        repo_ref,
        path.clone(),
        commit.clone(),
        0,
        false,
        &mut seen,
    )
    .await
    .map_err(|e| forge_error(&repo, e))?;
    Ok(Checked {
        repo,
        path,
        reference,
        commit,
        contents,
        newer_commit: None,
        update: None,
        license,
    })
}

fn find_source(sources: Vec<AgentSource>, repo: &str) -> Option<AgentSource> {
    sources
        .into_iter()
        .find(|s| s.repo.eq_ignore_ascii_case(repo))
}

fn parse_word<T: serde::de::DeserializeOwned>(word: &str) -> Option<T> {
    serde_json::from_value(serde_json::Value::String(word.into())).ok()
}

/// Stores a checked source and queues the owner's install decision its contents need.
#[allow(clippy::too_many_arguments)]
async fn save_checked(
    store: &dyn Store,
    checked: &Checked,
    repo: &str,
    policy: Policy,
    mode: Mode,
    applies_to: serde_json::Value,
    audience: serde_json::Value,
    guard: Option<&AgentSource>,
    now: OffsetDateTime,
) -> StoreResult<AgentSource> {
    let source = subscribe(
        store,
        repo,
        &checked.path,
        &checked.reference,
        &checked.commit,
        policy,
        mode,
        applies_to,
        audience,
        None,
        guard,
        now,
    )
    .await?;
    if wants_install(&source.mode, &checked.contents) {
        request_install_approval(store, &source, &checked.commit, &checked.contents, now).await?;
    }
    Ok(source)
}

/// `axl sources add`: check the spec, then subscribe at the resolved commit. Adding a
/// subscribed repo again sets its ref, path and mode and widens where it applies; it keeps its
/// policy, audience and commit: the ref's head goes through the poll's rules like a refresh
/// (`resave`), so it lands only with a card or as an `auto` update may. With `replace`,
/// `applies_to` replaces where it applies instead (`--replace`), which can narrow it.
#[allow(clippy::too_many_arguments)]
pub async fn add(
    store: &dyn Store,
    transport: &crate::delivery::engine::github::transport::Transport,
    spec: &str,
    mode: Mode,
    applies_to: serde_json::Value,
    replace: bool,
    now: OffsetDateTime,
) -> StoreResult<(AgentSource, Checked)> {
    let checked = check(transport, spec).await?;
    if let Some(s) = find_source(store.list_sources().await?, &checked.repo) {
        let poll = s.policy != "pin";
        let (mut source, checked) = resave(
            store,
            transport,
            s,
            &checked.reference,
            &checked.path,
            mode,
            applies_to.clone(),
            poll,
            now,
        )
        .await?;
        if replace && store.set_source_applies_to(source.id, &applies_to).await? {
            source.auto_install &= applies_to == "all";
            source.applies_to = applies_to;
        }
        return Ok((source, checked));
    }
    let source = save_checked(
        store,
        &checked,
        &checked.repo,
        Policy::Review,
        mode,
        applies_to,
        serde_json::json!([]),
        None,
        now,
    )
    .await?;
    let head = checked.commit.clone();
    let source = record_facts(store, transport, source, &checked, Some(&head)).await?;
    Ok((source, checked))
}

/// `axl sources refresh`: read a subscribed source again at the commit it serves, so new
/// content never lands without the owner. An `auto` source is first polled
/// (`updates::poll_source`): its update applies only as the poll's rules allow, else an update
/// card opens for review. A `review` source reports a newer head, which waits for review.
pub async fn refresh(
    store: &dyn Store,
    transport: &crate::delivery::engine::github::transport::Transport,
    repo: &str,
    now: OffsetDateTime,
) -> StoreResult<(AgentSource, Checked)> {
    let s = find_source(store.list_sources().await?, repo).ok_or(StoreError::NotFound("source"))?;
    let (reference, path) = (s.reference.clone(), s.path.clone());
    let mode = parse_word(&s.mode).unwrap_or(Mode::Auto);
    // Adds no project: the save keeps where the live row applies.
    let (applies_to, poll) = (serde_json::json!([]), s.policy == "auto");
    resave(
        store, transport, s, &reference, &path, mode, applies_to, poll, now,
    )
    .await
}

/// Reads `s` again at the commit it serves and saves it with `reference`, `path`, `mode` and
/// `applies_to` (widened), only while it still serves that commit under its policy
/// (`Conflict` otherwise). With `poll`, the head of `reference` first goes through
/// `updates::poll_source`, whose outcome is `Checked::update`; a moved or deleted repository
/// is pinned with a card and not read.
#[allow(clippy::too_many_arguments)]
async fn resave(
    store: &dyn Store,
    transport: &crate::delivery::engine::github::transport::Transport,
    mut s: AgentSource,
    reference: &str,
    path: &str,
    mode: Mode,
    applies_to: serde_json::Value,
    poll: bool,
    now: OffsetDateTime,
) -> StoreResult<(AgentSource, Checked)> {
    let mut update = None;
    let moved = s.reference != reference || s.path != path;
    // Cards written for the old ref or path, superseded only once the re-add is saved.
    let stale = if moved {
        open_update_cards(store, &s.repo).await?
    } else {
        Vec::new()
    };
    if poll {
        // The poll decides under the settings being saved (an `install` mode is reviewed).
        let view = AgentSource {
            reference: reference.into(),
            path: path.into(),
            mode: mode.word().into(),
            // A head seen under another ref or path says nothing about this one.
            seen_commit: if moved { None } else { s.seen_commit.clone() },
            ..s.clone()
        };
        let trusted = updates::trusted_owners(store).await;
        let outcome = updates::poll_source(store, transport, &view, &trusted, now).await?;
        s = find_source(store.list_sources().await?, &s.repo)
            .ok_or(StoreError::NotFound("source"))?;
        // The poll's seen head belongs to the new ref and path: `subscribe` keeps it.
        (s.reference, s.path) = (reference.into(), path.into());
        let label = updates::refresh_update(store, &s, outcome).await?;
        if label == updates::REFRESH_GONE {
            // Nothing to read: the snapshot keeps serving, pinned, and the card asks the owner.
            let checked = Checked {
                repo: s.repo.clone(),
                path: s.path.clone(),
                reference: s.reference.clone(),
                commit: s.revision.clone(),
                contents: layout::LayoutContents::default(),
                newer_commit: None,
                update: Some(label),
                license: s.license.clone(),
            };
            return Ok((s, checked));
        }
        update = Some(label);
    }
    let policy = parse_word(&s.policy).unwrap_or(Policy::Review);
    let mut spec = format!("{}@{}", s.repo, s.revision);
    if !path.is_empty() {
        spec = format!("{spec}:{path}");
    }
    let mut checked = check(transport, &spec).await?;
    // The commit was the ref read; keep the ref the source follows.
    checked.reference = reference.into();
    checked.update = update;
    // The ref's head, to count the commits behind.
    let head = match crate::delivery::links::RepoRef::parse(&s.repo) {
        Some(repo_ref) => {
            let head =
                crate::delivery::github::registry::resolve_ref(transport, &repo_ref, reference)
                    .await;
            if policy == Policy::Pin {
                // A pinned source refreshes even when its ref no longer resolves.
                head.ok()
            } else {
                Some(head.map_err(|e| forge_error(&s.repo, e))?)
            }
        }
        None => None,
    };
    if policy == Policy::Review || update == Some(updates::REFRESH_REVIEW) {
        checked.newer_commit = head.clone().filter(|h| *h != s.revision);
    }
    let source = save_checked(
        store,
        &checked,
        &s.repo,
        policy,
        mode,
        applies_to,
        s.audience.clone(),
        Some(&s),
        now,
    )
    .await?;
    supersede(store, &stale, now).await?;
    let source = record_facts(store, transport, source, &checked, head.as_deref()).await?;
    Ok((source, checked))
}

/// The ids of the open update cards of `repo`. Once a re-add moved the source to another ref
/// or path, approving one could move it to a commit its new ref never named.
async fn open_update_cards(store: &dyn Store, repo: &str) -> StoreResult<Vec<Uuid>> {
    Ok(store
        .open_pending_changes()
        .await?
        .into_iter()
        .filter(|c| {
            c.kind == updates::KIND
                && c.subject == repo
                && c.to_value
                    .as_ref()
                    .is_some_and(|v| v["kind"] == "update" || v["kind"] == "auto")
        })
        .map(|c| c.id)
        .collect())
}

/// Supersedes the cards `ids` that are still open.
async fn supersede(store: &dyn Store, ids: &[Uuid], now: OffsetDateTime) -> StoreResult<()> {
    for id in ids {
        match store
            .decide_pending_change(*id, "superseded", "axle", now)
            .await
        {
            // Decided or superseded meanwhile (by the poll's own card, say): nothing to do.
            Ok(_) | Err(StoreError::NotFound(_)) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Stores the licence `checked` read and how many commits `head` is ahead of the commit the
/// source serves; a failed count is left unknown, never a reason to fail the add or refresh.
async fn record_facts(
    store: &dyn Store,
    transport: &crate::delivery::engine::github::transport::Transport,
    mut source: AgentSource,
    checked: &Checked,
    head: Option<&str>,
) -> StoreResult<AgentSource> {
    let served = crate::service::skills::commit_of(&source).to_owned();
    let behind = match (head, crate::delivery::links::RepoRef::parse(&source.repo)) {
        (Some(h), _) if h == served => Some(0),
        (Some(h), Some(r)) => {
            crate::delivery::github::registry::commits_ahead(transport, &r, &served, h)
                .await
                .ok()
        }
        _ => None,
    };
    store
        .set_source_facts(
            source.id,
            checked.license.as_deref(),
            behind.map(|n| (n, served.as_str())),
        )
        .await?;
    source.license = checked.license.clone();
    source.behind_by = behind;
    source.behind_of = behind.map(|_| served);
    Ok(source)
}

/// Pins a source at the commit it serves (`pin`: never polled again), or lets it follow its
/// ref again with review (`review`). A decision or poll meanwhile wins: an error, nothing done.
pub async fn set_policy(
    store: &dyn Store,
    repo: &str,
    policy: Policy,
    now: OffsetDateTime,
) -> StoreResult<AgentSource> {
    let s = find_source(store.list_sources().await?, repo).ok_or(StoreError::NotFound("source"))?;
    let word = match policy {
        Policy::Pin => "pin",
        Policy::Review => "review",
        Policy::Auto => "auto",
    };
    let written = store
        .record_source_poll(&crate::store::SourcePollWrite {
            source_id: s.id,
            expect_rev: s.revision.clone(),
            expect_policy: s.policy.clone(),
            seen_commit: None,
            apply: Some(crate::store::SourceMove {
                source_id: s.id,
                expect: s.revision.clone(),
                revision: s.revision.clone(),
                policy: Some(word.into()),
                follows: None,
            }),
            change: None,
            now,
        })
        .await?;
    if !written {
        return Err(StoreError::Invalid(format!(
            "{} changed meanwhile; reload and try again",
            s.repo
        )));
    }
    find_source(store.list_sources().await?, repo).ok_or(StoreError::NotFound("source"))
}

/// `axl sources remove`: unsubscribe a repo.
pub async fn remove_repo(
    store: &dyn Store,
    repo: &str,
    now: OffsetDateTime,
) -> StoreResult<AgentSource> {
    let s = find_source(store.list_sources().await?, repo).ok_or(StoreError::NotFound("source"))?;
    remove(store, s.id, now).await?;
    Ok(s)
}

/// Turns a source's `auto_install` on or off (the owner, from the Agent context page only):
/// fleet runs then install its approved plugins themselves. Only a workspace source (one for
/// all projects) takes it on.
pub async fn set_auto_install(store: &dyn Store, repo: &str, on: bool) -> StoreResult<()> {
    let s = find_source(store.list_sources().await?, repo).ok_or(StoreError::NotFound("source"))?;
    if !store.set_source_auto_install(s.id, on).await? {
        return Err(StoreError::Invalid(format!(
            "{} is not a source for all projects: only a workspace source installs on fleet runs",
            s.repo
        )));
    }
    Ok(())
}

fn valid_repo(repo: &str) -> bool {
    let mut p = repo.split('/');
    p.next().is_some_and(|s| !s.is_empty())
        && p.next().is_some_and(|s| !s.is_empty())
        && p.next().is_none()
}

fn widen(a: serde_json::Value, b: serde_json::Value) -> serde_json::Value {
    if a == "all" || b == "all" {
        return serde_json::json!("all");
    }
    let mut values = a.as_array().cloned().unwrap_or_default();
    for value in b.as_array().into_iter().flatten() {
        if !values.contains(value) {
            values.push(value.clone());
        }
    }
    serde_json::Value::Array(values)
}

/// Build a bounded, path-indexed snapshot. Oversized or unsafe paths are discarded explicitly.
pub fn inspect_files(input_files: impl IntoIterator<Item = (String, Vec<u8>)>) -> SourceContents {
    let mut contents = SourceContents::default();
    let mut total = 0usize;
    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for (path, bytes) in input_files {
        total = total.saturating_add(bytes.len());
        if total > MAX_SOURCE_BYTES {
            contents.dropped.push(DroppedPart {
                path,
                reason: "source exceeds 2 MiB cap".into(),
            });
            continue;
        }
        if !safe_path(&path) {
            contents.dropped.push(DroppedPart {
                path,
                reason: "unsafe repository path".into(),
            });
            continue;
        }
        files.insert(path, bytes);
    }

    for (path, bytes) in &files {
        if executable_component(path) {
            contents.requires_install_approval = true;
            contents.dropped.push(DroppedPart {
                path: path.clone(),
                reason: "executable plugin component requires owner approval".into(),
            });
        }
        if is_skill_path(path) {
            if bytes.len() > MAX_SKILL_BYTES {
                contents.dropped.push(DroppedPart {
                    path: path.clone(),
                    reason: "skill exceeds 64 KiB cap".into(),
                });
                continue;
            }
            match std::str::from_utf8(bytes)
                .ok()
                .and_then(|s| parse_skill(path, s))
            {
                Some(skill) => contents.skills.push(skill),
                None => contents.dropped.push(DroppedPart {
                    path: path.clone(),
                    reason: "invalid or empty SKILL.md".into(),
                }),
            }
        }
    }
    attach_skill_files(&files, &mut contents);
    contents.skills.sort_by(|a, b| a.name.cmp(&b.name));
    contents
}

/// Gives each `SKILL.md` skill the text files in its folder (not those of a nested skill),
/// within [`MAX_SKILL_FILES`] and [`MAX_SKILL_FILE_BYTES`]. Executable parts never qualify.
fn attach_skill_files(files: &BTreeMap<String, Vec<u8>>, contents: &mut SourceContents) {
    let dir_of = |p: &str| p.strip_suffix("SKILL.md").unwrap_or("").to_owned();
    let dirs: Vec<String> = contents
        .skills
        .iter()
        .filter(|s| is_skill_path(&s.path))
        .map(|s| dir_of(&s.path))
        .collect();
    for skill in contents
        .skills
        .iter_mut()
        .filter(|s| is_skill_path(&s.path))
    {
        let dir = dir_of(&skill.path);
        let mut total = 0usize;
        for (path, bytes) in files {
            let Some(rel) = path.strip_prefix(&dir) else {
                continue;
            };
            // The file belongs to the deepest skill folder holding it.
            let owner = dirs
                .iter()
                .filter(|d| path.starts_with(d.as_str()))
                .max_by_key(|d| d.len());
            if rel == "SKILL.md" || owner != Some(&dir) || executable_component(path) {
                continue;
            }
            let Ok(text) = std::str::from_utf8(bytes) else {
                continue;
            };
            total += bytes.len();
            if skill.files.len() >= MAX_SKILL_FILES || total > MAX_SKILL_FILE_BYTES {
                contents.dropped.push(DroppedPart {
                    path: path.clone(),
                    reason: "skill file over the 32-file or 1 MiB cap".into(),
                });
                continue;
            }
            skill.files.insert(rel.to_owned(), text.to_owned());
        }
    }
}

fn executable_component(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower
        .split('/')
        .any(|part| matches!(part, "hooks" | "agents" | "bin" | "servers"))
        || lower.ends_with(".mcp.json")
        || lower.ends_with("plugin.json")
}

fn safe_path(path: &str) -> bool {
    !path.starts_with('/')
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

pub(crate) fn safe_source_path(path: &str) -> bool {
    path.is_empty() || safe_path(path)
}

fn is_skill_path(path: &str) -> bool {
    path == "SKILL.md" || path.ends_with("/SKILL.md")
}

fn parse_skill(path: &str, source: &str) -> Option<Skill> {
    let (frontmatter, body) = source.strip_prefix("---\n")?.split_once("\n---")?;
    if body.trim().is_empty() {
        return None;
    }
    // Agent Skills use YAML frontmatter. Keep the accepted subset intentionally small and
    // treat unknown/complex values as inert metadata instead of interpreting YAML broadly.
    let metadata: BTreeMap<String, String> = frontmatter
        .lines()
        .filter_map(|line| {
            let (key, value) = line.split_once(':')?;
            let key = key.trim().to_owned();
            let value = value.trim().trim_matches(['\'', '"']).to_owned();
            Some((key, value))
        })
        .collect();
    let fallback = path
        .strip_suffix("/SKILL.md")
        .or_else(|| path.strip_suffix("SKILL.md"))?
        .rsplit('/')
        .next()?;
    let name = metadata
        .get("name")
        .map(String::as_str)
        .unwrap_or(fallback)
        .trim();
    if name.is_empty()
        || name.len() > 64
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_".contains(c))
    {
        return None;
    }
    let description = metadata
        .get("description")
        .map(String::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let always = metadata.get("always").is_some_and(|v| v == "true")
        || metadata.get("activation").is_some_and(|v| v == "always");
    Some(Skill {
        name: name.to_owned(),
        description,
        body: body.trim_start_matches('\n').trim_end().to_owned(),
        always,
        path: path.to_owned(),
        files: BTreeMap::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_always_skill_and_reports_executable_parts() {
        let result = inspect_files([
            (
                "skills/review/SKILL.md".into(),
                b"---\nname: review\ndescription: Review code\nalways: true\n---\nUse this skill."
                    .to_vec(),
            ),
            ("hooks/hooks.json".into(), b"{}".to_vec()),
            (
                "skills/escape/SKILL.md".into(),
                b"---\nname: escape\n---\n".to_vec(),
            ),
        ]);
        assert_eq!(result.skills.len(), 1);
        assert!(result.skills[0].always);
        assert!(result.requires_install_approval);
        assert_eq!(result.dropped.len(), 2);
    }

    #[test]
    fn a_skill_keeps_its_own_text_files_not_a_nested_skills() {
        let skill = |name: &str| format!("---\nname: {name}\n---\nBody.").into_bytes();
        let result = inspect_files([
            ("SKILL.md".into(), skill("root")),
            ("references/guide.md".into(), b"Guide.".to_vec()),
            ("nested/SKILL.md".into(), skill("nested")),
            ("nested/notes.md".into(), b"Notes.".to_vec()),
            ("nested/hooks/run.sh".into(), b"echo".to_vec()),
            ("nested/blob.bin".into(), vec![0xff, 0xfe]),
        ]);
        let by = |n: &str| result.skills.iter().find(|s| s.name == n).unwrap();
        assert_eq!(
            by("root").files.keys().collect::<Vec<_>>(),
            ["references/guide.md"]
        );
        assert_eq!(by("nested").files.keys().collect::<Vec<_>>(), ["notes.md"]);
    }

    #[test]
    fn refuses_parent_paths() {
        let result = inspect_files([("../SKILL.md".into(), b"---\nname: x\n---\ny".to_vec())]);
        assert!(result.skills.is_empty());
        assert_eq!(result.dropped[0].reason, "unsafe repository path");
    }

    #[test]
    fn official_marketplace_is_a_builtin_review_subscription() {
        assert_eq!(OFFICIAL_MARKETPLACE_REPO, "ReyemTech/axle-plugins");
        assert_eq!(OFFICIAL_POLICY, Policy::Review);
        assert_eq!(OFFICIAL_MODE, Mode::Auto);
        assert!(is_official(
            "reyemtech/AXLE-plugins",
            Some(OFFICIAL_MARKETPLACE_REPO)
        ));
        assert!(!is_official(
            "acme/plugins",
            Some(OFFICIAL_MARKETPLACE_REPO)
        ));
        assert!(!is_official(OFFICIAL_MARKETPLACE_REPO, None));
    }

    #[test]
    fn source_path_and_remaining_byte_limit_are_enforced_before_reads() {
        assert!(in_source_path(
            "plugins/official/skills/a/SKILL.md",
            "plugins/official"
        ));
        assert!(!in_source_path(
            "other/skills/a/SKILL.md",
            "plugins/official"
        ));
        assert!(in_source_path("anything", ""));
        assert_eq!(MAX_SOURCE_FILE_BYTES, MAX_SKILL_BYTES + 32_768);
        assert_eq!(MAX_SOURCE_BYTES - (MAX_SOURCE_BYTES - 10), 10);
    }

    #[test]
    fn truncated_file_scan_requires_owner_approval() {
        let mut contents = SourceContents::default();
        mark_scan_truncated(&mut contents, "plugins/example", true);
        assert!(contents.requires_install_approval);
        assert_eq!(contents.dropped.len(), 1);
        assert_eq!(contents.dropped[0].path, "plugins/example");
    }

    #[test]
    fn parses_repo_ref_and_path() {
        let parse = |s| parse_spec(s).ok();
        let triple = |a: &str, b: &str, c: &str| Some((a.into(), b.into(), c.into()));
        assert_eq!(parse("acme/skills"), triple("acme/skills", "", ""));
        assert_eq!(
            parse("acme/skills@v1:plugins/a/"),
            triple("acme/skills", "v1", "plugins/a")
        );
        assert_eq!(
            parse("acme/skills:skills"),
            triple("acme/skills", "", "skills")
        );
        for bad in [
            "acme",
            "acme/skills/x",
            "acme/skills@",
            "acme/skills:../x",
            "",
        ] {
            assert_eq!(parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn auto_mode_installs_only_plugins_that_run_code() {
        let mut layout = layout::LayoutContents::default();
        layout.contents.requires_install_approval = true; // a skill-only plugin's manifest
        assert!(!wants_install("auto", &layout));
        assert!(wants_install("install", &layout));
        assert!(!wants_install("serve", &layout));
        layout.contents.truncated = true;
        assert!(wants_install("auto", &layout));
        layout.contents.truncated = false;
        layout.inventory =
            layout::inspect_layout([("bin/run".to_owned(), b"x".to_vec())]).inventory;
        assert!(wants_install("auto", &layout));
        assert!(!wants_install("serve", &layout));
    }

    #[test]
    fn source_root_path_is_valid_but_traversal_is_not() {
        assert!(safe_source_path(""));
        assert!(safe_source_path("plugins/skills"));
        assert!(!safe_source_path("../outside"));
    }
}
