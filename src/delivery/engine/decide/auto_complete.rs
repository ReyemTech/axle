//! `auto_complete`: `delivery.auto_complete` finishes a task its agent left `claimed`, and
//! sends a completed one back on new findings (the old poller's `apply_stack_verdict` and
//! `complete_on_merge`). Task-level, so it acts from one PR of the stack (call 9):
//!
//! - **Clean stack:** a `claimed` task whose every open PR is clean (open, not a draft, not
//!   conflicting, CI passing, reviewed on its head, no change request, every thread read and
//!   resolved, no unanswered review request, no cap note) → complete, from the top open PR.
//! - **Merged stack:** a `claimed` or `blocked` task with no open PR whose PR merged into the
//!   default branch (directly or through merged stacked parents) → complete, from the PR
//!   that merged last.
//! - **Reopen:** a `delivering` task before Merged whose open PR has unresolved threads
//!   still on the diff → back to `claimed`. Threads opened before the completion count too
//!   (on a snapshot taken after it): an agent's own `task_complete` moves the task
//!   to `delivering` without `unclean` running, and the board's "Ready to merge" badge
//!   relies on no delivering task's PR having an open thread. Once per completion, head and
//!   set of threads (the idempotency key), so the same state does not reopen the task twice.
//!
//! The clean-stack branch also waits for the task's approved acceptance specs to be `pass`
//! or `xfail` at the PR's head (`TaskLink::specs_pending`); the merged-stack branch does not.
//!
//! A parent with live subtasks (any child not `done` or `cancelled`) is skipped by both
//! completing branches: its PR stays on its stack, and it completes once its children have.
//!
//! A task already `done` or `delivering` whose condition holds is `Satisfied`; one whose
//! condition fails skips with that reason, so an old completion the engine would not have
//! made shows as old-only.

use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::marks::{AT, CAP_REACHED, REQUESTED_HEAD};
use super::{
    Action, ActionKind, Decision, MAX_REOPEN_NAMES, ReopenFindings, RuleContext, RuleId,
    StackMember, TaskLink, fingerprint, pr_label, short,
};
use crate::delivery::engine::model::{
    CheckRollup, CrState, LandedVia, LandingView, MergeState, PrSnapshot, Thread, Verdict,
};
use crate::domain::{DeliveryStage, TaskStatus};
use crate::store::EngineMark;

pub struct AutoComplete;

fn when(t: OffsetDateTime) -> String {
    t.format(&Rfc3339).unwrap_or_else(|_| t.to_string())
}

/// Why open PR `s` is not clean, or `None` when it is. `marks` are `s`'s own (a review
/// carried forward to its head counts while its target branch and patch are the ones it was
/// carried with).
pub fn unclean(s: &PrSnapshot, marks: &[EngineMark], ctx: &RuleContext) -> Option<String> {
    // A carried review counts only in the patch context it was carried in.
    let marks = &super::review_round::live_marks(s, marks)[..];
    let n = s.change.number;
    let head = s.change.head_sha.as_str();
    if s.change.draft {
        return Some(format!("PR #{n} is a draft"));
    }
    if s.change.merge_state == MergeState::Conflict {
        return Some(format!("PR #{n} conflicts with its base"));
    }
    if s.checks.rollup != CheckRollup::Passing {
        return Some(format!(
            "CI is {} on PR #{n} at {}",
            s.checks.rollup.as_str(),
            short(head)
        ));
    }
    // A standing change request can sit in the reviews the read left out (more than the
    // last 100): the PR does not count as clean until all of them were read.
    if !s.reviews.complete {
        return Some(format!("not every review on PR #{n} was read"));
    }
    // A reviewer's standing verdict: a change request they later approved over no longer
    // blocks (the reviews hold every round, not only the latest per reviewer).
    if s.reviews
        .standing()
        .iter()
        .any(|r| r.verdict == Verdict::ChangesRequested)
    {
        return Some(format!("a reviewer asked for changes on PR #{n}"));
    }
    if !s.threads.complete {
        return Some(format!("not every review thread on PR #{n} was read"));
    }
    // A re-raised thread (a resolved finding raised again on unchanged lines) does not
    // block on its own.
    let (open, re_raised) = s.open_thread_counts(marks);
    if open > 0 {
        let also = if re_raised > 0 {
            format!(" (and {re_raised} re-raised)")
        } else {
            String::new()
        };
        return Some(format!(
            "PR #{n} has {open} unresolved review thread(s){also}"
        ));
    }
    // The cap comment, or the cap recorded without one (no write credential, or its post
    // failed): either stops the PR from counting as clean.
    if s.conversation
        .comments
        .iter()
        .any(|c| ctx.reviewer.is_cap_note(&c.body))
        || marks
            .iter()
            .any(|m| m.detail.get(CAP_REACHED) == Some(&serde_json::json!(true)))
    {
        return Some(format!("the review cap was reached on PR #{n}"));
    }
    let rounds = ctx.reviewer.rounds(s);
    // A request is answered by a round on this head after it, or by a review carried to
    // this head after it (`request_answered`): a late review of an earlier head does not
    // answer a request made for this one, nor does a carry made before the request.
    let answered = |t: OffsetDateTime| super::request_answered(t, head, &rounds, marks);
    let pending = s
        .conversation
        .comments
        .iter()
        // Any author but the reviewer itself, as `review_round` reads it: Axle's request
        // posted by the GitHub App (a bot) is pending too.
        .filter(|c| {
            !c.author
                .as_ref()
                .is_some_and(|a| ctx.reviewer.is_reviewer(a))
        })
        .filter(|c| ctx.reviewer.is_request(&c.body))
        // Axle's request for an earlier head (its attribution line names it) is not
        // pending on this one, unless that head had this patch and the reviewer has not
        // answered it there (`request_for_another_head`): the checks below decide this
        // head (a review carried to it, or none). A request naming this head, or none (a
        // manual one), keeps the rule above.
        .filter(|c| {
            !super::review_round::request_for_another_head(
                &c.body,
                c.created_at,
                s,
                marks,
                &rounds,
            )
        })
        .any(|c| !answered(c.created_at))
        // A request Axle recorded for this head (`REQUESTED_HEAD`): the conversation read
        // keeps only the latest comments, so its comment can be past the read and still be
        // unanswered. `requested_unanswered` says when it is.
        || marks
            .iter()
            .any(|m| requested_unanswered(m, head, &rounds, marks));
    if pending {
        return Some(format!("a review request on PR #{n} is not answered yet"));
    }
    // A review carried forward to this head (a rebase-only push after a reviewed head).
    let carried = super::review_round::carried_to(s, marks, &rounds).is_some();
    let author = s.change.author.as_ref().map(|a| a.login.as_str());
    let by_review = s.reviews.items.iter().any(|r| {
        matches!(r.verdict, Verdict::Approved | Verdict::Commented)
            && Some(r.reviewer.login.as_str()) != author
            && r.head_sha
                .as_deref()
                .is_some_and(|h| h.eq_ignore_ascii_case(head))
    });
    let by_round = rounds.iter().any(|r| {
        r.clean && {
            let sha = r.sha.to_ascii_lowercase();
            head.to_ascii_lowercase().starts_with(&sha)
        }
    });
    let by_local = crate::delivery::engine::local_review::clean_on(marks, head).is_some();
    if !(by_review || by_round || carried || by_local) {
        return Some(format!("PR #{n} has no review on head {}", short(head)));
    }
    None
}

/// Whether `m` records a review request Axle made for `head` that is not answered yet. With
/// its time (`AT`), it is answered as a request comment is (`request_answered`). Without one
/// (the old poller's `requested_head`, carried by `rules::virtual_marks`), as the old poller
/// read it: answered once the reviewer has a round on `head`.
fn requested_unanswered(
    m: &EngineMark,
    head: &str,
    rounds: &[crate::delivery::engine::review::ReviewRound],
    marks: &[EngineMark],
) -> bool {
    let for_head = m
        .detail
        .get(REQUESTED_HEAD)
        .and_then(|v| v.as_str())
        .is_some_and(|h| !h.is_empty() && h.eq_ignore_ascii_case(head));
    if !for_head {
        return false;
    }
    let at = m
        .detail
        .get(AT)
        .and_then(|v| v.as_str())
        .and_then(|t| OffsetDateTime::parse(t, &Rfc3339).ok());
    match at {
        Some(at) => !super::request_answered(at, head, rounds, marks),
        None => !super::request_answered(OffsetDateTime::UNIX_EPOCH, head, rounds, &[]),
    }
}

/// One PR of the stack as the rule reads it: `me` marks the PR being decided (by
/// repository and number: two PRs of a task can share a number in different repositories).
struct Member<'a> {
    number: i64,
    me: bool,
    snap: Option<&'a PrSnapshot>,
    marks: &'a [EngineMark],
}

/// The stack's members, `s` standing for its own row (fresher than a stored copy), each
/// with its own marks: `marks` for `s`, a sibling's from its `StackMember`.
fn members<'a>(
    s: &'a PrSnapshot,
    marks: &'a [EngineMark],
    stack: &'a [StackMember],
) -> Vec<Member<'a>> {
    let me = |number| Member {
        number,
        me: true,
        snap: Some(s),
        marks,
    };
    let mut out: Vec<Member<'a>> = stack
        .iter()
        .map(|m| {
            if m.is(s) {
                me(s.change.number)
            } else {
                Member {
                    number: m.number,
                    me: false,
                    snap: m.snapshot.as_ref(),
                    marks: m.marks.as_slice(),
                }
            }
        })
        .collect();
    if !stack.iter().any(|m| m.is(s)) {
        out.push(me(s.change.number));
    }
    out
}

/// Where a merged PR's work reached the default branch: the PR whose merge took it there
/// (the PR itself, or the last merged parent of its stack) with that merge's commit and time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Landed {
    pub by: i64,
    /// The commit on the default branch that carries the work: the landing PR's merge
    /// commit (a squash or rebase merge of a parent rewrites a follower's commits, so the
    /// follower's own merge commit is not on the default branch).
    pub sha: Option<String>,
    pub at: Option<OffsetDateTime>,
}

/// What the walk over a merged PR's stack parents found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Walk {
    /// The chain of merged parents reached the default branch.
    Landed(Landed),
    /// It merged into an open parent's branch: it follows that PR until it merges.
    Follows(String),
    /// The walk does not reach the default branch (no parent snapshot for the branch it
    /// merged into, a parent closed without merging, or a merge into a parent's branch after
    /// that parent merged); the observer's `LandingView` may still show it landed.
    NotReached(String),
}

/// The walk over `s`'s (merged) snapshot `parents` (nearest first): the legacy `landing`'s
/// rule. Merging into a parent's branch after that parent merged leaves the commits on that
/// branch; an open parent's branch is still waiting; a closed parent's never lands.
pub fn walk(s: &PrSnapshot, parents: &[PrSnapshot]) -> Walk {
    let default = s.change.default_branch.as_deref();
    let mut cur = s;
    for p in std::iter::once(None).chain(parents.iter().map(Some)) {
        if let Some(p) = p {
            let branch = cur.change.target_branch.as_str();
            if p.change.source_branch != branch {
                break;
            }
            match p.change.state {
                CrState::Open => {
                    return Walk::Follows(format!(
                        "merged into PR #{}'s branch `{branch}`; it follows that PR until it merges",
                        p.change.number
                    ));
                }
                CrState::Closed => {
                    return Walk::NotReached(format!(
                        "merged into PR #{}'s branch `{branch}`, which was closed without merging",
                        p.change.number
                    ));
                }
                CrState::Merged => {}
            }
            if let (Some(mine), Some(theirs)) = (cur.change.merged_at, p.change.merged_at)
                && mine > theirs
            {
                return Walk::NotReached(format!(
                    "merged into PR #{}'s branch `{branch}` after that PR merged; the commits \
                     stayed on that branch",
                    p.change.number
                ));
            }
            cur = p;
        }
        if default.is_some() && Some(cur.change.target_branch.as_str()) == default {
            return Walk::Landed(Landed {
                by: cur.change.number,
                sha: cur.change.merge_commit_sha.clone(),
                at: cur.change.merged_at,
            });
        }
    }
    Walk::NotReached(format!(
        "merged into `{}`, not the default branch",
        s.change.target_branch
    ))
}

/// Whether the observer should read where merged `s` landed (`LandingView`): its walk does
/// not reach the default branch (an open parent still means it follows that PR, and nothing
/// is read), and no view already shows it landed for good.
pub fn needs_landing_check(s: &PrSnapshot, parents: &[PrSnapshot]) -> bool {
    s.change.state == CrState::Merged
        && matches!(walk(s, parents), Walk::NotReached(_))
        && s.current_landing()
            .is_none_or(|v| v.contained != Some(true) && via_after(v, s).is_none())
}

/// `v`'s PR that merged `s`'s target branch into the default branch at or after `s` merged
/// (an unknown time counts: GitHub lists only merged ones).
fn via_after<'a>(v: &'a LandingView, s: &PrSnapshot) -> Option<&'a LandedVia> {
    v.via
        .as_ref()
        .filter(|p| match (p.merged_at, s.change.merged_at) {
            (Some(theirs), Some(mine)) => theirs >= mine,
            _ => true,
        })
}

/// Where `s` (merged) landed, directly or through its merged `parents` (nearest first).
///
/// The walk over the parents' snapshots decides first (`walk`): landed, or following an
/// open parent. When it does not reach the default branch, the observer's `LandingView`
/// (what the forge says now) decides, as ground truth:
///
/// - the default branch contains `s`'s merge commit (a parent the engine never observed
///   merged it there, or a merge queue landed it while its base still named the parent's
///   branch): landed with that commit, by the PR that merged its target branch into the
///   default branch after it when one is known, else by `s` itself;
/// - it does not, but a PR from the branch `s` merged into merged into the default branch
///   after `s` merged (a squash or rebase merge rewrote the commits): landed with that PR's
///   merge commit;
/// - the read failed: not landed, with why ("couldn't verify landing").
pub fn landing_commit(s: &PrSnapshot, parents: &[PrSnapshot]) -> Result<Landed, String> {
    let why = match walk(s, parents) {
        Walk::Landed(l) => return Ok(l),
        Walk::Follows(why) => return Err(why),
        Walk::NotReached(why) => why,
    };
    let Some(v) = s.current_landing() else {
        return Err(why);
    };
    let via = via_after(v, s);
    if v.contained == Some(true) {
        return Ok(Landed {
            by: via.map_or(s.change.number, |p| p.number),
            sha: Some(v.commit.clone()),
            at: via.and_then(|p| p.merged_at).or(s.change.merged_at),
        });
    }
    if let Some(p) = via {
        return Ok(Landed {
            by: p.number,
            sha: p.merge_commit_sha.clone(),
            at: p.merged_at,
        });
    }
    match (&v.error, v.contained) {
        (Some(class), _) => Err(format!("{why}; couldn't verify landing: {class}")),
        (None, Some(false)) => Err(format!(
            "{why}; `{}` does not contain its merge commit {}",
            v.default_branch,
            short(&v.commit)
        )),
        (None, _) => Err(why),
    }
}

/// `s`'s stack parents among `candidates` (snapshots of the same repository), nearest
/// first and at most `MAX_PARENTS`: the PR whose source branch is the branch `s` targets,
/// then its parent, as `RulePass` reads them from the store (an open PR wins over a merged
/// one from the same branch, then the higher number).
pub fn parent_chain(
    s: &PrSnapshot,
    candidates: &[PrSnapshot],
    recorded: &dyn Fn(i64) -> Option<i64>,
) -> Vec<PrSnapshot> {
    let mut out: Vec<PrSnapshot> = Vec::new();
    let mut child = s.change.number;
    let mut branch = s.change.target_branch.as_str();
    while out.len() < super::MAX_PARENTS {
        let want = recorded(child);
        let found = candidates
            .iter()
            .filter(|p| p.change.source_branch == branch)
            .filter(|p| p.change.number != s.change.number)
            .filter(|p| !out.iter().any(|o| o.change.number == p.change.number))
            .max_by_key(|p| parent_rank(p, want));
        let Some(parent) = found else { break };
        out.push(parent.clone());
        child = parent.change.number;
        branch = out.last().map_or("", |p| p.change.target_branch.as_str());
    }
    out
}

/// How a candidate stack parent (a PR whose source branch the child targets) ranks, highest
/// first: the parent the child's row records (`stacked_on`, `recorded`), as the legacy
/// `landing::parent_of` does, so a new PR on a reused branch never displaces it; then an
/// open PR over a merged or closed one; then the higher number. Shared by the rule pass and
/// the observer.
pub fn parent_rank(p: &PrSnapshot, recorded: Option<i64>) -> (bool, bool, i64) {
    (
        recorded == Some(p.change.number),
        p.change.state == CrState::Open,
        p.change.number,
    )
}

/// Whether `s` (merged) landed on the default branch, directly or through merged parents.
pub fn landed_on_default(s: &PrSnapshot, parents: &[PrSnapshot]) -> Result<(), String> {
    landing_commit(s, parents).map(|_| ())
}

/// A task's declared total counts distinct landed links, including this PR's
/// current observation even if its stored snapshot has not caught up yet.
pub(super) fn waiting_for_prs(s: &PrSnapshot, ctx: &RuleContext) -> Option<String> {
    let total = ctx.task.as_ref()?.expected_prs?;
    let mut landed = std::collections::HashSet::new();
    let mut observe = |p: &PrSnapshot, parents: &[PrSnapshot]| {
        if p.change.state == CrState::Merged && landing_commit(p, parents).is_ok() {
            landed.insert((p.repo.path.to_ascii_lowercase(), p.change.number));
        }
    };
    observe(s, ctx.parents);
    for member in ctx.stack.iter().filter(|m| !m.is(s)) {
        if let Some(p) = &member.snapshot {
            observe(p, &member.parents);
        }
    }
    let count = landed.len() as i64;
    (count < total).then(|| format!("{count} of {total} expected PRs landed on the default branch"))
}

/// The first merged member of the stack other than `s` whose work did not reach the
/// default branch (it follows another task's still-open PR, or a chain a closed PR cut
/// off), with why: a task-level action waits for every merged member, as the legacy
/// `stack_merge` did.
pub fn sibling_not_landed(s: &PrSnapshot, stack: &[StackMember]) -> Option<String> {
    stack
        .iter()
        .filter(|m| !m.is(s))
        .filter_map(|m| m.snapshot.as_ref().map(|p| (m, p)))
        .filter(|(_, p)| p.change.state == CrState::Merged)
        .find_map(|(m, p)| {
            landing_commit(p, &m.parents)
                .err()
                .map(|why| format!("PR #{} of the task's stack {why}", m.number))
        })
}

/// Where the task's merged stack landed: of `s` and its merged members, the landing merged
/// last (the legacy `stack_merge` recorded the last merge into the default branch). `None`
/// when `s` itself did not land.
pub fn stack_landing(
    s: &PrSnapshot,
    parents: &[PrSnapshot],
    stack: &[StackMember],
) -> Option<Landed> {
    let own = landing_commit(s, parents).ok()?;
    // A commit names a landing within its repository: a task may link PRs of several.
    let others = stack
        .iter()
        .filter(|m| !m.is(s) && m.repo.eq_ignore_ascii_case(&s.repo.path))
        .filter_map(|m| m.snapshot.as_ref().map(|p| (m, p)))
        .filter(|(_, p)| p.change.state == CrState::Merged)
        .filter_map(|(m, p)| landing_commit(p, &m.parents).ok());
    std::iter::once(own)
        .chain(others)
        .max_by_key(|l| (l.at, l.by))
}

/// The open members of the stack other than `s` (no snapshot counts as open: unknown).
fn others_open(s: &PrSnapshot, stack: &[StackMember]) -> Option<i64> {
    members(s, &[], stack)
        .into_iter()
        .filter(|m| !m.me)
        .find(|m| m.snap.is_none_or(|p| p.change.state == CrState::Open))
        .map(|m| m.number)
}

/// The open PRs of a clean stack, each with the head it is clean at.
fn clean_stack(
    s: &PrSnapshot,
    marks: &[EngineMark],
    ctx: &RuleContext,
) -> Result<Vec<(String, i64, String)>, String> {
    let mut prs = Vec::new();
    for Member {
        number: n,
        snap,
        marks: own,
        ..
    } in members(s, marks, ctx.stack)
    {
        match snap {
            None => return Err(format!("PR #{n} has no snapshot yet")),
            Some(p) if p.change.state != CrState::Open => {}
            Some(p) => {
                if let Some(why) = unclean(p, own, ctx) {
                    return Err(why);
                }
                prs.push((p.repo.path.clone(), n, p.change.head_sha.clone()));
            }
        }
    }
    Ok(prs)
}

/// The skip for a parent whose children are not all `done` or `cancelled`: it is completed
/// after them, never by auto-complete while any is live.
fn live_children(n: usize) -> String {
    format!(
        "the task has {n} subtask(s) not done or cancelled; a parent is not auto-completed \
         while its subtasks are live"
    )
}

/// The label of an unresolved thread in a reopen note: `path:line` and its link.
fn thread_name(t: &Thread) -> String {
    let path = t
        .path
        .as_deref()
        .map(|p| p.replace(|c: char| c == '`' || c.is_control(), ""));
    let place = match (path, t.line) {
        (Some(p), Some(l)) => format!("`{p}:{l}`"),
        (Some(p), None) => format!("`{p}`"),
        (None, _) => "a review thread".to_string(),
    };
    match t.first.as_ref().and_then(|c| c.url.as_deref()) {
        Some(u) if !u.chars().any(|c| c.is_whitespace() || c.is_control()) => {
            format!("{place} ({u})")
        }
        _ => place,
    }
}

/// A thread's identity for the reopen key: its first comment's id, else its REST number,
/// else where it sits.
fn thread_id(t: &Thread) -> String {
    match (t.first.as_ref(), t.number) {
        (Some(c), _) if !c.id.is_empty() => c.id.clone(),
        (_, Some(n)) => n.to_string(),
        _ => format!(
            "{}:{}",
            t.path.as_deref().unwrap_or(""),
            t.line.unwrap_or(0)
        ),
    }
}

/// The Reopen branch: a delivering task (before Merged) whose open PR `s` has unresolved
/// threads still on the diff. A thread opened after the completion always counts. One
/// already open at the completion counts once the forge read started after the completion
/// (`PrSnapshot::read_from`): an older read may still show a thread the agent resolved just
/// before completing.
///
/// A thread list not read in full does not reopen on its own (with no unresolved thread
/// among those read): for a PR with more threads than Axle reads, no completion could ever
/// stand. An unresolved thread that was read does reopen, read in full or not (as before):
/// it is a finding the agent can resolve, which ends the cycle. Auto-complete still refuses
/// a PR whose threads were not all read.
///
/// Keyed by the PR, the completion, its head and the set of threads: the same state is
/// reopened once. Each completion is its own episode, so a thread resolved and later
/// unresolved on the same head (which a snapshot cannot tell from one never resolved), or a
/// completion with threads still open, sends the task back again.
fn reopen(
    s: &PrSnapshot,
    marks: &[EngineMark],
    task: &TaskLink,
    n: i64,
    head: &str,
) -> Option<Action> {
    // When the read started, not when this PR's snapshot was made: a batch read is
    // fetched once, then made into snapshots one PR at a time.
    let read_after = task
        .completed_at
        .is_none_or(|done_at| s.read_from() > done_at);
    let before = |t: &Thread| {
        task.completed_at
            .is_some_and(|done_at| t.first.as_ref().is_none_or(|c| c.created_at <= done_at))
    };
    let open: Vec<&Thread> = s
        .threads
        .items
        .iter()
        .filter(|t| !t.resolved && !t.outdated && !s.re_raised(t, marks))
        .filter(|t| read_after || !before(t))
        .collect();
    if open.is_empty() {
        return None;
    }
    let preexisting = open.iter().filter(|t| before(t)).count();
    let mut ids: Vec<String> = open.iter().map(|t| thread_id(t)).collect();
    ids.sort_unstable();
    let found = ReopenFindings {
        threads: open.len(),
        preexisting,
        names: open
            .iter()
            .take(MAX_REOPEN_NAMES)
            .map(|t| thread_name(t))
            .collect(),
        completed_at: task.completed_at,
    };
    let fresh = found.threads - preexisting;
    let mut parts = Vec::new();
    if preexisting > 0 {
        parts.push(format!(
            "{preexisting} unresolved review thread(s) on PR #{n} already open at the completion"
        ));
    }
    if fresh > 0 {
        parts.push(match task.completed_at {
            Some(done_at) => format!(
                "{fresh} unresolved review thread(s) on PR #{n} opened after the completion at {}",
                when(done_at)
            ),
            None => format!("{fresh} unresolved review thread(s) on PR #{n}"),
        });
    }
    Some(Action {
        rule: RuleId::AUTO_COMPLETE,
        // The completion at full precision: a complete, reopen and complete again within
        // one second is still two episodes.
        idempotency_key: format!(
            "auto_complete:{}:reopen:{}@{head}:{}:{}",
            task.task_id,
            pr_label(s),
            task.completed_at
                .map_or(0, OffsetDateTime::unix_timestamp_nanos),
            fingerprint(ids.iter().map(String::as_str))
        ),
        reason: format!("{}: back to claimed", parts.join("; ")),
        kind: ActionKind::ReopenTask(found),
    })
}

pub fn rule(
    s: &PrSnapshot,
    marks: &[EngineMark],
    ctx: &RuleContext,
    _now: OffsetDateTime,
) -> Decision {
    let id = RuleId::AUTO_COMPLETE;
    let skip = |reason: String| Decision::skip(id, reason);
    if !ctx.auto_complete {
        return skip("delivery.auto_complete is off".into());
    }
    let Some(task) = ctx.task.as_ref() else {
        return skip("no in-flight task is linked to this PR".into());
    };
    let n = s.change.number;
    let head = s.change.head_sha.as_str();
    let task_key = task.task_id;
    if matches!(task.status, TaskStatus::Claimed | TaskStatus::Blocked)
        && let Some(why) = waiting_for_prs(s, ctx)
    {
        return skip(why);
    }
    match s.change.state {
        CrState::Closed => skip("PR was closed without merging".into()),
        CrState::Merged => {
            if let Err(why) = landed_on_default(s, ctx.parents) {
                return skip(why);
            }
            if let Some(why) = sibling_not_landed(s, ctx.stack) {
                return skip(why);
            }
            if let Some(o) = others_open(s, ctx.stack) {
                return skip(format!("PR #{o} of the task's stack is still open"));
            }
            let last = members(s, &[], ctx.stack)
                .into_iter()
                .filter(|m| m.snap.is_some_and(|p| p.change.state == CrState::Merged))
                .max_by_key(|m| (m.snap.and_then(|p| p.change.merged_at), m.me, m.number));
            if let Some(l) = last.filter(|l| !l.me) {
                return skip(format!(
                    "the task completes from PR #{}, merged last",
                    l.number
                ));
            }
            let sha = s.change.merge_commit_sha.clone();
            match task.status {
                TaskStatus::Claimed | TaskStatus::Blocked if task.live_children > 0 => {
                    skip(live_children(task.live_children))
                }
                TaskStatus::Claimed | TaskStatus::Blocked => Decision::Act(Action {
                    rule: id,
                    idempotency_key: format!(
                        "auto_complete:{task_key}:merged@{}",
                        sha.as_deref().unwrap_or(head)
                    ),
                    reason: format!(
                        "PR #{n} merged into the default branch while the task is {}: complete it",
                        task.status.as_str()
                    ),
                    kind: ActionKind::CompleteMerged {
                        number: n,
                        merge_sha: sha,
                    },
                }),
                TaskStatus::Done | TaskStatus::Delivering => Decision::satisfied(
                    id,
                    format!(
                        "task is already {}; PR #{n} merged into the default branch",
                        task.status.as_str()
                    ),
                ),
                other => skip(format!(
                    "task is {}; a merge completes only a claimed or blocked task",
                    other.as_str()
                )),
            }
        }
        CrState::Open => {
            // The top open member: `None` when it is this PR (or none is open).
            let top = members(s, &[], ctx.stack)
                .into_iter()
                .rev()
                .find(|m| m.snap.is_none_or(|p| p.change.state == CrState::Open))
                .filter(|m| !m.me)
                .map(|m| m.number);
            match task.status {
                TaskStatus::Claimed => {
                    if let Some(t) = top {
                        return skip(format!("the task completes from its top open PR #{t}"));
                    }
                    if task.live_children > 0 {
                        return skip(live_children(task.live_children));
                    }
                    match clean_stack(s, marks, ctx) {
                        Err(why) => skip(format!("not clean: {why}")),
                        // The approved specs hold a clean stack back until each passes (or
                        // is honestly marked) at this head; a merge is the owner's way out.
                        Ok(_) if task.specs_pending.is_some() => {
                            skip(task.specs_pending.clone().unwrap_or_default())
                        }
                        Ok(open) => {
                            let repos: Vec<String> =
                                open.iter().map(|(r, _, _)| r.clone()).collect();
                            let prs: Vec<i64> = open.iter().map(|(_, n, _)| *n).collect();
                            let heads: Vec<String> = open.into_iter().map(|(_, _, h)| h).collect();
                            let names = prs
                                .iter()
                                .map(|p| format!("#{p}"))
                                .collect::<Vec<_>>()
                                .join(", ");
                            Decision::Act(Action {
                                rule: id,
                                // A completion after an earlier one (since reopened) is a
                                // new episode: its key names the completion it follows, so a
                                // same-head completion that was undone is not "already done".
                                idempotency_key: format!(
                                    "auto_complete:{task_key}:clean@{head}{}",
                                    task.completed_at.map_or_else(String::new, |c| format!(
                                        ":after:{}",
                                        c.unix_timestamp()
                                    ))
                                ),
                                reason: format!(
                                    "every open PR is clean (CI green, reviewed, no unresolved \
                                     threads): {names}; complete the task"
                                ),
                                kind: ActionKind::CompleteClean { prs, heads, repos },
                            })
                        }
                    }
                }
                TaskStatus::Delivering | TaskStatus::Done => {
                    if task.status == TaskStatus::Delivering {
                        if task.stage.is_some_and(|st| st >= DeliveryStage::Merged) {
                            return skip(
                                "task is past Merged; review findings no longer reopen it".into(),
                            );
                        }
                        if let Some(a) = reopen(s, marks, task, n, head) {
                            return Decision::Act(a);
                        }
                    }
                    if top.is_some() {
                        return skip(format!(
                            "task is {}; it completes from its top open PR #{}",
                            task.status.as_str(),
                            top.unwrap_or_default()
                        ));
                    }
                    match clean_stack(s, marks, ctx) {
                        Ok(_) => Decision::satisfied(
                            id,
                            format!(
                                "task is already {}; the stack is clean at head {}",
                                task.status.as_str(),
                                short(head)
                            ),
                        ),
                        Err(why) => skip(format!(
                            "task is {} with no new findings; the stack is not clean: {why}",
                            task.status.as_str()
                        )),
                    }
                }
                other => skip(format!(
                    "task is {}; auto-complete acts on a claimed task",
                    other.as_str()
                )),
            }
        }
    }
}

impl crate::delivery::engine::registry::Rule for AutoComplete {
    fn id(&self) -> &'static str {
        RuleId::AUTO_COMPLETE.as_str()
    }

    fn label(&self) -> &'static str {
        "Auto-complete"
    }

    fn needs(&self) -> crate::delivery::engine::model::FieldSet {
        use crate::delivery::engine::model::SnapField::*;
        crate::delivery::engine::model::FieldSet::of(&[
            State,
            Draft,
            Head,
            Base,
            Meta,
            Checks,
            Mergeability,
            Reviews,
            Threads,
            Conversation,
            Landing,
        ])
    }

    fn decide(
        &self,
        s: &PrSnapshot,
        marks: &[EngineMark],
        ctx: &RuleContext,
        now: OffsetDateTime,
    ) -> Decision {
        rule(s, marks, ctx, now)
    }
}

#[cfg(test)]
mod tests {
    use time::macros::datetime;
    use uuid::Uuid;

    use super::*;
    use crate::delivery::engine::decide::marks::REVIEWED_HEAD;
    use crate::delivery::engine::decide::tests::{NOW, ctx};
    use crate::delivery::engine::decide::{StackMember, TaskLink};
    use crate::delivery::engine::model::{Access, Review, Thread};
    use crate::delivery::engine::review::tests::{comment, person, snapshot};

    /// Open PR #7, CI passing, approved on its head by someone else.
    fn clean() -> PrSnapshot {
        let mut s = snapshot("aaaaaaaa1");
        s.reviews.items.push(Review {
            id: None,
            reviewer: person("rev", false),
            access: Access::Collaborator,
            verdict: Verdict::Approved,
            head_sha: Some("aaaaaaaa1".into()),
            submitted_at: Some(datetime!(2026-12-09 10:00 UTC)),
            comments: Some(0),
        });
        s
    }

    fn act(d: Decision) -> Action {
        match d {
            Decision::Act(a) => a,
            other => panic!("expected an action, got {other:?}"),
        }
    }

    #[test]
    fn a_recorded_cap_without_a_comment_is_not_clean() {
        // The old poller recorded the cap but could not post its comment (no write
        // credential, or the post failed): the PR is not clean.
        let cap = EngineMark {
            key: crate::store::PrKey {
                forge: "github".into(),
                host: "github.com".into(),
                repo_path: "acme/web".into(),
                number: 7,
            },
            head_sha: "aaaaaaaa1".into(),
            rule: "review_round".into(),
            detail: serde_json::json!({ CAP_REACHED: true }),
            created_at: NOW,
        };
        assert_eq!(
            unclean(&clean(), &[cap], &ctx(TaskStatus::Claimed)).as_deref(),
            Some("the review cap was reached on PR #7")
        );
    }

    #[test]
    fn a_change_request_the_reviewer_approved_over_does_not_block() {
        // The reviews hold every round: "rev" asked for changes on an earlier head, then
        // approved this one. Only the standing verdict counts.
        let mut s = clean();
        s.reviews.items.insert(
            0,
            Review {
                id: None,
                reviewer: person("rev", false),
                access: Access::Collaborator,
                verdict: Verdict::ChangesRequested,
                head_sha: Some("0ld00000".into()),
                submitted_at: Some(datetime!(2026-12-09 09:00 UTC)),
                comments: Some(1),
            },
        );
        assert_eq!(unclean(&s, &[], &ctx(TaskStatus::Claimed)), None);
        // The other way round, the change request stands.
        s.reviews.items[0].submitted_at = Some(datetime!(2026-12-09 11:00 UTC));
        s.reviews.items.swap(0, 1);
        assert_eq!(
            unclean(&s, &[], &ctx(TaskStatus::Claimed)).as_deref(),
            Some("a reviewer asked for changes on PR #7")
        );

        // With reviews left unread, a change request could stand among them.
        let mut partial = clean();
        partial.reviews.complete = false;
        assert_eq!(
            unclean(&partial, &[], &ctx(TaskStatus::Claimed)).as_deref(),
            Some("not every review on PR #7 was read")
        );
    }

    #[test]
    fn the_recorded_parent_ranks_first_on_a_reused_branch() {
        // Child #9 merged into feat/p through its recorded parent #5 (merged); a new open #12
        // was opened later on the reused branch feat/p. The chain follows #5, so the child's
        // work landed with #5's merge, not "waiting on #12".
        let mut child = snapshot("cccccccc3");
        child.change.number = 9;
        child.change.state = CrState::Merged;
        child.change.source_branch = "feat/c".into();
        child.change.target_branch = "feat/p".into();
        child.change.merged_at = Some(datetime!(2026-12-09 09:00 UTC));
        let mut old = snapshot("aaaaaaaa1");
        old.change.number = 5;
        old.change.state = CrState::Merged;
        old.change.source_branch = "feat/p".into();
        old.change.target_branch = "main".into();
        old.change.merge_commit_sha = Some("m5".into());
        old.change.merged_at = Some(datetime!(2026-12-09 10:00 UTC));
        let mut new = snapshot("bbbbbbbb2");
        new.change.number = 12;
        new.change.source_branch = "feat/p".into();
        new.change.target_branch = "main".into();
        let all = [old.clone(), new];
        let recorded = |n: i64| (n == 9).then_some(5);
        let chain = parent_chain(&child, &all, &recorded);
        assert_eq!(chain[0].change.number, 5);
        assert_eq!(
            landing_commit(&child, &chain).map(|l| l.sha),
            Ok(Some("m5".to_string()))
        );
        // Without the record, the open PR on the branch ranks first (the child waits on it).
        let chain = parent_chain(&child, &all, &|_| None);
        assert_eq!(chain[0].change.number, 12);
    }

    #[test]
    fn a_request_is_pending_only_for_this_head_until_it_is_reviewed_or_carried() {
        // Head aaaaaaaa1 is current; 0ld00000 the earlier head.
        let codex = |sha: &str, at: OffsetDateTime| Review {
            id: None,
            reviewer: person("chatgpt-codex-connector[bot]", true),
            access: Access::None,
            verdict: Verdict::Commented,
            head_sha: Some(sha.into()),
            submitted_at: Some(at),
            comments: Some(0),
        };
        let request = |at| comment("c1", person("octo", false), "@codex review", at);
        let carried = || EngineMark {
            key: crate::store::PrKey {
                forge: "github".into(),
                host: "github.com".into(),
                repo_path: "acme/web".into(),
                number: 7,
            },
            head_sha: "aaaaaaaa1".into(),
            rule: "review_round".into(),
            detail: serde_json::json!({ REVIEWED_HEAD: "aaaaaaaa1", "patch_hash": "h" }),
            created_at: NOW,
        };
        let t = |m| datetime!(2026-12-09 10:00 UTC) + time::Duration::minutes(m);
        let pending = Some("a review request on PR #7 is not answered yet");
        // (case, request at, Codex round (head, at), carried mark, pending?)
        type Case<'a> = (
            &'a str,
            Option<i64>,
            Option<(&'a str, i64)>,
            bool,
            Option<&'a str>,
        );
        let cases: [Case; 5] = [
            (
                "request on A answered, then a rebase-only push to B",
                Some(1),
                Some(("0ld00000", 2)),
                true,
                None,
            ),
            (
                "request on B unanswered, a late review of A",
                Some(5),
                Some(("0ld00000", 10)),
                false,
                pending,
            ),
            (
                "request on B answered on B",
                Some(5),
                Some(("aaaaaaaa1", 10)),
                false,
                None,
            ),
            ("no request, B carries the review", None, None, true, None),
            (
                "A's review carried to B, then a new request on B",
                Some(5),
                Some(("0ld00000", 2)),
                true,
                pending,
            ),
        ];
        for (case, req, round, carry, want) in cases {
            let mut s = clean();
            if let Some(m) = req {
                s.conversation.comments.push(request(t(m)));
            }
            if let Some((sha, m)) = round {
                s.reviews.items.push(codex(sha, t(m)));
            }
            let marks = if carry { vec![carried()] } else { vec![] };
            let got = unclean(&s, &marks, &ctx(TaskStatus::Claimed));
            if want.is_some() {
                assert_eq!(got.as_deref(), want, "{case}");
            } else {
                assert_ne!(got.as_deref(), pending, "{case}");
            }
        }
    }

    #[test]
    fn axles_request_for_an_earlier_head_is_not_pending_on_this_one() {
        use crate::service::delivery::review_rounds::request_body;
        // PR #392's shape: Axle asked for head 0dd00000 (round 3), Codex answered it clean
        // there, then pushes moved the head to aaaaaaaa1 and nobody asked again.
        let t = |m| datetime!(2026-12-09 10:00 UTC) + time::Duration::minutes(m);
        let codex_on = |sha: &str, at| Review {
            id: None,
            reviewer: person("chatgpt-codex-connector[bot]", true),
            access: Access::None,
            verdict: Verdict::Commented,
            head_sha: Some(sha.into()),
            submitted_at: Some(at),
            comments: Some(0),
        };
        let asked_for = |head: &str, at| {
            comment(
                "c1",
                person("axle-app[bot]", true),
                &request_body("@codex review", "mario", 3, 5, head, None),
                at,
            )
        };
        let c = ctx(TaskStatus::Claimed);
        let pending = Some("a review request on PR #7 is not answered yet");
        let no_review = Some("PR #7 has no review on head aaaaaaa");
        // Only Codex reviews: no human approval on the head.
        let mut base = clean();
        base.reviews.items.clear();

        // Answered on the old head, then a push: no review on the new head, not pending.
        let mut answered = base.clone();
        answered
            .conversation
            .comments
            .push(asked_for("0dd00000", t(1)));
        answered.reviews.items.push(codex_on("0dd00000", t(2)));
        assert_eq!(unclean(&answered, &[], &c).as_deref(), no_review);

        // Never answered on the old head, then a push: still not this head's request.
        let mut unanswered_old = base.clone();
        unanswered_old
            .conversation
            .comments
            .push(asked_for("0dd00000", t(1)));
        assert_eq!(unclean(&unanswered_old, &[], &c).as_deref(), no_review);

        // A request naming this head, unanswered: pending, as before.
        let mut this_head = base.clone();
        this_head
            .conversation
            .comments
            .push(asked_for("aaaaaaaa1", t(1)));
        this_head.reviews.items.push(codex_on("0dd00000", t(2)));
        assert_eq!(unclean(&this_head, &[], &c).as_deref(), pending);
        // Answered on this head: clean.
        this_head.reviews.items.push(codex_on("aaaaaaaa1", t(3)));
        assert_eq!(unclean(&this_head, &[], &c), None);

        // A manual request names no head: answered only on this head, as before.
        let mut manual = base.clone();
        manual.conversation.comments.push(comment(
            "c2",
            person("octo", false),
            "@codex review",
            t(1),
        ));
        manual.reviews.items.push(codex_on("0dd00000", t(2)));
        assert_eq!(unclean(&manual, &[], &c).as_deref(), pending);

        // A pure rebase: the old head had this patch when Axle asked, and Codex has not
        // answered there yet. The request still stands for this head, approval or not.
        use super::super::review_round::{PATCH_HEAD, PATCH_MARK, PATCH_SEQ, PATCH_TARGET};
        let patch = |hash: &str| EngineMark {
            key: crate::store::PrKey {
                forge: "github".into(),
                host: "github.com".into(),
                repo_path: "acme/web".into(),
                number: 7,
            },
            head_sha: "0dd00000".into(),
            rule: format!("{PATCH_MARK}#0"),
            detail: serde_json::json!({
                PATCH_HEAD: "0dd00000",
                PATCH_TARGET: "main",
                "patch_hash": hash,
                PATCH_SEQ: 0,
            }),
            created_at: t(0),
        };
        let mut rebased = clean();
        rebased.change.patch_hash = Some("h".into());
        rebased
            .conversation
            .comments
            .push(asked_for("0dd00000", t(1)));
        assert_eq!(unclean(&rebased, &[patch("h")], &c).as_deref(), pending);
        // Another patch on the old head: not this head's request.
        assert_eq!(unclean(&rebased, &[patch("x")], &c), None);
        // Answered on the old head: closed there; the head stands on its own reviews.
        rebased.reviews.items.push(codex_on("0dd00000", t(2)));
        assert_eq!(unclean(&rebased, &[patch("h")], &c), None);

        // The old head's request does not hide a new one for this head.
        let mut both = answered.clone();
        let mut again = asked_for("aaaaaaaa1", t(5));
        again.id = "c3".into();
        both.conversation.comments.push(again);
        assert_eq!(unclean(&both, &[], &c).as_deref(), pending);
    }

    #[test]
    fn a_carried_review_counts_only_in_the_patch_context_it_was_carried_in() {
        use super::super::review_round::{CARRIED_HASH, CARRIED_TARGET, CARRY_MARK};
        // No review on the head but a review carried to it (against main, patch h).
        let mut s = clean();
        s.reviews.items.clear();
        s.change.target_branch = "main".into();
        s.change.patch_hash = Some("h".into());
        let carry = EngineMark {
            key: crate::store::PrKey {
                forge: "github".into(),
                host: "github.com".into(),
                repo_path: "acme/web".into(),
                number: 7,
            },
            head_sha: "aaaaaaaa1".into(),
            rule: format!("{CARRY_MARK}#0"),
            detail: serde_json::json!({
                REVIEWED_HEAD: "aaaaaaaa1",
                "carried_from": "0ld00000",
                CARRIED_TARGET: "main",
                CARRIED_HASH: "h",
            }),
            created_at: NOW,
        };
        let ctx = ctx(TaskStatus::Claimed);
        let marks = vec![carry];
        assert_eq!(unclean(&s, &marks, &ctx), None);
        let no_review = Some("PR #7 has no review on head aaaaaaa".to_string());
        // Retargeted without a push: another base, another patch.
        let mut retargeted = s.clone();
        retargeted.change.target_branch = "dev".into();
        retargeted.change.patch_hash = Some("x".into());
        assert_eq!(unclean(&retargeted, &marks, &ctx), no_review);
        // The patch unknown in the current context.
        let mut unknown = s.clone();
        unknown.change.patch_hash = None;
        assert_eq!(unclean(&unknown, &marks, &ctx), no_review);
    }

    #[test]
    fn a_late_review_of_an_earlier_head_does_not_answer_this_heads_request() {
        // A request at 10:05 for head aaaa; Codex's review of the earlier head 0ld0000 lands
        // at 10:10. The request is still pending: aaaa has no round after it.
        let mut s = clean();
        s.conversation.comments.push(comment(
            "c1",
            person("octo", false),
            "@codex review",
            datetime!(2026-12-09 10:05 UTC),
        ));
        s.reviews.items.push(Review {
            id: None,
            reviewer: person("chatgpt-codex-connector[bot]", true),
            access: Access::None,
            verdict: Verdict::Commented,
            head_sha: Some("0ld00000".into()),
            submitted_at: Some(datetime!(2026-12-09 10:10 UTC)),
            comments: Some(0),
        });
        assert_eq!(
            unclean(&s, &[], &ctx(TaskStatus::Claimed)).as_deref(),
            Some("a review request on PR #7 is not answered yet")
        );
    }

    #[test]
    fn a_request_posted_by_the_app_is_pending() {
        // Axle's `@codex review`, posted by the GitHub App (a bot account), is not answered
        // yet: the PR is not clean.
        let mut s = clean();
        s.conversation.comments.push(comment(
            "c1",
            person("axle-app[bot]", true),
            "@codex review",
            datetime!(2026-12-09 10:05 UTC),
        ));
        assert_eq!(
            unclean(&s, &[], &ctx(TaskStatus::Claimed)).as_deref(),
            Some("a review request on PR #7 is not answered yet")
        );
    }

    #[test]
    fn a_recorded_request_past_the_conversation_read_stays_pending() {
        // Axle's request for head aaaaaaaa1 is older than the latest comments read, so the
        // snapshot does not show it (conversation incomplete). A human approval on the head
        // does not make the PR clean while the recorded request is unanswered.
        let mark = |detail: serde_json::Value| EngineMark {
            key: crate::store::PrKey {
                forge: "github".into(),
                host: "github.com".into(),
                repo_path: "acme/web".into(),
                number: 7,
            },
            head_sha: "aaaaaaaa1".into(),
            rule: "review_round".into(),
            detail,
            created_at: NOW,
        };
        let codex_on = |sha: &str| Review {
            id: None,
            reviewer: person("chatgpt-codex-connector[bot]", true),
            access: Access::None,
            verdict: Verdict::Commented,
            head_sha: Some(sha.into()),
            submitted_at: Some(datetime!(2026-12-09 10:30 UTC)),
            comments: Some(0),
        };
        let pending = Some("a review request on PR #7 is not answered yet");
        let mut s = clean();
        s.conversation.complete = false;
        let c = ctx(TaskStatus::Claimed);
        // The old poller's `requested_head` (no time), as `virtual_marks` carries it.
        let legacy = mark(serde_json::json!({ REQUESTED_HEAD: "aaaaaaaa1" }));
        assert_eq!(
            unclean(&s, std::slice::from_ref(&legacy), &c).as_deref(),
            pending
        );
        assert!(
            !matches!(
                rule(&s, std::slice::from_ref(&legacy), &c, NOW),
                Decision::Act(_)
            ),
            "no completion while the recorded request is pending"
        );
        // Without the mark the same snapshot completes: the mark is what holds it.
        assert!(matches!(rule(&s, &[], &c, NOW), Decision::Act(_)));
        // A request recorded with its time.
        let timed =
            mark(serde_json::json!({ REQUESTED_HEAD: "aaaaaaaa1", AT: "2026-12-09T10:05:00Z" }));
        assert_eq!(
            unclean(&s, std::slice::from_ref(&timed), &c).as_deref(),
            pending
        );
        // A request for another head is not this head's.
        let other = mark(serde_json::json!({ REQUESTED_HEAD: "0ld00000" }));
        assert_eq!(unclean(&s, &[other], &c), None);
        // Codex's round on the head answers both.
        let mut answered = s.clone();
        answered.reviews.items.push(codex_on("aaaaaaaa1"));
        assert_eq!(unclean(&answered, &[legacy], &c), None);
        assert_eq!(unclean(&answered, std::slice::from_ref(&timed), &c), None);
        // A round on an earlier head answers neither.
        let mut late = s.clone();
        late.reviews.items.push(codex_on("0ld00000"));
        assert_eq!(unclean(&late, &[timed], &c).as_deref(), pending);
    }

    #[test]
    fn auto_complete_clean_from_top_pr() {
        let a = act(rule(&clean(), &[], &ctx(TaskStatus::Claimed), NOW));
        assert_eq!(
            a.kind,
            ActionKind::CompleteClean {
                prs: vec![7],
                heads: vec!["aaaaaaaa1".into()],
                repos: vec!["acme/web".into()],
            }
        );
        assert!(a.idempotency_key.ends_with(":clean@aaaaaaaa1"));
        // Completed before (since reopened), same head: a new key, so the finished first
        // completion does not stand for this one.
        let done_at = datetime!(2026-12-09 10:30 UTC);
        let mut c = ctx(TaskStatus::Claimed);
        c.task = c.task.as_ref().map(|t| TaskLink {
            completed_at: Some(done_at),
            ..t.clone()
        });
        let again = act(rule(&clean(), &[], &c, NOW));
        assert_eq!(
            again.idempotency_key,
            format!("{}:after:{}", a.idempotency_key, done_at.unix_timestamp())
        );
    }

    #[test]
    fn auto_complete_other_pr_skips() {
        let mut top = clean();
        top.change.number = 8;
        let stack = [
            StackMember {
                repo: "acme/web".into(),
                number: 7,
                parents: vec![],
                snapshot: Some(clean()),
                marks: vec![],
            },
            StackMember {
                repo: "acme/web".into(),
                number: 8,
                parents: vec![],
                snapshot: Some(top.clone()),
                marks: vec![],
            },
        ];
        let c = RuleContext {
            stack: &stack,
            ..ctx(TaskStatus::Claimed)
        };
        assert_eq!(
            rule(&clean(), &[], &c, NOW).reason(),
            "the task completes from its top open PR #8"
        );
        let a = act(rule(&top, &[], &c, NOW));
        assert_eq!(
            a.kind,
            ActionKind::CompleteClean {
                prs: vec![7, 8],
                heads: vec!["aaaaaaaa1".into(), "aaaaaaaa1".into()],
                repos: vec!["acme/web".into(), "acme/web".into()],
            }
        );
    }

    #[test]
    fn auto_complete_counts_a_siblings_carried_review() {
        use crate::store::EngineMark;
        // #7 (lower) has no review on its head: it was carried there after a rebase-only push.
        let lower = snapshot("aaaaaaaa1");
        let mut top = clean();
        top.change.number = 8;
        top.change.head_sha = "bbbbbbbb2".into();
        top.reviews.items[0].head_sha = Some("bbbbbbbb2".into());
        let carried = EngineMark {
            key: lower.key(),
            head_sha: "aaaaaaaa1".into(),
            rule: "review_round".into(),
            detail: serde_json::json!({ REVIEWED_HEAD: "aaaaaaaa1", "patch_hash": "h" }),
            created_at: NOW,
        };
        let stack = |marks: Vec<EngineMark>| {
            [
                StackMember {
                    repo: "acme/web".into(),
                    number: 7,
                    parents: vec![],
                    snapshot: Some(lower.clone()),
                    marks,
                },
                StackMember {
                    repo: "acme/web".into(),
                    number: 8,
                    parents: vec![],
                    snapshot: Some(top.clone()),
                    marks: vec![],
                },
            ]
        };
        let without = stack(vec![]);
        let c = RuleContext {
            stack: &without,
            ..ctx(TaskStatus::Claimed)
        };
        assert_eq!(
            rule(&top, &[], &c, NOW).reason(),
            "not clean: PR #7 has no review on head aaaaaaa"
        );
        let with = stack(vec![carried]);
        let c = RuleContext {
            stack: &with,
            ..ctx(TaskStatus::Claimed)
        };
        let a = act(rule(&top, &[], &c, NOW));
        assert_eq!(
            a.kind,
            ActionKind::CompleteClean {
                prs: vec![7, 8],
                heads: vec!["aaaaaaaa1".into(), "bbbbbbbb2".into()],
                repos: vec!["acme/web".into(), "acme/web".into()],
            }
        );
    }

    #[test]
    fn auto_complete_not_clean_names_why() {
        let mut s = clean();
        s.checks.rollup = CheckRollup::Pending;
        assert_eq!(
            rule(&s, &[], &ctx(TaskStatus::Claimed), NOW).reason(),
            "not clean: CI is pending on PR #7 at aaaaaaa"
        );
        let unreviewed = snapshot("aaaaaaaa1");
        assert_eq!(
            rule(&unreviewed, &[], &ctx(TaskStatus::Claimed), NOW).reason(),
            "not clean: PR #7 has no review on head aaaaaaa"
        );
        let mut threads = clean();
        threads.threads.items.push(Thread {
            last: None,
            replies: Vec::new(),
            number: None,
            repliers: Vec::new(),
            resolved: false,
            outdated: true,
            side: None,
            path: None,
            line: None,
            first: None,
        });
        assert_eq!(
            rule(&threads, &[], &ctx(TaskStatus::Claimed), NOW).reason(),
            "not clean: PR #7 has 1 unresolved review thread(s)"
        );
    }

    #[test]
    fn auto_complete_merged_stack() {
        let mut s = snapshot("aaaaaaaa1");
        s.change.state = CrState::Merged;
        s.change.merge_commit_sha = Some("mmmmmmmm1".into());
        let a = act(rule(&s, &[], &ctx(TaskStatus::Blocked), NOW));
        assert_eq!(
            a.kind,
            ActionKind::CompleteMerged {
                number: 7,
                merge_sha: Some("mmmmmmmm1".into())
            }
        );
        assert!(a.idempotency_key.ends_with(":merged@mmmmmmmm1"));
        assert!(matches!(
            rule(&s, &[], &ctx(TaskStatus::Done), NOW),
            Decision::Satisfied { .. }
        ));
        s.change.target_branch = "release".into();
        assert_eq!(
            rule(&s, &[], &ctx(TaskStatus::Claimed), NOW).reason(),
            "merged into `release`, not the default branch"
        );
    }

    /// `ctx(status)` for a parent with `n` live subtasks.
    fn parent(status: TaskStatus, n: usize) -> RuleContext<'static> {
        let mut c = ctx(status);
        c.task = c.task.as_ref().map(|t| TaskLink {
            live_children: n,
            ..t.clone()
        });
        c
    }

    #[test]
    fn a_parent_with_live_subtasks_is_not_completed_from_a_clean_pr() {
        // axl-212087ef: a clean PR on a parent whose subtask is still live leaves it claimed.
        let d = rule(&clean(), &[], &parent(TaskStatus::Claimed, 1), NOW);
        assert!(matches!(d, Decision::Skip { .. }), "{d:?}");
        assert!(d.reason().contains("1 subtask(s) not done or cancelled"));
        // Once every subtask is done or cancelled, the clean PR completes it.
        let a = act(rule(&clean(), &[], &parent(TaskStatus::Claimed, 0), NOW));
        assert!(matches!(a.kind, ActionKind::CompleteClean { .. }));
    }

    #[test]
    fn pending_specs_hold_a_clean_stack_but_not_a_merge() {
        let mut c = ctx(TaskStatus::Claimed);
        let why = "spec `login` is fail at aaaaaaaa1";
        c.task = c.task.as_ref().map(|t| TaskLink {
            specs_pending: Some(why.into()),
            ..t.clone()
        });
        let d = rule(&clean(), &[], &c, NOW);
        assert!(matches!(d, Decision::Skip { .. }), "{d:?}");
        assert_eq!(d.reason(), why);
        // An unclean stack says so first.
        let mut draft = clean();
        draft.change.draft = true;
        assert!(rule(&draft, &[], &c, NOW).reason().starts_with("not clean"));
        // The owner's merge completes the task whatever its specs.
        let mut merged = snapshot("aaaaaaaa1");
        merged.change.state = CrState::Merged;
        merged.change.merge_commit_sha = Some("mmmmmmmm1".into());
        let a = act(rule(&merged, &[], &c, NOW));
        assert!(matches!(a.kind, ActionKind::CompleteMerged { .. }));
    }

    #[test]
    fn a_parent_with_live_subtasks_is_not_completed_from_a_merged_pr() {
        let mut s = snapshot("aaaaaaaa1");
        s.change.state = CrState::Merged;
        s.change.merge_commit_sha = Some("mmmmmmmm1".into());
        for status in [TaskStatus::Claimed, TaskStatus::Blocked] {
            let d = rule(&s, &[], &parent(status, 2), NOW);
            assert!(matches!(d, Decision::Skip { .. }), "{d:?}");
            assert!(d.reason().contains("2 subtask(s) not done or cancelled"));
            let a = act(rule(&s, &[], &parent(status, 0), NOW));
            assert!(matches!(
                a.kind,
                ActionKind::CompleteMerged { number: 7, .. }
            ));
        }
        // An already delivering parent (it follows its delivering children) stays satisfied.
        assert!(matches!(
            rule(&s, &[], &parent(TaskStatus::Delivering, 1), NOW),
            Decision::Satisfied { .. }
        ));
    }

    #[test]
    fn same_number_in_another_repo_is_a_sibling() {
        // acme/web#7 merged; acme/api#7 of the same task is still open: the merge does not
        // complete the task, and the open api#7 (not web#7) is the top open PR.
        let mut web = snapshot("aaaaaaaa1");
        web.change.state = CrState::Merged;
        web.change.merge_commit_sha = Some("mmmmmmmm1".into());
        let mut api = snapshot("bbbbbbbb2");
        api.repo.path = "acme/api".into();
        let stack = [
            StackMember {
                repo: "acme/web".into(),
                number: 7,
                parents: vec![],
                snapshot: Some(web.clone()),
                marks: vec![],
            },
            StackMember {
                repo: "acme/api".into(),
                number: 7,
                parents: vec![],
                snapshot: Some(api.clone()),
                marks: vec![],
            },
        ];
        let c = RuleContext {
            stack: &stack,
            ..ctx(TaskStatus::Claimed)
        };
        assert_eq!(
            rule(&web, &[], &c, NOW).reason(),
            "PR #7 of the task's stack is still open"
        );
        // From web#7's side the top open PR is api#7 (another PR, though the same number).
        let mut open_web = clean();
        open_web.change.number = 7;
        let stack = [
            StackMember {
                repo: "acme/web".into(),
                number: 7,
                parents: vec![],
                snapshot: Some(open_web.clone()),
                marks: vec![],
            },
            StackMember {
                repo: "acme/api".into(),
                number: 7,
                parents: vec![],
                snapshot: Some(api),
                marks: vec![],
            },
        ];
        let c = RuleContext {
            stack: &stack,
            ..ctx(TaskStatus::Claimed)
        };
        assert_eq!(
            rule(&open_web, &[], &c, NOW).reason(),
            "the task completes from its top open PR #7"
        );
    }

    #[test]
    fn reopen_on_new_threads() {
        let mut s = clean();
        let mut c = comment(
            "t1",
            person("rev", false),
            "fix this",
            datetime!(2026-12-09 11:00 UTC),
        );
        c.created_at = datetime!(2026-12-09 11:00 UTC);
        s.threads.items.push(Thread {
            last: None,
            replies: Vec::new(),
            number: None,
            repliers: Vec::new(),
            resolved: false,
            outdated: false,
            side: None,
            path: None,
            line: None,
            first: Some(c),
        });
        let mut ctx = ctx(TaskStatus::Delivering);
        ctx.task = Some(TaskLink {
            completed_at: Some(datetime!(2026-12-09 10:30 UTC)),
            stage: Some(DeliveryStage::InPr),
            ..ctx.task.unwrap()
        });
        let a = act(rule(&s, &[], &ctx, NOW));
        assert_eq!(
            a.kind,
            ActionKind::ReopenTask(ReopenFindings {
                names: vec!["a review thread".into()],
                completed_at: Some(datetime!(2026-12-09 10:30 UTC)),
                ..ReopenFindings::after_completion(1)
            })
        );
        // Past Merged nothing reopens.
        ctx.task = Some(TaskLink {
            stage: Some(DeliveryStage::Merged),
            ..ctx.task.unwrap()
        });
        assert_eq!(
            rule(&s, &[], &ctx, NOW).reason(),
            "task is past Merged; review findings no longer reopen it"
        );
    }

    /// An unresolved thread `id` on `src/app.rs:line`, opened at `at`, with a link.
    fn open_thread(id: &str, line: i64, at: OffsetDateTime) -> Thread {
        let mut c = comment(id, person("rev", false), "fix this", at);
        c.created_at = at;
        c.url = Some(format!(
            "https://github.com/acme/web/pull/7#discussion_{id}"
        ));
        Thread {
            last: None,
            replies: Vec::new(),
            number: None,
            repliers: Vec::new(),
            resolved: false,
            outdated: false,
            side: Some("RIGHT".into()),
            path: Some("src/app.rs".into()),
            line: Some(line),
            first: Some(c),
        }
    }

    /// axl-ebedff7f: a finding raised again on a resolved thread's unchanged line (same
    /// path, side, line, title and author, neither outdated, Axle's request in between) is
    /// re-raised: it does not block completion or reopen a delivering task, and a new
    /// finding next to it still blocks.
    #[test]
    fn a_re_raised_thread_does_not_block() {
        use crate::service::delivery::review_rounds::request_body;
        let mut s = clean();
        let mut settled = open_thread("t1", 12, datetime!(2026-12-09 10:00 UTC));
        settled.resolved = true;
        let again = open_thread("t2", 12, datetime!(2026-12-09 10:20 UTC));
        s.threads.items.extend([settled, again]);
        // Without Axle's record in between, the earlier thread may have been resolved after
        // the new one was opened: it blocks.
        assert_eq!(
            unclean(&s, &[], &ctx(TaskStatus::Claimed)).as_deref(),
            Some("PR #7 has 1 unresolved review thread(s)")
        );
        // A request for round 2 at 10:10, which Codex answered on the head at 10:15.
        s.conversation.comments.push(comment(
            "c1",
            person("axle-app[bot]", true),
            &request_body("@codex review", "mario", 2, 5, "aaaaaaaa1", None),
            datetime!(2026-12-09 10:10 UTC),
        ));
        s.reviews.items.push(Review {
            id: None,
            reviewer: person("chatgpt-codex-connector[bot]", true),
            access: Access::None,
            verdict: Verdict::Commented,
            head_sha: Some("aaaaaaaa1".into()),
            submitted_at: Some(datetime!(2026-12-09 10:15 UTC)),
            comments: Some(1),
        });
        // A request comment the engine has no record of posting (a hand-copied one) proves
        // nothing: the thread still blocks and still reopens.
        assert_eq!(
            unclean(&s, &[], &ctx(TaskStatus::Claimed)).as_deref(),
            Some("PR #7 has 1 unresolved review thread(s)")
        );
        let c = delivering_at(datetime!(2026-12-09 10:30 UTC));
        assert!(matches!(rule(&s, &[], &c, NOW), Decision::Act(_)));
        // The engine's record of its post, with t1 resolved in the read it decided on, does.
        use crate::delivery::engine::model::posted_mark;
        let posted = [posted_mark(
            "aaaaaaaa1",
            datetime!(2026-12-09 10:10:02 UTC),
            &["t1"],
        )];
        assert_eq!(unclean(&s, &posted, &ctx(TaskStatus::Claimed)), None);
        assert!(!matches!(rule(&s, &posted, &c, NOW), Decision::Act(_)));
        // A record without t1 resolved (it was outdated then, and current again since), or
        // one not between the two threads, proves nothing, whatever the conversation shows.
        let outdated = [posted_mark(
            "aaaaaaaa1",
            datetime!(2026-12-09 10:10 UTC),
            &[],
        )];
        assert!(unclean(&s, &outdated, &ctx(TaskStatus::Claimed)).is_some());
        let late = [posted_mark(
            "aaaaaaaa1",
            datetime!(2026-12-09 10:25 UTC),
            &["t1"],
        )];
        assert!(unclean(&s, &late, &ctx(TaskStatus::Claimed)).is_some());
        let mut fresh = s.clone();
        fresh
            .threads
            .items
            .push(open_thread("t3", 40, datetime!(2026-12-09 10:20 UTC)));
        assert_eq!(
            unclean(&fresh, &posted, &ctx(TaskStatus::Claimed)).as_deref(),
            Some("PR #7 has 1 unresolved review thread(s) (and 1 re-raised)")
        );
    }

    /// A delivering task (In PR) completed at `done_at`.
    fn delivering_at(done_at: OffsetDateTime) -> RuleContext<'static> {
        let mut c = ctx(TaskStatus::Delivering);
        c.task = Some(TaskLink {
            completed_at: Some(done_at),
            stage: Some(DeliveryStage::InPr),
            ..c.task.unwrap()
        });
        c
    }

    /// axl-02087c0b: the agent completed the task itself (`task_complete`, so `unclean`
    /// never ran) while a thread was already open. The thread predates the completion, and
    /// the task still goes back to claimed, the note naming the thread.
    #[test]
    fn reopen_on_threads_open_before_the_completion() {
        let mut s = clean();
        s.threads
            .items
            .push(open_thread("t1", 12, datetime!(2026-12-09 10:00 UTC)));
        let c = delivering_at(datetime!(2026-12-09 10:30 UTC));
        let a = act(rule(&s, &[], &c, NOW));
        assert_eq!(
            a.kind,
            ActionKind::ReopenTask(ReopenFindings {
                threads: 1,
                preexisting: 1,
                names: vec![
                    "`src/app.rs:12` (https://github.com/acme/web/pull/7#discussion_t1)".into()
                ],
                completed_at: Some(datetime!(2026-12-09 10:30 UTC)),
            })
        );
        assert_eq!(
            a.reason,
            "1 unresolved review thread(s) on PR #7 already open at the completion: back to \
             claimed"
        );
        // A resolved or outdated thread does not reopen (as for threads opened after the
        // completion); the outdated one still keeps the stack from counting as clean.
        let mut settled = clean();
        let mut done = open_thread("t1", 12, datetime!(2026-12-09 10:00 UTC));
        done.resolved = true;
        let mut moved = open_thread("t2", 14, datetime!(2026-12-09 10:00 UTC));
        moved.outdated = true;
        settled.threads.items.extend([done, moved]);
        assert_eq!(
            rule(&settled, &[], &c, NOW).reason(),
            "task is delivering with no new findings; the stack is not clean: PR #7 has 1 \
             unresolved review thread(s)"
        );
        // A thread list not read in full does not reopen on its own (a PR with more threads
        // than Axle reads could never stay completed); the stack is still not clean.
        let mut partial = clean();
        partial.threads.complete = false;
        assert!(matches!(
            rule(&partial, &[], &c, NOW),
            Decision::Skip { .. }
        ));
        // An unresolved thread among those read still reopens, the list partial or not.
        let mut partial_open = s.clone();
        partial_open.threads.complete = false;
        assert!(matches!(
            rule(&partial_open, &[], &c, NOW),
            Decision::Act(_)
        ));
        // A snapshot read before the completion may still show a thread the agent resolved
        // just before completing: an older thread reopens only on a later read.
        let mut stale = s.clone();
        stale.taken_at = datetime!(2026-12-09 10:15 UTC);
        assert!(matches!(rule(&stale, &[], &c, NOW), Decision::Skip { .. }));
        // What counts is when the forge read started, not when this PR's snapshot was made
        // from it: a page fetched at 10:15 and processed at 10:45 may predate a resolution
        // and a completion at 10:30.
        let mut late = s.clone();
        late.taken_at = datetime!(2026-12-09 10:45 UTC);
        late.read_started_at = Some(datetime!(2026-12-09 10:15 UTC));
        assert!(matches!(rule(&late, &[], &c, NOW), Decision::Skip { .. }));
        late.read_started_at = Some(datetime!(2026-12-09 10:35 UTC));
        assert!(matches!(rule(&late, &[], &c, NOW), Decision::Act(_)));
    }

    /// One completion, head and set of open threads key one reopen, so the same state does
    /// not reopen twice. A new completion, thread, head or PR is a new reopen.
    #[test]
    fn reopen_is_keyed_by_completion_head_and_thread_set() {
        let mut s = clean();
        s.threads
            .items
            .push(open_thread("t1", 12, datetime!(2026-12-09 10:00 UTC)));
        let c = delivering_at(datetime!(2026-12-09 10:30 UTC));
        let first = act(rule(&s, &[], &c, NOW));
        // Read again in the same completion, the same state: the same reopen.
        assert_eq!(
            first.idempotency_key,
            act(rule(&s, &[], &c, NOW)).idempotency_key
        );
        assert_eq!(
            first.idempotency_key,
            format!(
                "auto_complete:{}:reopen:github.com/acme/web#7@aaaaaaaa1:{}:{}",
                Uuid::nil(),
                datetime!(2026-12-09 10:30 UTC).unix_timestamp_nanos(),
                fingerprint(["t1"])
            )
        );
        // Completed again later with the thread still open (or resolved, then unresolved,
        // which the snapshot cannot tell apart): a new episode, so it reopens again.
        let again = act(rule(
            &s,
            &[],
            &delivering_at(datetime!(2026-12-09 11:30 UTC)),
            NOW,
        ));
        assert_ne!(first.idempotency_key, again.idempotency_key);
        // Thread order does not matter.
        let mut two = s.clone();
        two.threads
            .items
            .insert(0, open_thread("t0", 3, datetime!(2026-12-09 10:00 UTC)));
        let mut swapped = two.clone();
        swapped.threads.items.reverse();
        let k2 = act(rule(&two, &[], &c, NOW)).idempotency_key;
        assert_eq!(k2, act(rule(&swapped, &[], &c, NOW)).idempotency_key);
        // Another thread: a new set.
        assert_ne!(k2, first.idempotency_key);
        // Another PR of the task at the same head and threads: its own reopen.
        let mut other = s.clone();
        other.change.number = 8;
        assert_ne!(
            act(rule(&other, &[], &c, NOW)).idempotency_key,
            first.idempotency_key
        );
        // Another head: a new reopen.
        let mut pushed = s.clone();
        pushed.change.head_sha = "bbbbbbbb2".into();
        assert_ne!(
            act(rule(&pushed, &[], &c, NOW)).idempotency_key,
            first.idempotency_key
        );
    }

    /// Regression: threads opened after the completion reopen as before, said as new
    /// findings; with an older thread still open, both are counted.
    #[test]
    fn reopen_on_threads_opened_after_the_completion_is_unchanged() {
        let done_at = datetime!(2026-12-09 10:30 UTC);
        let mut s = clean();
        s.threads
            .items
            .push(open_thread("t2", 20, datetime!(2026-12-09 11:00 UTC)));
        let a = act(rule(&s, &[], &delivering_at(done_at), NOW));
        assert_eq!(
            a.kind,
            ActionKind::ReopenTask(ReopenFindings {
                names: vec![
                    "`src/app.rs:20` (https://github.com/acme/web/pull/7#discussion_t2)".into()
                ],
                completed_at: Some(done_at),
                ..ReopenFindings::after_completion(1)
            })
        );
        assert_eq!(
            a.reason,
            "1 unresolved review thread(s) on PR #7 opened after the completion at \
             2026-12-09T10:30:00Z: back to claimed"
        );
        s.threads
            .items
            .push(open_thread("t1", 12, datetime!(2026-12-09 10:00 UTC)));
        let a = act(rule(&s, &[], &delivering_at(done_at), NOW));
        let ActionKind::ReopenTask(f) = a.kind else {
            panic!("expected a reopen, got {:?}", a.kind);
        };
        assert_eq!((f.threads, f.preexisting), (2, 1));
    }

    #[test]
    fn auto_complete_done_task_not_clean_is_plain_skip() {
        let mut s = clean();
        s.checks.rollup = CheckRollup::Failing;
        let d = rule(&s, &[], &ctx(TaskStatus::Done), NOW);
        assert!(matches!(d, Decision::Skip { .. }), "{d:?}");
        assert_eq!(
            d.reason(),
            "task is done with no new findings; the stack is not clean: CI is failing on PR #7 at aaaaaaa"
        );
        assert!(matches!(
            rule(&clean(), &[], &ctx(TaskStatus::Done), NOW),
            Decision::Satisfied { .. }
        ));
    }

    #[test]
    fn auto_complete_off_skips() {
        let c = RuleContext {
            auto_complete: false,
            ..ctx(TaskStatus::Claimed)
        };
        assert_eq!(
            rule(&clean(), &[], &c, NOW).reason(),
            "delivery.auto_complete is off"
        );
    }

    /// The board's "Ready to merge" badge (`service::delivery::readiness`) reads the PR rows
    /// the projector writes from these same snapshots. Whenever this rule calls a PR clean,
    /// the badge says Ready: it may be stricter (it also wants GitHub's merge state
    /// `clean`), never looser.
    #[test]
    fn the_ready_badge_agrees_with_clean() {
        use crate::delivery::engine::project::{ci_of, review_state_of, row_snapshot};
        use crate::service::delivery::readiness::{Readiness, merge_readiness, tests::ready_pr};

        let c = ctx(TaskStatus::Claimed);
        // The marks the PR row keeps, as `rules::virtual_marks` reads them back: the head
        // Axle requested a round for, and the head a review was carried to.
        let head_of = |marks: &[EngineMark], key: &str| {
            marks.iter().find_map(|m| {
                m.detail
                    .get(key)
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
            })
        };
        let row = |s: &PrSnapshot, marks: &[EngineMark]| {
            let r = row_snapshot(s);
            let mut p = ready_pr(r.number);
            p.state = r.state;
            p.merged_at = r.merged_at;
            p.head_sha = Some(r.head_sha);
            p.base_ref = Some(r.base_ref);
            p.default_branch = r.default_branch;
            p.mergeable = r.mergeable;
            p.ci_state = ci_of(s).0;
            p.review_state = review_state_of(s);
            p.checked_at = Some(s.taken_at);
            let facts = crate::delivery::engine::project::review_facts(
                s,
                c.reviewer,
                c.review_blocking_severity,
            );
            p.review_marks.codex_commits = facts.codex_commits;
            p.review_marks.codex_clean_commits = facts.codex_clean_commits;
            p.review_marks.requested_head = head_of(marks, REQUESTED_HEAD);
            p.review_marks.diff_head = head_of(marks, REVIEWED_HEAD);
            p.review_marks.cap_reached = marks
                .iter()
                .any(|m| m.detail.get(CAP_REACHED) == Some(&serde_json::json!(true)));
            assert!(s.merge_queue.is_none(), "the fixtures are not queued");
            p
        };
        let mark = |detail: serde_json::Value| EngineMark {
            key: crate::store::PrKey {
                forge: "github".into(),
                host: "github.com".into(),
                repo_path: "acme/web".into(),
                number: 7,
            },
            head_sha: "aaaaaaaa1".into(),
            rule: "review_round".into(),
            detail,
            created_at: NOW,
        };
        let codex_on = |sha: &str, at: OffsetDateTime| Review {
            id: None,
            reviewer: person("chatgpt-codex-connector[bot]", true),
            access: Access::None,
            verdict: Verdict::Commented,
            head_sha: Some(sha.into()),
            submitted_at: Some(at),
            comments: Some(0),
        };
        let t = |m: i64| datetime!(2026-12-09 10:00 UTC) + time::Duration::minutes(m);

        let mut fixtures: Vec<(&str, PrSnapshot, Vec<EngineMark>)> = Vec::new();
        fixtures.push(("approved on its head", clean(), vec![]));
        let mut over = clean();
        over.reviews.items.insert(
            0,
            Review {
                id: None,
                reviewer: person("rev", false),
                access: Access::Collaborator,
                verdict: Verdict::ChangesRequested,
                head_sha: Some("0ld00000".into()),
                submitted_at: Some(t(-60)),
                comments: Some(1),
            },
        );
        fixtures.push(("a change request approved over", over, vec![]));
        let mut codex_only = snapshot("aaaaaaaa1");
        codex_only.reviews.items.push(codex_on("aaaaaaaa1", t(5)));
        fixtures.push(("a Codex round on its head", codex_only, vec![]));
        // #402: Codex answered with only its summary comment, so GitHub keeps no PR review.
        let mut summary_only = snapshot("aaaaaaaa1");
        summary_only.conversation.comments.push(comment(
            "c0",
            person("chatgpt-codex-connector[bot]", true),
            "Codex Review: Didn't find any major issues.\n\nReviewed commit: `aaaaaaaa1`",
            t(5),
        ));
        fixtures.push(("a Codex summary on its head only", summary_only, vec![]));
        // A summary that reports findings without review threads: not reviewed.
        let mut summary_findings = snapshot("aaaaaaaa1");
        summary_findings.conversation.comments.push(comment(
            "c0",
            person("chatgpt-codex-connector[bot]", true),
            "Codex Review: found issues.\n\n<!-- codex-review-state:v1 {\"code_review\": \
             {\"status\": \"completed\", \"commit_sha\": \"aaaaaaaa1\", \
             \"has_any_findings\": true}} -->",
            t(5),
        ));
        fixtures.push((
            "a Codex summary with findings on its head only",
            summary_findings,
            vec![],
        ));
        let mut answered = clean();
        answered.conversation.comments.push(comment(
            "c1",
            person("octo", false),
            "@codex review",
            t(5),
        ));
        answered.reviews.items.push(codex_on("aaaaaaaa1", t(10)));
        fixtures.push(("a request answered on its head", answered, vec![]));
        // A rebase-only push: the review of the earlier head is carried to this one.
        let mut carried = clean();
        carried.reviews.items[0].head_sha = Some("0ld00000".into());
        fixtures.push((
            "a review carried forward",
            carried,
            vec![mark(
                serde_json::json!({ REVIEWED_HEAD: "aaaaaaaa1", "patch_hash": "h" }),
            )],
        ));
        // Not clean: the rule and the badge both say so where the rows can tell.
        let mut failing = clean();
        failing.checks.rollup = CheckRollup::Failing;
        fixtures.push(("CI failing", failing, vec![]));
        let mut pending = clean();
        pending.checks.rollup = CheckRollup::Pending;
        fixtures.push(("CI pending", pending, vec![]));
        let mut conflict = clean();
        conflict.change.merge_state = MergeState::Conflict;
        fixtures.push(("conflicting", conflict, vec![]));
        let mut asked = clean();
        asked.reviews.items[0].verdict = Verdict::ChangesRequested;
        fixtures.push(("changes requested", asked, vec![]));
        fixtures.push((
            "the review cap",
            clean(),
            vec![mark(serde_json::json!({ CAP_REACHED: true }))],
        ));
        fixtures.push(("no review", snapshot("aaaaaaaa1"), vec![]));
        // A push after a Codex round: Axle asked for a round on the new head, none came yet.
        let mut pushed = clean();
        pushed.reviews.items.push(codex_on("0ld00000", t(5)));
        fixtures.push((
            "a requested round not answered",
            pushed,
            vec![mark(serde_json::json!({ REQUESTED_HEAD: "aaaaaaaa1" }))],
        ));
        // A draft, which GitHub also reports as a blocked merge state.
        let mut draft = clean();
        draft.change.draft = true;
        draft.change.merge_state = MergeState::Blocked;
        fixtures.push(("a draft", draft, vec![]));

        let mut clean_seen = 0;
        for (case, s, marks) in &fixtures {
            let ready = merge_readiness(&[row(s, marks)]);
            if unclean(s, marks, &c).is_none() {
                clean_seen += 1;
                assert_eq!(ready, Readiness::Ready, "{case}");
            } else if [
                "CI failing",
                "CI pending",
                "conflicting",
                "changes requested",
                "the review cap",
                "a requested round not answered",
                "a draft",
                "a Codex summary with findings on its head only",
            ]
            .contains(case)
            {
                assert!(matches!(ready, Readiness::NotReady(_)), "{case}: {ready:?}");
            }
        }
        assert_eq!(clean_seen, 6, "every clean fixture was checked");
        let words = |s: &PrSnapshot, marks: &[EngineMark]| match merge_readiness(&[row(s, marks)]) {
            Readiness::NotReady(r) => r.text(),
            other => format!("{other:?}"),
        };
        let (_, s, marks) = &fixtures[fixtures.len() - 2];
        assert_eq!(words(s, marks), "review pending");
        let (_, s, marks) = &fixtures[fixtures.len() - 1];
        assert_eq!(words(s, marks), "draft");

        // Stricter: the rule ignores GitHub's merge state beyond a conflict; the badge waits.
        for (state, want) in [
            (MergeState::Behind, "behind main"),
            (MergeState::Blocked, "merge blocked"),
            (MergeState::Unstable, "review pending"),
        ] {
            let mut s = clean();
            s.change.merge_state = state;
            assert_eq!(unclean(&s, &[], &c), None);
            match merge_readiness(&[row(&s, &[])]) {
                Readiness::NotReady(r) => assert_eq!(r.text(), want),
                other => panic!("{state:?}: {other:?}"),
            }
        }
    }
}
