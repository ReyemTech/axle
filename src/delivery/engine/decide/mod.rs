//! The decider: a pure function of a snapshot, the PR's marks, a rule context and the time.
//! Every rule in [`RULES`] returns one [`Decision`] on every run, an [`Action`] (with an
//! idempotency key) or a `Skip` with its reason, so nothing the engine passes over is silent.

use serde_json::json;
use time::OffsetDateTime;
use uuid::Uuid;

use super::model::{CrState, FieldSet, PrSnapshot, SnapField};
use super::registry::RuleRegistry;
use super::review::ReviewService;
use crate::domain::{DeliveryStage, DeploySource, ProjectDelivery, ReleaseSource, TaskStatus};
use crate::store::EngineMark;

pub mod auto_complete;
pub mod auto_merge;
pub mod blocked_clean_note;
pub mod ci_note;
pub mod conflict_note;
pub mod dequeue_note;
pub mod findings_note;
pub mod main_red;
pub mod pr_checklist;
pub mod queue_pause;
pub mod registry_rule;
pub mod release_stage;
pub mod review_round;
pub mod stack_order;
pub mod stack_register;
pub mod stack_retarget;
pub mod stage_merged;

pub use auto_complete::AutoComplete;
pub use auto_merge::AutoMerge;
pub use blocked_clean_note::BlockedCleanNote;
pub use ci_note::CiNote;
pub use conflict_note::ConflictNote;
pub use dequeue_note::DequeueNote;
pub use findings_note::FindingsNote;
pub use pr_checklist::PrChecklist;
pub use registry_rule::RegistryRule;
pub use release_stage::{DeployStage, ReleaseStage};
pub use review_round::ReviewRound;
pub use stack_order::StackOrder;
pub use stack_register::StackRegister;
pub use stack_retarget::StackRetarget;
pub use stage_merged::StageMerged;

/// How long a review request may go unanswered before the rule may ask again.
pub const REVIEW_REQUEST_TIMEOUT: time::Duration = time::Duration::minutes(30);
/// How many stacked parents the context follows.
pub const MAX_PARENTS: usize = 5;
/// How many stacked parents the context follows for the PR being decided, so
/// `stack_register` sees a whole chain down to the default branch.
pub const MAX_STACK_PARENTS: usize = 30;
/// Failing check names an action carries.
pub const MAX_FAILING_NAMES: usize = 5;

/// A rule's stored word. The built-in rules' ids are the associated constants; an
/// embedder's rule has its own (see `registry::Rule`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RuleId(pub &'static str);

impl RuleId {
    pub const CI_NOTE: Self = Self("ci_note");
    pub const BLOCKED_CLEAN_NOTE: Self = Self("blocked_clean_note");
    pub const FINDINGS_NOTE: Self = Self("findings_note");
    pub const REVIEW_ROUND: Self = Self("review_round");
    pub const STACK_RETARGET: Self = Self("stack_retarget");
    pub const CONFLICT_NOTE: Self = Self("conflict_note");
    pub const AUTO_COMPLETE: Self = Self("auto_complete");
    pub const STAGE_MERGED: Self = Self("stage_merged");
    pub const RELEASE_STAGE: Self = Self("release_stage");
    pub const DEPLOY_STAGE: Self = Self("deploy_stage");
    pub const DEQUEUE_NOTE: Self = Self("dequeue_note");
    pub const STACK_REGISTER: Self = Self("stack_register");
    pub const STACK_ORDER: Self = Self("stack_order");

    pub fn as_str(self) -> &'static str {
        self.0
    }
}

/// Review threads the most named in a reopen note.
pub const MAX_REOPEN_NAMES: usize = 10;

/// What a reopen found on a delivering task's PR (`ActionKind::ReopenTask`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReopenFindings {
    /// Unresolved review threads still on the diff.
    pub threads: usize,
    /// How many of `threads` were opened before the task's completion: the agent completed
    /// the task with them open, so `unclean` never ran on them.
    pub preexisting: usize,
    /// The unresolved threads, named (`path:line` and a link), at most `MAX_REOPEN_NAMES`.
    pub names: Vec<String>,
    /// The completion the decision read: a task completed again since is not reopened on
    /// this (older) read. `None`: no completion was recorded, nothing to check.
    pub completed_at: Option<OffsetDateTime>,
}

impl ReopenFindings {
    /// `threads` unresolved threads, every one opened after the completion.
    pub fn after_completion(threads: usize) -> Self {
        Self {
            threads,
            ..Self::default()
        }
    }
}

/// What an action would do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionKind {
    /// A note in the task's thread and a wake: CI is failing on the head.
    NoteCiFailing { failing: Vec<String> },
    /// A blocked task has a clean PR; prompt its owner to review the block.
    NoteBlockedClean,
    /// A note in the task's thread and a wake: review feedback is open.
    NoteFindings {
        items: usize,
        changes_requested: bool,
    },
    /// A comment on the PR asking the review service for round `round`. `counted: false`:
    /// a re-check after a round without valid blocking findings, which does not count
    /// toward `review.max_rounds`; `round` is then the rounds used so far.
    RequestReview {
        service: &'static str,
        round: i64,
        counted: bool,
    },
    /// The owner's agent is told to ask for round `round` itself (`counted` as for
    /// `RequestReview`): Axle has no write credential, or (`ignored_at`) the reviewer left
    /// Axle's own request at that time unanswered (Codex answers only requests from people).
    NoteReviewWanted {
        round: i64,
        counted: bool,
        ignored_at: Option<time::OffsetDateTime>,
    },
    /// The "review cap reached" comment on the PR. `reviews`: the re-check ceiling
    /// (`domain::review_ceiling`) was reached at that many reviews, under the cap.
    NoteReviewCap {
        rounds: i64,
        max: i64,
        reviews: Option<i64>,
    },
    /// Retarget the PR onto `base` after its stacked parent `parent` merged.
    RetargetPr { parent: i64, base: String },
    /// No retarget is sent (setting off or no write credential): the owner is told the
    /// command.
    NoteRetargetCommand { parent: i64, base: String },
    /// A note and a wake: the PR conflicts with its base (`parent`: an open stacked parent).
    NoteConflict { base: String, parent: Option<i64> },
    /// Complete the task: every open PR of its stack is clean. `heads` is each PR's head
    /// the decision read (same order as `prs`): the completion is made only while Axle's PR
    /// rows show that same open set at those heads. `repos` is each PR's repository
    /// (`owner/name`, same order): a PR is its repository and number together.
    CompleteClean {
        prs: Vec<i64>,
        heads: Vec<String>,
        repos: Vec<String>,
    },
    /// Complete the task: its stack merged into the default branch.
    CompleteMerged {
        number: i64,
        merge_sha: Option<String>,
    },
    /// Back to `claimed`: the PR of a delivering task has unresolved review threads, opened
    /// before or after its completion.
    ReopenTask(ReopenFindings),
    /// Record the Merged stage at merge commit `sha`.
    AdvanceMerged { sha: Option<String> },
    /// Record the Released stage by `release` (`release:<id>` or `tag:<name>`).
    AdvanceReleased { version: String, release: String },
    /// Record the Deployed stage by deployment `deployment` to `environment`.
    AdvanceDeployed {
        environment: String,
        deployment: String,
    },
    /// A note in the task's thread and a wake: the PR was removed from its merge queue at
    /// `at`, for the forge's `reason`.
    NoteDequeued {
        reason: Option<String>,
        at: time::OffsetDateTime,
        /// The nearest lower PR whose merge-group checks failed, when this removal only
        /// invalidated the rest of its stack.
        failed_lower_pr: Option<i64>,
        /// Failing Actions job names from the merge-group run, when available.
        failed_jobs: Vec<String>,
        /// A failed test/panic line from the check-run summary, when available.
        failed_test: Option<String>,
        /// The merge-group Actions run of the first failing job, when available.
        run_url: Option<String>,
    },
    /// No note and no wake: every check failing on the PR's head also fails on `branch`'s
    /// head `main_sha` ("main is red"). Leaves a hold mark on the PR's head.
    HoldCiMainRed {
        branch: String,
        main_sha: String,
        failing: Vec<String>,
    },
    /// Stop the same-head main-red hold because the PR now has a failure main has passed.
    /// The regular CI-failing rule can notify on the next reconcile.
    StopCiMainRed { stop_reason: String },
    /// A note in the task's thread and a wake: a held CI failure's `branch` is green again
    /// at `main_sha`; update the branch and run CI again. `parent`: an open stacked parent
    /// whose branch is the PR's `base`, so the PR restacks onto it instead of onto `branch`.
    NoteMainFixed {
        branch: String,
        main_sha: String,
        failing: Vec<String>,
        base: String,
        parent: Option<i64>,
    },
    /// Register `prs` (bottom to top, each based on the one below) as a new forge stack.
    CreateStack { prs: Vec<i64> },
    /// Add `prs` (bottom to top) on top of stack `stack`, whose top is `parent`.
    AddToStack {
        stack: i64,
        parent: i64,
        prs: Vec<i64>,
    },
    /// Unstack forge stack `stack`, which no longer matches the PR's chain. `members` is
    /// the stack as the decision read it (bottom to top); the write is sent only while the
    /// stack still holds exactly those members.
    Unstack { stack: i64, members: Vec<i64> },
    /// No stack write is sent (no write credential): the owner is told `command`.
    NoteStackCommand { command: String },
    /// Ask `coordinator` (an agent; `None`: the human) which of the sibling PRs `prs` (on
    /// parent PR `parent`'s branch `branch`) goes at the bottom: an ordering subtask of
    /// `parent_task` holding `body` (the facts), the question with one quick reply per
    /// sibling in `choices` (the siblings that are not drafts), and the ordering mark on the
    /// parent PR (`stack_order`). `decided`: the one sibling that is not a draft, put at the
    /// bottom by the engine itself: no question, the decision is posted as the answer.
    AskStackOrder {
        parent: i64,
        prs: Vec<i64>,
        branch: String,
        parent_task: Uuid,
        coordinator: Option<Uuid>,
        recommended: i64,
        choices: Vec<i64>,
        decided: Option<i64>,
        body: String,
    },
    /// A note in the upper PR's task and a wake: rebase `upper_branch` from `parent_branch`
    /// onto `lower_branch` (PR `lower`, the bottom the ordering task `order_task` chose) and
    /// force-push. `fallback`: the coordinator (agent, woken; or the human) who carries it
    /// out when the task has no owner; it also gets the commands addressed to it in the
    /// ordering task's thread when a post in the upper task's thread does not reach it.
    WakeStackOrder {
        lower: i64,
        lower_branch: String,
        parent_branch: String,
        upper_branch: String,
        order_task: Uuid,
        fallback: Option<stack_order::Coordinator>,
    },
    /// Retarget the PR onto `base`, the branch of PR `lower` it was rebased onto (the order
    /// a coordinator chose; its parent did not merge).
    RetargetStackOrder {
        lower: i64,
        base: String,
        order_task: Uuid,
        fallback: Option<stack_order::Coordinator>,
    },
    /// No retarget is sent (no write credential): the owner is told the `gh pr edit` command.
    /// `order_task` and `fallback` as for `WakeStackOrder`: with no owner, the coordinator
    /// gets the command addressed to it in the ordering task's thread.
    NoteStackOrderRetarget {
        lower: i64,
        base: String,
        order_task: Uuid,
        fallback: Option<stack_order::Coordinator>,
    },
    /// A newer answer in the ordering task `order_task` names `chosen` at the bottom while the
    /// earlier order, with `lower` at the bottom, is partly carried out (`moved` already
    /// target `lower_branch`): it is refused, and the coordinator (`coordinator`; `None`: the
    /// human) is told how to undo the moves first (back onto `parent_branch`).
    NoteStackOrderLocked {
        order_task: Uuid,
        chosen: i64,
        lower: i64,
        lower_branch: String,
        parent_branch: String,
        moved: Vec<i64>,
        coordinator: Option<Uuid>,
    },
    /// The unanswered ordering question of `order_task` goes to the human (Needs you), with
    /// one quick reply per sibling in `choices` (those that are not drafts).
    EscalateStackOrder {
        order_task: Uuid,
        parent: i64,
        prs: Vec<i64>,
        choices: Vec<i64>,
    },
    /// Close the ordering task `order_task`: done (the order is in place) or cancelled (the
    /// sibling set broke). A task change, not about an open PR: it is sent from a merged or
    /// closed parent's or sibling's pass too.
    CloseStackOrder {
        order_task: Uuid,
        parent: i64,
        prs: Vec<i64>,
        done: bool,
    },
    /// Auto-merge: merge the PR at `head` (a lone PR, or the bottom of a stack the forge has
    /// not registered, whose next PR follows once this one lands). `evidence` is one line per
    /// PR of what the gates read (CI, review, risk), for the audit.
    /// `owner`: the owner asked for this merge (`owner_merge`), so it is audited as theirs.
    MergePr {
        head: String,
        evidence: Vec<String>,
        owner: bool,
    },
    /// Auto-merge: merge a forge-registered stack up to and including PR `up_to`, in one
    /// request on `up_to`; `heads` is every PR of the run, bottom first, with the head the
    /// decision read (each is checked live before the request). `evidence` as `MergePr`.
    MergeStack {
        up_to: i64,
        heads: Vec<(i64, String)>,
        evidence: Vec<String>,
        owner: bool,
    },
    /// Auto-merge is on but this PR does not clear its gates: a quiet note in the task's
    /// thread (no wake), once per distinct `reason`.
    NoteAutoMergeBlocked { reason: String },
    /// Auto-merge (on): take the PR out of its merge queue, whoever queued it, while review
    /// threads at or above `review.blocking_severity` are unresolved on it (`threads`, their
    /// first-comment IDs and finding titles), whatever head they were raised on. `head` is
    /// the head the decision read.
    DequeueBlocked {
        head: String,
        threads: Vec<BlockingReviewThread>,
    },
    /// Auto-merge (on) is paused everywhere (`delivery.auto_merge_paused`): take a PR Axle
    /// queued itself back out of its merge queue. `head` is the head the decision read,
    /// `enqueued_at` when that queue entry was made (a later entry is not Axle's).
    DequeuePaused {
        head: String,
        enqueued_at: time::OffsetDateTime,
    },
    /// Auto-merge's audit (comments, note, event) for a merge or enqueue it requested whose
    /// result arrived only through a later observation (the PR is merged or queued at the
    /// requested head). The fields are the request's, from its mark.
    RecordAutoMerge {
        up_to: i64,
        heads: Vec<(i64, String)>,
        evidence: Vec<String>,
        stack: bool,
        /// The task the merge was decided for, when the mark names it.
        task: Option<String>,
        /// When the request opened its mark, when the mark says: the audit's notes and
        /// events at or after it are this request's.
        requested_at: Option<time::OffsetDateTime>,
        /// The owner asked for the merge (`owner_merge`).
        owner: bool,
    },
    /// An embedder's action, performed by the `ActionHandler` registered for `kind`.
    Custom {
        kind: String,
        payload: serde_json::Value,
    },
}

/// One decision-time blocking thread. The first-comment ID is its stable identity; the title
/// is retained for the dequeue note shown to the task.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BlockingReviewThread {
    pub comment_id: String,
    pub title: String,
}

/// Persisted detail for `NoteDequeued`. New fields default when replaying ledger rows
/// written before merge-queue diagnostics were stored.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct NoteDequeuedDetail {
    reason: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    at: time::OffsetDateTime,
    #[serde(default)]
    failed_lower_pr: Option<i64>,
    #[serde(default)]
    failed_jobs: Vec<String>,
    #[serde(default)]
    failed_test: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    run_url: Option<String>,
}

/// The built-in action-kind words; a custom kind may not reuse one.
pub const BUILTIN_KINDS: &[&str] = &[
    "note_ci_failing",
    "note_blocked_clean",
    "note_findings",
    "request_review",
    "note_review_wanted",
    "note_review_cap",
    "retarget_pr",
    "note_retarget_command",
    "note_conflict",
    "complete_clean",
    "complete_merged",
    "reopen_task",
    "advance_merged",
    "advance_released",
    "advance_deployed",
    "note_dequeued",
    "hold_ci_main_red",
    "stop_ci_main_red",
    "note_main_fixed",
    "create_stack",
    "add_to_stack",
    "unstack",
    "note_stack_command",
    "ask_stack_order",
    "wake_stack_order",
    "retarget_stack_order",
    "note_stack_order_retarget",
    "note_stack_order_locked",
    "escalate_stack_order",
    "close_stack_order",
    "merge_pr",
    "merge_stack",
    "note_auto_merge_blocked",
    "record_auto_merge",
    "dequeue_blocked",
    "dequeue_paused",
];

/// Whether `kind` is a built-in action-kind word.
pub fn builtin_kind(kind: &str) -> bool {
    BUILTIN_KINDS.contains(&kind)
}

impl ActionKind {
    /// The stored action-kind word.
    pub fn word(&self) -> &str {
        match self {
            Self::Custom { kind, .. } => kind,
            Self::NoteCiFailing { .. } => "note_ci_failing",
            Self::NoteBlockedClean => "note_blocked_clean",
            Self::NoteFindings { .. } => "note_findings",
            Self::RequestReview { .. } => "request_review",
            Self::NoteReviewWanted { .. } => "note_review_wanted",
            Self::NoteReviewCap { .. } => "note_review_cap",
            Self::RetargetPr { .. } => "retarget_pr",
            Self::NoteRetargetCommand { .. } => "note_retarget_command",
            Self::NoteConflict { .. } => "note_conflict",
            Self::CompleteClean { .. } => "complete_clean",
            Self::CompleteMerged { .. } => "complete_merged",
            Self::ReopenTask { .. } => "reopen_task",
            Self::AdvanceMerged { .. } => "advance_merged",
            Self::AdvanceReleased { .. } => "advance_released",
            Self::AdvanceDeployed { .. } => "advance_deployed",
            Self::NoteDequeued { .. } => "note_dequeued",
            Self::HoldCiMainRed { .. } => "hold_ci_main_red",
            Self::StopCiMainRed { .. } => "stop_ci_main_red",
            Self::NoteMainFixed { .. } => "note_main_fixed",
            Self::CreateStack { .. } => "create_stack",
            Self::AddToStack { .. } => "add_to_stack",
            Self::Unstack { .. } => "unstack",
            Self::NoteStackCommand { .. } => "note_stack_command",
            Self::AskStackOrder { .. } => "ask_stack_order",
            Self::WakeStackOrder { .. } => "wake_stack_order",
            Self::RetargetStackOrder { .. } => "retarget_stack_order",
            Self::NoteStackOrderRetarget { .. } => "note_stack_order_retarget",
            Self::NoteStackOrderLocked { .. } => "note_stack_order_locked",
            Self::EscalateStackOrder { .. } => "escalate_stack_order",
            Self::CloseStackOrder { .. } => "close_stack_order",
            Self::MergePr { .. } => "merge_pr",
            Self::MergeStack { .. } => "merge_stack",
            Self::NoteAutoMergeBlocked { .. } => "note_auto_merge_blocked",
            Self::RecordAutoMerge { .. } => "record_auto_merge",
            Self::DequeueBlocked { .. } => "dequeue_blocked",
            Self::DequeuePaused { .. } => "dequeue_paused",
        }
    }

    /// Whether performing it writes to the forge (and so needs a write credential).
    pub fn forge_write(&self) -> bool {
        matches!(
            self,
            Self::RequestReview { .. }
                | Self::NoteReviewCap { .. }
                | Self::RetargetPr { .. }
                | Self::CreateStack { .. }
                | Self::AddToStack { .. }
                | Self::Unstack { .. }
                | Self::RetargetStackOrder { .. }
                | Self::MergePr { .. }
                | Self::MergeStack { .. }
                | Self::RecordAutoMerge { .. }
                | Self::DequeueBlocked { .. }
                | Self::DequeuePaused { .. }
        )
    }

    /// Whether a failure that may clear without a push (`retry: true`) is tried again for as
    /// long as the rule keeps deciding it, instead of being given up after
    /// `execute::MAX_SEND_ATTEMPTS`: an auto-merge whose PR GitHub does not read as ready yet,
    /// or whose forge was unreachable, would otherwise never merge at that head again. The
    /// backoff uses the shared effects-queue policy, and a refusal (`retry: false`) is finished
    /// for good as before.
    pub fn retries_while_decided(&self) -> bool {
        matches!(
            self,
            Self::MergePr { .. }
                | Self::MergeStack { .. }
                | Self::RecordAutoMerge { .. }
                | Self::DequeueBlocked { .. }
                | Self::DequeuePaused { .. }
        )
    }

    /// Whether it is about an open PR: a comment on it, a retarget, or a note in the task's
    /// thread about its review, CI or conflict state. None of these is sent once the PR is
    /// merged or closed (`decide` turns such an action into a skip, and the live executor
    /// checks again just before performing it). Task and stage changes (completing on
    /// merge, the Merged, Released and Deployed stages, a reopen) and custom kinds are not.
    pub fn needs_open_pr(&self) -> bool {
        matches!(
            self,
            Self::NoteCiFailing { .. }
                | Self::NoteBlockedClean
                | Self::NoteFindings { .. }
                | Self::RequestReview { .. }
                | Self::NoteReviewWanted { .. }
                | Self::NoteReviewCap { .. }
                | Self::RetargetPr { .. }
                | Self::NoteRetargetCommand { .. }
                | Self::NoteConflict { .. }
                | Self::NoteDequeued { .. }
                | Self::HoldCiMainRed { .. }
                | Self::StopCiMainRed { .. }
                | Self::NoteMainFixed { .. }
                | Self::CreateStack { .. }
                | Self::AddToStack { .. }
                | Self::Unstack { .. }
                | Self::NoteStackCommand { .. }
                | Self::AskStackOrder { .. }
                | Self::WakeStackOrder { .. }
                | Self::RetargetStackOrder { .. }
                | Self::NoteStackOrderRetarget { .. }
                | Self::NoteStackOrderLocked { .. }
                | Self::EscalateStackOrder { .. }
                | Self::MergePr { .. }
                | Self::MergeStack { .. }
                | Self::NoteAutoMergeBlocked { .. }
                | Self::DequeueBlocked { .. }
                | Self::DequeuePaused { .. }
        )
    }

    /// The `engine_actions.detail` JSON.
    pub fn detail(&self) -> serde_json::Value {
        match self {
            Self::NoteCiFailing { failing } => json!({ "failing": failing }),
            Self::NoteBlockedClean => json!({}),
            Self::NoteFindings {
                items,
                changes_requested,
            } => json!({ "items": items, "changes_requested": changes_requested }),
            Self::RequestReview {
                service,
                round,
                counted,
            } => {
                let mut v = json!({ "service": service, "round": round });
                if !counted {
                    v["counted"] = json!(false);
                }
                v
            }
            Self::NoteReviewWanted {
                round,
                counted,
                ignored_at,
            } => {
                let mut v = json!({ "round": round });
                if let Some(at) = ignored_at {
                    v["ignored_at"] = json!(
                        at.format(&time::format_description::well_known::Rfc3339)
                            .ok()
                    );
                }
                if !counted {
                    v["counted"] = json!(false);
                }
                v
            }
            Self::NoteReviewCap {
                rounds,
                max,
                reviews,
            } => {
                let mut v = json!({ "rounds": rounds, "max": max });
                if let Some(n) = reviews {
                    v["reviews"] = json!(n);
                }
                v
            }
            Self::RetargetPr { parent, base } | Self::NoteRetargetCommand { parent, base } => {
                json!({ "parent": parent, "base": base })
            }
            Self::NoteConflict { base, parent } => json!({ "base": base, "parent": parent }),
            Self::CompleteClean { prs, heads, repos } => {
                json!({ "prs": prs, "heads": heads, "repos": repos })
            }
            Self::CompleteMerged { number, merge_sha } => {
                json!({ "number": number, "merge_sha": merge_sha })
            }
            Self::ReopenTask(f) => json!({
                "threads": f.threads,
                "preexisting": f.preexisting,
                "names": f.names,
                "completed_at": f.completed_at.and_then(|t| {
                    t.format(&time::format_description::well_known::Rfc3339).ok()
                }),
            }),
            Self::AdvanceMerged { sha } => json!({ "sha": sha }),
            Self::AdvanceReleased { version, release } => {
                json!({ "version": version, "release": release })
            }
            Self::AdvanceDeployed {
                environment,
                deployment,
            } => json!({ "environment": environment, "deployment": deployment }),
            Self::NoteDequeued {
                reason,
                at,
                failed_lower_pr,
                failed_jobs,
                failed_test,
                run_url,
            } => serde_json::to_value(NoteDequeuedDetail {
                reason: reason.clone(),
                at: *at,
                failed_lower_pr: *failed_lower_pr,
                failed_jobs: failed_jobs.clone(),
                failed_test: failed_test.clone(),
                run_url: run_url.clone(),
            })
            .expect("the dequeue action detail serializes"),
            Self::HoldCiMainRed {
                branch,
                main_sha,
                failing,
            } => json!({ "branch": branch, "main_sha": main_sha, "failing": failing }),
            Self::StopCiMainRed { stop_reason } => json!({ "stop_reason": stop_reason }),
            Self::NoteMainFixed {
                branch,
                main_sha,
                failing,
                base,
                parent,
            } => json!({
                "branch": branch,
                "main_sha": main_sha,
                "failing": failing,
                "base": base,
                "parent": parent,
            }),
            Self::CreateStack { prs } => json!({ "prs": prs }),
            Self::AddToStack { stack, parent, prs } => {
                json!({ "stack": stack, "parent": parent, "prs": prs })
            }
            Self::Unstack { stack, members } => json!({ "stack": stack, "members": members }),
            Self::NoteStackCommand { command } => json!({ "command": command }),
            // The body is the ordering task's own text, not repeated in the ledger.
            Self::AskStackOrder {
                parent,
                prs,
                branch,
                parent_task,
                coordinator,
                recommended,
                choices,
                decided,
                ..
            } => json!({
                "parent": parent,
                "prs": prs,
                "branch": branch,
                "parent_task": parent_task,
                "coordinator": coordinator,
                "recommended": recommended,
                "choices": choices,
                "decided": decided,
            }),
            Self::WakeStackOrder {
                lower,
                lower_branch,
                parent_branch,
                upper_branch,
                order_task,
                fallback,
            } => json!({
                "lower": lower,
                "lower_branch": lower_branch,
                "parent_branch": parent_branch,
                "upper_branch": upper_branch,
                "order_task": order_task,
                "fallback": fallback.map(stack_order::Coordinator::detail),
            }),
            Self::RetargetStackOrder {
                lower,
                base,
                order_task,
                fallback,
            } => json!({
                "lower": lower,
                "base": base,
                "order_task": order_task,
                "fallback": fallback.map(stack_order::Coordinator::detail),
            }),
            Self::NoteStackOrderRetarget {
                lower,
                base,
                order_task,
                fallback,
            } => json!({
                "lower": lower,
                "base": base,
                "order_task": order_task,
                "fallback": fallback.map(stack_order::Coordinator::detail),
            }),
            Self::NoteStackOrderLocked {
                order_task,
                chosen,
                lower,
                lower_branch,
                parent_branch,
                moved,
                coordinator,
            } => json!({
                "order_task": order_task,
                "chosen": chosen,
                "lower": lower,
                "lower_branch": lower_branch,
                "parent_branch": parent_branch,
                "moved": moved,
                "coordinator": coordinator,
            }),
            Self::EscalateStackOrder {
                order_task,
                parent,
                prs,
                choices,
            } => json!({
                "order_task": order_task,
                "parent": parent,
                "prs": prs,
                "choices": choices,
            }),
            Self::CloseStackOrder {
                order_task,
                parent,
                prs,
                done,
            } => json!({
                "order_task": order_task,
                "parent": parent,
                "prs": prs,
                "done": done,
            }),
            Self::MergePr {
                head,
                evidence,
                owner,
            } => with_owner(json!({ "head": head, "evidence": evidence }), *owner),
            Self::MergeStack {
                up_to,
                heads,
                evidence,
                owner,
            } => with_owner(
                json!({
                    "up_to": up_to,
                    "heads": heads
                        .iter()
                        .map(|(n, h)| json!({ "number": n, "head": h }))
                        .collect::<Vec<_>>(),
                    "evidence": evidence,
                }),
                *owner,
            ),
            Self::NoteAutoMergeBlocked { reason } => json!({ "reason": reason }),
            Self::DequeueBlocked { head, threads } => json!({ "head": head, "threads": threads }),
            Self::DequeuePaused { head, enqueued_at } => json!({
                "head": head,
                "enqueued_at": enqueued_at
                    .format(&time::format_description::well_known::Rfc3339)
                    .ok(),
            }),
            Self::RecordAutoMerge {
                up_to,
                heads,
                evidence,
                stack,
                task,
                requested_at,
                owner,
            } => with_owner(
                json!({
                    "task": task,
                    "requested_at": requested_at.and_then(|t| {
                        t.format(&time::format_description::well_known::Rfc3339).ok()
                    }),
                    "up_to": up_to,
                    "heads": heads
                        .iter()
                        .map(|(n, h)| json!({ "number": n, "head": h }))
                        .collect::<Vec<_>>(),
                    "evidence": evidence,
                    "stack": stack,
                }),
                *owner,
            ),
            Self::Custom { payload, .. } => payload.clone(),
        }
    }
}

/// `detail` with `"owner": true` when the owner asked for the merge; unchanged otherwise.
fn with_owner(mut detail: serde_json::Value, owner: bool) -> serde_json::Value {
    if owner {
        detail["owner"] = json!(true);
    }
    detail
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
    Skip {
        rule: RuleId,
        reason: String,
        /// The skip waits for a fresh read of the PR (a field the rule needs is stale): the
        /// rule pass queues one.
        needs_read: bool,
    },
    /// The rule's condition holds but its effect is already there (GitHub or Axle shows
    /// it): nothing to do. Recorded as a skip with `detail.satisfied = true`; the
    /// comparator counts it as a match for an old-poller action.
    ///
    /// `replay` is the action the rule takes when the effect is missing, for an effect of
    /// several writes (a stage move and its signal): while its send is unfinished in the
    /// ledger (an attempt made the first write and failed before the last), a live executor
    /// performs it again, so the retry completes what the failed attempt left out.
    Satisfied {
        rule: RuleId,
        reason: String,
        replay: Option<Box<Action>>,
    },
}

impl Decision {
    pub fn rule(&self) -> RuleId {
        match self {
            Self::Act(a) => a.rule,
            Self::Skip { rule, .. } | Self::Satisfied { rule, .. } => *rule,
        }
    }

    pub fn reason(&self) -> &str {
        match self {
            Self::Act(a) => &a.reason,
            Self::Skip { reason, .. } | Self::Satisfied { reason, .. } => reason,
        }
    }

    pub fn skip(rule: RuleId, reason: impl Into<String>) -> Self {
        Self::Skip {
            rule,
            reason: reason.into(),
            needs_read: false,
        }
    }

    /// The skip of a rule that reads `fields` of a snapshot that has them stale.
    pub fn needs_read(rule: RuleId, fields: FieldSet) -> Self {
        let words: Vec<&str> = fields.iter().map(SnapField::as_str).collect();
        Self::Skip {
            rule,
            reason: format!("needs a fresh read: {}", words.join(", ")),
            needs_read: true,
        }
    }

    /// Whether this is a skip that waits for a fresh read (`needs_read`).
    pub fn waits_for_read(&self) -> bool {
        matches!(
            self,
            Self::Skip {
                needs_read: true,
                ..
            }
        )
    }

    pub fn satisfied(rule: RuleId, reason: impl Into<String>) -> Self {
        Self::Satisfied {
            rule,
            reason: reason.into(),
            replay: None,
        }
    }

    /// `Satisfied`, replaying `action` while its send is unfinished (see `Satisfied`).
    pub fn satisfied_replaying(rule: RuleId, reason: impl Into<String>, action: Action) -> Self {
        Self::Satisfied {
            rule,
            reason: reason.into(),
            replay: Some(Box::new(action)),
        }
    }
}

/// The task a PR is linked to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskLink {
    pub task_id: Uuid,
    pub status: TaskStatus,
    /// The task's own furthest stage (its greatest `task_stages` row, else `delivery_stage`).
    pub stage: Option<DeliveryStage>,
    /// When the task was last completed into `delivering`.
    pub completed_at: Option<OffsetDateTime>,
    /// How many of the task's direct children are live (not `done` or `cancelled`, the
    /// store's `LIVE_STATUSES`, as the parent rule counts open children): auto-complete
    /// leaves a parent with live children alone.
    pub live_children: usize,
    /// Minimum number of linked PRs that must land before delivery.
    pub expected_prs: Option<i64>,
    /// Why the task's approved acceptance specs hold it back at the PR's head ("spec `x`
    /// is fail at <head>"), read only for a `claimed` task: auto-complete's clean-stack
    /// branch waits on it. `None`: no approved specs, or each is `pass` or `xfail`.
    pub specs_pending: Option<String>,
}

/// One PR of the task's stack, in stack order, with its stored snapshot and its own marks
/// (stored engine marks plus the old poller's, translated by `rules::virtual_marks`), so a
/// sibling's carried review counts as it does for the PR being decided.
#[derive(Debug, Clone, PartialEq)]
pub struct StackMember {
    /// The PR's repository, `owner/name`: a task can hold PRs with the same number in
    /// different repositories, so a member is its repository and number together.
    pub repo: String,
    pub number: i64,
    pub snapshot: Option<PrSnapshot>,
    pub marks: Vec<EngineMark>,
    /// The stored snapshots of the stack parents this member (when merged) merged through,
    /// nearest first, as `RuleContext::parents` holds them for the PR being decided: what
    /// `landing_commit` needs to tell where the member's work went.
    pub parents: Vec<PrSnapshot>,
}

impl StackMember {
    /// Whether this member is the PR of `s` (same repository, ignoring ASCII case, and
    /// number).
    pub fn is(&self, s: &PrSnapshot) -> bool {
        self.number == s.change.number && self.repo.eq_ignore_ascii_case(&s.repo.path)
    }
}

/// The project's delivery settings a rule reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryContext {
    pub stages: Vec<DeliveryStage>,
    pub release_source: ReleaseSource,
    pub tag_pattern: Option<String>,
    pub deploy_source: DeploySource,
    pub required_environment: String,
    /// Project's PR-label setting, carried here so built-in rules remain pure.
    pub label_names: std::collections::BTreeMap<String, String>,
    pub risk_tier: String,
    pub harness: Option<String>,
    /// `delivery.pr_checklist` and the task's facts at the PR's head, read where the
    /// context is built so `pr_checklist` stays pure.
    pub checklist: pr_checklist::ChecklistFacts,
}

impl DeliveryContext {
    pub fn of(d: &ProjectDelivery) -> Self {
        Self {
            stages: d.stages.clone(),
            release_source: d.release_source,
            tag_pattern: d.tag_pattern.clone(),
            deploy_source: d.deploy_source,
            required_environment: d.required_environment.clone(),
            label_names: std::collections::BTreeMap::new(),
            risk_tier: "high".to_string(),
            harness: None,
            checklist: pr_checklist::ChecklistFacts::default(),
        }
    }

    pub fn has(&self, stage: DeliveryStage) -> bool {
        self.stages.contains(&stage)
    }
}

impl Default for DeliveryContext {
    fn default() -> Self {
        Self {
            stages: vec![DeliveryStage::InPr, DeliveryStage::Merged],
            release_source: ReleaseSource::None,
            tag_pattern: None,
            deploy_source: DeploySource::None,
            required_environment: String::new(),
            label_names: std::collections::BTreeMap::new(),
            risk_tier: "high".to_string(),
            harness: None,
            checklist: pr_checklist::ChecklistFacts::default(),
        }
    }
}

/// What a rule reads besides the snapshot and marks.
pub struct RuleContext<'a> {
    /// The in-flight task the PR is linked to; `None` for an unlinked PR.
    pub task: Option<TaskLink>,
    /// `review.max_rounds`, or 0 when `review.request_as = none`.
    pub review_max_rounds: i64,
    /// `review.blocking_severity`: a round counts toward `review_max_rounds` only after a
    /// round with findings at or above it.
    pub review_blocking_severity: crate::domain::Severity,
    pub review_timeout: time::Duration,
    /// `review.first_round_wait`: how long after a PR became ready for review the reviewer
    /// has for its own first round before Axle requests it.
    pub first_round_wait: time::Duration,
    /// Whether a write credential covers the repo (forge writes are possible).
    pub can_write: bool,
    pub reviewer: &'a dyn ReviewService,
    /// `delivery.auto_complete` for the task's project.
    pub auto_complete: bool,
    /// `delivery.retarget_stacked` for the task's project.
    pub retarget_stacked: bool,
    /// `delivery.register_stacks` for the task's project.
    pub register_stacks: bool,
    /// The task's PRs in stack order, this one included.
    pub stack: &'a [StackMember],
    /// Stored snapshots of same-repo PRs whose source branch is this PR's target, then
    /// theirs, nearest first (at most `MAX_STACK_PARENTS`).
    pub parents: &'a [PrSnapshot],
    /// The numbers of the `parents` found by their head branch alone: open PRs linked to no
    /// task (`Store::open_snapshots_by_branch`).
    pub unlinked_parents: &'a [i64],
    /// Why open PRs no task links on the branch this PR targets were not taken as its
    /// parent (no longer open when read again, or not read again).
    pub unread_bases: &'a [String],
    /// Stored snapshots of the other open same-repo PRs (linked PRs of any task) whose
    /// target branch is this PR's or one of its parents' (not the default branch): siblings
    /// on one branch of the chain, which a linear stack cannot hold.
    pub siblings: &'a [PrSnapshot],
    /// The numbers of the `siblings` no task links (found on the branch of a parent no task
    /// links).
    pub unlinked_siblings: &'a [i64],
    /// Stored snapshots of the other members of the forge stack this PR is in (any task),
    /// when its stack view shows one: what `stack_register` reads to find the PR below it
    /// after its base changed.
    pub stack_members: &'a [PrSnapshot],
    pub delivery: &'a DeliveryContext,
    /// Data an embedder hands its own rules (empty for the built-in ones).
    pub extensions: &'a Extensions,
    /// What `auto_merge` reads: its settings, and the stack around the PR while it is not
    /// off (`auto_merge::off()` when the engine does not fill it).
    pub auto_merge: &'a auto_merge::AutoMergeContext,
    /// What `stack_order` reads: the sibling sets the PR is in (`stack_order::none()` when
    /// the engine does not fill it).
    pub stack_order: &'a stack_order::StackOrderContext,
}

impl RuleContext<'_> {
    /// The other PRs' snapshots the context holds (parents, siblings, the stack and its
    /// parents, auto-merge's candidates, the ordering sets): a rule reads them as it reads
    /// the PR's own.
    pub fn snapshots(&self) -> impl Iterator<Item = &PrSnapshot> {
        let stack = self
            .stack
            .iter()
            .flat_map(|m| m.snapshot.iter().chain(&m.parents));
        let candidates = self
            .auto_merge
            .below
            .iter()
            .chain(&self.auto_merge.above)
            .map(|c| &c.snapshot);
        let sets = self.stack_order.sets.iter().flat_map(|set| {
            std::iter::once(&set.parent)
                .chain(set.members.iter().filter_map(|m| m.snapshot.as_ref()))
        });
        self.parents
            .iter()
            .chain(self.siblings)
            .chain(self.stack_members)
            .chain(stack)
            .chain(candidates)
            .chain(sets)
    }
}

/// Embedder data for rules, by name.
pub type Extensions = std::collections::HashMap<String, serde_json::Value>;

/// No extensions.
pub fn no_extensions() -> &'static Extensions {
    static EMPTY: std::sync::OnceLock<Extensions> = std::sync::OnceLock::new();
    EMPTY.get_or_init(Extensions::new)
}

/// The rule `review_round`'s mark words (see `review_round`).
pub mod marks {
    /// A head the reviewer reviewed and its patch hash: `{"reviewed_head", "patch_hash"}`.
    pub const REVIEWED_HEAD: &str = "reviewed_head";
    pub const PATCH_HASH: &str = "patch_hash";
    /// Commits the reviewer reviewed that the snapshot may no longer show:
    /// `{"codex_commits": [..]}`.
    pub const REVIEWED_COMMITS: &str = "codex_commits";
    /// A request Axle sent: `{"requested_head", "at", "request_comment"}` (`at` RFC 3339;
    /// `request_comment` the forge id of Axle's request comment the mark is timed at, when
    /// the snapshot showed it).
    pub const REQUESTED_HEAD: &str = "requested_head";
    pub const AT: &str = "at";
    pub const REQUEST_COMMENT: &str = "request_comment";
    /// The review cap was reached on the PR (the old poller's `cap_reached`, persisted even
    /// when no cap comment could be posted): `{"cap_reached": true}`.
    pub const CAP_REACHED: &str = "cap_reached";
    /// When a review was carried forward to `reviewed_head` (RFC 3339), on a carried-review
    /// mark that knows it.
    pub const CARRIED_AT: &str = "carried_at";
}

/// Whether a review request made at `asked` is answered on `head`: a reviewer round on
/// `head` at or after it, or a review carried forward to `head` at or after it (a carry made
/// before the request does not answer it). A request on an earlier head that was answered
/// there is closed when `head` carries that review: the carry comes after that round. A
/// carried-review mark that does not know when it was made (the old poller's) is taken as
/// made at the reviewer's latest round, the earliest it can have been.
pub fn request_answered(
    asked: time::OffsetDateTime,
    head: &str,
    rounds: &[crate::delivery::engine::review::ReviewRound],
    marks: &[EngineMark],
) -> bool {
    let head_lc = head.to_ascii_lowercase();
    let on_head = |sha: &str| {
        let sha = sha.to_ascii_lowercase();
        !sha.is_empty() && head_lc.starts_with(&sha)
    };
    if rounds
        .iter()
        .any(|r| on_head(&r.sha) && r.at.is_none_or(|a| a >= asked))
    {
        return true;
    }
    // A local reviewer's receipt on the head answers it too (`local_review`).
    if crate::delivery::engine::local_review::answers(marks, head, asked) {
        return true;
    }
    let latest_round = rounds.iter().filter_map(|r| r.at).max();
    marks
        .iter()
        .filter(|m| {
            m.detail
                .get(marks::REVIEWED_HEAD)
                .and_then(|v| v.as_str())
                .is_some_and(|h| h.eq_ignore_ascii_case(head))
        })
        .filter_map(|m| {
            m.detail
                .get(marks::CARRIED_AT)
                .and_then(|v| v.as_str())
                .and_then(|t| {
                    time::OffsetDateTime::parse(t, &time::format_description::well_known::Rfc3339)
                        .ok()
                })
                .or(latest_round)
        })
        .any(|carried| carried >= asked)
}

/// The first 7 characters of a SHA.
/// The PR's open stacked parent: the nearest stored parent snapshot that is open and whose
/// source branch is this PR's target. A PR stacked on one restacks onto it, never onto the
/// default branch.
pub fn open_parent(s: &PrSnapshot, ctx: &RuleContext) -> Option<i64> {
    ctx.parents
        .first()
        .filter(|p| {
            p.change.state == CrState::Open && p.change.source_branch == s.change.target_branch
        })
        .map(|p| p.change.number)
}

pub fn short(sha: &str) -> &str {
    &sha[..sha.len().min(7)]
}

/// `github.com/owner/name#7`: the host is part of every key built from it, so the same path
/// on two hosts (github.com and an Enterprise mirror) never shares an idempotency key.
pub fn pr_label(s: &PrSnapshot) -> String {
    format!("{}/{}#{}", s.repo.host, s.repo.path, s.change.number)
}

/// The skip every rule shares: no in-flight task is linked to the PR.
fn common_skip(ctx: &RuleContext) -> Option<String> {
    ctx.task
        .is_none()
        .then(|| "no in-flight task is linked to this PR".to_string())
}

/// The skip of a rule that acts only on an open PR of an unfinished task, if it applies.
/// (A finished task is decided only while the comparator follows it, `SETTLED_FOLLOW`.)
pub fn open_skip(s: &PrSnapshot, ctx: &RuleContext) -> Option<String> {
    if s.change.state != CrState::Open {
        return Some(format!("PR is {}", s.change.state.as_str()));
    }
    ctx.task
        .as_ref()
        .filter(|t| matches!(t.status, TaskStatus::Done | TaskStatus::Cancelled))
        .map(|t| format!("task is {}", t.status.as_str()))
}

/// One decision per applicable rule in `registry`, in its order. A rule that does not apply
/// to the project's configured delivery stages is omitted. A rule whose `needs` include a
/// stale field (`PrSnapshot::stale`) of the PR or of another PR the context holds
/// (`RuleContext::snapshots`), or an action whose guard below reads one, becomes a skip that
/// waits for a read (`Decision::needs_read`). The common skip applies to every applicable rule,
/// and so does the open-PR guard: an action about an open PR (`ActionKind::needs_open_pr`)
/// decided on a merged or closed PR, or for a finished task, becomes the skip `open_skip`
/// gives, whichever rule returned it.
/// An action that does not write to the forge (a note in the task's thread, a task or stage
/// change, an embedder's custom action) carries the task id in its idempotency key, so a PR
/// moved to another task acts for that task too instead of reading as already done. A key
/// the rule already built on the task id (a task or stage change) is kept as it is.
pub fn decide(
    registry: &RuleRegistry,
    s: &PrSnapshot,
    marks: &[EngineMark],
    ctx: &RuleContext,
    now: OffsetDateTime,
) -> Vec<Decision> {
    registry
        .rules()
        .iter()
        .filter(|rule| rule.applies(ctx.delivery))
        .map(|rule| {
            if let Some(reason) = common_skip(ctx) {
                return Decision::skip(RuleId(rule.id()), reason);
            }
            let stale = ctx
                .snapshots()
                .fold(s.stale, |n, o| n.union(o.stale))
                .intersection(rule.needs());
            if !stale.is_empty() {
                return Decision::needs_read(RuleId(rule.id()), stale);
            }
            let mut d = rule.decide(s, marks, ctx, now);
            // The guards below read the PR's state and queue entry, whatever the rule needs.
            if let Decision::Act(a) = &d {
                let mut guards = FieldSet::EMPTY;
                if a.kind.needs_open_pr() {
                    guards.insert(SnapField::State);
                }
                if queue_pause::paused_while_queued(&a.kind) {
                    // `queue_skip` reads the queue entry of an open PR.
                    guards.insert(SnapField::State);
                    guards.insert(SnapField::Queue);
                }
                let stale = guards.intersection(s.stale);
                if !stale.is_empty() {
                    return Decision::needs_read(a.rule, stale);
                }
            }
            if let Decision::Act(a) = &d
                && a.kind.needs_open_pr()
                && let Some(reason) = open_skip(s, ctx)
            {
                return Decision::skip(a.rule, reason);
            }
            if let Decision::Act(a) = &d
                && let Some(reason) = queue_pause::queue_skip(s, &a.kind)
            {
                return Decision::skip(a.rule, reason);
            }
            if let (Decision::Act(a), Some(task)) = (&mut d, &ctx.task) {
                let task_id = task.task_id.to_string();
                if !a.kind.forge_write() && !a.idempotency_key.contains(&task_id) {
                    a.idempotency_key = format!("{}:task:{task_id}", a.idempotency_key);
                }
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
                stage: None,
                completed_at: None,
                live_children: 0,
                expected_prs: None,
                specs_pending: None,
            }),
            review_max_rounds: 3,
            review_blocking_severity: crate::domain::Severity::P2,
            review_timeout: REVIEW_REQUEST_TIMEOUT,
            first_round_wait: time::Duration::minutes(15),
            can_write: true,
            reviewer: &Codex,
            auto_complete: true,
            retarget_stacked: true,
            register_stacks: true,
            stack: &[],
            parents: &[],
            unlinked_parents: &[],
            unread_bases: &[],
            siblings: &[],
            unlinked_siblings: &[],
            stack_members: &[],
            delivery: default_delivery(),
            extensions: no_extensions(),
            auto_merge: auto_merge::off(),
            stack_order: stack_order::none(),
        }
    }

    pub(crate) fn default_delivery() -> &'static DeliveryContext {
        static D: std::sync::OnceLock<DeliveryContext> = std::sync::OnceLock::new();
        D.get_or_init(DeliveryContext::default)
    }

    #[test]
    fn decide_returns_one_decision_per_applicable_rule() {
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
        let registry = RuleRegistry::builtin();
        for (s, c) in [
            (&open, ctx(TaskStatus::Claimed)),
            (&merged, ctx(TaskStatus::Claimed)),
            (&draft, ctx(TaskStatus::Delivering)),
            (&failing, ctx(TaskStatus::Blocked)),
            (&open, unlinked),
        ] {
            let out = decide(&registry, s, &[], &c, NOW);
            let ids: Vec<&str> = registry
                .rules()
                .iter()
                .filter(|r| r.applies(c.delivery))
                .map(|r| r.id())
                .collect();
            assert_eq!(
                out.iter().map(|d| d.rule().as_str()).collect::<Vec<_>>(),
                ids
            );
            assert!(out.iter().all(|d| !d.reason().is_empty()), "{out:?}");
        }
        let out = decide(&registry, &merged, &[], &ctx(TaskStatus::Claimed), NOW);
        for id in ["ci_note", "findings_note", "review_round"] {
            let d = out.iter().find(|d| d.rule().as_str() == id).unwrap();
            assert_eq!(d.reason(), "PR is merged");
        }
    }

    /// For each rule that writes to a PR (a comment, a retarget, a note about its review,
    /// CI or conflict state): a snapshot it acts on while the PR is open, and the parents.
    fn pr_writers() -> Vec<(&'static str, PrSnapshot, Vec<PrSnapshot>)> {
        use crate::delivery::engine::model::{CheckRollup, MergeState, Thread};
        use crate::delivery::engine::review::tests::{comment, person};
        let mut failing = snapshot("aaaaaaaa1");
        failing.checks.rollup = CheckRollup::Failing;
        let mut findings = snapshot("aaaaaaaa1");
        findings.threads.items.push(Thread {
            resolved: false,
            outdated: false,
            side: None,
            path: Some("src/a.rs".into()),
            line: Some(1),
            first: Some(comment(
                "t1",
                person("rev", false),
                "please fix",
                datetime!(2026-12-09 10:00 UTC),
            )),
            number: None,
            repliers: Vec::new(),
            last: None,
            replies: Vec::new(),
        });
        let mut conflict = snapshot("aaaaaaaa1");
        conflict.change.merge_state = MergeState::Conflict;
        let mut child = snapshot("aaaaaaaa1");
        child.change.source_branch = "feat/child".into();
        child.change.target_branch = "feat/parent".into();
        let mut parent = snapshot("ppppppp1");
        parent.change.number = 5;
        parent.change.source_branch = "feat/parent".into();
        parent.change.state = CrState::Merged;
        vec![
            ("ci_note", failing, vec![]),
            ("findings_note", findings, vec![]),
            ("review_round", review_round::tests::due(), vec![]),
            ("conflict_note", conflict, vec![]),
            ("stack_retarget", child, vec![parent]),
        ]
    }

    #[test]
    fn no_rule_writes_to_a_merged_or_closed_pr() {
        let registry = RuleRegistry::builtin();
        for (id, open, parents) in pr_writers() {
            for can_write in [true, false] {
                for status in [TaskStatus::Claimed, TaskStatus::Delivering] {
                    let c = RuleContext {
                        can_write,
                        parents: &parents,
                        ..ctx(status)
                    };
                    let of = |s: &PrSnapshot| {
                        decide(&registry, s, &[], &c, NOW)
                            .into_iter()
                            .find(|d| d.rule().as_str() == id)
                            .unwrap()
                    };
                    match of(&open) {
                        Decision::Act(a) => assert!(a.kind.needs_open_pr(), "{id}: {a:?}"),
                        d => panic!("{id} ({status:?}) should act on the open PR: {d:?}"),
                    }
                    for state in [CrState::Merged, CrState::Closed] {
                        let mut s = open.clone();
                        s.change.state = state;
                        let d = of(&s);
                        assert!(matches!(d, Decision::Skip { .. }), "{id} {state:?}: {d:?}");
                        assert_eq!(d.reason(), format!("PR is {}", state.as_str()), "{id}");
                    }
                }
            }
        }
    }

    /// A rule that always returns `kind`, whatever the PR's state.
    struct Always(ActionKind);

    impl crate::delivery::engine::registry::Rule for Always {
        fn id(&self) -> &'static str {
            "acme.always"
        }
        fn label(&self) -> &'static str {
            "Always"
        }
        fn decide(
            &self,
            _: &PrSnapshot,
            _: &[EngineMark],
            _: &RuleContext,
            _: OffsetDateTime,
        ) -> Decision {
            Decision::Act(Action {
                rule: RuleId("acme.always"),
                kind: self.0.clone(),
                idempotency_key: "k".into(),
                reason: "due".into(),
            })
        }
    }

    #[test]
    fn decide_drops_pr_writes_on_a_merged_or_closed_pr_whatever_the_rule() {
        let writes = [
            ActionKind::NoteCiFailing { failing: vec![] },
            ActionKind::NoteFindings {
                items: 1,
                changes_requested: false,
            },
            ActionKind::RequestReview {
                service: "codex",
                round: 2,
                counted: true,
            },
            ActionKind::NoteReviewWanted {
                round: 2,
                counted: true,
                ignored_at: None,
            },
            ActionKind::NoteReviewCap {
                rounds: 3,
                max: 3,
                reviews: None,
            },
            ActionKind::RetargetPr {
                parent: 5,
                base: "main".into(),
            },
            ActionKind::NoteRetargetCommand {
                parent: 5,
                base: "main".into(),
            },
            ActionKind::NoteConflict {
                base: "main".into(),
                parent: None,
            },
            ActionKind::StopCiMainRed {
                stop_reason: "failure_diverged".into(),
            },
        ];
        // What acts on a merged PR by design: the merge completes the task and moves stages.
        let lifecycle = [
            ActionKind::CompleteMerged {
                number: 7,
                merge_sha: Some("m".into()),
            },
            ActionKind::AdvanceMerged {
                sha: Some("m".into()),
            },
            ActionKind::AdvanceReleased {
                version: "v1".into(),
                release: "release:1".into(),
            },
            ActionKind::AdvanceDeployed {
                environment: "prod".into(),
                deployment: "d1".into(),
            },
            ActionKind::Custom {
                kind: "acme.ping".into(),
                payload: json!({}),
            },
        ];
        let c = ctx(TaskStatus::Delivering);
        for (kind, guarded) in writes
            .into_iter()
            .map(|k| (k, true))
            .chain(lifecycle.into_iter().map(|k| (k, false)))
        {
            assert_eq!(kind.needs_open_pr(), guarded, "{kind:?}");
            let registry = RuleRegistry::new()
                .with(std::sync::Arc::new(Always(kind.clone())))
                .unwrap();
            let open = snapshot("aaaaaaaa1");
            assert!(matches!(
                decide(&registry, &open, &[], &c, NOW)[0],
                Decision::Act(_)
            ));
            for state in [CrState::Merged, CrState::Closed] {
                let mut s = open.clone();
                s.change.state = state;
                let d = decide(&registry, &s, &[], &c, NOW).remove(0);
                if guarded {
                    assert_eq!(
                        d,
                        Decision::skip(RuleId("acme.always"), format!("PR is {}", state.as_str())),
                        "{kind:?}"
                    );
                } else {
                    assert!(matches!(d, Decision::Act(_)), "{kind:?} {state:?}: {d:?}");
                }
            }
        }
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
                    stage: None,
                    completed_at: None,
                    live_children: 0,
                    expected_prs: None,
                    specs_pending: None,
                }),
                ..ctx(TaskStatus::Claimed)
            };
            match decide(&RuleRegistry::builtin(), &failing, &[], &c, NOW).remove(0) {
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
            rule: RuleId::REVIEW_ROUND,
            idempotency_key: "k".into(),
            reason: "r".into(),
            kind: ActionKind::NoteReviewCap {
                rounds: 3,
                max: 3,
                reviews: None,
            },
        };
        assert!(forge.kind.forge_write(), "the PR comment is keyed per PR");
        forge.kind = ActionKind::NoteReviewWanted {
            round: 2,
            counted: true,
            ignored_at: None,
        };
        assert!(
            !forge.kind.forge_write(),
            "the owner note is keyed per task"
        );
    }

    #[test]
    fn a_key_already_on_the_task_is_not_suffixed_again() {
        struct Stage;
        impl crate::delivery::engine::registry::Rule for Stage {
            fn id(&self) -> &'static str {
                "acme.stage"
            }
            fn label(&self) -> &'static str {
                "Stage"
            }
            fn decide(
                &self,
                _: &PrSnapshot,
                _: &[EngineMark],
                ctx: &RuleContext,
                _: OffsetDateTime,
            ) -> Decision {
                let task = ctx.task.as_ref().unwrap().task_id;
                Decision::Act(Action {
                    rule: RuleId("acme.stage"),
                    idempotency_key: format!("acme.stage:{task}"),
                    reason: "r".into(),
                    kind: ActionKind::AdvanceMerged { sha: None },
                })
            }
        }
        let registry = RuleRegistry::new()
            .with(std::sync::Arc::new(Stage))
            .unwrap();
        let c = ctx(TaskStatus::Claimed);
        let task = c.task.as_ref().unwrap().task_id;
        match decide(&registry, &snapshot("aaaaaaaa1"), &[], &c, NOW).remove(0) {
            Decision::Act(a) => assert_eq!(a.idempotency_key, format!("acme.stage:{task}")),
            d => panic!("{d:?}"),
        }
    }

    #[test]
    fn keys_carry_the_host() {
        let a = snapshot("aaaaaaaa1");
        let mut b = snapshot("aaaaaaaa1");
        b.repo.host = "ghe.example.com".into();
        assert_eq!(pr_label(&a), "github.com/acme/web#7");
        assert_ne!(pr_label(&a), pr_label(&b));
    }

    #[test]
    fn old_dequeue_action_detail_defaults_new_diagnostic_fields() {
        let old = json!({
            "reason": "CI_FAILURE",
            "at": "2026-12-09T11:30:00Z"
        });
        let detail: NoteDequeuedDetail = serde_json::from_value(old).unwrap();
        assert_eq!(detail.reason.as_deref(), Some("CI_FAILURE"));
        assert_eq!(detail.at, datetime!(2026-12-09 11:30 UTC));
        assert_eq!(detail.failed_lower_pr, None);
        assert!(detail.failed_jobs.is_empty());
        assert_eq!(detail.failed_test, None);
        assert_eq!(detail.run_url, None);
    }

    #[test]
    fn fingerprint_is_stable_and_order_sensitive() {
        assert_eq!(fingerprint(["a", "b"]), fingerprint(["a", "b"]));
        assert_ne!(fingerprint(["a", "b"]), fingerprint(["ab"]));
        assert_eq!(fingerprint(["a"]).len(), 16);
    }

    fn failing() -> PrSnapshot {
        let mut s = snapshot("aaaaaaaa1");
        s.checks.rollup = crate::delivery::engine::model::CheckRollup::Failing;
        s
    }

    fn of(registry: &RuleRegistry, s: &PrSnapshot, id: &str) -> Decision {
        decide(registry, s, &[], &ctx(TaskStatus::Claimed), NOW)
            .into_iter()
            .find(|d| d.rule().as_str() == id)
            .unwrap()
    }

    #[test]
    fn a_stale_needed_field_waits_for_a_read() {
        let registry = RuleRegistry::builtin();
        let mut s = failing();
        s.stale.insert(SnapField::Checks);
        s.stale.insert(SnapField::Main);
        let d = of(&registry, &s, "ci_note");
        assert!(d.waits_for_read(), "{d:?}");
        assert_eq!(d.reason(), "needs a fresh read: checks, main");
    }

    #[test]
    fn a_stale_field_the_rule_does_not_need_is_ignored() {
        let registry = RuleRegistry::builtin();
        let fresh = of(&registry, &failing(), "ci_note");
        assert!(matches!(fresh, Decision::Act(_)), "{fresh:?}");
        let mut s = failing();
        s.stale.insert(SnapField::Conversation);
        assert_eq!(of(&registry, &s, "ci_note"), fresh);
        // The open-PR guard reads the state: a stale state holds the action.
        s.stale.insert(SnapField::State);
        let d = of(&registry, &s, "ci_note");
        assert!(d.waits_for_read(), "{d:?}");
    }

    #[test]
    fn a_stale_field_of_a_parent_the_rule_reads_waits_for_a_read() {
        let registry = RuleRegistry::builtin();
        let (_, child, mut parents) = pr_writers().remove(4);
        let retarget = |parents: &[PrSnapshot]| {
            let c = RuleContext {
                parents,
                ..ctx(TaskStatus::Claimed)
            };
            decide(&registry, &child, &[], &c, NOW)
                .into_iter()
                .find(|d| d.rule() == RuleId::STACK_RETARGET)
                .unwrap()
        };
        let fresh = retarget(&parents);
        assert!(matches!(fresh, Decision::Act(_)), "{fresh:?}");
        parents[0].stale.insert(SnapField::Checks);
        assert_eq!(retarget(&parents), fresh);
        parents[0].stale.insert(SnapField::State);
        let d = retarget(&parents);
        assert!(d.waits_for_read(), "{d:?}");
        assert_eq!(d.reason(), "needs a fresh read: state");
    }

    #[test]
    fn a_custom_rule_needs_every_field() {
        let registry = RuleRegistry::new()
            .with(std::sync::Arc::new(Always(ActionKind::AdvanceMerged {
                sha: None,
            })))
            .unwrap();
        let mut s = snapshot("aaaaaaaa1");
        s.stale.insert(SnapField::Landing);
        assert_eq!(
            decide(&registry, &s, &[], &ctx(TaskStatus::Claimed), NOW)[0],
            Decision::needs_read(RuleId("acme.always"), FieldSet::of(&[SnapField::Landing]))
        );
    }

    /// `s` with field group `f` changed, in two ways.
    fn perturb(s: &PrSnapshot, f: SnapField) -> [PrSnapshot; 2] {
        use crate::delivery::engine::merge_queue::{
            MergeQueueView, QueueEntry, QueueRemoval, QueueState,
        };
        use crate::delivery::engine::model::*;
        use crate::delivery::engine::review::tests::{comment, person, review};
        let at = datetime!(2026-12-09 11:00 UTC);
        let (mut a, mut b) = (s.clone(), s.clone());
        let head = s.change.head_sha.clone();
        let merge_sha = s.change.merge_commit_sha.clone().unwrap_or("m9".into());
        let removal = QueueRemoval {
            id: "R9".into(),
            at,
            reason: Some("CI_FAILURE".into()),
            head_sha: Some(head.clone()),
            failed_jobs: vec![],
            failed_test: None,
            group_sha: None,
            run_url: None,
        };
        let thread = Thread {
            resolved: false,
            outdated: false,
            side: None,
            path: Some("src/b.rs".into()),
            line: Some(2),
            first: Some(comment("t9", person("rev", false), "fix this", at)),
            number: None,
            repliers: Vec::new(),
            last: None,
            replies: Vec::new(),
        };
        match f {
            SnapField::State => {
                a.change.state = CrState::Merged;
                a.change.merged_at = Some(at);
                a.change.merge_commit_sha = Some("m9".into());
                b.change.state = match s.change.state {
                    CrState::Open => CrState::Closed,
                    _ => CrState::Open,
                };
                b.change.merged_at = None;
                b.change.merge_commit_sha = None;
            }
            SnapField::Draft => {
                a.change.draft = !s.change.draft;
                b.change.ready_at = Some(NOW);
            }
            SnapField::Head => {
                a.change.head_sha = "fffffff99".into();
                a.change.source_branch = "feat/other".into();
                b.change.patch_hash = Some("hash-9".into());
                b.change.files_listed = !s.change.files_listed;
            }
            SnapField::Base => {
                a.change.target_branch = "feat/base".into();
                a.change.base_sha = "base9".into();
                b.change.default_branch = Some("trunk".into());
            }
            SnapField::Meta => {
                a.change.title = "Other".into();
                a.change.body = Some("other".into());
                a.change.author = Some(person("rev", false));
                b.change.author = None;
                b.change.opened_at = Some(NOW);
                b.change.updated_at = Some(at);
            }
            SnapField::MergeMethod => {
                a.change.merge_method = Some(MergeMethod::Squash);
                b.change.merge_method = Some(MergeMethod::MergeCommit);
            }
            SnapField::Commits => {
                a.change.commits.push(Commit {
                    sha: "c9".into(),
                    message: String::new(),
                    authors: vec!["rev".into()],
                });
                b.change.commits_complete = !s.change.commits_complete;
            }
            SnapField::Files => {
                a.change.files.push(ChangedFile {
                    path: "src/store/x.rs".into(),
                    additions: 1,
                    deletions: 0,
                    change: "modified".into(),
                    previous_path: None,
                });
                b.change.files_complete = !s.change.files_complete;
            }
            SnapField::Checks => {
                a.checks.rollup = match s.checks.rollup {
                    CheckRollup::Failing => CheckRollup::Passing,
                    _ => CheckRollup::Failing,
                };
                a.checks.items.push(Check {
                    name: "lint".into(),
                    source: None,
                    state: CheckState::Failing,
                    required: true,
                    url: None,
                });
                b.checks.rollup = CheckRollup::Pending;
                b.checks.complete = false;
            }
            SnapField::Mergeability => {
                a.change.merge_state = match s.change.merge_state {
                    MergeState::Conflict => MergeState::Clean,
                    _ => MergeState::Conflict,
                };
                b.change.mergeable = None;
                b.change.merge_state = MergeState::Unknown;
            }
            SnapField::Reviews => {
                let mut r = review(person("rev", false), &head, Some(1), at);
                r.verdict = Verdict::ChangesRequested;
                a.reviews.items.push(r);
                b.reviews.items.clear();
                b.reviews.complete = false;
            }
            SnapField::Threads => {
                a.threads.items.push(thread);
                b.threads.items.clear();
                b.threads.complete = false;
            }
            SnapField::Conversation => {
                a.conversation
                    .comments
                    .push(comment("c9", person("rev", false), "hello", at));
                b.conversation.comments.clear();
                b.conversation.complete = false;
            }
            SnapField::Queue => {
                let removed = s.merge_queue.as_ref().and_then(|q| q.removed.clone());
                a.merge_queue = Some(MergeQueueView {
                    entry: Some(QueueEntry {
                        state: QueueState::AwaitingChecks,
                        position: 1,
                        enqueued_at: Some(at),
                    }),
                    removed: removed.clone(),
                });
                b.merge_queue = Some(MergeQueueView {
                    entry: None,
                    removed,
                });
            }
            SnapField::QueueRemoval => {
                let entry = s.merge_queue.as_ref().and_then(|q| q.entry.clone());
                a.merge_queue = Some(MergeQueueView {
                    entry: entry.clone(),
                    removed: Some(removal),
                });
                b.merge_queue = Some(MergeQueueView {
                    entry,
                    removed: None,
                });
            }
            SnapField::Main => {
                a.main = Some(MainView {
                    branch: "main".into(),
                    sha: "m0".into(),
                    checks: Checks {
                        rollup: CheckRollup::Failing,
                        items: vec![],
                        complete: true,
                    },
                    required: vec![],
                });
                b.main = None;
            }
            SnapField::Stack => {
                a.stack = Some(StackView {
                    read_at: at,
                    membership: Some(StackMembership {
                        number: 3,
                        position: 1,
                        size: 2,
                        open: true,
                        members: vec![s.change.number, 99],
                    }),
                    since: None,
                });
                b.stack = None;
            }
            SnapField::Delivery => {
                a.delivery = Some(DeliveryView {
                    read_at: at,
                    releases: Some(vec![ReleaseSeen {
                        id: "release:9".into(),
                        tag: "v9".into(),
                        draft: false,
                        prerelease: false,
                        published_at: Some(at),
                        contains: Some(true),
                    }]),
                    deployments: Some(vec![]),
                    releases_error: None,
                    deployments_error: None,
                    commit: Some("d9".into()),
                });
                b.delivery = None;
            }
            SnapField::Landing => {
                a.landing = Some(LandingView {
                    read_at: at,
                    commit: merge_sha,
                    default_branch: s.change.default_branch.clone().unwrap_or_default(),
                    contained: Some(true),
                    via: None,
                    error: None,
                });
                b.landing = None;
            }
        }
        [a, b]
    }

    /// The needs audit: no built-in rule's decision changes when a field group outside its
    /// `needs` changes, over the shared fixtures. A rule that reads a field it did not
    /// declare fails here.
    #[test]
    fn rules_read_only_what_they_need() {
        use crate::delivery::engine::merge_queue::{MergeQueueView, QueueEntry, QueueState};
        let mut fixtures: Vec<(PrSnapshot, Vec<PrSnapshot>)> = pr_writers()
            .into_iter()
            .map(|(_, s, parents)| (s, parents))
            .collect();
        let mut merged = snapshot("aaaaaaaa1");
        merged.change.state = CrState::Merged;
        merged.change.merged_at = Some(datetime!(2026-12-09 11:00 UTC));
        merged.change.merge_commit_sha = Some("m1".into());
        let mut closed = snapshot("aaaaaaaa1");
        closed.change.state = CrState::Closed;
        let mut draft = snapshot("aaaaaaaa1");
        draft.change.draft = true;
        let mut queued = snapshot("aaaaaaaa1");
        queued.merge_queue = Some(MergeQueueView {
            entry: Some(QueueEntry {
                state: QueueState::Queued,
                position: 2,
                enqueued_at: None,
            }),
            removed: None,
        });
        let mut reviewed = snapshot("aaaaaaaa1");
        reviewed
            .reviews
            .items
            .push(crate::delivery::engine::review::tests::review(
                crate::delivery::engine::review::tests::codex(),
                "aaaaaaaa1",
                Some(0),
                datetime!(2026-12-09 11:00 UTC),
            ));
        for s in [
            snapshot("aaaaaaaa1"),
            merged,
            closed,
            draft,
            queued,
            reviewed,
        ] {
            fixtures.push((s, vec![]));
        }
        let all_stages = DeliveryContext {
            stages: vec![
                DeliveryStage::InPr,
                DeliveryStage::Merged,
                DeliveryStage::Released,
                DeliveryStage::Deployed,
            ],
            ..DeliveryContext::default()
        };
        let registry = RuleRegistry::builtin();
        for rule in registry.rules() {
            let outside = FieldSet::ALL.difference(rule.needs());
            for (s, parents) in &fixtures {
                for status in [TaskStatus::Claimed, TaskStatus::Delivering] {
                    for stage in [None, Some(DeliveryStage::Merged)] {
                        let mut c = RuleContext {
                            parents,
                            delivery: &all_stages,
                            ..ctx(status)
                        };
                        if let Some(t) = c.task.as_mut() {
                            t.stage = stage;
                        }
                        let base = rule.decide(s, &[], &c, NOW);
                        for f in outside.iter() {
                            for v in perturb(s, f) {
                                assert_eq!(
                                    rule.decide(&v, &[], &c, NOW),
                                    base,
                                    "{} reads {f:?}, outside its needs",
                                    rule.id()
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}
