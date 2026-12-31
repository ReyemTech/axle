//! Source updates (Plan v6 A, steps 8 and 23): poll each source's ref, and when the files
//! under its path changed, apply its policy.
//!
//! - `pin`: nothing is read or changed.
//! - `review`: one open `source_update` change per source, with a per-file diff; a newer
//!   commit replaces the open card, and the approved commit keeps serving until a decision.
//! - `auto`: applied at once, shown as "changed without review" with a revert, but only for
//!   the official marketplace or an owner in `sources.trusted_owners`, never in install mode,
//!   and only when every changed file is markdown that adds no skill and touches no `always`
//!   skill. Anything else falls back to `review`.
//!
//! A new head that does not contain the served commit (a force-push, or a repository deleted
//! and re-created under the same name) is never applied automatically: its card says the
//! history was rewritten.
//!
//! A repository that answers 404, 410 or a redirect (deleted, renamed or transferred) keeps
//! its snapshot: the source is set to `pin` and a card asks the owner to follow it again.
use std::collections::BTreeMap;
use std::time::Duration;

use futures_util::stream::{self, StreamExt};
use serde_json::{Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::delivery::engine::ObserveError;
use crate::delivery::engine::github::transport::Transport;
use crate::delivery::github::registry::{contains, list_tree, read_file, resolve_ref};
use crate::delivery::links::RepoRef;
use crate::store::{
    AgentSource, PendingChangeWrite, SourceMove, SourcePollWrite, Store, StoreError, StoreResult,
};

/// The pending-change kind of every update card.
pub const KIND: &str = "source_update";
/// How often `axl serve` polls every source.
pub const POLL_INTERVAL: Duration = Duration::from_secs(60 * 60);
/// Why an update whose head does not contain the served commit needs review.
const REWRITTEN: &str = "the history was rewritten or the repository re-created";
/// Why an automatic update waits: the owner has not approved the served commit's install card
/// (or, for the official marketplace, not approved it at all), so nothing may go live yet.
const UNAPPROVED: &str = "the install decision for the served commit is not approved";
/// The most changed files one card reads and diffs.
const MAX_DIFF_FILES: usize = 50;
/// The most bytes of one file's diff a card keeps.
const MAX_DIFF_BYTES: usize = 16 * 1024;

/// What one poll of a source did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollOutcome {
    /// `pin`: not polled.
    Pinned,
    /// The ref still names the commit seen last.
    Unchanged,
    /// A new commit, but nothing under the source's path changed against the served one.
    Seen,
    /// A review card was opened (or replaced).
    Review,
    /// `auto`: the update now serves, with a "changed without review" card.
    AutoApplied,
    /// The repository moved or is gone: pinned, with a card.
    Gone,
    /// The source changed while it was read; the next poll tries again.
    Raced,
}

/// Polls every source once. Errors are logged per source and never stop the others.
pub async fn poll_sources(store: &dyn Store, transport: &Transport, now: OffsetDateTime) {
    let sources = match store.list_sources().await {
        Ok(sources) => sources,
        Err(error) => {
            eprintln!("axl: source poll: {error}");
            return;
        }
    };
    let trusted = trusted_owners(store).await;
    for source in sources {
        if let Err(error) = poll_source(store, transport, &source, &trusted, now).await {
            eprintln!("axl: source poll {}: {error}", source.repo);
        }
    }
}

/// `sources.trusted_owners`, and the official marketplace as a whole `owner/repo` entry.
pub async fn trusted_owners(store: &dyn Store) -> Vec<String> {
    let settings = crate::service::settings::effective_or_defaults(store, None).await;
    let mut trusted = settings.sources_trusted_owners();
    trusted.extend(settings.official_marketplace());
    trusted
}

/// `axl sources refresh` of an `auto` source: the update was applied (with a revert card).
pub const REFRESH_APPLIED: &str = "applied";
/// An update card waits for the owner's review.
pub const REFRESH_REVIEW: &str = "review";
/// The source serves its ref's head.
pub const REFRESH_AT_HEAD: &str = "at_head";
/// The ref moved, but nothing under the source's path changed: it stays at its commit.
pub const REFRESH_UNCHANGED_PATH: &str = "unchanged_path";
/// The owner already rejected or reverted the ref's head: the source stays behind it.
pub const REFRESH_DECIDED: &str = "decided";
/// The repository moved or is gone: the source is pinned, and a card asks to follow it again.
pub const REFRESH_GONE: &str = "gone";

/// What a refresh's poll did, for the owner; `source` is the source as stored after it.
pub async fn refresh_update(
    store: &dyn Store,
    source: &AgentSource,
    outcome: PollOutcome,
) -> StoreResult<&'static str> {
    Ok(match outcome {
        PollOutcome::AutoApplied => REFRESH_APPLIED,
        PollOutcome::Review => REFRESH_REVIEW,
        PollOutcome::Gone => REFRESH_GONE,
        PollOutcome::Raced => {
            return Err(StoreError::Conflict(
                "the source changed while it was read; refresh again".into(),
            ));
        }
        PollOutcome::Unchanged | PollOutcome::Seen | PollOutcome::Pinned => {
            // The poll recorded the ref's head as seen.
            let Some(head) = source
                .seen_commit
                .as_deref()
                .filter(|h| *h != source.revision)
            else {
                return Ok(REFRESH_AT_HEAD);
            };
            let card = store.find_pending_change(KIND, &source.repo).await?;
            let card = card
                .as_ref()
                .and_then(|c| Some((c.state.as_str(), c.to_value.as_ref()?)));
            match card {
                // An earlier poll's update card may still be open.
                Some(("open", v)) if v["kind"] == "update" => REFRESH_REVIEW,
                Some(("rejected", v)) if v["to"] == head => REFRESH_DECIDED,
                _ => REFRESH_UNCHANGED_PATH,
            }
        }
    })
}

/// Polls one source: one conditional `commits` read, then the trees of the served and the new
/// commit and the changed files only when the ref moved.
pub async fn poll_source(
    store: &dyn Store,
    transport: &Transport,
    source: &AgentSource,
    trusted_owners: &[String],
    now: OffsetDateTime,
) -> StoreResult<PollOutcome> {
    if source.policy == "pin" {
        return Ok(PollOutcome::Pinned);
    }
    let repo = RepoRef::parse(&source.repo)
        .ok_or_else(|| StoreError::Invalid("invalid source repo".into()))?;
    let head = match resolve_ref(transport, &repo, &source.reference).await {
        Ok(head) => head,
        Err(error) if gone(&error) => return pin_gone(store, source, now).await,
        Err(error) => return Err(StoreError::Invalid(error.to_string())),
    };
    if source.seen_commit.as_deref() == Some(head.as_str()) {
        return Ok(PollOutcome::Unchanged);
    }
    if head == source.revision {
        return record_seen(store, source, &head, now).await;
    }
    let observe = |e: ObserveError| StoreError::Invalid(e.to_string());
    let rewritten = !contains(transport, &repo, &source.revision, &head)
        .await
        .map_err(observe)?;
    let old = match files(transport, &repo, &source.revision, &source.path).await {
        // A re-created repository no longer has the served commit: every file is new.
        Err(ObserveError::NotFound) if rewritten => BTreeMap::new(),
        old => old.map_err(observe)?,
    };
    let new = files(transport, &repo, &head, &source.path)
        .await
        .map_err(observe)?;
    if old == new {
        return record_seen(store, source, &head, now).await;
    }
    let changed = changed_files(&old, &new);
    let truncated = changed.len() > MAX_DIFF_FILES;
    // Built before streaming: a closure in `map` trips the `Send` check of the spawned poll.
    let reads: Vec<_> = changed
        .iter()
        .take(MAX_DIFF_FILES)
        .map(|(path, status)| {
            read_change(
                transport,
                &repo,
                &source.revision,
                &head,
                path.clone(),
                status,
            )
        })
        .collect();
    let read = stream::iter(reads)
        .buffered(super::MAX_SOURCE_FILE_CONCURRENCY)
        .collect::<Vec<_>>()
        .await;
    let mut reasons = auto_refusals(source, trusted_owners, &read, truncated);
    if rewritten {
        reasons.push(REWRITTEN);
    }
    if source.policy == "auto" && reasons.is_empty() && !install_approved(store, source).await? {
        reasons.push(UNAPPROVED);
    }
    let auto = source.policy == "auto" && reasons.is_empty();
    let change = PendingChangeWrite {
        id: Uuid::now_v7(),
        kind: KIND.into(),
        subject: source.repo.clone(),
        from_value: None,
        to_value: Some(json!({
            "kind": if auto { "auto" } else { "update" },
            "source_id": source.id,
            "repo": &source.repo,
            "ref": &source.reference,
            "path": &source.path,
            "from": &source.revision,
            "to": &head,
            "files": read.iter().map(FileChange::card).collect::<Vec<_>>(),
            "more_files": changed.len().saturating_sub(MAX_DIFF_FILES),
            "rewritten": rewritten,
            "reasons": if source.policy == "auto" { reasons } else { Vec::new() },
        })),
        snapshot_id: None,
        created_at: now,
    };
    let written = store
        .record_source_poll(&SourcePollWrite {
            source_id: source.id,
            expect_rev: source.revision.clone(),
            expect_policy: source.policy.clone(),
            seen_commit: Some(head.clone()),
            apply: auto.then(|| SourceMove {
                source_id: source.id,
                expect: source.revision.clone(),
                revision: head.clone(),
                policy: None,
                follows: None,
            }),
            change: Some(change),
            now,
        })
        .await?;
    Ok(match (written, auto) {
        (false, _) => PollOutcome::Raced,
        (true, true) => PollOutcome::AutoApplied,
        (true, false) => PollOutcome::Review,
    })
}

/// Whether an automatic update may make a new commit live: no install card for the served
/// commit is waiting or refused, and the official marketplace was approved (has a live commit).
async fn install_approved(store: &dyn Store, source: &AgentSource) -> StoreResult<bool> {
    let subject = format!("{} @ {}", source.repo, source.revision);
    if store
        .find_pending_change("source_install", &subject)
        .await?
        .is_some_and(|c| c.state != "approved")
    {
        return Ok(false);
    }
    Ok(!crate::service::skills::official_pending(source))
}

/// Reads both sides of one changed file as text, as far as its status has them.
async fn read_change(
    transport: &Transport,
    repo: &RepoRef,
    from: &str,
    to: &str,
    path: String,
    status: &'static str,
) -> FileChange {
    let before = match status {
        "added" => None,
        _ => read_text(transport, repo, from, &path).await,
    };
    let after = match status {
        "removed" => None,
        _ => read_text(transport, repo, to, &path).await,
    };
    FileChange {
        path,
        status,
        readable: (status == "added" || before.is_some())
            && (status == "removed" || after.is_some()),
        before,
        after,
    }
}

async fn read_text(
    transport: &Transport,
    repo: &RepoRef,
    commit: &str,
    path: &str,
) -> Option<String> {
    let file = read_file(transport, repo, commit, path, super::MAX_SOURCE_FILE_BYTES)
        .await
        .ok()?;
    String::from_utf8(file.bytes).ok()
}

/// Records `head` as seen without a card: nothing under the source's path changed.
async fn record_seen(
    store: &dyn Store,
    source: &AgentSource,
    head: &str,
    now: OffsetDateTime,
) -> StoreResult<PollOutcome> {
    let written = store
        .record_source_poll(&SourcePollWrite {
            source_id: source.id,
            expect_rev: source.revision.clone(),
            expect_policy: source.policy.clone(),
            seen_commit: Some(head.to_owned()),
            apply: None,
            change: None,
            now,
        })
        .await?;
    Ok(if written {
        PollOutcome::Seen
    } else {
        PollOutcome::Raced
    })
}

/// Decides an open update card: `approve` pins a reviewed update, keeps an automatic one, or
/// follows a moved repository again; otherwise it rejects a reviewed update, reverts an
/// automatic one, or leaves a moved repository pinned. `false`: the source changed since the
/// card was written and nothing was done.
pub async fn decide(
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
        .find(|c| c.id == id && c.kind == KIND)
        .ok_or(StoreError::NotFound("pending change"))?;
    let v = change.to_value.unwrap_or(Value::Null);
    let text = |key: &str| v[key].as_str().unwrap_or_default().to_owned();
    let source_id = Uuid::parse_str(&text("source_id"))
        .map_err(|_| StoreError::Corrupt("source update without a source".into()))?;
    // The ref and path the card was written for; a card from before they were recorded matches.
    let follows = v["ref"]
        .as_str()
        .zip(v["path"].as_str())
        .map(|(r, p)| (r.to_owned(), p.to_owned()));
    let movement = |expect: String, revision: String, policy: Option<String>| SourceMove {
        source_id,
        expect,
        revision,
        policy,
        follows: follows.clone(),
    };
    let apply = match (v["kind"].as_str(), approve) {
        (Some("update"), true) => Some(movement(text("from"), text("to"), None)),
        (Some("auto"), false) => Some(movement(text("to"), text("from"), None)),
        (Some("gone"), true) => Some(movement(text("to"), text("to"), Some(text("policy")))),
        _ => None,
    };
    // The official marketplace serves nothing until its install card is approved; an update
    // approved first would move it past the commit that card asks about.
    if approve
        && apply.is_some()
        && store
            .list_sources()
            .await?
            .iter()
            .any(|s| s.id == source_id && crate::service::skills::official_pending(s))
    {
        return Err(StoreError::Invalid(
            "approve the official marketplace's install card first".into(),
        ));
    }
    let state = if approve { "approved" } else { "rejected" };
    let done = store
        .decide_source_change(id, state, actor, now, apply.as_ref())
        .await?;
    if !done
        && let Some((reference, path)) = &follows
        && let Some(s) = store
            .list_sources()
            .await?
            .into_iter()
            .find(|s| s.id == source_id)
        && (&s.reference != reference || &s.path != path)
    {
        return Err(StoreError::Invalid(format!(
            "this update was for ref {reference}{}; the source now follows {}{}",
            at_path(path),
            s.reference,
            at_path(&s.path)
        )));
    }
    Ok(done)
}

fn at_path(path: &str) -> String {
    if path.is_empty() {
        String::new()
    } else {
        format!(" (path {path})")
    }
}

/// A deleted repository answers 404 (or 410); a renamed or transferred one a redirect, which
/// the transport does not follow.
fn gone(error: &ObserveError) -> bool {
    match error {
        ObserveError::NotFound => true,
        ObserveError::Query { messages } => messages.iter().any(|m| {
            matches!(
                m.as_str(),
                "HTTP 301" | "HTTP 302" | "HTTP 307" | "HTTP 308" | "HTTP 410"
            )
        }),
        _ => false,
    }
}

async fn pin_gone(
    store: &dyn Store,
    source: &AgentSource,
    now: OffsetDateTime,
) -> StoreResult<PollOutcome> {
    let written = store
        .record_source_poll(&SourcePollWrite {
            source_id: source.id,
            expect_rev: source.revision.clone(),
            expect_policy: source.policy.clone(),
            seen_commit: None,
            apply: Some(SourceMove {
                source_id: source.id,
                expect: source.revision.clone(),
                revision: source.revision.clone(),
                policy: Some("pin".into()),
                follows: None,
            }),
            change: Some(PendingChangeWrite {
                id: Uuid::now_v7(),
                kind: KIND.into(),
                subject: source.repo.clone(),
                from_value: None,
                to_value: Some(json!({
                    "kind": "gone",
                    "source_id": source.id,
                    "repo": &source.repo,
                    "from": &source.revision,
                    "to": &source.revision,
                    "policy": &source.policy,
                })),
                snapshot_id: None,
                created_at: now,
            }),
            now,
        })
        .await?;
    Ok(if written {
        PollOutcome::Gone
    } else {
        PollOutcome::Raced
    })
}

/// Path to blob SHA of every file under `root` at `commit`.
async fn files(
    transport: &Transport,
    repo: &RepoRef,
    commit: &str,
    root: &str,
) -> Result<BTreeMap<String, String>, ObserveError> {
    Ok(list_tree(transport, repo, commit, 2_000)
        .await?
        .into_iter()
        .filter(|e| e.kind == "blob" && super::in_source_path(&e.path, root))
        .map(|e| (e.path, e.sha))
        .collect())
}

fn changed_files(
    old: &BTreeMap<String, String>,
    new: &BTreeMap<String, String>,
) -> Vec<(String, &'static str)> {
    let mut changed = Vec::new();
    for (path, sha) in new {
        match old.get(path) {
            None => changed.push((path.clone(), "added")),
            Some(before) if before != sha => changed.push((path.clone(), "modified")),
            Some(_) => {}
        }
    }
    changed.extend(
        old.keys()
            .filter(|p| !new.contains_key(*p))
            .map(|p| (p.clone(), "removed")),
    );
    changed.sort();
    changed
}

struct FileChange {
    path: String,
    status: &'static str,
    before: Option<String>,
    after: Option<String>,
    /// Both sides the status needs were read as text.
    readable: bool,
}

impl FileChange {
    fn card(&self) -> Value {
        let diff = self.readable.then(|| {
            let diff = similar::TextDiff::from_lines(
                self.before.as_deref().unwrap_or(""),
                self.after.as_deref().unwrap_or(""),
            )
            .unified_diff()
            .context_radius(3)
            .header(&self.path, &self.path)
            .to_string();
            cut(diff, MAX_DIFF_BYTES)
        });
        json!({"path": &self.path, "status": self.status, "diff": diff})
    }

    fn touches_always_skill(&self) -> bool {
        [&self.before, &self.after]
            .into_iter()
            .flatten()
            .any(|text| super::parse_skill(&self.path, text).is_some_and(|skill| skill.always))
    }
}

/// Why an `auto` source's update needs review anyway; empty: it may apply without one.
fn auto_refusals(
    source: &AgentSource,
    trusted_owners: &[String],
    files: &[FileChange],
    truncated: bool,
) -> Vec<&'static str> {
    let mut reasons = Vec::new();
    if source.mode == "install" {
        reasons.push("install mode is always reviewed");
    }
    if !trusted(&source.repo, trusted_owners) {
        reasons.push("the owner is not trusted");
    }
    if truncated || files.iter().any(|f| !f.readable) {
        reasons.push("not every changed file could be read");
    }
    if files
        .iter()
        .any(|f| f.status == "added" && super::is_skill_path(&f.path))
        || adds_skill_name(files)
    {
        reasons.push("the update adds a skill");
    }
    if files
        .iter()
        .any(|f| !f.path.to_ascii_lowercase().ends_with(".md"))
    {
        reasons.push("the update touches a script or another non-markdown file");
    }
    if files.iter().any(FileChange::touches_always_skill) {
        reasons.push("the update touches an always-on skill");
    }
    reasons
}

/// A skill name parses after the update that did not before: an edited `SKILL.md` that
/// becomes valid, or one renamed.
fn adds_skill_name(files: &[FileChange]) -> bool {
    let names = |side: fn(&FileChange) -> &Option<String>| {
        files
            .iter()
            .filter(|f| super::is_skill_path(&f.path))
            .filter_map(|f| super::parse_skill(&f.path, side(f).as_deref()?))
            .map(|skill| skill.name)
            .collect::<std::collections::BTreeSet<_>>()
    };
    let before = names(|f| &f.before);
    names(|f| &f.after)
        .iter()
        .any(|name| !before.contains(name))
}

/// A repository whose owner is in `sources.trusted_owners`, or that the list names as
/// `owner/repo` (the official marketplace, added by `poll_sources`).
fn trusted(repo: &str, trusted_owners: &[String]) -> bool {
    let owner = repo.split_once('/').map_or(repo, |(owner, _)| owner);
    trusted_owners
        .iter()
        .any(|t| t.eq_ignore_ascii_case(owner) || t.eq_ignore_ascii_case(repo))
}

fn cut(mut text: String, max: usize) -> String {
    if text.len() > max {
        let mut end = max;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push_str("\n… diff cut\n");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(repo: &str, mode: &str) -> AgentSource {
        let t = OffsetDateTime::UNIX_EPOCH;
        AgentSource {
            id: Uuid::nil(),
            repo: repo.into(),
            path: String::new(),
            reference: "main".into(),
            revision: "a".repeat(40),
            policy: "auto".into(),
            mode: mode.into(),
            applies_to: json!("all"),
            audience: json!([]),
            live_commit: None,
            seen_commit: None,
            license: None,
            behind_by: None,
            behind_of: None,
            origin: None,
            auto_install: false,
            created_at: t,
            updated_at: t,
        }
    }

    fn change(
        path: &str,
        status: &'static str,
        before: Option<&str>,
        after: Option<&str>,
    ) -> FileChange {
        FileChange {
            path: path.into(),
            status,
            before: before.map(Into::into),
            after: after.map(Into::into),
            readable: true,
        }
    }

    #[test]
    fn auto_applies_only_trusted_markdown_edits() {
        let edit = [change(
            "skills/a/SKILL.md",
            "modified",
            Some("---\nname: a\n---\nold"),
            Some("---\nname: a\n---\nnew"),
        )];
        let owners = ["Acme".to_string()];
        assert!(auto_refusals(&source("acme/skills", "serve"), &owners, &edit, false).is_empty());
        assert!(
            auto_refusals(
                &source("ReyemTech/axle-plugins", "auto"),
                &["reyemtech/axle-plugins".into()],
                &edit,
                false
            )
            .is_empty()
        );
        assert_eq!(
            auto_refusals(&source("other/skills", "serve"), &owners, &edit, false),
            ["the owner is not trusted"]
        );
        assert_eq!(
            auto_refusals(&source("acme/skills", "install"), &owners, &edit, false),
            ["install mode is always reviewed"]
        );
        assert_eq!(
            auto_refusals(&source("acme/skills", "serve"), &owners, &edit, true),
            ["not every changed file could be read"]
        );
        let script = [change("bin/run.sh", "modified", Some("a"), Some("b"))];
        assert_eq!(
            auto_refusals(&source("acme/skills", "serve"), &owners, &script, false),
            ["the update touches a script or another non-markdown file"]
        );
        let added = [change(
            "skills/b/SKILL.md",
            "added",
            None,
            Some("---\nname: b\n---\nx"),
        )];
        assert_eq!(
            auto_refusals(&source("acme/skills", "serve"), &owners, &added, false),
            ["the update adds a skill"]
        );
        let became_valid = [change(
            "skills/b/SKILL.md",
            "modified",
            Some("not a skill yet"),
            Some("---\nname: b\n---\nx"),
        )];
        assert_eq!(
            auto_refusals(
                &source("acme/skills", "serve"),
                &owners,
                &became_valid,
                false
            ),
            ["the update adds a skill"]
        );
        let always = [change(
            "skills/a/SKILL.md",
            "modified",
            Some("---\nname: a\nalways: true\n---\nold"),
            Some("---\nname: a\n---\nnew"),
        )];
        assert_eq!(
            auto_refusals(&source("acme/skills", "serve"), &owners, &always, false),
            ["the update touches an always-on skill"]
        );
    }

    #[test]
    fn changed_files_lists_added_modified_and_removed() {
        let old = BTreeMap::from([("a".to_string(), "1".to_string()), ("b".into(), "2".into())]);
        let new = BTreeMap::from([("a".to_string(), "9".to_string()), ("c".into(), "3".into())]);
        assert_eq!(
            changed_files(&old, &new),
            [
                ("a".to_string(), "modified"),
                ("b".into(), "removed"),
                ("c".into(), "added")
            ]
        );
    }

    #[test]
    fn redirects_and_missing_repos_are_gone() {
        assert!(gone(&ObserveError::NotFound));
        assert!(gone(&ObserveError::Query {
            messages: vec!["HTTP 301".into()]
        }));
        assert!(!gone(&ObserveError::Decode));
    }

    #[test]
    fn long_diffs_are_cut_on_a_char_boundary() {
        let cut = cut("é".repeat(10), 5);
        assert!(cut.starts_with("éé"));
        assert!(cut.ends_with("diff cut\n"));
    }
}
