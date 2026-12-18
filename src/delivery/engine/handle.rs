//! What the rest of the server may ask of the delivery engine; cheap to clone. **Recheck
//! now**, UI merges and webhooks nudge or wake it; the task page reads the fallback match's
//! candidates from it.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use time::OffsetDateTime;

use crate::delivery::links::RepoRef;
use crate::domain::TaskId;
use crate::service::delivery::github::CandidatePr;

/// The tasks several PRs mention, with those PRs.
pub type Candidates = Vec<(TaskId, Vec<CandidatePr>)>;

#[derive(Default)]
struct Inner {
    running: AtomicBool,
    nudged: Mutex<HashSet<String>>,
    wake: tokio::sync::Notify,
    /// Per repo: the tasks several PRs mention, with those PRs (from the last recent read).
    candidates: Mutex<HashMap<String, Candidates>>,
    /// The read token's expiry this engine last stored (`github_health.token_expires_at`;
    /// outer `None`: nothing stored yet by this process).
    token_expires: Mutex<Option<Option<(OffsetDateTime, String)>>>,
}

#[derive(Clone, Default)]
pub struct EngineHandle(Arc<Inner>);

impl EngineHandle {
    pub fn new() -> Self {
        Self::default()
    }

    /// The engine loop runs (set by `Engine::run`'s caller); a webhook queues work only then.
    pub fn set_running(&self, on: bool) {
        self.0.running.store(on, Ordering::Relaxed);
    }

    pub fn running(&self) -> bool {
        self.0.running.load(Ordering::Relaxed)
    }

    /// Observes `repo` at once, ahead of the next reconcile.
    pub fn nudge(&self, repo: RepoRef) {
        self.0
            .nudged
            .lock()
            .expect("nudge lock")
            .insert(repo.to_string());
        self.0.wake.notify_one();
    }

    /// Wakes the loop for work already queued in the store (a webhook's).
    pub fn wake(&self) {
        self.0.wake.notify_one();
    }

    /// The repos nudged since the last call.
    pub fn take_nudges(&self) -> Vec<RepoRef> {
        let mut out: Vec<RepoRef> = std::mem::take(&mut *self.0.nudged.lock().expect("nudge lock"))
            .iter()
            .filter_map(|r| RepoRef::parse(r))
            .collect();
        out.sort_by_key(ToString::to_string);
        out
    }

    /// Resolves at the next nudge or wake (or one that came since the last wait).
    pub async fn nudged(&self) {
        self.0.wake.notified().await;
    }

    /// Replaces `repo`'s candidates (`found`: from the latest read of its recent PRs).
    pub fn set_candidates(&self, repo: &RepoRef, found: Candidates) {
        self.0
            .candidates
            .lock()
            .expect("candidates lock")
            .insert(repo.to_string(), found);
    }

    /// Task ids that had ambiguous matches in the previous read of `repo`.
    pub fn candidate_task_ids(&self, repo: &RepoRef) -> Vec<TaskId> {
        self.0
            .candidates
            .lock()
            .expect("candidates lock")
            .get(&repo.to_string())
            .map(|found| found.iter().map(|(task, _)| *task).collect())
            .unwrap_or_default()
    }

    /// The PRs that mention `task`'s short id when more than one does (in memory; empty
    /// after a restart until the repo's recent PRs are read again).
    pub fn candidates(&self, task: TaskId) -> Vec<CandidatePr> {
        self.0
            .candidates
            .lock()
            .expect("candidates lock")
            .values()
            .flatten()
            .find(|(t, _)| *t == task)
            .map(|(_, c)| c.clone())
            .unwrap_or_default()
    }

    /// Records the read token's expiry (and its credential) this engine just stored.
    pub fn set_token_expires(&self, at: Option<(OffsetDateTime, String)>) {
        *self.0.token_expires.lock().expect("expiry lock") = Some(at);
    }

    /// The read token's expiry this engine last stored (`None`: none stored yet, so the
    /// next one GitHub reports is written even when it says the token does not expire).
    pub fn token_expires(&self) -> Option<Option<(OffsetDateTime, String)>> {
        self.0.token_expires.lock().expect("expiry lock").clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nudges_are_taken_once() {
        let h = EngineHandle::new();
        h.nudge(RepoRef::parse("acme/web").unwrap());
        h.nudge(RepoRef::parse("acme/web").unwrap());
        h.nudge(RepoRef::parse("acme/api").unwrap());
        let got: Vec<String> = h.take_nudges().iter().map(ToString::to_string).collect();
        assert_eq!(got, vec!["acme/api", "acme/web"]);
        assert!(h.take_nudges().is_empty());
    }

    #[test]
    fn candidates_by_task() {
        let h = EngineHandle::new();
        let t = TaskId::new();
        let c = CandidatePr {
            number: 3,
            url: "https://github.com/acme/web/pull/3".into(),
            title: "x".into(),
        };
        h.set_candidates(
            &RepoRef::parse("acme/web").unwrap(),
            vec![(t, vec![c.clone()])],
        );
        assert_eq!(h.candidates(t), vec![c]);
        assert!(h.candidates(TaskId::new()).is_empty());
        h.set_candidates(&RepoRef::parse("acme/web").unwrap(), Vec::new());
        assert!(h.candidates(t).is_empty());
    }

    #[test]
    fn token_expiry_is_cleared_when_none_is_reported() {
        let h = EngineHandle::new();
        let at = time::macros::datetime!(2027-01-01 0:00 UTC);
        assert_eq!(h.token_expires(), None);
        h.set_token_expires(Some((at, "App".into())));
        assert_eq!(h.token_expires(), Some(Some((at, "App".into()))));
        h.set_token_expires(None);
        assert_eq!(h.token_expires(), Some(None));
    }
}
