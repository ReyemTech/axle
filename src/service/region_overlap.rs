//! Region-level overlap between live tasks (fewer rebases, step 2): which live tasks in a
//! project change the same code, from their branches' stored hunks
//! (`delivery::regions`), computed on read; and the one-time note in both threads when two
//! tasks start changing the same region.
//!
//! Severity: the same region gets a note in both threads with a recommended order (the
//! older PR first; a task with an open PR before one without; else the older task) and,
//! for the second task, the exact command to stack on the first. The same file in
//! different code gets no note: the task page lists it as "no action".

use std::collections::BTreeMap;

use time::OffsetDateTime;

use crate::delivery::engine::restack::shell_word;
use crate::delivery::regions::{RegionOverlap, Severity, compare};
use crate::domain::{
    Actor, Address, Importance, Message, MessageId, MessageKind, PrState, ProjectId, Task,
    TaskEventKind, TaskId, TaskPr, TaskStatus, short_id,
};
use crate::mcp::defuse;
use crate::store::{BranchHunks, Store, StoreResult};

use super::announce::Notifier;

/// Regions a note names; the rest are counted.
const NOTE_REGIONS: usize = 3;

/// Two tasks of one project whose branches share files (`a < b`), with what they share
/// across all their branches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pair {
    pub a: TaskId,
    pub b: TaskId,
    pub overlap: RegionOverlap,
    /// The branches (`a`'s, `b`'s) of the first branch pair that changes the same region:
    /// the ones the order note names.
    pub branches: Option<(String, String)>,
}

/// Every pair of tasks of the same project in `rows` (`Store::live_branch_hunks`) whose
/// branches share a file. One branch held by two tasks (a session holding both in one
/// worktree pushes it for each) is the same work, never an overlap with itself.
pub fn pairs(rows: &[(ProjectId, BranchHunks)]) -> Vec<Pair> {
    let mut by_task: BTreeMap<(ProjectId, TaskId), Vec<&BranchHunks>> = BTreeMap::new();
    for (project, r) in rows {
        by_task.entry((*project, r.task)).or_default().push(r);
    }
    let tasks: Vec<_> = by_task.into_iter().collect();
    let mut out = Vec::new();
    for (i, ((project, a), mine)) in tasks.iter().enumerate() {
        for ((theirs_project, b), theirs) in &tasks[i + 1..] {
            if theirs_project != project {
                continue;
            }
            let mut overlap = RegionOverlap::default();
            let mut branches = None;
            for m in mine {
                for t in theirs.iter().filter(|t| t.branch != m.branch) {
                    let o = compare(&m.set, &t.set);
                    if branches.is_none() && o.severity() == Some(Severity::SameRegion) {
                        branches = Some((m.branch.clone(), t.branch.clone()));
                    }
                    overlap.absorb(o);
                }
            }
            if overlap.severity().is_some() {
                out.push(Pair {
                    a: *a,
                    b: *b,
                    overlap,
                    branches,
                });
            }
        }
    }
    out
}

/// Another live task whose branches share files with a task's (`of_task`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shared {
    pub other: TaskId,
    pub overlap: RegionOverlap,
    /// The task's branch and the other's that change the same region.
    pub branches: Option<(String, String)>,
}

/// The live tasks whose branches share files with `task`'s, worst first (paths are the
/// same on both sides).
pub async fn of_task(store: &dyn Store, task: &Task) -> StoreResult<Vec<Shared>> {
    let rows = store.live_branch_hunks(Some(task.project_id)).await?;
    if !rows.iter().any(|(_, r)| r.task == task.id) {
        return Ok(Vec::new());
    }
    let mut out: Vec<Shared> = pairs(&rows)
        .into_iter()
        .filter_map(|p| {
            if p.a == task.id {
                Some(Shared {
                    other: p.b,
                    overlap: p.overlap,
                    branches: p.branches,
                })
            } else if p.b == task.id {
                Some(Shared {
                    other: p.a,
                    overlap: p.overlap,
                    branches: p.branches.map(|(a, b)| (b, a)),
                })
            } else {
                None
            }
        })
        .collect();
    out.sort_by_key(|s| (std::cmp::Reverse(s.overlap.severity()), s.other));
    Ok(out)
}

/// One task of a same-region pair, as the order and the stack command need it.
#[derive(Debug, Clone)]
pub struct Side {
    pub id: TaskId,
    pub created_at: OffsetDateTime,
    /// The open PR of `branch` (the lowest number if several), with its head branch.
    pub pr: Option<(i64, Option<String>)>,
    /// The branch that changes the same region.
    pub branch: String,
}

impl Side {
    pub(crate) fn of(task: &Task, prs: &[TaskPr], branch: &str) -> Self {
        let pr = prs
            .iter()
            .filter(|p| {
                p.task_id == task.id
                    && p.state == PrState::Open
                    && p.head_ref.as_deref() == Some(branch)
            })
            .filter_map(|p| p.number.map(|n| (n, p.head_ref.clone())))
            .min_by_key(|(n, _)| *n);
        Self {
            id: task.id,
            created_at: task.created_at,
            pr,
            branch: branch.to_string(),
        }
    }
}

/// The recommended order of a same-region pair: `(first, second, why)`. The older open
/// PR goes first; a task with an open PR goes before one without (it is closer to merge);
/// without PRs, the older task.
pub fn order<'a>(a: &'a Side, b: &'a Side) -> (&'a Side, &'a Side, &'static str) {
    match (&a.pr, &b.pr) {
        (Some((x, _)), Some((y, _))) if x <= y => (a, b, "its PR is older"),
        (Some(_), Some(_)) => (b, a, "its PR is older"),
        (Some(_), None) => (a, b, "it has an open PR"),
        (None, Some(_)) => (b, a, "it has an open PR"),
        (None, None) if (a.created_at, a.id) <= (b.created_at, b.id) => {
            (a, b, "it was created first")
        }
        (None, None) => (b, a, "it was created first"),
    }
}

/// The reasons `order` gives.
const WHYS: [&str; 3] = [
    "its PR is older",
    "it has an open PR",
    "it was created first",
];

/// The first task's short id and the reason in a note `note_body` wrote: the order the pair
/// was told, which stays even when the PRs change later (the note is written once).
pub fn recorded_order(body: &str) -> Option<(&str, &'static str)> {
    let (first, rest) = body
        .split_once("Recommended order: ")?
        .1
        .split_once(" first (")?;
    let why = WHYS
        .into_iter()
        .find(|w| rest.starts_with(&format!("{w}), then ")))?;
    Some((first, why))
}

/// The subject of the note in `task`'s thread about `other`: one per pair and thread.
pub fn subject(other: TaskId) -> String {
    format!("Same code as task {}", short_id(other))
}

/// The note's body for `me`'s thread about the pair `(me, them)`.
pub fn note_body(me: &Side, them: &Side, shared: &RegionOverlap) -> String {
    let (first, second, why) = order(me, them);
    let mut places: Vec<String> = shared
        .same_region
        .iter()
        .take(NOTE_REGIONS)
        .map(|r| r.describe())
        .collect();
    let more = shared.same_region.len().saturating_sub(NOTE_REGIONS);
    if more > 0 {
        places.push(format!("{more} more"));
    }
    let fb = shell_word(&first.branch);
    let mb = shell_word(&me.branch);
    let mut body = format!(
        "Task {} changes the same code as this task: both change {} (from the branches' \
         changed hunks). Recommended order: {} first ({why}), then {}.",
        short_id(them.id),
        places.join(", "),
        short_id(first.id),
        short_id(second.id),
    );
    if me.id == first.id {
        body.push_str(&format!(
            " You go first: carry on. Task {} is told to stack on your branch `{fb}`; do not \
             rebase onto it. If you disagree with the order, say so in its thread (task_post).",
            short_id(second.id),
        ));
    } else {
        match &me.pr {
            Some((n, _)) => body.push_str(&format!(
                " Stack on it: `git fetch origin && git checkout {mb} && git rebase origin/{fb} \
                 && git push --force-with-lease origin {mb} && gh pr edit {n} --base {fb}`."
            )),
            None => body.push_str(&format!(
                " You have no PR yet: start your branch from `{fb}` (`git fetch origin && git \
                 checkout {mb} && git rebase origin/{fb}`) and open your PR with base `{fb}`."
            )),
        }
        body.push_str(&format!(
            " If you disagree with the order, say so in task {}'s thread (task_post) first.",
            short_id(first.id)
        ));
    }
    defuse(&body)
}

impl Notifier {
    /// The live tasks whose branches share files with `task`'s now: read before its hunks
    /// change, so `region_overlap_notes` refreshes the boards of partners it loses.
    pub(crate) async fn region_partners(&self, task: TaskId) -> Vec<TaskId> {
        let read = async {
            let Some(task) = self.store().get_task(task).await? else {
                return Ok(Vec::new());
            };
            Ok::<_, crate::store::StoreError>(
                of_task(self.store(), &task)
                    .await?
                    .into_iter()
                    .map(|s| s.other)
                    .collect(),
            )
        };
        read.await.unwrap_or_else(|e| {
            eprintln!("axl: region partners of task {task} failed: {e}");
            Vec::new()
        })
    }

    /// After `task`'s hunks changed: for each live task that now changes the same region,
    /// a note in both threads (each thread once per pair, by subject), and a board refresh
    /// for `task`, every task it shares files with, and every one in `before` (its partners
    /// before the change). Failures are logged.
    pub(crate) async fn region_overlap_notes(&self, task: TaskId, before: &[TaskId]) {
        if let Err(e) = self.post_region_notes(task, before).await {
            eprintln!("axl: region overlap notes of task {task} failed: {e}");
        }
    }

    async fn post_region_notes(&self, id: TaskId, before: &[TaskId]) -> StoreResult<()> {
        let store = self.store();
        let Some(task) = store.get_task(id).await? else {
            return Ok(());
        };
        let shared = if matches!(task.status, TaskStatus::Done | TaskStatus::Cancelled) {
            Vec::new()
        } else {
            of_task(store, &task).await?
        };
        self.changed(&task, TaskEventKind::PrPaths).await;
        for gone in before
            .iter()
            .filter(|b| !shared.iter().any(|s| s.other == **b))
        {
            if let Some(t) = store.get_task(*gone).await? {
                self.changed(&t, TaskEventKind::PrPaths).await;
            }
        }
        for s in shared {
            let Some(other) = store.get_task(s.other).await? else {
                continue;
            };
            self.changed(&other, TaskEventKind::PrPaths).await;
            let Some((mine, theirs)) = &s.branches else {
                continue;
            };
            let prs = store.task_prs(&[task.id, other.id]).await?;
            let me = Side::of(&task, &prs, mine);
            let them = Side::of(&other, &prs, theirs);
            for (to, from, about) in [(&task, &me, &them), (&other, &them, &me)] {
                let subject = subject(about.id);
                let note = Message {
                    id: MessageId::new(),
                    project_id: Some(to.project_id),
                    from: Actor::Human,
                    to: Address::Task(to.id),
                    subject: Some(subject),
                    body: note_body(from, about, &s.overlap),
                    importance: Importance::Normal,
                    task_id: Some(to.id),
                    reply_to: None,
                    created_at: self.now(),
                    kind: MessageKind::System,
                    options: Vec::new(),
                };
                // Once per pair and thread, whatever runs concurrently on any replica.
                if let Some(stored) = store.insert_message_once(&note).await? {
                    self.message_created(&stored).await;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delivery::hunks::{FileHunks, HunkSet};
    use crate::delivery::regions::SharedRegion;
    use crate::store::HunkSource;
    use uuid::Uuid;

    fn id(n: u128) -> TaskId {
        Uuid::from_u128(n).into()
    }

    fn row(task: TaskId, branch: &str, path: &str, range: [u32; 2]) -> (ProjectId, BranchHunks) {
        let project: ProjectId = Uuid::from_u128(if task == id(5) { 9 } else { 8 }).into();
        (
            project,
            BranchHunks {
                task,
                branch: branch.into(),
                head: "abc".into(),
                source: HunkSource::Hook,
                set: HunkSet {
                    base: Some("known-base".into()),
                    files: vec![FileHunks {
                        path: path.into(),
                        old_path: None,
                        status: "modified".into(),
                        ranges: vec![range],
                    }],
                    truncated: false,
                },
                observed_at: OffsetDateTime::UNIX_EPOCH,
                updated_at: OffsetDateTime::UNIX_EPOCH,
            },
        )
    }

    fn side(n: u128, pr: Option<i64>, branch: &str, at: i64) -> Side {
        Side {
            id: id(n),
            created_at: OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(at),
            pr: pr.map(|n| (n, Some(branch.to_string()))),
            branch: branch.into(),
        }
    }

    #[test]
    fn recorded_order_reads_back_every_note() {
        let shared = RegionOverlap {
            same_region: vec![SharedRegion {
                path: "src/x.rs".into(),
                lines: Some([4, 8]),
            }],
            ..RegionOverlap::default()
        };
        for (a, b) in [
            (side(1, Some(3), "a", 5), side(2, Some(7), "b", 1)),
            (side(1, None, "a", 1), side(2, Some(7), "b", 5)),
            (side(1, None, "a", 5), side(2, None, "b", 1)),
        ] {
            let (first, _, why) = order(&a, &b);
            let first = short_id(first.id);
            for (me, them) in [(&a, &b), (&b, &a)] {
                let body = note_body(me, them, &shared);
                assert_eq!(recorded_order(&body), Some((first.as_str(), why)), "{body}");
            }
        }
        assert_eq!(
            recorded_order("Recommended order: x first (made up), then y."),
            None
        );
    }

    #[test]
    fn pairs_take_the_worst_kind_over_every_branch() {
        let rows = vec![
            row(id(1), "a", "src/x.rs", [1, 10]),
            row(id(2), "b1", "src/x.rs", [20, 30]),
            row(id(2), "b2", "src/x.rs", [5, 6]),
            row(id(3), "c", "src/x.rs", [40, 50]),
            row(id(4), "d", "src/y.rs", [1, 10]),
            // Another project's file of the same name shares nothing.
            row(id(5), "e", "src/x.rs", [1, 10]),
            // The same branch pushed for two tasks of one session is not an overlap.
            row(id(6), "same", "src/z.rs", [1, 10]),
            row(id(7), "same", "src/z.rs", [1, 10]),
        ];
        let p = pairs(&rows);
        let find = |a, b| p.iter().find(|x| x.a == id(a) && x.b == id(b));
        let one_two = find(1, 2).unwrap();
        assert_eq!(one_two.overlap.severity(), Some(Severity::SameRegion));
        // The note names the branch that meets, not the task's first one.
        assert_eq!(one_two.branches, Some(("a".into(), "b2".into())));
        assert_eq!(
            find(1, 3).unwrap().overlap.severity(),
            Some(Severity::SameFile)
        );
        assert_eq!(find(1, 3).unwrap().branches, None);
        assert_eq!(
            find(2, 3).unwrap().overlap.severity(),
            Some(Severity::SameFile)
        );
        assert!(find(1, 4).is_none());
        assert!(find(6, 7).is_none(), "one branch never overlaps itself");
        assert!(
            p.iter()
                .all(|x| ![id(4), id(5)].contains(&x.a) && ![id(4), id(5)].contains(&x.b))
        );
    }

    #[test]
    fn order_prefers_the_older_pr_then_any_pr_then_the_older_task() {
        let (a, b) = (side(1, Some(12), "a", 5), side(2, Some(9), "b", 0));
        assert_eq!(order(&a, &b).0.id, id(2));
        let (a, b) = (side(1, None, "a", 0), side(2, Some(9), "b", 5));
        assert_eq!(order(&a, &b).0.id, id(2));
        assert_eq!(order(&b, &a).0.id, id(2));
        let (a, b) = (side(1, None, "a", 9), side(2, None, "b", 3));
        let (first, second, why) = order(&a, &b);
        assert_eq!(
            (first.id, second.id, why),
            (id(2), id(1), "it was created first")
        );
    }

    #[test]
    fn notes_tell_the_second_task_how_to_stack() {
        let shared = RegionOverlap {
            same_region: vec![SharedRegion {
                path: "src/http/mod.rs".into(),
                lines: Some([120, 180]),
            }],
            same_file: Vec::new(),
        };
        let first = side(1, Some(390), "feat/axl-1-a", 0);
        let second = side(2, Some(400), "feat/axl-2-b", 0);
        let to_first = note_body(&first, &second, &shared);
        assert!(
            to_first.contains("lines 120–180 of `src/http/mod.rs`"),
            "{to_first}"
        );
        assert!(to_first.contains("You go first"), "{to_first}");
        let to_second = note_body(&second, &first, &shared);
        assert!(
            to_second.contains(
                "`git fetch origin && git checkout feat/axl-2-b && git rebase origin/feat/axl-1-a \
                 && git push --force-with-lease origin feat/axl-2-b && gh pr edit 400 --base \
                 feat/axl-1-a`"
            ),
            "{to_second}"
        );
        let no_pr = side(2, None, "feat/axl-2-b", 0);
        let to_new = note_body(&no_pr, &first, &shared);
        assert!(
            to_new.contains("start your branch from `feat/axl-1-a`"),
            "{to_new}"
        );
        // A branch name a shell would read is quoted in the command.
        let odd = side(1, Some(1), "x;rm", 0);
        assert!(note_body(&second, &odd, &shared).contains("origin/'x;rm'"));
    }
}
