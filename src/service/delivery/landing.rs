//! Where a merged PR's commits went, read along its stack: into the repository's default
//! branch (directly, or through stack parents that merged there), into the branch of a parent
//! that has not merged yet, into a chain that a PR closed unmerged cut off, or into an
//! unrelated branch.
//!
//! A PR's stack parent is a PR of the same repository whose head branch is the PR's base
//! (another task's PR, which the engine records as `stacked_on`, or an earlier PR of the same
//! task). `landing` is pure over a set of known rows; `lineage` loads that set from the store.

use std::collections::HashSet;

use crate::domain::{PrState, TaskPr};
use crate::store::{Store, StoreResult};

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
fn default_of<'a>(pr: &'a TaskPr, known: &'a [TaskPr]) -> Option<&'a str> {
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

/// `prs` and the rows of their stack parents, up the chain: what `landing` needs for each
/// merged PR of `prs`. Each chain is followed for at most `MAX_DEPTH` parents, however many
/// chains there are; a branch already looked up (by another chain) is not read again. The
/// chains go up together, one level at a time, so the reads are at most `MAX_DEPTH`,
/// whatever the number of chains (one `prs_by_heads` per level).
pub async fn lineage(store: &dyn Store, prs: &[TaskPr]) -> StoreResult<Vec<TaskPr>> {
    let mut known: Vec<TaskPr> = prs.to_vec();
    let mut asked: HashSet<(String, String)> = HashSet::new();
    // Each chain: its current PR and the PRs it went through.
    let mut chains: Vec<(TaskPr, HashSet<String>)> = prs
        .iter()
        .filter(|p| p.state == PrState::Merged)
        .map(|p| (p.clone(), HashSet::from([p.url.clone()])))
        .collect();
    for _ in 0..MAX_DEPTH {
        // The chains that go on, and the branches this level reads.
        chains.retain(|(cur, _)| {
            cur.base_ref
                .as_deref()
                .is_some_and(|base| default_of(cur, &known) != Some(base))
        });
        if chains.is_empty() {
            break;
        }
        let mut heads: Vec<(String, String)> = Vec::new();
        for (cur, _) in &chains {
            let base = cur.base_ref.clone().expect("kept above");
            if asked.insert((cur.repo.clone(), base.clone())) {
                heads.push((cur.repo.clone(), base));
            }
        }
        if !heads.is_empty() {
            for row in store.prs_by_heads(&heads).await? {
                if !known.iter().any(|k| k.url == row.url) {
                    known.push(row);
                }
            }
        }
        // Up through a merged parent only, as `landing` reads the chain.
        let mut next = Vec::with_capacity(chains.len());
        for (cur, mut seen) in chains {
            let Some(parent) = parent_of(&cur, &known)
                .filter(|p| p.state == PrState::Merged)
                .cloned()
            else {
                continue;
            };
            if !seen.insert(parent.url.clone()) {
                continue;
            }
            next.push((parent, seen));
        }
        chains = next;
    }
    Ok(known)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::domain::{CiState, PrLinkedBy, ProjectId, ReviewState, TaskId};
    use time::OffsetDateTime;
    use time::macros::datetime;

    pub(crate) const T0: OffsetDateTime = datetime!(2026-12-04 09:00 UTC);

    pub(crate) fn pr(
        n: i64,
        head: &str,
        base: &str,
        state: PrState,
        merged_min: Option<i64>,
    ) -> TaskPr {
        TaskPr {
            task_id: TaskId::new(),
            project_id: ProjectId::new(),
            repo: "acme/web".into(),
            number: Some(n),
            url: format!("https://github.com/acme/web/pull/{n}"),
            linked_by: PrLinkedBy::Agent,
            head_ref: Some(head.into()),
            base_ref: Some(base.into()),
            head_sha: None,
            title: None,
            state,
            merged_at: merged_min.map(|m| T0 + time::Duration::minutes(m)),
            merge_commit_sha: merged_min.map(|_| format!("sha{n}")),
            ci_state: CiState::None,
            ci_failing: Vec::new(),
            checked_at: None,
            mergeable: None,
            review_state: ReviewState::None,
            review_comment_cursor: 0,
            review_cursor: 0,
            review_rounds: 0,
            review_marks: Default::default(),
            linked_at: T0,
            position: 1,
            of: 1,
            stacked_on: None,
            restack_sha: None,
            default_branch: Some("main".into()),
            ci_failing_since: None,
            closed_at: None,
            merge_queue: None,
        }
    }

    fn merged(n: i64, head: &str, base: &str, at: i64) -> TaskPr {
        pr(n, head, base, PrState::Merged, Some(at))
    }

    #[test]
    fn open_and_closed_prs_did_not_land() {
        let open = pr(1, "a", "main", PrState::Open, None);
        assert_eq!(landing(&open, &[]), Landing::NotMerged);
        let closed = pr(1, "a", "main", PrState::Closed, None);
        assert_eq!(landing(&closed, &[]), Landing::NotMerged);
    }

    #[test]
    fn merged_into_the_default_branch() {
        let p = merged(1, "a", "main", 0);
        assert_eq!(
            landing(&p, &[]),
            Landing::Default {
                by: Some(1),
                sha: Some("sha1".into()),
                at: Some(T0)
            }
        );
    }

    #[test]
    fn merged_into_an_open_parent_follows_it() {
        let parent = pr(1, "a", "main", PrState::Open, None);
        let child = merged(2, "b", "a", 0);
        assert_eq!(
            landing(&child, &[parent]),
            Landing::Follows {
                parent: 1,
                waiting_on: 1
            }
        );
    }

    #[test]
    fn a_chain_of_three_lands_with_its_root() {
        let root = merged(1, "a", "main", 10);
        let mid = merged(2, "b", "a", 5);
        let leaf = merged(3, "c", "b", 1);
        let known = vec![root.clone(), mid.clone(), leaf.clone()];
        // Landed with the root, at the root's merge time.
        let at_root = Landing::Default {
            by: Some(1),
            sha: Some("sha1".into()),
            at: Some(T0 + time::Duration::minutes(10)),
        };
        assert_eq!(landing(&leaf, &known), at_root);
        assert_eq!(landing(&mid, &known), at_root);
        // The root still open: the leaf follows #2, waiting on #1.
        let open_root = pr(1, "a", "main", PrState::Open, None);
        assert_eq!(
            landing(&leaf, &[open_root, mid, leaf.clone()]),
            Landing::Follows {
                parent: 2,
                waiting_on: 1
            }
        );
    }

    #[test]
    fn a_closed_parent_cuts_the_chain() {
        let closed = pr(1, "a", "main", PrState::Closed, None);
        let mid = merged(2, "b", "a", 5);
        let leaf = merged(3, "c", "b", 1);
        assert_eq!(
            landing(&leaf, &[closed, mid]),
            Landing::ParentClosed {
                parent: 2,
                closed: 1
            }
        );
    }

    #[test]
    fn merged_after_the_parent_left_stays_elsewhere() {
        let parent = merged(1, "a", "main", 0);
        let child = merged(2, "b", "a", 5);
        assert_eq!(landing(&child, &[parent]), Landing::Elsewhere("a".into()));
    }

    #[test]
    fn an_unrelated_branch_is_elsewhere() {
        let p = merged(1, "a", "release/1.4", 0);
        let other = pr(2, "x", "main", PrState::Open, None);
        assert_eq!(
            landing(&p, &[other]),
            Landing::Elsewhere("release/1.4".into())
        );
        // A parent merged into an unrelated branch: the child names where the chain ended.
        let parent = merged(3, "c", "release/1.4", 9);
        let child = merged(4, "d", "c", 1);
        assert_eq!(
            landing(&child, &[parent]),
            Landing::Elsewhere("release/1.4".into())
        );
    }

    #[test]
    fn the_recorded_parent_wins_and_a_cycle_ends() {
        let mut child = merged(2, "b", "a", 0);
        let closed = pr(1, "a", "main", PrState::Closed, None);
        let mut reused = pr(5, "a", "main", PrState::Open, None);
        reused.linked_at = T0 - time::Duration::days(1);
        child.stacked_on = Some((reused.task_id, 5));
        assert_eq!(
            landing(&child, &[closed, reused]),
            Landing::Follows {
                parent: 5,
                waiting_on: 5
            }
        );
        let x = merged(7, "x", "y", 0);
        let y = merged(8, "y", "x", 0);
        assert_eq!(landing(&x, &[x.clone(), y]), Landing::Elsewhere("x".into()));
    }

    #[test]
    fn an_unknown_default_branch_is_elsewhere() {
        let mut p = merged(1, "a", "main", 0);
        p.default_branch = None;
        assert_eq!(landing(&p, &[]), Landing::Elsewhere("main".into()));
        // Another row of the repository knows it.
        let other = pr(2, "b", "main", PrState::Open, None);
        assert!(matches!(landing(&p, &[other]), Landing::Default { .. }));
    }

    #[test]
    fn stall_only_for_closed_and_unrelated_merges() {
        use crate::domain::DeliveryStage;
        use crate::service::delivery::github::{Stall, follows_note, stall};
        let in_pr = Some(DeliveryStage::InPr);
        // Merged into the default branch with the stage still at In PR: Axle's lag, no stall.
        let into_main = merged(1, "a", "main", 0);
        assert_eq!(stall(&into_main, in_pr, &[]), None);
        // Into an open parent's branch: no stall, a note.
        let parent = pr(1, "a", "main", PrState::Open, None);
        let child = merged(2, "b", "a", 0);
        let known = [parent.clone(), child.clone()];
        assert_eq!(stall(&child, in_pr, &known), None);
        assert_eq!(
            follows_note(&child, in_pr, &known).as_deref(),
            Some("Merged into #1's branch; follows #1")
        );
        assert_eq!(
            follows_note(&child, Some(DeliveryStage::Merged), &known),
            None
        );
        // The parent closed unmerged: a real stall.
        let closed = pr(1, "a", "main", PrState::Closed, None);
        assert_eq!(
            stall(&child, in_pr, &[closed]),
            Some(Stall::ParentClosed {
                parent: 1,
                closed: 1
            })
        );
        // An unrelated branch: merged elsewhere.
        let release = merged(3, "c", "release/1.4", 0);
        assert_eq!(
            stall(&release, in_pr, &[]),
            Some(Stall::MergedInto("release/1.4".into()))
        );
        // Past Merged, nothing stalls; a closed PR always does.
        assert_eq!(stall(&release, Some(DeliveryStage::Merged), &[]), None);
        let shut = pr(4, "d", "main", PrState::Closed, None);
        assert_eq!(stall(&shut, in_pr, &[]), Some(Stall::ClosedUnmerged));
    }

    #[test]
    fn a_stack_stalls_on_any_pr_in_a_closed_stack() {
        use crate::domain::DeliveryStage;
        use crate::service::delivery::github::{Stall, stack_stall};
        let in_pr = Some(DeliveryStage::InPr);
        let closed_parent = pr(1, "p", "main", PrState::Closed, None);
        // #2 merged into the closed #1's branch; #3, the current PR, merged into main.
        let stuck = merged(2, "t1", "p", 0);
        let direct = merged(3, "t2", "main", 1);
        let stack = [stuck.clone(), direct.clone()];
        let known = [closed_parent, stuck, direct.clone()];
        let (p, s) = stack_stall(&stack, in_pr, &known).unwrap();
        assert_eq!(p.number, Some(2));
        assert_eq!(
            s,
            Stall::ParentClosed {
                parent: 1,
                closed: 1
            }
        );
        // Past Merged nothing stalls.
        assert!(stack_stall(&stack, Some(DeliveryStage::Merged), &known).is_none());
        // A superseded closed PR, or another merge into an unrelated branch, does not.
        let superseded = pr(4, "old", "main", PrState::Closed, None);
        let release = merged(5, "r", "release/1.4", 0);
        let stack = [release, direct, superseded];
        assert!(stack_stall(&stack, in_pr, &stack).is_none());
    }
}
