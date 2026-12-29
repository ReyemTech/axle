//! What a forge webhook means to the engine, in neutral words: hints of what to observe
//! (call 10). An adapter verifies and parses its forge's deliveries into these; it never
//! touches the store. The engine resolves heads and branches to change requests
//! (`hints::enqueue_hints`). A payload that states a change request's fields outright also
//! yields `PrFact`s, which patch the stored snapshot without a read (`patch`).

use time::OffsetDateTime;

use super::model::{Access, Check, CrState, ForgeRepo, Person, Verdict};

/// Something to observe again.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum WebhookHint {
    /// Change request `n`.
    Pr(i64),
    /// GitHub issue `n`; the source service must re-read it before acting.
    Issue(i64),
    /// A GitHub Projects v2 item edit. These are stable identities only; the source
    /// service re-reads the item and its current content before acting.
    ProjectItem {
        organization: String,
        project_node_id: String,
        item_node_id: String,
        issue_number: i64,
    },
    /// Every change request whose head is this commit.
    Head(String),
    /// Every open change request from or into this branch.
    Branch(String),
    /// The repository's release side (releases, tags, deployments).
    Releases,
    /// Every open change request the stored snapshots show in the merge queue of this base
    /// branch: a merge group was formed or destroyed, so their entries moved or one left.
    Queue(String),
    /// A check suite or run on this default branch finished: `work.triggers`' `ci_failed`
    /// rules re-read the branch's current head (`delivery::github::event_rules`).
    DefaultBranchChecks(String),
    /// A Dependabot or code scanning alert changed; the rule re-reads its current state.
    Alert { kind: String, number: i64 },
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
    /// `patch::apply_fact` (empty for events the engine does not patch from).
    pub facts: Vec<Fact>,
    /// The repository's default branch, when the payload names it (a push's does).
    pub default_branch: Option<String>,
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

/// What one payload states, for `patch::apply_fact`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fact {
    /// A `pull_request` payload's fields.
    Pr(PrFact),
    /// A check at a head (`check_run`, `status`, `check_suite`).
    Check(CheckFact),
    /// One review of a change request (`pull_request_review`).
    Review(ReviewFact),
    /// A merge group formed or destroyed for a change request (`merge_group`).
    Group(GroupFact),
    /// A verified push event, kept outside PR snapshot patching.
    Push(PushFact),
}

impl Fact {
    /// The change request it names (`None`: a check that names none; its head finds them).
    pub fn number(&self) -> Option<i64> {
        match self {
            Self::Pr(f) => Some(f.number),
            Self::Review(f) => Some(f.number),
            Self::Group(f) => Some(f.number),
            Self::Check(_) | Self::Push(_) => None,
        }
    }
}

/// A push's branch and new head, plus the authenticated forge sender when present.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushFact {
    pub branch: String,
    pub after: String,
    pub sender_login: Option<String>,
    pub sender_kind: Option<String>,
}

/// A check's state at commit `head_sha`, as a payload states it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckFact {
    pub head_sha: String,
    /// The change requests the forge listed for it (empty: none listed, such as a commit
    /// status or a fork's check; the stored change requests at `head_sha` are patched).
    pub numbers: Vec<i64>,
    /// The check, keyed by name and source (`required` is not in a payload: a stored item
    /// keeps its own). `None`: the payload names no single check (a `check_suite`), so only
    /// the checks are marked stale.
    pub check: Option<Check>,
}

/// A review as a `pull_request_review` payload states it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewFact {
    pub number: i64,
    /// The review's node id, the snapshot's `Review::id`.
    pub id: String,
    pub reviewer: Person,
    pub access: Access,
    pub verdict: Verdict,
    pub head_sha: Option<String>,
    pub submitted_at: Option<OffsetDateTime>,
}

/// A merge group's change for the change request its head branch was built for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupFact {
    pub number: i64,
    pub change: GroupChange,
    /// The merge group's head commit, its identity (`None`: the payload names none).
    pub head_sha: Option<String>,
}

/// What happened to a merge group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupChange {
    /// Formed: its checks run (`checks_requested`).
    ChecksRequested,
    /// Destroyed because it merged.
    Merged,
    /// Destroyed because a change request left the queue (`dequeued`).
    Dequeued,
    /// Destroyed for another reason (`invalidated`, or none given): its members are queued
    /// again in a new group.
    Invalidated,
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
