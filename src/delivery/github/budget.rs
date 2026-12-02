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

/// One piece of work the poller wants to do (one request, or two for `Ci`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkItem {
    pub repo: RepoRef,
    /// The task the request is for (`None`: the repo's PR list).
    pub task: Option<TaskId>,
    /// The task's PR the request is for (`None`: not about one PR).
    pub pr: Option<i64>,
    pub kind: WorkKind,
    /// How long this has waited: the task's newest stage time, or the last time the repo's
    /// list was read.
    pub waiting_since: OffsetDateTime,
    /// When the poller last did this work (`None`: not since the server started).
    pub serviced: Option<OffsetDateTime>,
    /// How urgent the PR's work is (see `PRIORITY_MOVED`); lower goes first.
    pub priority: u8,
}

/// Priority of work for an open PR whose head moved since its CI was read.
pub const PRIORITY_MOVED: u8 = 0;
/// Priority of work for a PR that was reviewed but is not clean (changes requested, open
/// findings, CI failing, conflicting).
pub const PRIORITY_UNCLEAN: u8 = 1;
/// Priority of everything else.
pub const PRIORITY_REST: u8 = 2;

impl WorkItem {
    /// The order work is done in: never done first, by priority, then by how long it has
    /// waited; then by how long ago it was last done (priority breaking ties, so work done
    /// in the same cycle goes again in priority order, and no priority starves another).
    /// So work a cycle had no room for goes ahead of work the cycle did, whichever phase it
    /// belongs to.
    pub fn rank(&self) -> (bool, u8, OffsetDateTime, u8) {
        match self.serviced {
            None => (false, self.priority, self.waiting_since, 0),
            Some(at) => (true, 0, at, self.priority),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum WorkKind {
    /// `GET /pulls?state=all&sort=updated&direction=desc&per_page=50`.
    PullList,
    /// `GET /pulls/{n}` (state, merge, mergeable).
    Pull(i64),
    /// `GET /commits/{sha}/check-runs` and `GET /commits/{sha}/status`: CI needs both, so
    /// they are planned together.
    Ci(String),
    /// `GET /pulls/{n}/reviews` (and its further pages, budget permitting).
    Reviews(i64),
    /// `GET /pulls/{n}/comments`.
    ReviewComments(i64),
    /// `GET /issues/{n}/comments` (the PR's conversation, for its review rounds; every page,
    /// budget permitting).
    Conversation(i64),
    /// `GET /pulls/comments/{id}`: one stored open finding, read again to see whether it is
    /// outdated or gone (the review comment list is read only back to the posted cursor).
    Finding(i64),
    /// `GET /pulls/{n}/files` (its further pages budget permitting, up to `MAX_PR_FILES`
    /// files): the PR's changed files, read when its head moved, as `pr` reservations.
    Files(i64),
    /// `POST /graphql`: the PR's review state (reviews and their commits, the conversation,
    /// review threads and whether each is resolved), read for `delivery.auto_complete` only
    /// for a task that could move: claimed with green CI, or delivering with new review
    /// activity.
    Verdict(i64),
    /// `GET /releases?per_page=20` for the repo's projects with merged tasks waiting for
    /// Released (and, within what the cycle has left, the tags' commits and compares).
    Releases,
    /// `GET /tags?per_page=50`, as `Releases` for projects whose release source is tags.
    Tags,
    /// `GET /deployments?per_page=30` for the repo's projects with merged tasks waiting for
    /// Deployed (and, within what the cycle has left, statuses and compares).
    Deployments,
}

impl WorkKind {
    /// The requests the work makes.
    pub fn cost(&self) -> u32 {
        match self {
            WorkKind::Ci(_) => super::MIN_REQUESTS_PER_CYCLE,
            // The list and at least one read after it (a tag's commit, a status, a
            // compare): planned with less, a release behind other work would read its
            // list every cycle and never get further.
            WorkKind::Releases | WorkKind::Tags | WorkKind::Deployments => {
                super::MIN_REQUESTS_PER_CYCLE
            }
            _ => 1,
        }
    }
}

/// How long a merge-queue lookup is kept: one default poll interval, so the answer is
/// read at most once a cycle per repo and branch.
pub const MERGE_QUEUE_TTL: Duration = Duration::seconds(super::DEFAULT_POLL_SECS as i64);

/// Which base branches have a merge queue, as last read, for **Merge PR**.
///
/// Cost: one lookup is one GraphQL `POST` costing 1 point of GraphQL's own hourly budget
/// (separate from REST's, and not counted in the poller's per-cycle cap, like the merge
/// itself). It is made only for a PR whose mergeable state is `blocked` (the task page and
/// the merge) or that GitHub refused with `405`, and at most once per repo and branch per
/// `MERGE_QUEUE_TTL`. Enqueueing is one more `POST` (a mutation, also 1 point), only when
/// the human presses **Merge PR**.
#[derive(Debug, Default)]
pub struct QueueCache {
    entries: BTreeMap<String, (bool, OffsetDateTime)>,
}

impl QueueCache {
    /// The kept answer for `key` (`owner/name:branch`), if it was read within the TTL.
    pub fn get(&self, key: &str, now: OffsetDateTime) -> Option<bool> {
        self.entries
            .get(key)
            .filter(|(_, at)| now - *at < MERGE_QUEUE_TTL && now >= *at)
            .map(|(queued, _)| *queued)
    }

    pub fn put(&mut self, key: String, queued: bool, now: OffsetDateTime) {
        self.entries
            .retain(|_, (_, at)| now - *at < MERGE_QUEUE_TTL);
        self.entries.insert(key, (queued, now));
    }
}

/// The items one cycle does, costing at most `cap` requests, and how many roll over. Within
/// a repo, the item that waited longest goes first (see `WorkItem::rank`); across repos, one
/// at a time in turn, the repo with the longest-waiting item first. An item that does not
/// fit in what is left rolls over and the next one is tried.
pub fn plan(items: Vec<WorkItem>, cap: u32) -> (Vec<WorkItem>, u32) {
    let total = items.len();
    let mut by_repo: BTreeMap<String, Vec<WorkItem>> = BTreeMap::new();
    for item in items {
        by_repo.entry(item.repo.to_string()).or_default().push(item);
    }
    let mut queues: Vec<std::collections::VecDeque<WorkItem>> = by_repo
        .into_values()
        .map(|mut v| {
            v.sort_by_key(WorkItem::rank);
            v.into()
        })
        .collect();
    queues.sort_by_key(|q| q.front().map(WorkItem::rank));
    let mut taken = Vec::new();
    let mut left = cap;
    while queues.iter().any(|q| !q.is_empty()) {
        for q in queues.iter_mut() {
            if let Some(item) = q.pop_front()
                && item.kind.cost() <= left
            {
                left -= item.kind.cost();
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
    fn queue_lookups_kept_for_a_cycle() {
        let t = datetime!(2026-11-28 10:00 UTC);
        let mut c = QueueCache::default();
        assert_eq!(c.get("acme/web:main", t), None);
        c.put("acme/web:main".into(), true, t);
        assert_eq!(
            c.get("acme/web:main", t + Duration::seconds(89)),
            Some(true)
        );
        assert_eq!(c.get("acme/web:main", t + MERGE_QUEUE_TTL), None);
        assert_eq!(c.get("acme/web:dev", t), None);
        c.put("acme/web:dev".into(), false, t + MERGE_QUEUE_TTL);
        assert_eq!(c.get("acme/web:dev", t + MERGE_QUEUE_TTL), Some(false));
        assert_eq!(c.entries.len(), 1, "expired answers are dropped");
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
            pr: Some(n),
            kind: WorkKind::Pull(n),
            waiting_since: at,
            serviced: None,
            priority: PRIORITY_REST,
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

    #[test]
    fn plan_puts_deferred_work_first_and_counts_cost() {
        let a = RepoRef::parse("acme/a").unwrap();
        let t1 = datetime!(2026-11-28 10:01 UTC);
        let t9 = datetime!(2026-11-28 10:09 UTC);
        let item = |kind, at, serviced| WorkItem {
            repo: a.clone(),
            task: None,
            pr: None,
            kind,
            waiting_since: at,
            serviced,
            priority: PRIORITY_REST,
        };
        // Done last cycle (t9) goes after work that has waited since later (never done).
        let (taken, deferred) = plan(
            vec![
                item(WorkKind::Pull(1), t1, Some(t9)),
                item(WorkKind::Ci("aa1".into()), t9, None),
                item(WorkKind::Reviews(1), t9, None),
            ],
            2,
        );
        assert_eq!(
            taken.iter().map(|i| i.kind.clone()).collect::<Vec<_>>(),
            [WorkKind::Ci("aa1".into())],
            "CI costs both requests"
        );
        assert_eq!(deferred, 2);
        // A two-request item that does not fit rolls over; a smaller one behind it runs.
        let (taken, _) = plan(
            vec![
                item(WorkKind::Ci("aa1".into()), t1, None),
                item(WorkKind::Reviews(1), t9, None),
            ],
            1,
        );
        assert_eq!(
            taken.iter().map(|i| i.kind.clone()).collect::<Vec<_>>(),
            [WorkKind::Reviews(1)]
        );
    }

    #[test]
    fn plan_takes_moved_heads_then_unclean_prs_first() {
        let a = RepoRef::parse("acme/a").unwrap();
        let t1 = datetime!(2026-11-28 10:01 UTC);
        let t9 = datetime!(2026-11-28 10:09 UTC);
        let item = |n, priority, serviced| WorkItem {
            repo: a.clone(),
            task: None,
            pr: Some(n),
            kind: WorkKind::Reviews(n),
            waiting_since: t1,
            serviced,
            priority,
        };
        // Never done: by priority, whatever has waited longest.
        let (taken, _) = plan(
            vec![
                item(1, PRIORITY_REST, None),
                item(2, PRIORITY_UNCLEAN, None),
                item(3, PRIORITY_MOVED, None),
            ],
            2,
        );
        assert_eq!(
            taken.iter().map(|i| i.pr).collect::<Vec<_>>(),
            [Some(3), Some(2)]
        );
        // Done in the same cycle: priority breaks the tie; older work still goes first.
        let (taken, _) = plan(
            vec![
                item(1, PRIORITY_REST, Some(t9)),
                item(2, PRIORITY_MOVED, Some(t9)),
                item(3, PRIORITY_REST, Some(t1)),
            ],
            2,
        );
        assert_eq!(
            taken.iter().map(|i| i.pr).collect::<Vec<_>>(),
            [Some(3), Some(2)]
        );
    }
}
