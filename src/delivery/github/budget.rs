//! The poller's arithmetic, kept pure: the per-cycle cap, backoff, and which work fits in a
//! cycle.

use std::collections::BTreeMap;

use time::{Duration, OffsetDateTime};

use crate::delivery::links::RepoRef;
use crate::domain::TaskId;

/// The most requests one cycle may make: a tenth of GitHub's last reported remaining budget,
/// never above `ceiling`; the ceiling itself before GitHub has reported anything.
pub fn cycle_cap(remaining: Option<u32>, ceiling: u32) -> u32 {
    match remaining {
        Some(r) => (r / 10).min(ceiling),
        None => ceiling,
    }
}

/// The backoff after transient failures (secondary rate limits, `5xx`, unreachable): 1, 2,
/// 4, 8, then 15 minutes for every further failure. A success resets it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Backoff {
    step: u32,
    until: Option<OffsetDateTime>,
}

const STEPS_MINUTES: [i64; 5] = [1, 2, 4, 8, 15];

impl Backoff {
    /// Records a transient failure at `now`; returns when to try again.
    pub fn on_transient(&mut self, now: OffsetDateTime) -> OffsetDateTime {
        let minutes = STEPS_MINUTES[(self.step as usize).min(STEPS_MINUTES.len() - 1)];
        self.step = self.step.saturating_add(1);
        let until = now + Duration::minutes(minutes);
        self.until = Some(until);
        until
    }

    /// Pauses until `until` (a rate-limit reset, a `retry-after`, a 15-minute retry), without
    /// changing the transient step.
    pub fn on_until(&mut self, until: OffsetDateTime) {
        self.until = Some(self.until.map_or(until, |u| u.max(until)));
    }

    pub fn on_success(&mut self) {
        self.step = 0;
        self.until = None;
    }

    /// Whether a request may be made at `now`.
    pub fn ready(&self, now: OffsetDateTime) -> bool {
        self.until.is_none_or(|u| now >= u)
    }

    pub fn until(&self) -> Option<OffsetDateTime> {
        self.until
    }
}

/// One request the poller wants to make.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkItem {
    pub repo: RepoRef,
    /// The task the request is for (`None`: the repo's PR list).
    pub task: Option<TaskId>,
    pub kind: WorkKind,
    /// How long this has waited: the task's newest stage time, or the last time the repo's
    /// list was read.
    pub waiting_since: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum WorkKind {
    /// `GET /pulls?state=all&sort=updated&direction=desc&per_page=50`.
    PullList,
    /// `GET /pulls/{n}` (state, merge, mergeable).
    Pull(i64),
    /// `GET /commits/{sha}/check-runs`.
    Checks(String),
    /// `GET /commits/{sha}/status`.
    Status(String),
    /// `GET /pulls/{n}/reviews`.
    Reviews(i64),
    /// `GET /pulls/{n}/comments`.
    ReviewComments(i64),
}

/// The items one cycle makes, at most `cap`, and how many roll over. Within a repo, the
/// oldest waiting go first; across repos, one at a time in turn, the repo with the oldest
/// item first.
pub fn plan(items: Vec<WorkItem>, cap: u32) -> (Vec<WorkItem>, u32) {
    let total = items.len();
    let mut by_repo: BTreeMap<String, Vec<WorkItem>> = BTreeMap::new();
    for item in items {
        by_repo.entry(item.repo.to_string()).or_default().push(item);
    }
    let mut queues: Vec<std::collections::VecDeque<WorkItem>> = by_repo
        .into_values()
        .map(|mut v| {
            v.sort_by_key(|i| i.waiting_since);
            v.into()
        })
        .collect();
    queues.sort_by_key(|q| q.front().map(|i| i.waiting_since));
    let mut taken = Vec::new();
    while (taken.len() as u32) < cap && queues.iter().any(|q| !q.is_empty()) {
        for q in queues.iter_mut() {
            if (taken.len() as u32) >= cap {
                break;
            }
            if let Some(item) = q.pop_front() {
                taken.push(item);
            }
        }
    }
    let deferred = (total - taken.len()) as u32;
    (taken, deferred)
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    #[test]
    fn cap_tenth_of_remaining() {
        assert_eq!(cycle_cap(Some(420), 100), 42);
        assert_eq!(cycle_cap(Some(5000), 100), 100);
        assert_eq!(cycle_cap(None, 60), 60);
        assert_eq!(cycle_cap(Some(3), 100), 0);
    }

    #[test]
    fn backoff_sequence() {
        let t = datetime!(2026-11-28 10:00 UTC);
        let mut b = Backoff::default();
        assert!(b.ready(t));
        let waits: Vec<i64> = (0..6)
            .map(|_| (b.on_transient(t) - t).whole_minutes())
            .collect();
        assert_eq!(waits, [1, 2, 4, 8, 15, 15]);
        assert!(!b.ready(t + Duration::minutes(14)));
        assert!(b.ready(t + Duration::minutes(15)));
        b.on_success();
        assert!(b.ready(t));
        assert_eq!((b.on_transient(t) - t).whole_minutes(), 1);
    }

    #[test]
    fn plan_round_robin_oldest_first() {
        let a = RepoRef::parse("acme/a").unwrap();
        let b = RepoRef::parse("acme/b").unwrap();
        let t1 = datetime!(2026-11-28 10:01 UTC);
        let t2 = datetime!(2026-11-28 10:02 UTC);
        let t3 = datetime!(2026-11-28 10:03 UTC);
        let item = |repo: &RepoRef, at, n| WorkItem {
            repo: repo.clone(),
            task: None,
            kind: WorkKind::Pull(n),
            waiting_since: at,
        };
        let (taken, deferred) = plan(vec![item(&a, t3, 3), item(&b, t2, 2), item(&a, t1, 1)], 2);
        assert_eq!(deferred, 1);
        assert_eq!(
            taken.iter().map(|i| i.kind.clone()).collect::<Vec<_>>(),
            [WorkKind::Pull(1), WorkKind::Pull(2)]
        );
        let (all, none) = plan(vec![item(&a, t1, 1)], 10);
        assert_eq!((all.len(), none), (1, 0));
        let (zero, deferred) = plan(vec![item(&a, t1, 1)], 0);
        assert!(zero.is_empty());
        assert_eq!(deferred, 1);
    }
}
