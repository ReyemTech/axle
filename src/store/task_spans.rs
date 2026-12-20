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

use time::OffsetDateTime;
use uuid::Uuid;

use crate::domain::{TaskEvent, TaskEventKind, TaskId};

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
            assert_eq!(
                shape(&task_span_steps(&approved, st(status, None), &[work()])),
                vec![("close", Agent, "work".into())]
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
