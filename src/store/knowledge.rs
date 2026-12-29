//! The `knowledge` area: short typed notes (findings) and long named documents (`doc`) agents
//! post per project, with an append-only history. Both backends hold the same rules, each in
//! one transaction:
//! - `post_finding` inserts a note, or folds it into the open note of the same project, kind
//!   and [`fold_key`] (updating it and recording a `folded` event with the replaced values);
//!   a `failed` note also supersedes the open `patch_summary` with that fold key; a `doc` post
//!   whose title, body and tags equal the open doc's writes nothing (`unchanged`);
//! - `set_finding_status` resolves, archives, forgets, pins or unpins, guarded on the current
//!   state; a forget is an archive whose `archived` event records `forgotten` and its reason
//!   (the event kinds are a CHECK list, so it needs no migration);
//! - a post with `guard_since` is refused, in the same transaction that would write it, when
//!   it would bring back a note forgotten after that time ([`brings_back`]): it writes
//!   nothing and returns the forgotten note with `forgotten_at`. On Postgres a guarded post
//!   and a forget take the same per-scope lock, so a forget cannot commit between the check
//!   and the write; on SQLite the one write lock does it;
//! - `set_finding_embedding` stores a vector only while the note's title and body are the
//!   ones embedded; a fold clears it, so `list_findings_needing_embedding` lists the note
//!   again.
//!
//! Keyword search matches lower-cased terms against `search`, the title and body lower-cased
//! in Rust when written, so both backends fold case alike (SQLite's `lower()` is ASCII only).
//!
//! `updated_at` moves only when the text does (post or fold); status changes are events.

use serde_json::Value;
use time::OffsetDateTime;

use crate::domain::{AgentId, FindingId, ProjectId, TaskId};

use super::{StoreError, StoreResult};

macro_rules! text_enum {
    ($(#[$meta:meta])* $name:ident { $($variant:ident => $text:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum $name { $($variant),+ }

        impl $name {
            pub fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $text),+ }
            }

            pub fn parse(s: &str) -> StoreResult<Self> {
                match s {
                    $($text => Ok(Self::$variant),)+
                    other => Err(StoreError::Corrupt(format!(
                        concat!(stringify!($name), " {}"), other
                    ))),
                }
            }
        }
    };
}

text_enum!(
    /// What a note records.
    FindingKind {
        Fact => "fact",
        Failed => "failed",
        PatchSummary => "patch_summary",
        Suggestion => "suggestion",
        Doc => "doc",
    }
);

text_enum!(
    /// Where a note stands; only `open` notes fold.
    FindingStatus {
        Open => "open",
        Superseded => "superseded",
        Resolved => "resolved",
        Archived => "archived",
    }
);

text_enum!(
    /// One history entry's kind.
    FindingEventKind {
        Posted => "posted",
        Folded => "folded",
        Superseded => "superseded",
        Resolved => "resolved",
        Pinned => "pinned",
        Unpinned => "unpinned",
        Archived => "archived",
    }
);

/// A curation step on a note (`set_finding_status`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FindingAction {
    /// `open` to `resolved`.
    Resolve,
    /// Any status but `archived` to `archived`.
    Archive,
    /// An archive with a reason ([`FindingStatusChange::reason`]): its event records
    /// `forgotten`, and the service refuses an agent's re-post of it for a while.
    Forget,
    /// Unpinned to pinned.
    Pin,
    /// Pinned to unpinned.
    Unpin,
}

/// A note to post. `paths` are normalised ([`normalise_path`]) before they are stored.
#[derive(Debug, Clone)]
pub struct NewProjectFinding<'a> {
    /// The id a new row gets; a fold keeps the open row's.
    pub id: FindingId,
    /// A folded project resolves to its survivor.
    pub project: ProjectId,
    pub kind: FindingKind,
    pub title: &'a str,
    pub body: &'a str,
    pub evidence: Option<&'a str>,
    pub paths: &'a [String],
    pub symbol: Option<&'a str>,
    pub task: Option<TaskId>,
    pub tags: &'a [String],
    /// `None`: the owner, through the UI.
    pub author: Option<AgentId>,
    pub now: OffsetDateTime,
    /// Refuse the post if it would bring back a note forgotten after this time (`None`: no
    /// guard, as for the owner re-adding one).
    pub guard_since: Option<OffsetDateTime>,
}

/// What `post_finding` did.
#[derive(Debug, Clone, PartialEq)]
pub struct PostedFinding {
    pub finding: Finding,
    /// Folded into an open note rather than inserted.
    pub folded: bool,
    /// The open `patch_summary` notes a `failed` post superseded.
    pub superseded: Vec<FindingId>,
    /// A `doc` post equal to the open doc: nothing was written.
    pub unchanged: bool,
    /// The post would bring back `finding`, forgotten at this time, inside the guard:
    /// nothing was written.
    pub forgotten_at: Option<OffsetDateTime>,
}

/// A stored note's vector.
#[derive(Debug, Clone, PartialEq)]
pub struct FindingEmbedding {
    pub model: String,
    pub vector: Vec<f32>,
}

/// A stored note.
#[derive(Debug, Clone, PartialEq)]
pub struct Finding {
    pub id: FindingId,
    pub project: ProjectId,
    pub kind: FindingKind,
    pub title: String,
    pub body: String,
    pub evidence: Option<String>,
    pub paths: Vec<String>,
    pub symbol: Option<String>,
    pub fold_key: Option<String>,
    pub task: Option<TaskId>,
    pub tags: Vec<String>,
    pub status: FindingStatus,
    pub superseded_by: Option<FindingId>,
    pub pinned: bool,
    pub author: Option<AgentId>,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
    pub embedding: Option<FindingEmbedding>,
    /// 1 for the first post, plus one per fold.
    pub version: i64,
    /// The body's length in bytes (a listed doc's `body` is left empty).
    pub bytes: i64,
}

/// One history entry of a note.
#[derive(Debug, Clone, PartialEq)]
pub struct FindingEvent {
    pub seq: i64,
    pub event: FindingEventKind,
    /// The values the change replaced, as JSON.
    pub previous: Option<Value>,
    pub agent: Option<AgentId>,
    pub at: OffsetDateTime,
}

/// `list_findings`' filters; every one given must hold.
#[derive(Debug, Clone)]
pub struct FindingFilter<'a> {
    /// Also the notes of projects folded into it.
    pub project: ProjectId,
    pub kind: Option<FindingKind>,
    /// Only this status; `None`: `open`, or every status with `include_closed`.
    pub status: Option<FindingStatus>,
    pub include_closed: bool,
    pub task: Option<TaskId>,
    /// Any of these tags (empty: no filter).
    pub tags: &'a [String],
    /// A note path starting with any of these (empty: no filter).
    pub paths: &'a [String],
    /// Every whitespace-separated term, case-insensitive, in title or body.
    pub query: Option<&'a str>,
    /// Leave `doc` rows out unless `kind` asks for them.
    pub no_docs: bool,
    /// Only the row with this fold key (a doc's: its encoded name).
    pub fold_key: Option<&'a str>,
    pub limit: u32,
}

/// A curation step (`set_finding_status`).
#[derive(Debug, Clone, Copy)]
pub struct FindingStatusChange<'a> {
    pub id: FindingId,
    pub action: FindingAction,
    /// What a `Forget` records as its reason; other actions ignore it.
    pub reason: Option<&'a str>,
    /// `None`: the owner.
    pub agent: Option<AgentId>,
    pub now: OffsetDateTime,
}

/// A computed vector for a note (`set_finding_embedding`).
#[derive(Debug, Clone, Copy)]
pub struct FindingEmbeddingWrite<'a> {
    pub id: FindingId,
    pub model: &'a str,
    pub vector: &'a [f32],
    /// The title and body the vector was computed from: another text keeps it out.
    pub title: &'a str,
    pub body: &'a str,
}

/// A path as notes store it: trimmed, `\` as `/`, no leading `./` or `/`.
pub fn normalise_path(p: &str) -> String {
    let p = p.trim().replace('\\', "/");
    let mut p = p.as_str();
    loop {
        if let Some(rest) = p.strip_prefix("./") {
            p = rest;
        } else if let Some(rest) = p.strip_prefix('/') {
            p = rest;
        } else {
            return p.to_string();
        }
    }
}

/// The key notes fold on: the normalised first path, `#`, and the trimmed symbol; `None`
/// when either is missing or empty. A `%` or `#` in the path is percent-encoded, so no
/// path and symbol pair spells another's key. A `doc` folds on its name (the first path)
/// alone, with no `#` part.
pub fn fold_key(kind: FindingKind, paths: &[String], symbol: Option<&str>) -> Option<String> {
    let path = normalise_path(paths.first()?);
    let path = path.replace('%', "%25").replace('#', "%23");
    if kind == FindingKind::Doc {
        return (!path.is_empty()).then_some(path);
    }
    let symbol = symbol?.trim();
    (!path.is_empty() && !symbol.is_empty()).then(|| format!("{path}#{symbol}"))
}

/// The kinds whose open notes with the same fold key a post of `kind` supersedes: its own
/// (a twin left open when two projects merged), and for `failed` the `patch_summary`.
pub(crate) fn supersedes(kind: FindingKind) -> &'static [FindingKind] {
    match kind {
        FindingKind::Failed => &[FindingKind::Failed, FindingKind::PatchSummary],
        FindingKind::Fact => &[FindingKind::Fact],
        FindingKind::PatchSummary => &[FindingKind::PatchSummary],
        FindingKind::Suggestion => &[FindingKind::Suggestion],
        FindingKind::Doc => &[FindingKind::Doc],
    }
}

/// The reason `e` recorded when it forgot its note; `None` when it is not a forget.
pub fn forgotten_reason(e: &FindingEvent) -> Option<&str> {
    let p = e.previous.as_ref()?;
    if e.event != FindingEventKind::Archived || p.get("forgotten")? != &Value::Bool(true) {
        return None;
    }
    Some(p.get("reason").and_then(Value::as_str).unwrap_or_default())
}

/// Whether a post of `f` (fold key `fold`) would bring back a forgotten note of its kind with
/// `title` and `key`: the same fold key, or the same title, case and spacing aside.
pub(crate) fn brings_back(
    f: &NewProjectFinding<'_>,
    fold: Option<&str>,
    title: &str,
    key: Option<&str>,
) -> bool {
    let norm = |s: &str| {
        s.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    };
    (fold.is_some() && fold == key) || norm(f.title) == norm(title)
}

/// A `doc` post that changes nothing of the open doc (title, body, tags) writes nothing.
pub(crate) fn unchanged(f: &NewProjectFinding<'_>, open: &Finding) -> bool {
    f.kind == FindingKind::Doc
        && open.title == f.title
        && open.body == f.body
        && open.tags == f.tags
}

/// The `search` column: title and body, lower-cased as the query terms are.
pub(crate) fn search_text(title: &str, body: &str) -> String {
    format!("{title}\n{body}").to_lowercase()
}

/// The lower-cased search terms of a keyword query.
pub(crate) fn query_terms(q: Option<&str>) -> Vec<String> {
    q.map(|q| q.split_whitespace().map(str::to_lowercase).collect())
        .unwrap_or_default()
}

/// A vector as stored: little-endian f32s.
pub(crate) fn embedding_bytes(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|f| f.to_le_bytes()).collect()
}

/// A stored vector back, checked against its recorded dimension.
pub(crate) fn embedding_of(
    bytes: Option<Vec<u8>>,
    model: Option<String>,
    dim: Option<i64>,
) -> StoreResult<Option<FindingEmbedding>> {
    let (Some(bytes), Some(model)) = (bytes, model) else {
        return Ok(None);
    };
    if bytes.len() % 4 != 0 || dim != Some((bytes.len() / 4) as i64) {
        return Err(StoreError::Corrupt(format!(
            "finding embedding: {} bytes, dimension {dim:?}",
            bytes.len()
        )));
    }
    let vector = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| f32::from_le_bytes(*c))
        .collect();
    Ok(Some(FindingEmbedding { model, vector }))
}

/// A folded note's replaced values, for its `folded` event.
pub(crate) fn fold_previous(f: &Finding) -> Value {
    serde_json::json!({
        "title": f.title,
        "body": f.body,
        "evidence": f.evidence,
        "paths": f.paths,
        "tags": f.tags,
        "task_id": f.task,
        "author_agent_id": f.author,
        "updated_at": super::archive::ts_text(f.updated_at),
    })
}

/// What a curation step needs and does: the guard on the current state, the new state, its
/// event and the replaced value. `None`: the step does not apply.
pub(crate) fn status_step(
    action: FindingAction,
    status: FindingStatus,
    pinned: bool,
    reason: Option<&str>,
) -> Option<(FindingStatus, bool, FindingEventKind, Value)> {
    use FindingAction as A;
    match action {
        A::Forget if status != FindingStatus::Archived => Some((
            FindingStatus::Archived,
            pinned,
            FindingEventKind::Archived,
            serde_json::json!({
                "status": status.as_str(),
                "forgotten": true,
                "reason": reason.unwrap_or_default(),
            }),
        )),
        A::Resolve if status == FindingStatus::Open => Some((
            FindingStatus::Resolved,
            pinned,
            FindingEventKind::Resolved,
            serde_json::json!({ "status": status.as_str() }),
        )),
        A::Archive if status != FindingStatus::Archived => Some((
            FindingStatus::Archived,
            pinned,
            FindingEventKind::Archived,
            serde_json::json!({ "status": status.as_str() }),
        )),
        A::Pin if !pinned => Some((
            status,
            true,
            FindingEventKind::Pinned,
            serde_json::json!({ "pinned": false }),
        )),
        A::Unpin if pinned => Some((
            status,
            false,
            FindingEventKind::Unpinned,
            serde_json::json!({ "pinned": true }),
        )),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fold_key_normalises_the_first_path() {
        let p = |s: &[&str]| s.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let fold_key = |paths: &[String], symbol| fold_key(FindingKind::Fact, paths, symbol);
        assert_eq!(
            fold_key(&p(&["./src\\store/mod.rs", "b"]), Some(" open_store ")),
            Some("src/store/mod.rs#open_store".into())
        );
        assert_eq!(fold_key(&p(&["/a.rs"]), Some("x")), Some("a.rs#x".into()));
        assert_eq!(fold_key(&p(&["a.rs"]), None), None);
        assert_eq!(fold_key(&p(&["a.rs"]), Some(" ")), None);
        assert_eq!(fold_key(&[], Some("x")), None);
        assert_eq!(fold_key(&p(&["./"]), Some("x")), None);
        assert_ne!(
            fold_key(&p(&["a#b"]), Some("c")),
            fold_key(&p(&["a"]), Some("b#c"))
        );
        let doc = |paths: &[String]| super::fold_key(FindingKind::Doc, paths, Some("x"));
        assert_eq!(
            doc(&p(&["./.planning/ROADMAP.md"])),
            Some(".planning/ROADMAP.md".into())
        );
        assert_eq!(doc(&p(&["a#b"])), Some("a%23b".into()));
        assert_eq!(doc(&[]), None);
    }

    #[test]
    fn embeddings_round_trip_and_check_their_dimension() {
        let v = [0.5f32, -1.25, 3.0];
        let back = embedding_of(Some(embedding_bytes(&v)), Some("m".into()), Some(3)).unwrap();
        assert_eq!(back.unwrap().vector, v);
        assert!(embedding_of(Some(embedding_bytes(&v)), Some("m".into()), Some(2)).is_err());
        assert_eq!(embedding_of(None, None, None).unwrap(), None);
    }
}
