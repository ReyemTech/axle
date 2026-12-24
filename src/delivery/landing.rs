//! Where a merged PR's commits went, read along its stack: into the repository's default
//! branch (directly, or through stack parents that merged there), into the branch of a parent
//! that has not merged yet, into a chain that a PR closed unmerged cut off, or into an
//! unrelated branch.
//!
//! A PR's stack parent is a PR of the same repository whose head branch is the PR's base
//! (another task's PR, which the engine records as `stacked_on`, or an earlier PR of the same
//! task). `landing` is pure over a set of known rows; the service loads that set.

use std::collections::HashSet;

use crate::domain::{PrState, TaskPr};

/// The longest parent chain followed.
pub const MAX_DEPTH: usize = 16;

/// Where a PR's commits went (see the module doc).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Landing {
    /// Open or closed: nothing landed.
    NotMerged,
    /// In the default branch: `by` is the PR whose merge reached it (the PR itself, or the
    /// root of its stack), with that merge's commit and time (when the work landed).
    Default {
        by: Option<i64>,
        sha: Option<String>,
        at: Option<time::OffsetDateTime>,
    },
    /// Merged into the branch of `parent`, whose chain waits on the open PR `waiting_on`
    /// (the parent itself, or one of its own parents).
    Follows { parent: i64, waiting_on: i64 },
    /// Merged into a stack whose PR `closed` was closed unmerged: the work never reached the
    /// default branch.
    ParentClosed { parent: i64, closed: i64 },
    /// Merged into this branch, which is neither the default nor a live stack parent's.
    Elsewhere(String),
}

/// The known rows' word for `pr`'s default branch: its own, else any row of its repository.
pub(crate) fn default_of<'a>(pr: &'a TaskPr, known: &'a [TaskPr]) -> Option<&'a str> {
    pr.default_branch.as_deref().or_else(|| {
        known
            .iter()
            .filter(|p| p.repo == pr.repo)
            .find_map(|p| p.default_branch.as_deref())
    })
}

/// `pr`'s stack parent among `known`: a PR of its repository whose head is its base, the
/// recorded `stacked_on` first, then merged before open before closed, then the newest link.
pub fn parent_of<'a>(pr: &TaskPr, known: &'a [TaskPr]) -> Option<&'a TaskPr> {
    let base = pr.base_ref.as_deref()?;
    let rank = |s: PrState| match s {
        PrState::Merged => 2,
        PrState::Open => 1,
        PrState::Closed => 0,
    };
    known
        .iter()
        .filter(|p| {
            p.repo == pr.repo
                && p.url != pr.url
                && p.number.is_some()
                && p.head_ref.as_deref() == Some(base)
        })
        .max_by_key(|p| {
            let recorded = pr
                .stacked_on
                .is_some_and(|(t, n)| t == p.task_id && Some(n) == p.number);
            (recorded, rank(p.state), p.linked_at)
        })
}

/// Where `pr`'s commits went, by its own row and the `known` rows of its stack.
pub fn landing(pr: &TaskPr, known: &[TaskPr]) -> Landing {
    if pr.state != PrState::Merged {
        return Landing::NotMerged;
    }
    let default = default_of(pr, known);
    let mut cur = pr;
    let mut seen: HashSet<&str> = HashSet::from([pr.url.as_str()]);
    let mut first: Option<i64> = None;
    for _ in 0..MAX_DEPTH {
        if default.is_some() && cur.base_ref.as_deref() == default {
            return Landing::Default {
                by: cur.number,
                sha: cur.merge_commit_sha.clone(),
                at: cur.merged_at,
            };
        }
        let Some(parent) = parent_of(cur, known) else {
            break;
        };
        if !seen.insert(parent.url.as_str()) {
            break;
        }
        let number = parent.number.unwrap_or_default();
        let first = *first.get_or_insert(number);
        match parent.state {
            PrState::Open => {
                return Landing::Follows {
                    parent: first,
                    waiting_on: number,
                };
            }
            PrState::Closed => {
                return Landing::ParentClosed {
                    parent: first,
                    closed: number,
                };
            }
            PrState::Merged => {
                // Merged into the parent's branch after the parent merged: those commits
                // stayed on that branch.
                if let (Some(mine), Some(theirs)) = (cur.merged_at, parent.merged_at)
                    && mine > theirs
                {
                    break;
                }
                cur = parent;
            }
        }
    }
    Landing::Elsewhere(
        cur.base_ref
            .clone()
            .unwrap_or_else(|| "another branch".into()),
    )
}
