//! The executor: turns decisions into `engine_actions` rows, one repo at a time.
//!
//! - **Shadow** (every rule the engine does not own): record only; it never sends a forge
//!   write, a note or a wake. An action whose idempotency key already has a `done` row is
//!   recorded as skipped, and so is a custom action kind no handler is registered for ("no
//!   handler for action kind …"). A `Satisfied` decision is recorded as a skip with
//!   `detail.satisfied = true`.
//! - **Live** (a rule set to `engine`, `owners::Owner::Engine`, with `Executor::live`): the
//!   action is claimed in the send ledger (`engine_sends`, keyed by the action's idempotency key)
//!   in one guarded write, performed, and the claim finished as sent, skipped or failed (with
//!   a backoff), then recorded with `mode = live`. A claim that another attempt holds, that
//!   waits for its retry, that gave up or that is finished is recorded and not performed. A
//!   lost attempt (its lease ran out: a crash between the action and its record) is taken
//!   over, and a failed one retried, with the performer told when the send was first
//!   claimed, so it checks for an earlier attempt's effect first.
//! - **Replay:** a `Satisfied` decision of a rule the engine owns that names its action
//!   (`replay`: a stage move, whose signal is a second write) is performed again while that
//!   action's send is unfinished in the ledger, so an attempt that moved the stage and then
//!   failed before its signal is finished by the next pass, though the rule now sees the
//!   stage reached.
//! - **Open PRs only:** before performing an action about an open PR
//!   (`ActionKind::needs_open_pr`: a PR comment, a retarget, a review, CI or conflict note),
//!   the executor reads the PR's stored snapshot and Axle's PR row again; if either now shows
//!   the PR merged or closed (the snapshot the decision read was older), it records a live
//!   skip and sends nothing. The send ledger is not touched, so a reopened PR can still act.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use time::OffsetDateTime;
use uuid::Uuid;

use super::decide::{Action, ActionKind, Decision};
use super::model::{CrState, PrSnapshot};
use super::owners::Owner;
use super::perform::{PerformTarget, Performed, Performer};
use super::registry::ActionHandlers;
use crate::domain::{PrState, ProjectId, Task, TaskPr};
use crate::store::{
    ActionMode, ActionOutcome, DecisionKind, EngineAction, EngineActionFilter, EngineActionWrite,
    EngineSend, EngineSendClaim, EngineSendFinish, PrKey, SendClaim, SendState, Store, StoreError,
    StoreResult,
};

/// How long a send claim holds before another attempt may take it over.
pub const SEND_LEASE: time::Duration = time::Duration::minutes(2);
/// Attempts after which a failing send is given up.
pub const MAX_SEND_ATTEMPTS: i64 = 6;
/// A queue may briefly refuse an enqueue while GitHub is still processing it. Keep this
/// refusal retry bounded even though other auto-merge readiness failures retry indefinitely.
pub const MAX_QUEUE_PENDING_ATTEMPTS: i64 = 3;
const QUEUE_PENDING_COUNT_MARKER: &str = "\n[axl:queue_pending_count:v1=";
/// Shared effects-queue retry limits (kept here for decision documentation).
pub const FIRST_BACKOFF: time::Duration = time::Duration::seconds(5);
pub const MAX_BACKOFF: time::Duration = time::Duration::minutes(30);
/// How the reason of a merge (`merge_pr`, `merge_stack`) that ran out of tries starts: its
/// send stays failed and is tried again after `MAX_BACKOFF` at the same head, its queue
/// count restarted, rather than finished for good.
pub const GAVE_UP_FOR_NOW: &str = "gave up for now: ";

/// The wait before attempt `attempt + 1` after attempt `attempt` failed.
pub fn backoff(attempt: i64) -> time::Duration {
    crate::service::effects::EffectsService::backoff(attempt)
}

/// The ledger key of an action: its idempotency key, which names the forge host, repo and PR,
/// and already carries the task for every action that is about the task (a note in its
/// thread, a task or stage change: `decide` adds it), so a PR moved to another task acts for
/// that task too. A forge write (a review request, the review cap note, a retarget) is about
/// the PR alone and stays sent once for it, whichever task holds the PR. The task is the
/// ledger row's own column, and the scope too.
pub fn send_key(idempotency_key: &str) -> String {
    idempotency_key.to_string()
}

/// What the live path needs about one PR: its project, the owner of each rule, and what an
/// action is performed on.
pub struct LivePr<'a> {
    pub project: ProjectId,
    /// The owner of each rule id; a rule not listed is not live.
    pub owners: &'a HashMap<String, Owner>,
    pub task: &'a Task,
    pub pr: &'a TaskPr,
    pub snapshot: &'a PrSnapshot,
    pub review_max_rounds: i64,
    pub merge_queue_attempts: i64,
}

struct Live {
    performer: Arc<dyn Performer>,
}

/// One PR's decisions at one head.
pub struct PrDecisions<'a> {
    pub key: &'a PrKey,
    pub head_sha: &'a str,
    pub task_id: Option<Uuid>,
    /// The key (`CredentialSource::key`) of the write credential an action would use (`None`: no write credential).
    pub credential: Option<&'a str>,
    pub decisions: &'a [Decision],
    /// When the snapshot the decisions were made from was taken; recorded in each new
    /// row's detail as `snapshot_taken_at` (not a custom action's, whose detail is the
    /// embedder's), so a decision shows what it saw.
    pub snapshot_taken_at: Option<OffsetDateTime>,
    /// Where that snapshot's data came from (`None`: not recorded on it); recorded on each
    /// row.
    pub source: Option<&'a crate::store::Source>,
}

/// `detail` with the snapshot's time (`PrDecisions::snapshot_taken_at`) added, when known
/// and `detail` is an object.
fn with_snapshot(mut detail: serde_json::Value, d: &PrDecisions<'_>) -> serde_json::Value {
    if let (Some(at), Some(o)) = (d.snapshot_taken_at, detail.as_object_mut()) {
        let at = at
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_else(|_| at.to_string());
        o.insert(SNAPSHOT_TAKEN_AT.into(), serde_json::Value::String(at));
    }
    detail
}

/// An action's detail with the snapshot's time, except a custom action's: its detail is the
/// embedder's payload, kept as the rule gave it.
fn action_detail(a: &Action, d: &PrDecisions<'_>) -> serde_json::Value {
    match &a.kind {
        ActionKind::Custom { .. } => a.kind.detail(),
        _ => with_snapshot(a.kind.detail(), d),
    }
}

/// The `engine_actions.detail` field naming when the decision's snapshot was taken.
pub const SNAPSHOT_TAKEN_AT: &str = "snapshot_taken_at";

pub struct Executor {
    store: Arc<dyn Store>,
    /// Handlers for custom action kinds; a custom action without one is skipped.
    handlers: Arc<ActionHandlers>,
    /// One lock per repo, so one repo's decisions are recorded (and, later, performed) one
    /// at a time.
    repos: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// The live path; `None`: record-only.
    live: Option<Live>,
}

impl Executor {
    /// The record-only executor.
    pub fn shadow(store: Arc<dyn Store>) -> Self {
        Self {
            store,
            handlers: Arc::new(ActionHandlers::new()),
            repos: Mutex::new(HashMap::new()),
            live: None,
        }
    }

    /// Performs actions of rules the engine owns with `performer`.
    pub fn live(mut self, performer: Arc<dyn Performer>) -> Self {
        self.live = Some(Live { performer });
        self
    }

    /// Whether this executor performs actions of engine-owned rules.
    pub fn is_live(&self) -> bool {
        self.live.is_some()
    }

    /// Uses `handlers` for custom action kinds.
    pub fn with_handlers(mut self, handlers: Arc<ActionHandlers>) -> Self {
        self.handlers = handlers;
        self
    }

    fn repo_lock(&self, key: &PrKey) -> Arc<tokio::sync::Mutex<()>> {
        let name = format!("{}/{}/{}", key.forge, key.host, key.repo_path);
        self.repos
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(name)
            .or_default()
            .clone()
    }

    /// Records each decision in shadow (see the module comment); returns the rows as stored.
    pub async fn record(
        &self,
        d: &PrDecisions<'_>,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<EngineAction>> {
        self.run(d, None, now).await
    }

    /// Records each decision, and performs the actions of rules `live` puts on the engine
    /// (with a live executor). One decision's store error does not stop the others: the
    /// first is returned once all ran.
    pub async fn run(
        &self,
        d: &PrDecisions<'_>,
        live: Option<&LivePr<'_>>,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<EngineAction>> {
        let lock = self.repo_lock(d.key);
        let _held = lock.lock().await;
        let mut out = Vec::with_capacity(d.decisions.len());
        let mut first_err: Option<StoreError> = None;
        // Direct store writes always bump their count. The executor coalesces identical skips
        // for one hour with one read per PR pass, avoiding a write transaction per skipped rule.
        let needs_skip_throttle = d
            .decisions
            .iter()
            .any(|decision| matches!(decision, Decision::Skip { .. } | Decision::Satisfied { .. }));
        let recent_actions = if needs_skip_throttle {
            match self
                .store
                .list_engine_actions(&EngineActionFilter {
                    repo_path: Some(d.key.repo_path.clone()),
                    number: Some(d.key.number),
                    head_sha: Some(d.head_sha.to_string()),
                    include_terminal_skips: true,
                    ..Default::default()
                })
                .await
            {
                Ok(rows) => rows,
                Err(e) => {
                    first_err = Some(e);
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };
        for decision in d.decisions {
            let rule = decision.rule().as_str();
            let owner = live.and_then(|l| l.owners.get(rule).copied());
            if let (Some(l), Some(Owner::Engine), Decision::Act(a), true) =
                (live, owner, decision, self.live.is_some())
            {
                match self.act(d, l, a, now).await {
                    Ok(row) => out.push(row),
                    Err(e) => {
                        first_err.get_or_insert(e);
                    }
                }
                continue;
            }
            if let (
                Some(l),
                Some(Owner::Engine),
                Decision::Satisfied {
                    replay: Some(a), ..
                },
                true,
            ) = (live, owner, decision, self.live.is_some())
            {
                // The effect looks done, but an attempt of it may have failed after its first
                // write (a stage move whose signal was not written): finish that send.
                match self.unfinished(&a.idempotency_key).await {
                    Ok(false) => {}
                    Ok(true) => {
                        match self.act(d, l, a, now).await {
                            Ok(row) => out.push(row),
                            Err(e) => {
                                first_err.get_or_insert(e);
                            }
                        }
                        continue;
                    }
                    Err(e) => {
                        first_err.get_or_insert(e);
                        continue;
                    }
                }
            }
            let row = match decision {
                Decision::Skip { reason, .. } | Decision::Satisfied { reason, .. } => {
                    if needs_skip_throttle
                        && let Some(previous) =
                            recent_identical_skip(&recent_actions, d, rule, reason, now)
                    {
                        out.push(previous.clone());
                        continue;
                    }
                    let detail = with_snapshot(
                        if matches!(decision, Decision::Satisfied { .. }) {
                            serde_json::json!({ "satisfied": true })
                        } else {
                            serde_json::json!({})
                        },
                        d,
                    );
                    self.store
                        .record_engine_action(&EngineActionWrite {
                            key: d.key,
                            head_sha: d.head_sha,
                            rule,
                            task_id: d.task_id,
                            decision: DecisionKind::Skip,
                            action_kind: None,
                            idempotency_key: None,
                            reason,
                            mode: ActionMode::Shadow,
                            outcome: ActionOutcome::Skipped,
                            error_class: None,
                            credential: d.credential,
                            detail: &detail,
                            source: d.source,
                            now,
                        })
                        .await
                }
                Decision::Act(a) => {
                    let unhandled = match &a.kind {
                        ActionKind::Custom { kind, .. } if self.handlers.get(kind).is_none() => {
                            Some(format!("no handler for action kind `{kind}`"))
                        }
                        _ => None,
                    };
                    let done = match self.store.engine_action_done(&a.idempotency_key).await {
                        Ok(done) => done,
                        Err(e) => {
                            first_err.get_or_insert(e);
                            continue;
                        }
                    };
                    let done_reason = format!("already done ({})", a.idempotency_key);
                    let (reason, outcome) = match (&unhandled, done) {
                        (Some(why), _) => (why.as_str(), ActionOutcome::Skipped),
                        (None, true) => (done_reason.as_str(), ActionOutcome::Skipped),
                        (None, false) => (a.reason.as_str(), ActionOutcome::Pending),
                    };
                    let detail = action_detail(a, d);
                    self.store
                        .record_engine_action(&EngineActionWrite {
                            key: d.key,
                            head_sha: d.head_sha,
                            rule,
                            task_id: d.task_id,
                            decision: DecisionKind::Action,
                            action_kind: Some(a.kind.word()),
                            idempotency_key: Some(&a.idempotency_key),
                            reason,
                            mode: ActionMode::Shadow,
                            outcome,
                            error_class: None,
                            credential: d.credential,
                            detail: &detail,
                            source: d.source,
                            now,
                        })
                        .await
                }
            };
            match row {
                Ok(row) => out.push(row),
                Err(e) => {
                    first_err.get_or_insert(e);
                }
            }
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(out),
        }
    }

    /// Whether the send of the action keyed `idempotency_key` was started and not finished
    /// (sending, or failed: retried when due, or recorded as given up).
    async fn unfinished(&self, idempotency_key: &str) -> StoreResult<bool> {
        Ok(self
            .store
            .engine_send(&send_key(idempotency_key))
            .await?
            .is_some_and(|row| matches!(row.state, SendState::Sending | SendState::Failed)))
    }

    /// Why an action about an open PR (`ActionKind::needs_open_pr`) must not be sent now: the
    /// PR's newest stored snapshot or Axle's PR row, read again here, shows it merged or
    /// closed. `None`: it may be sent (or the action is not about an open PR).
    async fn pr_not_open(
        &self,
        d: &PrDecisions<'_>,
        l: &LivePr<'_>,
        a: &Action,
    ) -> StoreResult<Option<String>> {
        if !a.kind.needs_open_pr() {
            return Ok(None);
        }
        let mut state = l.snapshot.change.state;
        if let Some(stored) = self.store.pr_snapshot(d.key).await?
            && let Ok(s) = PrSnapshot::from_stored(&stored)
            && s.taken_at >= l.snapshot.taken_at
        {
            state = s.change.state;
        }
        if state != CrState::Open {
            return Ok(Some(format!(
                "not sent: the PR is {} now (its newest snapshot)",
                state.as_str()
            )));
        }
        let row = self
            .store
            .task_prs(&[l.task.id])
            .await?
            .into_iter()
            .find(|p| p.number == l.pr.number && p.repo.eq_ignore_ascii_case(&l.pr.repo));
        let row_state = row.map_or(l.pr.state, |p| p.state);
        if row_state != PrState::Open {
            return Ok(Some(format!(
                "not sent: the PR is {} now (Axle's PR row)",
                row_state.as_str()
            )));
        }
        Ok(None)
    }

    /// One action of a rule the engine owns: check the PR is still open (`pr_not_open`),
    /// claim, perform, finish, record.
    async fn act(
        &self,
        d: &PrDecisions<'_>,
        l: &LivePr<'_>,
        a: &Action,
        now: OffsetDateTime,
    ) -> StoreResult<EngineAction> {
        let live = self.live.as_ref().expect("act runs on a live executor");
        let detail = action_detail(a, d);
        let rule = a.rule.as_str();
        let write =
            |mode: ActionMode, outcome: ActionOutcome, class: Option<String>, reason: String| {
                let detail = detail.clone();
                async move {
                    self.store
                        .record_engine_action(&EngineActionWrite {
                            key: d.key,
                            head_sha: d.head_sha,
                            rule,
                            task_id: d.task_id,
                            decision: DecisionKind::Action,
                            action_kind: Some(a.kind.word()),
                            idempotency_key: Some(&a.idempotency_key),
                            reason: &reason,
                            mode,
                            outcome,
                            error_class: class.as_deref(),
                            credential: d.credential,
                            detail: &detail,
                            source: d.source,
                            now,
                        })
                        .await
                }
            };
        if let Some(why) = self.pr_not_open(d, l, a).await? {
            return write(ActionMode::Live, ActionOutcome::Skipped, None, why).await;
        }
        let key = send_key(&a.idempotency_key);
        let claim = self
            .store
            .claim_engine_send(&EngineSendClaim {
                key: d.key,
                head_sha: d.head_sha,
                rule,
                action_kind: a.kind.word(),
                task_id: d.task_id,
                send_key: &key,
                lease: SEND_LEASE,
                // A kind that keeps retrying while it is decided (an auto-merge waiting on
                // GitHub's readiness) is never given up; its backoff caps at `MAX_BACKOFF`.
                max_attempts: if a.kind.retries_while_decided() {
                    i64::MAX
                } else {
                    MAX_SEND_ATTEMPTS
                },
                now,
            })
            .await?;
        let (attempt, lease_token, resumed_from) = match claim {
            SendClaim::Claimed {
                attempt,
                lease_token,
                resumed_from,
            } => (attempt, lease_token, resumed_from),
            SendClaim::Finished(row) => {
                let why = if row.backfilled {
                    format!("already done by the old poller ({})", row.reason)
                } else {
                    format!("already done ({})", row.reason)
                };
                return write(
                    ActionMode::Live,
                    ActionOutcome::Skipped,
                    row.error_class,
                    why,
                )
                .await;
            }
            SendClaim::Busy(row) => {
                return write(
                    ActionMode::Live,
                    ActionOutcome::Pending,
                    None,
                    format!(
                        "another attempt is sending it (until {})",
                        row.lease_until.map_or_else(String::new, stamp)
                    ),
                )
                .await;
            }
            SendClaim::Waiting(row) => {
                return write(
                    ActionMode::Live,
                    ActionOutcome::Failed,
                    row.error_class,
                    format!(
                        "attempt {} failed ({}); next attempt at {}",
                        row.attempts,
                        human_send_reason(&row.reason),
                        row.next_attempt_at.map_or_else(String::new, stamp)
                    ),
                )
                .await;
            }
            SendClaim::GaveUp(row) => {
                // Recorded once: a later pass leaves the row as it is (no new row, no bump).
                let recorded = self
                    .store
                    .list_engine_actions(&EngineActionFilter {
                        idempotency_key: Some(a.idempotency_key.clone()),
                        include_terminal_skips: true,
                        limit: 1,
                        ..Default::default()
                    })
                    .await?;
                if let Some(previous) = recorded.first().filter(|r| gave_up_recorded(&row, r)) {
                    return Ok(previous.clone());
                }
                return write(
                    ActionMode::Live,
                    ActionOutcome::Failed,
                    row.error_class.clone(),
                    gave_up_reason(&row),
                )
                .await;
            }
        };
        // A retry, of a lost attempt or a failed one: any earlier attempt may have made the
        // effect (a forge comment GitHub accepted though its answer was lost), so the
        // performer checks for it since the send's first claim, not only since the last.
        let resumed_from = if attempt > 1 || resumed_from.is_some() {
            self.store
                .engine_send(&key)
                .await?
                .map(|row| row.created_at)
                .or(resumed_from)
        } else {
            None
        };
        let target = PerformTarget {
            key: d.key,
            head_sha: d.head_sha,
            task: l.task,
            pr: l.pr,
            snapshot: l.snapshot,
            review_max_rounds: l.review_max_rounds,
            resumed_from,
        };
        let performed = live.performer.perform(a, &target).await;
        // The send row's `reason` is durable across restarts and scoped by the head-specific
        // send key. Preserve a queue-only counter there, independent of general retries.
        let previous_queue_pending = self
            .store
            .engine_send(&key)
            .await?
            .as_ref()
            .map(|row| queue_pending_count(&row.reason))
            .unwrap_or(0);
        let queue_pending_attempts = previous_queue_pending
            + if matches!(&performed, Performed::Failed { class, .. } if class == "queue_pending") {
                1
            } else {
                0
            };
        let refund = matches!(performed, Performed::Deferred(_));
        let merge = matches!(
            a.kind,
            ActionKind::MergePr { .. } | ActionKind::MergeStack { .. }
        );
        // Owner requests retain their existing policy.
        let queue_limit = match a.kind {
            ActionKind::MergePr { owner: false, .. }
            | ActionKind::MergeStack { owner: false, .. } => l.merge_queue_attempts,
            _ => MAX_QUEUE_PENDING_ATTEMPTS,
        };
        let (state, class, reason, next, outcome) = match &performed {
            Performed::Deferred(why) => (
                SendState::Failed,
                Some("deferred".to_string()),
                why.clone(),
                Some(now + backoff(attempt)),
                ActionOutcome::Pending,
            ),
            Performed::Sent(what) => (
                SendState::Sent,
                None,
                what.clone(),
                None,
                ActionOutcome::Done,
            ),
            Performed::Skipped(why) => (
                SendState::Skipped,
                None,
                why.clone(),
                None,
                ActionOutcome::Skipped,
            ),
            // A merge that ran out of tries (a refusal, or the queue's bounded retries)
            // cools down instead: tried again after `MAX_BACKOFF`, as GitHub may take it then.
            Performed::Failed {
                class,
                message,
                retry,
            } if merge
                && (!retry
                    || (class == "queue_pending" && queue_pending_attempts >= queue_limit)) =>
            {
                let why = if *retry {
                    let unit = if queue_pending_attempts == 1 {
                        "attempt"
                    } else {
                        "attempts"
                    };
                    format!("after {queue_pending_attempts} queue {unit}: {message}")
                } else {
                    message.clone()
                };
                (
                    SendState::Failed,
                    Some(class.clone()),
                    format!("{GAVE_UP_FOR_NOW}{why}"),
                    Some(now + MAX_BACKOFF),
                    ActionOutcome::Failed,
                )
            }
            Performed::Failed {
                class,
                message,
                retry: true,
            } if class == "queue_pending" && queue_pending_attempts >= queue_limit => (
                SendState::Skipped,
                Some(class.clone()),
                format!("gave up after {queue_pending_attempts} queue attempts: {message}"),
                None,
                ActionOutcome::Failed,
            ),
            Performed::Failed {
                class,
                message,
                retry: true,
            } => (
                SendState::Failed,
                Some(class.clone()),
                message.clone(),
                Some(now + backoff(attempt)),
                ActionOutcome::Failed,
            ),
            // Not worth trying again: finished as skipped, with its class.
            Performed::Failed {
                class,
                message,
                retry: false,
            } => (
                SendState::Skipped,
                Some(class.clone()),
                format!("failed for good: {message}"),
                None,
                ActionOutcome::Failed,
            ),
        };
        // A merge given up for now restarts its queue count after the cool-down.
        let ledger_reason = if state == SendState::Failed
            && queue_pending_attempts > 0
            && !reason.starts_with(GAVE_UP_FOR_NOW)
        {
            reason_with_queue_pending_count(&reason, queue_pending_attempts)
        } else {
            reason.clone()
        };
        let owned = self
            .store
            .finish_engine_send(&EngineSendFinish {
                send_key: &key,
                attempt,
                lease_token,
                state,
                error_class: class.as_deref(),
                reason: &ledger_reason,
                next_attempt_at: next,
                refund,
                now,
            })
            .await?;
        if !owned {
            // A later attempt took the claim over (this one outlived its lease): the ledger
            // row is that attempt's, and so is the outcome to record.
            return write(
                ActionMode::Live,
                ActionOutcome::Pending,
                None,
                format!(
                    "attempt {attempt} lost its claim to a later attempt before it finished \
                     ({reason}); the later attempt records the outcome"
                ),
            )
            .await;
        }
        let reason = match next {
            Some(at) if refund => format!("not yet: {reason}; next look at {}", stamp(at)),
            Some(at) => format!(
                "attempt {attempt} failed: {reason}; next attempt at {}",
                stamp(at)
            ),
            None => reason,
        };
        write(ActionMode::Live, outcome, class, reason).await
    }
}

/// What a given-up send is recorded with.
fn gave_up_reason(send: &EngineSend) -> String {
    format!(
        "gave up after {} attempts: {}",
        send.attempts,
        human_send_reason(&send.reason)
    )
}

fn queue_pending_count(reason: &str) -> i64 {
    reason
        .rsplit_once(QUEUE_PENDING_COUNT_MARKER)
        .and_then(|(_, suffix)| suffix.strip_suffix(']'))
        .and_then(|count| count.parse().ok())
        .unwrap_or(0)
}

fn reason_with_queue_pending_count(reason: &str, count: i64) -> String {
    format!(
        "{}{}{}]",
        human_send_reason(reason),
        QUEUE_PENDING_COUNT_MARKER,
        count
    )
}

fn human_send_reason(reason: &str) -> String {
    reason
        .rsplit_once(QUEUE_PENDING_COUNT_MARKER)
        .filter(|(_, suffix)| {
            suffix
                .strip_suffix(']')
                .is_some_and(|n| n.parse::<i64>().is_ok())
        })
        .map_or_else(|| reason.to_string(), |(message, _)| message.to_string())
}

/// Whether `latest`, the newest recorded row of `send`'s action, already records `send` as
/// given up: then it is not recorded again.
pub fn gave_up_recorded(send: &EngineSend, latest: &EngineAction) -> bool {
    latest.outcome == ActionOutcome::Failed
        && latest.idempotency_key.as_deref() == Some(send.send_key.as_str())
        && latest.reason == gave_up_reason(send)
}

fn recent_identical_skip<'a>(
    actions: &'a [EngineAction],
    d: &PrDecisions<'_>,
    rule: &str,
    reason: &str,
    now: OffsetDateTime,
) -> Option<&'a EngineAction> {
    let latest = actions
        .iter()
        .filter(|row| row.key == *d.key)
        .filter(|row| row.head_sha == d.head_sha)
        .filter(|row| row.rule == rule && row.task_id == d.task_id)
        .max_by_key(|row| (row.first_seen_at, row.id))?;
    (latest.decision == DecisionKind::Skip
        && latest.action_kind.is_none()
        && latest.idempotency_key.is_none()
        && latest.reason == reason
        && latest.mode == ActionMode::Shadow
        && latest.outcome == ActionOutcome::Skipped
        && latest.error_class.is_none()
        && latest.credential.as_deref() == d.credential
        && latest.last_seen_at > now - time::Duration::hours(1))
    .then_some(latest)
}

/// `t` in RFC 3339.
fn stamp(t: OffsetDateTime) -> String {
    t.format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| t.to_string())
}

#[cfg(test)]
mod queue_pending_tests {
    use super::*;

    #[test]
    fn queue_pending_count_is_persisted_without_leaking_into_messages() {
        let message = "GitHub did not add the pull request to its merge queue";
        let persisted = reason_with_queue_pending_count(message, 2);
        assert_eq!(queue_pending_count(&persisted), 2);
        assert_eq!(human_send_reason(&persisted), message);

        let unrelated =
            reason_with_queue_pending_count("PR is not ready", queue_pending_count(&persisted));
        assert_eq!(queue_pending_count(&unrelated), 2);
        assert_eq!(human_send_reason(&unrelated), "PR is not ready");
        assert_eq!(queue_pending_count("ordinary reason"), 0);
    }
}
