//! Performing an engine action for real (a rule the engine owns, `owners::Owner::Engine`).
//! The [`Performer`] seam lets the executor be tested without a forge; [`ServicePerformer`]
//! is the real one: agent-facing effects go through `DeliveryService`
//! (`service::delivery::engine_effects`), forge writes through a `GithubClient` holding the
//! write credential, and custom kinds through their registered `ActionHandler`.

use std::sync::Arc;

use async_trait::async_trait;
use time::OffsetDateTime;

use super::decide::findings_note;
use super::decide::{Action, ActionKind};
use super::model::{ForgeKind, ForgeRepo, PrSnapshot};
use super::registry::{ActionHandlers, ActionTarget, HandlerOutcome};
use super::restack::{merged_chain, restack_guidance};
use crate::delivery::github::client::{GhError, GithubClient};
use crate::domain::{Task, TaskPr};
use crate::service::delivery::engine_effects::{
    Effect, Feedback, MainFixed, QueueRemovalNote, StackOp,
};
use crate::service::delivery::stack_order::{
    OrderAsk, OrderClose, OrderLocked, OrderRebase, OrderRetarget,
};
use crate::service::delivery::{DeliveryError, DeliveryService};
use crate::service::tasks::TaskService;
use crate::store::PrKey;

/// What an action is performed on.
pub struct PerformTarget<'a> {
    pub key: &'a PrKey,
    pub head_sha: &'a str,
    pub task: &'a Task,
    pub pr: &'a TaskPr,
    pub snapshot: &'a PrSnapshot,
    /// `review.max_rounds` for the task's project.
    pub review_max_rounds: i64,
    /// On a retry (an earlier attempt's lease ran out, or it failed), the send's first claim
    /// time: an earlier attempt's effect may be there already (a comment GitHub accepted
    /// though its answer was lost).
    pub resumed_from: Option<OffsetDateTime>,
}

/// How performing went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Performed {
    /// Done now (what, in words).
    Sent(String),
    /// Nothing to do: the effect is there already, or there is nothing to act on (why).
    Skipped(String),
    /// Not yet: Axle's own records have not caught up (the PR row is at another head, the
    /// task changed since it was read). Tried again shortly, without counting an attempt.
    Deferred(String),
    /// It failed; `retry` says whether trying again later may help. `class` is a stable word
    /// (`unreachable`, `no_write_credential`, a credential error's own class).
    Failed {
        class: String,
        message: String,
        retry: bool,
    },
}

/// Performs one action.
#[async_trait]
pub trait Performer: Send + Sync {
    async fn perform(&self, action: &Action, target: &PerformTarget<'_>) -> Performed;
}

/// A forge error's stable class word; a credential error keeps its own class.
pub fn gh_class(e: &GhError) -> String {
    match e {
        GhError::NoToken => "no_write_credential".into(),
        GhError::Credentials => "credentials_unavailable".into(),
        GhError::Credential(c) => c.class().into(),
        GhError::Unauthorized => "unauthorized".into(),
        GhError::NotFound => "not_found".into(),
        GhError::RateLimited { .. } => "rate_limited".into(),
        GhError::Secondary => "secondary_limit".into(),
        GhError::Server(_) => "server".into(),
        GhError::Unexpected(_) => "unexpected".into(),
        GhError::Unreachable => "unreachable".into(),
        GhError::Decode => "decode".into(),
        GhError::Graphql => "graphql".into(),
        GhError::MissingPullRequestWrite => "missing_pull_request_write".into(),
        GhError::ReplyPostedResolveFailed => "reply_posted_resolve_failed".into(),
        GhError::Store(_) => "store".into(),
    }
}

/// A lost attempt (`resumed_from`) whose forge comment the snapshot shows: Axle's review
/// request or cap comment on the PR after that attempt's claim. (The review marks guard the
/// same case in the store; this is the forge's own word.)
pub fn posted_since(action: &Action, t: &PerformTarget<'_>) -> Option<String> {
    use crate::service::delivery::review_rounds::{CAP_MARKER, REQUEST_MARKER};
    let since = t.resumed_from?;
    let marker = match action.kind {
        ActionKind::RequestReview { .. } => REQUEST_MARKER,
        ActionKind::NoteReviewCap { .. } => CAP_MARKER,
        _ => return None,
    };
    t.snapshot
        .conversation
        .comments
        .iter()
        .find(|c| c.created_at >= since && c.body.contains(marker))
        .map(|c| {
            format!(
                "an earlier attempt's comment is on the PR (posted {})",
                c.created_at
            )
        })
}

impl ServicePerformer {
    /// An auto-merge (`MergePr`, `MergeStack`) with the write credential; `None` for any
    /// other kind. It waits while Axle's PR row is behind the decision's head.
    async fn auto_merge(&self, action: &Action, t: &PerformTarget<'_>) -> Option<Performed> {
        use crate::service::delivery::auto_merge::{AutoMergeRequest, MergeEffect};
        let single;
        if let ActionKind::RecordAutoMerge {
            up_to,
            heads,
            evidence,
            stack,
            task,
            requested_at,
            owner,
        } = &action.kind
        {
            let Some(client) = &self.write else {
                return Some(Self::no_write());
            };
            // The task the merge was decided for (a stack's bottom), else this PR's.
            let origin: Option<crate::domain::TaskId> =
                task.as_deref().and_then(|t| t.parse().ok());
            let origin_task = match origin.filter(|o| *o != t.task.id) {
                Some(o) => match self.delivery.store().get_task(o).await {
                    Ok(found) => found,
                    Err(e) => {
                        return Some(Performed::Failed {
                            class: "store".into(),
                            message: e.to_string(),
                            retry: true,
                        });
                    }
                },
                None => None,
            };
            let req = AutoMergeRequest {
                key: t.key,
                up_to: *up_to,
                heads,
                evidence,
                stack: *stack,
                // What this request's audit wrote is at or after the request (a mark that
                // says when): an earlier request's at the same heads is not this one's.
                since: requested_at.or(t.resumed_from),
                origin: origin.or(Some(t.task.id)),
                owner: *owner,
                owner_intent: None,
            };
            return Some(
                match self
                    .delivery
                    .engine_auto_merge_audit(
                        client,
                        origin_task.as_ref().unwrap_or(t.task),
                        t.pr,
                        t.snapshot,
                        &req,
                    )
                    .await
                {
                    Ok(Ok(what)) => Performed::Sent(what),
                    // A paused PR still queued (its dequeue failed): tried again while the
                    // rule still owes the audit (the PR is queued at the requested head).
                    Ok(Err(why)) => Performed::Failed {
                        class: "dequeue_failed".into(),
                        message: why,
                        retry: true,
                    },
                    Err(e) => Performed::Failed {
                        class: "store".into(),
                        message: e.to_string(),
                        retry: true,
                    },
                },
            );
        }
        let (up_to, heads, evidence, stack, owner) = match &action.kind {
            ActionKind::MergePr {
                head,
                evidence,
                owner,
            } => {
                let number = t.pr.number.unwrap_or(t.key.number);
                single = [(number, head.clone())];
                (number, &single[..], evidence, false, *owner)
            }
            ActionKind::MergeStack {
                up_to,
                heads,
                evidence,
                owner,
            } => (*up_to, &heads[..], evidence, true, *owner),
            _ => return None,
        };
        let row_at_head =
            t.pr.head_sha
                .as_deref()
                .is_some_and(|h| h.eq_ignore_ascii_case(t.head_sha));
        if !row_at_head {
            return Some(Performed::Deferred(
                "Axle's PR row is not at this head yet".into(),
            ));
        }
        let Some(client) = &self.write else {
            return Some(Self::no_write());
        };
        let req = AutoMergeRequest {
            key: t.key,
            up_to,
            heads,
            evidence,
            stack,
            since: t.resumed_from,
            origin: Some(t.task.id),
            owner,
            // The decision's key ends with the request it was decided for.
            owner_intent: action
                .idempotency_key
                .rsplit_once(":owner:")
                .map(|(_, intent)| intent),
        };
        Some(
            match self
                .delivery
                .engine_auto_merge(client, t.task, t.pr, &req)
                .await
            {
                MergeEffect::Done(what) => Performed::Sent(what),
                MergeEffect::Already(why) => Performed::Skipped(why),
                MergeEffect::Deferred(why) => Performed::Deferred(why),
                MergeEffect::Failed {
                    class,
                    message,
                    retry,
                } => Performed::Failed {
                    class,
                    message,
                    retry,
                },
            },
        )
    }
}

/// The real performer.
pub struct ServicePerformer {
    delivery: Arc<DeliveryService>,
    /// The client holding the write credential; `None`: no write credential anywhere.
    write: Option<Arc<GithubClient>>,
    handlers: Arc<ActionHandlers>,
    /// Creates and closes `stack_order`'s ordering tasks; `None`: those actions fail (and
    /// are retried) until one is given (`with_tasks`).
    tasks: Option<Arc<TaskService>>,
}

impl ServicePerformer {
    pub fn new(
        delivery: Arc<DeliveryService>,
        write: Option<Arc<GithubClient>>,
        handlers: Arc<ActionHandlers>,
    ) -> Self {
        Self {
            delivery,
            write,
            handlers,
            tasks: None,
        }
    }

    /// Uses `tasks` for `stack_order`'s ordering tasks.
    pub fn with_tasks(mut self, tasks: Arc<TaskService>) -> Self {
        self.tasks = Some(tasks);
        self
    }

    /// The task service, or the failure an ordering-task action records without one.
    fn tasks(&self) -> Result<&TaskService, Effect> {
        self.tasks.as_deref().ok_or_else(|| Effect::Failed {
            class: "no_task_service".into(),
            message: "the engine has no task service for ordering tasks".into(),
            retry: true,
        })
    }

    fn no_write() -> Performed {
        Performed::Failed {
            class: "no_write_credential".into(),
            message: "no write credential covers this repository".into(),
            retry: true,
        }
    }

    /// The restack guidance for a PR whose merged parent `parent`'s chain landed on `base`,
    /// from the repository's stored snapshots (the merge method of each merged parent).
    async fn guidance(
        &self,
        t: &PerformTarget<'_>,
        parent: i64,
        base: &str,
    ) -> Result<String, DeliveryError> {
        let all: Vec<PrSnapshot> = self
            .delivery
            .store()
            .repo_pr_snapshots(&t.key.forge, &t.key.host, &t.key.repo_path)
            .await?
            .iter()
            .filter_map(|s| PrSnapshot::from_stored(s).ok())
            .collect();
        Ok(match all.iter().find(|s| s.change.number == parent) {
            Some(p) => restack_guidance(
                &merged_chain(&all, p),
                base,
                &t.pr.url,
                t.pr.head_ref.as_deref(),
            ),
            None => restack_guidance(&[], base, &t.pr.url, t.pr.head_ref.as_deref()),
        })
    }

    async fn effect(
        &self,
        action: &Action,
        t: &PerformTarget<'_>,
    ) -> Result<Option<Effect>, DeliveryError> {
        let d = &self.delivery;
        let (task, pr, head, since) = (t.task, t.pr, t.head_sha, t.resumed_from);
        // An effect about the head waits until Axle's PR row is at it: the note and the marks
        // then name the head the task row shows.
        let row_behind = !pr
            .head_sha
            .as_deref()
            .is_some_and(|h| h.eq_ignore_ascii_case(head));
        let head_bound = matches!(
            action.kind,
            ActionKind::NoteCiFailing { .. }
                | ActionKind::NoteBlockedClean
                | ActionKind::NoteFindings { .. }
                | ActionKind::NoteConflict { .. }
                | ActionKind::RequestReview { .. }
                | ActionKind::NoteReviewWanted { .. }
                | ActionKind::NoteReviewCap { .. }
                | ActionKind::ReopenTask { .. }
                | ActionKind::NoteDequeued { .. }
                | ActionKind::StopCiMainRed { .. }
                | ActionKind::NoteMainFixed { .. }
                | ActionKind::NoteAutoMergeBlocked { .. }
                | ActionKind::DequeueBlocked { .. }
                | ActionKind::DequeuePaused { .. }
        );
        if row_behind && head_bound {
            return Ok(Some(Effect::Moved(
                "Axle's PR row is not at this head yet".into(),
            )));
        }
        Ok(Some(match &action.kind {
            ActionKind::NoteCiFailing { failing } => {
                let effect = d.engine_ci_note(task, pr, failing, since).await?;
                d.engine_stop_main_red(
                    t.key,
                    head,
                    crate::delivery::engine::decide::main_red::FAILURE_DIVERGED,
                )
                .await?;
                effect
            }
            ActionKind::NoteBlockedClean => d.engine_blocked_clean_note(task, pr, since).await?,
            ActionKind::NoteFindings { .. } => {
                // The engine's marks prove which review requests it posted, which tells a
                // re-raised thread (`PrSnapshot::re_raised`); read only when one may be.
                let marks = if t.snapshot.may_re_raise() {
                    d.store().engine_marks(t.key).await?
                } else {
                    Vec::new()
                };
                let items: Vec<Feedback> = findings_note::items_with(t.snapshot, &marks)
                    .into_iter()
                    .map(|i| Feedback {
                        who: i.who,
                        place: i.place,
                        body: i.body,
                        re_raised: i.re_raised,
                    })
                    .collect();
                d.engine_findings_note(task, pr, &items, since).await?
            }
            ActionKind::RequestReview { round, counted, .. } => {
                let Some(client) = &self.write else {
                    return Ok(None);
                };
                // A key scoped `:after:<ts>` is the replacement for a lapsed request.
                let again = action.idempotency_key.contains(":after:");
                let settled = crate::delivery::engine::model::settled_threads(t.snapshot);
                d.engine_request_review(
                    client,
                    t.key,
                    &settled,
                    task,
                    pr,
                    head,
                    crate::service::delivery::review_rounds::RoundAsk {
                        round: *round,
                        counted: *counted,
                    },
                    again,
                )
                .await?
            }
            ActionKind::NoteReviewWanted {
                round,
                counted,
                ignored_at,
            } => {
                d.engine_review_wanted(
                    task,
                    pr,
                    head,
                    crate::service::delivery::review_rounds::RoundAsk {
                        round: *round,
                        counted: *counted,
                    },
                    t.review_max_rounds,
                    *ignored_at,
                )
                .await?
            }
            ActionKind::NoteReviewCap {
                rounds,
                max,
                reviews,
            } => {
                let Some(client) = &self.write else {
                    return Ok(None);
                };
                d.engine_review_cap(client, task, pr, *rounds, *max, *reviews)
                    .await?
            }
            ActionKind::RetargetPr { parent, base } => {
                let Some(client) = &self.write else {
                    return Ok(None);
                };
                let guidance = self.guidance(t, *parent, base).await?;
                d.engine_retarget(Some(client), task, pr, *parent, base, &guidance)
                    .await?
            }
            ActionKind::NoteRetargetCommand { parent, base } => {
                let guidance = self.guidance(t, *parent, base).await?;
                d.engine_retarget(None, task, pr, *parent, base, &guidance)
                    .await?
            }
            ActionKind::NoteConflict { base, parent } => {
                d.engine_conflict_note(task, pr, head, base, *parent, since)
                    .await?
            }
            ActionKind::CompleteClean { prs, heads, repos } => {
                let decided: Vec<(&str, i64, &str)> = repos
                    .iter()
                    .map(String::as_str)
                    .zip(prs.iter().copied())
                    .zip(heads.iter().map(String::as_str))
                    .map(|((r, n), h)| (r, n, h))
                    .collect();
                d.engine_complete_clean(task, &decided, Some(t.snapshot))
                    .await?
            }
            ActionKind::CompleteMerged { number, merge_sha } => {
                d.engine_complete_merged(task, pr, *number, merge_sha.as_deref(), Some(t.snapshot))
                    .await?
            }
            ActionKind::ReopenTask(found) => d.engine_reopen(task, pr, head, found).await?,
            ActionKind::AdvanceMerged { sha } => {
                d.engine_advance_merged(task, pr, sha.as_deref()).await?
            }
            ActionKind::AdvanceReleased { .. } => {
                // Every release the observer found to contain the merge, oldest first: the
                // first moves the task, later ones record it in their versions.
                let releases: Vec<_> = t
                    .snapshot
                    .delivery
                    .as_ref()
                    .and_then(|v| v.releases.as_ref())
                    .into_iter()
                    .flatten()
                    .filter(|r| r.contains == Some(true))
                    .map(|r| {
                        let url = release_url(&t.snapshot.repo, &r.tag);
                        (r.id.clone(), r.tag.clone(), url)
                    })
                    .collect();
                d.engine_release(task, &releases).await?
            }
            ActionKind::AdvanceDeployed {
                environment,
                deployment,
            } => {
                let Some(sha) = t
                    .snapshot
                    .delivery
                    .as_ref()
                    .and_then(|v| v.deployments.as_ref())
                    .into_iter()
                    .flatten()
                    .find(|x| &x.id == deployment)
                    .map(|x| x.sha.clone())
                else {
                    return Ok(Some(Effect::Already(format!(
                        "deployment {deployment} is no longer in the snapshot"
                    ))));
                };
                d.engine_deploy(task, deployment, environment, &sha).await?
            }
            ActionKind::NoteDequeued {
                reason,
                at,
                failed_lower_pr,
                failed_jobs,
                failed_test,
                run_url,
            } => {
                let note = QueueRemovalNote {
                    reason: reason.as_deref(),
                    at: *at,
                    failed_lower_pr: *failed_lower_pr,
                    failed_jobs,
                    failed_test: failed_test.as_deref(),
                    run_url: run_url.as_deref(),
                    since,
                };
                let effect = d.engine_dequeue_note(task, pr, head, note).await?;
                // The PR comment follows a note posted now: an attempt that finds the note
                // already there may have posted the comment too, so it posts none. A failed
                // comment keeps the note (fail-soft) and is named in the activity.
                match (effect, &self.write) {
                    (Effect::Done(what), Some(client)) => Effect::Done(
                        match d.engine_dequeue_comment(client, pr, head, &note).await {
                            Ok(()) => format!("{what}; commented on the PR"),
                            Err(e) => {
                                format!("{what}; the PR comment failed ({})", gh_class(&e))
                            }
                        },
                    ),
                    (effect, _) => effect,
                }
            }
            ActionKind::HoldCiMainRed {
                branch,
                main_sha,
                failing,
            } => {
                d.engine_hold_main_red(t.key, head, branch, main_sha, failing)
                    .await?
            }
            ActionKind::StopCiMainRed { stop_reason } => {
                d.engine_stop_main_red(t.key, head, stop_reason).await?
            }
            ActionKind::NoteMainFixed {
                branch,
                main_sha,
                failing,
                base,
                parent,
            } => {
                let fixed = MainFixed {
                    branch,
                    main_sha,
                    failing,
                    base,
                    parent: *parent,
                };
                let effect = d
                    .engine_main_fixed_note(task, pr, head, &fixed, since)
                    .await?;
                d.engine_stop_main_red(
                    t.key,
                    head,
                    crate::delivery::engine::decide::main_red::MAIN_FIXED,
                )
                .await?;
                effect
            }
            ActionKind::CreateStack { prs } => {
                let Some(client) = &self.write else {
                    return Ok(None);
                };
                d.engine_stack(client, task, pr, StackOp::Create { prs })
                    .await?
            }
            ActionKind::AddToStack { stack, parent, prs } => {
                let Some(client) = &self.write else {
                    return Ok(None);
                };
                let op = StackOp::Add {
                    stack: *stack,
                    parent: *parent,
                    prs,
                };
                d.engine_stack(client, task, pr, op).await?
            }
            ActionKind::Unstack { stack, members } => {
                let Some(client) = &self.write else {
                    return Ok(None);
                };
                let op = StackOp::Unstack {
                    stack: *stack,
                    members,
                };
                d.engine_stack(client, task, pr, op).await?
            }
            ActionKind::NoteStackCommand { command } => {
                d.engine_stack_command(task, pr, command, since).await?
            }
            ActionKind::AskStackOrder {
                parent,
                prs,
                branch,
                parent_task,
                coordinator,
                recommended,
                choices,
                decided,
                body,
            } => {
                let tasks = match self.tasks() {
                    Ok(t) => t,
                    Err(e) => return Ok(Some(e)),
                };
                let ask = OrderAsk {
                    parent: *parent,
                    prs,
                    branch,
                    parent_task: *parent_task,
                    coordinator: *coordinator,
                    recommended: *recommended,
                    choices,
                    decided: *decided,
                    body,
                };
                // Boxed: the task writes in this arm overflowed the debug build's stack.
                Box::pin(d.engine_stack_order_ask(tasks, t.key, ask)).await?
            }
            ActionKind::WakeStackOrder {
                lower,
                lower_branch,
                parent_branch,
                upper_branch,
                order_task,
                fallback,
            } => {
                let r = OrderRebase {
                    lower: *lower,
                    lower_branch,
                    parent_branch,
                    upper_branch,
                    order_task: *order_task,
                    fallback: *fallback,
                };
                d.engine_stack_order_wake(task, pr, r, since).await?
            }
            ActionKind::RetargetStackOrder {
                lower,
                base,
                order_task,
                fallback,
            } => {
                let Some(client) = &self.write else {
                    return Ok(None);
                };
                let r = OrderRetarget {
                    lower: *lower,
                    base,
                    order_task: *order_task,
                    fallback: *fallback,
                };
                d.engine_stack_order_retarget(Some(client), task, pr, r)
                    .await?
            }
            ActionKind::NoteStackOrderRetarget {
                lower,
                base,
                order_task,
                fallback,
            } => {
                let r = OrderRetarget {
                    lower: *lower,
                    base,
                    order_task: *order_task,
                    fallback: *fallback,
                };
                d.engine_stack_order_retarget(None, task, pr, r).await?
            }
            ActionKind::NoteStackOrderLocked {
                order_task,
                chosen,
                lower,
                lower_branch,
                parent_branch,
                moved,
                coordinator,
            } => {
                let l = OrderLocked {
                    order_task: *order_task,
                    chosen: *chosen,
                    lower: *lower,
                    lower_branch,
                    parent_branch,
                    moved,
                    coordinator: *coordinator,
                };
                d.engine_stack_order_locked(l, since).await?
            }
            ActionKind::EscalateStackOrder {
                order_task,
                parent,
                prs,
                choices,
            } => {
                d.engine_stack_order_escalate(t.key, *order_task, *parent, prs, choices)
                    .await?
            }
            ActionKind::CloseStackOrder {
                order_task,
                parent,
                prs,
                done,
            } => {
                let tasks = match self.tasks() {
                    Ok(t) => t,
                    Err(e) => return Ok(Some(e)),
                };
                let close = OrderClose {
                    order_task: *order_task,
                    parent: *parent,
                    prs,
                    done: *done,
                };
                d.engine_stack_order_close(tasks, t.key, close).await?
            }
            ActionKind::NoteAutoMergeBlocked { reason } => {
                d.engine_auto_merge_blocked(task, pr, reason, since).await?
            }
            ActionKind::DequeueBlocked {
                head: decided,
                threads: blocking_threads,
            } => {
                let Some(client) = &self.write else {
                    return Ok(None);
                };
                d.engine_auto_merge_dequeue(
                    client,
                    t.key,
                    task,
                    pr,
                    decided,
                    blocking_threads,
                    since,
                )
                .await?
            }
            ActionKind::DequeuePaused {
                head: decided,
                enqueued_at,
            } => {
                let Some(client) = &self.write else {
                    return Ok(None);
                };
                d.engine_auto_merge_pause_dequeue(
                    client,
                    t.key,
                    task,
                    pr,
                    (decided, *enqueued_at),
                    since,
                )
                .await?
            }
            ActionKind::MergePr { .. }
            | ActionKind::MergeStack { .. }
            | ActionKind::RecordAutoMerge { .. } => {
                unreachable!("merges go through `auto_merge`")
            }
            ActionKind::Custom { .. } => unreachable!("custom kinds go to their handler"),
        }))
    }
}

#[async_trait]
impl Performer for ServicePerformer {
    async fn perform(&self, action: &Action, t: &PerformTarget<'_>) -> Performed {
        if let Some(why) = posted_since(action, t) {
            return Performed::Skipped(why);
        }
        if let ActionKind::Custom { kind, .. } = &action.kind {
            let Some(h) = self.handlers.get(kind) else {
                return Performed::Skipped(format!("no handler for action kind `{kind}`"));
            };
            let target = ActionTarget {
                key: t.key,
                head_sha: t.head_sha,
                task_id: Some(t.task.id.as_uuid()),
            };
            return match h.execute(action, &target).await {
                HandlerOutcome::Done => Performed::Sent(format!("`{kind}` handled")),
                HandlerOutcome::Skipped { reason } => Performed::Skipped(reason),
                HandlerOutcome::Failed { class, message } => Performed::Failed {
                    class,
                    message,
                    retry: true,
                },
            };
        }
        if let Some(done) = self.auto_merge(action, t).await {
            return done;
        }
        match self.effect(action, t).await {
            Ok(None) => Self::no_write(),
            Ok(Some(Effect::Done(what))) => Performed::Sent(what),
            Ok(Some(Effect::Already(why))) => Performed::Skipped(why),
            Ok(Some(Effect::Moved(why))) => Performed::Deferred(why),
            Ok(Some(Effect::Failed {
                class,
                message,
                retry,
            })) => Performed::Failed {
                class,
                message,
                retry,
            },
            Ok(Some(Effect::Forge(e))) => Performed::Failed {
                class: gh_class(&e),
                retry: !matches!(e, GhError::NotFound),
                message: e.to_string(),
            },
            Err(e) => Performed::Failed {
                class: "store".into(),
                message: e.to_string(),
                retry: true,
            },
        }
    }
}

/// The web page of release `tag` in `repo` (`https://<host>/<owner>/<name>/releases/tag/<tag>`,
/// the tag percent-encoded); `None` off GitHub or when it does not parse.
pub fn release_url(repo: &ForgeRepo, tag: &str) -> Option<String> {
    if repo.forge != ForgeKind::Github {
        return None;
    }
    let mut u = url::Url::parse(&format!("https://{}/", repo.host)).ok()?;
    u.path_segments_mut()
        .ok()?
        .extend(repo.path.split('/'))
        .extend(["releases", "tag", tag]);
    Some(u.into())
}
