//! The `task_spans` area: the task timeline's read model
//! (docs/superpowers/specs/2026-12-18-task-timeline.md). One row per interval or point event
//! of a task, written in the transaction of the change it records. Both backends share the
//! rules here.
//!
//! - **Agent work and blocks:** every task event that can move a task's status or wait runs
//!   `task_span_steps` on the task row as the event leaves it, in the event's transaction
//!   (`insert_event`).
//! - **Delivery stages:** each stage's first `task_stages` row writes a `delivery` point.
//! - **CI:** a CI write that changes a PR head's state runs `ci_step`.
//! - **Owner waits:** each `delivery_waits` episode is mirrored to an `owner` span (keyed by
//!   the wait's id) when it opens and ends, so the lane agrees with Metrics.
//! - **Delegations:** each linked delegation is one `delegation` span keyed by its id, whose
//!   end follows the delegation's `finished_at`.
//! - **Pushes:** a PR snapshot with a new head records a `push` point; it ends the PR's open
//!   CI and review spans of older heads.
//! - **Review rounds:** a review request Axle claims opens a `review` round; the review of
//!   that head, a replacement request or a new head ends it.
//!
//! A span with a `ref` (its source identity) is written once (a unique index); closing a span
//! only sets its `ended_at` (and, for a CI episode or review round, its label to the result).
//!
//! **Backfill** (`Store::backfill_task_spans`): a per-scope worker job rebuilds the spans of
//! history written before the writers, a batch of tasks per call, each task in its own
//! transaction under its row lock. It replays the task's events through the same rule
//! (`replay_task_events`), copies its `delivery_waits`, delegations and `task_stages`, and
//! writes each span with its live `ref`, so a span a writer already wrote is kept and a rerun
//! writes nothing. Pushes, CI episodes and review rounds are not rebuilt: no durable per-head
//! history keys them as the writers do. Progress is a `rollup_state` row (`SPAN_BACKFILL`).

use time::OffsetDateTime;
use uuid::Uuid;

use crate::domain::{TaskEvent, TaskEventKind, TaskId};
use crate::store::WaitKind;

/// A timeline lane: visual grouping, not a task state; lanes overlap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SpanLane {
    Owner,
    Agent,
    Ci,
    Review,
    Delivery,
    Delegation,
    Push,
}

impl SpanLane {
    pub const ALL: [SpanLane; 7] = [
        SpanLane::Owner,
        SpanLane::Agent,
        SpanLane::Ci,
        SpanLane::Review,
        SpanLane::Delivery,
        SpanLane::Delegation,
        SpanLane::Push,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Agent => "agent",
            Self::Ci => "ci",
            Self::Review => "review",
            Self::Delivery => "delivery",
            Self::Delegation => "delegation",
            Self::Push => "push",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|l| l.as_str() == s)
    }
}

/// One stored span.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskSpan {
    pub id: Uuid,
    pub task_id: TaskId,
    pub lane: SpanLane,
    pub kind: String,
    pub started_at: OffsetDateTime,
    /// `None` while the interval is live; a point ends when it starts.
    pub ended_at: Option<OffsetDateTime>,
    /// The source identity: an event, delegation or wait id, or a PR head key.
    pub source_ref: Option<String>,
    /// Short display text, never markup.
    pub label: String,
}

/// A span to write (once, when it has a `source_ref`).
#[derive(Debug, Clone, Copy)]
pub struct NewSpan<'a> {
    pub task: TaskId,
    pub lane: SpanLane,
    pub kind: &'a str,
    pub source_ref: Option<&'a str>,
    pub label: &'a str,
    pub started_at: OffsetDateTime,
    /// `Some(started_at)` for a point, `None` for an open interval.
    pub ended_at: Option<OffsetDateTime>,
}

/// Ends `task`'s open spans of `lane` and `kind` at `at` (never before one started): those
/// whose `ref` starts with `prefix` and not with `except`, when set. `label` replaces theirs.
#[derive(Debug, Clone, Copy)]
pub struct SpanEnd<'a> {
    pub task: TaskId,
    pub lane: SpanLane,
    pub kind: &'a str,
    pub prefix: Option<&'a str>,
    pub except: Option<&'a str>,
    pub at: OffsetDateTime,
    pub label: Option<&'a str>,
}

/// A page of spans of several tasks (`Store::task_spans_page`), newest start first.
#[derive(Debug, Clone, Copy)]
pub struct SpanPage<'a> {
    pub tasks: &'a [TaskId],
    /// Only these lanes; empty is every lane.
    pub lanes: &'a [SpanLane],
    /// Only spans still live or ended at or after this.
    pub since: Option<OffsetDateTime>,
    /// Only spans that started at or before this.
    pub until: Option<OffsetDateTime>,
    /// Only spans before this one in `(started_at, id)` order (the older page).
    pub before: Option<(OffsetDateTime, Uuid)>,
    pub limit: u32,
}

/// The longest label stored.
pub const SPAN_LABEL_MAX: usize = 200;

/// The span kinds the writers use.
pub mod span_kind {
    pub const WORK: &str = "work";
    pub const BLOCKED: &str = "blocked";
    /// The mark of a `blocked` event (the interval, when there is one, is `BLOCKED`).
    pub const BLOCK: &str = "block";
    pub const CI_EPISODE: &str = "ci_episode";
    pub const PUSH: &str = "push";
    pub const ROUND: &str = "round";
    pub const SUBAGENT: &str = "subagent";
    /// The task is in `review` (an `agent` interval; WIP by status reads it).
    pub const REVIEW: &str = "review";
    /// The task is `delivering` (an `agent` interval; WIP by status reads it).
    pub const DELIVERING: &str = "delivering";
}

/// The key of PR `repo`#`number` at `head`: `owner/name#7@<sha>`. A push's `ref`, and the
/// start of a CI episode's or review round's.
pub fn pr_head_ref(repo: &str, number: i64, head: &str) -> String {
    format!("{repo}#{number}@{}", head.to_ascii_lowercase())
}

/// The start every span key of PR `repo`#`number` shares.
pub fn pr_ref_prefix(repo: &str, number: i64) -> String {
    format!("{repo}#{number}@")
}

/// The head a PR span key names (`pr_head_ref`, then `#…` for a CI episode or round).
pub fn ref_head<'a>(source_ref: &'a str, prefix: &str) -> Option<&'a str> {
    let rest = source_ref.strip_prefix(prefix)?;
    Some(rest.split('#').next().unwrap_or(rest))
}

/// Whether two commit ids name the same commit (one may be abbreviated).
pub fn same_commit(a: &str, b: &str) -> bool {
    let (a, b) = (a.to_ascii_lowercase(), b.to_ascii_lowercase());
    !a.is_empty() && !b.is_empty() && (a.starts_with(&b) || b.starts_with(&a))
}

/// A short commit id for labels.
pub fn short_sha(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

/// A task row as an event leaves it.
#[derive(Debug, Clone, Copy)]
pub struct SpanTaskState<'a> {
    pub status: &'a str,
    pub waiting_kind: Option<&'a str>,
}

/// What a task event does to the task's spans. `Open` and `Point` carry the span's `ref`;
/// `Close` ends every open span of the lane and kind, at the event's time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpanStep {
    Point {
        lane: SpanLane,
        kind: String,
        source_ref: String,
        label: String,
    },
    Open {
        lane: SpanLane,
        kind: &'static str,
        source_ref: String,
        label: String,
    },
    Close {
        lane: SpanLane,
        kind: &'static str,
    },
}

/// Whether an event of `kind` can change the task's spans.
pub fn span_follows(kind: TaskEventKind) -> bool {
    use TaskEventKind as K;
    matches!(
        kind,
        K::Created
            | K::Claimed
            | K::Released
            | K::Blocked
            | K::BlockUpdated
            | K::Unblocked
            | K::Review
            | K::Done
            | K::Cancelled
            | K::LeaseExpiredTakeover
            | K::ForceReleased
            | K::ChildrenComplete
            | K::PlanSubmitted
            | K::PlanApproved
            | K::PlanChangesRequested
            | K::Reopened
            | K::Queued
            | K::RequestApproved
            | K::RequestDeclined
            | K::Delivered
            | K::PrLinked
    )
}

/// The spans `event` opens, closes or marks, given the task row as it leaves the event
/// (`None`: the task is gone) and the `(lane, kind)` of the task's open spans.
///
/// - `agent`/`work`: open while the task is `claimed` or `planning`; a new claim (`claimed`,
///   a lease takeover) ends the previous one and starts its own. Renewals change nothing.
/// - `agent`/`blocked`: open while the task is blocked on anything but the owner (the
///   owner's blocks are `delivery_waits` episodes, mirrored to the `owner` lane).
/// - `block` point: each `blocked` event, on the owner's lane when it waits on them.
/// - `agent`/`review` and `agent`/`delivering`: open while the task is in that status.
pub fn task_span_steps(
    event: &TaskEvent,
    state: Option<SpanTaskState<'_>>,
    open: &[(SpanLane, String)],
) -> Vec<SpanStep> {
    let is_open = |lane: SpanLane, k: &str| open.iter().any(|(l, o)| *l == lane && o == k);
    let status = state.map(|s| s.status);
    let waiting = state.and_then(|s| s.waiting_kind);
    let mut out = Vec::new();

    let working = matches!(status, Some("claimed" | "planning"));
    let working_now = is_open(SpanLane::Agent, span_kind::WORK);
    let new_claim = matches!(
        event.kind,
        TaskEventKind::Claimed | TaskEventKind::LeaseExpiredTakeover
    );
    if working_now && (!working || new_claim) {
        out.push(SpanStep::Close {
            lane: SpanLane::Agent,
            kind: span_kind::WORK,
        });
    }
    if working && (!working_now || new_claim) {
        out.push(SpanStep::Open {
            lane: SpanLane::Agent,
            kind: span_kind::WORK,
            source_ref: event.id.to_string(),
            label: "Agent working".to_string(),
        });
    }

    let blocked_other = status == Some("blocked") && waiting != Some("human");
    let blocked_now = is_open(SpanLane::Agent, span_kind::BLOCKED);
    if blocked_now && !blocked_other {
        out.push(SpanStep::Close {
            lane: SpanLane::Agent,
            kind: span_kind::BLOCKED,
        });
    }
    if blocked_other && !blocked_now {
        out.push(SpanStep::Open {
            lane: SpanLane::Agent,
            kind: span_kind::BLOCKED,
            source_ref: event.id.to_string(),
            label: blocked_label(waiting),
        });
    }

    for (kind, word, label) in [
        (span_kind::REVIEW, "review", "In review"),
        (span_kind::DELIVERING, "delivering", "Delivering"),
    ] {
        let on = status == Some(word);
        let now = is_open(SpanLane::Agent, kind);
        if now && !on {
            out.push(SpanStep::Close {
                lane: SpanLane::Agent,
                kind,
            });
        }
        if on && !now {
            out.push(SpanStep::Open {
                lane: SpanLane::Agent,
                kind,
                source_ref: event.id.to_string(),
                label: label.to_string(),
            });
        }
    }

    if event.kind == TaskEventKind::Blocked {
        let lane = if waiting == Some("human") {
            SpanLane::Owner
        } else {
            SpanLane::Agent
        };
        out.push(SpanStep::Point {
            lane,
            kind: span_kind::BLOCK.to_string(),
            source_ref: event.id.to_string(),
            label: blocked_label(waiting),
        });
    }

    out
}

/// A delivery stage's point label.
pub fn stage_label(stage: &str) -> String {
    format!("Reached {}", stage.replace('_', " "))
}

fn blocked_label(waiting: Option<&str>) -> String {
    match waiting {
        Some("human") => "Blocked on the owner".to_string(),
        Some(w) => format!("Blocked on {}", w.replace('_', " ")),
        None => "Blocked".to_string(),
    }
}

/// The `rollup_state.domain` that records the backfill's progress (`Store::backfill_task_spans`):
/// `cursor` is the `created_at` of the last task read, `NULL` once every task was.
pub const SPAN_BACKFILL: &str = "task_spans";
/// The backfill's version: a stored progress of another version starts it over, so every
/// task is read again (its stored spans are kept; only the missing ones are written). 2:
/// the `review` and `delivering` intervals.
pub const SPAN_BACKFILL_VERSION: i64 = 2;

/// What one backfill batch did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SpanBackfill {
    /// Tasks whose history this call read.
    pub tasks: u64,
    /// Every task was read; later calls do nothing.
    pub done: bool,
}

/// A span the backfill rebuilt from history, written once by its `source_ref`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RebuiltSpan {
    pub lane: SpanLane,
    pub kind: String,
    pub source_ref: String,
    pub label: String,
    pub started_at: OffsetDateTime,
    pub ended_at: Option<OffsetDateTime>,
}

impl RebuiltSpan {
    pub fn as_new(&self, task: TaskId) -> NewSpan<'_> {
        NewSpan {
            task,
            lane: self.lane,
            kind: &self.kind,
            source_ref: Some(&self.source_ref),
            label: &self.label,
            started_at: self.started_at,
            ended_at: self.ended_at,
        }
    }

    /// A `delivery_waits` episode, as `mirror_waits` writes it. A ready-to-merge wait
    /// starts when the delivery engine first saw the PR ready, not when it became so.
    pub fn wait(
        id: &str,
        kind: WaitKind,
        started_at: OffsetDateTime,
        ended_at: Option<OffsetDateTime>,
    ) -> Self {
        let label = match kind {
            WaitKind::ReadyToMerge => "Ready to merge (from when Axle first saw it)",
            k => k.label(),
        };
        Self {
            lane: SpanLane::Owner,
            kind: kind.as_str().to_string(),
            source_ref: id.to_string(),
            label: label.to_string(),
            started_at,
            ended_at,
        }
    }

    /// A delegation linked to the task; open while its stop was never seen.
    pub fn delegation(
        id: &str,
        description: &str,
        started_at: OffsetDateTime,
        ended_at: Option<OffsetDateTime>,
    ) -> Self {
        Self {
            lane: SpanLane::Delegation,
            kind: span_kind::SUBAGENT.to_string(),
            source_ref: id.to_string(),
            label: description.to_string(),
            started_at,
            ended_at,
        }
    }

    /// A delivery stage's first `task_stages` row, as `stage_reached` writes it.
    pub fn stage(stage: &str, at: OffsetDateTime) -> Self {
        Self {
            lane: SpanLane::Delivery,
            kind: stage.to_string(),
            source_ref: stage.to_string(),
            label: stage_label(stage),
            started_at: at,
            ended_at: Some(at),
        }
    }
}

/// The task row the replay ends at: spans it no longer supports end at `updated_at`.
#[derive(Debug, Clone, Copy)]
pub struct ReplayEnd<'a> {
    pub state: SpanTaskState<'a>,
    pub updated_at: OffsetDateTime,
    /// A claim from `open` plans first (`requires_plan` or `plan_only`) until a plan is
    /// approved.
    pub plans: bool,
}

/// The suffix of a rebuilt span whose end is the task's last change, not an event.
pub const END_ESTIMATED: &str = " (end estimated)";

/// The `agent` and block spans `events` (one task's history, in `(created_at, id)` order)
/// write when replayed through `task_span_steps`, the live writers' rule, so each span has
/// the `ref` and label the live writer gives it. Events store no status, so each event's
/// status is the one its kind moves the task to (`replayed_state`). A span still open after
/// the last event that `end` (the task row now) does not support ends at the row's last
/// change, labelled as estimated.
pub fn replay_task_events(events: &[TaskEvent], end: Option<ReplayEnd<'_>>) -> Vec<RebuiltSpan> {
    let mut out: Vec<RebuiltSpan> = Vec::new();
    let mut state = Replayed {
        status: "open",
        waiting: None,
        by_autonomy: false,
        plans: end.is_some_and(|e| e.plans),
        approved: false,
    };
    let mut last = None;
    for event in events.iter().filter(|e| span_follows(e.kind)) {
        state = replayed_state(event, state);
        let st = SpanTaskState {
            status: state.status,
            waiting_kind: state.waiting,
        };
        let steps = task_span_steps(event, Some(st), &open_agent(&out));
        apply_steps(&mut out, steps, event.at, "");
        last = Some(event);
    }
    if let (Some(end), Some(last)) = (end, last) {
        // A renewal-like step at the row's state: only its closes apply.
        let probe = TaskEvent {
            kind: TaskEventKind::Renewed,
            ..last.clone()
        };
        let closes = task_span_steps(&probe, Some(end.state), &open_agent(&out))
            .into_iter()
            .filter(|s| matches!(s, SpanStep::Close { .. }))
            .collect();
        apply_steps(&mut out, closes, end.updated_at, END_ESTIMATED);
        // A row in review or delivering whose history does not say when it got there (a
        // completion or link from before the events said so): open from its last event.
        let opens = task_span_steps(last, Some(end.state), &open_agent(&out))
            .into_iter()
            .filter_map(|s| match s {
                SpanStep::Open {
                    lane,
                    kind,
                    source_ref,
                    label,
                } if kind == span_kind::REVIEW || kind == span_kind::DELIVERING => {
                    Some(SpanStep::Open {
                        lane,
                        kind,
                        source_ref,
                        label: label + START_ESTIMATED,
                    })
                }
                _ => None,
            })
            .collect();
        apply_steps(&mut out, opens, last.at, "");
    }
    out
}

/// The suffix of a rebuilt span whose start is the task's last event, not the change that
/// put it in that status.
pub const START_ESTIMATED: &str = " (start estimated)";

fn open_agent(spans: &[RebuiltSpan]) -> Vec<(SpanLane, String)> {
    spans
        .iter()
        .filter(|s| s.lane == SpanLane::Agent && s.ended_at.is_none())
        .map(|s| (s.lane, s.kind.clone()))
        .collect()
}

fn apply_steps(out: &mut Vec<RebuiltSpan>, steps: Vec<SpanStep>, at: OffsetDateTime, suffix: &str) {
    for step in steps {
        match step {
            SpanStep::Point {
                lane,
                kind,
                source_ref,
                label,
            } => out.push(RebuiltSpan {
                lane,
                kind,
                source_ref,
                label,
                started_at: at,
                ended_at: Some(at),
            }),
            SpanStep::Open {
                lane,
                kind,
                source_ref,
                label,
            } => out.push(RebuiltSpan {
                lane,
                kind: kind.to_string(),
                source_ref,
                label,
                started_at: at,
                ended_at: None,
            }),
            SpanStep::Close { lane, kind } => {
                for s in out
                    .iter_mut()
                    .filter(|s| s.lane == lane && s.kind == kind && s.ended_at.is_none())
                {
                    s.ended_at = Some(at.max(s.started_at));
                    s.label.push_str(suffix);
                }
            }
        }
    }
}

/// A task's state during the replay.
#[derive(Debug, Clone, Copy)]
struct Replayed {
    status: &'static str,
    waiting: Option<&'static str>,
    /// The current block is autonomy's own (`blocked` with payload `by: "autonomy"`), which
    /// the parent rule lifts when the children close.
    by_autonomy: bool,
    /// The task plans before it builds, and whether a plan was approved yet.
    plans: bool,
    approved: bool,
}

/// The state `event` leaves its task in, from `prev`: what each kind's transition writes
/// (`service::tasks`, `store::tasks`, the parent rule in each backend's `common.rs`). Kinds
/// that move nothing keep `prev`.
fn replayed_state(event: &TaskEvent, prev: Replayed) -> Replayed {
    use TaskEventKind as K;
    let payload = |key: &str| event.payload.as_ref().and_then(|p| p.get(key));
    let waiting = || {
        let w = payload("waiting_on")?.as_object()?;
        ["human", "task", "external"]
            .into_iter()
            .find(|k| w.contains_key(*k))
    };
    let to = |status, waiting| Replayed {
        status,
        waiting,
        by_autonomy: false,
        ..prev
    };
    match event.kind {
        K::Created | K::Released | K::ForceReleased | K::RequestApproved => to("open", None),
        // The claim's own rule: from `open` a task that plans first plans until its plan is
        // approved; a planning task keeps planning.
        K::Claimed | K::LeaseExpiredTakeover
            if prev.status == "planning"
                || (prev.status == "open" && prev.plans && !prev.approved) =>
        {
            to("planning", None)
        }
        K::Claimed | K::LeaseExpiredTakeover | K::Reopened => to("claimed", None),
        K::PlanApproved => Replayed {
            approved: true,
            ..to("claimed", None)
        },
        K::PlanSubmitted | K::PlanChangesRequested => to("planning", None),
        K::Blocked => Replayed {
            by_autonomy: payload("by").and_then(|v| v.as_str()) == Some("autonomy"),
            ..to("blocked", waiting())
        },
        K::BlockUpdated => to("blocked", waiting().or(prev.waiting)),
        // A live holder keeps the task (`reopened: false`); otherwise it reopens.
        K::Unblocked if payload("reopened").and_then(|v| v.as_bool()) == Some(false) => {
            to("claimed", None)
        }
        K::Unblocked => to("open", None),
        // `close_parent` moves only a `claimed` parent (or one whose autonomy block it
        // lifts); an open, planning, blocked or review parent only gets the event.
        K::ChildrenComplete
            if prev.status == "claimed" || (prev.status == "blocked" && prev.by_autonomy) =>
        {
            to("review", None)
        }
        K::ChildrenComplete => prev,
        K::Review => to("review", None),
        K::Done if crate::store::completes_into_delivering(event) => to("delivering", None),
        // A late link `resume_late_links` moved; a plain link's move into `delivering`
        // depends on the project's stages then, which history does not keep.
        K::PrLinked
            if prev.status == "done"
                && payload("resumed").and_then(|v| v.as_bool()) == Some(true) =>
        {
            to("delivering", None)
        }
        K::Done | K::Delivered => to("done", None),
        K::Cancelled | K::RequestDeclined => to("cancelled", None),
        _ => prev,
    }
}

/// `spans` (rebuilt) fitted around `recorded` (the task's stored spans): a rebuilt interval
/// whose `ref` is not stored but that overlaps a stored span of its lane and kind, which a
/// live writer opened from a later event (a claim from before the writers shipped, then a
/// plan event after), ends where the first such span starts, labelled as estimated; one
/// that would start inside a stored span is dropped. So a lane and kind never holds two
/// overlapping intervals.
pub fn fit_to_recorded(spans: Vec<RebuiltSpan>, recorded: &[TaskSpan]) -> Vec<RebuiltSpan> {
    let mut out = Vec::with_capacity(spans.len());
    for mut s in spans {
        let point = s.ended_at == Some(s.started_at);
        let stored = recorded.iter().any(|r| {
            r.lane == s.lane && r.kind == s.kind && r.source_ref.as_deref() == Some(&s.source_ref)
        });
        let first = recorded
            .iter()
            .filter(|r| r.lane == s.lane && r.kind == s.kind && r.ended_at != Some(r.started_at))
            .filter(|r| {
                s.ended_at.is_none_or(|e| r.started_at < e)
                    && r.ended_at.is_none_or(|e| s.started_at < e)
            })
            .map(|r| r.started_at)
            .min();
        match first {
            Some(at) if !point && !stored => {
                if at <= s.started_at {
                    continue;
                }
                s.ended_at = Some(at);
                s.label.push_str(END_ESTIMATED);
            }
            _ => {}
        }
        out.push(s);
    }
    out
}

/// What a CI change on one PR head does to its episode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CiStep {
    /// Checks are running: open an episode for the head, unless one is open.
    Open,
    /// Checks settled (or went away): end the head's open episode with this label.
    Close(&'static str),
}

/// The step for a CI change to `state` (`domain::CiState` as stored).
pub fn ci_step(state: &str) -> CiStep {
    match state {
        "pending" => CiStep::Open,
        "passing" => CiStep::Close("CI passed"),
        "failing" => CiStep::Close("CI failed"),
        _ => CiStep::Close("CI gone"),
    }
}

#[cfg(test)]
mod tests {
    use time::macros::datetime;

    use super::*;
    use crate::domain::Actor;

    fn ev(kind: TaskEventKind, payload: Option<serde_json::Value>) -> TaskEvent {
        TaskEvent {
            id: Uuid::now_v7(),
            task_id: TaskId::from(Uuid::nil()),
            at: datetime!(2026-12-19 10:00 UTC),
            actor: Actor::Human,
            kind,
            note: None,
            payload,
        }
    }

    fn st<'a>(status: &'a str, waiting: Option<&'a str>) -> Option<SpanTaskState<'a>> {
        Some(SpanTaskState {
            status,
            waiting_kind: waiting,
        })
    }

    fn work() -> (SpanLane, String) {
        (SpanLane::Agent, span_kind::WORK.to_string())
    }

    fn shape(steps: &[SpanStep]) -> Vec<(&'static str, SpanLane, String)> {
        steps
            .iter()
            .map(|s| match s {
                SpanStep::Point { lane, kind, .. } => ("point", *lane, kind.clone()),
                SpanStep::Open { lane, kind, .. } => ("open", *lane, kind.to_string()),
                SpanStep::Close { lane, kind } => ("close", *lane, kind.to_string()),
            })
            .collect()
    }

    #[test]
    fn claims_open_and_split_work() {
        use SpanLane::*;
        let claimed = ev(TaskEventKind::Claimed, None);
        assert_eq!(
            shape(&task_span_steps(&claimed, st("claimed", None), &[])),
            vec![("open", Agent, "work".into())]
        );
        // A new claim ends the previous holder's work.
        assert_eq!(
            shape(&task_span_steps(&claimed, st("claimed", None), &[work()])),
            vec![
                ("close", Agent, "work".into()),
                ("open", Agent, "work".into())
            ]
        );
        // A plan approval keeps working.
        let approved = ev(TaskEventKind::PlanApproved, None);
        assert!(task_span_steps(&approved, st("claimed", None), &[work()]).is_empty());
        for status in ["review", "open", "done", "cancelled", "delivering"] {
            let mut want = vec![("close", Agent, "work".to_string())];
            // Review and delivering are stretches of their own.
            if matches!(status, "review" | "delivering") {
                want.push(("open", Agent, status.to_string()));
            }
            assert_eq!(
                shape(&task_span_steps(&approved, st(status, None), &[work()])),
                want
            );
        }
        assert_eq!(
            shape(&task_span_steps(&approved, None, &[work()])),
            vec![("close", Agent, "work".into())]
        );
    }

    #[test]
    fn blocks_mark_and_wait_on_their_lane() {
        use SpanLane::*;
        let blocked = ev(TaskEventKind::Blocked, None);
        assert_eq!(
            shape(&task_span_steps(
                &blocked,
                st("blocked", Some("human")),
                &[work()]
            )),
            vec![
                ("close", Agent, "work".into()),
                ("point", Owner, "block".into())
            ]
        );
        assert_eq!(
            shape(&task_span_steps(&blocked, st("blocked", Some("task")), &[])),
            vec![
                ("open", Agent, "blocked".into()),
                ("point", Agent, "block".into())
            ]
        );
        let open_block = [(Agent, span_kind::BLOCKED.to_string())];
        let moved = ev(TaskEventKind::BlockUpdated, None);
        assert_eq!(
            shape(&task_span_steps(
                &moved,
                st("blocked", Some("human")),
                &open_block
            )),
            vec![("close", Agent, "blocked".into())]
        );
        let unblocked = ev(TaskEventKind::Unblocked, None);
        assert_eq!(
            shape(&task_span_steps(
                &unblocked,
                st("claimed", None),
                &open_block
            )),
            vec![
                ("open", Agent, "work".into()),
                ("close", Agent, "blocked".into())
            ]
        );
    }

    fn at(e: TaskEvent, m: i64) -> TaskEvent {
        TaskEvent {
            at: datetime!(2026-12-19 10:00 UTC) + time::Duration::minutes(m),
            ..e
        }
    }

    fn rebuilt(spans: &[RebuiltSpan]) -> Vec<(SpanLane, &str, i64, Option<i64>, &str)> {
        let m = |t: OffsetDateTime| (t - datetime!(2026-12-19 10:00 UTC)).whole_minutes();
        spans
            .iter()
            .map(|s| {
                (
                    s.lane,
                    s.kind.as_str(),
                    m(s.started_at),
                    s.ended_at.map(m),
                    s.label.as_str(),
                )
            })
            .collect()
    }

    #[test]
    fn replay_rebuilds_delivering() {
        use SpanLane::*;
        use TaskEventKind as K;
        let events = [
            at(ev(K::Created, None), 0),
            at(ev(K::Claimed, None), 1),
            at(
                ev(K::Done, Some(serde_json::json!({"delivering": "in_pr"}))),
                5,
            ),
            at(ev(K::Delivered, None), 9),
            // A late link Axle resumed delivers again.
            at(
                ev(
                    K::PrLinked,
                    Some(serde_json::json!({"url": "u", "resumed": true})),
                ),
                12,
            ),
        ];
        let end = ReplayEnd {
            state: SpanTaskState {
                status: "delivering",
                waiting_kind: None,
            },
            updated_at: datetime!(2026-12-19 11:00 UTC),
            plans: false,
        };
        assert_eq!(
            rebuilt(&replay_task_events(&events, Some(end))),
            [
                (Agent, "work", 1, Some(5), "Agent working"),
                (Agent, "delivering", 5, Some(9), "Delivering"),
                (Agent, "delivering", 12, None, "Delivering"),
            ]
        );
        // A completion from before the event named its delivery: the row says delivering,
        // so the stretch opens at the last event, its start estimated.
        let old = [
            at(ev(K::Created, None), 0),
            at(ev(K::Claimed, None), 1),
            at(ev(K::Done, None), 5),
        ];
        assert_eq!(
            rebuilt(&replay_task_events(&old, Some(end))),
            [
                (Agent, "work", 1, Some(5), "Agent working"),
                (Agent, "delivering", 5, None, "Delivering (start estimated)"),
            ]
        );
    }

    #[test]
    fn replay_rebuilds_work_and_blocks() {
        use SpanLane::*;
        use TaskEventKind as K;
        let human = Some(serde_json::json!({"waiting_on": {"human": true}}));
        let task = Some(serde_json::json!({"waiting_on": {"task": "t"}}));
        let events = [
            at(ev(K::Created, None), 0),
            at(ev(K::Claimed, None), 1),
            at(ev(K::Blocked, human), 5),
            at(ev(K::Claimed, None), 10),
            at(ev(K::Renewed, None), 12),
            at(ev(K::Blocked, task), 15),
            // A live holder gets the task back.
            at(
                ev(K::Unblocked, Some(serde_json::json!({"reopened": false}))),
                20,
            ),
            at(ev(K::Review, None), 30),
        ];
        let end = ReplayEnd {
            state: SpanTaskState {
                status: "review",
                waiting_kind: None,
            },
            updated_at: datetime!(2026-12-19 11:00 UTC),
            plans: false,
        };
        let spans = replay_task_events(&events, Some(end));
        assert_eq!(
            rebuilt(&spans),
            [
                (Agent, "work", 1, Some(5), "Agent working"),
                (Owner, "block", 5, Some(5), "Blocked on the owner"),
                (Agent, "work", 10, Some(15), "Agent working"),
                (Agent, "blocked", 15, Some(20), "Blocked on task"),
                (Agent, "block", 15, Some(15), "Blocked on task"),
                (Agent, "work", 20, Some(30), "Agent working"),
                (Agent, "review", 30, None, "In review"),
            ]
        );
        // Each span keeps the live writer's key: the event that opened it.
        assert_eq!(spans[0].source_ref, events[1].id.to_string());
        assert_eq!(spans[5].source_ref, events[6].id.to_string());
    }

    #[test]
    fn replay_ends_what_the_row_no_longer_supports_as_estimated() {
        use TaskEventKind as K;
        let events = [at(ev(K::Created, None), 0), at(ev(K::Claimed, None), 1)];
        let state = |status| ReplayEnd {
            state: SpanTaskState {
                status,
                waiting_kind: None,
            },
            updated_at: datetime!(2026-12-19 10:30 UTC),
            plans: false,
        };
        // Still claimed: the work stays open.
        let open = replay_task_events(&events, Some(state("claimed")));
        assert_eq!(
            rebuilt(&open),
            [(SpanLane::Agent, "work", 1, None, "Agent working")]
        );
        // Open now with no event saying so: the work ends at the row's last change.
        let ended = replay_task_events(&events, Some(state("open")));
        assert_eq!(
            rebuilt(&ended),
            [(
                SpanLane::Agent,
                "work",
                1,
                Some(30),
                "Agent working (end estimated)"
            )]
        );
    }

    #[test]
    fn children_complete_moves_only_a_parent_the_rule_moves() {
        use TaskEventKind as K;
        let cc = at(ev(K::ChildrenComplete, None), 20);
        let work_end = |events: &[TaskEvent]| replay_task_events(events, None)[0].ended_at;
        let claimed = [at(ev(K::Claimed, None), 1), cc.clone()];
        assert_eq!(work_end(&claimed), Some(datetime!(2026-12-19 10:20 UTC)));
        let planning = [
            at(ev(K::Claimed, None), 1),
            at(ev(K::PlanSubmitted, None), 2),
            cc.clone(),
        ];
        assert_eq!(work_end(&planning), None);
        // Autonomy's block is lifted: the parent moves on; another block stays.
        let block = |by: &str| {
            at(
                ev(
                    K::Blocked,
                    Some(serde_json::json!({"by": by, "waiting_on": {"external": "x"}})),
                ),
                5,
            )
        };
        for (by, ended) in [("autonomy", true), ("agent", false)] {
            let events = [at(ev(K::Claimed, None), 1), block(by), cc.clone()];
            let blocked = replay_task_events(&events, None)
                .into_iter()
                .find(|s| s.kind == span_kind::BLOCKED)
                .unwrap();
            assert_eq!(blocked.ended_at.is_some(), ended, "{by}");
        }
    }

    #[test]
    fn rebuilt_work_fits_around_recorded_work() {
        let t = |m: i64| datetime!(2026-12-19 10:00 UTC) + time::Duration::minutes(m);
        let span = |r: &str, start, end: Option<i64>| RebuiltSpan {
            lane: SpanLane::Agent,
            kind: span_kind::WORK.into(),
            source_ref: r.into(),
            label: "Agent working".into(),
            started_at: t(start),
            ended_at: end.map(t),
        };
        let stored = |r: &str, start, end: Option<i64>| TaskSpan {
            id: Uuid::now_v7(),
            task_id: TaskId::from(Uuid::nil()),
            lane: SpanLane::Agent,
            kind: span_kind::WORK.into(),
            started_at: t(start),
            ended_at: end.map(t),
            source_ref: Some(r.into()),
            label: "Agent working".into(),
        };
        let recorded = [stored("live", 5, None)];
        let fitted = fit_to_recorded(
            vec![
                span("old", 0, None),
                span("late", 6, Some(8)),
                span("live", 5, None),
            ],
            &recorded,
        );
        assert_eq!(fitted.len(), 2, "{fitted:?}");
        assert_eq!(fitted[0].ended_at, Some(t(5)));
        assert!(fitted[0].label.ends_with(END_ESTIMATED));
        assert_eq!(fitted[1].source_ref, "live");
    }

    #[test]
    fn sourced_spans_match_their_writers() {
        let t = datetime!(2026-12-19 10:00 UTC);
        let r = RebuiltSpan::wait("w", WaitKind::ReadyToMerge, t, None);
        assert!(r.label.starts_with("Ready to merge (") && r.lane == SpanLane::Owner);
        assert_eq!(
            RebuiltSpan::wait("w", WaitKind::PlanApproval, t, None).label,
            "Plan approval"
        );
        let s = RebuiltSpan::stage("in_pr", t);
        assert_eq!((s.source_ref.as_str(), s.ended_at), ("in_pr", Some(t)));
    }

    #[test]
    fn stage_labels() {
        assert_eq!(stage_label("in_pr"), "Reached in pr");
    }

    #[test]
    fn pr_keys() {
        let r = pr_head_ref("acme/web_app", 7, "ABCDEF1234");
        assert_eq!(r, "acme/web_app#7@abcdef1234");
        let p = pr_ref_prefix("acme/web_app", 7);
        assert_eq!(ref_head(&r, &p), Some("abcdef1234"));
        assert_eq!(ref_head(&format!("{r}#2"), &p), Some("abcdef1234"));
        assert_eq!(ref_head(&r, &pr_ref_prefix("acme/web_app", 70)), None);
        assert!(same_commit("abcdef1", "ABCDEF1234") && !same_commit("abd", "abc"));
        assert_eq!(ci_step("pending"), CiStep::Open);
        assert_eq!(ci_step("failing"), CiStep::Close("CI failed"));
    }
}
