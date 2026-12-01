//! Whether a release or deploy commit contains a task's merge commit, through the compare
//! API (`GET /compare/{base}...{head}`: `head` contains `base` when the status is `ahead` or
//! `identical`).
//!
//! With a previous release, one compare `{previous}...{target}` settles every task whose
//! merge commit it lists; a task it does not list that merged after the previous release is
//! not contained. A cut-off list (or one from a previous release the target does not descend
//! from), no previous release, or a task merged before the previous release falls back to one
//! compare per task, while the comparer has room; the rest are deferred to the next cycle.

use std::collections::HashSet;
use std::future::Future;

use time::OffsetDateTime;

use super::api::Compare;
use crate::domain::TaskId;

/// The most commits GitHub lists in one compare.
pub const LIST_MAX: usize = 250;

/// Whether a compare's `status` says its head contains its base.
pub fn contains(status: &str) -> bool {
    matches!(status, "ahead" | "identical")
}

/// A task waiting for a stage, with the commit its PR merged as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waiting {
    pub task: TaskId,
    pub merge_sha: String,
    pub merged_at: OffsetDateTime,
    /// When Axle recorded the task's current stage (its merge, for a task at Merged). A
    /// release processed before then was never checked for it.
    pub recorded_at: OffsetDateTime,
}

/// What `contained` decided, each list in the order the tasks were given.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Containment {
    pub contained: Vec<TaskId>,
    pub not_contained: Vec<TaskId>,
    /// Not decided (no room left, or a compare failed): try again next cycle.
    pub deferred: Vec<TaskId>,
    /// Compares sent.
    pub requests: u32,
    /// The range compare `{previous}...{target}` was answered (usable or not). What it
    /// decided is in the lists above; the tasks it left open need compares of their own, so
    /// a retry against the same target passes no `previous` and spends nothing on it again.
    pub range_read: bool,
    /// The range compare said the target descends from the previous release (`ahead` or
    /// `identical`, its list cut off or not): everything the previous one shipped, it ships.
    pub range_descends: bool,
}

/// One compare's answer.
#[derive(Debug, Clone)]
pub enum CompareRead {
    Got(Compare),
    /// GitHub knows no such commit (`404`).
    Missing,
    /// The cycle has no room left; nothing was sent.
    NoRoom,
    /// Sent and failed (the poller has handled the failure).
    Failed,
}

/// Sends compares (the poller, through its request gate and cycle cap).
pub trait Comparer: Send {
    fn compare(&mut self, base: &str, head: &str) -> impl Future<Output = CompareRead> + Send;
}

/// Whether a compare's commit list may be missing commits.
fn cut_off(c: &Compare) -> bool {
    c.total_commits as usize > c.commits.len() || c.commits.len() >= LIST_MAX
}

/// Which of `waiting` the commit `target` contains (see the module comment). `previous` is
/// the previous release's commit and when it was recorded; `target_at`, when known, is when
/// the target was released (a task merged after it cannot be in it).
pub async fn contained<C: Comparer>(
    c: &mut C,
    waiting: &[Waiting],
    previous: Option<(&str, OffsetDateTime)>,
    target: &str,
    target_at: Option<OffsetDateTime>,
) -> Containment {
    let mut out = Containment::default();
    let mut rest = Vec::new();
    for w in waiting {
        if target_at.is_some_and(|t| w.merged_at > t) {
            out.not_contained.push(w.task);
        } else {
            rest.push(w);
        }
    }
    if rest.is_empty() {
        return out;
    }
    let mut each = rest.clone();
    if let Some((prev, prev_at)) = previous {
        match c.compare(prev, target).await {
            CompareRead::NoRoom => {
                out.deferred.extend(rest.iter().map(|w| w.task));
                return out;
            }
            CompareRead::Got(list) => {
                out.requests += 1;
                out.range_read = true;
                out.range_descends = contains(&list.status);
                if contains(&list.status) && !cut_off(&list) {
                    let listed: HashSet<String> = list
                        .commits
                        .iter()
                        .map(|c| c.sha.to_ascii_lowercase())
                        .collect();
                    each.clear();
                    for w in rest {
                        if listed.contains(&w.merge_sha.to_ascii_lowercase()) {
                            out.contained.push(w.task);
                        } else if w.merged_at >= prev_at {
                            out.not_contained.push(w.task);
                        } else {
                            each.push(w);
                        }
                    }
                }
            }
            CompareRead::Missing => {
                out.requests += 1;
                out.range_read = true;
            }
            CompareRead::Failed => out.requests += 1,
        }
    }
    for w in each {
        match c.compare(&w.merge_sha, target).await {
            CompareRead::Got(one) => {
                out.requests += 1;
                if contains(&one.status) {
                    out.contained.push(w.task);
                } else {
                    out.not_contained.push(w.task);
                }
            }
            CompareRead::Missing => {
                out.requests += 1;
                out.not_contained.push(w.task);
            }
            CompareRead::Failed => {
                out.requests += 1;
                out.deferred.push(w.task);
            }
            CompareRead::NoRoom => out.deferred.push(w.task),
        }
    }
    out
}
