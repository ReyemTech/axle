//! `auto_merge`: a delivering task's pull request that clears every gate is merged by Axle,
//! together with the stacked PRs above it that clear theirs (the "cleared prefix").
//!
//! **Modes.** `shadow` records what it would merge ("would merge #7, #8") as a skip and
//! sends nothing. `on` acts on the bottom PR: [`ActionKind::MergeStack`] when the cleared
//! run is one GitHub-registered stack (one request on its top PR merges it up to there),
//! else [`ActionKind::MergePr`] for the bottom alone; the next cleared PR is then merged on
//! a later pass, once it is the bottom (its head, and so its review, are unchanged). The
//! action is keyed by the top PR and every head, so each set of heads has one send. With
//! `on`, a delivering PR that does not clear a later gate gets a quiet note in its task's
//! thread, once per distinct reason ([`ActionKind::NoteAutoMergeBlocked`]).
//! A send that runs out of tries is not finished for good: the executor keeps it failed for
//! `execute::MAX_BACKOFF` (its reason starts with `execute::GAVE_UP_FOR_NOW`), and the same
//! heads are tried again once that cool-down passes, while the rule still decides them.
//!
//! **Per-PR gates**, in order; the first that fails is the PR's reason:
//! 1. `delivery.auto_merge` is not off, `delivery.auto_merge_paused` is off, and the PR
//!    carries no pause mark ([`PAUSE_MARK_RULE`]).
//! 2. The task is `delivering` and has no live subtasks.
//! 3. The PR is open, not a draft, and Axle's PR row shows the head the snapshot read.
//!    Already in the merge queue: satisfied. Removed from the queue at this head: not again.
//! 4. Proven review: clean as auto-complete reads it (`auto_complete::unclean`), and a clean
//!    round of the configured reviewer on the head, or one carried to it by a rebase-only
//!    push (the same patch; `review_round::carried_to`). A PR the queue removed is queued
//!    again once its new head passes, with no new round after a pure rebase.
//! 5. No main-red hold on the head, and main is not red.
//! 6. Low risk (`risk_tiers::classify` on its changed files).
//! 7. Not a release PR (`release-plz-*`), unless `delivery.auto_merge_release_prs`.
//! 8. GitHub's merge state is clean, or blocked (only a merge queue may hold it then; the
//!    merge checks the base has one before it sends anything).
//!
//! **The stack.** The bottom PR (its target is the default branch) decides for the stack:
//! the prefix is the bottom and each stacked child above it, in order, while each clears its
//! own gates. A child above the bottom is covered by the bottom's decision when every PR
//! below it clears; otherwise it waits on the first that does not.
//!
//! **Out of the queue.** With `on` (and nothing paused), a PR that sits in the merge queue,
//! whoever queued it, while review threads at or above `review.blocking_severity` are
//! unresolved on it (outdated ones and ones raised on an earlier head included; re-raised
//! ones not, as gate 4 reads them) is taken back out ([`ActionKind::DequeueBlocked`]), once
//! per head and set of threads. A clean round on a newer head does not settle an older
//! thread. The dequeue is recorded as Axle's own (as a pause's), so once the threads are
//! resolved the gates may queue it again at the same head.
//!
//! **Paused everywhere.** With `on` and `delivery.auto_merge_paused` on (set by the owner or
//! by the follow-up guard), a PR Axle queued itself (a request mark of this rule at its head,
//! and a queue entry made within [`DEQUEUE_MATCH_SLACK`] after that request) that still sits in
//! the merge queue is taken back out ([`ActionKind::DequeuePaused`]),
//! once per request. A PR someone else queued stays. The dequeue is recorded as Axle's own,
//! so once the pause is lifted the gates may queue it again at the same head.

use super::auto_complete::unclean;
use super::main_red::held_on;
use super::{
    Action, ActionKind, BlockingReviewThread, Decision, RuleContext, RuleId, TaskLink, fingerprint,
    pr_label, short,
};
use crate::delivery::engine::approval::{
    Judgement, LAPSED_WORDS, approval_of, judge as judge_approval, lapse_words,
};
use crate::delivery::engine::model::{CrState, MergeState, PrSnapshot, Thread};
use crate::delivery::engine::owner_merge;
use crate::delivery::engine::risk_tiers::{RiskTiers, Tier, classify};
use crate::domain::{Severity, TaskStatus};
use crate::store::EngineMark;

impl RuleId {
    pub const AUTO_MERGE: Self = Self("auto_merge");
}

/// The rule a per-PR pause mark is recorded under.
pub const PAUSE_MARK_RULE: &str = "auto_merge";
/// The pause mark's detail field: `{"paused": true}` stops auto-merge on the PR (any head),
/// a later mark with `{"paused": false}` lifts it. The latest mark wins.
pub const PAUSED: &str = "paused";
/// The rule a merge request's mark is recorded under, on the deciding PR's head: its run
/// (`up_to`, `heads` as `[number, head]` pairs, `evidence`, `stack`) and whether its audit
/// is recorded ([`AUDITED`]).
pub const REQUEST_MARK_RULE: &str = "auto_merge_request";
pub const AUDITED: &str = "audited";
/// Set on the request mark once its request put the PR in the merge queue (not on a
/// refusal or a merge): only such a request's entry is Axle's to take out under a pause.
pub const QUEUED: &str = "queued";
/// The request mark's identity, new each time a request opens the mark (a first request, or
/// a later one at the same head after the earlier was audited: a pause took the PR out of
/// the queue and a resume asked again). Every key derived from the request carries it, so
/// the later request's recovery is not read as the earlier one's. Older marks lack it.
pub const REQUEST_ID: &str = "request";
/// The request mark's async merge request (GitHub's UUID), once GitHub accepted it and it
/// was still being processed: a retry reads its result before sending again. Removed once
/// its result is read (or expired).
pub const REQUEST_UUID: &str = "uuid";
/// The merge method GitHub accepted for [`REQUEST_UUID`].
pub const REQUEST_METHOD: &str = "method";
/// How many times a retry read [`REQUEST_UUID`] still pending.
pub const PENDING_READS: &str = "pending_reads";
/// When the request opened the mark (RFC 3339, Axle's clock, whole microseconds): what its
/// audit wrote is at or after it, so an earlier request's audit at the same heads is not
/// read as this one's. Older marks lack it.
pub const REQUESTED_AT: &str = "requested_at";
/// The pause mark's `head_sha`: a pause is for the PR, whatever its head, so it is one mark
/// per PR, written again (its detail replaced) on each pause or resume.
pub const PAUSE_MARK_HEAD: &str = "any";
/// The pause mark's time (RFC 3339), new on each pause and resume.
pub const PAUSED_AT: &str = "at";
/// The head a pause took out of the merge queue (Axle's own dequeue).
pub const DEQUEUED_HEAD: &str = "dequeued_head";
/// When that dequeue was sent (RFC 3339, Axle's clock): a removal GitHub records near it is
/// that dequeue, a later one at the same head (after a resume re-enqueued it) is not.
pub const DEQUEUED_AT: &str = "dequeued_at";
/// How far apart Axle's dequeue time and GitHub's removal time may be (clock skew, latency)
/// for the removal to be that dequeue.
pub const DEQUEUE_MATCH_SLACK: time::Duration = time::Duration::minutes(2);
/// How far GitHub's queue time may read before Axle's request time (clock skew) for the
/// entry to still be that request's.
pub const ENQUEUE_SKEW: time::Duration = time::Duration::seconds(10);

fn rfc3339(v: Option<&serde_json::Value>) -> Option<time::OffsetDateTime> {
    v.and_then(|v| v.as_str()).and_then(|t| {
        time::OffsetDateTime::parse(t, &time::format_description::well_known::Rfc3339).ok()
    })
}

/// When the PR was resumed after a pause that took it out of the merge queue at `head`: that
/// removal was Axle's own, so it does not hold the PR back, and the merge gets a fresh key.
/// A mark without `paused` (a stack's top, never paused itself, taken out when a PR below
/// it was paused) is not paused.
pub fn resumed_after_own_dequeue(marks: &[EngineMark], head: &str) -> Option<String> {
    let m = marks
        .iter()
        .filter(|m| m.rule == PAUSE_MARK_RULE)
        .max_by_key(|m| m.created_at)?;
    let d = &m.detail;
    (d.get(PAUSED).and_then(|v| v.as_bool()) != Some(true)
        && d.get(DEQUEUED_HEAD)
            .and_then(|v| v.as_str())
            .is_some_and(|h| h.eq_ignore_ascii_case(head)))
    .then(|| {
        // The later of the resume and the dequeue keys it: a new dequeue (the top taken out
        // again when a PR below it was paused, after its own earlier pause and resume) is a
        // new run, and so is a new resume. A PR never paused itself has only the dequeue's.
        [d.get(PAUSED_AT), d.get(DEQUEUED_AT)]
            .into_iter()
            .flatten()
            .filter_map(|v| Some((rfc3339(Some(v))?, v)))
            .max_by_key(|(t, _)| *t)
            .map(|(_, v)| v)
            .or(d.get(PAUSED_AT))
            .or(d.get(DEQUEUED_AT))
            .and_then(|v| v.as_str())
            .unwrap_or("resumed")
            .to_string()
    })
}

/// The suffix that re-arms a merge after Axle's own dequeue: one entry per PR of the run
/// (`(number, its marks, its head)`, the deciding PR first) whose latest pause mark records
/// a dequeue of its head and is not paused. The dequeue may be recorded on any PR of the
/// run (a pause on the top of a stack queued through it, or the top taken out when a PR
/// below it was paused), and the run's key must change with each.
fn resume_suffix<'a>(run: impl IntoIterator<Item = (i64, &'a [EngineMark], &'a str)>) -> String {
    let parts: Vec<String> = run
        .into_iter()
        .enumerate()
        .filter_map(|(i, (n, marks, head))| {
            resumed_after_own_dequeue(marks, head)
                .map(|at| if i == 0 { at } else { format!("#{n}={at}") })
        })
        .collect();
    if parts.is_empty() {
        String::new()
    } else {
        format!(":resumed:{}", parts.join(","))
    }
}

/// Whether `removed` (a merge-queue removal at `head`) is Axle's own pause dequeue: the PR's
/// latest pause mark records that head and a dequeue sent near the removal's time. The head
/// alone does not tell them apart: after a resume re-enqueues the PR, GitHub can remove it
/// again at the same head (a merge-group CI failure), and that removal is news.
pub fn removal_is_own_dequeue(
    removed: &crate::delivery::engine::merge_queue::QueueRemoval,
    marks: &[EngineMark],
    head: &str,
) -> bool {
    let Some(latest) = marks
        .iter()
        .filter(|m| m.rule == PAUSE_MARK_RULE)
        .max_by_key(|m| m.created_at)
    else {
        return false;
    };
    let d = &latest.detail;
    let at_head = d
        .get(DEQUEUED_HEAD)
        .and_then(|v| v.as_str())
        .is_some_and(|h| h.eq_ignore_ascii_case(head));
    let Some(sent) = rfc3339(d.get(DEQUEUED_AT)) else {
        return false;
    };
    // Resumed since the dequeue: Axle's dequeue came before the resume, while a removal of
    // the PR re-enqueued after it (however soon) comes after. A resume older than the dequeue
    // (the top paused and resumed earlier, then taken out again when a PR below it was
    // paused) says nothing about this removal.
    let resumed_at = (d.get(PAUSED).and_then(|v| v.as_bool()) != Some(true))
        .then(|| rfc3339(d.get(PAUSED_AT)))
        .flatten()
        .filter(|r| *r >= sent);
    // Queued again by Axle since the dequeue (a request at this head after it, as after
    // the owner-wide pause is lifted, which writes no resume on the PR): a removal after
    // that request is of the new entry, not the dequeue.
    let requested_since = marks
        .iter()
        .filter(|m| m.rule == REQUEST_MARK_RULE && m.head_sha.eq_ignore_ascii_case(head))
        .filter_map(|m| rfc3339(m.detail.get(REQUESTED_AT)))
        .filter(|r| *r > sent)
        .min();
    at_head
        && (removed.at - sent).abs() <= DEQUEUE_MATCH_SLACK
        && resumed_at.is_none_or(|r| removed.at <= r)
        && requested_since.is_none_or(|r| removed.at <= r)
}

/// The most high-risk paths a gate reason names.
pub const HIGH_SHOWN: usize = 5;
/// A release PR's head branch starts with this (release-plz).
pub const RELEASE_BRANCH_PREFIX: &str = "release-plz-";

pub struct AutoMerge;

/// `delivery.auto_merge`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Off,
    Shadow,
    On,
}

impl Mode {
    /// The setting's word; anything unknown is off.
    pub fn from_word(w: &str) -> Self {
        match w {
            "shadow" => Self::Shadow,
            "on" => Self::On,
            _ => Self::Off,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Shadow => "shadow",
            Self::On => "on",
        }
    }
}

/// Another PR of the stack, read as the gates read the PR being decided.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub snapshot: PrSnapshot,
    /// The PR's own engine marks (pause marks, main-red holds, review marks).
    pub marks: Vec<EngineMark>,
    /// Its task, when it is linked to an in-flight task of the same project; `None`
    /// otherwise (auto-merge does not decide across projects).
    pub task: Option<TaskLink>,
    /// The head Axle's PR row shows.
    pub row_head: Option<String>,
    /// Why its snapshot is too old to decide on (the pass's `max_snapshot_age`), if it is.
    pub stale: Option<String>,
}

/// What `auto_merge` reads besides the common context. The stack seam: `below` and `above`
/// come from the base chain the engine knows (a PR whose target is another linked PR's head
/// branch). When registered forge stacks arrive (`PrSnapshot.stack`), they fill the same two
/// lists, and the rule does not change.
#[derive(Debug, Clone)]
pub struct AutoMergeContext {
    pub mode: Mode,
    pub tiers: RiskTiers,
    /// `delivery.auto_merge_release_prs`.
    pub release_prs: bool,
    /// `delivery.approval_max_growth`.
    pub approval_max_growth: i64,
    /// `delivery.auto_merge_paused` (owner-wide).
    pub paused: bool,
    /// The head Axle's PR row shows for the PR being decided.
    pub row_head: Option<String>,
    /// The PRs below the one being decided, the bottom (targeting the default branch) first.
    /// Empty for a PR that targets the default branch. Read only while the mode is not off.
    pub below: Vec<Candidate>,
    /// The PRs stacked above the one being decided, nearest first, one per level (a level
    /// with two children ends the list). Read only for a bottom PR while the mode is not off.
    pub above: Vec<Candidate>,
    /// For a PR above the bottom: why the bottom's upward walk (`rules::stack_walk`) does
    /// not reach it, so the bottom's decision does not cover it; `None` when it does.
    pub not_walked: Option<String>,
    /// `review.blocking_severity`: unresolved threads at it or more severe take a queued PR
    /// back out of the merge queue.
    pub blocking_severity: Severity,
}

impl AutoMergeContext {
    /// Auto-merge off: what every context holds unless the engine fills it.
    pub fn off() -> Self {
        Self {
            mode: Mode::Off,
            tiers: RiskTiers::new::<&str>(&[], &[], Tier::High),
            release_prs: false,
            approval_max_growth: 25,
            paused: false,
            row_head: None,
            below: Vec::new(),
            above: Vec::new(),
            not_walked: None,
            blocking_severity: Severity::P2,
        }
    }
}

/// `AutoMergeContext::off`, shared.
pub fn off() -> &'static AutoMergeContext {
    static OFF: std::sync::OnceLock<AutoMergeContext> = std::sync::OnceLock::new();
    OFF.get_or_init(AutoMergeContext::off)
}

/// Whether the latest pause mark on the PR pauses it.
pub fn pause_marked(marks: &[EngineMark]) -> bool {
    marks
        .iter()
        .filter(|m| m.rule == PAUSE_MARK_RULE)
        .filter_map(|m| {
            m.detail
                .get(PAUSED)
                .and_then(|v| v.as_bool())
                .map(|p| (m.created_at, p))
        })
        .max_by_key(|(at, _)| *at)
        .is_some_and(|(_, p)| p)
}

/// One PR's gates passed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gate {
    /// Every gate passes; `note` qualifies it (a blocked merge state).
    Ready { note: Option<String> },
    /// It is in the merge queue already.
    Queued,
    /// The first gate that fails, in words.
    Fail(String),
}

/// One PR as the gates read it.
pub struct GateInput<'a> {
    pub s: &'a PrSnapshot,
    pub marks: &'a [EngineMark],
    pub task: Option<TaskLink>,
    pub row_head: Option<&'a str>,
    /// Why the snapshot is too old to decide on, if it is.
    pub stale: Option<&'a str>,
}

/// The unresolved review threads of `s` whose finding is at `cutoff` or more severe (its
/// first comment's severity badge), outdated ones and ones raised on an earlier head
/// included, re-raised ones (`PrSnapshot::re_raised`, with the PR's live engine `marks`)
/// left out: what keeps a PR out of the merge queue.
pub fn blocking_threads<'a>(
    s: &'a PrSnapshot,
    marks: &[EngineMark],
    cutoff: Severity,
) -> Vec<&'a Thread> {
    s.threads
        .items
        .iter()
        .filter(|t| !t.resolved)
        .filter(|t| {
            t.first
                .as_ref()
                .and_then(|c| crate::delivery::github::findings::severity_badge(&c.body))
                .is_some_and(|sev| sev.blocks(cutoff))
        })
        .filter(|t| !s.re_raised(t, marks))
        .collect()
}

/// Auto-merge's dequeue (see the module comment): `None` when it does not apply.
fn dequeue_blocked(s: &PrSnapshot, marks: &[EngineMark], ctx: &RuleContext) -> Option<Decision> {
    let am = ctx.auto_merge;
    if am.mode != Mode::On || am.paused || pause_marked(marks) {
        return None;
    }
    let entry = s.queued()?;
    let live = super::review_round::live_marks(s, marks);
    let threads = blocking_threads(s, &live, am.blocking_severity);
    if threads.is_empty() {
        return None;
    }
    let n = s.change.number;
    let head = s.change.head_sha.clone();
    let why = format!(
        "PR #{n} is in the merge queue with {} unresolved review thread(s) at or above {}",
        threads.len(),
        am.blocking_severity.as_str()
    );
    if !ctx.can_write {
        return Some(Decision::skip(
            RuleId::AUTO_MERGE,
            format!("{why}, but no write credential covers this repository to take it out"),
        ));
    }
    let ids: Vec<&str> = threads
        .iter()
        .filter_map(|t| t.first.as_ref().map(|c| c.id.as_str()))
        .collect();
    let blocking = threads
        .iter()
        .filter_map(|t| {
            let first = t.first.as_ref()?;
            let title = t
                .first
                .as_ref()
                .map(|c| crate::delivery::github::findings::finding_title(&c.body))
                .unwrap_or_default();
            Some(BlockingReviewThread {
                comment_id: first.id.clone(),
                title: if title.is_empty() {
                    t.path.clone().unwrap_or_else(|| "a review thread".into())
                } else {
                    title
                },
            })
        })
        .collect();
    Some(Decision::Act(Action {
        rule: RuleId::AUTO_MERGE,
        // Keyed by the queue entry too, when GitHub gives its time: the PR queued again at
        // this head (a held request GitHub finished late, someone re-queuing) is taken out
        // again.
        idempotency_key: format!(
            "auto_merge:dequeue:{}@{head}:{}{}",
            pr_label(s),
            fingerprint(ids),
            entry
                .enqueued_at
                .map(|t| format!(":entry:{}", t.unix_timestamp()))
                .unwrap_or_default()
        ),
        reason: format!("{why}: take it out"),
        kind: ActionKind::DequeueBlocked {
            head,
            threads: blocking,
        },
    }))
}

/// Whether a queue entry made at `enqueued` is the one a request (its mark's `detail`) put there:
/// it was made within [`DEQUEUE_MATCH_SLACK`] after the request (no more than
/// [`ENQUEUE_SKEW`] before it). An entry whose time is unknown,
/// or a request without its time (older marks), is not matched: a human's enqueue is never
/// read as Axle's.
pub fn entry_of_request(
    detail: &serde_json::Value,
    enqueued: Option<time::OffsetDateTime>,
) -> bool {
    let Some(enqueued) = enqueued else {
        return false;
    };
    // The mark is written before the request is sent, so its entry comes after it (give or
    // take the clock skew between Axle and GitHub); one made before it is someone else's.
    rfc3339(detail.get(REQUESTED_AT)).is_some_and(|requested| {
        let after = enqueued - requested;
        after >= -ENQUEUE_SKEW && after <= DEQUEUE_MATCH_SLACK
    })
}

/// The dequeue under the owner-wide pause (see the module comment): `None` when it does
/// not apply.
fn dequeue_paused(s: &PrSnapshot, marks: &[EngineMark], ctx: &RuleContext) -> Option<Decision> {
    let am = ctx.auto_merge;
    // The owner's merge request passes the pause: its own queue entry stays.
    if am.mode != Mode::On || !am.paused || owner_merge::requested(marks).is_some() {
        return None;
    }
    let enqueued = s.queued()?.enqueued_at?;
    let head = s.change.head_sha.clone();
    // Axle's own enqueue: its request mark sits on the queued (top) PR at the queued head,
    // and the entry was made right after the request. An entry made later (someone queued
    // the head again after a removal) is not Axle's, nor one whose times are unknown.
    let request = marks.iter().rev().find(|m| {
        m.rule == REQUEST_MARK_RULE
            && m.head_sha.eq_ignore_ascii_case(&head)
            && m.detail.get(QUEUED).and_then(|v| v.as_bool()) == Some(true)
    })?;
    if !entry_of_request(&request.detail, Some(enqueued)) {
        return None;
    }
    let n = s.change.number;
    let why =
        format!("auto-merge is paused everywhere and PR #{n} is in the merge queue Axle put it in");
    if !ctx.can_write {
        return Some(Decision::skip(
            RuleId::AUTO_MERGE,
            format!("{why}, but no write credential covers this repository to take it out"),
        ));
    }
    let id = request
        .detail
        .get(REQUEST_ID)
        .and_then(|v| v.as_str())
        .map(|id| format!(":request:{id}"))
        .unwrap_or_default();
    Some(Decision::Act(Action {
        rule: RuleId::AUTO_MERGE,
        idempotency_key: format!("auto_merge:pause_dequeue:{}@{head}{id}", pr_label(s)),
        reason: format!("{why}: take it out"),
        kind: ActionKind::DequeuePaused {
            head,
            enqueued_at: enqueued,
        },
    }))
}

/// The per-PR gates, in order (see the module comment).
pub fn gate(p: &GateInput, ctx: &RuleContext) -> Gate {
    let am = ctx.auto_merge;
    let s = p.s;
    let n = s.change.number;
    let head = s.change.head_sha.as_str();
    let fail = |why: String| Gate::Fail(why);
    // The owner's merge request: a current one passes gates 1, 6 and 7; a lapsed one is why
    // the PR stops at any of them, so the owner reads that the run stopped and why.
    let (owned, lapse) = match owner_merge::judged(
        p.marks,
        &s.change.files,
        s.change.files_complete,
        am.approval_max_growth,
    ) {
        Some(Ok(_)) => (true, None),
        Some(Err(why)) => (
            false,
            Some(format!("PR #{n} {}: {why}", owner_merge::CHANGED_WORDS)),
        ),
        None => (false, None),
    };
    let held = |why: String| Gate::Fail(lapse.clone().unwrap_or(why));
    // 1. Switched on, not paused.
    if !owned {
        if am.mode == Mode::Off {
            return held("delivery.auto_merge is off".into());
        }
        if am.paused {
            return held("auto-merge is paused everywhere (delivery.auto_merge_paused)".into());
        }
        if pause_marked(p.marks) {
            return held(format!("auto-merge is paused on PR #{n}"));
        }
    }
    if let Some(why) = p.stale {
        return fail(why.to_string());
    }
    if patched_since_read(s) {
        return fail(format!(
            "PR #{n} was patched by a webhook since its last full read"
        ));
    }
    // 2. The task.
    let Some(task) = p.task.as_ref() else {
        return fail(format!(
            "PR #{n} is not linked to an in-flight task of this project"
        ));
    };
    if task.status != TaskStatus::Delivering {
        return fail(format!(
            "PR #{n}'s task is {}, not delivering",
            task.status.as_str()
        ));
    }
    if task.live_children > 0 {
        return fail(format!(
            "PR #{n}'s task has {} open subtask(s)",
            task.live_children
        ));
    }
    // 3. The PR itself.
    if s.change.state != CrState::Open {
        return fail(format!("PR #{n} is {}", s.change.state.as_str()));
    }
    if s.change.draft {
        return fail(format!("PR #{n} is a draft"));
    }
    match p.row_head {
        Some(row) if row.eq_ignore_ascii_case(head) => {}
        Some(row) => {
            return fail(format!(
                "PR #{n} moved to {} after it was read at {}",
                short(row),
                short(head)
            ));
        }
        None => return fail(format!("Axle's row for PR #{n} shows no head")),
    }
    if s.queued().is_some() {
        return Gate::Queued;
    }
    if let Some(r) = s.dequeued()
        && r.head_sha
            .as_deref()
            .is_some_and(|h| h.eq_ignore_ascii_case(head))
        && !(resumed_after_own_dequeue(p.marks, head).is_some()
            && removal_is_own_dequeue(r, p.marks, head))
    {
        return fail(format!(
            "PR #{n} was removed from the merge queue at this head"
        ));
    }
    // 4. Proven review.
    if let Some(why) = unclean(s, p.marks, ctx) {
        return fail(why);
    }
    let Some((review, carried)) = clean_review(s, p.marks, ctx) else {
        return fail(format!(
            "PR #{n} has no clean {} review on head {}",
            ctx.reviewer.name(),
            short(head)
        ));
    };
    let carried = carried.then_some(review);
    // 5. Main.
    if held_on(p.marks, head).is_some() {
        return fail(format!("PR #{n} is held: main was red when its CI failed"));
    }
    if let Some(main) = s.main.as_ref().filter(|m| m.is_red()) {
        return fail(format!("main (`{}`) is red", main.branch));
    }
    // 6. Risk.
    let mut approval_evidence = owned.then(|| "on the owner's merge request".to_string());
    let verdict = classify(&am.tiers, &s.change.files, s.change.files_complete);
    if verdict.tier == Tier::High && !owned {
        if let Some(scope) = approval_of(p.marks) {
            match judge_approval(
                &scope,
                &s.change.files,
                s.change.files_complete,
                am.approval_max_growth,
            ) {
                Judgement::Kept { follow_up: false } => {
                    approval_evidence = Some(format!(
                        "high risk, approved by the owner at {}",
                        short(&scope.head)
                    ));
                }
                Judgement::Kept { follow_up: true } => {
                    let lines: i64 = s
                        .change
                        .files
                        .iter()
                        .map(|f| f.additions + f.deletions)
                        .sum();
                    approval_evidence = Some(format!(
                        "approved, small follow-up push (+{} lines)",
                        lines - scope.lines
                    ));
                }
                lapsed @ Judgement::Lapsed { .. } => {
                    let why = lapse_words(&lapsed, HIGH_SHOWN).unwrap_or_default();
                    return held(format!("PR #{n} {LAPSED_WORDS}: {why}"));
                }
            }
        } else {
            // Every high path (at most `HIGH_SHOWN`), so the task page can list the globs.
            let why = verdict.reason.unwrap_or_else(|| {
                let high: Vec<String> = verdict
                    .matched
                    .iter()
                    .filter(|m| m.tier == Tier::High)
                    .map(|m| match &m.glob {
                        Some(g) => format!("`{}` matches `{g}`", m.path),
                        None => format!("`{}` matches no glob and the default is high", m.path),
                    })
                    .collect();
                let more = high.len().saturating_sub(HIGH_SHOWN);
                let mut words = high
                    .into_iter()
                    .take(HIGH_SHOWN)
                    .collect::<Vec<_>>()
                    .join(", ");
                if more > 0 {
                    words.push_str(&format!(", and {more} more"));
                }
                words
            });
            return held(format!("PR #{n} is high risk: {why}"));
        }
    }
    // 7. Release PRs.
    if s.change.source_branch.starts_with(RELEASE_BRANCH_PREFIX) && !am.release_prs && !owned {
        return held(format!(
            "PR #{n} is a release PR (delivery.auto_merge_release_prs is off)"
        ));
    }
    // 8. GitHub's merge state.
    let note = match s.change.merge_state {
        MergeState::Clean => approval_evidence,
        MergeState::Blocked => approval_evidence.or_else(|| {
            Some(format!(
                "GitHub shows PR #{n} blocked; only a merge queue may hold it then"
            ))
        }),
        MergeState::Unknown => {
            return fail(format!(
                "GitHub is still computing whether PR #{n} can merge"
            ));
        }
        other => return fail(format!("PR #{n} is {} on GitHub", other.as_str())),
    };
    // A carried review is named in the decision, so the audit says why no round was spent.
    let note = match (carried, note) {
        (Some(c), Some(n)) => Some(format!("{c}; {n}")),
        (c, n) => c.or(n),
    };
    Gate::Ready { note }
}

/// `#7, #8, #9`.
fn numbers(prs: &[i64]) -> String {
    prs.iter()
        .map(|n| format!("#{n}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The default branch the PR's repository merges into, when the snapshot says.
fn default_branch(s: &PrSnapshot) -> Option<&str> {
    s.change
        .default_branch
        .as_deref()
        .or(s.main.as_ref().map(|m| m.branch.as_str()))
}

/// The unaudited request mark at the head of a PR that is merged, or queued, at that head:
/// an audit may be owed (whether it is, [`audit_owed`] decides on a full read).
fn open_request<'a>(s: &PrSnapshot, marks: &'a [EngineMark]) -> Option<&'a EngineMark> {
    let landed = s.change.state == CrState::Merged || s.queued().is_some();
    if !landed {
        return None;
    }
    let head = s.change.head_sha.as_str();
    marks.iter().rev().find(|m| {
        m.rule == REQUEST_MARK_RULE
            && m.head_sha.eq_ignore_ascii_case(head)
            && m.detail.get(AUDITED).and_then(|v| v.as_bool()) != Some(true)
    })
}

/// Whether the PR is merged, or its queue entry is tied by time to the open request: an
/// audit owed otherwise (a late entry under a held request) waits on GitHub.
fn entry_tied_to_open_request(s: &PrSnapshot, marks: &[EngineMark]) -> bool {
    s.change.state == CrState::Merged
        || open_request(s, marks)
            .is_some_and(|m| entry_of_request(&m.detail, s.queued().and_then(|q| q.enqueued_at)))
}

/// The audit a merge request still owes: the PR is merged, or queued, at the head a request
/// mark of this rule names, and that mark's audit is not recorded (GitHub finished the
/// request between two passes, so the observer saw the result before a retry could). A queue
/// entry counts only when it is the request's own ([`entry_of_request`], as the pause's
/// dequeue reads it), or GitHub holds the request ([`REQUEST_UUID`]): the audit then records
/// a late entry only once that request's result says it queued the PR, and even so the pause
/// never takes that entry out (it may be someone's re-enqueue after a removal). Someone
/// else's enqueue at that head is not audited as Axle's.
fn audit_owed(s: &PrSnapshot, marks: &[EngineMark]) -> Option<Decision> {
    let m = open_request(s, marks)?;
    if s.change.state != CrState::Merged
        && m.detail.get(REQUEST_UUID).is_none()
        && !entry_of_request(&m.detail, s.queued()?.enqueued_at)
    {
        return None;
    }
    let head = s.change.head_sha.as_str();
    let d = &m.detail;
    let up_to = d.get("up_to").and_then(|v| v.as_i64())?;
    let heads: Vec<(i64, String)> = d
        .get("heads")
        .and_then(|v| v.as_array())?
        .iter()
        .filter_map(|p| Some((p.get(0)?.as_i64()?, p.get(1)?.as_str()?.to_string())))
        .collect();
    let evidence: Vec<String> = d
        .get("evidence")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|e| e.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let stack = d.get("stack").and_then(|v| v.as_bool()).unwrap_or(false);
    let task = d.get("task").and_then(|v| v.as_str()).map(str::to_string);
    let owner = d.get("owner").and_then(|v| v.as_bool()).unwrap_or(false);
    let requested_at = d.get(REQUESTED_AT).and_then(|v| v.as_str()).and_then(|t| {
        time::OffsetDateTime::parse(t, &time::format_description::well_known::Rfc3339).ok()
    });
    // One audit per request: a later request at the same head has its own identity.
    let request = d
        .get(REQUEST_ID)
        .and_then(|v| v.as_str())
        .map(|id| format!(":request:{id}"))
        .unwrap_or_default();
    let n = s.change.number;
    Some(Decision::Act(Action {
        rule: RuleId::AUTO_MERGE,
        idempotency_key: format!("auto_merge:audit:{}@{head}{request}", pr_label(s)),
        reason: format!(
            "PR #{n} is {} at the head auto-merge asked for: record the audit",
            if s.change.state == CrState::Merged {
                "merged"
            } else {
                "queued"
            }
        ),
        kind: ActionKind::RecordAutoMerge {
            up_to,
            heads,
            evidence,
            stack,
            task,
            requested_at,
            owner,
        },
    }))
}

/// Whether a webhook patched `s` after its last full read started: a merge is decided only
/// on what a full read saw, and a patch received while the read ran may not be in it.
pub fn patched_since_read(s: &PrSnapshot) -> bool {
    s.patched_at.is_some_and(|at| at >= s.read_from())
}

pub fn rule(s: &PrSnapshot, marks: &[EngineMark], ctx: &RuleContext) -> Decision {
    // Off, with no audit owed, it never acts: no read is worth queuing for it.
    // A webhook patch leaves the queue time unknown, so a possible audit waits for the read.
    if patched_since_read(s)
        && (ctx.auto_merge.mode != Mode::Off
            || open_request(s, marks).is_some()
            || owner_merge::requested(marks).is_some())
    {
        return Decision::Skip {
            rule: RuleId::AUTO_MERGE,
            reason: "a webhook patched the PR since its last full read: waiting for one".into(),
            needs_read: true,
        };
    }
    if let Some(owed) = audit_owed(s, marks) {
        // A late entry under a held request: its audit waits on GitHub's result, which may
        // stay pending, while a blocking thread takes the PR out whoever queued it.
        if !entry_tied_to_open_request(s, marks)
            && let Some(out) = dequeue_blocked(s, marks, ctx)
        {
            return out;
        }
        return owed;
    }
    if let Some(out) = dequeue_paused(s, marks, ctx) {
        return out;
    }
    if let Some(out) = dequeue_blocked(s, marks, ctx) {
        return out;
    }
    let am = ctx.auto_merge;
    let skip = |reason: String| Decision::skip(RuleId::AUTO_MERGE, reason);
    let me = GateInput {
        s,
        marks,
        task: ctx.task.clone(),
        row_head: am.row_head.as_deref(),
        stale: None,
    };
    let own = gate(&me, ctx);
    // Off: say so without reading the stack.
    if am.mode == Mode::Off
        && let Gate::Fail(why) = own
    {
        return skip(why);
    }
    // On, and the PR's own gates fail past the early ones (its task is delivering and nothing
    // pauses it): say why in the task's thread, once per reason.
    if am.mode == Mode::On
        && let Gate::Fail(why) = &own
        && !early_fail(&me, ctx)
    {
        return Decision::Act(Action {
            rule: RuleId::AUTO_MERGE,
            idempotency_key: format!(
                "auto_merge:blocked:{}:{}",
                pr_label(s),
                fingerprint([why.as_str()])
            ),
            reason: format!("auto-merge waits: {why}"),
            kind: ActionKind::NoteAutoMergeBlocked {
                reason: why.clone(),
            },
        });
    }
    let n = s.change.number;
    let Some(default) = default_branch(s) else {
        return skip(format!(
            "the default branch of PR #{n}'s repository is unknown"
        ));
    };
    let bottom_targets_default = match am.below.first() {
        None => s.change.target_branch == default,
        Some(b) => b.snapshot.change.target_branch == default,
    };
    if !bottom_targets_default {
        return match own {
            Gate::Fail(why) => skip(why),
            _ => skip(format!(
                "PR #{n} is stacked on `{}`, and no linked PR chain below it reaches `{default}`",
                s.change.target_branch
            )),
        };
    }
    if am.below.is_empty() {
        bottom(s, marks, own, ctx)
    } else {
        child(s, own, ctx)
    }
}

/// The bottom PR: the cleared prefix from it up.
fn bottom(s: &PrSnapshot, marks: &[EngineMark], own: Gate, ctx: &RuleContext) -> Decision {
    let n = s.change.number;
    let note = match own {
        Gate::Fail(why) => return Decision::skip(RuleId::AUTO_MERGE, why),
        Gate::Queued => {
            return Decision::satisfied(
                RuleId::AUTO_MERGE,
                format!("PR #{n} is in the merge queue already"),
            );
        }
        Gate::Ready { note } => note,
    };
    // GitHub's stack still holds an unmerged PR below this one: merging it would merge that
    // PR too, whose gates nothing here checked.
    if let Some((stack, open)) = unmerged_below(s, ctx) {
        return Decision::skip(
            RuleId::AUTO_MERGE,
            format!(
                "PR #{n} waits on {} below it in GitHub stack #{stack}: not merged, and a \
                 merge of #{n} would merge {} too",
                numbers(&open),
                if open.len() == 1 { "it" } else { "them" }
            ),
        );
    }
    let mut prefix = vec![n];
    let mut stop = None;
    for c in &ctx.auto_merge.above {
        let input = GateInput {
            s: &c.snapshot,
            marks: &c.marks,
            task: c.task.clone(),
            row_head: c.row_head.as_deref(),
            stale: c.stale.as_deref(),
        };
        match gate(&input, ctx) {
            Gate::Ready { .. } => {
                prefix.push(c.snapshot.change.number);
            }
            Gate::Queued => {
                stop = Some(format!(
                    "stops below PR #{}: it is in the merge queue on its own",
                    c.snapshot.change.number
                ));
                break;
            }
            Gate::Fail(why) => {
                stop = Some(format!(
                    "stops below PR #{}: {why}",
                    c.snapshot.change.number
                ));
                break;
            }
        }
    }
    // The owner's merge request on the bottom: the run is the PRs from it up that carry a
    // current request too (what was ready when the owner pressed), and nothing above them.
    let am = ctx.auto_merge;
    let marked = |p: &PrSnapshot, m: &[EngineMark]| {
        owner_merge::current(
            m,
            &p.change.files,
            p.change.files_complete,
            am.approval_max_growth,
        )
    };
    let intent = owner_merge::requested(marks)
        .filter(|_| marked(s, marks))
        .map(|r| r.intent);
    if intent.is_some() {
        let k = 1 + am
            .above
            .iter()
            .take(prefix.len() - 1)
            .take_while(|c| marked(&c.snapshot, &c.marks))
            .count();
        if k < prefix.len() {
            stop = Some(format!(
                "stops below PR #{}: it is not in your merge request",
                prefix[k]
            ));
            prefix.truncate(k);
        }
    }
    let owner = intent.is_some();
    let top = *prefix.last().unwrap_or(&n);
    let extras = |mut reason: String| {
        for extra in [note.clone(), stop.clone()].into_iter().flatten() {
            reason.push_str("; ");
            reason.push_str(&extra);
        }
        reason
    };
    if ctx.auto_merge.mode != Mode::On && !owner {
        return Decision::skip(
            RuleId::AUTO_MERGE,
            extras(format!(
                "{}: would merge {} (up to #{top}); nothing is sent in shadow",
                ctx.auto_merge.mode.as_str(),
                numbers(&prefix)
            )),
        );
    }
    if !ctx.can_write {
        return Decision::skip(
            RuleId::AUTO_MERGE,
            extras(format!(
                "would merge {}, but no write credential covers this repository",
                numbers(&prefix)
            )),
        );
    }
    // The run's PRs with the heads the gates read, bottom first.
    let run: Vec<(&PrSnapshot, i64, &[EngineMark])> = std::iter::once((s, n, marks))
        .chain(
            ctx.auto_merge
                .above
                .iter()
                .take(prefix.len() - 1)
                .map(|c| (&c.snapshot, c.snapshot.change.number, c.marks.as_slice())),
        )
        .collect();
    let heads: Vec<(i64, String)> = run
        .iter()
        .map(|(p, n, _)| (*n, p.change.head_sha.clone()))
        .collect();
    let evidence: Vec<String> = run
        .iter()
        .map(|(p, _, marks)| evidence(p, marks, ctx))
        .collect();
    if prefix.len() > 1 && registered_run(s, &prefix, ctx) {
        // A resume after Axle's own dequeue of any PR of the run re-arms it with a fresh key.
        let resumed = resume_suffix(
            std::iter::once((n, marks, s.change.head_sha.as_str())).chain(
                ctx.auto_merge.above.iter().take(prefix.len() - 1).map(|c| {
                    (
                        c.snapshot.change.number,
                        &c.marks[..],
                        c.snapshot.change.head_sha.as_str(),
                    )
                }),
            ),
        );
        let key = format!(
            "auto_merge:{}:up_to:{top}:{}{resumed}{}",
            pr_label(s),
            fingerprint(heads.iter().map(|(_, h)| h.as_str())),
            owner_key(intent.as_deref())
        );
        return Decision::Act(Action {
            rule: RuleId::AUTO_MERGE,
            idempotency_key: key,
            reason: extras(format!(
                "merge {} (up to #{top}) as one GitHub stack",
                numbers(&prefix)
            )),
            kind: ActionKind::MergeStack {
                up_to: top,
                heads,
                evidence,
                owner,
            },
        });
    }
    let follows = if prefix.len() > 1 {
        format!(
            "; {} follow{} as each one below lands",
            numbers(&prefix[1..]),
            if prefix.len() == 2 { "s" } else { "" }
        )
    } else {
        String::new()
    };
    let head = s.change.head_sha.clone();
    // A resume after Axle's own dequeue re-arms the head with a fresh key.
    let resumed = resume_suffix([(n, marks, head.as_str())]);
    Decision::Act(Action {
        rule: RuleId::AUTO_MERGE,
        idempotency_key: format!(
            "auto_merge:{}@{head}{resumed}{}",
            pr_label(s),
            owner_key(intent.as_deref())
        ),
        reason: extras(format!("merge PR #{n}{follows}")),
        kind: ActionKind::MergePr {
            head,
            evidence: evidence.into_iter().take(1).collect(),
            owner,
        },
    })
}

/// The key suffix of a merge the owner asked for: each request gets its own attempt.
fn owner_key(intent: Option<&str>) -> String {
    intent.map(|i| format!(":owner:{i}")).unwrap_or_default()
}

/// The members below `s` in its open GitHub-registered stack, as `s`'s snapshot read it,
/// that are not known merged (`ctx.stack_members` shows each merged one; a merge cannot be
/// undone, so an older snapshot that shows it is still right), with the stack's number.
/// GitHub merges every PR below the one a merge request names, so while this is not empty a
/// request on `s` (or above it) would merge those members unchecked.
fn unmerged_below(s: &PrSnapshot, ctx: &RuleContext) -> Option<(i64, Vec<i64>)> {
    let m = s
        .stack
        .as_ref()
        .and_then(|v| v.membership.as_ref())
        .filter(|m| m.open)?;
    let at = m.members.iter().position(|x| *x == s.change.number)?;
    let open: Vec<i64> = m.members[..at]
        .iter()
        .copied()
        .filter(|below| {
            !ctx.stack_members
                .iter()
                .any(|p| p.change.number == *below && p.change.state == CrState::Merged)
        })
        .collect();
    (!open.is_empty()).then_some((m.number, open))
}

/// Whether the cleared run `prefix` (bottom first, `s` the bottom) is consecutive in one
/// open GitHub-registered stack, as `s`'s snapshot read it, and starts at that stack's
/// bottom (every member below it known merged, `unmerged_below`): one request on its top PR
/// then merges exactly the run.
fn registered_run(s: &PrSnapshot, prefix: &[i64], ctx: &RuleContext) -> bool {
    let Some(m) = s
        .stack
        .as_ref()
        .and_then(|v| v.membership.as_ref())
        .filter(|m| m.open)
    else {
        return false;
    };
    let Some(at) = m.members.iter().position(|x| *x == s.change.number) else {
        return false;
    };
    m.members.get(at..at + prefix.len()) == Some(prefix) && unmerged_below(s, ctx).is_none()
}

/// The reviewer's clean review that proves `s`'s head (gate 4), in words, and whether it was
/// carried: a clean round on the head, or a clean round carried to it by a
/// rebase-only push (the same patch, `review_round::carried_to`, as auto-complete reads it)
/// while the head has no round of its own. `None` when there is neither.
fn clean_review(s: &PrSnapshot, marks: &[EngineMark], ctx: &RuleContext) -> Option<(String, bool)> {
    let name = ctx.reviewer.name();
    let rounds = ctx.reviewer.rounds(s);
    let clean_on = |head: &str| {
        let head = head.to_ascii_lowercase();
        rounds
            .iter()
            .find(|r| r.clean && !r.sha.is_empty() && head.starts_with(&r.sha.to_ascii_lowercase()))
    };
    if let Some(r) = clean_on(&s.change.head_sha) {
        return Some((format!("clean {name} round on {}", short(&r.sha)), false));
    }
    // A clean local receipt on the head (`local_review`): never carried, each head gets
    // its own job.
    if let Some(kind) = crate::delivery::engine::local_review::clean_on(marks, &s.change.head_sha) {
        return Some((
            format!("clean local {kind} review on {}", short(&s.change.head_sha)),
            false,
        ));
    }
    let from = super::review_round::carried_to(s, marks, &rounds)?
        .detail
        .get(super::review_round::CARRIED_FROM)?
        .as_str()?;
    clean_on(from)?;
    Some((
        format!(
            "clean {name} review carried from {} (rebase only)",
            short(from)
        ),
        true,
    ))
}

/// What the gates read on PR `s`, for the audit: its head, CI, the reviewer's clean round on
/// it, and the risk verdict with the globs that matched (at most five paths named).
pub fn evidence(s: &PrSnapshot, marks: &[EngineMark], ctx: &RuleContext) -> String {
    let head = s.change.head_sha.as_str();
    let review = clean_review(s, marks, ctx)
        .map(|(words, _)| words)
        .unwrap_or_else(|| format!("no clean {} round on the head", ctx.reviewer.name()));
    let verdict = classify(
        &ctx.auto_merge.tiers,
        &s.change.files,
        s.change.files_complete,
    );
    let mut matched: Vec<String> = verdict
        .matched
        .iter()
        .take(5)
        .map(|m| match &m.glob {
            Some(g) => format!("`{}` ~ `{g}`", m.path),
            None => format!("`{}` (default {})", m.path, m.tier.as_str()),
        })
        .collect();
    if verdict.matched.len() > 5 {
        matched.push(format!("{} more", verdict.matched.len() - 5));
    }
    let mut evidence = format!(
        "#{} at {}: CI {}; {review}; {} risk ({})",
        s.change.number,
        short(head),
        s.checks.rollup.as_str(),
        verdict.tier.as_str(),
        matched.join(", ")
    );
    if verdict.tier == Tier::High
        && let Some(scope) = approval_of(marks)
        && let Judgement::Kept { follow_up } = judge_approval(
            &scope,
            &s.change.files,
            s.change.files_complete,
            ctx.auto_merge.approval_max_growth,
        )
    {
        let approval = if follow_up {
            let lines: i64 = s
                .change
                .files
                .iter()
                .map(|f| f.additions + f.deletions)
                .sum();
            format!(
                "approved, small follow-up push (+{} lines)",
                lines - scope.lines
            )
        } else {
            format!("high risk, approved by the owner at {}", short(&scope.head))
        };
        evidence.push_str(&format!("; owner approval: {approval}"));
    }
    evidence
}

/// Whether the PR fails one of the early gates (off, paused, its task not delivering or
/// holding subtasks, the PR not open or a draft): nothing to tell its owner about then.
fn early_fail(p: &GateInput, ctx: &RuleContext) -> bool {
    let am = ctx.auto_merge;
    am.mode == Mode::Off
        || am.paused
        || pause_marked(p.marks)
        || p.task
            .as_ref()
            .is_none_or(|t| t.status != TaskStatus::Delivering || t.live_children > 0)
        || p.s.change.state != CrState::Open
        || p.s.change.draft
}

/// A PR above the bottom: covered by the bottom's decision, or waiting on a PR below it.
fn child(s: &PrSnapshot, own: Gate, ctx: &RuleContext) -> Decision {
    let n = s.change.number;
    match own {
        Gate::Fail(why) => return Decision::skip(RuleId::AUTO_MERGE, why),
        Gate::Queued => {
            return Decision::satisfied(
                RuleId::AUTO_MERGE,
                format!("PR #{n} is in the merge queue already"),
            );
        }
        Gate::Ready { .. } => {}
    }
    let below = &ctx.auto_merge.below;
    for c in below {
        let input = GateInput {
            s: &c.snapshot,
            marks: &c.marks,
            task: c.task.clone(),
            row_head: c.row_head.as_deref(),
            stale: c.stale.as_deref(),
        };
        let m = c.snapshot.change.number;
        match gate(&input, ctx) {
            Gate::Ready { .. } => {}
            Gate::Queued => {
                return Decision::skip(
                    RuleId::AUTO_MERGE,
                    format!("ready, waiting on #{m} (it is in the merge queue on its own)"),
                );
            }
            Gate::Fail(why) => {
                return Decision::skip(
                    RuleId::AUTO_MERGE,
                    format!("ready, waiting on #{m} ({why})"),
                );
            }
        }
    }
    let b = below[0].snapshot.change.number;
    if let Some(why) = &ctx.auto_merge.not_walked {
        return Decision::skip(
            RuleId::AUTO_MERGE,
            format!("ready, but not in PR #{b}'s merge run: {why}"),
        );
    }
    let run: Vec<i64> = below
        .iter()
        .map(|c| c.snapshot.change.number)
        .chain([n])
        .collect();
    if registered_run(&below[0].snapshot, &run, ctx) || ctx.auto_merge.mode != Mode::On {
        return Decision::satisfied(
            RuleId::AUTO_MERGE,
            format!("ready: covered by PR #{b}'s decision, which merges the stack up to here"),
        );
    }
    Decision::satisfied(
        RuleId::AUTO_MERGE,
        format!(
            "ready: merges once PR #{} lands and it is the bottom (its head and review stay)",
            below[below.len() - 1].snapshot.change.number
        ),
    )
}

impl crate::delivery::engine::registry::Rule for AutoMerge {
    fn id(&self) -> &'static str {
        RuleId::AUTO_MERGE.as_str()
    }

    fn label(&self) -> &'static str {
        "Auto-merge"
    }

    /// Every field: a merge is decided on a whole snapshot.
    fn needs(&self) -> crate::delivery::engine::model::FieldSet {
        crate::delivery::engine::model::FieldSet::ALL
    }

    fn decide(
        &self,
        s: &PrSnapshot,
        marks: &[EngineMark],
        ctx: &RuleContext,
        _now: time::OffsetDateTime,
    ) -> Decision {
        rule(s, marks, ctx)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use time::macros::datetime;

    use super::*;
    use crate::delivery::engine::decide::tests::ctx;
    use crate::delivery::engine::merge_queue::{
        MergeQueueView, QueueEntry, QueueRemoval, QueueState,
    };
    use crate::delivery::engine::model::{
        ChangedFile, Check, CheckRollup, CheckState, Checks, MainView,
    };
    use crate::delivery::engine::review::tests::{codex, person, review, snapshot};
    use crate::store::PrKey;

    const AT: time::OffsetDateTime = datetime!(2026-12-09 11:00 UTC);

    fn head(n: i64) -> String {
        format!("{n:0>9}")
    }

    /// An open PR `#n` from `source` onto `target`, reviewed clean by Codex on its head,
    /// changing one low-risk file.
    fn pr(n: i64, source: &str, target: &str) -> PrSnapshot {
        let mut s = snapshot(&head(n));
        s.change.number = n;
        s.change.source_branch = source.into();
        s.change.target_branch = target.into();
        s.change.files = vec![file("docs/a.md")];
        s.reviews.items.push(review(codex(), &head(n), Some(0), AT));
        s
    }

    fn file(path: &str) -> ChangedFile {
        ChangedFile {
            path: path.into(),
            additions: 1,
            deletions: 0,
            change: "modified".into(),
            previous_path: None,
        }
    }

    fn link(status: TaskStatus) -> TaskLink {
        TaskLink {
            task_id: uuid::Uuid::nil(),
            status,
            stage: None,
            completed_at: None,
            live_children: 0,
            expected_prs: None,
            specs_pending: None,
        }
    }

    fn cand(s: PrSnapshot) -> Candidate {
        Candidate {
            row_head: Some(s.change.head_sha.clone()),
            snapshot: s,
            marks: vec![],
            task: Some(link(TaskStatus::Delivering)),
            stale: None,
        }
    }

    fn am(mode: Mode, s: &PrSnapshot) -> AutoMergeContext {
        AutoMergeContext {
            mode,
            tiers: RiskTiers::new(&["src/store/**"], &["docs/**"], Tier::High),
            release_prs: false,
            approval_max_growth: 25,
            paused: false,
            row_head: Some(s.change.head_sha.clone()),
            below: vec![],
            above: vec![],
            not_walked: None,
            blocking_severity: Severity::P2,
        }
    }

    fn mark(
        s: &PrSnapshot,
        rule: &str,
        detail: serde_json::Value,
        at: time::OffsetDateTime,
    ) -> EngineMark {
        EngineMark {
            key: PrKey {
                forge: "github".into(),
                host: "github.com".into(),
                repo_path: "acme/web".into(),
                number: s.change.number,
            },
            head_sha: s.change.head_sha.clone(),
            rule: rule.into(),
            detail,
            created_at: at,
        }
    }

    /// The decided PR's gate under `am`, with `marks` and `task`.
    fn gate_of(
        s: &PrSnapshot,
        marks: &[EngineMark],
        task: &Option<TaskLink>,
        am: &AutoMergeContext,
    ) -> Gate {
        let c = RuleContext {
            task: task.clone(),
            auto_merge: am,
            ..ctx(TaskStatus::Delivering)
        };
        gate(
            &GateInput {
                s,
                marks,
                task: task.clone(),
                row_head: am.row_head.as_deref(),
                stale: None,
            },
            &c,
        )
    }

    fn fails(g: Gate, words: &str) {
        match g {
            Gate::Fail(why) => assert!(why.contains(words), "{why:?} lacks {words:?}"),
            other => panic!("expected a failure with {words:?}, got {other:?}"),
        }
    }

    fn decide_with(s: &PrSnapshot, marks: &[EngineMark], am: &AutoMergeContext) -> Decision {
        let c = RuleContext {
            auto_merge: am,
            ..ctx(TaskStatus::Delivering)
        };
        rule(s, marks, &c)
    }

    #[test]
    fn a_clean_low_risk_pr_passes_every_gate() {
        let s = pr(7, "feat/a", "main");
        let a = am(Mode::Shadow, &s);
        let task = Some(link(TaskStatus::Delivering));
        assert_eq!(gate_of(&s, &[], &task, &a), Gate::Ready { note: None });
        // `on` gates the same way.
        assert_eq!(
            gate_of(&s, &[], &task, &am(Mode::On, &s)),
            Gate::Ready { note: None }
        );
    }

    #[test]
    fn an_owner_merge_request_passes_off_risk_and_release_and_lapses_on_a_push() {
        use crate::delivery::engine::approval::Scope;
        use crate::delivery::engine::owner_merge::{OWNER_MERGE_RULE, OwnerMerge};
        let mut s = pr(7, "release-plz-x", "main");
        s.change.files = vec![file("src/store/a.rs")];
        let task = Some(link(TaskStatus::Delivering));
        let asked = OwnerMerge {
            intent: "r1".into(),
            run: vec![7],
            scope: Scope::new(&s.change.head_sha, &s.change.files, true, Vec::new()),
            at: None,
            via: None,
        };
        let marks = [mark(
            &s,
            OWNER_MERGE_RULE,
            serde_json::to_value(&asked).unwrap(),
            AT,
        )];
        // Off, high risk and a release PR: the owner's request passes all three.
        assert_eq!(
            gate_of(&s, &marks, &task, &am(Mode::Off, &s)),
            Gate::Ready {
                note: Some("on the owner's merge request".into())
            }
        );
        // The bottom acts with auto-merge off, keyed by the request.
        let d = decide_with(&s, &marks, &am(Mode::Off, &s));
        let Decision::Act(a) = d else { panic!("{d:?}") };
        assert!(
            a.idempotency_key.ends_with(":owner:r1"),
            "{}",
            a.idempotency_key
        );
        assert!(matches!(a.kind, ActionKind::MergePr { owner: true, .. }));
        // A push outside the scope: it stops, and says why.
        s.change.files.push(file("Cargo.toml"));
        fails(
            gate_of(&s, &marks, &task, &am(Mode::Off, &s)),
            "PR #7 changed since your merge request: 1 file outside the approved scope",
        );
    }

    #[test]
    fn gate_one_mode_and_pauses() {
        let s = pr(7, "feat/a", "main");
        let task = Some(link(TaskStatus::Delivering));
        fails(
            gate_of(&s, &[], &task, &am(Mode::Off, &s)),
            "delivery.auto_merge is off",
        );
        let paused = AutoMergeContext {
            paused: true,
            ..am(Mode::Shadow, &s)
        };
        fails(gate_of(&s, &[], &task, &paused), "paused everywhere");
        let a = am(Mode::Shadow, &s);
        let on = mark(&s, PAUSE_MARK_RULE, json!({PAUSED: true}), AT);
        fails(
            gate_of(&s, std::slice::from_ref(&on), &task, &a),
            "paused on PR #7",
        );
        // A later mark lifts it.
        let off = mark(
            &s,
            PAUSE_MARK_RULE,
            json!({PAUSED: false}),
            AT + time::Duration::minutes(1),
        );
        assert!(matches!(
            gate_of(&s, &[on, off], &task, &a),
            Gate::Ready { .. }
        ));
    }

    #[test]
    fn gate_two_the_task() {
        let s = pr(7, "feat/a", "main");
        let a = am(Mode::Shadow, &s);
        fails(gate_of(&s, &[], &None, &a), "not linked");
        fails(
            gate_of(&s, &[], &Some(link(TaskStatus::Claimed)), &a),
            "task is claimed, not delivering",
        );
        let parent = TaskLink {
            live_children: 2,
            ..link(TaskStatus::Delivering)
        };
        fails(gate_of(&s, &[], &Some(parent), &a), "2 open subtask(s)");
    }

    #[test]
    fn gate_three_the_pr_and_the_queue() {
        let task = Some(link(TaskStatus::Delivering));
        let mut merged = pr(7, "feat/a", "main");
        merged.change.state = CrState::Merged;
        fails(
            gate_of(&merged, &[], &task, &am(Mode::Shadow, &merged)),
            "PR #7 is merged",
        );
        let mut draft = pr(7, "feat/a", "main");
        draft.change.draft = true;
        fails(
            gate_of(&draft, &[], &task, &am(Mode::Shadow, &draft)),
            "draft",
        );
        let s = pr(7, "feat/a", "main");
        let moved = AutoMergeContext {
            row_head: Some("fffffff99".into()),
            ..am(Mode::Shadow, &s)
        };
        fails(gate_of(&s, &[], &task, &moved), "moved to fffffff");
        let unknown = AutoMergeContext {
            row_head: None,
            ..am(Mode::Shadow, &s)
        };
        fails(gate_of(&s, &[], &task, &unknown), "shows no head");
        // Queued already: satisfied; removed at this head: not again.
        let mut queued = pr(7, "feat/a", "main");
        queued.merge_queue = Some(MergeQueueView {
            entry: Some(QueueEntry {
                state: QueueState::Queued,
                position: 1,
                enqueued_at: Some(AT),
            }),
            removed: None,
        });
        assert_eq!(
            gate_of(&queued, &[], &task, &am(Mode::Shadow, &queued)),
            Gate::Queued
        );
        let mut dequeued = pr(7, "feat/a", "main");
        dequeued.merge_queue = Some(MergeQueueView {
            entry: None,
            removed: Some(QueueRemoval {
                id: "R1".into(),
                at: AT,
                reason: Some("CI_FAILURE".into()),
                head_sha: Some(head(7)),
                failed_jobs: vec![],
                failed_test: None,
                group_sha: None,
                run_url: None,
            }),
        });
        fails(
            gate_of(&dequeued, &[], &task, &am(Mode::Shadow, &dequeued)),
            "removed from the merge queue",
        );
    }

    #[test]
    fn gate_four_proven_review() {
        let task = Some(link(TaskStatus::Delivering));
        let mut failing = pr(7, "feat/a", "main");
        failing.checks.rollup = CheckRollup::Failing;
        fails(
            gate_of(&failing, &[], &task, &am(Mode::Shadow, &failing)),
            "CI is failing",
        );
        // A human's review satisfies auto-complete but is not the configured reviewer's
        // clean round.
        let mut human = pr(7, "feat/a", "main");
        human.reviews.items = vec![review(person("rev", false), &head(7), Some(0), AT)];
        fails(
            gate_of(&human, &[], &task, &am(Mode::Shadow, &human)),
            "no clean Codex review",
        );
        // A Codex round with findings is not clean.
        let mut findings = pr(7, "feat/a", "main");
        findings.reviews.items = vec![review(codex(), &head(7), Some(2), AT)];
        fails(
            gate_of(&findings, &[], &task, &am(Mode::Shadow, &findings)),
            "no clean Codex review",
        );
    }

    #[test]
    fn gate_four_accepts_a_clean_round_carried_across_a_rebase_after_a_dequeue() {
        use crate::delivery::engine::decide::review_round::carry_from;
        let task = Some(link(TaskStatus::Delivering));
        let (old, new) = ("aaaaaaaa1", "cccccccc3");
        // Codex reviewed `old` clean (patch `h`), then the queue removed it for a conflict.
        let mut s = pr(7, "feat/a", "main");
        s.reviews.items = vec![review(codex(), old, Some(0), AT)];
        s.merge_queue = Some(MergeQueueView {
            entry: None,
            removed: Some(QueueRemoval {
                id: "R1".into(),
                at: AT,
                reason: Some("MERGE_CONFLICT".into()),
                head_sha: Some(old.into()),
                failed_jobs: vec![],
                failed_test: None,
                group_sha: None,
                run_url: None,
            }),
        });
        // The author rebases onto main: a new head, the same patch.
        s.change.head_sha = new.into();
        s.change.patch_hash = Some("h".into());
        let patch = |h: &str, hash: &str, at| {
            let mut m = mark(
                &s,
                "review_round.patch#0",
                json!({"patch_head": h, "patch_target": "main", "patch_hash": hash,
                       "patch_seq": 0}),
                at,
            );
            m.head_sha = h.into();
            m
        };
        let before = AT - time::Duration::minutes(1);
        let marks = vec![patch(old, "h", before), patch(new, "h", AT)];
        let c = ctx(TaskStatus::Delivering);
        let carry = carry_from(&s, &c.reviewer.rounds(&s), &marks).expect("a pure rebase carries");
        let carried = mark(
            &s,
            "review_round.carry#0",
            json!({"reviewed_head": new, "carried_from": carry.from, "carried_at": "x",
                   "carried_target": "main", "carried_hash": carry.hash}),
            AT,
        );
        let mut with_carry = marks.clone();
        with_carry.push(carried.clone());
        let a = am(Mode::Shadow, &s);
        // No new round: the clean round on `old` carries, and the decision says so.
        match gate_of(&s, &with_carry, &task, &a) {
            Gate::Ready { note: Some(n) } => {
                assert_eq!(n, "clean Codex review carried from aaaaaaa (rebase only)",)
            }
            other => panic!("expected ready, got {other:?}"),
        }
        let c = RuleContext {
            auto_merge: &a,
            ..ctx(TaskStatus::Delivering)
        };
        let audit = evidence(&s, &with_carry, &c);
        assert!(
            audit.contains("; clean Codex review carried from aaaaaaa (rebase only);"),
            "{audit}"
        );
        // Without the carry (the engine did not record one) the head waits for a round.
        fails(gate_of(&s, &marks, &task, &a), "review on head ccccccc");
        // A carried round with findings is not clean.
        let mut dirty = s.clone();
        dirty.reviews.items = vec![review(codex(), old, Some(2), AT)];
        fails(
            gate_of(&dirty, &with_carry, &task, &am(Mode::Shadow, &dirty)),
            "no clean Codex review",
        );
        // The reviewer then reviews the rebased head itself with findings, and no thread is left
        // open (as after resolving them): that round decides, not the older carried clean one.
        let mut reviewed_here = s.clone();
        reviewed_here.reviews.items.push(review(
            codex(),
            new,
            Some(1),
            AT + time::Duration::minutes(5),
        ));
        fails(
            gate_of(
                &reviewed_here,
                &with_carry,
                &task,
                &am(Mode::Shadow, &reviewed_here),
            ),
            "no clean Codex review on head ccccccc",
        );
        // A push that also changes the patch carries nothing, and a carry recorded for the
        // old patch no longer holds: it waits for a new clean round.
        let mut changed = s.clone();
        changed.change.patch_hash = Some("h2".into());
        let changed_marks = vec![patch(old, "h", before), patch(new, "h2", AT)];
        assert_eq!(
            carry_from(&changed, &c.reviewer.rounds(&changed), &changed_marks),
            None
        );
        let mut stale = changed_marks.clone();
        stale.push(carried);
        fails(
            gate_of(&changed, &stale, &task, &am(Mode::Shadow, &changed)),
            "review on head ccccccc",
        );
    }

    #[test]
    fn gate_four_reads_axles_request_for_an_earlier_head_as_not_pending() {
        use crate::delivery::engine::review::tests::comment;
        use crate::service::delivery::review_rounds::request_body;
        let task = Some(link(TaskStatus::Delivering));
        let asked_for = |head: &str| {
            comment(
                "c1",
                person("axle-app[bot]", true),
                &request_body("@codex review", "mario", 3, 5, head, None),
                AT - time::Duration::minutes(5),
            )
        };
        // Axle asked for 0dd00000 and Codex answered it there; a push moved the head to
        // #7's: the gate names the missing review, not an unanswered request.
        let mut moved = pr(7, "feat/a", "main");
        moved.reviews.items = vec![review(codex(), "0dd00000", Some(0), AT)];
        moved.conversation.comments.push(asked_for("0dd00000"));
        let g = gate_of(&moved, &[], &task, &am(Mode::Shadow, &moved));
        fails(g.clone(), "has no review on head");
        assert!(!matches!(&g, Gate::Fail(why) if why.contains("not answered")));
        // Reviewed clean on its head: the old request does not hold it back.
        let mut reviewed = pr(7, "feat/a", "main");
        reviewed.conversation.comments.push(asked_for("0dd00000"));
        assert_eq!(
            gate_of(&reviewed, &[], &task, &am(Mode::Shadow, &reviewed)),
            Gate::Ready { note: None }
        );
        // A request for this head that Codex has not answered still holds it.
        let mut asked = pr(7, "feat/a", "main");
        asked.reviews.items = vec![review(codex(), "0dd00000", Some(0), AT)];
        let mut c = asked_for(&head(7));
        c.created_at = AT + time::Duration::minutes(1);
        asked.conversation.comments.push(c);
        fails(
            gate_of(&asked, &[], &task, &am(Mode::Shadow, &asked)),
            "not answered yet",
        );
    }

    #[test]
    fn gate_five_main() {
        let task = Some(link(TaskStatus::Delivering));
        let s = pr(7, "feat/a", "main");
        let hold = mark(
            &s,
            crate::delivery::engine::decide::main_red::MARK_RULE,
            crate::delivery::engine::decide::main_red::mark_detail(
                "main",
                "m1",
                &["ci".into()],
                AT,
            ),
            AT,
        );
        fails(gate_of(&s, &[hold], &task, &am(Mode::Shadow, &s)), "held");
        let mut red = pr(7, "feat/a", "main");
        red.main = Some(MainView {
            branch: "main".into(),
            sha: "m1".into(),
            checks: Checks {
                rollup: CheckRollup::Failing,
                items: vec![Check {
                    name: "ci".into(),
                    source: None,
                    state: CheckState::Failing,
                    required: true,
                    url: None,
                }],
                complete: true,
            },
            required: vec![],
        });
        fails(
            gate_of(&red, &[], &task, &am(Mode::Shadow, &red)),
            "main (`main`) is red",
        );
    }

    #[test]
    fn gate_six_risk() {
        let task = Some(link(TaskStatus::Delivering));
        let mut store = pr(7, "feat/a", "main");
        store.change.files.push(file("src/store/tasks.rs"));
        fails(
            gate_of(&store, &[], &task, &am(Mode::Shadow, &store)),
            "high risk: `src/store/tasks.rs` matches `src/store/**`",
        );
        let mut other = pr(7, "feat/a", "main");
        other.change.files = vec![file("README.md")];
        fails(
            gate_of(&other, &[], &task, &am(Mode::Shadow, &other)),
            "default is high",
        );
        let mut cut = pr(7, "feat/a", "main");
        cut.change.files_complete = false;
        fails(
            gate_of(&cut, &[], &task, &am(Mode::Shadow, &cut)),
            "incomplete",
        );
    }

    #[test]
    fn gate_six_owner_approval_kept_and_lapsed() {
        let task = Some(link(TaskStatus::Delivering));
        let mut approved = pr(7, "feat/a", "main");
        approved.change.files = vec![ChangedFile {
            additions: 10,
            ..file("src/store/tasks.rs")
        }];
        let scope = serde_json::json!({
            "head": approved.change.head_sha,
            "files": [{"path":"src/store/tasks.rs", "additions":10, "deletions":0}],
            "complete": true, "paths": [], "lines": 10
        });
        let approval = mark(
            &approved,
            "owner_approval",
            serde_json::json!({"approved":true,"scope":scope}),
            AT,
        );
        let context = am(Mode::Shadow, &approved);
        assert!(
            matches!(gate_of(&approved, std::slice::from_ref(&approval), &task, &context), Gate::Ready { note: Some(n) } if n.contains("high risk, approved by the owner at"))
        );

        let mut follow_up = approved.clone();
        follow_up.change.files[0].additions += 3;
        let context = am(Mode::Shadow, &follow_up);
        assert!(
            matches!(gate_of(&follow_up, std::slice::from_ref(&approval), &task, &context), Gate::Ready { note: Some(n) } if n.contains("small follow-up push (+3 lines)"))
        );

        let mut outside = approved.clone();
        outside.change.files[0].path = "src/elsewhere.rs".into();
        let context = am(Mode::Shadow, &outside);
        fails(
            gate_of(&outside, std::slice::from_ref(&approval), &task, &context),
            "changed since your approval",
        );

        let mut grown = approved.clone();
        grown.change.files[0].additions = 31; // 21 beyond the 20-line floor.
        let context = am(Mode::Shadow, &grown);
        fails(
            gate_of(&grown, std::slice::from_ref(&approval), &task, &context),
            "10 → 31 changed lines",
        );

        let mut incomplete = approved.clone();
        incomplete.change.files_complete = false;
        let context = am(Mode::Shadow, &incomplete);
        fails(
            gate_of(
                &incomplete,
                std::slice::from_ref(&approval),
                &task,
                &context,
            ),
            "changed since your approval",
        );

        let withdrawn = mark(
            &approved,
            "owner_approval",
            serde_json::json!({"approved":false}),
            AT + time::Duration::seconds(1),
        );
        let context = am(Mode::Shadow, &approved);
        fails(
            gate_of(&approved, &[approval, withdrawn], &task, &context),
            "high risk",
        );
    }

    #[test]
    fn gate_seven_release_prs() {
        let task = Some(link(TaskStatus::Delivering));
        let s = pr(7, "release-plz-2026-12-09", "main");
        fails(gate_of(&s, &[], &task, &am(Mode::Shadow, &s)), "release PR");
        let allowed = AutoMergeContext {
            release_prs: true,
            approval_max_growth: 25,
            ..am(Mode::Shadow, &s)
        };
        assert!(matches!(
            gate_of(&s, &[], &task, &allowed),
            Gate::Ready { .. }
        ));
    }

    #[test]
    fn gate_eight_merge_state() {
        let task = Some(link(TaskStatus::Delivering));
        let mut behind = pr(7, "feat/a", "main");
        behind.change.merge_state = MergeState::Behind;
        fails(
            gate_of(&behind, &[], &task, &am(Mode::Shadow, &behind)),
            "behind on GitHub",
        );
        let mut blocked = pr(7, "feat/a", "main");
        blocked.change.merge_state = MergeState::Blocked;
        match gate_of(&blocked, &[], &task, &am(Mode::Shadow, &blocked)) {
            Gate::Ready { note: Some(n) } => assert!(n.contains("merge queue"), "{n}"),
            g => panic!("{g:?}"),
        }
    }

    /// A stack `#1` (onto main) ← `#2` ← … ← `#n`.
    fn stack(n: i64) -> Vec<PrSnapshot> {
        (1..=n)
            .map(|i| {
                let target = if i == 1 {
                    "main".to_string()
                } else {
                    format!("feat/{}", i - 1)
                };
                pr(i, &format!("feat/{i}"), &target)
            })
            .collect()
    }

    /// The bottom's decision with `above` as its stack.
    fn bottom_decision(prs: &[PrSnapshot], above: Vec<Candidate>, mode: Mode) -> Decision {
        let a = AutoMergeContext {
            above,
            ..am(mode, &prs[0])
        };
        decide_with(&prs[0], &[], &a)
    }

    fn skip_reason(d: Decision) -> String {
        match d {
            Decision::Skip { reason, .. } => reason,
            d => panic!("expected a skip, got {d:?}"),
        }
    }

    #[test]
    fn prefix_of_one_two_and_three() {
        let prs = stack(3);
        let alone = skip_reason(bottom_decision(&prs, vec![], Mode::Shadow));
        assert!(
            alone.starts_with("shadow: would merge #1 (up to #1)"),
            "{alone}"
        );
        assert!(alone.contains("nothing is sent"), "{alone}");
        let two = skip_reason(bottom_decision(
            &prs[..2],
            vec![cand(prs[1].clone())],
            Mode::Shadow,
        ));
        assert!(
            two.starts_with("shadow: would merge #1, #2 (up to #2)"),
            "{two}"
        );
        let three = skip_reason(bottom_decision(
            &prs,
            vec![cand(prs[1].clone()), cand(prs[2].clone())],
            Mode::Shadow,
        ));
        assert!(
            three.starts_with("shadow: would merge #1, #2, #3 (up to #3)"),
            "{three}"
        );
    }

    #[test]
    fn approved_high_risk_bottom_covers_its_stack() {
        let mut prs = stack(2);
        registered(&mut prs);
        prs[0].change.files = vec![file("src/store/tasks.rs")];
        prs[1].change.files = vec![file("src/store/other.rs")];
        let scope = serde_json::json!({
            "head": prs[0].change.head_sha,
            "files": [{"path":"src/store/tasks.rs", "additions":1, "deletions":0}],
            "complete": true, "paths": [], "lines": 1
        });
        let approval = mark(
            &prs[0],
            "owner_approval",
            serde_json::json!({"approved":true,"scope":scope}),
            AT,
        );
        let child_scope = serde_json::json!({
            "head": prs[1].change.head_sha,
            "files": [{"path":"src/store/other.rs", "additions":1, "deletions":0}],
            "complete": true, "paths": [], "lines": 1
        });
        let child_approval = mark(
            &prs[1],
            "owner_approval",
            serde_json::json!({"approved":true,"scope":child_scope}),
            AT,
        );
        let context = AutoMergeContext {
            above: vec![Candidate {
                marks: vec![child_approval],
                ..cand(prs[1].clone())
            }],
            ..am(Mode::Shadow, &prs[0])
        };
        let context = AutoMergeContext {
            mode: Mode::On,
            ..context
        };
        let action = act(decide_with(&prs[0], &[approval], &context));
        let ActionKind::MergeStack { evidence, .. } = action.kind else {
            panic!("{:?}", action.kind)
        };
        assert_eq!(evidence.len(), 2);
        for per_pr in evidence {
            assert!(
                per_pr.contains("owner approval: high risk, approved by the owner at"),
                "{per_pr}"
            );
        }
    }

    fn act(d: Decision) -> Action {
        match d {
            Decision::Act(a) => a,
            d => panic!("expected an action, got {d:?}"),
        }
    }

    /// `prs[0]`'s snapshot with `prs` registered as one open GitHub stack.
    fn registered(prs: &mut [PrSnapshot]) {
        use crate::delivery::engine::model::{StackMembership, StackView};
        let members: Vec<i64> = prs.iter().map(|p| p.change.number).collect();
        let size = members.len();
        for (i, p) in prs.iter_mut().enumerate() {
            p.stack = Some(StackView {
                read_at: AT,
                since: None,
                membership: Some(StackMembership {
                    number: 42,
                    position: i + 1,
                    size,
                    open: true,
                    members: members.clone(),
                }),
            });
        }
    }

    #[test]
    fn on_merges_a_lone_bottom_pr() {
        let prs = stack(1);
        let a = act(bottom_decision(&prs, vec![], Mode::On));
        assert_eq!(a.rule, RuleId::AUTO_MERGE);
        assert_eq!(
            a.idempotency_key,
            format!("auto_merge:github.com/acme/web#1@{}", head(1))
        );
        assert_eq!(a.reason, "merge PR #1");
        assert!(a.kind.forge_write() && a.kind.needs_open_pr());
        let ActionKind::MergePr {
            head: h, evidence, ..
        } = a.kind
        else {
            panic!("{:?}", a.kind)
        };
        assert_eq!(h, head(1));
        assert_eq!(evidence.len(), 1);
        assert!(
            evidence[0]
                .starts_with("#1 at 0000000: CI passing; clean Codex round on 0000000; low risk"),
            "{evidence:?}"
        );
        assert!(
            evidence[0].contains("`docs/a.md` ~ `docs/**`"),
            "{evidence:?}"
        );
    }

    #[test]
    fn on_merges_a_registered_stack_up_to_its_top_cleared_pr() {
        let mut prs = stack(3);
        registered(&mut prs);
        // #3 does not clear: the stack merges up to #2.
        prs[2].change.draft = true;
        let a = act(bottom_decision(
            &prs,
            vec![cand(prs[1].clone()), cand(prs[2].clone())],
            Mode::On,
        ));
        let ActionKind::MergeStack {
            up_to,
            heads,
            evidence,
            ..
        } = &a.kind
        else {
            panic!("{:?}", a.kind)
        };
        assert_eq!(*up_to, 2);
        assert_eq!(heads, &vec![(1, head(1)), (2, head(2))]);
        assert_eq!(evidence.len(), 2);
        assert!(
            a.reason
                .starts_with("merge #1, #2 (up to #2) as one GitHub stack"),
            "{}",
            a.reason
        );
        assert!(
            a.reason.contains("stops below PR #3: PR #3 is a draft"),
            "{}",
            a.reason
        );
        assert!(
            a.idempotency_key
                .starts_with("auto_merge:github.com/acme/web#1:up_to:2:")
        );
        // Other heads: another key, so another attempt.
        let mut moved = prs.clone();
        moved[1].change.head_sha = "fffffff22".into();
        let b = act(bottom_decision(
            &moved,
            vec![cand(moved[1].clone()), cand(moved[2].clone())],
            Mode::On,
        ));
        assert_ne!(a.idempotency_key, b.idempotency_key);
    }

    #[test]
    fn on_merges_only_the_bottom_of_an_unregistered_chain() {
        let prs = stack(3);
        let a = act(bottom_decision(
            &prs,
            vec![cand(prs[1].clone()), cand(prs[2].clone())],
            Mode::On,
        ));
        assert!(matches!(a.kind, ActionKind::MergePr { .. }), "{:?}", a.kind);
        assert_eq!(
            a.reason,
            "merge PR #1; #2, #3 follow as each one below lands"
        );
        // A cleared child is not covered by a stack merge: it merges once it is the bottom.
        let c = AutoMergeContext {
            below: vec![cand(prs[0].clone()), cand(prs[1].clone())],
            ..am(Mode::On, &prs[2])
        };
        match decide_with(&prs[2], &[], &c) {
            Decision::Satisfied { reason, .. } => {
                assert!(reason.contains("merges once PR #2 lands"), "{reason}")
            }
            d => panic!("{d:?}"),
        }
    }

    /// A run that starts above the bottom of its registered stack: a request on its top (or
    /// on its bottom alone) would also merge the members below it, so nothing is sent until
    /// each of them is known merged.
    #[test]
    fn a_registered_run_above_an_unmerged_bottom_is_not_merged_as_a_stack() {
        let mut prs = stack(3);
        registered(&mut prs);
        // #2 reads as the bottom (it targets main, nothing linked below it), but GitHub's
        // stack still holds #1 below it.
        prs[1].change.target_branch = "main".into();
        let a = AutoMergeContext {
            above: vec![cand(prs[2].clone())],
            ..am(Mode::On, &prs[1])
        };
        let decide = |members: &[PrSnapshot]| {
            let c = RuleContext {
                auto_merge: &a,
                stack_members: members,
                ..ctx(TaskStatus::Delivering)
            };
            rule(&prs[1], &[], &c)
        };
        // #1 unread, or read open: nothing is sent, not even #2 alone (a merge of #2 would
        // merge #1 with it).
        for members in [vec![], vec![prs[0].clone(), prs[2].clone()]] {
            let why = skip_reason(decide(&members));
            assert!(
                why.starts_with("PR #2 waits on #1 below it in GitHub stack #42"),
                "{why}"
            );
        }
        // #1 merged: the run #2, #3 is the stack's open bottom.
        let mut merged = prs[0].clone();
        merged.change.state = CrState::Merged;
        let d = act(decide(&[merged, prs[2].clone()]));
        let ActionKind::MergeStack { up_to, heads, .. } = &d.kind else {
            panic!("{:?}", d.kind)
        };
        assert_eq!(*up_to, 3);
        assert_eq!(heads, &vec![(2, head(2)), (3, head(3))]);
        // A child above that run is not covered by its bottom's decision either.
        let c = AutoMergeContext {
            below: vec![cand(prs[1].clone())],
            ..am(Mode::On, &prs[2])
        };
        let open = [prs[0].clone(), prs[1].clone()];
        let rc = RuleContext {
            auto_merge: &c,
            stack_members: &open,
            ..ctx(TaskStatus::Delivering)
        };
        match rule(&prs[2], &[], &rc) {
            Decision::Satisfied { reason, .. } => {
                assert!(reason.contains("merges once PR #2 lands"), "{reason}")
            }
            d => panic!("{d:?}"),
        }
    }

    #[test]
    fn on_without_a_write_credential_merges_nothing() {
        let prs = stack(1);
        let a = am(Mode::On, &prs[0]);
        let c = RuleContext {
            auto_merge: &a,
            can_write: false,
            ..ctx(TaskStatus::Delivering)
        };
        let r = skip_reason(rule(&prs[0], &[], &c));
        assert!(r.contains("no write credential"), "{r}");
    }

    #[test]
    fn on_notes_a_later_gate_once_per_reason_and_not_an_early_one() {
        let mut red = pr(1, "feat/1", "main");
        red.checks.rollup = CheckRollup::Failing;
        let a = act(decide_with(&red, &[], &am(Mode::On, &red)));
        let ActionKind::NoteAutoMergeBlocked { reason } = &a.kind else {
            panic!("{:?}", a.kind)
        };
        assert!(reason.contains("CI is failing on PR #1"), "{reason}");
        assert!(
            a.idempotency_key
                .starts_with("auto_merge:blocked:github.com/acme/web#1:")
        );
        assert!(!a.kind.forge_write() && a.kind.needs_open_pr());
        let mut release = pr(1, "release-plz-1", "main");
        release.change.number = 1;
        let b = act(decide_with(&release, &[], &am(Mode::On, &release)));
        assert_ne!(
            a.idempotency_key, b.idempotency_key,
            "another reason, another note"
        );
        // A task not delivering yet, or a draft, is not worth a note.
        let s = pr(1, "feat/1", "main");
        let a2 = am(Mode::On, &s);
        let c = RuleContext {
            task: Some(link(TaskStatus::Claimed)),
            auto_merge: &a2,
            ..ctx(TaskStatus::Claimed)
        };
        assert!(matches!(rule(&s, &[], &c), Decision::Skip { .. }));
        // Shadow never notes.
        assert!(matches!(
            decide_with(&red, &[], &am(Mode::Shadow, &red)),
            Decision::Skip { .. }
        ));
    }

    #[test]
    fn a_patch_since_the_full_read_waits_for_another() {
        let mut s = pr(7, "feat/a", "main");
        let a = am(Mode::Shadow, &s);
        let read = decide_with(&s, &[], &a);
        assert!(!read.waits_for_read(), "{read:?}");
        s.read_started_at = Some(s.taken_at - time::Duration::minutes(2));
        s.patched_at = Some(s.taken_at - time::Duration::minutes(3));
        assert_eq!(decide_with(&s, &[], &a), read, "a patch before the read");
        // Received while the read ran: the read may not have seen it.
        s.patched_at = Some(s.taken_at - time::Duration::minutes(1));
        assert!(decide_with(&s, &[], &a).waits_for_read());
        // Off: nothing to merge, no read wanted.
        let off = decide_with(&s, &[], &am(Mode::Off, &s));
        assert!(!off.waits_for_read(), "{off:?}");
    }

    #[test]
    fn a_blocked_bottom_merges_nothing() {
        let mut prs = stack(2);
        prs[0].checks.rollup = CheckRollup::Failing;
        let d = bottom_decision(&prs, vec![cand(prs[1].clone())], Mode::Shadow);
        let r = skip_reason(d);
        assert!(r.contains("CI is failing on PR #1"), "{r}");
        assert!(!r.contains("would merge"), "{r}");
    }

    #[test]
    fn a_child_blocked_mid_stack_ends_the_prefix() {
        let mut prs = stack(3);
        prs[1].change.draft = true;
        let r = skip_reason(bottom_decision(
            &prs,
            vec![cand(prs[1].clone()), cand(prs[2].clone())],
            Mode::Shadow,
        ));
        assert!(r.starts_with("shadow: would merge #1 (up to #1)"), "{r}");
        assert!(r.contains("stops below PR #2: PR #2 is a draft"), "{r}");
    }

    #[test]
    fn a_pause_mark_mid_stack_ends_the_prefix() {
        let prs = stack(3);
        let mut paused = cand(prs[2].clone());
        paused.marks = vec![mark(&prs[2], PAUSE_MARK_RULE, json!({PAUSED: true}), AT)];
        let r = skip_reason(bottom_decision(
            &prs,
            vec![cand(prs[1].clone()), paused],
            Mode::Shadow,
        ));
        assert!(
            r.starts_with("shadow: would merge #1, #2 (up to #2)"),
            "{r}"
        );
        assert!(r.contains("auto-merge is paused on PR #3"), "{r}");
    }

    #[test]
    fn a_high_tier_or_release_child_ends_the_prefix() {
        let mut prs = stack(3);
        prs[1].change.files.push(file("migrations/x.sql"));
        let r = skip_reason(bottom_decision(
            &prs,
            vec![cand(prs[1].clone()), cand(prs[2].clone())],
            Mode::Shadow,
        ));
        assert!(r.starts_with("shadow: would merge #1 (up to #1)"), "{r}");
        assert!(r.contains("PR #2 is high risk"), "{r}");
        // A release PR at the bottom.
        let release = pr(1, "release-plz-x", "main");
        let r = skip_reason(bottom_decision(&[release], vec![], Mode::Shadow));
        assert!(r.contains("release PR"), "{r}");
    }

    #[test]
    fn a_child_waits_on_the_bottom_or_is_covered() {
        let prs = stack(3);
        let child_ctx = |below: Vec<Candidate>| AutoMergeContext {
            below,
            ..am(Mode::Shadow, &prs[2])
        };
        // Every PR below clears: covered by the bottom's decision.
        let d = decide_with(
            &prs[2],
            &[],
            &child_ctx(vec![cand(prs[0].clone()), cand(prs[1].clone())]),
        );
        match d {
            Decision::Satisfied { reason, .. } => {
                assert!(reason.contains("covered by PR #1"), "{reason}")
            }
            d => panic!("{d:?}"),
        }
        // The bottom does not clear: ready, waiting on it with its reason.
        let mut red = prs[0].clone();
        red.checks.rollup = CheckRollup::Failing;
        let r = skip_reason(decide_with(
            &prs[2],
            &[],
            &child_ctx(vec![cand(red), cand(prs[1].clone())]),
        ));
        assert!(
            r.starts_with("ready, waiting on #1 (CI is failing on PR #1"),
            "{r}"
        );
        // The child itself does not clear: its own reason.
        let mut draft = prs[2].clone();
        draft.change.draft = true;
        let r = skip_reason(decide_with(
            &draft,
            &[],
            &child_ctx(vec![cand(prs[0].clone()), cand(prs[1].clone())]),
        ));
        assert_eq!(r, "PR #3 is a draft");
    }

    #[test]
    fn a_stack_that_does_not_reach_the_default_branch_is_skipped() {
        let prs = stack(2);
        // #2 with nothing known below it.
        let r = skip_reason(decide_with(&prs[1], &[], &am(Mode::Shadow, &prs[1])));
        assert!(
            r.contains("no linked PR chain below it reaches `main`"),
            "{r}"
        );
    }

    #[test]
    fn off_says_so_and_a_queued_bottom_is_satisfied() {
        let s = pr(7, "feat/a", "main");
        assert_eq!(
            decide_with(&s, &[], &am(Mode::Off, &s)),
            Decision::skip(RuleId::AUTO_MERGE, "delivery.auto_merge is off")
        );
        let mut queued = s.clone();
        queued.merge_queue = Some(MergeQueueView {
            entry: Some(QueueEntry {
                state: QueueState::AwaitingChecks,
                position: 2,
                enqueued_at: None,
            }),
            removed: None,
        });
        assert!(matches!(
            decide_with(&queued, &[], &am(Mode::Shadow, &queued)),
            Decision::Satisfied { .. }
        ));
    }

    #[test]
    fn a_stale_child_ends_the_prefix() {
        let prs = stack(3);
        let mut old = cand(prs[1].clone());
        old.stale = Some("PR #2's snapshot is 45m old, older than the 30m the pass allows".into());
        let r = skip_reason(bottom_decision(
            &prs,
            vec![old, cand(prs[2].clone())],
            Mode::Shadow,
        ));
        assert!(r.starts_with("shadow: would merge #1 (up to #1)"), "{r}");
        assert!(
            r.contains("stops below PR #2: PR #2's snapshot is 45m old"),
            "{r}"
        );
    }

    #[test]
    fn a_child_off_the_bottoms_walk_is_not_covered() {
        let prs = stack(2);
        let a = AutoMergeContext {
            below: vec![cand(prs[0].clone())],
            not_walked: Some(
                "the stack walk from #1 ends at #1: sibling PRs #2, #5 both target `feat/1`".into(),
            ),
            ..am(Mode::Shadow, &prs[1])
        };
        let r = skip_reason(decide_with(&prs[1], &[], &a));
        assert_eq!(
            r,
            "ready, but not in PR #1's merge run: the stack walk from #1 ends at #1: sibling \
             PRs #2, #5 both target `feat/1`"
        );
    }

    #[test]
    fn a_result_seen_by_the_observer_first_still_gets_its_audit() {
        let s0 = pr(1, "feat/1", "main");
        let request = |audited: bool| {
            mark(
                &s0,
                REQUEST_MARK_RULE,
                json!({"up_to": 1, "heads": [[1, head(1)]], "evidence": ["#1 at 0000000"],
                       "stack": false, AUDITED: audited}),
                AT,
            )
        };
        let mut merged = s0.clone();
        merged.change.state = CrState::Merged;
        let a = act(decide_with(
            &merged,
            &[request(false)],
            &am(Mode::On, &merged),
        ));
        assert_eq!(
            a.idempotency_key,
            format!("auto_merge:audit:github.com/acme/web#1@{}", head(1))
        );
        assert_eq!(
            a.kind,
            ActionKind::RecordAutoMerge {
                up_to: 1,
                heads: vec![(1, head(1))],
                evidence: vec!["#1 at 0000000".into()],
                stack: false,
                task: None,
                requested_at: None,
                owner: false,
            }
        );
        assert!(a.kind.forge_write() && !a.kind.needs_open_pr());
        // A mark that names its request: the audit is that request's, keyed by it, so a
        // later request at the same head (after a pause and a resume) gets its own.
        let named = |id: &str| {
            mark(
                &s0,
                REQUEST_MARK_RULE,
                json!({"up_to": 1, "heads": [[1, head(1)]], "evidence": [], "stack": false,
                       REQUEST_ID: id, REQUESTED_AT: "2026-12-13T10:00:00Z", AUDITED: false}),
                AT,
            )
        };
        let first = act(decide_with(&merged, &[named("r1")], &am(Mode::On, &merged)));
        let second = act(decide_with(&merged, &[named("r2")], &am(Mode::On, &merged)));
        assert_eq!(
            first.idempotency_key,
            format!(
                "auto_merge:audit:github.com/acme/web#1@{}:request:r1",
                head(1)
            )
        );
        assert_ne!(first.idempotency_key, second.idempotency_key);
        assert!(matches!(
            first.kind,
            ActionKind::RecordAutoMerge { requested_at: Some(t), .. }
                if t == time::macros::datetime!(2026-12-13 10:00 UTC)
        ));
        // Recorded already, or no request at all: nothing owed.
        assert!(!matches!(
            decide_with(&merged, &[request(true)], &am(Mode::On, &merged)),
            Decision::Act(_)
        ));
        assert!(!matches!(
            decide_with(&merged, &[], &am(Mode::On, &merged)),
            Decision::Act(_)
        ));
        // Still open: the merge itself decides, not the audit.
        assert!(matches!(
            act(decide_with(&s0, &[request(false)], &am(Mode::On, &s0))).kind,
            ActionKind::MergePr { .. }
        ));
    }

    /// The observer's audit claims a queue entry only as the pause's dequeue does: one made
    /// within the slack of the open request. Someone else's enqueue at that head (or one
    /// whose time is unknown, or under a request without its time) is not Axle's.
    #[test]
    fn the_observers_audit_claims_only_the_requests_own_queue_entry() {
        let s = queued(pr(7, "feat/a", "main"));
        let open = |requested_at: Option<&str>| {
            let mut d = json!({"up_to": 7, "heads": [[7, head(7)]], "evidence": [],
                               "stack": false, REQUEST_ID: "r1", AUDITED: false});
            if let Some(t) = requested_at {
                d[REQUESTED_AT] = json!(t);
            }
            mark(&s, REQUEST_MARK_RULE, d, AT)
        };
        let audits = |s: &PrSnapshot, m: &EngineMark| {
            matches!(
                decide_with(s, std::slice::from_ref(m), &am(Mode::On, s)),
                Decision::Act(Action {
                    kind: ActionKind::RecordAutoMerge { .. },
                    ..
                })
            )
        };
        // Queued 30s after the request: its own entry.
        let own = open(Some("2026-12-09T10:59:30Z"));
        assert!(audits(&s, &own));
        // Queued two hours after the request (someone queued it), or the request has no
        // time (older marks), or the entry's time is unknown: not audited as Axle's.
        assert!(!audits(&s, &open(Some("2026-12-09T09:00:00Z"))));
        assert!(!audits(&s, &open(None)));
        // Queued a minute before the request: someone else's entry.
        assert!(!audits(&s, &open(Some("2026-12-09T11:01:00Z"))));
        let mut unknown = s.clone();
        unknown
            .merge_queue
            .as_mut()
            .unwrap()
            .entry
            .as_mut()
            .unwrap()
            .enqueued_at = None;
        assert!(!audits(&unknown, &own));
        // GitHub still held Axle's async request (its UUID on the mark): the late entry is
        // that request's result.
        let mut pending = open(Some("2026-12-09T09:00:00Z"));
        pending.detail[REQUEST_UUID] = json!("u1");
        assert!(audits(&s, &pending));
        // Audited as queued by the request, the late entry is still not the pause's to take
        // out: nothing ties it to the request.
        let paused = AutoMergeContext {
            paused: true,
            ..am(Mode::On, &s)
        };
        let mut late = open(Some("2026-12-09T09:00:00Z"));
        late.detail[AUDITED] = json!(true);
        late.detail[QUEUED] = json!(true);
        assert!(!matches!(
            decide_with(&s, std::slice::from_ref(&late), &paused),
            Decision::Act(_)
        ));
        // A merge at the head is still the request's, whatever the times.
        let mut merged = pr(7, "feat/a", "main");
        merged.change.state = CrState::Merged;
        assert!(audits(&merged, &open(None)));
        // A webhook patch leaves the queue time unknown: even with auto-merge off, the open
        // request waits for a full read instead of being dropped.
        unknown.read_started_at = Some(unknown.taken_at - time::Duration::minutes(2));
        unknown.patched_at = Some(unknown.taken_at - time::Duration::minutes(1));
        assert!(
            decide_with(
                &unknown,
                std::slice::from_ref(&own),
                &am(Mode::Off, &unknown)
            )
            .waits_for_read()
        );
    }

    /// The dequeue recorded on the stack's top (paused itself, or taken out when the PR
    /// below it was paused) re-arms the bottom's stack merge: its key changes with it.
    #[test]
    fn a_dequeue_recorded_on_the_top_re_arms_the_stack_key() {
        let mut prs = stack(2);
        registered(&mut prs);
        let plain = act(bottom_decision(&prs, vec![cand(prs[1].clone())], Mode::On));
        // The top, never paused itself, taken out of the queue at its head.
        let top_mark = |detail: serde_json::Value| mark(&prs[1], PAUSE_MARK_RULE, detail, AT);
        let taken = top_mark(json!({
            PAUSED: false,
            DEQUEUED_HEAD: head(2),
            DEQUEUED_AT: "2026-12-09T10:59:50Z",
        }));
        let with = |m: EngineMark| {
            let mut c = cand(prs[1].clone());
            c.marks = vec![m];
            act(bottom_decision(&prs, vec![c], Mode::On))
        };
        let first = with(taken);
        assert!(
            matches!(first.kind, ActionKind::MergeStack { .. }),
            "{:?}",
            first.kind
        );
        assert_ne!(first.idempotency_key, plain.idempotency_key);
        assert!(
            first
                .idempotency_key
                .ends_with(":resumed:#2=2026-12-09T10:59:50Z"),
            "{}",
            first.idempotency_key
        );
        // Paused on the top itself and resumed: the resume time keys it.
        let resumed = with(top_mark(json!({
            PAUSED: false,
            PAUSED_AT: "2026-12-13T10:00:00Z",
            DEQUEUED_HEAD: head(2),
            DEQUEUED_AT: "2026-12-09T10:59:50Z",
        })));
        assert!(
            resumed
                .idempotency_key
                .ends_with(":resumed:#2=2026-12-13T10:00:00Z"),
            "{}",
            resumed.idempotency_key
        );
        // Paused and resumed on the top earlier, then taken out again when a PR below it
        // was paused: the new dequeue keys it, not the older resume (whose stack send is
        // done already).
        let again = with(top_mark(json!({
            PAUSED: false,
            PAUSED_AT: "2026-12-13T10:00:00Z",
            DEQUEUED_HEAD: head(2),
            DEQUEUED_AT: "2026-12-13T11:00:00Z",
        })));
        assert!(
            again
                .idempotency_key
                .ends_with(":resumed:#2=2026-12-13T11:00:00Z"),
            "{}",
            again.idempotency_key
        );
        // A top's mark that holds only the dequeue (no `paused`: written field by field,
        // never paused itself) is not paused, and re-arms the stack the same way.
        let bare = with(top_mark(json!({
            DEQUEUED_HEAD: head(2),
            DEQUEUED_AT: "2026-12-09T10:59:50Z",
        })));
        assert_eq!(bare.idempotency_key, first.idempotency_key);
    }

    #[test]
    fn a_resume_after_axles_own_dequeue_re_arms_the_head() {
        let mut s = pr(1, "feat/1", "main");
        s.merge_queue = Some(MergeQueueView {
            entry: None,
            removed: Some(QueueRemoval {
                id: "R1".into(),
                at: AT,
                reason: None,
                head_sha: Some(head(1)),
                failed_jobs: vec![],
                failed_test: None,
                group_sha: None,
                run_url: None,
            }),
        });
        // A removal that was not Axle's: held.
        fails(
            gate_of(
                &s,
                &[],
                &Some(link(TaskStatus::Delivering)),
                &am(Mode::On, &s),
            ),
            "removed from the merge queue",
        );
        // Axle's pause took it out at this head, then Resume: re-armed, under a fresh key.
        let resumed = mark(
            &s,
            PAUSE_MARK_RULE,
            json!({
                PAUSED: false,
                PAUSED_AT: "2026-12-13T10:00:00Z",
                DEQUEUED_HEAD: head(1),
                DEQUEUED_AT: "2026-12-09T10:59:50Z",
            }),
            AT,
        );
        let a = act(decide_with(
            &s,
            std::slice::from_ref(&resumed),
            &am(Mode::On, &s),
        ));
        assert_eq!(
            a.idempotency_key,
            format!(
                "auto_merge:github.com/acme/web#1@{}:resumed:2026-12-13T10:00:00Z",
                head(1)
            )
        );
        // Resumed promptly, re-enqueued, and removed by GitHub within the dequeue's slack
        // but after the resume: not Axle's.
        let prompt = mark(
            &s,
            PAUSE_MARK_RULE,
            json!({
                PAUSED: false,
                PAUSED_AT: "2026-12-09T10:59:55Z",
                DEQUEUED_HEAD: head(1),
                DEQUEUED_AT: "2026-12-09T10:59:50Z",
            }),
            AT,
        );
        fails(
            gate_of(
                &s,
                std::slice::from_ref(&prompt),
                &Some(link(TaskStatus::Delivering)),
                &am(Mode::On, &s),
            ),
            "removed from the merge queue",
        );
        // Paused and resumed earlier, then taken out again by Axle (the PR below it paused):
        // the removal near that newer dequeue is Axle's, whatever the older resume says.
        let redequeued = mark(
            &s,
            PAUSE_MARK_RULE,
            json!({
                PAUSED: false,
                PAUSED_AT: "2026-12-09T10:30:00Z",
                DEQUEUED_HEAD: head(1),
                DEQUEUED_AT: "2026-12-09T10:59:50Z",
            }),
            AT,
        );
        let a = act(decide_with(
            &s,
            std::slice::from_ref(&redequeued),
            &am(Mode::On, &s),
        ));
        assert!(
            a.idempotency_key.ends_with(":resumed:2026-12-09T10:59:50Z"),
            "{}",
            a.idempotency_key
        );
        // Re-enqueued after the resume, then removed by GitHub at the same head (a
        // merge-group CI failure): that removal is not Axle's, so it holds the PR.
        let mut later = s.clone();
        later
            .merge_queue
            .as_mut()
            .unwrap()
            .removed
            .as_mut()
            .unwrap()
            .at = AT + time::Duration::minutes(45);
        fails(
            gate_of(
                &later,
                std::slice::from_ref(&resumed),
                &Some(link(TaskStatus::Delivering)),
                &am(Mode::On, &later),
            ),
            "removed from the merge queue",
        );
    }

    /// An unresolved Codex finding of `severity` raised on an earlier head (outdated now).
    fn old_thread(id: &str, severity: &str) -> Thread {
        Thread {
            resolved: false,
            outdated: true,
            path: Some("deploy/values.yaml".into()),
            line: Some(3),
            side: Some("RIGHT".into()),
            first: Some(crate::delivery::engine::review::tests::comment(
                id,
                codex(),
                &format!("**![{severity} Badge](x) Land stateless MCP first**\n\nWhy."),
                AT - time::Duration::hours(8),
            )),
            number: None,
            repliers: Vec::new(),
            last: None,
            replies: Vec::new(),
        }
    }

    /// #453: two unresolved P1 threads raised on an earlier head, then a push and a clean
    /// Codex round on the new head.
    fn reviewed_over_open_threads() -> PrSnapshot {
        let mut s = pr(7, "feat/a", "main");
        s.reviews.items.insert(
            0,
            review(codex(), "0ld000000", Some(2), AT - time::Duration::hours(8)),
        );
        s.threads.items = vec![old_thread("T1", "P1"), old_thread("T2", "P1")];
        s
    }

    fn queued(mut s: PrSnapshot) -> PrSnapshot {
        s.merge_queue = Some(MergeQueueView {
            entry: Some(QueueEntry {
                state: QueueState::Queued,
                position: 1,
                enqueued_at: Some(AT),
            }),
            removed: None,
        });
        s
    }

    #[test]
    fn a_clean_round_on_a_new_head_does_not_settle_older_threads() {
        let s = reviewed_over_open_threads();
        let task = Some(link(TaskStatus::Delivering));
        fails(
            gate_of(&s, &[], &task, &am(Mode::On, &s)),
            "2 unresolved review thread(s)",
        );
        match decide_with(&s, &[], &am(Mode::On, &s)) {
            Decision::Act(a) => assert!(
                matches!(a.kind, ActionKind::NoteAutoMergeBlocked { ref reason }
                    if reason.contains("unresolved review thread")),
                "{a:?}"
            ),
            other => panic!("expected the blocked note, got {other:?}"),
        }
        // Resolved: the clean round on the head is enough again.
        let mut settled = s.clone();
        for t in &mut settled.threads.items {
            t.resolved = true;
        }
        assert_eq!(
            gate_of(&settled, &[], &task, &am(Mode::On, &settled)),
            Gate::Ready { note: None }
        );
    }

    #[test]
    fn a_queued_pr_with_a_blocking_thread_is_taken_out() {
        let s = queued(reviewed_over_open_threads());
        let Decision::Act(a) = decide_with(&s, &[], &am(Mode::On, &s)) else {
            panic!("expected the dequeue");
        };
        assert_eq!(a.rule, RuleId::AUTO_MERGE);
        match &a.kind {
            ActionKind::DequeueBlocked { head: h, threads } => {
                assert_eq!(*h, head(7));
                assert_eq!(threads.len(), 2);
                assert_eq!(threads[0].comment_id, "T1");
                assert!(
                    threads[0].title.contains("Land stateless MCP first"),
                    "{threads:?}"
                );
            }
            other => panic!("expected the dequeue, got {other:?}"),
        }
        assert!(a.idempotency_key.starts_with("auto_merge:dequeue:"));
        // Queued again at the same head (a later entry): a new dequeue, not the done one.
        let mut again = s.clone();
        again
            .merge_queue
            .as_mut()
            .unwrap()
            .entry
            .as_mut()
            .unwrap()
            .enqueued_at = Some(AT + time::Duration::hours(1));
        let Decision::Act(b) = decide_with(&again, &[], &am(Mode::On, &again)) else {
            panic!("expected the dequeue");
        };
        assert_ne!(a.idempotency_key, b.idempotency_key);
        // Whatever the task's status (#453's task was blocked).
        let c = RuleContext {
            auto_merge: &am(Mode::On, &s),
            ..ctx(TaskStatus::Blocked)
        };
        assert!(matches!(
            rule(&s, &[], &c),
            Decision::Act(Action {
                kind: ActionKind::DequeueBlocked { .. },
                ..
            })
        ));
        // Not in shadow, not while paused, and never below the blocking severity.
        assert!(!matches!(
            decide_with(&s, &[], &am(Mode::Shadow, &s)),
            Decision::Act(_)
        ));
        let paused = AutoMergeContext {
            paused: true,
            ..am(Mode::On, &s)
        };
        assert!(!matches!(decide_with(&s, &[], &paused), Decision::Act(_)));
        let mut minor = s.clone();
        minor.threads.items = vec![old_thread("T3", "P3")];
        assert!(matches!(
            decide_with(&minor, &[], &am(Mode::On, &minor)),
            Decision::Satisfied { .. }
        ));
        // No write credential: says why, sends nothing.
        let c = RuleContext {
            auto_merge: &am(Mode::On, &s),
            can_write: false,
            ..ctx(TaskStatus::Delivering)
        };
        match rule(&s, &[], &c) {
            Decision::Skip { reason, .. } => assert!(reason.contains("no write credential")),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn paused_everywhere_takes_out_only_what_axle_queued() {
        let s = queued(pr(7, "feat/a", "main"));
        let paused = AutoMergeContext {
            paused: true,
            ..am(Mode::On, &s)
        };
        // Queued by someone else: it stays.
        assert!(!matches!(decide_with(&s, &[], &paused), Decision::Act(_)));
        // Queued by Axle (its request mark at the head, audited): taken out, once per request.
        let req = mark(
            &s,
            REQUEST_MARK_RULE,
            json!({"up_to": 7, "heads": [[7, head(7)]], REQUEST_ID: "r1", AUDITED: true,
                   QUEUED: true, REQUESTED_AT: "2026-12-09T10:59:30Z"}),
            AT,
        );
        let Decision::Act(a) = decide_with(&s, std::slice::from_ref(&req), &paused) else {
            panic!("expected the dequeue");
        };
        assert_eq!(
            a.kind,
            ActionKind::DequeuePaused {
                head: head(7),
                enqueued_at: AT
            }
        );
        assert_eq!(
            a.idempotency_key,
            format!(
                "auto_merge:pause_dequeue:{}@{}:request:r1",
                pr_label(&s),
                head(7)
            )
        );
        // Not a request that did not queue it (refused, say).
        let mut refused = req.clone();
        refused.detail.as_object_mut().unwrap().remove(QUEUED);
        assert!(!matches!(
            decide_with(&s, std::slice::from_ref(&refused), &paused),
            Decision::Act(_)
        ));
        // Not unpaused, not in shadow, not off the queue, not at an older head's request.
        let marks = std::slice::from_ref(&req);
        // Not an entry made long after the request (queued again by someone after a
        // removal), nor one whose enqueue time is unknown.
        let mut requeued = s.clone();
        requeued
            .merge_queue
            .as_mut()
            .unwrap()
            .entry
            .as_mut()
            .unwrap()
            .enqueued_at = Some(AT + time::Duration::hours(2));
        assert!(!matches!(
            decide_with(&requeued, marks, &paused),
            Decision::Act(_)
        ));
        let mut unknown = s.clone();
        unknown
            .merge_queue
            .as_mut()
            .unwrap()
            .entry
            .as_mut()
            .unwrap()
            .enqueued_at = None;
        assert!(!matches!(
            decide_with(&unknown, marks, &paused),
            Decision::Act(_)
        ));
        assert!(!matches!(
            decide_with(&s, marks, &am(Mode::On, &s)),
            Decision::Act(_)
        ));
        let shadow = AutoMergeContext {
            mode: Mode::Shadow,
            ..paused.clone()
        };
        assert!(!matches!(decide_with(&s, marks, &shadow), Decision::Act(_)));
        let out = pr(7, "feat/a", "main");
        assert!(!matches!(
            decide_with(&out, marks, &paused),
            Decision::Act(_)
        ));
        let mut older = req.clone();
        older.head_sha = "0ld000000".into();
        assert!(!matches!(
            decide_with(&s, std::slice::from_ref(&older), &paused),
            Decision::Act(_)
        ));
        // No write credential: says why, sends nothing.
        let c = RuleContext {
            auto_merge: &paused,
            can_write: false,
            ..ctx(TaskStatus::Delivering)
        };
        match rule(&s, marks, &c) {
            Decision::Skip { reason, .. } => assert!(reason.contains("no write credential")),
            other => panic!("{other:?}"),
        }
    }

    /// The owner-wide pause took the PR out, the pause was lifted (no resume on the PR),
    /// auto-merge queued it again, and GitHub removed it within the dequeue's slack: that
    /// removal is GitHub's, so it holds the PR; the dequeue itself still re-arms it.
    #[test]
    fn a_removal_after_a_requeue_since_a_global_pause_dequeue_is_not_axles() {
        let removal = |at| {
            let mut s = pr(1, "feat/1", "main");
            s.merge_queue = Some(MergeQueueView {
                entry: None,
                removed: Some(QueueRemoval {
                    id: "R".into(),
                    at,
                    reason: None,
                    head_sha: Some(head(1)),
                    failed_jobs: vec![],
                    failed_test: None,
                    group_sha: None,
                    run_url: None,
                }),
            });
            s
        };
        let s = removal(AT);
        // The global pause's dequeue: only the dequeue's fields, no `paused`.
        let dequeued = mark(
            &s,
            PAUSE_MARK_RULE,
            json!({ DEQUEUED_HEAD: head(1), DEQUEUED_AT: "2026-12-09T11:00:00Z" }),
            AT,
        );
        let requeued = mark(
            &s,
            REQUEST_MARK_RULE,
            json!({ REQUEST_ID: "r2", REQUESTED_AT: "2026-12-09T11:00:30Z", QUEUED: true }),
            AT + time::Duration::seconds(30),
        );
        let marks = [dequeued.clone(), requeued];
        let task = Some(link(TaskStatus::Delivering));
        // The dequeue's own removal: Axle's, so the PR is not held for it.
        let own = removal(AT + time::Duration::seconds(1));
        assert!(removal_is_own_dequeue(
            own.dequeued().unwrap(),
            &marks,
            &head(1)
        ));
        // GitHub's removal of the new entry, a minute later: not Axle's, held.
        let later = removal(AT + time::Duration::seconds(60));
        assert!(!removal_is_own_dequeue(
            later.dequeued().unwrap(),
            &marks,
            &head(1)
        ));
        fails(
            gate_of(&later, &marks, &task, &am(Mode::On, &later)),
            "removed from the merge queue",
        );
        // Without the later request the same removal would read as Axle's.
        assert!(removal_is_own_dequeue(
            later.dequeued().unwrap(),
            std::slice::from_ref(&dequeued),
            &head(1)
        ));
    }
}
