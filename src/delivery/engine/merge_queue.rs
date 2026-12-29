//! Merge-queue facts: where a change request stands in its target branch's merge queue, and
//! its latest removal from it, as the observer read them. Neutral words; the GitHub adapter
//! maps `mergeQueueEntry` and the PR's merge-queue timeline events onto them.
//!
//! Two facts come out of a snapshot (`PrSnapshot::queued`, `PrSnapshot::dequeued`):
//! - **queued**: the open PR has a queue entry now (its state and position);
//! - **dequeued**: the open PR has no entry, and its latest queue event is a removal (the
//!   forge's reason and the head it was removed at). Re-enqueueing makes the latest event an
//!   addition, so a later removal is a new dequeue with its own id.
//!
//! Both are read from the forge on every observation, never carried from an earlier
//! snapshot, so a dequeue between two reads is still seen and a position is never stale.

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use super::model::{CrState, PrSnapshot};

/// An entry's state in the queue, GitHub's `MergeQueueEntryState` in neutral words.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueState {
    /// Waiting its turn.
    Queued,
    /// Its merge group's checks are running.
    AwaitingChecks,
    /// The checks passed; it merges next.
    Mergeable,
    /// It cannot merge (a conflict or failed checks); the forge removes it shortly.
    Unmergeable,
    /// The queue is locked (a jump or a manual hold).
    Locked,
    /// A state word this version does not know.
    Unknown,
}

impl QueueState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::AwaitingChecks => "awaiting_checks",
            Self::Mergeable => "mergeable",
            Self::Unmergeable => "unmergeable",
            Self::Locked => "locked",
            Self::Unknown => "unknown",
        }
    }

    /// Parses `as_str`'s word; anything else is `Unknown`.
    pub fn from_word(w: &str) -> Self {
        match w {
            "queued" => Self::Queued,
            "awaiting_checks" => Self::AwaitingChecks,
            "mergeable" => Self::Mergeable,
            "unmergeable" => Self::Unmergeable,
            "locked" => Self::Locked,
            _ => Self::Unknown,
        }
    }

    /// The state in words, for the UI.
    pub fn label(self) -> &'static str {
        match self {
            Self::Queued => "waiting",
            Self::AwaitingChecks => "awaiting checks",
            Self::Mergeable => "ready to merge",
            Self::Unmergeable => "cannot merge",
            Self::Locked => "locked",
            Self::Unknown => "state unknown",
        }
    }
}

/// The change request's entry in a merge queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueEntry {
    pub state: QueueState,
    /// Its place in the queue, as the forge numbers it (1 is next).
    pub position: i64,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub enqueued_at: Option<OffsetDateTime>,
}

/// A removal from the merge queue (GitHub's `RemovedFromMergeQueueEvent`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueRemoval {
    /// The forge's id of the removal: one dequeue, one id.
    pub id: String,
    #[serde(with = "time::serde::rfc3339")]
    pub at: OffsetDateTime,
    /// The forge's reason, third-party text (`None`: not given).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The PR's head when it was removed: its head now, when no push came after the removal
    /// (`None`: not known).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    /// The merge-group commit the queue tested (GitHub's `beforeCommit`; `None`: not given).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_sha: Option<String>,
    /// Names of failing jobs from the matching merge-group Actions run, when cheaply read.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed_jobs: Vec<String>,
    /// First failed test or panic line from the check run's output summary, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_test: Option<String>,
    /// The merge-group Actions run of the first failing job, when read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_url: Option<String>,
}

/// What the observer read about the change request and the merge queue. `None` on the
/// snapshot: not read (the credential cannot read merge queues, or the forge has none).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeQueueView {
    /// Its entry now (`None`: not in a queue).
    pub entry: Option<QueueEntry>,
    /// Its latest removal, kept only while that removal is its latest queue event (an
    /// addition after it clears it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed: Option<QueueRemoval>,
}

impl PrSnapshot {
    /// The **queued** fact: the open change request's merge-queue entry.
    pub fn queued(&self) -> Option<&QueueEntry> {
        if self.change.state != CrState::Open {
            return None;
        }
        self.merge_queue.as_ref()?.entry.as_ref()
    }

    /// The **dequeued** fact: the open change request is out of the queue and its latest
    /// queue event is this removal.
    pub fn dequeued(&self) -> Option<&QueueRemoval> {
        if self.change.state != CrState::Open {
            return None;
        }
        let view = self.merge_queue.as_ref()?;
        if view.entry.is_some() {
            return None;
        }
        view.removed.as_ref()
    }
}

/// Records a merge group's change from its webhook (`store::velocity`): one row per group
/// head and kind; a group without a head is not recorded.
pub async fn record_group(
    store: &dyn crate::store::Store,
    repo: &str,
    fact: &super::webhook::GroupFact,
    at: OffsetDateTime,
) -> crate::store::StoreResult<()> {
    use super::webhook::GroupChange as G;
    use crate::store::{MergeQueueEventKind as K, MergeQueueEventWrite, queue_group_key};
    let Some(head) = fact.head_sha.as_deref() else {
        return Ok(());
    };
    let kind = match fact.change {
        G::ChecksRequested => K::Formed,
        G::Merged => K::Merged,
        G::Dequeued => K::Dequeued,
        G::Invalidated => K::Invalidated,
    };
    let repo = super::project::row_repo(repo);
    let key = queue_group_key(&repo, head, kind);
    store
        .record_merge_queue_event(&MergeQueueEventWrite {
            repo: &repo,
            number: fact.number,
            kind,
            reason: None,
            head: Some(head),
            at,
            dedupe_key: &key,
        })
        .await
        .map(|_| ())
}

/// Records `snap`'s removal from the queue (`PrSnapshot::dequeued`) unless `old` (the
/// snapshot it replaces) already showed it: keyed by the group it names, so the group
/// webhook's `dequeued` gets the read's reason, else by the removal's id.
pub async fn record_removal(
    store: &dyn crate::store::Store,
    snap: &PrSnapshot,
    old: Option<&PrSnapshot>,
) -> crate::store::StoreResult<()> {
    use crate::store::{
        MergeQueueEventKind as K, MergeQueueEventWrite, queue_group_key, queue_removal_key,
    };
    let Some(r) = snap.dequeued() else {
        return Ok(());
    };
    if old
        .and_then(PrSnapshot::dequeued)
        .is_some_and(|o| o.id == r.id)
    {
        return Ok(());
    }
    let repo = super::project::row_repo(&snap.repo.path);
    let key = match &r.group_sha {
        Some(g) => queue_group_key(&repo, g, K::Dequeued),
        None => queue_removal_key(&repo, snap.change.number, &r.id),
    };
    store
        .record_merge_queue_event(&MergeQueueEventWrite {
            repo: &repo,
            number: snap.change.number,
            kind: K::Dequeued,
            reason: r.reason.as_deref(),
            head: r.group_sha.as_deref(),
            at: r.at,
            dedupe_key: &key,
        })
        .await
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use time::macros::datetime;

    use super::*;
    use crate::delivery::engine::review::tests::snapshot;

    fn entry() -> QueueEntry {
        QueueEntry {
            state: QueueState::AwaitingChecks,
            position: 2,
            enqueued_at: Some(datetime!(2026-12-09 10:00 UTC)),
        }
    }

    fn removal() -> QueueRemoval {
        QueueRemoval {
            id: "RFMQE_1".into(),
            at: datetime!(2026-12-09 11:00 UTC),
            reason: Some("CI_FAILURE".into()),
            head_sha: Some("aaaaaaaa1".into()),
            failed_jobs: vec![],
            failed_test: None,
            group_sha: None,
            run_url: None,
        }
    }

    #[test]
    fn queued_and_dequeued_facts() {
        let mut s = snapshot("aaaaaaaa1");
        assert_eq!((s.queued(), s.dequeued()), (None, None), "not read");
        s.merge_queue = Some(MergeQueueView {
            entry: Some(entry()),
            removed: None,
        });
        assert_eq!(s.queued(), Some(&entry()));
        assert_eq!(s.dequeued(), None);
        // In the queue again after an older removal: queued, not dequeued.
        s.merge_queue.as_mut().unwrap().removed = Some(removal());
        assert_eq!(s.dequeued(), None);
        s.merge_queue.as_mut().unwrap().entry = None;
        assert_eq!(s.queued(), None);
        assert_eq!(s.dequeued(), Some(&removal()));
        // A merged or closed PR is neither.
        for state in [CrState::Merged, CrState::Closed] {
            let mut done = s.clone();
            done.change.state = state;
            assert_eq!((done.queued(), done.dequeued()), (None, None));
        }
    }

    #[test]
    fn view_round_trips_and_old_snapshots_decode() {
        let mut s = snapshot("aaaaaaaa1");
        s.merge_queue = Some(MergeQueueView {
            entry: Some(entry()),
            removed: Some(removal()),
        });
        let back: PrSnapshot = serde_json::from_value(s.to_json()).unwrap();
        assert_eq!(back, s);
        let mut json = s.to_json();
        json.as_object_mut().unwrap().remove("merge_queue");
        let old: PrSnapshot = serde_json::from_value(json).unwrap();
        assert_eq!(old.merge_queue, None);
        assert!(
            !snapshot("a")
                .to_json()
                .as_object()
                .unwrap()
                .contains_key("merge_queue"),
            "an unread view is not written"
        );
    }

    #[test]
    fn state_words_round_trip() {
        for s in [
            QueueState::Queued,
            QueueState::AwaitingChecks,
            QueueState::Mergeable,
            QueueState::Unmergeable,
            QueueState::Locked,
            QueueState::Unknown,
        ] {
            assert_eq!(QueueState::from_word(s.as_str()), s);
            assert_eq!(serde_json::to_value(s).unwrap(), s.as_str());
        }
        assert_eq!(QueueState::from_word("nope"), QueueState::Unknown);
    }
}
