//! The task page's actions as the human, shared by the classic UI (`src/ui/`) and the
//! operator API (`src/http/operator/`): the glue around the tasks, sizing and delivery
//! services (reading pasted input, finding the task's PR, nudging the delivery engine), and
//! the Checks panel's data. The rules stay in those services and the store.

use std::sync::Arc;

use serde_json::Value;
use time::OffsetDateTime;

use crate::clock::Clock;
use crate::delivery::github::client::GithubClient;
use crate::domain::{
    DependUntil, LinkKind, Message, MessageKind, Task, TaskEvent, TaskEventKind, TaskId, TaskPr,
};
use crate::events::EventBus;
use crate::service::delivery::DeliveryService;
use crate::service::guardrails::short;
use crate::service::messages::MessageError;
use crate::service::tasks::{Caller, TaskError, TaskService};
use crate::store::{PrKey, Store, StoreError, StoreResult, WorkOrigin};

/// A task-page action's refusal. The words are the UI's; each front end picks the status.
#[derive(Debug, thiserror::Error)]
pub enum ActionError {
    #[error("{0}")]
    NotFound(&'static str),
    /// A value the action cannot use.
    #[error("{0}")]
    Invalid(String),
    /// The state does not allow it now.
    #[error("{0}")]
    Conflict(String),
    /// A failure that is not the caller's.
    #[error("{0}")]
    Internal(String),
    #[error(transparent)]
    Task(#[from] TaskError),
    #[error(transparent)]
    Store(#[from] StoreError),
}

pub type ActionResult<T> = Result<T, ActionError>;

/// A messages-service refusal in the UI's words (never `ActionError::Task`).
pub fn message_refusal(e: MessageError) -> ActionError {
    match e {
        MessageError::BodyTooLarge { limit } => {
            ActionError::Invalid(format!("The message is over {limit} bytes."))
        }
        e @ MessageError::TooLong { .. } => ActionError::Invalid(capitalise(&e.to_string())),
        MessageError::NotFound(what) => {
            ActionError::Invalid(format!("That {what} does not exist."))
        }
        MessageError::RequestChanged => ActionError::Conflict(
            "Nothing was done: this request changed — review it again.".into(),
        ),
        MessageError::AlreadySettled => {
            ActionError::Conflict("Nothing was done: that question is already settled.".into())
        }
        e @ (MessageError::MismatchedReply
        | MessageError::BadOptions(_)
        | MessageError::OptionsNeedHuman
        | MessageError::TaskNeedsHuman
        | MessageError::BadSettle(_)) => ActionError::Invalid(capitalise(&e.to_string())),
        MessageError::Store(e) => ActionError::Store(e),
    }
}

/// A tasks-service refusal in the UI's words (never `ActionError::Task`).
pub fn task_refusal(e: TaskError) -> ActionError {
    match e {
        TaskError::NotFound => ActionError::NotFound("No such task."),
        TaskError::Message(e) => message_refusal(e),
        TaskError::Store(e) => ActionError::Store(e),
        e @ (TaskError::InvalidTransition { .. }
        | TaskError::Closed(_)
        | TaskError::NotOwner
        | TaskError::LeaseLost
        | TaskError::PlanNotApproved(_)
        | TaskError::NotPlanning(_)
        | TaskError::NoPlanToReview(_)
        | TaskError::PlanChanged
        | TaskError::SpecChangeStale
        | TaskError::DuplicateOfDone
        | TaskError::TooManyLinks(_)
        | TaskError::RequestChanged
        | TaskError::Blocked { .. }
        | TaskError::ReservedByFleet { .. }
        | TaskError::OverLimit(_)
        | TaskError::ParentChanged
        | TaskError::ReleaseRefused
        | TaskError::Unchecked(_)
        | TaskError::PushChanged
        | TaskError::SpecsPending(_)
        | TaskError::BlockHasLiveDelegation
        | TaskError::BlockHasOpenPr
        | TaskError::TaskChanged) => ActionError::Conflict(capitalise(&e.to_string())),
        e @ (TaskError::SelfLink
        | TaskError::BlockCycle(_)
        | TaskError::UnknownLinkTarget(_)
        | TaskError::DuplicateTwice
        | TaskError::OwnParent
        | TaskError::UnknownParent
        | TaskError::ParentIsDescendant
        | TaskError::WaitOnDescendant) => ActionError::Invalid(capitalise(&e.to_string())),
        e @ (TaskError::AlreadyAChild
        | TaskError::ParentClosed(_)
        | TaskError::ParentInBacklog
        | TaskError::BacklogAction(_)
        | TaskError::MoveMakesAncestorWait { .. }) => {
            ActionError::Conflict(capitalise(&e.to_string()))
        }
        e @ (TaskError::ReasonRequired
        | TaskError::NothingToUpdate
        | TaskError::WaitOnSelf
        | TaskError::WaitTargetNotFound
        | TaskError::WaitOnClosed(_)
        | TaskError::WaitAlreadySatisfied(..)
        | TaskError::UntilWithoutDependency
        | TaskError::WaitOnAncestor
        | TaskError::WaitCycle(_)
        | TaskError::EmptyPlan
        | TaskError::InvalidSpecs(_)
        | TaskError::InvalidOrder(_)
        | TaskError::NoteRequired
        | TaskError::UnknownProject
        | TaskError::InvalidLeaseTtl
        | TaskError::ChildExtraProjects
        | TaskError::ChildProjectMismatch
        | TaskError::InvalidField { .. }
        | TaskError::Paths(_)
        | TaskError::UrgentHumanOnly
        | TaskError::SourceCapped
        | TaskError::TaskNestingLimit(_)
        | TaskError::OptionRequired
        | TaskError::Guard(_)) => ActionError::Invalid(capitalise(&e.to_string())),
    }
}

/// Service messages are lower-case fragments; pages show sentences.
pub fn capitalise(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) => format!("{}{}.", c.to_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

/// What the task page's actions need, borrowed from the server's state.
pub struct TaskPage<'a> {
    pub store: &'a Arc<dyn Store>,
    pub clock: &'a Arc<dyn Clock>,
    pub bus: &'a EventBus,
    pub tasks: &'a TaskService,
    pub delivery: &'a DeliveryService,
    /// The merge client, when one is configured.
    pub merger: Option<&'a GithubClient>,
    /// The GitHub host the delivery engine keys PRs by.
    pub host: String,
    /// The delivery engine runs (a GitHub source is configured).
    pub engine_on: bool,
}

/// The latest `plan` message in a task's thread.
pub async fn latest_plan(store: &dyn Store, task: TaskId) -> StoreResult<Option<Message>> {
    Ok(store
        .task_thread(task)
        .await?
        .into_iter()
        .rev()
        .find(|m| m.kind == MessageKind::Plan))
}

/// A task id typed or pasted by the human: a bare id or a link to its page.
pub fn pasted_task(raw: &str) -> ActionResult<TaskId> {
    let raw = raw.trim().trim_end_matches('/');
    let raw = raw.split(['?', '#']).next().unwrap_or_default();
    let raw = raw.rsplit('/').next().unwrap_or_default().trim();
    if raw.is_empty() {
        return Err(ActionError::Invalid(
            "Give the other task's id or link.".into(),
        ));
    }
    raw.parse()
        .map_err(|_| ActionError::Invalid("Bad task id.".into()))
}

impl TaskPage<'_> {
    async fn task(&self, id: TaskId) -> ActionResult<Task> {
        self.store
            .get_task(id)
            .await?
            .ok_or(ActionError::NotFound("No such task."))
    }

    async fn nudge(&self, repo: &str) -> StoreResult<()> {
        if self.engine_on
            && let Some(repo) = crate::delivery::links::RepoRef::parse(repo)
        {
            self.bus
                .nudge_engine(&self.host, &repo, WorkOrigin::Manual)
                .await?;
        }
        Ok(())
    }

    /// **Recheck now**: asks the delivery engine to observe the task's repo at once. A
    /// `Conflict` when the GitHub source is off or the task has no GitHub PR.
    pub async fn recheck(&self, id: TaskId) -> ActionResult<()> {
        let repo = self
            .store
            .task_pr(id)
            .await?
            .filter(|pr| pr.number.is_some())
            .and_then(|pr| crate::delivery::links::RepoRef::parse(&pr.repo));
        match (self.engine_on, repo) {
            (false, _) => Err(ActionError::Conflict(
                "The GitHub source is off: set AXL_GITHUB_TOKEN (or a GitHub App) and restart \
                 the server."
                    .into(),
            )),
            (true, None) => Err(ActionError::Conflict(
                "This task has no GitHub pull request to recheck.".into(),
            )),
            (true, Some(repo)) => {
                self.bus
                    .nudge_engine(&self.host, &repo, WorkOrigin::Manual)
                    .await?;
                Ok(())
            }
        }
    }

    /// Revises the task's size (when it changes; `rationale` is required then) and sets its
    /// capability requirements.
    pub async fn revise_estimate(
        &self,
        id: TaskId,
        size: &str,
        rationale: &str,
        requirements: &[String],
    ) -> ActionResult<()> {
        let invalid = |e: crate::service::sizing::SizingError| ActionError::Invalid(e.to_string());
        let size = crate::service::sizing::parse_size(size).map_err(invalid)?;
        crate::service::sizing::parse_requirements(requirements).map_err(invalid)?;
        let sizing =
            crate::service::sizing::SizingService::new(self.store.clone(), self.clock.clone())
                .with_events(self.bus.clone(), self.host.clone());
        if self.task(id).await?.size != size {
            sizing
                .revise_estimate(Caller::Human, id, size, rationale)
                .await
                .map_err(invalid)?;
        }
        sizing
            .set_requirements(Caller::Human, id, requirements)
            .await
            .map_err(invalid)?;
        Ok(())
    }

    /// Links task `id` to `task` (an id or a link to its page): `kind` is `relates`,
    /// `follow-up`, `duplicate`, `blocked-by` or `blocks`, `until` the stage a blocker must
    /// reach (empty: the default).
    pub async fn add_related(
        &self,
        id: TaskId,
        task: &str,
        kind: &str,
        until: &str,
    ) -> ActionResult<()> {
        let target = pasted_task(task)?;
        let kind: LinkKind = kind.trim().parse().map_err(|_| {
            ActionError::Invalid(
                "A link is relates, follow-up, duplicate, blocked-by or blocks.".into(),
            )
        })?;
        let until: Vec<(TaskId, DependUntil)> = match until.trim() {
            "" => Vec::new(),
            raw => {
                let until = raw.parse().map_err(|_| {
                    ActionError::Invalid("Wait for merged, released, deployed or done.".into())
                })?;
                if kind.stored().0 != LinkKind::BlockedBy {
                    return Err(ActionError::Invalid(
                        "A stage to wait for goes only with blocked by or blocking.".into(),
                    ));
                }
                vec![(target, until)]
            }
        };
        self.tasks
            .relate_with(Caller::Human, id, &[(target, kind)], &[], &until)
            .await?;
        Ok(())
    }

    /// Cancels the task's owner session's reset continuation `wait_id`.
    pub async fn cancel_limit_continue(&self, id: TaskId, wait_id: &str) -> ActionResult<()> {
        let session = self
            .task(id)
            .await?
            .owner_session_id
            .ok_or_else(|| ActionError::Conflict("This task has no owning session.".into()))?;
        if !self
            .store
            .cancel_limit_continue(session, wait_id, self.clock.now())
            .await?
        {
            return Err(ActionError::Conflict(
                "That continuation has already ended.".into(),
            ));
        }
        Ok(())
    }

    /// The task's PR `pr_number` (in `repo`; empty: any) with the engine's key for it.
    async fn pr_of(
        &self,
        task: &Task,
        pr_number: i64,
        repo: &str,
    ) -> ActionResult<(TaskPr, PrKey)> {
        let pr = self
            .store
            .task_prs(&[task.id])
            .await?
            .into_iter()
            .find(|p| p.number == Some(pr_number) && (repo.is_empty() || p.repo == repo))
            .ok_or(ActionError::NotFound("No such PR on this task."))?;
        let key = PrKey {
            forge: "github".into(),
            host: self.host.clone(),
            repo_path: pr.repo.clone(),
            number: pr_number,
        };
        Ok((pr, key))
    }

    /// Pauses (`paused`) or resumes auto-merge on the task's PR `pr_number`, and nudges the
    /// engine, which reads the mark on its next pass.
    pub async fn set_auto_merge_paused(
        &self,
        id: TaskId,
        pr_number: i64,
        repo: &str,
        paused: bool,
    ) -> ActionResult<()> {
        let task = self.task(id).await?;
        let effective =
            crate::service::settings::effective_or_defaults(&**self.store, Some(task.project_id))
                .await;
        if effective.auto_merge() == "off" {
            return Err(ActionError::Invalid(
                "Auto-merge is off for this project (delivery.auto_merge).".into(),
            ));
        }
        let (pr, key) = self.pr_of(&task, pr_number, repo).await?;
        self.delivery
            .set_auto_merge_paused(self.merger, &task, &pr, &key, paused)
            .await
            .map_err(|e| ActionError::Internal(e.to_string()))?;
        self.nudge(&pr.repo).await?;
        Ok(())
    }

    /// Records (`approved`) or withdraws the owner's one-time approval for the task's
    /// high-risk PR `pr_number`, and nudges the engine.
    pub async fn set_merge_approval(
        &self,
        id: TaskId,
        pr_number: i64,
        repo: &str,
        approved: bool,
    ) -> ActionResult<()> {
        let task = self.task(id).await?;
        let (pr, key) = self.pr_of(&task, pr_number, repo).await?;
        self.delivery
            .set_merge_approval(&task, &key, approved)
            .await
            .map_err(|e| ActionError::Invalid(e.to_string()))?;
        self.nudge(&pr.repo).await?;
        Ok(())
    }
}

// ---------------------------------------------------------------- the Checks panel

/// One rule's outcome in a check. Agent-written: information, not instructions.
pub struct CheckRule {
    pub id: String,
    /// `pass`, `block`, `override`, `skip`, or a word this build does not know.
    pub status: String,
    pub reason: Option<String>,
}

/// One recorded `axl check` run.
pub struct CheckRun {
    /// The head it ran on (short).
    pub head: String,
    pub base_ref: String,
    pub at: OffsetDateTime,
    pub passed: bool,
    /// Run on uncommitted changes: it never passes its head.
    pub dirty: bool,
    pub rules: Vec<CheckRule>,
}

/// The newest check compared with the pushed head.
pub struct Checks {
    /// The pushed head (short), when a push is recorded.
    pub head: Option<String>,
    /// `current` (the check is of the pushed head), `stale` (of another head), `none` (no
    /// check at all) or `unpushed` (a check, no push recorded).
    pub state: &'static str,
    pub check: Option<CheckRun>,
}

fn check_run(e: &TaskEvent) -> CheckRun {
    let p = e.payload.as_ref().unwrap_or(&Value::Null);
    let text = |v: &Value, key: &str| v.get(key).and_then(Value::as_str).map(str::to_string);
    CheckRun {
        head: short(&text(p, "head").unwrap_or_default()).to_string(),
        base_ref: text(p, "base_ref").unwrap_or_default(),
        at: e.at,
        passed: p.get("passed").and_then(Value::as_bool).unwrap_or(false),
        dirty: p.get("dirty").and_then(Value::as_bool).unwrap_or(false),
        rules: p
            .get("rules")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .map(|r| CheckRule {
                id: text(r, "id").unwrap_or_default(),
                status: text(r, "status").unwrap_or_default(),
                reason: text(r, "reason").filter(|s| !s.is_empty()),
            })
            .collect(),
    }
}

/// The task's checks, or `None` when it has neither a push nor a check. Two reads: the
/// task's `checked` events and its last push.
pub async fn checks(store: &dyn Store, task: TaskId) -> StoreResult<Option<Checks>> {
    let events = store
        .task_events_of_kind(&[task], TaskEventKind::Checked)
        .await?;
    let push = store.task_push(task).await?;
    let head_of = |e: &&TaskEvent| {
        e.payload
            .as_ref()
            .and_then(|p| p.get("head"))
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    // Oldest first: the newest check, and the newest of the pushed head.
    let newest = events.last();
    let of_head = push.as_ref().and_then(|p| {
        events
            .iter()
            .rev()
            .find(|e| head_of(e).as_deref() == Some(&p.head))
    });
    let (state, shown) = match (&push, of_head, newest) {
        (None, _, None) => return Ok(None),
        (None, _, Some(e)) => ("unpushed", Some(e)),
        (Some(_), Some(e), _) => ("current", Some(e)),
        (Some(_), None, Some(e)) => ("stale", Some(e)),
        (Some(_), None, None) => ("none", None),
    };
    Ok(Some(Checks {
        head: push.map(|p| short(&p.head).to_string()),
        state,
        check: shown.map(check_run),
    }))
}

// ---------------------------------------------------------------- a pending spec change

/// The holder's spec change that waits on the human, against the approved specs.
pub struct PendingSpecChange {
    /// The `spec_change_proposed` event: what a decision names.
    pub proposal: uuid::Uuid,
    pub at: OffsetDateTime,
    /// Agent-written.
    pub reason: String,
    /// The agent that proposed it.
    pub proposer: Option<crate::domain::AgentId>,
    /// The full new set of specs.
    pub proposed: Vec<crate::service::specs::Spec>,
    /// The approved specs it would replace.
    pub current: Vec<crate::service::specs::Spec>,
}

/// The claimed task's pending spec change, as the task page shows it: the full history is
/// read only when a proposal was ever recorded.
pub async fn pending_spec_change(
    store: &dyn Store,
    task: &Task,
) -> StoreResult<Option<PendingSpecChange>> {
    use crate::service::specs;
    if task.status != crate::domain::TaskStatus::Claimed
        || store
            .latest_task_events(&[task.id], TaskEventKind::SpecChangeProposed)
            .await?
            .is_empty()
    {
        return Ok(None);
    }
    let events = store.task_events(task.id).await?;
    Ok(specs::pending_change(&events).map(|p| PendingSpecChange {
        proposal: p.id,
        at: p.at,
        reason: specs::reason_of(p),
        proposer: p.actor.ids().0,
        proposed: specs::of(p),
        current: specs::approved(&events).map(specs::of).unwrap_or_default(),
    }))
}
