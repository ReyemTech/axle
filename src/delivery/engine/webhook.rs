//! What a forge webhook means to the engine, in neutral words: hints of what to observe
//! (call 10). An adapter verifies and parses its forge's deliveries into these; it never
//! touches the store. The engine resolves heads and branches to change requests
//! (`hints::enqueue_hints`). A payload that states a change request's fields outright also
//! yields `PrFact`s, which patch the stored snapshot without a read (`patch`).

use time::OffsetDateTime;

use super::model::{CrState, ForgeRepo};

/// Something to observe again.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum WebhookHint {
    /// Change request `n`.
    Pr(i64),
    /// Every change request whose head is this commit.
    Head(String),
    /// Every open change request from or into this branch.
    Branch(String),
    /// The repository's release side (releases, tags, deployments).
    Releases,
    /// Every open change request the stored snapshots show in the merge queue of this base
    /// branch: a merge group was formed or destroyed, so their entries moved or one left.
    Queue(String),
}

/// What a delivery asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebhookKind {
    /// Observe these in `repo`.
    Hints {
        repo: ForgeRepo,
        hints: Vec<WebhookHint>,
    },
    /// The forge's installations changed: refresh the installation records.
    Installations,
    /// Nothing for the engine (`ping`, an unknown or uninteresting event).
    Ignored,
}

/// One parsed delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookDelivery {
    /// The forge's event name, as sent.
    pub event: String,
    /// The installation (App) that sent it, when the forge names one.
    pub installation: Option<String>,
    pub kind: WebhookKind,
    /// What the payload states about change requests of the `Hints` repository, for
    /// `patch::apply` (empty for events the engine does not patch from).
    pub facts: Vec<PrFact>,
}

/// A change request's fields as a webhook payload states them, as of the forge's
/// `updated_at`: the order a patch is checked against (`patch::apply`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrFact {
    pub number: i64,
    pub updated_at: OffsetDateTime,
    pub state: CrState,
    /// Set only for a merged change request.
    pub merged_at: Option<OffsetDateTime>,
    /// Set only for a merged change request (an open one's is the forge's test merge).
    pub merge_commit_sha: Option<String>,
    pub draft: bool,
    pub head_sha: String,
    pub source_branch: String,
    pub target_branch: String,
    pub base_sha: String,
    /// A merge-queue move the event itself is (`None`: the event is not one).
    pub queue: Option<QueueMove>,
}

/// A change request entering or leaving its target branch's merge queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueMove {
    Entered,
    /// It left; the forge's removal (its id and reason) is not in the payload.
    Left,
}

/// Why a delivery could not be read. Never carries body text.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WebhookError {
    #[error("the delivery names no event")]
    MissingEvent,
    #[error("the delivery's body does not parse: {0}")]
    Parse(String),
}
