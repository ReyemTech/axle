//! Source update polls and their decisions (`service::sources::updates`).
use time::OffsetDateTime;
use uuid::Uuid;

use super::PendingChangeWrite;

/// Moves a source's served commit (and, when set, its policy), only while it still serves
/// `expect`: a decision or poll that raced another one writes nothing.
#[derive(Debug, Clone)]
pub struct SourceMove {
    pub source_id: Uuid,
    pub expect: String,
    pub revision: String,
    pub policy: Option<String>,
    /// Only while the source still follows this `(ref, path)`: an update card's move, so a card
    /// written for a ref the source no longer follows cannot move it. `None`: no such guard.
    pub follows: Option<(String, String)>,
}

/// One poll of a source, written in one transaction by `Store::record_source_poll`.
#[derive(Debug, Clone)]
pub struct SourcePollWrite {
    pub source_id: Uuid,
    /// The commit the source served when the poll read it: nothing is written unless it still
    /// serves it, so a decision or another poll meanwhile wins.
    pub expect_rev: String,
    /// The policy the source had when the poll read it: a pin (or any policy change) since
    /// then also makes the poll write nothing.
    pub expect_policy: String,
    /// The newest commit the poll saw on the source's ref; `None` keeps the stored one.
    pub seen_commit: Option<String>,
    pub apply: Option<SourceMove>,
    /// Opened after every open change of the same kind and subject is marked superseded, so a
    /// source has one open card of each kind.
    pub change: Option<PendingChangeWrite>,
    pub now: OffsetDateTime,
}
