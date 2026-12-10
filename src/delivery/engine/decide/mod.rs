//! The decider: a pure function of a snapshot, the PR's marks, a rule context and the time.
//! Every rule in [`RULES`] returns one [`Decision`] on every run, an [`Action`] (with an
//! idempotency key) or a `Skip` with its reason, so nothing the engine passes over is silent.

use serde_json::json;
use time::OffsetDateTime;
use uuid::Uuid;

use super::model::{CrState, PrSnapshot};
use super::review::ReviewService;
use crate::domain::TaskStatus;
use crate::store::EngineMark;

pub mod ci_note;
pub mod findings_note;
pub mod review_round;

/// How long a review request may go unanswered before the rule may ask again.
pub const REVIEW_REQUEST_TIMEOUT: time::Duration = time::Duration::minutes(30);
/// Failing check names an action carries.
pub const MAX_FAILING_NAMES: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RuleId {
    CiNote,
    FindingsNote,
    ReviewRound,
}

impl RuleId {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CiNote => "ci_note",
            Self::FindingsNote => "findings_note",
            Self::ReviewRound => "review_round",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        RULES.into_iter().find(|r| r.as_str() == s)
    }

    /// The rule in a sentence: `CI note`.
    pub fn label(self) -> &'static str {
        match self {
            Self::CiNote => "CI note",
            Self::FindingsNote => "Findings note",
            Self::ReviewRound => "Review round",
        }
    }
}

/// Every rule, in the order `decide` runs them.
pub const RULES: [RuleId; 3] = [RuleId::CiNote, RuleId::FindingsNote, RuleId::ReviewRound];

/// What an action would do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionKind {
    /// A note in the task's thread and a wake: CI is failing on the head.
    NoteCiFailing { failing: Vec<String> },
    /// A note in the task's thread and a wake: review feedback is open.
    NoteFindings {
        items: usize,
        changes_requested: bool,
    },
    /// A comment on the PR asking the review service for round `round`.
    RequestReview { service: &'static str, round: i64 },
    /// No write credential: the owner's agent is told to ask for round `round`.
    NoteReviewWanted { round: i64 },
    /// The "review cap reached" comment on the PR.
    NoteReviewCap { rounds: i64, max: i64 },
}

impl ActionKind {
    /// The stored action-kind word.
    pub fn word(&self) -> &'static str {
        match self {
            Self::NoteCiFailing { .. } => "note_ci_failing",
            Self::NoteFindings { .. } => "note_findings",
            Self::RequestReview { .. } => "request_review",
            Self::NoteReviewWanted { .. } => "note_review_wanted",
            Self::NoteReviewCap { .. } => "note_review_cap",
        }
    }

    /// Whether performing it writes to the forge (and so needs a write credential).
    pub fn forge_write(&self) -> bool {
        matches!(
            self,
            Self::RequestReview { .. } | Self::NoteReviewCap { .. }
        )
    }

    /// The `engine_actions.detail` JSON.
    pub fn detail(&self) -> serde_json::Value {
        match self {
            Self::NoteCiFailing { failing } => json!({ "failing": failing }),
            Self::NoteFindings {
                items,
                changes_requested,
            } => json!({ "items": items, "changes_requested": changes_requested }),
            Self::RequestReview { service, round } => json!({ "service": service, "round": round }),
            Self::NoteReviewWanted { round } => json!({ "round": round }),
            Self::NoteReviewCap { rounds, max } => json!({ "rounds": rounds, "max": max }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Action {
    pub rule: RuleId,
    pub kind: ActionKind,
    pub idempotency_key: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Act(Action),
    Skip { rule: RuleId, reason: String },
}

impl Decision {
    pub fn rule(&self) -> RuleId {
        match self {
            Self::Act(a) => a.rule,
            Self::Skip { rule, .. } => *rule,
        }
    }

    pub fn reason(&self) -> &str {
        match self {
            Self::Act(a) => &a.reason,
            Self::Skip { reason, .. } => reason,
        }
    }

    pub fn skip(rule: RuleId, reason: impl Into<String>) -> Self {
        Self::Skip {
            rule,
            reason: reason.into(),
        }
    }
}

/// The task a PR is linked to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskLink {
    pub task_id: Uuid,
    pub status: TaskStatus,
}

/// What a rule reads besides the snapshot and marks.
pub struct RuleContext<'a> {
    /// The in-flight task the PR is linked to; `None` for an unlinked PR.
    pub task: Option<TaskLink>,
    pub review_max_rounds: i64,
    pub review_timeout: time::Duration,
    /// Whether a write credential covers the repo (forge writes are possible).
    pub can_write: bool,
    pub reviewer: &'a dyn ReviewService,
}

/// The rule `review_round`'s mark words (see `review_round`).
pub mod marks {
    /// A head the reviewer reviewed and its patch hash: `{"reviewed_head", "patch_hash"}`.
    pub const REVIEWED_HEAD: &str = "reviewed_head";
    pub const PATCH_HASH: &str = "patch_hash";
    /// Commits the reviewer reviewed that the snapshot may no longer show:
    /// `{"codex_commits": [..]}`.
    pub const REVIEWED_COMMITS: &str = "codex_commits";
    /// A request Axle sent: `{"requested_head", "at"}` (RFC 3339).
    pub const REQUESTED_HEAD: &str = "requested_head";
    pub const AT: &str = "at";
}

/// The first 7 characters of a SHA.
pub fn short(sha: &str) -> &str {
    &sha[..sha.len().min(7)]
}

/// `github.com/owner/name#7`: the host too, so two forges' same-named repositories never share
/// an idempotency key.
pub fn pr_label(s: &PrSnapshot) -> String {
    format!("{}/{}#{}", s.repo.host, s.repo.path, s.change.number)
}

/// The skip every rule shares, if one applies: no in-flight task, or the PR is not open.
fn common_skip(s: &PrSnapshot, ctx: &RuleContext) -> Option<String> {
    if ctx.task.is_none() {
        return Some("no in-flight task is linked to this PR".into());
    }
    if s.change.state != CrState::Open {
        return Some(format!("PR is {}", s.change.state.as_str()));
    }
    None
}

/// One decision per rule in `RULES`, in that order. An action that writes to the task's
/// thread (not to the forge) carries the task id in its idempotency key, so a PR moved to
/// another task notes that task too instead of reading as already done.
pub fn decide(
    s: &PrSnapshot,
    marks: &[EngineMark],
    ctx: &RuleContext,
    now: OffsetDateTime,
) -> Vec<Decision> {
    RULES
        .into_iter()
        .map(|rule| {
            if let Some(reason) = common_skip(s, ctx) {
                return Decision::skip(rule, reason);
            }
            let mut d = match rule {
                RuleId::CiNote => ci_note::rule(s),
                RuleId::FindingsNote => findings_note::rule(s),
                RuleId::ReviewRound => review_round::rule(s, marks, ctx, now),
            };
            if let (Decision::Act(a), Some(task)) = (&mut d, &ctx.task)
                && !a.kind.forge_write()
            {
                a.idempotency_key = format!("{}:task:{}", a.idempotency_key, task.task_id);
            }
            d
        })
        .collect()
}

/// FNV-1a over `parts` joined by newlines: a stable, short fingerprint for keys.
pub fn fingerprint<'a>(parts: impl IntoIterator<Item = &'a str>) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for (i, p) in parts.into_iter().enumerate() {
        if i > 0 {
            h ^= u64::from(b'\n');
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        for b in p.bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    }
    format!("{h:016x}")
}

#[cfg(test)]
pub(crate) mod tests {
    use time::macros::datetime;

    use super::*;
    use crate::delivery::engine::review::Codex;
    use crate::delivery::engine::review::tests::snapshot;

    pub(crate) const NOW: OffsetDateTime = datetime!(2026-12-09 12:00 UTC);

    pub(crate) fn ctx(status: TaskStatus) -> RuleContext<'static> {
        RuleContext {
            task: Some(TaskLink {
                task_id: Uuid::nil(),
                status,
            }),
            review_max_rounds: 3,
            review_timeout: REVIEW_REQUEST_TIMEOUT,
            can_write: true,
            reviewer: &Codex,
        }
    }

    #[test]
    fn decide_returns_one_decision_per_rule() {
        let open = snapshot("aaaaaaaa1");
        let mut merged = snapshot("aaaaaaaa1");
        merged.change.state = CrState::Merged;
        let mut draft = snapshot("aaaaaaaa1");
        draft.change.draft = true;
        let mut failing = snapshot("aaaaaaaa1");
        failing.checks.rollup = crate::delivery::engine::model::CheckRollup::Failing;
        let unlinked = RuleContext {
            task: None,
            ..ctx(TaskStatus::Claimed)
        };
        for (s, c) in [
            (&open, ctx(TaskStatus::Claimed)),
            (&merged, ctx(TaskStatus::Claimed)),
            (&draft, ctx(TaskStatus::Delivering)),
            (&failing, ctx(TaskStatus::Blocked)),
            (&open, unlinked),
        ] {
            let out = decide(s, &[], &c, NOW);
            assert_eq!(
                out.iter().map(Decision::rule).collect::<Vec<_>>(),
                RULES.to_vec()
            );
            assert!(out.iter().all(|d| !d.reason().is_empty()), "{out:?}");
        }
        let out = decide(&merged, &[], &ctx(TaskStatus::Claimed), NOW);
        assert!(out.iter().all(|d| d.reason() == "PR is merged"));
    }

    #[test]
    fn task_notes_key_on_the_task_and_forge_writes_do_not() {
        let mut failing = snapshot("aaaaaaaa1");
        failing.checks.rollup = crate::delivery::engine::model::CheckRollup::Failing;
        let ci_key = |task_id: Uuid| {
            let c = RuleContext {
                task: Some(TaskLink {
                    task_id,
                    status: TaskStatus::Claimed,
                }),
                ..ctx(TaskStatus::Claimed)
            };
            match decide(&failing, &[], &c, NOW).remove(0) {
                Decision::Act(a) => a.idempotency_key,
                d => panic!("{d:?}"),
            }
        };
        let (a, b) = (Uuid::now_v7(), Uuid::now_v7());
        assert_eq!(
            ci_key(a),
            format!("ci_note:github.com/acme/web#7@aaaaaaaa1:task:{a}")
        );
        assert_ne!(ci_key(a), ci_key(b));
        let mut forge = Action {
            rule: RuleId::ReviewRound,
            idempotency_key: "k".into(),
            reason: "r".into(),
            kind: ActionKind::NoteReviewCap { rounds: 3, max: 3 },
        };
        assert!(forge.kind.forge_write(), "the PR comment is keyed per PR");
        forge.kind = ActionKind::NoteReviewWanted { round: 2 };
        assert!(
            !forge.kind.forge_write(),
            "the owner note is keyed per task"
        );
    }

    #[test]
    fn fingerprint_is_stable_and_order_sensitive() {
        assert_eq!(fingerprint(["a", "b"]), fingerprint(["a", "b"]));
        assert_ne!(fingerprint(["a", "b"]), fingerprint(["ab"]));
        assert_eq!(fingerprint(["a"]).len(), 16);
    }

    #[test]
    fn rule_words_round_trip() {
        for r in RULES {
            assert_eq!(RuleId::parse(r.as_str()), Some(r));
        }
        assert_eq!(RuleId::parse("nope"), None);
    }
}
