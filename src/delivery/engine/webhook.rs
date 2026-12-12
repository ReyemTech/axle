//! What a forge webhook means to the engine, in neutral words: hints of what to observe
//! (call 10). An adapter verifies and parses its forge's deliveries into these; it never
//! touches the store. The engine resolves heads and branches to change requests
//! (`hints::enqueue_hints`).

use super::model::ForgeRepo;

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
}

/// Why a delivery could not be read. Never carries body text.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WebhookError {
    #[error("the delivery names no event")]
    MissingEvent,
    #[error("the delivery's body does not parse: {0}")]
    Parse(String),
}
