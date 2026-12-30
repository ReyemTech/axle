//! Tasks: creation, atomic claims, renewable leases and the status lifecycle (spec §8).
//!
//! Every guarded write is a single store call; this layer decides *what* to write and
//! explains a guard miss by re-reading the task.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use time::Duration;
use uuid::Uuid;

mod bulk;
mod order;
mod plan_auto;
pub use bulk::{
    BULK_MAX, BulkAction, BulkApplied, BulkInputError, BulkItem, BulkOutcome, SkipReason, bulk_ids,
};
pub use order::{REPRIORITIZE_MIN, REPRIORITIZE_TITLE, Reprioritized};
pub use plan_auto::{
    PlanAutoState, PlanAutoStop, PlanAutoView, plan_auto_views, plan_auto_views_of,
    utc_minute as plan_auto_utc,
};

use crate::clock::Clock;
use crate::config::ServerConfig;
use crate::delivery::links::{PrUrl, parse_pr_url};
use crate::domain::{
    Actor, Address, AgentId, DeliveryStage, DependUntil, Eligibility, Importance, LinkKind,
    Message, MessageId, MessageKind, PlanState, PrLinkedBy, PrState, Priority, ProjectId,
    ReleaseSource, RequestState, SessionId, Task, TaskEvent, TaskEventKind, TaskId, TaskLink,
    TaskPr, TaskStageRow, TaskStatus, TokenId, WaitingOn, WakeTrigger, Workspace, short_id,
};
use crate::events::{Event, EventBus};
use crate::service::announce::Notifier;
use crate::service::capacity;
use crate::service::identity::{IdentityError, NAME_MAX, Resolved, check_label};
use crate::service::messages::{MessageError, SUBJECT_MAX, check_body, check_subject};
use crate::service::throttle::SessionThrottle;
use crate::service::wake::guards::{
    self, DEDUPE_WINDOW, GuardError, Lineage, PENDING_PER_PROJECT, REQUESTS_PER_HOUR,
};
use crate::service::wake::{HELD, RouteOutcome, WakeService, held_origin};
use crate::store::{
    AddProjectsRequest, BacklogDispatchAssignment, BlockWrite, ClaimRequest, Claimant,
    CompleteRequest, Cover, EditRequest, ExternalRefDraft, InsertParentRequest, LeaseUpdate,
    LinkOutcome, LinkPrRequest, LinkedTransition, MoveRequest, Moved, NewTaskPr, Overlap,
    ParentInserted, PathError, PathsDeclaration, PathsDeclared, PriorityOutcome, PriorityRequest,
    PushWrite, RelateRequest, Related, RequestAdmission, RequestInsert, ReservationSource,
    StartRequest, Store, StoreError, SubtreeDoneRequest, TaskFilter, TaskInsert, TransitionRequest,
    Transitioned, UnblockRule, WorkspaceWrite, claim_event, normalize_paths, overlaps_except,
    overlaps_with, paths_of, pr_file_globs, source_paths, stackable_branch,
};

/// A task's live reservations (see `TaskService::reservations`).
#[derive(Debug, Clone, PartialEq)]
pub struct TaskReservations {
    /// Declared by its holder.
    pub declared: Vec<String>,
    /// The files its open PR changes, as globs.
    pub pr_paths: Vec<String>,
    /// That PR's number (with `pr_paths`).
    pub pr: Option<i64>,
    pub overlaps: Vec<Overlap>,
}

/// What the git guard's check found (see `TaskService::check_files`).
#[derive(Debug, Clone, PartialEq)]
pub struct FilesCheck {
    /// The files looked at (as literal globs), at most `MAX_CHECK_FILES`.
    pub checked: usize,
    /// Files left out: names no glob can hold, and any past `MAX_CHECK_FILES`.
    pub skipped: usize,
    pub overlaps: Vec<Overlap>,
}

/// The report from a machine-authenticated `/v1/checks` request with no session.
pub struct ProjectCheck<'a> {
    pub project: ProjectId,
    pub branch: &'a str,
    pub host: &'a str,
    pub token_label: &'a str,
    pub report: &'a crate::check::Report,
    pub specs: &'a [crate::service::specs::Reported],
    pub dirty: bool,
    pub review: Option<&'a serde_json::Value>,
}

/// The most links one task may have (both directions count); the store enforces it.
pub const MAX_LINKS: u32 = crate::store::MAX_LINKS;

/// Most characters in a workspace path and in a branch name.
pub const WORKSPACE_PATH_MAX: usize = 1024;
pub const WORKSPACE_BRANCH_MAX: usize = 255;
/// The punctuation a workspace branch may hold besides letters and digits.
const BRANCH_PUNCTUATION: &str = "/._-+@#=,%";

/// Where a task's work lives, as a session reports it or `task_update` sets it: an absolute
/// path (the repo checkout or worktree root) and, in a git checkout, the branch. The host is
/// always the reporting agent's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceInput {
    pub path: String,
    pub branch: Option<String>,
}

impl WorkspaceInput {
    /// Checks and trims a reported workspace: the path absolute, at most
    /// `WORKSPACE_PATH_MAX` characters, with no control or invisible formatting characters;
    /// the branch (blank is none) at most `WORKSPACE_BRANCH_MAX` characters of letters,
    /// digits and `BRANCH_PUNCTUATION`, shaped like a git branch name (no leading `-`, `/`
    /// or `.`, no trailing `/` or `.`, no `..` or `//`).
    pub fn new(path: &str, branch: Option<&str>) -> Result<Self, TaskError> {
        let bad = |field, reason| Err(TaskError::InvalidField { field, reason });
        let path = path.trim();
        if !path.starts_with('/') {
            return bad("workspace path", "must be an absolute path");
        }
        if path.chars().count() > WORKSPACE_PATH_MAX {
            return bad("workspace path", "is longer than 1024 characters");
        }
        if path
            .chars()
            .any(|c| c.is_control() || crate::mcp::invisible(c))
        {
            return bad("workspace path", "contains a control character");
        }
        let branch = branch.map(str::trim).filter(|b| !b.is_empty());
        if let Some(b) = branch {
            if b.chars().count() > WORKSPACE_BRANCH_MAX {
                return bad("workspace branch", "is longer than 255 characters");
            }
            if !b
                .chars()
                .all(|c| c.is_alphanumeric() || BRANCH_PUNCTUATION.contains(c))
            {
                return bad(
                    "workspace branch",
                    "may only hold letters, digits and / . _ - + @ # = , %",
                );
            }
            if b.starts_with(['-', '/', '.'])
                || b.ends_with(['/', '.'])
                || b.contains("..")
                || b.contains("//")
            {
                return bad("workspace branch", "is not a git branch name");
            }
        }
        Ok(Self {
            path: path.to_string(),
            branch: branch.map(str::to_string),
        })
    }
}

/// What resuming did to one held task's lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeLease {
    /// The lease runs until this time.
    Renewed(time::OffsetDateTime),
    /// The plan waits on the human; no lease runs.
    Waiting,
    /// `blocked` or `review`: these hold no lease.
    NotLeased,
    /// The lease had expired and could not be renewed.
    Expired,
}

impl ResumeLease {
    pub fn as_str(self) -> &'static str {
        match self {
            ResumeLease::Renewed(_) => "renewed",
            ResumeLease::Waiting => "waiting",
            ResumeLease::NotLeased => "none",
            ResumeLease::Expired => "expired",
        }
    }
}

/// Most characters in a block's "what unblocks it" and in an external `waiting_on`.
pub const UNBLOCK_MAX: usize = 500;
/// Most links followed when checking a wait (ancestors, or tasks waiting on tasks).
const MAX_CHAIN: usize = 1000;

/// What `TaskService::block_with` writes. On a task already blocked, each `None` keeps the
/// current value.
#[derive(Debug, Clone, Default)]
pub struct BlockInput {
    /// Why the task is blocked (required to block; optional on an update).
    pub reason: Option<String>,
    pub waiting_on: Option<WaitingOn>,
    /// What would unblock it (at most `UNBLOCK_MAX` characters).
    pub unblock: Option<String>,
    /// A question for the human when waiting on them.
    pub ask: Option<String>,
    /// Optional choices for the question.
    pub options: Option<Vec<String>>,
    /// With `waiting_on: Task`: the stage the awaited task must reach. `None` resolves the
    /// default (see `TaskService::default_until`); refused with any other `waiting_on`.
    pub until: Option<DependUntil>,
}

/// Who is calling a task operation that agents and the human may both perform.
#[derive(Debug, Clone, Copy)]
pub enum Caller<'a> {
    Agent(&'a Resolved),
    Human,
}

impl Caller<'_> {
    fn actor(&self) -> Actor {
        match self {
            Caller::Agent(r) => actor_of(r),
            Caller::Human => Actor::Human,
        }
    }

    fn token(&self) -> Option<TokenId> {
        match self {
            Caller::Agent(r) => Some(r.session.token_id),
            Caller::Human => None,
        }
    }
}

fn check_declaration_open(task: &Task, has_merged_pr: bool) -> Result<(), TaskError> {
    if task.status == TaskStatus::Delivering
        || task.delivery_stage >= Some(crate::domain::DeliveryStage::Merged)
        || has_merged_pr
    {
        return Err(TaskError::InvalidField {
            field: "expected_prs",
            reason: "the task has already completed, reached Merged, or has a merged PR",
        });
    }
    Ok(())
}

pub fn check_expected_prs(total: Option<i64>) -> Result<(), TaskError> {
    if total.is_some_and(|n| n < 1) {
        return Err(TaskError::InvalidField {
            field: "expected_prs",
            reason: "expected a positive integer",
        });
    }
    Ok(())
}

#[derive(Debug, Clone, Default)]
pub struct NewTask {
    pub project_id: ProjectId,
    pub parent_id: Option<TaskId>,
    pub title: String,
    pub body: String,
    /// Additional participating projects (parent tasks spanning repos).
    pub extra_projects: Vec<ProjectId>,
    pub eligibility: Eligibility,
    /// Lease length for this task (whole seconds, at least 1 s); `None` uses the server TTL.
    pub lease_ttl: Option<Duration>,
    /// The plan gate: claiming moves it to `planning`, and the human approves a plan before
    /// the work starts. `None` takes the project's `work.require_plan_default`.
    pub requires_plan: Option<bool>,
    pub expected_prs: Option<i64>,
    /// The human's **Start now**: the task is sanctioned and routed at once. Only the UI's
    /// New task form sets it; an agent's create ignores it.
    pub start_now: bool,
    /// How soon it should be worked on; `None` is `normal`. A subtask does not inherit its
    /// parent's. Only the human may ask for `urgent`.
    pub priority: Option<Priority>,
    /// Tasks this one is blocked by: a `blocked-by` link to each is written with the task, so
    /// it is never claimable before they are satisfied (done, cancelled, or at the link's
    /// `until` stage). Validated like `related`: existing tasks, at most `MAX_LINKS`; a
    /// repeated id counts once.
    pub blocked_by: Vec<TaskId>,
    /// The stage every `blocked_by` link waits for. `None` resolves each link's default
    /// (`TaskService::default_until`), stored resolved.
    pub blocked_until: Option<DependUntil>,
    /// Size, rationale and explicit requirements; validated by `sizing::NewEstimate::check`.
    /// The default is a legacy create: size `M`, no requirements.
    pub estimate: crate::service::sizing::NewEstimate,
    /// Park it in the backlog: written `backlog`, never announced, routed, claimed or
    /// offered until the human presses Start. A task under a backlog parent is created there
    /// whatever this says.
    pub backlog: bool,
    /// The names of the project docs it comes from (`check_docs`).
    pub docs: Vec<String>,
}

/// The most doc names a task links.
pub const MAX_DOCS: usize = 8;

/// The longest doc name, as for a finding's path.
const DOC_NAME_MAX: usize = 300;

/// `docs` as stored: each name trimmed, `\` as `/`, without a leading `./` or `/`, one word
/// of at most 300 characters; at most `MAX_DOCS`; a repeated name counts once.
pub fn check_docs(docs: &[String]) -> Result<Vec<String>, TaskError> {
    let bad = |reason| {
        Err(TaskError::InvalidField {
            field: "docs",
            reason,
        })
    };
    let mut out: Vec<String> = Vec::with_capacity(docs.len());
    for d in docs {
        let name = crate::store::normalise_path(d);
        if name.is_empty() {
            return bad("a doc name is empty");
        }
        if name.chars().count() > DOC_NAME_MAX {
            return bad("a doc name is at most 300 characters");
        }
        if name
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || crate::mcp::invisible(c))
        {
            return bad("a doc name is one word, without spaces");
        }
        if !out.contains(&name) {
            out.push(name);
        }
    }
    if out.len() > MAX_DOCS {
        return bad("at most 8 doc names");
    }
    Ok(out)
}

/// A work request: a task another agent asks for in `project_id` (see `TaskService::request`).
#[derive(Debug, Clone)]
pub struct NewRequest {
    pub project_id: ProjectId,
    pub title: String,
    pub body: String,
    pub eligibility: Eligibility,
    /// The importance of the request's first thread message.
    pub importance: Importance,
    pub parent_id: Option<TaskId>,
    /// The requested task's priority (an agent may not ask for `urgent`). An identical
    /// request inside the dedupe window returns the existing one unchanged.
    pub priority: Priority,
}

/// A work request and where it stands.
#[derive(Debug, Clone, PartialEq)]
pub struct RequestOutcome {
    pub task: Task,
    pub state: RequestState,
    /// The request repeated one filed within the dedupe window, which `task` is.
    pub folded: bool,
}

/// The request columns of a task being inserted.
#[derive(Clone)]
struct RequestRow {
    status: TaskStatus,
    sanctioned: bool,
    lineage: Lineage,
    dedupe_key: String,
    importance: Importance,
    /// The dedupe window and caps the store re-checks under its write lock.
    admission: RequestAdmission,
    /// The target project's key, for the pending-cap refusal.
    project_key: String,
}

/// What [`TaskService::insert`] did: wrote the task, or found the request it duplicates.
/// Short-lived, so the large variant is not boxed.
#[allow(clippy::large_enum_variant)]
enum Inserted {
    New(Created),
    Existing(Task),
}

impl Inserted {
    fn task(self) -> Task {
        self.created().task
    }

    fn created(self) -> Created {
        match self {
            Self::New(c) => c,
            Self::Existing(task) => Created {
                task,
                placement: Placement::AsAsked,
            },
        }
    }
}

/// How `TaskService::insert_above` writes the new subtask.
#[derive(Clone, Copy)]
struct Above {
    lease_ttl: Option<Duration>,
    reply_to: Option<MessageId>,
    /// The covering rule the subtask is written under (re-checked by the store).
    cover: Option<Cover>,
    /// What routes the subtask once it is written.
    trigger: Option<WakeTrigger>,
}

/// Where `TaskService::create_placed` put a new task. Short-lived, so the large variant is
/// not boxed.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum Placement {
    /// Where it was asked (under the asked-for parent, or top-level).
    AsAsked,
    /// The asked-for parent was running (`claimed` or `blocked`) with work of its own and no
    /// subtasks: a new parent, held by the same session, was put above it and the task was
    /// added under the new parent, beside it.
    NewParent { parent: Task, beside: Task },
    /// A parent had already been put above the asked-for parent this way: the task was added
    /// under that parent, beside it.
    Beside { parent: TaskId, beside: TaskId },
}

/// A created task and where it went.
#[derive(Debug, Clone, PartialEq)]
pub struct Created {
    pub task: Task,
    pub placement: Placement,
}

impl Created {
    /// The task the new one was actually put under, when it is not the one asked for.
    pub fn placed_under(&self) -> Option<TaskId> {
        match &self.placement {
            Placement::AsAsked => None,
            Placement::NewParent { parent, .. } => Some(parent.id),
            Placement::Beside { parent, .. } => Some(*parent),
        }
    }

    /// A sentence for the caller when the task did not go where it was asked (ids only, so
    /// no peer text needs framing).
    pub fn notice(&self) -> Option<String> {
        match &self.placement {
            Placement::AsAsked => None,
            Placement::NewParent { parent, beside } => Some(format!(
                "Task {beside} was already in progress, so the new subtask {child} was added \
                 under a new parent task {parent}, next to {beside}. {beside} keeps its owner, \
                 lease, status and thread; keep working on it and finish it as usual. The new \
                 parent collects both subtasks and is held by your session too: it moves to \
                 review once both are done.",
                beside = beside.id,
                child = self.task.id,
                parent = parent.id,
            )),
            Placement::Beside { parent, beside } => Some(format!(
                "Task {beside} already sits under a parent task {parent} created for its \
                 subtasks, so the new subtask {child} was added under {parent}, next to \
                 {beside}.",
                child = self.task.id,
            )),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Completion {
    pub summary: String,
    pub changed_files: Vec<String>,
    pub tests: Vec<String>,
    pub links: Vec<String>,
}

/// The most follow-ups one `task_complete` may file.
pub const MAX_FOLLOWUPS: usize = 5;

/// Work `task_complete` files as it completes a task (see
/// `TaskService::complete_with_followups`).
#[derive(Debug, Clone, Default)]
pub struct FollowUp {
    pub title: String,
    pub body: String,
}

/// What one follow-up became.
#[derive(Debug, Clone, PartialEq)]
pub enum FollowUpOutcome {
    /// A new top-level task, linked `follow-up` to the completed one.
    Created(TaskId),
    /// An open task of the project with the same normalised title, now linked instead.
    Linked(TaskId),
    /// The task was completed but this follow-up could not be filed (or linked).
    Failed(String),
}

// `Claimed` carries the whole task by design (the interface the tools render); outcomes are
// short-lived values, so boxing would only add noise.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimOutcome {
    Claimed(Task),
    AlreadyOwned {
        by: AgentId,
        /// `None` for `blocked` / `review` tasks, whose leases never expire.
        until: Option<time::OffsetDateTime>,
    },
    NotEligible,
    NotFound,
    /// The task is `done` or `cancelled`.
    Closed(TaskStatus),
    /// The task is a work request the human has not approved yet.
    AwaitingApproval,
    /// The task is in the backlog: only the human's Start moves it on.
    InBacklog,
}

/// How far a parent's direct children have got.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Progress {
    /// Children that are `done` or `cancelled`.
    pub done: u32,
    pub total: u32,
    /// Children that are `blocked`.
    pub blocked: u32,
    /// Agents currently holding an unfinished child (`claimed`, `blocked` or `review`),
    /// grouped by the child's project, in first-seen order.
    pub owners_by_project: Vec<(ProjectId, Vec<AgentId>)>,
}

impl Progress {
    pub fn of(children: &[Task]) -> Self {
        let mut progress = Progress {
            total: children.len() as u32,
            ..Progress::default()
        };
        for child in children {
            if matches!(child.status, TaskStatus::Done | TaskStatus::Cancelled) {
                progress.done += 1;
                continue;
            }
            if child.status == TaskStatus::Blocked {
                progress.blocked += 1;
            }
            let Some(owner) = child.owner_agent_id else {
                continue;
            };
            let slot = match progress
                .owners_by_project
                .iter()
                .position(|(p, _)| *p == child.project_id)
            {
                Some(i) => &mut progress.owners_by_project[i].1,
                None => {
                    progress.owners_by_project.push((child.project_id, vec![]));
                    &mut progress
                        .owners_by_project
                        .last_mut()
                        .expect("just pushed")
                        .1
                }
            };
            if !slot.contains(&owner) {
                slot.push(owner);
            }
        }
        progress
    }
}

/// A link as seen from one of its tasks, with the task at the other end.
#[derive(Debug, Clone, PartialEq)]
pub struct RelatedTask {
    pub link: TaskLink,
    /// The link is written from the task it is seen from (else it points at it).
    pub outgoing: bool,
    pub other: Task,
}

impl RelatedTask {
    /// The link in words, followed by the other task's title (e.g. "duplicate of").
    pub fn label(&self) -> &'static str {
        self.link.kind.label(self.outgoing)
    }
}

/// One `blocked-by` link as `task_get` shows it: the task at the other end, whether the
/// link's blocker is satisfied (done, cancelled, or its own stage at or past `until`), the
/// stage the link waits for and the blocker's own furthest stage now.
#[derive(Debug, Clone, PartialEq)]
pub struct Dependency {
    pub other: Task,
    pub satisfied: bool,
    pub until: DependUntil,
    /// The blocker's own furthest delivery stage (`None`: none yet).
    pub blocker_stage: Option<DeliveryStage>,
    /// The blocker's Released stage row (its `detail` holds the version and release page).
    pub blocker_release: Option<TaskStageRow>,
}

impl Dependency {
    /// "waits for axl-0d189b87 to be released (now: merged)", from the blocked task's side;
    /// `blocker` is the blocking task (this link's `other` for `blocked_by`, the task itself
    /// for `blocks`).
    pub fn label(&self, blocker: &Task) -> String {
        let now = match blocker.status {
            TaskStatus::Done | TaskStatus::Cancelled => blocker.status.as_str(),
            _ => self.blocker_stage.map_or("not merged", |s| s.as_str()),
        };
        format!(
            "waits for {} to be {} (now: {now})",
            short_id(blocker.id),
            self.until.words()
        )
    }
}

/// A task's `blocked-by` links in both directions (see `TaskService::dependencies`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Dependencies {
    /// The tasks this one is blocked by.
    pub blocked_by: Vec<Dependency>,
    /// The tasks this one blocks; `satisfied` is this task's own state.
    pub blocks: Vec<Dependency>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TaskDetail {
    pub task: Task,
    pub children: Vec<Task>,
    /// Counts direct children only.
    pub progress: Progress,
    pub events: Vec<TaskEvent>,
}

#[derive(Debug, thiserror::Error)]
pub enum TaskError {
    #[error("not the owner of this task")]
    NotOwner,
    #[error("lease lost: another session now owns this task")]
    LeaseLost,
    #[error("cannot move a {from} task to {to}")]
    InvalidTransition { from: TaskStatus, to: TaskStatus },
    #[error("task not found")]
    NotFound,
    #[error("the task is {0}")]
    Closed(TaskStatus),
    #[error("a reason is required to block a task")]
    ReasonRequired,
    #[error(
        "the task is already blocked: pass a new `reason`, `waiting_on`, `unblock` and/or `ask` \
         to update it"
    )]
    NothingToUpdate,
    #[error("a task cannot wait on itself")]
    WaitOnSelf,
    #[error("the task to wait on does not exist")]
    WaitTargetNotFound,
    #[error(
        "a subagent is working on this task; Axle keeps your claim, so end your turn instead of blocking"
    )]
    BlockHasLiveDelegation,
    #[error("Axle follows this open PR while CI and review run; end your turn instead of blocking")]
    BlockHasOpenPr,
    #[error("cannot wait on your own descendant task")]
    WaitOnDescendant,
    #[error("cannot wait on a {0} task: it will never unblock this one")]
    WaitOnClosed(TaskStatus),
    /// The awaited task already meets the wait's `until` (its own delivery stage is at or
    /// past it): what the wait would wait for has happened.
    #[error(
        "{} is already {} or further; nothing to wait for (wait for a later stage with `until`)",
        short_id(*.0),
        .1
    )]
    WaitAlreadySatisfied(TaskId, DependUntil),
    /// `until` was given for something that is not a dependency on a task.
    #[error(
        "`until` applies only to a task dependency: `waiting_on.task`, or a `blocked-by` / \
         `blocks` link"
    )]
    UntilWithoutDependency,
    #[error(
        "a subtask cannot wait on its own parent or ancestor: the parent finishes after its \
         subtasks, so neither would ever move"
    )]
    WaitOnAncestor,
    #[error(
        "waiting on task {0} would make a cycle: it already waits on or is blocked by this one \
         (directly or through other tasks)"
    )]
    WaitCycle(TaskId),
    #[error("a task lease TTL must be at least one second")]
    InvalidLeaseTtl,
    /// The task changed after a decision about it was made on an earlier read.
    #[error("the task changed while this was decided; read it again and retry")]
    TaskChanged,
    /// The lifecycle policy does not let this task be given back now.
    #[error("this deployment's lifecycle policy does not allow releasing this task")]
    ReleaseRefused,
    /// An eligibility harness or host outside the label charset or length.
    #[error("invalid {field}: {reason}")]
    InvalidField {
        field: &'static str,
        reason: &'static str,
    },
    #[error("child tasks belong to one project")]
    ChildExtraProjects,
    #[error(
        "agents may create task trees only through depth {0}; ask the owner to raise `work.task_nesting_limit`"
    )]
    TaskNestingLimit(u32),
    #[error("a child task's project must be its parent's project or one the parent spans")]
    ChildProjectMismatch,
    #[error("{}", plan_hint(*.0))]
    PlanNotApproved(PlanState),
    /// The parent kept changing while a subtask was placed under it.
    #[error("the parent task kept changing while the subtask was added; try again")]
    ParentChanged,
    #[error("a plan can only be proposed while the task is planning (it is {0})")]
    NotPlanning(TaskStatus),
    #[error("there is no submitted plan to decide on (the plan is {})", plan_words(*.0))]
    NoPlanToReview(PlanState),
    #[error("a plan needs some text")]
    EmptyPlan,
    /// The plan's acceptance specs break a rule (`service::specs::validate`).
    #[error("invalid specs: {0}")]
    InvalidSpecs(String),
    /// A plan's proposed order breaks a rule (`task_propose_plan`'s `order`).
    #[error("invalid order: {0}")]
    InvalidOrder(String),
    /// The decision named a plan that has since been replaced.
    #[error("the plan changed — review the new version")]
    PlanChanged,
    /// The decision named a spec change that is no longer the pending one (replaced,
    /// decided, or dropped by a new plan).
    #[error("the spec change was replaced or decided — review the current one")]
    SpecChangeStale,
    #[error("a note is required to request changes")]
    NoteRequired,
    #[error("unknown project")]
    UnknownProject,
    #[error("a task cannot be linked to itself")]
    SelfLink,
    /// A `blocked-by` link (or `blocks`) would close a cycle. Names the blocker.
    #[error(
        "blocked-by {} would make a cycle: it is already blocked by or waits on this one \
         (directly or through other tasks)",
        short_id(*.0)
    )]
    BlockCycle(TaskId),
    /// A claim of a task whose `blocked-by` blockers are not all satisfied (done, cancelled
    /// or merged): the short id of each unsatisfied blocker. Ids only: a title is peer-written
    /// text, and this message reaches agents unframed (`task_get` shows the titles, framed).
    #[error("{}", blocked_words(by))]
    Blocked { by: Vec<String> },
    /// A live fleet run reserves the task (plan §5.2): only that run's harness may claim it.
    #[error(
        "reserved for fleet run {run}{}; the human can cancel it",
        node.as_deref().map(|n| format!(" (running on {n})")).unwrap_or_default()
    )]
    ReservedByFleet { run: String, node: Option<String> },
    /// `task_claim next` by a caller at the subscription limit, with `work.claim_over_limit`
    /// set to `refuse`: nothing was claimed.
    #[error(
        "{}; work.claim_over_limit is refuse, so nothing was claimed. Claim a task by id to \
         take it anyway, or wait for the window to reset",
        .0.note()
    )]
    OverLimit(OverLimit),
    #[error("linked task {0} not found")]
    UnknownLinkTarget(TaskId),
    #[error("task {0} already has the most links allowed ({MAX_LINKS})")]
    TooManyLinks(TaskId),
    #[error("a done task cannot be marked a duplicate")]
    DuplicateOfDone,
    #[error("a task can be a duplicate of one task only")]
    DuplicateTwice,
    #[error("a task cannot be its own parent")]
    OwnParent,
    #[error("parent task not found")]
    UnknownParent,
    #[error("the task already has a parent; moving a subtask to another parent is not supported")]
    AlreadyAChild,
    #[error("the parent task is {0}")]
    ParentClosed(TaskStatus),
    #[error("the parent is in the backlog: start it, or move this task to the backlog first")]
    ParentInBacklog,
    /// Start, Plan this or Move to backlog on a task that is not where the action applies.
    #[error("{0}")]
    BacklogAction(&'static str),
    #[error("the parent is a subtask of this task, which would make a cycle")]
    ParentIsDescendant,
    /// Moving would make a blocked task wait on its own ancestor.
    #[error(
        "task \"{title}\" ({task}) is blocked waiting on the new parent or one of its \
         ancestors; a task cannot wait on its own ancestor, so re-point or clear that wait first"
    )]
    MoveMakesAncestorWait { task: TaskId, title: String },
    /// The decision named a request version that has since moved (or it is no longer a
    /// request).
    #[error("this request changed — review it again")]
    RequestChanged,
    /// A loop or abuse guard refused a work request.
    /// An agent tried to set `urgent` or to change an `urgent` task's priority.
    #[error("only the human can set or change an urgent priority; use high, or ask the human")]
    UrgentHumanOnly,
    /// The source's hourly cap (`ExternalRefDraft::cap`) was reached; nothing was created.
    #[error("this source already created its tasks for this hour")]
    SourceCapped,
    /// An approval that carries a note (or comes from a quick reply) on a plan that offers
    /// options, without naming one of them.
    #[error("nothing was approved: pick one of the options, or ask for changes")]
    OptionRequired,
    /// `guardrails.enforce = block` and the pushed head has no passing or overridden
    /// `axl check` result.
    #[error(
        "guardrails.enforce is block and the pushed head {} has no passing `axl check` \
         result: run `axl check` in the task's worktree (override a blocking rule with \
         --reason <rule-id>=\"why\"), then call task_complete again",
        crate::service::guardrails::short(.0)
    )]
    Unchecked(String),
    /// `guardrails.enforce = block` and a push was recorded while the task was completed:
    /// the approved head is no longer the pushed one.
    #[error(
        "the task's pushed head changed while it was completed: run `axl check` on the new \
         head, then call task_complete again"
    )]
    PushChanged,
    /// The task has approved acceptance specs that are not `pass` or `xfail` at its pushed
    /// head (docs/specs.md); the reason names the first.
    #[error(
        "{0}: make each approved spec pass (or keep its expect = \"fail\" mark while it is not \
         built), commit and push, run `axl check` in the task's worktree, then call \
         task_complete again"
    )]
    SpecsPending(String),
    #[error(transparent)]
    Guard(#[from] GuardError),
    /// The task body is over the message cap, or a promoted message does not exist.
    #[error(transparent)]
    Message(#[from] MessageError),
    /// A declared `paths` list was refused.
    #[error(transparent)]
    Paths(#[from] PathError),
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// A task the human creates, as [`TaskService::create_as_human`] checks it.
#[derive(Debug, Clone, Default)]
pub struct HumanTask {
    /// The lead project; `None` is refused ("pick one").
    pub project: Option<ProjectId>,
    /// Other participating projects (top-level tasks only).
    pub also: Vec<ProjectId>,
    pub title: String,
    pub body: String,
    pub parent: Option<TaskId>,
    pub plan_first: bool,
    pub start_now: bool,
    pub backlog: bool,
    /// `None`: normal.
    pub priority: Option<Priority>,
    /// `XS` to `XL`; blank or `None`: no estimate.
    pub size: Option<String>,
    pub estimate_rationale: Option<String>,
    pub requirements: Vec<String>,
}

pub struct TaskService {
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
    engine_host: String,
    lease_ttl: Duration,
    idle_renew_cap: Duration,
    /// A session is stale (open to same-agent takeover) after this long without a heartbeat.
    presence_stale: Duration,
    events: Option<EventBus>,
    /// Routes auto-started and approved work requests; `None` leaves them queued.
    wake: Option<Arc<WakeService>>,
    /// Deepest allowed chain of work requests (`AXL_WAKE_MAX_DEPTH`).
    wake_max_depth: u32,
    /// When the request path's lease renewal is due (`renew_if_due`); told about claims.
    throttle: Arc<SessionThrottle>,
    /// The lifecycle policy (lease length, plan gate, release permission).
    lifecycle: Arc<crate::service::lifecycle::Lifecycle>,
}

/// The caller's subscription account is at or over `work.autonomy_limit_percent` as it
/// claims: a usable reading of its fullest 5-hour or weekly window ([`capacity::over_limit`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OverLimit {
    pub used_percent: f64,
    pub limit_percent: u32,
}

impl OverLimit {
    /// The warning, in words.
    pub fn note(self) -> String {
        format!(
            "your subscription account is at {:.0}% of its 5-hour or weekly limit, at or over \
             work.autonomy_limit_percent ({}%): finish what you hold and leave new work to \
             agents with headroom",
            self.used_percent, self.limit_percent
        )
    }
}

/// How far back a requester's requests count toward `REQUESTS_PER_HOUR`.
const REQUEST_RATE_WINDOW: Duration = Duration::HOUR;
/// The depth limit when no config sets one.
const DEFAULT_WAKE_MAX_DEPTH: u32 = 2;
/// The thread note when the human declines a request without a note.
const DECLINED_NOTE: &str = "The human declined this request.";

/// A guarded write that agents retry only when a re-read says the guard should now pass.
const MAX_GUARD_RETRIES: usize = 3;

/// The store's link cap on a new task's blockers, as the service's error.
fn link_cap(e: StoreError) -> TaskError {
    match e {
        StoreError::TooManyLinks(t) => TaskError::TooManyLinks(t),
        e => e.into(),
    }
}

/// `blocked by axl-…, axl-…`: why a claim was refused.
fn blocked_words(by: &[String]) -> String {
    format!(
        "blocked by {}: it can be claimed once each is done, cancelled or at the stage its link \
         waits for (task_get lists them under blocked_by, with `until`)",
        by.join(", ")
    )
}

/// What an agent should do next when the plan gate refuses something.
fn plan_hint(state: PlanState) -> &'static str {
    match state {
        PlanState::Submitted => {
            "the plan is waiting for the human's approval: wait for their answer (it arrives as \
             a message) before doing the work"
        }
        PlanState::ChangesRequested => {
            "the human asked for changes to the plan: revise it and submit it again with \
             task_propose_plan"
        }
        _ => {
            "the plan is not approved yet: write a spec or plan, submit it with \
             task_propose_plan and wait for the human's approval"
        }
    }
}

/// A plan state in words, for people.
pub fn plan_words(state: PlanState) -> &'static str {
    match state {
        PlanState::None => "not started",
        PlanState::Drafting => "being drafted",
        PlanState::Submitted => "awaiting approval",
        PlanState::ChangesRequested => "being revised",
        PlanState::Approved => "approved",
    }
}

/// The caller's other writes in the same request, for `TaskService::check_move`.
#[derive(Debug, Clone, Default)]
pub struct MoveContext {
    /// The request also adds participating projects (a task with them cannot be a child).
    pub adds_projects: bool,
    /// The task wait the moved task will have after the request's status change: `None` when
    /// the request leaves its wait alone, `Some(None)` when it ends up waiting on no task.
    pub moved_wait: Option<Option<TaskId>>,
}

/// A target named twice keeps its last kind; removals are deduplicated. Returns the additions,
/// the removals and the duplicate targets, refusing self-links, more than `MAX_LINKS`
/// additions and more than one duplicate target.
#[allow(clippy::type_complexity)]
/// Refuses an `until` for a target that is not a `blocked-by` / `blocks` addition.
fn check_until(
    adds: &[(TaskId, LinkKind)],
    until: &[(TaskId, DependUntil)],
) -> Result<(), TaskError> {
    for (target, _) in until {
        let dependency = adds
            .iter()
            .any(|(t, k)| t == target && k.stored().0 == LinkKind::BlockedBy);
        if !dependency {
            return Err(TaskError::UntilWithoutDependency);
        }
    }
    Ok(())
}

/// `normalize_links`' additions, removals and duplicate targets.
type NormalizedLinks = (Vec<(TaskId, LinkKind)>, Vec<TaskId>, Vec<TaskId>);

fn normalize_links(
    id: TaskId,
    add: &[(TaskId, LinkKind)],
    remove: &[TaskId],
) -> Result<NormalizedLinks, TaskError> {
    let mut adds: Vec<(TaskId, LinkKind)> = Vec::with_capacity(add.len());
    for (target, kind) in add {
        if *target == id {
            return Err(TaskError::SelfLink);
        }
        adds.retain(|(t, _)| t != target);
        adds.push((*target, *kind));
    }
    if adds.len() > MAX_LINKS as usize {
        return Err(TaskError::TooManyLinks(id));
    }
    let duplicates: Vec<TaskId> = adds
        .iter()
        .filter(|(_, k)| *k == LinkKind::Duplicate)
        .map(|(t, _)| *t)
        .collect();
    if duplicates.len() > 1 {
        return Err(TaskError::DuplicateTwice);
    }
    let mut removes: Vec<TaskId> = Vec::with_capacity(remove.len());
    for r in remove {
        if !removes.contains(r) {
            removes.push(*r);
        }
    }
    Ok((adds, removes, duplicates))
}

/// The edit rule, read without a lock: the human, the creating agent, or the session holding
/// the task (`planning`, `claimed`, `blocked` or `review`).
fn may_change(by: Caller<'_>, task: &Task) -> bool {
    match by {
        Caller::Human => true,
        Caller::Agent(r) => {
            matches!(task.created_by, Actor::Agent(a, _) if a == r.agent.id)
                || (task.owner_session_id == Some(r.session.id)
                    && matches!(
                        task.status,
                        TaskStatus::Planning
                            | TaskStatus::Claimed
                            | TaskStatus::Blocked
                            | TaskStatus::Review
                    ))
        }
    }
}

/// A task in execution past its plan gate: a subtask asked for under one that has its own work
/// and no subtasks goes beside it, under a new parent (see `TaskService::create_placed`). A
/// `planning` task is not one: the plan gate refuses its subtasks.
const RUNNING: [TaskStatus; 2] = [TaskStatus::Claimed, TaskStatus::Blocked];

/// The first message of a new task's thread: its body, from its creator.
fn first_message(task: &Task, reply_to: Option<MessageId>) -> Message {
    Message {
        id: MessageId::new(),
        project_id: Some(task.project_id),
        from: task.created_by,
        to: Address::Task(task.id),
        subject: Some(task.title.clone()),
        body: task.body.clone(),
        importance: Importance::Normal,
        task_id: Some(task.id),
        reply_to,
        created_at: task.created_at,
        kind: MessageKind::Message,
        options: Vec::new(),
    }
}

/// The statuses a task can be cancelled from (a pending request included, so its requester
/// can withdraw it).
const CANCELLABLE: [TaskStatus; 8] = [
    TaskStatus::Requested,
    TaskStatus::Backlog,
    TaskStatus::Open,
    TaskStatus::Planning,
    TaskStatus::Claimed,
    TaskStatus::Blocked,
    TaskStatus::Review,
    TaskStatus::Delivering,
];

/// The statuses the human's **Mark done** applies to outside delivery (see
/// `TaskService::mark_done_by_human`).
pub const HUMAN_DONE_FROM: [TaskStatus; 4] = [
    TaskStatus::Open,
    TaskStatus::Claimed,
    TaskStatus::Blocked,
    TaskStatus::Review,
];

/// The note of the `done` event the human's **Mark done** records.
const HUMAN_DONE_NOTE: &str = "marked done by the human";

/// What the human's **Mark done** closes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DoneScope {
    /// Only the task; its open subtasks stay open.
    Only,
    /// The task and every open task below it.
    WithOpenSubtree,
}

/// The plan states of a claimed task that may submit its first plan.
const UNAPPROVED_PLAN_STATES: [PlanState; 3] = [
    PlanState::None,
    PlanState::Drafting,
    PlanState::ChangesRequested,
];

/// Every plan state but `Submitted`: the states in which a planning lease runs.
const LEASED_PLAN_STATES: [PlanState; 4] = [
    PlanState::None,
    PlanState::Drafting,
    PlanState::ChangesRequested,
    PlanState::Approved,
];

/// What `propose_plan_auto` did.
#[derive(Debug)]
pub enum Proposal {
    /// A plan went to the human (the task is `planning`).
    Plan {
        task: Task,
        message: Message,
        auto: PlanAutoState,
    },
    /// A spec change waits on the human; the task stays `claimed`.
    SpecChange { task: Task, proposal: TaskEvent },
}

impl Proposal {
    /// The plan path's result; `None` for a spec change.
    pub fn into_plan(self) -> Option<(Task, Message, PlanAutoState)> {
        match self {
            Proposal::Plan {
                task,
                message,
                auto,
            } => Some((task, message, auto)),
            Proposal::SpecChange { .. } => None,
        }
    }
}

impl TaskService {
    pub fn new(
        store: Arc<dyn Store>,
        clock: Arc<dyn Clock>,
        lease_ttl: Duration,
        idle_renew_cap: Duration,
        presence_stale: Duration,
    ) -> Self {
        Self {
            throttle: Arc::new(SessionThrottle::new(clock.clone())),
            store,
            clock,
            engine_host: "github.com".into(),
            lease_ttl,
            idle_renew_cap,
            presence_stale,
            events: None,
            wake: None,
            wake_max_depth: DEFAULT_WAKE_MAX_DEPTH,
            lifecycle: Arc::default(),
        }
    }

    /// Makes lifecycle decisions through `lifecycle` (`AppState` shares one with every
    /// service); the built-in policy by default.
    pub fn with_lifecycle(mut self, lifecycle: Arc<crate::service::lifecycle::Lifecycle>) -> Self {
        self.lifecycle = lifecycle;
        self
    }

    /// The lease of a task without its own TTL: the policy's, from `AXL_LEASE_TTL`.
    fn lease_ttl(&self) -> Duration {
        self.lifecycle.lease_ttl(self.lease_ttl)
    }

    /// Shares `throttle` with the request path (`AppState` holds the same one).
    pub fn with_throttle(mut self, throttle: Arc<SessionThrottle>) -> Self {
        self.throttle = throttle;
        self
    }

    /// The throttle `renew_if_due` consults.
    pub fn throttle(&self) -> &Arc<SessionThrottle> {
        &self.throttle
    }

    /// Routes auto-started and approved work requests through `wake`.
    pub fn with_wake(mut self, wake: Arc<WakeService>) -> Self {
        self.wake = Some(wake);
        self
    }

    /// Publishes `TaskChanged` on `bus` after every status change (creation, claims and the
    /// lifecycle transitions; lease renewals are not changes).
    pub fn with_events(mut self, bus: EventBus) -> Self {
        self.events = Some(bus);
        self
    }

    pub fn from_config(store: Arc<dyn Store>, clock: Arc<dyn Clock>, cfg: &ServerConfig) -> Self {
        Self {
            wake_max_depth: cfg.wake_max_depth,
            engine_host: crate::delivery::engine::github::github_host(&cfg.github.api_url),
            ..Self::new(
                store,
                clock,
                cfg.lease_ttl,
                cfg.idle_renew_cap,
                cfg.presence_stale,
            )
        }
    }

    /// Creates an open task; its body becomes the first message of its thread (same
    /// transaction).
    ///
    /// A subtask of a running task (`claimed` or `blocked`) that already has work of its own
    /// and no subtasks goes beside it instead, under a new parent (see `create_placed`).
    pub async fn create(&self, by: Caller<'_>, new: NewTask) -> Result<Task, TaskError> {
        Ok(self.insert(by, new, None, None, None).await?.task())
    }

    /// Creates the task the human asked for (the UI's new-task form and
    /// `POST /v1/operator/tasks`), after the checks both share: a title, a lead project
    /// that exists, participating projects that exist (the lead and repeats dropped), a
    /// known size. **Add to backlog** parks it, so Start now is ignored with it.
    pub async fn create_as_human(&self, t: HumanTask) -> Result<Task, TaskError> {
        let title = t.title.trim();
        if title.is_empty() {
            return Err(TaskError::InvalidField {
                field: "title",
                reason: "a task needs one",
            });
        }
        let project = t.project.ok_or(TaskError::InvalidField {
            field: "project",
            reason: "pick one",
        })?;
        let mut extra_projects = Vec::new();
        for id in std::iter::once(project).chain(t.also) {
            if self.store.get_project(id).await?.is_none() {
                return Err(TaskError::UnknownProject);
            }
            if id != project && !extra_projects.contains(&id) {
                extra_projects.push(id);
            }
        }
        let size = match t.size.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            None => None,
            Some(s) => Some(crate::service::sizing::parse_size(s).map_err(|_| {
                TaskError::InvalidField {
                    field: "size",
                    reason: "expected one of XS, S, M, L, XL",
                }
            })?),
        };
        self.create(
            Caller::Human,
            NewTask {
                project_id: project,
                parent_id: t.parent,
                title: title.to_string(),
                body: t.body,
                extra_projects,
                requires_plan: Some(t.plan_first),
                start_now: t.start_now && !t.backlog,
                backlog: t.backlog,
                priority: t.priority,
                estimate: crate::service::sizing::NewEstimate {
                    size,
                    rationale: t.estimate_rationale,
                    requirements: t.requirements,
                },
                ..NewTask::default()
            },
        )
        .await
    }

    /// Imports a source task through the normal validation, authorization boundary and plan gate.
    /// The source identity is committed atomically with the task and its initial history.
    pub async fn create_from_source(
        &self,
        new: NewTask,
        source_ref: ExternalRefDraft,
    ) -> Result<Task, TaskError> {
        Ok(self.create_from_source_checked(new, source_ref).await?.0)
    }

    /// `create_from_source`, also saying whether this call wrote the task (`false`: the ref
    /// was already there, and the task is the one it names).
    pub async fn create_from_source_checked(
        &self,
        new: NewTask,
        source_ref: ExternalRefDraft,
    ) -> Result<(Task, bool), TaskError> {
        Ok(
            match self
                .insert(Caller::Human, new, None, None, Some(source_ref))
                .await?
            {
                Inserted::New(c) => (c.task, true),
                Inserted::Existing(task) => (task, false),
            },
        )
    }

    /// `create`, also saying where the task went. A subtask asked for under a running task X
    /// (`claimed` or `blocked`) that already has work of its own (a progress post by its owner
    /// since claiming it, or a pull request) and no subtasks is not put under X: that would
    /// make X a parent whose only child finishing moves X to `review` before X's own work is
    /// done. Instead, in one transaction, a new parent P with X's title, body and projects
    /// takes X's place (under X's old parent, if any), held by X's owner and session; X moves
    /// under P keeping everything else, and the subtask goes under P. Later subtasks of X go
    /// under P too. P finishes on its own when its last subtask closes (see `insert_above`).
    /// X just claimed, with no own work yet, takes the subtask as asked; a
    /// `planning` X refuses it (the plan gate). The store re-decides the placement under its
    /// lock.
    pub async fn create_placed(&self, by: Caller<'_>, new: NewTask) -> Result<Created, TaskError> {
        Ok(self.insert(by, new, None, None, None).await?.created())
    }

    /// Promotes a message to a task. An empty title defaults to the message's subject (else
    /// the first line of its body) and an empty body to the message's body; the task's first
    /// thread message replies to the promoted one.
    pub async fn create_from_message(
        &self,
        by: Caller<'_>,
        source: MessageId,
        new: NewTask,
    ) -> Result<Task, TaskError> {
        Ok(self.create_from_message_placed(by, source, new).await?.task)
    }

    /// `create_from_message`, also saying where the task went (see `create_placed`).
    pub async fn create_from_message_placed(
        &self,
        by: Caller<'_>,
        source: MessageId,
        mut new: NewTask,
    ) -> Result<Created, TaskError> {
        let message = self
            .store
            .get_message(source)
            .await?
            .ok_or(MessageError::NotFound("message"))?;
        if new.title.trim().is_empty() {
            let title = message
                .subject
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| message.body.lines().next().unwrap_or_default().to_string());
            // A derived title is cut to fit rather than refused.
            new.title = title.chars().take(SUBJECT_MAX).collect();
        }
        if new.body.trim().is_empty() {
            new.body = message.body;
        }
        Ok(self
            .insert(by, new, Some(source), None, None)
            .await?
            .created())
    }

    /// Asks for work in another project as `caller` (spec "Work requests"). In order: checks
    /// the title and body; returns an identical request (same sender, project and normalised
    /// title) from the last 10 minutes as it stands; applies the hourly rate and the target's
    /// pending cap; computes the lineage from the caller session's held task with the highest
    /// `request_depth` and refuses a request too deep or looping back. The task is inserted
    /// `requested`, or `open` and sanctioned in a project with `work.auto_start_peer_requests`
    /// on, where it is routed at once (never to the caller's own agent).
    pub async fn request(
        &self,
        caller: &Resolved,
        new: NewRequest,
    ) -> Result<RequestOutcome, TaskError> {
        if new.priority == Priority::Urgent {
            return Err(TaskError::UrgentHumanOnly);
        }
        check_body(&new.body)?;
        check_subject("title", &new.title)?;
        check_eligibility(&new.eligibility)?;
        let project = self
            .store
            .get_project(new.project_id)
            .await?
            .ok_or(TaskError::UnknownProject)?;
        let from = caller.agent.id;
        let now = self.clock.now();
        let key = guards::dedupe_key(&new.title);
        // A fast path: `insert_request` re-runs the dedupe lookup and both caps with the
        // insert, under the store's write lock, so overlapping requests cannot pass them.
        if let Some(task) = self
            .store
            .find_request(from, project.id, &key, now - DEDUPE_WINDOW)
            .await?
        {
            let state = self.request_state(&task).await?;
            return Ok(RequestOutcome {
                task,
                state,
                folded: true,
            });
        }
        let since = now - REQUEST_RATE_WINDOW;
        if self.store.count_requests_by(from, since).await? >= REQUESTS_PER_HOUR {
            let oldest = self
                .store
                .oldest_request_by(from, since)
                .await?
                .unwrap_or(now);
            return Err(GuardError::TooMany {
                minutes: minutes_until(oldest + REQUEST_RATE_WINDOW, now),
            }
            .into());
        }
        if self.store.count_pending_requests(project.id).await? >= PENDING_PER_PROJECT {
            return Err(GuardError::ProjectFull(project.key).into());
        }
        let lineage = guards::lineage_of(self.origin_of(caller).await?.as_ref());
        guards::check_lineage(&lineage, project.id, &project.key, self.wake_max_depth)?;
        let auto_start = crate::service::settings::effective(&*self.store, Some(project.id))
            .await?
            .auto_start_peer_requests();
        let row = RequestRow {
            status: if auto_start {
                TaskStatus::Open
            } else {
                TaskStatus::Requested
            },
            sanctioned: auto_start,
            lineage,
            dedupe_key: key,
            importance: new.importance,
            admission: RequestAdmission {
                dedupe_since: now - DEDUPE_WINDOW,
                rate_since: since,
                per_hour: REQUESTS_PER_HOUR,
                pending_cap: PENDING_PER_PROJECT,
            },
            project_key: project.key.clone(),
        };
        let inserted = self
            .insert(
                Caller::Agent(caller),
                NewTask {
                    project_id: project.id,
                    parent_id: new.parent_id,
                    title: new.title,
                    body: new.body,
                    eligibility: new.eligibility,
                    priority: Some(new.priority),
                    ..NewTask::default()
                },
                None,
                Some(row),
                None,
            )
            .await?;
        let task = match inserted {
            Inserted::New(created) => created.task,
            Inserted::Existing(task) => {
                let state = self.request_state(&task).await?;
                return Ok(RequestOutcome {
                    task,
                    state,
                    folded: true,
                });
            }
        };
        let state = if auto_start {
            self.route(&task, WakeTrigger::AutoStart, Some(from)).await
        } else {
            RequestState::AwaitingHuman
        };
        self.emit(Event::RequestCreated {
            request: task.id,
            project_id: task.project_id,
            state,
        })
        .await;
        Ok(RequestOutcome {
            task,
            state,
            folded: false,
        })
    }

    /// The human approves work request `id` at `version` (the one they read): guarded
    /// `requested -> open` and sanctioned, then routed (never to the requester's agent). A
    /// system note in the thread says where it went. `RequestChanged` when the version moved
    /// or it is no longer a request.
    pub async fn approve_request(
        &self,
        id: TaskId,
        version: i64,
    ) -> Result<(Task, RequestState), TaskError> {
        let task = self
            .decide_request(
                id,
                version,
                TaskStatus::Open,
                Some(true),
                TaskEventKind::RequestApproved,
                None,
            )
            .await?;
        let state = self.route_queued(&task, WakeTrigger::RequestApproved).await;
        let body = match state {
            RequestState::Routed => match self.reserved_agent(&task).await {
                Some(label) => format!("routed to {label}"),
                None => "routed".to_string(),
            },
            _ => "queued".to_string(),
        };
        let note = self.request_note(&task, "request approved", body);
        match self.store.insert_message(&note, None).await {
            Ok(stored) => self.message_created(&stored).await,
            Err(e) => eprintln!("axl: failed to note the approval of request {id}: {e}"),
        }
        Ok((task, state))
    }

    /// The human declines work request `id` at `version`: guarded `requested -> cancelled`
    /// with a thread note to the requester (`note`, else a default). Nobody is woken.
    pub async fn decline_request(
        &self,
        id: TaskId,
        version: i64,
        note: Option<&str>,
    ) -> Result<Task, TaskError> {
        let body = note
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .unwrap_or(DECLINED_NOTE)
            .to_string();
        check_body(&body)?;
        self.decide_request(
            id,
            version,
            TaskStatus::Cancelled,
            None,
            TaskEventKind::RequestDeclined,
            Some(body),
        )
        .await
    }

    /// `id`, or the project it was merged into (a local project adopted into an existing one).
    async fn live_project(&self, id: ProjectId) -> Result<ProjectId, TaskError> {
        Ok(self.store.get_project(id).await?.map_or(id, |p| p.id))
    }

    /// Number of child edges from the root to `id`.
    async fn task_depth(&self, id: TaskId) -> Result<u32, TaskError> {
        let mut depth = 0u32;
        let mut current = Some(id);
        while let Some(task) = current {
            let row = self
                .store
                .get_task(task)
                .await?
                .ok_or(TaskError::NotFound)?;
            current = row.parent_id;
            if current.is_some() {
                depth = depth.saturating_add(1);
            }
        }
        Ok(depth)
    }

    async fn insert(
        &self,
        by: Caller<'_>,
        mut new: NewTask,
        reply_to: Option<MessageId>,
        request: Option<RequestRow>,
        source_ref: Option<ExternalRefDraft>,
    ) -> Result<Inserted, TaskError> {
        if matches!(by, Caller::Agent(_)) && new.priority == Some(Priority::Urgent) {
            return Err(TaskError::UrgentHumanOnly);
        }
        check_expected_prs(new.expected_prs)?;
        new.project_id = self.live_project(new.project_id).await?;
        for p in &mut new.extra_projects {
            *p = self.live_project(*p).await?;
        }
        check_body(&new.body)?;
        check_subject("title", &new.title)?;
        check_eligibility(&new.eligibility)?;
        new.estimate = new.estimate.check()?;
        new.docs = check_docs(&new.docs)?;
        let mut blockers: Vec<TaskId> = Vec::with_capacity(new.blocked_by.len());
        for b in &new.blocked_by {
            if !blockers.contains(b) {
                blockers.push(*b);
            }
        }
        if blockers.len() > MAX_LINKS as usize {
            return Err(TaskError::InvalidField {
                field: "blocked_by",
                reason: "at most 20 tasks",
            });
        }
        for b in &blockers {
            let Some(blocker) = self.store.get_task(*b).await? else {
                return Err(TaskError::UnknownLinkTarget(*b));
            };
            if self.store.task_links(blocker.id).await?.len() >= MAX_LINKS as usize {
                return Err(TaskError::TooManyLinks(blocker.id));
            }
        }
        new.blocked_by = blockers;
        let blocked = self
            .resolve_blockers(new.project_id, &new.blocked_by, new.blocked_until)
            .await?;
        // The plan gate the caller asked for, else the project's default. A step subtask its
        // parent's holder creates under the covering rule needs no plan of its own (decided
        // below, once the parent is read); this is the value it falls back to when the store
        // finds the cover gone under its lock.
        let asked_plan = new.requires_plan;
        let project_settings =
            crate::service::settings::effective(&*self.store, Some(new.project_id)).await?;
        let project_default = asked_plan.unwrap_or_else(|| project_settings.require_plan_default());
        let task_nesting_limit = project_settings.task_nesting_limit();
        let uncovered_plan = self.lifecycle.requires_plan(
            new.project_id,
            &crate::service::lifecycle::PlanGateInput::new(asked_plan, project_default),
        );
        let lease_ttl = match new.lease_ttl {
            Some(d) if d < Duration::SECOND => return Err(TaskError::InvalidLeaseTtl),
            Some(d) => Some(Duration::seconds(d.whole_seconds())),
            None => None,
        };
        if new.parent_id.is_some() && !new.extra_projects.is_empty() {
            return Err(TaskError::ChildExtraProjects);
        }
        // Where the task goes is decided from a snapshot and re-decided by the store under its
        // lock: a running parent with its own work takes a new parent above it instead
        // (`TaskInsert::ParentRunning`), and the loop then goes through `insert_above`.
        let mut attempts = 0;
        loop {
            attempts += 1;
            let mut placement = Placement::AsAsked;
            let mut parent = None;
            if let Some(asked) = new.parent_id {
                let mut p = self
                    .store
                    .get_task(asked)
                    .await?
                    .ok_or(TaskError::NotFound)?;
                if request.is_none()
                    && RUNNING.contains(&p.status)
                    && let Some(above) = p.parent_id
                    && self.has_inserted_parent(p.id).await?
                {
                    // A parent was already put above it: later subtasks go there too. (That
                    // parent never gets one of its own: it always has subtasks.)
                    let up = self
                        .store
                        .get_task(above)
                        .await?
                        .ok_or(TaskError::NotFound)?;
                    placement = Placement::Beside {
                        parent: above,
                        beside: p.id,
                    };
                    p = up;
                }
                match self.check_child_of(&p, new.project_id).await {
                    // `p` was read before its projects: if a parent was put above it in
                    // between, they went up with it and this snapshot is stale. Decide again
                    // from a fresh read rather than refuse (the store re-checks the project
                    // under its lock either way).
                    Err(TaskError::ChildProjectMismatch)
                        if attempts <= MAX_GUARD_RETRIES && self.moved_since(&p).await? =>
                    {
                        continue;
                    }
                    checked => checked?,
                }
                if matches!(&by, Caller::Agent(_))
                    && self.task_depth(p.id).await? >= task_nesting_limit
                {
                    return Err(TaskError::TaskNestingLimit(task_nesting_limit));
                }
                // Nothing started sits under a backlog parent (or one sent to be planned
                // only, which returns there): its subtasks are parked too.
                if p.status == TaskStatus::Backlog || (p.plan_only && p.status == TaskStatus::Open)
                {
                    new.backlog = true;
                }
                parent = Some(p);
            }
            // What routes the task once it is written (spec "Trigger rules"): the human's Start
            // now, or the covering rule for a child its parent's holder (the coordinator)
            // creates under a sanctioned task past its plan gate. Work requests route
            // themselves; anything else, including another agent's child of a sanctioned task,
            // is pull-only.
            let mut trigger = match (&request, by, &parent) {
                (Some(_), _, _) => None,
                // A backlog task waits for the human's Start: nothing routes it.
                (None, _, _) if new.backlog => None,
                (None, Caller::Human, _) => new.start_now.then_some(WakeTrigger::StartNow),
                (None, Caller::Agent(r), Some(p)) if covers_children(p, r) => {
                    Some(WakeTrigger::ChildOfSanctioned)
                }
                (None, Caller::Agent(_), _) => None,
            };
            new.requires_plan = Some(match (asked_plan, trigger) {
                (None, Some(WakeTrigger::ChildOfSanctioned)) => false,
                _ => uncovered_plan,
            });
            let now = self.clock.now();
            let (kind, importance) = match &request {
                Some(r) => (TaskEventKind::RequestCreated, r.importance),
                None => (TaskEventKind::Created, Importance::Normal),
            };
            let mut task = self.new_task(by, &new, parent.as_ref().map(|p| p.id), lease_ttl);
            // A child is not a new request: it sits where its parent sits in a chain.
            if let Some(p) = &parent {
                task.request_depth = p.request_depth;
                task.request_chain = p.request_chain.clone();
            }
            task.sanctioned = trigger.is_some();
            let admission = request
                .as_ref()
                .map(|r| (r.admission, r.project_key.clone()));
            if let Some(r) = request.clone() {
                task.status = r.status;
                task.sanctioned = r.sanctioned;
                task.request_depth = r.lineage.depth;
                task.origin_task_id = r.lineage.origin;
                task.request_chain = r.lineage.chain;
                task.request_dedupe_key = Some(r.dedupe_key);
            }
            let event = self.event(
                task.id,
                by.actor(),
                kind,
                None,
                new.estimate.created_payload(),
            );
            let mut first = first_message(&task, reply_to);
            first.importance = importance;
            // The covering rule was read from a snapshot; the store re-checks it under the
            // insert's lock and writes the child pull-only if the parent was released,
            // cancelled or re-gated in between.
            let cover = match (trigger, by) {
                (Some(WakeTrigger::ChildOfSanctioned), Caller::Agent(r)) => Some(Cover {
                    session: r.session.id,
                    uncovered_requires_plan: uncovered_plan,
                }),
                _ => None,
            };
            let written = match admission {
                None => {
                    let result = if let Some(source_ref) = source_ref.as_ref() {
                        self.store
                            .insert_task_with_source(
                                &task,
                                &new.extra_projects,
                                cover,
                                by.token(),
                                &event,
                                &first,
                                &blocked,
                                source_ref,
                            )
                            .await
                    } else {
                        self.store
                            .insert_task(
                                &task,
                                &new.extra_projects,
                                cover,
                                by.token(),
                                &event,
                                &first,
                                &blocked,
                            )
                            .await
                    }
                    .map_err(link_cap)?;
                    match result {
                        TaskInsert::Inserted { sanctioned } => {
                            if let Some(c) = cover
                                && !sanctioned
                            {
                                task.sanctioned = false;
                                task.requires_plan = c.uncovered_requires_plan;
                                trigger = None;
                            }
                            true
                        }
                        TaskInsert::ParentPlanning => false,
                        // The parent went to the backlog after the snapshot: decide again
                        // (the next round parks the subtask too).
                        TaskInsert::ParentBacklog => {
                            if attempts > MAX_GUARD_RETRIES {
                                return Err(TaskError::ParentChanged);
                            }
                            continue;
                        }
                        TaskInsert::ProjectMismatch => {
                            // The parent changed after the snapshot check (it was moved under a
                            // new parent and its projects went up with it): decide again.
                            if attempts > MAX_GUARD_RETRIES {
                                return Err(TaskError::ChildProjectMismatch);
                            }
                            continue;
                        }
                        TaskInsert::ParentRunning => {
                            // The parent is running and already has work of its own: put a new
                            // parent above it (or, if one is there now, decide again).
                            let running = self
                                .store
                                .get_task(task.parent_id.expect("only a child is re-placed"))
                                .await?
                                .ok_or(TaskError::NotFound)?;
                            if attempts > MAX_GUARD_RETRIES {
                                return Err(TaskError::ParentChanged);
                            }
                            if !RUNNING.contains(&running.status) {
                                continue;
                            }
                            // Another caller put a parent above it after this one read it: the
                            // next round places the subtask under that parent, beside it (the
                            // parent spans the running task's projects now, it does not).
                            if running.parent_id.is_some()
                                && self.has_inserted_parent(running.id).await?
                            {
                                continue;
                            }
                            // A subtask of a parent must be in its single project; a top-level
                            // new parent spans the subtask's project instead.
                            if running.parent_id.is_some() && running.project_id != new.project_id {
                                return Err(TaskError::ChildProjectMismatch);
                            }
                            if let Some(created) = self
                                .insert_above(
                                    by,
                                    &new,
                                    &blocked,
                                    &running,
                                    task_nesting_limit,
                                    Above {
                                        lease_ttl,
                                        reply_to,
                                        cover,
                                        trigger,
                                    },
                                )
                                .await?
                            {
                                return Ok(Inserted::New(created));
                            }
                            // The guard missed (the task changed meanwhile): decide again.
                            continue;
                        }
                        TaskInsert::ExistingSource(id) => {
                            let existing =
                                self.store.get_task(id).await?.ok_or(TaskError::NotFound)?;
                            return Ok(Inserted::Existing(existing));
                        }
                        TaskInsert::SourceCapped => return Err(TaskError::SourceCapped),
                        TaskInsert::TooDeep => {
                            return Err(TaskError::TaskNestingLimit(task_nesting_limit));
                        }
                    }
                }
                Some((admit, project_key)) => match self
                    .store
                    .insert_request(&task, by.token(), &event, &first, &admit)
                    .await?
                {
                    RequestInsert::Inserted => true,
                    RequestInsert::ParentPlanning => false,
                    RequestInsert::ParentBacklog => return Err(TaskError::ParentInBacklog),
                    RequestInsert::Existing(existing) => {
                        return Ok(Inserted::Existing(*existing));
                    }
                    RequestInsert::TooMany { oldest } => {
                        return Err(GuardError::TooMany {
                            minutes: minutes_until(oldest + REQUEST_RATE_WINDOW, now),
                        }
                        .into());
                    }
                    RequestInsert::ProjectFull => {
                        return Err(GuardError::ProjectFull(project_key).into());
                    }
                },
            };
            if !written {
                let parent = task.parent_id.expect("only a child insert is refused");
                let state = self
                    .store
                    .get_task(parent)
                    .await?
                    .map_or(PlanState::Drafting, |p| p.plan_state);
                return Err(TaskError::PlanNotApproved(state));
            }
            self.changed(&task, kind).await;
            // A task its blockers gate is neither routed nor announced: it is announced when
            // its last blocker is satisfied.
            let gated = self.gated(&task, &new.blocked_by).await;
            if task.status == TaskStatus::Backlog {
                // Parked: no new-task wake, no route, whatever `work.wake_on_new_task` says.
            } else if let Some(trigger) = trigger.filter(|_| !gated) {
                self.route(&task, trigger, by.actor().ids().0).await;
            } else if request.is_none() && !gated {
                self.announce(&task, by).await;
            }
            return Ok(Inserted::New(Created { task, placement }));
        }
    }

    /// The rules for a new subtask of `parent` in `project`: the parent is not planning (the
    /// plan gate) and the project is the parent's or one it spans.
    async fn check_child_of(&self, parent: &Task, project: ProjectId) -> Result<(), TaskError> {
        if parent.status == TaskStatus::Planning {
            return Err(TaskError::PlanNotApproved(parent.plan_state));
        }
        // Read after `parent`: a task's projects are only taken away when a parent is put
        // above it (they move up with it), which also sets its `parent_id`, so a caller that
        // sees a mismatch checks `moved_since` before trusting it. The store re-checks the
        // project and the parent's status under its lock.
        if parent.project_id != project
            && !self
                .store
                .task_projects(parent.id)
                .await?
                .contains(&project)
        {
            return Err(TaskError::ChildProjectMismatch);
        }
        Ok(())
    }

    /// Whether `seen`, as read earlier, has since been moved under a new parent (its
    /// `parent_id` changed), which also moves its participating projects up.
    async fn moved_since(&self, seen: &Task) -> Result<bool, TaskError> {
        Ok(self
            .store
            .get_task(seen.id)
            .await?
            .is_some_and(|now| now.parent_id != seen.parent_id))
    }

    /// Whether a parent was ever put above `id` by `insert_above` (its parent never changes
    /// afterwards: moving a subtask is not supported).
    async fn has_inserted_parent(&self, id: TaskId) -> Result<bool, TaskError> {
        Ok(!self
            .store
            .task_events_page(id, Some(TaskEventKind::MovedUnderNewParent), None, 1)
            .await?
            .is_empty())
    }

    /// An open, unowned, pull-only task from `new`, created now by `by`, under `parent`.
    fn new_task(
        &self,
        by: Caller<'_>,
        new: &NewTask,
        parent: Option<TaskId>,
        lease_ttl: Option<Duration>,
    ) -> Task {
        let now = self.clock.now();
        Task {
            id: TaskId::new(),
            project_id: new.project_id,
            parent_id: parent,
            title: new.title.clone(),
            body: new.body.clone(),
            status: if new.backlog {
                TaskStatus::Backlog
            } else {
                TaskStatus::Open
            },
            owner_session_id: None,
            owner_agent_id: None,
            lease_expires_at: None,
            lease_epoch: 0,
            lease_ttl,
            eligibility: new.eligibility.clone(),
            created_by: by.actor(),
            created_at: now,
            updated_at: now,
            done_at: None,
            acked_at: None,
            version: 0,
            expected_prs: new.expected_prs,
            requires_plan: new.requires_plan.unwrap_or(false),
            plan_state: PlanState::None,
            block: None,
            delivery_stage: None,
            sanctioned: false,
            request_depth: 0,
            origin_task_id: None,
            request_chain: Vec::new(),
            request_dedupe_key: None,
            rank: None,
            plan_only: false,
            docs: new.docs.clone(),
            priority: new.priority.unwrap_or_default(),
            size: new.estimate.size_or_default(),
            requirements: new.estimate.checked_requirements(),
        }
    }

    /// Whether anyone but `task`'s creator replaced its title or body (an `edited` event
    /// carrying the previous value, by a different author).
    async fn rewritten_by_other(&self, task: &Task) -> Result<bool, TaskError> {
        let same = |a: Actor, b: Actor| match (a, b) {
            (Actor::Human, Actor::Human) => true,
            (Actor::Agent(x, _), Actor::Agent(y, _)) => x == y,
            _ => false,
        };
        Ok(self.store.task_events(task.id).await?.iter().any(|e| {
            e.kind == TaskEventKind::Edited
                && !same(e.actor, task.created_by)
                && e.payload.as_ref().is_some_and(|p| {
                    p.get("previous_title").is_some() || p.get("previous_body").is_some()
                })
        }))
    }

    /// Puts a new parent above the running task `running` and creates `new` under it, beside
    /// `running` (see `create_placed`). The new parent is held by `running`'s owner and
    /// session, and marked as one Axle created (`auto_parent`): once all its subtasks are done
    /// or cancelled it finishes on its own (`done`, `delivering` with a PR of its own short of
    /// the last stage, or `cancelled` when every subtask was), with a note listing each
    /// subtask's outcome, instead of moving to `review`. `None` when the store's guard missed.
    async fn insert_above(
        &self,
        by: Caller<'_>,
        new: &NewTask,
        blocked: &[(TaskId, DependUntil)],
        running: &Task,
        task_nesting_limit: u32,
        how: Above,
    ) -> Result<Option<Created>, TaskError> {
        if matches!(&by, Caller::Agent(_))
            && self.task_depth(running.id).await?.saturating_add(1) > task_nesting_limit
        {
            return Err(TaskError::TaskNestingLimit(task_nesting_limit));
        }
        let actor = by.actor();
        let now = self.clock.now();
        // The new parent stands for the running task's whole piece of work: its title, body
        // and projects, created on behalf of whoever created that task. The store makes it
        // claimed by the running task's holder.
        let mut parent = self.new_task(
            by,
            &NewTask {
                project_id: running.project_id,
                title: running.title.clone(),
                body: running.body.clone(),
                // The same work as the running task, so the same priority (the only place a
                // priority is copied).
                priority: Some(running.priority),
                ..NewTask::default()
            },
            running.parent_id,
            None,
        );
        // Credited to the running task's creator only while its title and body are that
        // creator's own text; once someone else rewrote either, to the session that holds
        // both (an agent), so copied text never reaches the human's trust frame.
        parent.created_by = if self.rewritten_by_other(running).await? {
            match (running.owner_agent_id, running.owner_session_id) {
                (Some(a), Some(s)) => Actor::Agent(a, s),
                _ => actor,
            }
        } else {
            running.created_by
        };
        let mut child = self.new_task(by, new, Some(parent.id), how.lease_ttl);
        child.sanctioned = how.trigger.is_some();
        let parent_event = self.event(
            parent.id,
            actor,
            TaskEventKind::Created,
            Some(format!(
                "created above {} when subtask {} was added to it",
                running.id, child.id
            )),
            Some(serde_json::json!({
                "above": running.id.to_string(),
                "subtask": child.id.to_string(),
                "previous_parent": running.parent_id.map(|p| p.to_string()),
            })),
        );
        let parent_claimed = self.event(
            parent.id,
            actor,
            TaskEventKind::Claimed,
            Some(format!("held with {}", running.id)),
            None,
        );
        let child_event = self.event(
            child.id,
            actor,
            TaskEventKind::Created,
            None,
            new.estimate.created_payload(),
        );
        let moved_event = self.event(
            running.id,
            actor,
            TaskEventKind::MovedUnderNewParent,
            Some(format!(
                "moved under new parent {}, next to new subtask {}",
                parent.id, child.id
            )),
            Some(serde_json::json!({
                "parent": parent.id.to_string(),
                "previous_parent": running.parent_id.map(|p| p.to_string()),
                "subtask": child.id.to_string(),
            })),
        );
        let note = Message {
            id: MessageId::new(),
            project_id: Some(parent.project_id),
            from: actor,
            to: Address::Task(parent.id),
            subject: Some("parent task created".to_string()),
            body: format!(
                "Axle created this parent task when a subtask was added to a task that was \
                 already in progress with work of its own. Both are now subtasks of this one, \
                 and this parent is held by the same session:\n\n\
                 - {} \"{}\" (moved here; it keeps its owner, lease and status)\n\
                 - {} \"{}\" (the new subtask)",
                running.id, running.title, child.id, child.title
            ),
            importance: Importance::Normal,
            task_id: Some(parent.id),
            reply_to: None,
            created_at: now,
            kind: MessageKind::System,
            options: Vec::new(),
        };
        // Not `first_message`: that would post the copied body as a plain message from the
        // parent's creator, which reads as human-typed when that is the human. A server note
        // naming and linking the running task carries no copied text.
        let parent_first = Message {
            id: MessageId::new(),
            project_id: Some(parent.project_id),
            from: actor,
            to: Address::Task(parent.id),
            subject: Some(parent.title.clone()),
            body: format!(
                "Parent task for {} \"{}\". Its description is that task's; read it there.",
                running.id, running.title
            ),
            importance: Importance::Normal,
            task_id: Some(parent.id),
            reply_to: None,
            created_at: parent.created_at,
            kind: MessageKind::System,
            options: Vec::new(),
        };
        let child_first = first_message(&child, how.reply_to);
        let req = InsertParentRequest {
            task: running.id,
            previous_parent: running.parent_id,
            parent: &parent,
            parent_lease_until: now + self.lease_ttl(),
            child: &child,
            cover: how.cover,
            token: by.token(),
            parent_event: &parent_event,
            parent_claimed: &parent_claimed,
            child_event: &child_event,
            child_blocked_by: blocked,
            moved_event: &moved_event,
            parent_first: &parent_first,
            child_first: &child_first,
            note: &note,
        };
        let Some(ParentInserted {
            parent,
            moved,
            child,
            note,
        }) = self
            .store
            .insert_parent_above(&req)
            .await
            .map_err(link_cap)?
        else {
            return Ok(None);
        };
        self.changed(&parent, TaskEventKind::Created).await;
        self.changed(&moved, TaskEventKind::MovedUnderNewParent)
            .await;
        self.changed(&child, TaskEventKind::Created).await;
        if let Some(g) = parent.parent_id {
            match self.store.get_task(g).await {
                Ok(Some(g)) => self.changed(&g, TaskEventKind::MovedUnderNewParent).await,
                Ok(None) => {}
                Err(e) => eprintln!("axl: failed to read parent task {g}: {e}"),
            }
        }
        self.message_created(&note).await;
        let gated = self.gated(&child, &new.blocked_by).await;
        if child.status == TaskStatus::Backlog {
            // Parked: nothing routes or announces it.
        } else if child.sanctioned
            && !gated
            && let Some(trigger) = how.trigger
        {
            self.route(&child, trigger, actor.ids().0).await;
        } else if !gated {
            self.announce(&child, by).await;
        }
        Ok(Some(Created {
            task: child,
            placement: Placement::NewParent {
                parent,
                beside: moved,
            },
        }))
    }

    pub async fn claim(&self, caller: &Resolved, id: TaskId) -> Result<ClaimOutcome, TaskError> {
        let req = self.claim_request(caller);
        let attempt = self.store.claim_task(id, &req).await?;
        let Some(previous) = attempt.previous else {
            return Ok(ClaimOutcome::NotFound);
        };
        Ok(match attempt.claimed {
            Some(task) => {
                self.changed(&task, claim_event(&previous, &req).kind).await;
                self.end_wakes(&task, caller).await;
                ClaimOutcome::Claimed(task)
            }
            None => match (previous.status, previous.owner_agent_id) {
                (s @ (TaskStatus::Done | TaskStatus::Cancelled), _) => ClaimOutcome::Closed(s),
                (TaskStatus::Requested, _) => ClaimOutcome::AwaitingApproval,
                (TaskStatus::Backlog, _) => ClaimOutcome::InBacklog,
                _ if !attempt.eligible => ClaimOutcome::NotEligible,
                _ if attempt.reserved_by.is_some() => {
                    let (run, node) = attempt.reserved_by.clone().unwrap_or_default();
                    return Err(TaskError::ReservedByFleet {
                        run: crate::store::run_short(run),
                        node,
                    });
                }
                // Open work, or a lapsed claim, that its blockers gate (read under the lock).
                (status, _)
                    if !attempt.blocked_by.is_empty()
                        && (status == TaskStatus::Open
                            || (matches!(status, TaskStatus::Claimed | TaskStatus::Planning)
                                && previous.lease_expires_at.is_some_and(|t| t < req.now))) =>
                {
                    return Err(TaskError::Blocked {
                        by: attempt.blocked_by.iter().map(|b| short_id(b.id)).collect(),
                    });
                }
                (_, Some(by)) => ClaimOutcome::AlreadyOwned {
                    by,
                    until: previous.lease_expires_at,
                },
                // An eligible open task always matches the guard; only a corrupt row lands here.
                (status, None) => {
                    return Err(StoreError::Corrupt(format!(
                        "task {id} is {status} without an owner"
                    ))
                    .into());
                }
            },
        })
    }

    /// Claims the open task in `project` the caller is eligible for with the highest priority,
    /// then the human's rank (`Task::rank`), oldest first among equals.
    pub async fn claim_next(
        &self,
        caller: &Resolved,
        project: ProjectId,
    ) -> Result<Option<Task>, TaskError> {
        let task = self
            .store
            .claim_next_task(project, &self.claim_request(caller))
            .await?;
        if let Some(task) = &task {
            self.changed(task, TaskEventKind::Claimed).await;
            self.end_wakes(task, caller).await;
        }
        Ok(task)
    }

    /// `task_claim next`: [`Self::claim_next`] with the subscription gate. A caller whose
    /// account is at `project`'s `work.autonomy_limit_percent` ([`Self::over_limit`]) is
    /// refused before anything is claimed when `work.claim_over_limit` is `refuse`, else
    /// claims as before and gets the warning back.
    pub async fn claim_next_within_limit(
        &self,
        caller: &Resolved,
        project: ProjectId,
    ) -> Result<(Option<Task>, Option<OverLimit>), TaskError> {
        let settings = crate::service::settings::effective(&*self.store, Some(project)).await?;
        let over = self
            .over_limit_at(caller, settings.autonomy().limit_percent)
            .await?;
        if let Some(over) = over
            && settings.claim_over_limit_refuses()
        {
            return Err(TaskError::OverLimit(over));
        }
        Ok((self.claim_next(caller, project).await?, over))
    }

    /// Whether the caller's subscription account is at `project`'s
    /// `work.autonomy_limit_percent`. Fails open: an API-key session, an unknown account or
    /// no usable reading is never over.
    pub async fn over_limit(
        &self,
        caller: &Resolved,
        project: ProjectId,
    ) -> Result<Option<OverLimit>, TaskError> {
        let settings = crate::service::settings::effective(&*self.store, Some(project)).await?;
        self.over_limit_at(caller, settings.autonomy().limit_percent)
            .await
    }

    async fn over_limit_at(
        &self,
        caller: &Resolved,
        limit_percent: u32,
    ) -> Result<Option<OverLimit>, TaskError> {
        let Some(wake) = &self.wake else {
            return Ok(None);
        };
        let headroom = wake
            .session_headroom(&caller.agent, &caller.session)
            .await?;
        Ok(headroom
            .filter(|h| capacity::over_limit(Some(*h), limit_percent))
            .map(|h| OverLimit {
                used_percent: h.used,
                limit_percent,
            }))
    }

    /// The tasks `claim_next` would choose from in `project`, highest priority first,
    /// then oldest (at most `limit`), and how many there are. Read only: claims and wakes nothing.
    pub async fn claimable(
        &self,
        caller: &Resolved,
        project: ProjectId,
        limit: u32,
    ) -> Result<crate::store::Claimable, TaskError> {
        let req = self.claim_request(caller);
        Ok(self
            .store
            .claimable_tasks(project, &req.claimant, req.now, limit)
            .await?)
    }

    /// Explicitly extends the caller's lease on a `claimed` task to `now + ttl` (the task's
    /// own TTL, else the server's).
    /// A `planning` task renews too, except while its plan waits on the human: that lease
    /// does not run, so renewing it is a successful no-op.
    pub async fn renew(&self, caller: &Resolved, id: TaskId) -> Result<Task, TaskError> {
        self.recover_lapsed_owner(caller, id, &[TaskStatus::Claimed, TaskStatus::Planning])
            .await?;
        // A task's TTL never changes after creation, so reading it outside the write is safe.
        let task = self.store.get_task(id).await?.ok_or(TaskError::NotFound)?;
        if task.status == TaskStatus::Planning
            && task.plan_state == PlanState::Submitted
            && task.owner_session_id == Some(caller.session.id)
        {
            return Ok(task);
        }
        let until = self.clock.now() + task.lease_ttl.unwrap_or(self.lease_ttl());
        self.guarded(
            caller,
            id,
            Guarded {
                from: &[TaskStatus::Claimed, TaskStatus::Planning],
                target: TaskStatus::Claimed,
                to: None,
                lease: LeaseUpdate::Set(until),
                lease_epoch: Some(task.lease_epoch),
                plan_from: Some(&LEASED_PLAN_STATES),
                ..Guarded::new(TaskEventKind::Renewed)
            },
        )
        .await
    }

    /// The owner submits (or resubmits) the plan of a `planning` task: it is stored as a `plan`
    /// message in the thread addressed to the human, the plan state becomes `submitted` and the
    /// lease stops running until the human decides. One transaction.
    ///
    /// `options` are the paths the plan offers, each a one-click approval in the UI: an
    /// explicit set (checked like quick replies) wins; without one (or with an empty one) they
    /// are read from the plan text by `plan_options`.
    pub async fn propose_plan(
        &self,
        caller: &Resolved,
        id: TaskId,
        plan: String,
        options: Option<Vec<String>>,
    ) -> Result<(Task, Message), TaskError> {
        self.propose_plan_on(caller, id, plan, options, None, Vec::new())
            .await
    }

    /// `propose_plan`, recording the `model` the plan was written on (`work.planning_model`)
    /// and its acceptance `specs` in the `plan_submitted` event's payload as
    /// `{"plan": <message id>, "model": …, "specs": […]}`. A blank model is not recorded; a
    /// plan without one is accepted (the UI flags it). A new plan replaces the specs.
    pub async fn propose_plan_on(
        &self,
        caller: &Resolved,
        id: TaskId,
        plan: String,
        options: Option<Vec<String>>,
        model: Option<String>,
        specs: Vec<crate::service::specs::Spec>,
    ) -> Result<(Task, Message), TaskError> {
        self.submit_plan(caller, id, plan, options, model, specs, None, Vec::new())
            .await
            .map(|(task, message, _)| (task, message))
    }

    /// `propose_plan_on`, with the planner's optional `auto_reason` (`auto`). Under `work.plan_auto_approve` other than
    /// `off`, an eligible submission (see `service::plan_auto`) is queued for approval when
    /// its veto window ends, in the same transaction as the plan; `immediate` decides it
    /// right after the commit. Returns what happened to the request.
    ///
    /// On a `claimed` task with an approved plan it proposes a spec change instead
    /// (`propose_spec_change`): `plan` is the reason and `specs` the full new list.
    ///
    /// `order` is a reprioritize plan's proposed order (`rank::OrderItem`, top first; empty:
    /// none), checked by `check_order` and stored in the payload as `order`. Approving the
    /// plan applies it. Refused with `auto` (a reorder always needs the owner) and on the
    /// spec-change path.
    #[allow(clippy::too_many_arguments)]
    pub async fn propose_plan_auto(
        &self,
        caller: &Resolved,
        id: TaskId,
        plan: String,
        options: Option<Vec<String>>,
        model: Option<String>,
        specs: Vec<crate::service::specs::Spec>,
        auto: Option<String>,
        order: Vec<crate::service::rank::OrderItem>,
    ) -> Result<Proposal, TaskError> {
        let task = self.store.get_task(id).await?.ok_or(TaskError::NotFound)?;
        if task.status == TaskStatus::Claimed && task.plan_state == PlanState::Approved {
            if !order.is_empty() {
                return Err(TaskError::InvalidOrder(
                    "an order goes with a plan, not with a spec change".into(),
                ));
            }
            let (task, proposal) = self.propose_spec_change(caller, id, plan, specs).await?;
            return Ok(Proposal::SpecChange { task, proposal });
        }
        let (task, message, auto) = self
            .submit_plan(caller, id, plan, options, model, specs, auto, order)
            .await?;
        Ok(Proposal::Plan {
            task,
            message,
            auto,
        })
    }

    /// The plan path of `propose_plan_auto`: a `planning` task's plan, or the first plan of a
    /// `claimed` task without an approved one, which moves it to `planning`.
    #[allow(clippy::too_many_arguments)]
    async fn submit_plan(
        &self,
        caller: &Resolved,
        id: TaskId,
        plan: String,
        options: Option<Vec<String>>,
        model: Option<String>,
        specs: Vec<crate::service::specs::Spec>,
        auto: Option<String>,
        order: Vec<crate::service::rank::OrderItem>,
    ) -> Result<(Task, Message, PlanAutoState), TaskError> {
        if !order.is_empty() && auto.is_some() {
            return Err(TaskError::InvalidOrder(
                "a reorder always needs the owner: submit it without auto_ok or auto_reason".into(),
            ));
        }
        if plan.trim().is_empty() {
            return Err(TaskError::EmptyPlan);
        }
        check_body(&plan)?;
        let model = model
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty());
        if model
            .as_deref()
            .is_some_and(|m| m.chars().count() > 100 || m.chars().any(char::is_control))
        {
            return Err(TaskError::InvalidField {
                field: "model",
                reason: "at most 100 characters, one line",
            });
        }
        let specs = crate::service::specs::validate(specs).map_err(TaskError::InvalidSpecs)?;
        let options = match options.filter(|o| !o.is_empty()) {
            Some(explicit) => crate::service::messages::check_options(&explicit)?,
            None => crate::service::messages::plan_options(&plan),
        };
        let task = self.store.get_task(id).await?.ok_or(TaskError::NotFound)?;
        let order = if order.is_empty() {
            Vec::new()
        } else {
            self.check_order(&task, order).await?
        };
        // A claimed task without an approved plan submits its first one and goes to planning.
        let from_claimed = task.status == TaskStatus::Claimed;
        let message_id = MessageId::new();
        let offer = self
            .plan_auto_offer(
                caller,
                &task,
                message_id,
                &plan,
                &options,
                &specs,
                auto,
                !order.is_empty(),
            )
            .await?;
        let message = Message {
            id: message_id,
            project_id: Some(task.project_id),
            from: actor_of(caller),
            to: Address::Human,
            subject: Some(offer.subject(&task.title)),
            body: plan,
            importance: Importance::High,
            task_id: Some(id),
            reply_to: None,
            created_at: self.clock.now(),
            kind: MessageKind::Plan,
            options,
        };
        let done = self
            .guarded(
                caller,
                id,
                Guarded {
                    from: if from_claimed {
                        &[TaskStatus::Claimed]
                    } else {
                        &[TaskStatus::Planning]
                    },
                    target: TaskStatus::Planning,
                    to: from_claimed.then_some(TaskStatus::Planning),
                    lease: LeaseUpdate::Clear,
                    plan_from: from_claimed.then_some(&UNAPPROVED_PLAN_STATES[..]),
                    plan_to: Some(PlanState::Submitted),
                    message: Some(message.clone()),
                    archive_plans: true,
                    lease_epoch: Some(task.lease_epoch),
                    payload: (model.is_some()
                        || !specs.is_empty()
                        || !order.is_empty()
                        || offer.evidence.is_some())
                    .then(|| {
                        let mut p = serde_json::json!({"plan": message.id});
                        if let Some(m) = model {
                            p["model"] = m.into();
                        }
                        if !specs.is_empty() {
                            p["specs"] = serde_json::json!(specs);
                        }
                        if !order.is_empty() {
                            p["order"] = serde_json::json!(order);
                        }
                        if let Some(e) = &offer.evidence {
                            p["auto"] = e.clone();
                        }
                        p
                    }),
                    effect: offer.effect.clone(),
                    ..Guarded::new(TaskEventKind::PlanSubmitted)
                },
            )
            .await;
        match done {
            Ok(task) => {
                self.message_created(&message).await;
                let (task, state) = self.after_plan_offer(task, &offer).await;
                Ok((task, message, state))
            }
            Err(TaskError::InvalidTransition { from, .. }) => Err(TaskError::NotPlanning(from)),
            // A claimed task whose plan was approved meanwhile: a spec change, not a plan.
            Err(TaskError::PlanNotApproved(PlanState::Approved)) if from_claimed => {
                Err(TaskError::NotPlanning(TaskStatus::Claimed))
            }
            Err(e) => Err(e),
        }
    }

    /// The holder of a `claimed` task with an approved plan proposes new acceptance specs:
    /// `specs` is the full new list (validated, at least one, and different from the approved
    /// ones), `reason` says why. Recorded as a `spec_change_proposed` event; the task stays
    /// claimed and keeps its lease, and the approved specs hold until the human decides
    /// (`decide_spec_change`). A newer proposal replaces a pending one. Only the holder may
    /// propose (`NotOwner` otherwise). Returns the task and the proposal event.
    pub async fn propose_spec_change(
        &self,
        caller: &Resolved,
        id: TaskId,
        reason: String,
        specs: Vec<crate::service::specs::Spec>,
    ) -> Result<(Task, TaskEvent), TaskError> {
        if reason.trim().is_empty() {
            return Err(TaskError::EmptyPlan);
        }
        check_body(&reason)?;
        let specs = crate::service::specs::validate(specs).map_err(TaskError::InvalidSpecs)?;
        if specs.is_empty() {
            return Err(TaskError::InvalidSpecs(
                "a spec change lists the full new set of specs".into(),
            ));
        }
        // Only the holder reads the history: anyone else gets the guard's own refusal.
        let task = self.store.get_task(id).await?.ok_or(TaskError::NotFound)?;
        if task.owner_session_id != Some(caller.session.id) {
            self.explain_miss(
                id,
                caller.session.id,
                &[TaskStatus::Claimed],
                TaskStatus::Claimed,
                Some(&[PlanState::Approved]),
            )
            .await?;
        }
        let events = self.store.task_events(id).await?;
        let approved = crate::service::specs::approved(&events)
            .map(crate::service::specs::of)
            .unwrap_or_default();
        if crate::service::specs::diff(&approved, &specs).is_empty() {
            return Err(TaskError::InvalidSpecs(
                "these are the approved specs; change at least one".into(),
            ));
        }
        let task = self
            .guarded(
                caller,
                id,
                Guarded {
                    from: &[TaskStatus::Claimed],
                    target: TaskStatus::Claimed,
                    plan_from: Some(&[PlanState::Approved]),
                    note: Some(format!("spec change proposed: {} specs", specs.len())),
                    payload: Some(serde_json::json!({
                        "specs": specs,
                        "reason": reason.trim(),
                    })),
                    ..Guarded::new(TaskEventKind::SpecChangeProposed)
                },
            )
            .await?;
        let events = self.store.task_events(id).await?;
        let proposal = crate::service::specs::pending_change(&events)
            .cloned()
            .ok_or(TaskError::SpecChangeStale)?;
        Ok((task, proposal))
    }

    /// The human approves or rejects the pending spec change `proposal` (the
    /// `spec_change_proposed` event's id, the one they read), with an optional `note`.
    /// Refused with `SpecChangeStale` when it is no longer the pending one. Records the
    /// decision, tells the holder in the thread and wakes it. The task stays claimed.
    pub async fn decide_spec_change(
        &self,
        id: TaskId,
        proposal: Uuid,
        approve: bool,
        note: Option<&str>,
    ) -> Result<Task, TaskError> {
        let note = note.map(str::trim).filter(|n| !n.is_empty());
        if let Some(n) = note {
            check_body(n)?;
        }
        let task = self.store.get_task(id).await?.ok_or(TaskError::NotFound)?;
        let events = self.store.task_events(id).await?;
        if crate::service::specs::pending_change(&events).map(|e| e.id) != Some(proposal) {
            return Err(TaskError::SpecChangeStale);
        }
        let owner = task.owner_session_id.ok_or(TaskError::SpecChangeStale)?;
        let mut body = if approve {
            format!(
                "The human approved your spec change for \"{}\". The new specs are the approved \
                 ones now: make them pass.",
                task.title
            )
        } else {
            format!(
                "The human rejected your spec change for \"{}\". The approved specs stay as they \
                 were: keep working to them.",
                task.title
            )
        };
        if let Some(n) = note {
            body.push_str(&format!("\n\nTheir note: {n}"));
        }
        let now = self.clock.now();
        let message = Message {
            id: MessageId::new(),
            project_id: Some(task.project_id),
            from: Actor::Human,
            to: Address::Session(owner),
            subject: Some(
                if approve {
                    "spec change approved"
                } else {
                    "spec change rejected"
                }
                .into(),
            ),
            body,
            importance: Importance::High,
            task_id: Some(id),
            reply_to: None,
            created_at: now,
            kind: MessageKind::System,
            options: Vec::new(),
        };
        let req = TransitionRequest {
            end_live_run: false,
            task: id,
            from: vec![TaskStatus::Claimed],
            to: None,
            owner: Some(owner),
            lease: LeaseUpdate::Keep,
            clear_owner: false,
            now,
            token: None,
            event: self.event(
                id,
                Actor::Human,
                if approve {
                    TaskEventKind::SpecChangeApproved
                } else {
                    TaskEventKind::SpecChangeRejected
                },
                note.map(str::to_string),
                Some(serde_json::json!({ "proposal": proposal })),
            ),
            plan_from: Some(vec![PlanState::Approved]),
            plan_to: None,
            message: Some(message.clone()),
            latest_plan: None,
            archive_plans: false,
            block: None,
            unblock: None,
            lease_epoch: None,
            // The version read before the history: every proposal and every decision is a
            // transition that bumps it, so a proposal or a second decision committed after that
            // read makes this miss (stale) atomically.
            version: Some(task.version),
            sanctioned: None,
            plan_only: None,
        };
        let Some(done) = self.store.transition_task(&req).await? else {
            return Err(TaskError::SpecChangeStale);
        };
        self.after_transition(&done, &req.event, None).await;
        self.message_created(&message).await;
        self.wake_owner(&done.task, WakeTrigger::HumanDecision)
            .await;
        Ok(done.task)
    }

    /// The human approves the submitted plan `plan` (the one they read): `planning → claimed`
    /// with a fresh lease, and a system message tells the owner's session to go ahead. Refused
    /// with `PlanChanged` when a newer plan has been submitted since.
    pub async fn approve_plan(&self, id: TaskId, plan: MessageId) -> Result<Task, TaskError> {
        self.approve_plan_with(id, plan, None).await
    }

    /// `approve_plan`, recording the human's `choice` (a quick reply to the plan's options,
    /// with any note) as the approval's note and telling the owner which it was.
    pub async fn approve_plan_with(
        &self,
        id: TaskId,
        plan: MessageId,
        choice: Option<&str>,
    ) -> Result<Task, TaskError> {
        let choice = choice.map(str::trim).filter(|c| !c.is_empty());
        if let Some(c) = choice {
            check_body(c)?;
        }
        let task = self.store.get_task(id).await?.ok_or(TaskError::NotFound)?;
        let until = self.clock.now() + task.lease_ttl.unwrap_or(self.lease_ttl());
        let order = self.plan_order(id, plan).await?;
        // The order's target state, fixed now and recorded with the approval: applying it
        // (again, after a partial failure) writes the same absolute values.
        let target = match &order {
            Some(o) => Some(self.order_target(task.project_id, plan, o).await?),
            None => None,
        };
        let mut body = if task.plan_only {
            format!(
                "The human approved your plan for \"{}\". The task is back in the backlog and \
                 no longer yours. Stop here; do not start the work.",
                task.title
            )
        } else if order.is_some() {
            format!(
                "The human approved your plan for \"{}\". Axle applied the order; call \
                 task_complete, there is nothing to build.",
                task.title
            )
        } else {
            format!(
                "The human approved your plan for \"{}\". The task is claimed by you now: go \
                 ahead with the work as planned.",
                task.title
            )
        };
        if let Some(c) = choice {
            body.push_str(&format!("\n\nTheir choice: {c}"));
        }
        let task = self
            .decide_plan(
                &task,
                TaskStatus::Claimed,
                PlanState::Approved,
                LeaseUpdate::Set(until),
                TaskEventKind::PlanApproved,
                choice.map(str::to_string),
                plan,
                ("plan approved", body, MessageKind::System),
                target.as_ref().map(|t| serde_json::json!(t)),
            )
            .await?;
        if let Some(target) = target {
            // The plan is approved either way: a failed apply is logged, not undone, and
            // the task's completion applies it again (`apply_pending_order`).
            if let Err(e) = self.apply_target(&task, &target).await {
                eprintln!("axl: the approved order of task {id} was not applied: {e}");
            }
        }
        // A plan-only task went back to the backlog: its planner has nothing left to do.
        if task.status != TaskStatus::Backlog {
            self.wake_owner(&task, WakeTrigger::HumanDecision).await;
        }
        Ok(task)
    }

    /// The human answers the current structured question. The task version is the store's
    /// compare-and-set guard: edits, re-asks, and concurrent answers all make this write miss.
    pub async fn answer_human_question(
        &self,
        id: TaskId,
        revision: i64,
        answer: &str,
        note: Option<&str>,
    ) -> Result<Task, TaskError> {
        let answer = answer.trim();
        if answer.is_empty() {
            return Err(TaskError::InvalidField {
                field: "answer",
                reason: "a nonblank answer is required",
            });
        }
        check_body(answer)?;
        if let Some(note) = note.map(str::trim).filter(|n| !n.is_empty()) {
            check_body(note)?;
        }
        let task = self.store.get_task(id).await?.ok_or(TaskError::NotFound)?;
        let block = task
            .block
            .as_ref()
            .filter(|b| {
                task.status == TaskStatus::Blocked
                    && b.waiting_on == Some(WaitingOn::Human)
                    && b.ask.is_some()
                    && b.question_revision == revision
            })
            .ok_or(TaskError::RequestChanged)?;
        if !block.options.is_empty() && !block.options.iter().any(|option| option == answer) {
            return Err(TaskError::InvalidField {
                field: "answer",
                reason: "choose one of the listed options",
            });
        }
        let now = self.clock.now();
        let mut body = answer.to_string();
        if let Some(note) = note.map(str::trim).filter(|n| !n.is_empty()) {
            body.push_str("\n\n");
            body.push_str(note);
        }
        check_body(&body)?;
        let message = Message {
            id: MessageId::new(),
            project_id: Some(task.project_id),
            from: Actor::Human,
            to: Address::Task(id),
            subject: Some("Answer to the human question".into()),
            body,
            importance: Importance::High,
            task_id: Some(id),
            reply_to: None,
            created_at: now,
            kind: MessageKind::Message,
            options: Vec::new(),
        };
        let event = self.event(
            id,
            Actor::Human,
            TaskEventKind::Unblocked,
            Some(format!("The human answered question revision {revision}")),
            Some(serde_json::json!({"question_revision": revision, "answer": answer})),
        );
        let req = TransitionRequest {
            end_live_run: false,
            task: id,
            from: vec![TaskStatus::Blocked],
            to: Some(TaskStatus::Claimed),
            owner: None,
            lease: LeaseUpdate::Set(now + task.lease_ttl.unwrap_or(self.lease_ttl())),
            clear_owner: false,
            now,
            token: None,
            event: event.clone(),
            plan_from: None,
            plan_to: None,
            message: Some(message.clone()),
            latest_plan: None,
            archive_plans: false,
            block: None,
            unblock: Some(self.unblock_rule()),
            version: Some(task.version),
            lease_epoch: Some(task.lease_epoch),
            sanctioned: None,
            plan_only: None,
        };
        let done = self
            .store
            .transition_task(&req)
            .await?
            .ok_or(TaskError::RequestChanged)?;
        self.after_transition(&done, &event, None).await;
        self.message_created(&message).await;
        self.wake_owner(&done.task, WakeTrigger::HumanDecision)
            .await;
        Ok(done.task)
    }

    /// The human's approval of plan `plan` as a form or the operator API sends it: the
    /// `option` they picked (blank: none) and a `note`. An approval from a quick reply
    /// (`quick_reply`), or one carrying a note on a plan that offers options, names its
    /// option; without one it is refused (`OptionRequired`) rather than approved
    /// unconditionally with the note dropped. A plan without options approves with the note.
    pub async fn approve_plan_choosing(
        &self,
        id: TaskId,
        plan: MessageId,
        option: &str,
        note: &str,
        quick_reply: bool,
    ) -> Result<Task, TaskError> {
        let (option, note) = (option.trim(), note.trim());
        if option.is_empty() && (quick_reply || !note.is_empty()) {
            let offers_options = self
                .store
                .get_message(plan)
                .await?
                .is_some_and(|m| !m.options.is_empty());
            if quick_reply || offers_options {
                return Err(TaskError::OptionRequired);
            }
        }
        let choice = match (option.is_empty(), note) {
            (true, "") => None,
            (true, note) => Some(note.to_string()),
            (false, "") => Some(option.to_string()),
            (false, note) => Some(format!("{option}\n\n{note}")),
        };
        self.approve_plan_with(id, plan, choice.as_deref()).await
    }

    /// The human asks for changes (a note is required): the plan state becomes
    /// `changes_requested`, the task stays `planning` with a running lease again, and the note
    /// goes to the owner's session.
    pub async fn request_plan_changes(
        &self,
        id: TaskId,
        plan: MessageId,
        note: &str,
    ) -> Result<Task, TaskError> {
        let note = note.trim();
        if note.is_empty() {
            return Err(TaskError::NoteRequired);
        }
        check_body(note)?;
        let task = self.store.get_task(id).await?.ok_or(TaskError::NotFound)?;
        let until = self.clock.now() + task.lease_ttl.unwrap_or(self.lease_ttl());
        let task = self
            .decide_plan(
                &task,
                TaskStatus::Planning,
                PlanState::ChangesRequested,
                LeaseUpdate::Set(until),
                TaskEventKind::PlanChangesRequested,
                Some(note.to_string()),
                plan,
                (
                    "plan changes requested",
                    note.to_string(),
                    MessageKind::Message,
                ),
                None,
            )
            .await?;
        self.wake_owner(&task, WakeTrigger::HumanDecision).await;
        Ok(task)
    }

    /// Adds participating projects to a top-level task (append-only). Allowed for the human,
    /// the creating agent and the session holding the task. Adding projects already listed is
    /// a no-op; otherwise a system note in the thread and a `projects_added` event record it.
    pub async fn add_projects(
        &self,
        by: Caller<'_>,
        id: TaskId,
        projects: &[ProjectId],
    ) -> Result<Task, TaskError> {
        let mut live = Vec::with_capacity(projects.len());
        for p in projects {
            match self.store.get_project(*p).await? {
                Some(project) => live.push(project.id),
                None => return Err(TaskError::UnknownProject),
            }
        }
        let projects = live.as_slice();
        let task = self.store.get_task(id).await?.ok_or(TaskError::NotFound)?;
        if task.parent_id.is_some() {
            return Err(TaskError::ChildExtraProjects);
        }
        let editor = match by {
            Caller::Agent(r) => Some((r.agent.id, r.session.id)),
            Caller::Human => None,
        };
        let req = add_projects_request(
            &task,
            projects,
            (by.actor(), editor, by.token()),
            self.clock.now(),
            false,
        );
        match self.store.add_task_projects(&req).await? {
            Some(done) => {
                if !done.added.is_empty() {
                    self.changed(&done.task, TaskEventKind::ProjectsAdded).await;
                    self.message_created(&req.note).await;
                }
                Ok(done.task)
            }
            None => {
                let task = self.store.get_task(id).await?.ok_or(TaskError::NotFound)?;
                if matches!(task.status, TaskStatus::Done | TaskStatus::Cancelled) {
                    return Err(TaskError::Closed(task.status));
                }
                Err(TaskError::NotOwner)
            }
        }
    }

    /// Gives the task back: `open`, no owner, no lease. A sanctioned task is routed again.
    pub async fn release(
        &self,
        caller: &Resolved,
        id: TaskId,
        note: Option<String>,
    ) -> Result<Task, TaskError> {
        // Asked before a lapsed owner's sibling session takes the task over (a refused
        // release must change nothing), and again on the task as it then is.
        let before = self.store.get_task(id).await?.ok_or(TaskError::NotFound)?;
        if !self
            .lifecycle
            .may_release(&before, crate::service::lifecycle::ReleaseBy::Owner)
        {
            return Err(TaskError::ReleaseRefused);
        }
        self.recover_lapsed_owner(
            caller,
            id,
            &[
                TaskStatus::Planning,
                TaskStatus::Claimed,
                TaskStatus::Blocked,
                TaskStatus::Review,
            ],
        )
        .await?;
        let current = self.store.get_task(id).await?.ok_or(TaskError::NotFound)?;
        if current.version != before.version
            && !self
                .lifecycle
                .may_release(&current, crate::service::lifecycle::ReleaseBy::Owner)
        {
            return Err(TaskError::ReleaseRefused);
        }
        let from = [
            TaskStatus::Planning,
            TaskStatus::Claimed,
            TaskStatus::Blocked,
            TaskStatus::Review,
        ];
        // As `owner_transition`, guarded on the version the policy decided on.
        let task = self
            .guarded(
                caller,
                id,
                Guarded {
                    from: &from,
                    target: TaskStatus::Open,
                    to: Some(TaskStatus::Open),
                    lease: LeaseUpdate::Clear,
                    clear_owner: true,
                    note,
                    plan_to: Some(PlanState::None),
                    version: Some(current.version),
                    lease_epoch: Some(current.lease_epoch),
                    ..Guarded::new(TaskEventKind::Released)
                },
            )
            .await?;
        self.reroute(&task).await;
        Ok(task)
    }

    /// `claimed → blocked` with only a reason (see `block_with`).
    pub async fn block(
        &self,
        caller: &Resolved,
        id: TaskId,
        reason: &str,
    ) -> Result<Task, TaskError> {
        self.block_with(
            caller,
            id,
            BlockInput {
                ask: None,
                options: None,
                reason: Some(reason.to_string()),
                ..BlockInput::default()
            },
        )
        .await
    }

    /// `claimed → blocked`: the owner keeps the task and its lease stops expiring. A reason is
    /// required; what it waits on and what would unblock it are optional. On a task the
    /// caller already holds `blocked`, it updates the given fields instead (the others are
    /// kept) and records a `block_updated` event with the previous values.
    ///
    /// Waiting on a task is refused when that task is done, cancelled, unknown, this task or
    /// one of its ancestors or descendants, or (through the tasks it waits on) waits on this task. When the
    /// awaited task becomes `done` or `cancelled`, this one is unblocked automatically.
    pub async fn block_with(
        &self,
        caller: &Resolved,
        id: TaskId,
        input: BlockInput,
    ) -> Result<Task, TaskError> {
        match self.block_inner(caller, id, input, None).await? {
            PrChange::Applied { task, .. } => Ok(task),
            PrChange::LinkRefused(_) => unreachable!("no link was asked for"),
        }
    }

    /// `block_with` and `link` (prepared by `DeliveryService::prepare_link`) in one store
    /// transaction: both apply or neither does.
    pub async fn block_with_pr(
        &self,
        caller: &Resolved,
        id: TaskId,
        input: BlockInput,
        link: &LinkPrRequest,
    ) -> Result<PrChange, TaskError> {
        self.block_inner(caller, id, input, Some(link)).await
    }

    async fn block_inner(
        &self,
        caller: &Resolved,
        id: TaskId,
        input: BlockInput,
        link: Option<&LinkPrRequest>,
    ) -> Result<PrChange, TaskError> {
        let reason = input
            .reason
            .as_deref()
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .map(str::to_string);
        if let Some(r) = &reason {
            check_body(r)?;
        }
        let unblock = input
            .unblock
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
            .map(str::to_string);
        if unblock
            .as_ref()
            .is_some_and(|u| u.chars().count() > UNBLOCK_MAX)
        {
            return Err(TaskError::InvalidField {
                field: "unblock",
                reason: "at most 500 characters",
            });
        }
        let waiting_on = match input.waiting_on {
            Some(WaitingOn::External(text)) => {
                let text = text.trim().to_string();
                if text.is_empty() {
                    return Err(TaskError::InvalidField {
                        field: "waiting_on.external",
                        reason: "describe what the task waits on",
                    });
                }
                if text.chars().count() > UNBLOCK_MAX {
                    return Err(TaskError::InvalidField {
                        field: "waiting_on.external",
                        reason: "at most 500 characters",
                    });
                }
                Some(WaitingOn::External(text))
            }
            other => other,
        };
        let wait_target = waiting_on.as_ref().and_then(WaitingOn::task);
        if input.until.is_some() && wait_target.is_none() {
            return Err(TaskError::UntilWithoutDependency);
        }
        let current = self.store.get_task(id).await?.ok_or(TaskError::NotFound)?;
        let until = match wait_target {
            Some(target) => Some(match input.until {
                Some(u) => u,
                None => {
                    let blocker = self
                        .store
                        .get_task(target)
                        .await?
                        .ok_or(TaskError::WaitTargetNotFound)?;
                    self.default_until(current.project_id, &blocker).await?
                }
            }),
            None => None,
        };
        if let (Some(target), Some(u)) = (wait_target, until) {
            self.check_wait(id, target, u).await?;
        }
        let updating = current.status == TaskStatus::Blocked;
        let ask = input.ask.map(|s| s.trim().to_string());
        let options = input.options;
        if ask
            .as_ref()
            .is_some_and(|question| question.is_empty() || question.chars().count() > 500)
        {
            return Err(TaskError::InvalidField {
                field: "ask",
                reason: "a nonblank question of at most 500 characters is required",
            });
        }
        if options.is_some() && ask.is_none() {
            return Err(TaskError::InvalidField {
                field: "options",
                reason: "options require an ask",
            });
        }
        let options = options
            .map(|items| crate::service::messages::check_options(&items))
            .transpose()
            .map_err(|_| TaskError::InvalidField {
                field: "options",
                reason: "provide 2 to 4 distinct, single-line choices of at most 80 characters",
            })?;
        let is_human_wait = waiting_on.as_ref().or_else(|| {
            current
                .block
                .as_ref()
                .and_then(|block| block.waiting_on.as_ref())
        }) == Some(&WaitingOn::Human);
        if ask.is_some() && !is_human_wait {
            return Err(TaskError::InvalidField {
                field: "ask",
                reason: "questions require waiting_on: human",
            });
        }
        if !updating && reason.is_none() {
            return Err(TaskError::ReasonRequired);
        }
        if updating
            && reason.is_none()
            && waiting_on.is_none()
            && unblock.is_none()
            && ask.is_none()
        {
            return Err(TaskError::NothingToUpdate);
        }
        // A new block must not strand work already in flight. Human waits remain an
        // explicit escape hatch; task waits are actionable and checked separately below.
        if !updating && !matches!(&waiting_on, Some(WaitingOn::Human | WaitingOn::Task(_))) {
            let now = self.clock.now();
            let delegated = self
                .store
                .open_delegations(now)
                .await?
                .iter()
                .any(|d| d.task_id == Some(id));
            let prs = self.store.task_prs(&[id]).await?;
            let open_pr = link.is_some_and(|link| link.pr.number.is_some())
                || crate::store::current_pr(&prs)
                    .is_some_and(|pr| pr.state == crate::domain::PrState::Open);
            if delegated {
                return Err(TaskError::BlockHasLiveDelegation);
            }
            if open_pr {
                return Err(TaskError::BlockHasOpenPr);
            }
        }
        if let Some(target) = wait_target {
            let waited = self
                .store
                .get_task(target)
                .await?
                .ok_or(TaskError::WaitTargetNotFound)?;
            let mut cursor = waited.parent_id;
            for _ in 0..MAX_CHAIN {
                let Some(parent) = cursor else { break };
                if parent == id {
                    return Err(TaskError::WaitOnDescendant);
                }
                cursor = self.store.get_task(parent).await?.and_then(|t| t.parent_id);
            }
        }
        let mut detail = serde_json::Map::new();
        if let Some(w) = &waiting_on {
            detail.insert("waiting_on".into(), w.to_json());
        }
        if let Some(u) = until {
            detail.insert("until".into(), u.as_str().into());
        }
        if let Some(u) = &unblock {
            detail.insert("unblock".into(), u.clone().into());
        }
        if let Some(q) = &ask {
            detail.insert("ask".into(), q.clone().into());
        }
        if let Some(choices) = &options {
            detail.insert("options".into(), serde_json::json!(choices));
        }
        // An update's previous values are read by the store under the write's lock.
        let (from, to, kind): (&[TaskStatus], _, _) = if updating {
            (&[TaskStatus::Blocked], None, TaskEventKind::BlockUpdated)
        } else {
            (
                &[TaskStatus::Claimed],
                Some(TaskStatus::Blocked),
                TaskEventKind::Blocked,
            )
        };
        let result = self
            .guarded_with(
                caller,
                id,
                Guarded {
                    from,
                    target: TaskStatus::Blocked,
                    to,
                    lease: if updating {
                        LeaseUpdate::Keep
                    } else {
                        LeaseUpdate::Clear
                    },
                    note: reason.clone(),
                    payload: (!detail.is_empty()).then(|| detail.into()),
                    block: Some(BlockWrite {
                        reason,
                        waiting_on: waiting_on.clone(),
                        unblock,
                        until,
                        ask: ask.clone(),
                        options: options.clone(),
                        question_revision: ask.as_ref().map(|_| current.version.saturating_add(1)),
                        question_since: ask.as_ref().map(|_| self.clock.now()),
                        record_previous: updating,
                    }),
                    version: ask.as_ref().map(|_| current.version),
                    lease_epoch: Some(current.lease_epoch),
                    ..Guarded::new(kind)
                },
                link,
            )
            .await;
        match result {
            // The store's guard also misses when the awaited task closed or a wait cycle
            // appeared after the check above: say which.
            Err(e) => {
                if let (Some(target), Some(u)) = (wait_target, until) {
                    self.check_wait(id, target, u).await?;
                }
                Err(e)
            }
            ok => ok,
        }
    }

    /// The stage a new dependency of a task in `dependent` on `blocker` waits for when the
    /// caller names none: `released` when the dependency crosses projects and the blocker's
    /// project ships releases Axle can see (its `released` stage is enabled and its release
    /// source is not `none`), else `merged`. Stored resolved, so a later settings change does
    /// not move an existing dependency.
    pub async fn default_until(
        &self,
        dependent: ProjectId,
        blocker: &Task,
    ) -> Result<DependUntil, TaskError> {
        let blocker_project = self.live_project(blocker.project_id).await?;
        if blocker_project == self.live_project(dependent).await? {
            return Ok(DependUntil::Merged);
        }
        let releases = self
            .store
            .get_project_delivery(blocker_project)
            .await?
            .is_some_and(|d| {
                d.stages.contains(&DeliveryStage::Released)
                    && d.release_source != ReleaseSource::None
            });
        Ok(if releases {
            DependUntil::Released
        } else {
            DependUntil::Merged
        })
    }

    /// Each of `blockers` with the stage a new task in `project` waits for: `explicit`, else
    /// its default (`default_until`).
    async fn resolve_blockers(
        &self,
        project: ProjectId,
        blockers: &[TaskId],
        explicit: Option<DependUntil>,
    ) -> Result<Vec<(TaskId, DependUntil)>, TaskError> {
        let mut out = Vec::with_capacity(blockers.len());
        for b in blockers {
            let until = match explicit {
                Some(u) => u,
                None => {
                    let blocker = self
                        .store
                        .get_task(*b)
                        .await?
                        .ok_or(TaskError::UnknownLinkTarget(*b))?;
                    self.default_until(project, &blocker).await?
                }
            };
            out.push((*b, until));
        }
        Ok(out)
    }

    /// Why `task` may not wait on `target` until it reaches `until`, if it may not (the store
    /// enforces the same rule).
    async fn check_wait(
        &self,
        task: TaskId,
        target: TaskId,
        until: DependUntil,
    ) -> Result<(), TaskError> {
        if task == target {
            return Err(TaskError::WaitOnSelf);
        }
        let waited = self
            .store
            .get_task(target)
            .await?
            .ok_or(TaskError::WaitTargetNotFound)?;
        if matches!(waited.status, TaskStatus::Done | TaskStatus::Cancelled) {
            return Err(TaskError::WaitOnClosed(waited.status));
        }
        // A wait clears when its target reaches `until`, so a target already there is
        // waited for already (refused like a done one; the store re-checks under the wait
        // lock).
        let own = self
            .store
            .task_stages(target)
            .await?
            .iter()
            .map(|s| s.stage)
            .max();
        if until.satisfied(waited.status, own) {
            return Err(TaskError::WaitAlreadySatisfied(target, until));
        }
        // Ancestors of `task`: a child waiting on its parent would never be unblocked.
        let mut cursor = self.store.get_task(task).await?.and_then(|t| t.parent_id);
        for _ in 0..MAX_CHAIN {
            let Some(p) = cursor else { break };
            if p == target {
                return Err(TaskError::WaitOnAncestor);
            }
            cursor = self.store.get_task(p).await?.and_then(|t| t.parent_id);
        }
        // The tasks `target` depends on, transitively: the task a blocked task waits on, and
        // its `blocked-by` blockers. Reaching `task` would deadlock both.
        if self.depends_on(waited, task, &[]).await? {
            return Err(TaskError::WaitCycle(target));
        }
        Ok(())
    }

    /// Whether `start` depends on `goal`, directly or through other tasks (at most
    /// `MAX_CHAIN` steps): following its `blocked-by` blockers and, while it is blocked, the
    /// task it waits on (the store's cycle walks follow the same two edges). `skip` holds
    /// task pairs whose link is not followed either way round (links a write removes or
    /// replaces).
    async fn depends_on(
        &self,
        start: Task,
        goal: TaskId,
        skip: &[(TaskId, TaskId)],
    ) -> Result<bool, TaskError> {
        let mut seen = vec![start.id];
        let mut frontier = vec![start];
        for _ in 0..MAX_CHAIN {
            let mut next = Vec::new();
            for t in frontier {
                let mut on: Vec<TaskId> = self
                    .store
                    .task_links(t.id)
                    .await?
                    .iter()
                    .filter(|l| l.kind == LinkKind::BlockedBy && l.task_id == t.id)
                    .filter(|l| {
                        !skip.iter().any(|&(x, y)| {
                            (l.task_id, l.target_id) == (x, y) || (l.task_id, l.target_id) == (y, x)
                        })
                    })
                    .map(|l| l.target_id)
                    .collect();
                if let Some(w) = t
                    .block
                    .as_ref()
                    .filter(|_| t.status == TaskStatus::Blocked)
                    .and_then(|b| b.waiting_on.as_ref())
                    .and_then(WaitingOn::task)
                {
                    on.push(w);
                }
                for o in on {
                    if o == goal {
                        return Ok(true);
                    }
                    if !seen.contains(&o) {
                        seen.push(o);
                        if let Some(t) = self.store.get_task(o).await? {
                            next.push(t);
                        }
                    }
                }
            }
            if next.is_empty() {
                break;
            }
            frontier = next;
        }
        Ok(false)
    }

    /// `claimed | blocked → review`: work done, awaiting the coordinator or the human.
    pub async fn to_review(
        &self,
        caller: &Resolved,
        id: TaskId,
        note: Option<String>,
    ) -> Result<Task, TaskError> {
        let task = self.store.get_task(id).await?.ok_or(TaskError::NotFound)?;
        self.guarded(
            caller,
            id,
            Guarded {
                from: &[TaskStatus::Claimed, TaskStatus::Blocked],
                target: TaskStatus::Review,
                to: Some(TaskStatus::Review),
                lease: LeaseUpdate::Clear,
                note,
                lease_epoch: Some(task.lease_epoch),
                ..Guarded::new(TaskEventKind::Review)
            },
        )
        .await
    }

    /// `to_review` and `link` (prepared by `DeliveryService::prepare_link`) in one store
    /// transaction: both apply or neither does.
    pub async fn to_review_with_pr(
        &self,
        caller: &Resolved,
        id: TaskId,
        note: Option<String>,
        link: &LinkPrRequest,
    ) -> Result<PrChange, TaskError> {
        let task = self.store.get_task(id).await?.ok_or(TaskError::NotFound)?;
        self.guarded_with(
            caller,
            id,
            Guarded {
                from: &[TaskStatus::Claimed, TaskStatus::Blocked],
                target: TaskStatus::Review,
                to: Some(TaskStatus::Review),
                lease: LeaseUpdate::Clear,
                note,
                lease_epoch: Some(task.lease_epoch),
                ..Guarded::new(TaskEventKind::Review)
            },
            Some(link),
        )
        .await
    }

    /// `claimed | review → done`, or `→ delivering` when the project has delivery stages and
    /// the task has a PR. The owner is kept as the record of who did it. In a project with
    /// stages, the first of `links` that is a PR in the project's repo is linked first when
    /// the task has none (the store decides under its lock; without stages nothing is linked).
    pub async fn complete(
        &self,
        caller: &Resolved,
        id: TaskId,
        done: Completion,
    ) -> Result<Task, TaskError> {
        self.recover_lapsed_owner(
            caller,
            id,
            &[TaskStatus::Claimed, TaskStatus::Blocked, TaskStatus::Review],
        )
        .await?;
        let task = self.store.get_task(id).await?.ok_or(TaskError::NotFound)?;
        self.apply_pending_order(&task).await?;
        let (enforce, gated, unchecked) = self.unchecked_head(&task, caller).await?;
        if enforce == "block"
            && let Some(head) = unchecked
        {
            return Err(TaskError::Unchecked(head));
        }
        use super::specs::CompletionEvidence;
        let evidence = if task.owner_session_id == Some(caller.session.id) {
            super::specs::completion_evidence(&*self.store, task.id).await?
        } else {
            None
        };
        // Spec evidence was read against the approved specs as of `task.version`: an approved
        // spec change (or anything else) committing before the write bumps it and misses.
        let specs_version = evidence.as_ref().map(|_| task.version);
        let (push_head, child_specs, sources) = match evidence {
            Some(CompletionEvidence::OwnPush(head)) => (Some(Some(head)), None, None),
            Some(CompletionEvidence::Children { guards, sources }) => {
                (Some(None), Some(guards), Some(sources))
            }
            None => (None, None, None),
        };
        // Both gates must have observed the same push, including its absence.
        let guardrail_head = (enforce == "block").then_some(gated).flatten();
        if let (Some(a), Some(b)) = (&push_head, &guardrail_head)
            && a != b
        {
            return Err(TaskError::PushChanged);
        }
        let push_head = push_head.or(guardrail_head);
        let link = match self.store.get_project(task.project_id).await? {
            Some(project) => {
                done.links
                    .iter()
                    .find_map(|raw| match parse_pr_url(raw, &project.key) {
                        Ok(PrUrl::Github { repo, number, url }) => Some(NewTaskPr {
                            repo: repo.to_string(),
                            number: Some(i64::from(number)),
                            url,
                            linked_by: PrLinkedBy::CompleteLinks,
                            project_id: None,
                        }),
                        _ => None,
                    })
            }
            None => None,
        };
        let mut payload = serde_json::json!({
            "summary": done.summary,
            "changed_files": done.changed_files,
            "tests": done.tests,
            "links": done.links,
        });
        if let Some(sources) = sources {
            payload["child_spec_evidence"] = serde_json::json!(sources);
        }
        let from = [TaskStatus::Claimed, TaskStatus::Review];
        for _ in 0..MAX_GUARD_RETRIES {
            let req = CompleteRequest {
                transition: TransitionRequest {
                    end_live_run: false,
                    task: id,
                    from: from.to_vec(),
                    to: Some(TaskStatus::Done),
                    owner: Some(caller.session.id),
                    lease: LeaseUpdate::Clear,
                    clear_owner: false,
                    now: self.clock.now(),
                    token: Some(caller.session.token_id),
                    event: self.event(
                        id,
                        actor_of(caller),
                        TaskEventKind::Done,
                        Some(done.summary.clone()),
                        Some(payload.clone()),
                    ),
                    plan_from: None,
                    plan_to: None,
                    message: None,
                    latest_plan: None,
                    archive_plans: false,
                    block: None,
                    unblock: Some(self.unblock_rule()),
                    lease_epoch: Some(task.lease_epoch),
                    version: specs_version,
                    sanctioned: None,
                    plan_only: None,
                },
                link: link.clone(),
                push_head: push_head.clone(),
                child_specs: child_specs.clone(),
                released_only: false,
            };
            if let Some(completed) = self.store.complete_task(&req).await? {
                self.after_transition(
                    &completed.transitioned,
                    &req.transition.event,
                    req.transition.token,
                )
                .await;
                if let Some(head) = &unchecked {
                    self.note_unchecked(&completed.transitioned.task, caller, head)
                        .await;
                }
                return Ok(completed.transitioned.task);
            }
            if let Some(expected) = &push_head
                && self.store.task_push(id).await?.map(|p| p.head) != *expected
            {
                return Err(TaskError::PushChanged);
            }
            self.explain_miss(id, caller.session.id, &from, TaskStatus::Done, None)
                .await?;
            if child_specs.is_some() {
                return Err(TaskError::SpecsPending("parent or child evidence changed during completion; retry with current evidence".into()));
            }
            if specs_version.is_some() {
                return Err(TaskError::SpecsPending(
                    "the task or its approved specs changed during completion; retry".into(),
                ));
            }
        }
        Err(TaskError::LeaseLost)
    }

    /// `complete`, then files `followups`: each becomes a top-level low-priority task in the
    /// completed task's project, linked `follow-up` to it, or, when an open task of the
    /// project already has the same normalised title (`guards::normalise_title`), that task
    /// is linked instead. Every follow-up is checked before the task is completed, so a
    /// refused one (no title, too long, more than `MAX_FOLLOWUPS`) completes nothing. A
    /// failure after the completion is reported per follow-up, not as the call's error.
    pub async fn complete_with_followups(
        &self,
        caller: &Resolved,
        id: TaskId,
        done: Completion,
        followups: Vec<FollowUp>,
    ) -> Result<(Task, Vec<(String, FollowUpOutcome)>), TaskError> {
        if followups.len() > MAX_FOLLOWUPS {
            return Err(TaskError::InvalidField {
                field: "followups",
                reason: "at most 5 entries",
            });
        }
        for f in &followups {
            if f.title.trim().is_empty() {
                return Err(TaskError::InvalidField {
                    field: "followups",
                    reason: "each follow-up needs a title",
                });
            }
            check_subject("follow-up title", &f.title)?;
            check_body(&f.body)?;
        }
        let task = self.complete(caller, id, done).await?;
        if followups.is_empty() {
            return Ok((task, Vec::new()));
        }
        let mut open: Vec<(String, TaskId)> = Vec::new();
        for status in [
            TaskStatus::Requested,
            TaskStatus::Backlog,
            TaskStatus::Open,
            TaskStatus::Planning,
            TaskStatus::Claimed,
            TaskStatus::Blocked,
            TaskStatus::Review,
        ] {
            let filter = TaskFilter {
                project: Some(task.project_id),
                status: Some(status),
                ..TaskFilter::default()
            };
            // The task is done now: a failed read fails the follow-ups, not the completion.
            let tasks = match self.store.list_tasks(&filter).await {
                Ok(tasks) => tasks,
                Err(e) => {
                    let failed = followups
                        .into_iter()
                        .map(|f| (f.title, FollowUpOutcome::Failed(e.to_string())))
                        .collect();
                    return Ok((task, failed));
                }
            };
            for t in tasks {
                if t.id != task.id {
                    open.push((guards::normalise_title(&t.title), t.id));
                }
            }
        }
        let mut out = Vec::with_capacity(followups.len());
        for f in followups {
            let key = guards::normalise_title(&f.title);
            let outcome = match open.iter().find(|(k, _)| *k == key).map(|(_, id)| *id) {
                Some(existing) => match self.link_follow_up(caller, existing, task.id).await {
                    Ok(()) => FollowUpOutcome::Linked(existing),
                    Err(e) => FollowUpOutcome::Failed(e.to_string()),
                },
                None => {
                    let new = NewTask {
                        project_id: task.project_id,
                        title: f.title.trim().to_string(),
                        body: f.body.clone(),
                        priority: Some(Priority::Low),
                        // Found while finishing other work: parked for the human to start.
                        backlog: true,
                        ..NewTask::default()
                    };
                    match self.create(Caller::Agent(caller), new).await {
                        Ok(created) => {
                            open.push((key, created.id));
                            match self.link_follow_up(caller, created.id, task.id).await {
                                Ok(()) => FollowUpOutcome::Created(created.id),
                                Err(e) => FollowUpOutcome::Failed(format!(
                                    "created {} but could not link it: {e}",
                                    short_id(created.id)
                                )),
                            }
                        }
                        Err(e) => FollowUpOutcome::Failed(e.to_string()),
                    }
                }
            };
            out.push((f.title, outcome));
        }
        Ok((task, out))
    }

    /// Links `from` as a `follow-up` of `done`, recorded as `caller`'s change. Not held to
    /// `relate`'s creator-or-holder rule: the caller just completed `done`, and the open task
    /// a follow-up matched may be another agent's. The link cap still holds. A pair
    /// already linked, of any kind, keeps its link.
    async fn link_follow_up(
        &self,
        caller: &Resolved,
        from: TaskId,
        done: TaskId,
    ) -> Result<(), TaskError> {
        // One link per pair: relating would replace an existing one (a `blocked-by`, say)
        // and drop what it means, so a pair already linked keeps its link.
        if self
            .store
            .task_links(from)
            .await?
            .iter()
            .any(|l| l.task_id == done || l.target_id == done)
        {
            return Ok(());
        }
        let add = [(done, LinkKind::FollowUp)];
        let req = RelateRequest {
            task: from,
            add: &add,
            remove: &[],
            editor: None,
            token: Some(caller.session.token_id),
            max_links: MAX_LINKS,
            until: &[],
            default_until: &[],
            event: self.event(from, actor_of(caller), TaskEventKind::Related, None, None),
            cancel: None,
        };
        match self.store.relate_tasks(&req).await? {
            Related::Applied { task, added, .. } => {
                if !added.is_empty() {
                    self.changed(&task, TaskEventKind::Related).await;
                    if let Some(t) = self.store.get_task(done).await? {
                        self.changed(&t, TaskEventKind::Related).await;
                    }
                }
                Ok(())
            }
            Related::TooMany(t) => Err(TaskError::TooManyLinks(t)),
            Related::UnknownTarget(t) => Err(TaskError::UnknownLinkTarget(t)),
            Related::Denied => Err(TaskError::NotFound),
            Related::DuplicateOfDone => Err(TaskError::DuplicateOfDone),
            Related::Cycle(t) => Err(TaskError::BlockCycle(t)),
        }
    }

    /// `guardrails.enforce` for the task's project; the push head it was read at
    /// (`Some(None)`: no push), when the caller holds the task and it is not `off`; and,
    /// then, that head when it has no passing or overridden `axl check` result. Only the
    /// caller's own task is gated; any other completion fails on ownership anyway.
    async fn unchecked_head(
        &self,
        task: &Task,
        caller: &Resolved,
    ) -> Result<(&'static str, Option<Option<String>>, Option<String>), TaskError> {
        let enforce = crate::service::settings::effective(&*self.store, Some(task.project_id))
            .await?
            .guardrails_enforce();
        if enforce == "off" || task.owner_session_id != Some(caller.session.id) {
            return Ok((enforce, None, None));
        }
        let Some(push) = self.store.task_push(task.id).await? else {
            return Ok((enforce, Some(None), None));
        };
        let passed = self
            .store
            .latest_check(task.id, &push.head)
            .await?
            .is_some_and(|e| crate::service::guardrails::event_passed(&e));
        Ok((
            enforce,
            Some(Some(push.head.clone())),
            (!passed).then_some(push.head),
        ))
    }

    /// Of `tasks` (the ones a push was just recorded on), those with no passing or
    /// overridden `axl check` result for `head`: the push report's reminder.
    pub async fn unchecked_tasks(
        &self,
        tasks: &[TaskId],
        head: &str,
    ) -> Result<Vec<TaskId>, TaskError> {
        let head = head.trim().to_ascii_lowercase();
        let mut out = Vec::new();
        for &id in tasks {
            let passed = self
                .store
                .latest_check(id, &head)
                .await?
                .is_some_and(|e| crate::service::guardrails::event_passed(&e));
            if !passed {
                out.push(id);
            }
        }
        Ok(out)
    }

    /// `guardrails.enforce = warn`: the thread note that the task completed without a
    /// passing check of its pushed `head`. Logged, never the completion's failure.
    async fn note_unchecked(&self, task: &Task, caller: &Resolved, head: &str) {
        let note = Message {
            id: MessageId::new(),
            project_id: Some(task.project_id),
            from: actor_of(caller),
            to: Address::Task(task.id),
            subject: Some("guardrails: completed unchecked".into()),
            body: format!(
                "Completed without a passing or overridden `axl check` result for the pushed \
                 head {} (guardrails.enforce = warn).",
                crate::service::guardrails::short(head)
            ),
            importance: Importance::Normal,
            task_id: Some(task.id),
            reply_to: None,
            created_at: self.clock.now(),
            kind: MessageKind::System,
            options: Vec::new(),
        };
        match self.store.insert_message(&note, None).await {
            Ok(stored) => self.message_created(&stored).await,
            Err(e) => eprintln!(
                "axl: failed to note an unchecked completion of {}: {e}",
                task.id
            ),
        }
    }

    /// The review to write on a checked event: worker receipts take precedence, then this
    /// request's review, then the previous checked event for the same head.
    async fn review_for_check(
        &self,
        task: TaskId,
        pr: Option<&TaskPr>,
        head: &str,
        requested: Option<&serde_json::Value>,
        dirty: bool,
    ) -> Result<Option<serde_json::Value>, TaskError> {
        if let Some(pr) = pr
            && let Some(number) = pr.number
        {
            let receipts = self
                .store
                .list_review_receipts(&pr.repo, number, Some(head))
                .await?;
            if let Some(receipt) = receipts.last() {
                return Ok(Some(serde_json::json!({
                    "reviewer": receipt.reviewer.as_str(),
                    "outcome": if receipt.clean { "clean" } else { "findings" },
                })));
            }
        }
        // A local review run against an uncommitted tree does not review this PR head. Do not
        // record it or carry a previous local review into this dirty check. The checked event
        // still records `dirty`, so a later clean check will not revive a dirty review.
        if dirty {
            return Ok(None);
        }
        if let Some(requested) = requested {
            return Ok(Some(requested.clone()));
        }
        let Some(payload) = self
            .store
            .latest_check(task, head)
            .await?
            .and_then(|event| event.payload)
        else {
            return Ok(None);
        };
        if payload
            .get("dirty")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        {
            return Ok(None);
        }
        Ok(payload.get("review").cloned())
    }

    /// Records an `axl check` run (`POST /v1/checks`): a `checked` event on every task the
    /// caller's session holds (`planning`, `claimed`, `blocked`, `review` or `delivering`)
    /// whose workspace is on `branch`, or whose linked PR's head branch is `branch`. Each
    /// overridden rule's reason also becomes a thread note, once per rule and head. Returns
    /// the tasks recorded on (none when the session holds no task on that branch). A `dirty`
    /// run (uncommitted changes) is recorded but never passes its head. `specs` (acceptance
    /// spec results) are kept in the event's payload for `specs::status`.
    pub async fn record_check(
        &self,
        caller: &Resolved,
        branch: &str,
        report: &crate::check::Report,
        specs: &[crate::service::specs::Reported],
        dirty: bool,
    ) -> Result<Vec<Task>, TaskError> {
        self.record_check_with_review(caller, branch, report, specs, dirty, None)
            .await
    }

    /// The same operation with an optional local PR review result.
    pub async fn record_check_with_review(
        &self,
        caller: &Resolved,
        branch: &str,
        report: &crate::check::Report,
        specs: &[crate::service::specs::Reported],
        dirty: bool,
        review: Option<&serde_json::Value>,
    ) -> Result<Vec<Task>, TaskError> {
        use crate::service::guardrails as g;
        let branch = branch.trim();
        if branch.is_empty() {
            return Err(TaskError::InvalidField {
                field: "branch",
                reason: "is required",
            });
        }
        let head = g::validate(report).map_err(|reason| TaskError::InvalidField {
            field: "report",
            reason,
        })?;
        crate::service::specs::validate_reported(specs).map_err(|reason| {
            TaskError::InvalidField {
                field: "specs",
                reason,
            }
        })?;
        if let Some(review) = review {
            g::validate_review(review).map_err(|reason| TaskError::InvalidField {
                field: "review",
                reason,
            })?;
        }
        let mut payload = g::payload(&head, report, dirty);
        payload["host"] = serde_json::json!(caller.agent.host);
        let token_label = self
            .store
            .list_tokens()
            .await?
            .into_iter()
            .find(|token| token.id == caller.session.token_id)
            .map(|token| token.label)
            .unwrap_or_else(|| "enrolled machine".into());
        payload["token_label"] = serde_json::json!(token_label);
        if !specs.is_empty() {
            payload["specs"] = serde_json::json!(specs);
        }
        let held = self
            .store
            .list_tasks(&TaskFilter {
                owner: Some(caller.agent.id),
                ..TaskFilter::default()
            })
            .await?;
        let mut recorded = Vec::new();
        // One id per run, shared by every task it is recorded on, so per-rule counts
        // (process metrics) count the run once.
        payload["run_id"] = serde_json::Value::String(Uuid::now_v7().to_string());
        for task in held.into_iter().filter(|t| {
            t.owner_session_id == Some(caller.session.id)
                && matches!(
                    t.status,
                    TaskStatus::Planning
                        | TaskStatus::Claimed
                        | TaskStatus::Blocked
                        | TaskStatus::Review
                        | TaskStatus::Delivering
                )
        }) {
            let on_branch = match self.store.task_workspace(task.id).await? {
                Some(ws) if ws.branch.as_deref() == Some(branch) => true,
                _ => self
                    .store
                    .task_pr(task.id)
                    .await?
                    .and_then(|p| p.head_ref)
                    .is_some_and(|r| r == branch),
            };
            if !on_branch {
                continue;
            }
            let pr = self.store.task_pr(task.id).await?;
            let mut task_payload = payload.clone();
            task_payload["current"] = serde_json::json!(pr.as_ref().is_some_and(|pr| {
                pr.state == crate::domain::PrState::Open
                    && pr.head_ref.as_deref() == Some(branch)
                    && pr
                        .head_sha
                        .as_deref()
                        .is_some_and(|sha| sha.eq_ignore_ascii_case(&head))
            }));
            if let Some(review) = self
                .review_for_check(task.id, pr.as_ref(), &head, review, dirty)
                .await?
            {
                task_payload["review"] = review;
            }
            let event = self.event(
                task.id,
                actor_of(caller),
                TaskEventKind::Checked,
                Some(g::note(&head, report, dirty)),
                Some(task_payload),
            );
            self.store.append_task_event(&event).await?;
            for (rule, reason) in g::reasons(report) {
                let note = Message {
                    id: MessageId::new(),
                    project_id: Some(task.project_id),
                    from: actor_of(caller),
                    to: Address::Task(task.id),
                    subject: Some(format!("guardrail override: {rule} at {}", g::short(&head))),
                    body: format!(
                        "Rule `{rule}` was overridden at {}: {reason}",
                        g::short(&head)
                    ),
                    importance: Importance::Normal,
                    task_id: Some(task.id),
                    reply_to: None,
                    created_at: self.clock.now(),
                    kind: MessageKind::System,
                    options: Vec::new(),
                };
                if let Some(stored) = self.store.insert_message_once(&note).await? {
                    self.message_created(&stored).await;
                }
            }
            self.changed(&task, TaskEventKind::Checked).await;
            recorded.push(task);
        }
        Ok(recorded)
    }

    /// Records a check made by an enrolled machine token without requiring an agent session.
    /// Tasks are limited to this project and matched by their open PR branch or task short id.
    pub async fn record_check_for_project(
        &self,
        check: ProjectCheck<'_>,
    ) -> Result<Vec<Task>, TaskError> {
        use crate::service::guardrails as g;
        let ProjectCheck {
            project,
            branch,
            host,
            token_label,
            report,
            specs,
            dirty,
            review,
        } = check;
        let branch = branch.trim();
        if branch.is_empty() {
            return Err(TaskError::InvalidField {
                field: "branch",
                reason: "is required",
            });
        }
        let head = g::validate(report).map_err(|reason| TaskError::InvalidField {
            field: "report",
            reason,
        })?;
        crate::service::specs::validate_reported(specs).map_err(|reason| {
            TaskError::InvalidField {
                field: "specs",
                reason,
            }
        })?;
        if let Some(review) = review {
            g::validate_review(review).map_err(|reason| TaskError::InvalidField {
                field: "review",
                reason,
            })?;
        }
        let mut payload = g::payload(&head, report, dirty);
        payload["run_id"] = serde_json::Value::String(Uuid::now_v7().to_string());
        payload["host"] = serde_json::json!(host.trim());
        payload["token_label"] = serde_json::json!(token_label.trim());
        if !specs.is_empty() {
            payload["specs"] = serde_json::json!(specs);
        }
        let mut tasks = Vec::new();
        for status in [
            TaskStatus::Planning,
            TaskStatus::Claimed,
            TaskStatus::Blocked,
            TaskStatus::Review,
            TaskStatus::Delivering,
        ] {
            tasks.extend(
                self.store
                    .list_tasks(&TaskFilter {
                        project: Some(project),
                        status: Some(status),
                        ..TaskFilter::default()
                    })
                    .await?,
            );
        }
        let task_ids: Vec<TaskId> = tasks.iter().map(|task| task.id).collect();
        let mut prs_by_task: std::collections::HashMap<TaskId, Vec<TaskPr>> =
            std::collections::HashMap::new();
        for pr in self.store.task_prs(&task_ids).await? {
            prs_by_task.entry(pr.task_id).or_default().push(pr);
        }
        let project_key = self
            .store
            .get_project(project)
            .await?
            .map(|p| p.key.to_ascii_lowercase())
            .unwrap_or_default();
        let expected_repo = crate::shared::links::repo_of_key(&project_key)
            .map(|repo| repo.to_string())
            .unwrap_or_default();
        let id_in_branch = crate::domain::short_id_in(branch);
        let short_task = if let Some(short) = id_in_branch {
            let short = format!("axl-{short}");
            self.store.task_by_short_id(project, &short).await?
        } else {
            None
        };
        let mut recorded = Vec::new();
        for task in tasks {
            let pr = crate::store::current_pr(
                prs_by_task
                    .get(&task.id)
                    .map(Vec::as_slice)
                    .unwrap_or_default(),
            );
            let linked = pr.as_ref().is_some_and(|p| {
                p.state == crate::domain::PrState::Open
                    && p.repo.eq_ignore_ascii_case(&expected_repo)
                    && p.head_ref.as_deref() == Some(branch)
            });
            if !linked && short_task != Some(task.id) {
                continue;
            }
            let mut task_payload = payload.clone();
            if let Some(review) = self
                .review_for_check(task.id, pr, &head, review, dirty)
                .await?
            {
                task_payload["review"] = review;
            }
            let current = pr.as_ref().is_some_and(|p| {
                p.state == crate::domain::PrState::Open
                    && p.repo.eq_ignore_ascii_case(&expected_repo)
                    && p.head_ref.as_deref() == Some(branch)
                    && p.head_sha
                        .as_deref()
                        .is_some_and(|sha| sha.eq_ignore_ascii_case(&head))
            });
            task_payload["current"] = serde_json::json!(current);
            let note = format!(
                "{} (checked by {} / {})",
                g::note(&head, report, dirty),
                host.trim(),
                token_label.trim()
            );
            let event = self.event(
                task.id,
                Actor::Human,
                TaskEventKind::Checked,
                Some(note),
                Some(task_payload),
            );
            self.store.append_task_event(&event).await?;
            for (rule, reason) in g::reasons(report) {
                let msg = Message {
                    id: MessageId::new(),
                    project_id: Some(task.project_id),
                    from: Actor::Human,
                    to: Address::Task(task.id),
                    subject: Some(format!("guardrail override: {rule} at {}", g::short(&head))),
                    body: format!(
                        "Rule `{rule}` was overridden at {}: {reason}",
                        g::short(&head)
                    ),
                    importance: Importance::Normal,
                    task_id: Some(task.id),
                    reply_to: None,
                    created_at: self.clock.now(),
                    kind: MessageKind::System,
                    options: Vec::new(),
                };
                if let Some(stored) = self.store.insert_message_once(&msg).await? {
                    self.message_created(&stored).await;
                }
            }
            self.changed(&task, TaskEventKind::Checked).await;
            recorded.push(task);
        }
        Ok(recorded)
    }

    /// Changes the title and/or body (`None` keeps each). Allowed for the creating agent and
    /// for the session holding the task (`claimed`, `blocked` or `review`); never on a `done`
    /// or `cancelled` task. The check is part of the write. The replaced values are kept in
    /// the `edited` event, so history stays append-only.
    pub async fn edit(
        &self,
        caller: &Resolved,
        id: TaskId,
        title: Option<String>,
        body: Option<String>,
    ) -> Result<Task, TaskError> {
        self.edit_with_docs(caller, id, title, body, None).await
    }

    /// `edit`, also replacing the doc names the task links (`None` keeps them; the event
    /// records the previous list).
    pub async fn edit_with_docs(
        &self,
        caller: &Resolved,
        id: TaskId,
        title: Option<String>,
        body: Option<String>,
        docs: Option<Vec<String>>,
    ) -> Result<Task, TaskError> {
        self.edit_with_options(caller, id, title, body, docs, false, None)
            .await
    }

    /// `edit_with_docs`, optionally clearing the task's host and harness eligibility pins.
    #[allow(clippy::too_many_arguments)]
    pub async fn edit_with_options(
        &self,
        caller: &Resolved,
        id: TaskId,
        title: Option<String>,
        body: Option<String>,
        docs: Option<Vec<String>>,
        clear_eligibility: bool,
        expected_prs: Option<Option<i64>>,
    ) -> Result<Task, TaskError> {
        check_expected_prs(expected_prs.flatten())?;
        if let Some(body) = &body {
            check_body(body)?;
        }
        if let Some(title) = &title {
            check_subject("title", title)?;
        }
        let docs = docs.map(|d| check_docs(&d)).transpose()?;
        let req = EditRequest {
            task: id,
            title: title.as_deref(),
            body: body.as_deref(),
            docs: docs.as_deref(),
            clear_eligibility,
            expected_prs,
            agent: caller.agent.id,
            session: caller.session.id,
            token: Some(caller.session.token_id),
            event: self.event(id, actor_of(caller), TaskEventKind::Edited, None, None),
        };
        if let Some(task) = self.store.edit_task(&req).await? {
            self.changed(&task, TaskEventKind::Edited).await;
            return Ok(task);
        }
        let task = self.store.get_task(id).await?.ok_or(TaskError::NotFound)?;
        if matches!(task.status, TaskStatus::Done | TaskStatus::Cancelled) {
            return Err(TaskError::Closed(task.status));
        }
        if expected_prs.is_some() {
            let has_merged_pr = self
                .store
                .task_prs(&[id])
                .await?
                .iter()
                .any(|pr| pr.state == crate::domain::PrState::Merged);
            check_declaration_open(&task, has_merged_pr)?;
        }
        Err(
            if self.store.session_held_task(id, caller.session.id).await? {
                TaskError::LeaseLost
            } else {
                TaskError::NotOwner
            },
        )
    }

    /// Whether `edit` would be refused for who may edit (the store's guard: not closed, and
    /// the caller created the task or its session holds it), without writing: a request
    /// that edits after other writes checks this first.
    pub async fn check_edit(
        &self,
        caller: &Resolved,
        id: TaskId,
        changes_count: bool,
    ) -> Result<(), TaskError> {
        let task = self.store.get_task(id).await?.ok_or(TaskError::NotFound)?;
        if matches!(task.status, TaskStatus::Done | TaskStatus::Cancelled) {
            return Err(TaskError::Closed(task.status));
        }
        let creator = matches!(task.created_by, Actor::Agent(a, _) if a == caller.agent.id);
        let holder = task.owner_session_id == Some(caller.session.id)
            && matches!(
                task.status,
                TaskStatus::Planning
                    | TaskStatus::Claimed
                    | TaskStatus::Blocked
                    | TaskStatus::Review
            );
        if creator || holder {
            if changes_count {
                let has_merged_pr = self
                    .store
                    .task_prs(&[id])
                    .await?
                    .iter()
                    .any(|pr| pr.state == crate::domain::PrState::Merged);
                check_declaration_open(&task, has_merged_pr)?;
            }
            return Ok(());
        }
        Err(
            if self.store.session_held_task(id, caller.session.id).await? {
                TaskError::LeaseLost
            } else {
                TaskError::NotOwner
            },
        )
    }

    /// Sets task `id`'s priority. The human may set any value on any open task; an agent only
    /// as its creator or as the session holding it, and never to or from `urgent`. The check
    /// is part of the write. The same value changes nothing and records nothing; a change
    /// records one `priority_changed` event with the value it replaced.
    pub async fn set_priority(
        &self,
        by: Caller<'_>,
        id: TaskId,
        priority: Priority,
    ) -> Result<Task, TaskError> {
        for _ in 0..MAX_GUARD_RETRIES {
            let req = PriorityRequest {
                task: id,
                priority,
                editor: match by {
                    Caller::Agent(r) => Some((r.agent.id, r.session.id)),
                    Caller::Human => None,
                },
                token: by.token(),
                event: self.event(id, by.actor(), TaskEventKind::PriorityChanged, None, None),
                only: None,
            };
            match self.store.set_task_priority(&req).await? {
                PriorityOutcome::Changed(task) => {
                    self.changed(&task, TaskEventKind::PriorityChanged).await;
                    return Ok(task);
                }
                PriorityOutcome::Unchanged(task) => return Ok(task),
                // Explain the miss from a fresh read; if the rule now allows it, the priority
                // changed underneath (the guard also pins the old value): try again.
                PriorityOutcome::Refused => self.priority_rule(by, id, priority).await?,
            }
        }
        Err(TaskError::LeaseLost)
    }

    /// The human sets task `id`'s priority only while it is in `status` and not urgent (an
    /// approved reorder's write, guarded in the store's `WHERE`): `false` when it has moved
    /// since, with nothing written. The same value is `true` and records nothing.
    pub(super) async fn set_priority_in(
        &self,
        id: TaskId,
        priority: Priority,
        status: TaskStatus,
    ) -> Result<bool, TaskError> {
        let req = PriorityRequest {
            task: id,
            priority,
            editor: None,
            token: Caller::Human.token(),
            event: self.event(id, Actor::Human, TaskEventKind::PriorityChanged, None, None),
            only: Some(status),
        };
        Ok(match self.store.set_task_priority(&req).await? {
            PriorityOutcome::Changed(task) => {
                self.changed(&task, TaskEventKind::PriorityChanged).await;
                true
            }
            PriorityOutcome::Unchanged(_) => true,
            PriorityOutcome::Refused => false,
        })
    }

    /// Whether `set_priority` would be refused for `caller`, without writing: a request that
    /// sets the priority after other writes checks this first.
    pub async fn check_priority(
        &self,
        caller: &Resolved,
        id: TaskId,
        priority: Priority,
    ) -> Result<(), TaskError> {
        self.priority_rule(Caller::Agent(caller), id, priority)
            .await
    }

    /// The store's priority guard, read from the task as it is now.
    async fn priority_rule(
        &self,
        by: Caller<'_>,
        id: TaskId,
        priority: Priority,
    ) -> Result<(), TaskError> {
        let task = self.store.get_task(id).await?.ok_or(TaskError::NotFound)?;
        if task.priority == priority {
            return Ok(());
        }
        if matches!(task.status, TaskStatus::Done | TaskStatus::Cancelled) {
            return Err(TaskError::Closed(task.status));
        }
        let Caller::Agent(caller) = by else {
            return Ok(());
        };
        if task.priority == Priority::Urgent || priority == Priority::Urgent {
            return Err(TaskError::UrgentHumanOnly);
        }
        let creator = matches!(task.created_by, Actor::Agent(a, _) if a == caller.agent.id);
        let holder = task.owner_session_id == Some(caller.session.id)
            && matches!(
                task.status,
                TaskStatus::Planning
                    | TaskStatus::Claimed
                    | TaskStatus::Blocked
                    | TaskStatus::Review
            );
        if creator || holder {
            return Ok(());
        }
        Err(
            if self.store.session_held_task(id, caller.session.id).await? {
                TaskError::LeaseLost
            } else {
                TaskError::NotOwner
            },
        )
    }

    /// Adds links from task `id` to others and removes links between it and `remove` (either
    /// way). Allowed for the human, the creating agent and the session holding the task. A
    /// `duplicate` link marks this task as a duplicate of its target: it is refused on a done
    /// task, and a task not yet closed is cancelled with a system note naming the target.
    /// Re-adding a link that is already there changes nothing; a new kind replaces the pair's
    /// old link. Every task keeps at most `MAX_LINKS` links.
    pub async fn relate(
        &self,
        by: Caller<'_>,
        id: TaskId,
        add: &[(TaskId, LinkKind)],
        remove: &[TaskId],
    ) -> Result<Task, TaskError> {
        Ok(self.relate_with(by, id, add, remove, &[]).await?.0)
    }

    /// `relate`, with the stage each `blocked-by` / `blocks` addition waits for (`until`, by
    /// target; refused for any other addition). An addition without one keeps the pair's
    /// existing link's `until` when it is already there, else takes its default
    /// (`default_until`); the store decides which under its write lock, so a concurrent
    /// change of the link is never undone by a stale read. A new `until` on an existing link
    /// replaces it, re-arming the gate: the dependent is released again once the blocker
    /// meets the new stage. Returns the task and the `until` each dependency addition's link
    /// holds after the write.
    pub async fn relate_with(
        &self,
        by: Caller<'_>,
        id: TaskId,
        add: &[(TaskId, LinkKind)],
        remove: &[TaskId],
        until: &[(TaskId, DependUntil)],
    ) -> Result<(Task, Vec<(TaskId, DependUntil)>), TaskError> {
        let (adds, removes, duplicates) = normalize_links(id, add, remove)?;
        check_until(&adds, until)?;
        let task = self.store.get_task(id).await?.ok_or(TaskError::NotFound)?;
        let defaults = self.link_defaults(&task, &adds, until).await?;
        if !duplicates.is_empty() && task.status == TaskStatus::Done {
            return Err(TaskError::DuplicateOfDone);
        }
        // A duplicate is cancelled in the same transaction as its link (the store re-checks
        // that it is not done under the lock).
        let cancel = match duplicates.first() {
            Some(target) => {
                let title = self
                    .store
                    .get_task(*target)
                    .await?
                    .map(|t| t.title)
                    .unwrap_or_default();
                let note = format!("Duplicate of \"{title}\" ({target}).");
                let message = Message {
                    id: MessageId::new(),
                    project_id: Some(task.project_id),
                    from: by.actor(),
                    to: Address::Task(id),
                    subject: Some("duplicate".into()),
                    body: note.clone(),
                    importance: Importance::Normal,
                    task_id: Some(id),
                    reply_to: None,
                    created_at: self.clock.now(),
                    kind: MessageKind::System,
                    options: Vec::new(),
                };
                Some(self.unowned_request(
                    id,
                    by.actor(),
                    by.token(),
                    &CANCELLABLE,
                    TaskStatus::Cancelled,
                    false,
                    TaskEventKind::Cancelled,
                    Some((note, message)),
                ))
            }
            None => None,
        };
        let req = RelateRequest {
            task: id,
            add: &adds,
            remove: &removes,
            editor: match by {
                Caller::Agent(r) => Some((r.agent.id, r.session.id)),
                Caller::Human => None,
            },
            token: by.token(),
            max_links: MAX_LINKS,
            until,
            default_until: &defaults,
            event: self.event(id, by.actor(), TaskEventKind::Related, None, None),
            cancel,
        };
        let (task, added, removed, held, cancelled) = match self.store.relate_tasks(&req).await? {
            Related::Applied {
                task,
                added,
                removed,
                until: held,
                cancelled,
                ..
            } => (task, added, removed, held, cancelled),
            Related::DuplicateOfDone => return Err(TaskError::DuplicateOfDone),
            Related::Denied => {
                self.store.get_task(id).await?.ok_or(TaskError::NotFound)?;
                return Err(TaskError::NotOwner);
            }
            Related::UnknownTarget(t) => return Err(TaskError::UnknownLinkTarget(t)),
            Related::TooMany(t) => return Err(TaskError::TooManyLinks(t)),
            Related::Cycle(t) => return Err(TaskError::BlockCycle(t)),
        };
        if !added.is_empty() || !removed.is_empty() {
            self.changed(&task, TaskEventKind::Related).await;
            for other in added
                .iter()
                .map(|l| l.other(id))
                .chain(removed.iter().copied())
            {
                match self.store.get_task(other).await {
                    Ok(Some(t)) => self.changed(&t, TaskEventKind::Related).await,
                    Ok(None) => {}
                    Err(e) => eprintln!("axl: failed to read linked task {other}: {e}"),
                }
            }
        }
        if let (Some(done), Some(cancel)) = (&cancelled, &req.cancel) {
            self.after_transition(done, &cancel.event, cancel.token)
                .await;
            if let Some(m) = &cancel.message {
                self.message_created(m).await;
            }
        }
        Ok((task, held))
    }

    /// The `until` each dependency addition of `task` without an explicit one would take if
    /// its link is new (`default_until`). Whether the link is new, and so whether the default
    /// applies, is decided by the store under its write lock: an existing link keeps its own.
    async fn link_defaults(
        &self,
        task: &Task,
        adds: &[(TaskId, LinkKind)],
        until: &[(TaskId, DependUntil)],
    ) -> Result<Vec<(TaskId, DependUntil)>, TaskError> {
        let mut out = Vec::new();
        for (target, kind) in adds {
            let (stored, reversed) = kind.stored();
            if stored != LinkKind::BlockedBy || until.iter().any(|(t, _)| t == target) {
                continue;
            }
            let Some(other) = self.store.get_task(*target).await? else {
                return Err(TaskError::UnknownLinkTarget(*target));
            };
            let (dependent, blocker) = if reversed {
                (other.project_id, task)
            } else {
                (task.project_id, &other)
            };
            out.push((*target, self.default_until(dependent, blocker).await?));
        }
        Ok(out)
    }

    /// Moves the top-level task `id` under `parent`. Allowed for the human, the creating agent
    /// and the session holding the task. Refused for the task itself, a task that already has
    /// a parent (moving a child to another parent is not supported) or extra projects, a parent
    /// that is planning, done or cancelled or is the task's own subtask, and a parent outside
    /// the task's project (it must be the parent's project or one the parent spans, as for
    /// `create`). The parent's progress counts it at once, and the usual rules (the coordinator
    /// is told when it is blocked or closes, the parent consolidates when its last open child
    /// closes) apply from then on.
    pub async fn move_under(
        &self,
        by: Caller<'_>,
        id: TaskId,
        parent: TaskId,
    ) -> Result<Task, TaskError> {
        if id == parent {
            return Err(TaskError::OwnParent);
        }
        let p = self
            .store
            .get_task(parent)
            .await?
            .ok_or(TaskError::UnknownParent)?;
        let req = MoveRequest {
            task: id,
            parent,
            editor: match by {
                Caller::Agent(r) => Some((r.agent.id, r.session.id)),
                Caller::Human => None,
            },
            token: by.token(),
            event: self.event(
                id,
                by.actor(),
                TaskEventKind::MovedUnder,
                Some(format!("moved under \"{}\"", p.title)),
                Some(serde_json::json!({ "parent": parent.to_string() })),
            ),
        };
        match self.store.move_task(&req).await? {
            Moved::Moved(task) => {
                self.changed(&task, TaskEventKind::MovedUnder).await;
                self.changed(&p, TaskEventKind::MovedUnder).await;
                return Ok(task);
            }
            Moved::WaitOnAncestor(w) => {
                let title = self
                    .store
                    .get_task(w)
                    .await?
                    .map(|t| t.title)
                    .unwrap_or_default();
                return Err(TaskError::MoveMakesAncestorWait { task: w, title });
            }
            Moved::Refused => {}
        }
        // Explain the refusal from a fresh read.
        self.check_move(by, id, parent, &MoveContext::default())
            .await?;
        Err(TaskError::NotOwner)
    }

    /// Checks everything about a move that needs no lock, refusing it the way `move_under`
    /// would, so a caller combining it with other writes can refuse before writing anything.
    /// `ctx` describes the caller's other writes in the same request. The store re-checks all
    /// of it under its lock.
    pub async fn check_move(
        &self,
        by: Caller<'_>,
        id: TaskId,
        parent: TaskId,
        ctx: &MoveContext,
    ) -> Result<(), TaskError> {
        if id == parent {
            return Err(TaskError::OwnParent);
        }
        let task = self.store.get_task(id).await?.ok_or(TaskError::NotFound)?;
        let p = self
            .store
            .get_task(parent)
            .await?
            .ok_or(TaskError::UnknownParent)?;
        if !may_change(by, &task) {
            return Err(TaskError::NotOwner);
        }
        if task.parent_id.is_some() {
            return Err(TaskError::AlreadyAChild);
        }
        if ctx.adds_projects || !self.store.task_projects(id).await?.is_empty() {
            return Err(TaskError::ChildExtraProjects);
        }
        match p.status {
            TaskStatus::Planning => return Err(TaskError::PlanNotApproved(p.plan_state)),
            s @ (TaskStatus::Done | TaskStatus::Cancelled) => {
                return Err(TaskError::ParentClosed(s));
            }
            TaskStatus::Backlog if task.status != TaskStatus::Backlog => {
                return Err(TaskError::ParentInBacklog);
            }
            TaskStatus::Open if p.plan_only && task.status != TaskStatus::Backlog => {
                return Err(TaskError::ParentInBacklog);
            }
            _ => {}
        }
        // The parent and its ancestors, bounded so a corrupt hierarchy cannot hang this.
        let mut above = vec![parent];
        let mut up = p.parent_id;
        for _ in 0..MAX_CHAIN {
            let Some(a) = up else { break };
            if a == id {
                return Err(TaskError::ParentIsDescendant);
            }
            above.push(a);
            up = self.store.get_task(a).await?.and_then(|t| t.parent_id);
        }
        if p.project_id != task.project_id
            && !self
                .store
                .task_projects(parent)
                .await?
                .contains(&task.project_id)
        {
            return Err(TaskError::ChildProjectMismatch);
        }
        // No task of the moved subtree may wait on one of its new ancestors. The moved task is
        // judged by the wait it will have once the same request's status change has run;
        // its subtasks by their stored state.
        let mut subtree = vec![task];
        let mut i = 0;
        while i < subtree.len() && subtree.len() <= MAX_CHAIN {
            let t = &subtree[i];
            let stored = match t.block.as_ref().and_then(|b| b.waiting_on.as_ref()) {
                Some(WaitingOn::Task(target)) if t.status == TaskStatus::Blocked => Some(*target),
                _ => None,
            };
            let wait = match ctx.moved_wait {
                Some(pending) if i == 0 => pending,
                _ => stored,
            };
            if let Some(target) = wait
                && above.contains(&target)
            {
                return Err(TaskError::MoveMakesAncestorWait {
                    task: t.id,
                    title: t.title.clone(),
                });
            }
            let kids = self
                .store
                .list_tasks(&TaskFilter {
                    parent: Some(t.id),
                    ..TaskFilter::default()
                })
                .await?;
            subtree.extend(kids);
            i += 1;
        }
        Ok(())
    }

    /// Checks everything about a link change that needs no lock, refusing it the way `relate`
    /// would (bad input, permission, a done duplicate, a missing target, the link limit), so a
    /// caller combining it with other writes can refuse before writing anything. The store
    /// re-checks all of it under its lock.
    pub async fn check_relate(
        &self,
        by: Caller<'_>,
        id: TaskId,
        add: &[(TaskId, LinkKind)],
        remove: &[TaskId],
        until: &[(TaskId, DependUntil)],
    ) -> Result<(), TaskError> {
        let (adds, removes, duplicates) = normalize_links(id, add, remove)?;
        check_until(&adds, until)?;
        let task = self.store.get_task(id).await?.ok_or(TaskError::NotFound)?;
        if !may_change(by, &task) {
            return Err(TaskError::NotOwner);
        }
        if !duplicates.is_empty() && task.status == TaskStatus::Done {
            return Err(TaskError::DuplicateOfDone);
        }
        let links = self.store.task_links(id).await?;
        let other = |l: &TaskLink| {
            if l.task_id == id {
                l.target_id
            } else {
                l.task_id
            }
        };
        let mut mine: Vec<TaskId> = links
            .iter()
            .map(other)
            .filter(|t| !removes.contains(t))
            .collect();
        for (target, kind) in &adds {
            let Some(other) = self.store.get_task(*target).await? else {
                return Err(TaskError::UnknownLinkTarget(*target));
            };
            // A `blocked-by` link (either way round) closing a cycle through links or waits,
            // refused before any other part of an update is written; the store re-checks it
            // under its lock. The pair's own link is replaced and the links this request
            // removes are gone first (the store applies removals before additions), so
            // neither is followed.
            let (stored, reversed) = kind.stored();
            if stored == LinkKind::BlockedBy {
                let (blocked, blocker) = if reversed {
                    (*target, id)
                } else {
                    (id, *target)
                };
                let start = if reversed { task.clone() } else { other };
                let mut skip: Vec<(TaskId, TaskId)> = removes.iter().map(|r| (id, *r)).collect();
                skip.push((id, *target));
                if self.depends_on(start, blocked, &skip).await? {
                    return Err(TaskError::BlockCycle(blocker));
                }
            }
            if mine.contains(target) {
                continue;
            }
            mine.push(*target);
            // Not counting a link with this task the same request removes first.
            let theirs = self
                .store
                .task_links(*target)
                .await?
                .iter()
                .filter(|l| !(removes.contains(target) && (l.task_id == id || l.target_id == id)))
                .count();
            if theirs >= MAX_LINKS as usize {
                return Err(TaskError::TooManyLinks(*target));
            }
        }
        if mine.len() > MAX_LINKS as usize {
            return Err(TaskError::TooManyLinks(id));
        }
        Ok(())
    }

    /// Every link of task `id`, oldest first, with the task at the other end.
    pub async fn related(&self, id: TaskId) -> Result<Vec<RelatedTask>, TaskError> {
        let mut out = Vec::new();
        for link in self.store.task_links(id).await? {
            let outgoing = link.task_id == id;
            let other = if outgoing {
                link.target_id
            } else {
                link.task_id
            };
            if let Some(other) = self.store.get_task(other).await? {
                out.push(RelatedTask {
                    link,
                    outgoing,
                    other,
                });
            }
        }
        Ok(out)
    }

    /// Task `id`'s `blocked-by` links, oldest first, split by direction, each with whether
    /// its blocker is satisfied (the store's rule, `Store::unsatisfied_blockers`).
    pub async fn dependencies(&self, id: TaskId) -> Result<Dependencies, TaskError> {
        let mut out = Dependencies::default();
        let mine = self.store.unsatisfied_blockers(id).await?;
        let mut own: Option<(Option<DeliveryStage>, Option<TaskStageRow>)> = None;
        for r in self.related(id).await? {
            if r.link.kind != LinkKind::BlockedBy {
                continue;
            }
            let until = r.link.until.unwrap_or(DependUntil::Merged);
            if r.outgoing {
                let satisfied = !mine.iter().any(|b| b.id == r.other.id);
                let (blocker_stage, release) = self.own_stage(r.other.id).await?;
                out.blocked_by.push(Dependency {
                    other: r.other,
                    satisfied,
                    until,
                    blocker_stage,
                    blocker_release: release,
                });
            } else {
                let theirs = self.store.unsatisfied_blockers(r.other.id).await?;
                let satisfied = !theirs.iter().any(|b| b.id == id);
                if own.is_none() {
                    own = Some(self.own_stage(id).await?);
                }
                let (blocker_stage, release) = own.clone().unwrap_or_default();
                out.blocks.push(Dependency {
                    other: r.other,
                    satisfied,
                    until,
                    blocker_stage,
                    blocker_release: release,
                });
            }
        }
        Ok(out)
    }

    /// Task `id`'s own furthest delivery stage (its `task_stages`), and its
    /// Released stage row.
    async fn own_stage(
        &self,
        id: TaskId,
    ) -> Result<(Option<DeliveryStage>, Option<TaskStageRow>), TaskError> {
        let rows = self.store.task_stages(id).await?;
        let furthest = rows.iter().map(|s| s.stage).max();
        Ok((
            furthest,
            rows.into_iter()
                .find(|s| s.stage == DeliveryStage::Released),
        ))
    }

    /// Cancels a not-yet-closed task. Allowed for the human and for the creating agent.
    pub async fn cancel(&self, by: Caller<'_>, id: TaskId) -> Result<Task, TaskError> {
        let task = self.store.get_task(id).await?.ok_or(TaskError::NotFound)?;
        if let Caller::Agent(r) = by
            && !matches!(task.created_by, Actor::Agent(agent, _) if agent == r.agent.id)
        {
            return Err(TaskError::NotOwner);
        }
        self.unowned_transition(
            id,
            by.actor(),
            by.token(),
            &CANCELLABLE,
            TaskStatus::Cancelled,
            false,
            TaskEventKind::Cancelled,
            None,
        )
        .await
    }

    /// Cancels `id` as the human only while it is still `open` at `version`, in one guarded
    /// transition: `TaskChanged` (or `InvalidTransition`) when a claim or edit landed since
    /// that read. For automatic cancels that must not take a task from an agent.
    pub async fn cancel_if_unclaimed(&self, id: TaskId, version: i64) -> Result<Task, TaskError> {
        self.unowned_transition_at(
            id,
            Actor::Human,
            None,
            &[TaskStatus::Open],
            TaskStatus::Cancelled,
            false,
            TaskEventKind::Cancelled,
            version,
        )
        .await
    }

    /// Human only: records task `id` as `done` from `open`, `claimed`, `blocked` or `review`
    /// (a `delivering` task goes through `DeliveryService::mark_done`). The owner and lease are
    /// cleared and one `done` event "marked done by the human" (with `note` when given) is
    /// recorded; tasks waiting on it unblock and the parent rule runs, as for `complete`.
    /// `WithOpenSubtree` also marks every open task below it done with the same note, in the
    /// same transaction, deepest first (see `Store::mark_done_subtree`); `Only` leaves them
    /// open. A `done` or `cancelled` task is refused.
    pub async fn mark_done_by_human(
        &self,
        id: TaskId,
        note: Option<String>,
        scope: DoneScope,
    ) -> Result<Task, TaskError> {
        let note = note.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
        if let Some(n) = &note {
            check_body(n)?;
        }
        let mut req = self.unowned_request(
            id,
            Actor::Human,
            None,
            &HUMAN_DONE_FROM,
            TaskStatus::Done,
            true,
            TaskEventKind::Done,
            None,
        );
        req.event.note = Some(match &note {
            Some(n) => format!("{HUMAN_DONE_NOTE}: {n}"),
            None => HUMAN_DONE_NOTE.to_string(),
        });
        match scope {
            DoneScope::Only => {
                if let Some(done) = self.store.transition_task(&req).await? {
                    self.after_transition(&done, &req.event, None).await;
                    return Ok(done.task);
                }
            }
            DoneScope::WithOpenSubtree => {
                let sub = SubtreeDoneRequest { root: req };
                if let Some(done) = self.store.mark_done_subtree(&sub).await? {
                    for t in &done.transitions {
                        self.after_transition(t, &sub.root.event, None).await;
                    }
                    return Ok(done.root);
                }
            }
        }
        let task = self.store.get_task(id).await?.ok_or(TaskError::NotFound)?;
        Err(off_path(task.status, TaskStatus::Done))
    }

    /// The open tasks below `id` (not `done` or `cancelled`), parents before their children:
    /// what `mark_done_by_human` with `WithOpenSubtree` would also close.
    pub async fn open_descendants(&self, id: TaskId) -> Result<Vec<Task>, TaskError> {
        let mut open = Vec::new();
        let mut queue = std::collections::VecDeque::from([id]);
        let mut seen = std::collections::HashSet::from([id]);
        while let Some(parent) = queue.pop_front() {
            let kids = self
                .store
                .list_tasks(&TaskFilter {
                    parent: Some(parent),
                    ..TaskFilter::default()
                })
                .await?;
            for kid in kids {
                if !seen.insert(kid.id) {
                    continue;
                }
                queue.push_back(kid.id);
                if !matches!(kid.status, TaskStatus::Done | TaskStatus::Cancelled) {
                    open.push(kid);
                }
            }
        }
        Ok(open)
    }

    /// The human's **Plan this** on a backlog task whose plan is not approved: `backlog →
    /// open`, sanctioned (so the wake queue places it) and `plan_only` (so a claim plans it
    /// and never builds it). Approving the plan returns it to the backlog
    /// (`approve_plan_with`). Only the web UI calls it.
    pub async fn plan_this(&self, id: TaskId) -> Result<Task, TaskError> {
        let task = self.store.get_task(id).await?.ok_or(TaskError::NotFound)?;
        if task.status != TaskStatus::Backlog {
            return Err(TaskError::BacklogAction(
                "only a backlog task can be sent to plan",
            ));
        }
        if task.plan_state == PlanState::Approved {
            return Err(TaskError::BacklogAction(
                "its plan is already approved: press Start to build it",
            ));
        }
        // A plan-only task is planned past `blocked-by` (axl-8e68901f); building still waits.
        let blockers = self.store.unsatisfied_blockers(id).await?;
        let note = if blockers.is_empty() {
            "the human wants a plan, not the work; queued for planning".to_string()
        } else {
            let ids: Vec<String> = blockers.iter().map(|b| short_id(b.id)).collect();
            format!(
                "the human wants a plan, not the work; queued for planning now; building \
                 waits on blocked-by {}",
                ids.join(", ")
            )
        };
        let req = TransitionRequest {
            end_live_run: false,
            task: id,
            from: vec![TaskStatus::Backlog],
            to: Some(TaskStatus::Open),
            owner: None,
            lease: LeaseUpdate::Clear,
            clear_owner: true,
            now: self.clock.now(),
            token: None,
            event: self.event(
                id,
                Actor::Human,
                TaskEventKind::PlanRequested,
                Some(note),
                None,
            ),
            plan_from: Some(vec![
                PlanState::None,
                PlanState::Drafting,
                PlanState::Submitted,
                PlanState::ChangesRequested,
            ]),
            plan_to: None,
            message: None,
            latest_plan: None,
            archive_plans: false,
            block: None,
            unblock: None,
            lease_epoch: None,
            version: Some(task.version),
            sanctioned: Some(true),
            plan_only: Some(true),
        };
        let Some(done) = self.store.transition_task(&req).await? else {
            return Err(TaskError::TaskChanged);
        };
        self.after_transition(&done, &req.event, None).await;
        // This is an explicit human request for work. Use the normal new-task wake path;
        // `plan_only` ensures the claim writes a plan without starting implementation.
        self.announce(&done.task, Caller::Human).await;
        Ok(done.task)
    }

    /// The human's **Start** on a backlog task (or on a started epic with children still in
    /// the backlog): every backlog task in its subtree becomes `open`, leaves sanctioned and
    /// tasks with children left as unsanctioned containers, and its backlog ancestors become
    /// containers too (`Store::start_backlog`). Nobody is woken directly: the wake queue
    /// places the sanctioned leaves under the usual caps. Returns every task it moved, the
    /// one Start was pressed on first when it moved. Only the web UI calls it.
    pub async fn start(&self, id: TaskId) -> Result<Vec<Task>, TaskError> {
        if self.store.get_task(id).await?.is_none() {
            return Err(TaskError::NotFound);
        }
        let req = StartRequest {
            task: id,
            now: self.clock.now(),
            event: self.event(
                id,
                Actor::Human,
                TaskEventKind::Started,
                Some(
                    "started by the human; the wake queue places it on the next idle session"
                        .into(),
                ),
                None,
            ),
        };
        let mut moved = self.store.start_backlog(&req).await?;
        if moved.is_empty() {
            return Err(TaskError::BacklogAction(
                "nothing here is in the backlog, or it sits under a task being planned only: \
                 decide that plan first",
            ));
        }
        moved.sort_by_key(|t| t.id != id);
        for task in &moved {
            self.changed(task, TaskEventKind::Started).await;
        }
        Ok(moved)
    }

    /// Starts a backlog subtree and assigns the selected durable destination in one store
    /// transaction. The target worker may deliver the wake or run after this returns.
    pub async fn start_and_assign(
        &self,
        id: TaskId,
        assignment: &BacklogDispatchAssignment,
    ) -> Result<Vec<Task>, TaskError> {
        if self.store.get_task(id).await?.is_none() {
            return Err(TaskError::NotFound);
        }
        let req = StartRequest {
            task: id,
            now: self.clock.now(),
            event: self.event(
                id,
                Actor::Human,
                TaskEventKind::Started,
                Some("started by the human and assigned to the selected destination".into()),
                None,
            ),
        };
        let mut moved = self
            .store
            .start_backlog_and_assign(&req, assignment)
            .await?;
        if moved.is_empty() {
            return Err(TaskError::BacklogAction(
                "nothing here is in the backlog, or it sits under a task being planned only: decide that plan first",
            ));
        }
        moved.sort_by_key(|t| t.id != id);
        for task in &moved {
            self.changed(task, TaskEventKind::Started).await;
        }
        Ok(moved)
    }

    /// The backlog tasks a Start on `id` would move, and how many of them are blocked by a
    /// task still in the backlog (for the Start confirmation).
    pub async fn start_preview(&self, id: TaskId) -> Result<(u32, u32), TaskError> {
        let task = self.store.get_task(id).await?.ok_or(TaskError::NotFound)?;
        let mut out = self.start_previews(std::slice::from_ref(&task)).await?;
        Ok(out.remove(&id).unwrap_or_default())
    }

    /// `start_preview` for each of `roots`, in a bounded number of reads: one
    /// `children_of` per depth of the deepest tree, one blockers read for every parked task
    /// and one read of those blockers. Each root is judged as `start_preview` judges it
    /// alone: a blocker still in the backlog gates a task unless that root's Start moves it
    /// too.
    pub async fn start_previews(
        &self,
        roots: &[Task],
    ) -> Result<HashMap<TaskId, (u32, u32)>, TaskError> {
        // As `Store::start_backlog` walks: not below a task being planned only (the root too).
        let planned =
            |t: &Task| t.plan_only && matches!(t.status, TaskStatus::Open | TaskStatus::Planning);
        let mut kids: HashMap<TaskId, Vec<Task>> = HashMap::new();
        let mut expanded: HashSet<TaskId> = HashSet::new();
        let mut frontier: Vec<TaskId> = roots
            .iter()
            .filter(|t| !planned(t))
            .map(|t| t.id)
            .filter(|id| expanded.insert(*id))
            .collect();
        while !frontier.is_empty() {
            let children = self.store.children_of(&frontier).await?;
            frontier = children
                .iter()
                .filter(|k| !planned(k))
                .map(|k| k.id)
                .filter(|id| expanded.insert(*id))
                .collect();
            for kid in children {
                if let Some(parent) = kid.parent_id {
                    kids.entry(parent).or_default().push(kid);
                }
            }
        }
        // Each root's parked tasks, walked in memory as `start_preview` walked the store.
        let parked_of: Vec<(TaskId, HashSet<TaskId>)> = roots
            .iter()
            .map(|root| {
                let mut parked = HashSet::new();
                if root.status == TaskStatus::Backlog {
                    parked.insert(root.id);
                }
                let mut queue = if planned(root) {
                    Vec::new()
                } else {
                    vec![root.id]
                };
                let mut seen = HashSet::from([root.id]);
                while let Some(parent) = queue.pop() {
                    for kid in kids.get(&parent).into_iter().flatten() {
                        if !seen.insert(kid.id) {
                            continue;
                        }
                        if kid.status == TaskStatus::Backlog {
                            parked.insert(kid.id);
                        }
                        if !planned(kid) {
                            queue.push(kid.id);
                        }
                    }
                }
                (root.id, parked)
            })
            .collect();
        let all: Vec<TaskId> = parked_of
            .iter()
            .flat_map(|(_, p)| p.iter().copied())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let pairs = if all.is_empty() {
            Vec::new()
        } else {
            self.store.unsatisfied_blockers_of(&all).await?
        };
        let ids: Vec<TaskId> = pairs
            .iter()
            .map(|(_, b)| b.id)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let backlog_blockers: HashSet<TaskId> = if ids.is_empty() {
            HashSet::new()
        } else {
            self.store
                .get_tasks(&ids)
                .await?
                .into_iter()
                .filter(|b| b.status == TaskStatus::Backlog)
                .map(|b| b.id)
                .collect()
        };
        Ok(parked_of
            .into_iter()
            .map(|(root, parked)| {
                let gated: HashSet<TaskId> = pairs
                    .iter()
                    .filter(|(t, b)| {
                        parked.contains(t)
                            && backlog_blockers.contains(&b.id)
                            && !parked.contains(&b.id)
                    })
                    .map(|(t, _)| *t)
                    .collect();
                (root, (parked.len() as u32, gated.len() as u32))
            })
            .collect())
    }

    /// The human's **Move to backlog**: an `open` task nobody holds, or a plan-only task
    /// being planned (`open` or `planning`, which ends the planning claim and tells the
    /// planner), goes to the backlog, unsanctioned and no longer `plan_only`. An approved
    /// plan is kept. Refused for a task with a child that is not in the backlog (nothing
    /// started sits under a backlog task). Only the web UI calls it.
    pub async fn move_to_backlog(&self, id: TaskId) -> Result<Task, TaskError> {
        let task = self.store.get_task(id).await?.ok_or(TaskError::NotFound)?;
        let from = match (task.status, task.plan_only) {
            (TaskStatus::Open, _) => TaskStatus::Open,
            (TaskStatus::Planning, true) => TaskStatus::Planning,
            _ => {
                return Err(TaskError::BacklogAction(
                    "only an open task nobody holds, or one being planned from the backlog, \
                     moves to the backlog; release held work first",
                ));
            }
        };
        let children = self
            .store
            .list_tasks(&TaskFilter {
                parent: Some(id),
                ..TaskFilter::default()
            })
            .await?;
        if children.iter().any(|c| {
            !matches!(
                c.status,
                TaskStatus::Backlog | TaskStatus::Done | TaskStatus::Cancelled
            )
        }) {
            return Err(TaskError::BacklogAction(
                "it has a started subtask: a started task never sits under a backlog task",
            ));
        }
        let now = self.clock.now();
        let message = task.owner_session_id.map(|owner| Message {
            id: MessageId::new(),
            project_id: Some(task.project_id),
            from: Actor::Human,
            to: Address::Session(owner),
            subject: Some("moved to the backlog".into()),
            body: format!(
                "The human moved \"{}\" back to the backlog. It is no longer yours: stop \
                 planning it.",
                task.title
            ),
            importance: Importance::High,
            task_id: Some(id),
            reply_to: None,
            created_at: now,
            kind: MessageKind::System,
            options: Vec::new(),
        });
        let req = TransitionRequest {
            end_live_run: false,
            task: id,
            from: vec![from],
            to: Some(TaskStatus::Backlog),
            owner: None,
            lease: LeaseUpdate::Clear,
            clear_owner: true,
            now,
            token: None,
            event: self.event(
                id,
                Actor::Human,
                TaskEventKind::Backlogged,
                Some("moved to the backlog by the human".into()),
                Some(serde_json::json!({ "reason": "human" })),
            ),
            plan_from: None,
            // A plan in progress is dropped; an approved one is kept (`PlanState::None` keeps
            // it).
            plan_to: Some(PlanState::None),
            message: message.clone(),
            latest_plan: None,
            archive_plans: true,
            block: None,
            unblock: None,
            lease_epoch: None,
            version: Some(task.version),
            sanctioned: Some(false),
            plan_only: Some(false),
        };
        let Some(done) = self.store.transition_task(&req).await? else {
            return Err(TaskError::TaskChanged);
        };
        self.after_transition(&done, &req.event, None).await;
        if let Some(m) = &message {
            self.message_created(m).await;
        }
        Ok(done.task)
    }

    /// Human only: takes the task away from its owner and reopens it. A sanctioned task is
    /// routed again.
    pub async fn force_release(&self, id: TaskId) -> Result<Task, TaskError> {
        let current = self.store.get_task(id).await?.ok_or(TaskError::NotFound)?;
        if !self
            .lifecycle
            .may_release(&current, crate::service::lifecycle::ReleaseBy::Human)
        {
            return Err(TaskError::ReleaseRefused);
        }
        let from = [
            TaskStatus::Planning,
            TaskStatus::Claimed,
            TaskStatus::Blocked,
            TaskStatus::Review,
            TaskStatus::Delivering,
        ];
        let task = self
            .unowned_transition_at(
                id,
                Actor::Human,
                None,
                &from,
                TaskStatus::Open,
                true,
                TaskEventKind::ForceReleased,
                current.version,
            )
            .await?;
        self.reroute(&task).await;
        Ok(task)
    }

    /// A fleet run ended without progress (plan §5.3): reopens task `id` from `claimed` or
    /// `planning` while the run's `session` still holds it, as Axle, with the note "fleet
    /// run R ended without completing; released". `None` when the guard missed (someone
    /// else holds it now, or it moved on).
    pub async fn release_after_run(
        &self,
        id: TaskId,
        session: SessionId,
        run_short: &str,
    ) -> Result<Option<Task>, TaskError> {
        let mut req = self.unowned_request(
            id,
            Actor::Human,
            None,
            &[TaskStatus::Claimed, TaskStatus::Planning],
            TaskStatus::Open,
            true,
            TaskEventKind::Released,
            None,
        );
        req.owner = Some(session);
        // The run already ended; a retry it queued must survive the release.
        req.end_live_run = false;
        req.event.note = Some(format!(
            "fleet run {run_short} ended without completing; released"
        ));
        req.event.payload = Some(serde_json::json!({ "by": "fleet", "run": run_short }));
        match self.store.transition_task(&req).await? {
            Some(done) => {
                self.after_transition(&done, &req.event, None).await;
                Ok(Some(done.task))
            }
            None => Ok(None),
        }
    }

    /// The lifecycle policy's decision on a stale holder of a task in `project`
    /// (`LifecyclePolicy::stall`); `service::stalls::apply` carries it out.
    pub fn stall_decision(
        &self,
        project: ProjectId,
        input: &crate::service::lifecycle::StallInput,
    ) -> crate::service::lifecycle::StallDecision {
        self.lifecycle.stall(project, input)
    }

    /// The stall policy's release (`LifecyclePolicy::stall`): takes a `blocked`, `review` or
    /// `delivering` task from a holder whose agent made no tool call in any session after
    /// `quiet_before`, and reopens it (an approved plan is kept). Guarded in the store on the owner and
    /// version read in `task`, on the quiet time, and on what it waits on (never a task
    /// waiting on the human or on another task); `None` when the guard missed. The event is
    /// Axle's `force_released` with the payload `{"by": "stall", "quiet_hours"}`, written
    /// with a note in the task's thread.
    pub async fn release_stale_holder(
        &self,
        task: &Task,
        quiet_before: time::OffsetDateTime,
    ) -> Result<Option<Task>, TaskError> {
        let Some(owner) = task.owner_session_id else {
            return Ok(None);
        };
        let now = self.clock.now();
        let hours = (now - quiet_before).whole_hours();
        let note = format!(
            "Released by Axle: no session of its holder made a tool call for {hours} hour{}.",
            if hours == 1 { "" } else { "s" }
        );
        let message = Message {
            id: MessageId::new(),
            project_id: Some(task.project_id),
            from: Actor::Human,
            to: Address::Task(task.id),
            subject: Some("Released a stale holder".to_string()),
            body: format!("{note} The task is open again for any agent to claim."),
            importance: Importance::Normal,
            task_id: Some(task.id),
            reply_to: None,
            created_at: now,
            kind: MessageKind::System,
            options: Vec::new(),
        };
        let req = TransitionRequest {
            owner: Some(owner),
            lease_epoch: None,
            version: Some(task.version),
            event: self.event(
                task.id,
                Actor::Human,
                TaskEventKind::ForceReleased,
                Some(note.clone()),
                Some(serde_json::json!({ "by": "stall", "quiet_hours": hours })),
            ),
            ..self.unowned_request(
                task.id,
                Actor::Human,
                None,
                &[
                    TaskStatus::Blocked,
                    TaskStatus::Review,
                    TaskStatus::Delivering,
                ],
                TaskStatus::Open,
                true,
                TaskEventKind::ForceReleased,
                Some((note, message)),
            )
        };
        let guard = crate::store::StaleRelease {
            task: task.id,
            owner,
            version: task.version,
            quiet_before,
        };
        let Some(done) = self.store.release_stale_holder(&guard, &req).await? else {
            return Ok(None);
        };
        self.after_transition(&done, &req.event, None).await;
        self.reroute(&done.task).await;
        Ok(Some(done.task))
    }

    /// The stall policy's escalation (`StallDecision::Escalate`): a stale holder Axle will not
    /// release because its work is not pushed. Tells the human in a high-importance note,
    /// written with a `stall_escalated` event by a transition that changes nothing, under the
    /// stale release's guard (owner, version, waits, no tool call after `quiet_since`), so of
    /// two workers only one writes and a holder back at work is not reported. Once until
    /// something else happens on the task: `None` when its newest event (bookkeeping aside)
    /// is already an escalation, or the guard missed.
    pub async fn escalate_stale_holder(
        &self,
        task: &Task,
        quiet_since: time::OffsetDateTime,
    ) -> Result<Option<Task>, TaskError> {
        // Not `at >= quiet_since`: without a tool call the quiet time falls back to the
        // task's update time, which this escalation's own write moves.
        // Bookkeeping (a Needs you card hidden, Axle's wake notes) is not a change: hiding
        // the card must not bring the note back.
        let events = self.store.task_events(task.id).await?;
        let newest = events.iter().rev().find(|e| {
            !e.kind.is_needs_you()
                && !matches!(
                    e.kind,
                    TaskEventKind::Queued
                        | TaskEventKind::NotRouted
                        | TaskEventKind::Routed
                        | TaskEventKind::WakeSent
                        | TaskEventKind::WakeFailed
                        | TaskEventKind::WakeDeferred
                        | TaskEventKind::AutonomyNudged
                        | TaskEventKind::WakeForced
                )
        });
        if newest.is_some_and(|e| e.kind == TaskEventKind::StallEscalated) {
            return Ok(None);
        }
        let now = self.clock.now();
        let hours = (now - quiet_since).whole_hours();
        let held = match self.store.task_workspace(task.id).await? {
            Some(ws) => format!(" on {} at {}", ws.host, ws.path),
            None => String::new(),
        };
        let note = format!(
            "Not released: no session of its holder made a tool call for {hours} hour{}, but \
             its work is not pushed{held}.",
            if hours == 1 { "" } else { "s" }
        );
        let message = Message {
            id: MessageId::new(),
            project_id: Some(task.project_id),
            from: Actor::Human,
            to: Address::Human,
            subject: Some(prefixed("Stale holder with unpushed work: ", &task.title)),
            body: format!(
                "{note} Push it from that host, or release the task yourself and recover the \
                 work there."
            ),
            importance: Importance::High,
            task_id: Some(task.id),
            reply_to: None,
            created_at: now,
            kind: MessageKind::System,
            options: Vec::new(),
        };
        let req = TransitionRequest {
            to: None,
            lease: LeaseUpdate::Keep,
            plan_to: None,
            unblock: None,
            lease_epoch: None,
            version: Some(task.version),
            event: self.event(
                task.id,
                Actor::Human,
                TaskEventKind::StallEscalated,
                Some(note.clone()),
                Some(serde_json::json!({ "by": "stall", "quiet_hours": hours })),
            ),
            ..self.unowned_request(
                task.id,
                Actor::Human,
                None,
                &[task.status],
                task.status,
                false,
                TaskEventKind::StallEscalated,
                Some((note, message.clone())),
            )
        };
        let Some(owner) = task.owner_session_id else {
            return Ok(None);
        };
        let guard = crate::store::StaleRelease {
            task: task.id,
            owner,
            version: task.version,
            quiet_before: quiet_since,
        };
        // The release's guarded write runs any transition; this one keeps the status.
        let Some(done) = self.store.release_stale_holder(&guard, &req).await? else {
            return Ok(None);
        };
        self.after_transition(&done, &req.event, None).await;
        self.message_created(&message).await;
        Ok(Some(done.task))
    }

    /// Autonomy's stop: blocks `id` on the human after `nudges` resume nudges without progress
    /// since `since` (the count's re-arm point). Only from `claimed`, only while `owner` still
    /// holds it at `version`, and only when no progress or re-arm was recorded since `since`
    /// (checked in the write's transaction, since declaring paths does not move the version);
    /// otherwise `None`, and the next pass looks again. The block detail is Axle's own text
    /// (`waiting_on: human`), the event is Axle's with the payload
    /// `{"by": "autonomy", "nudges", "since"}`, and the change is published like any block.
    pub async fn block_for_autonomy(
        &self,
        id: TaskId,
        owner: SessionId,
        version: i64,
        nudges: u32,
        since: time::OffsetDateTime,
    ) -> Result<Option<Task>, TaskError> {
        let Some(task) = self.store.get_task(id).await? else {
            return Ok(None);
        };
        if task.status != TaskStatus::Claimed
            || task.owner_session_id != Some(owner)
            || task.version != version
        {
            return Ok(None);
        }
        let Some(agent) = task.owner_agent_id else {
            return Ok(None);
        };
        let reason = format!(
            "No progress after {nudges} autonomous nudge{}",
            if nudges == 1 { "" } else { "s" }
        );
        let unblock = "Reply in the thread to send the agent on, or release the task. Axle \
                       will not nudge it again until something changes."
            .to_string();
        let since_text = since
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_default();
        let payload = serde_json::json!({
            "by": "autonomy",
            "nudges": nudges,
            "since": since_text,
            "waiting_on": WaitingOn::Human.to_json(),
            "unblock": unblock,
        });
        let req = TransitionRequest {
            end_live_run: false,
            task: id,
            from: vec![TaskStatus::Claimed],
            to: Some(TaskStatus::Blocked),
            owner: Some(owner),
            lease: LeaseUpdate::Clear,
            clear_owner: false,
            now: self.clock.now(),
            token: None,
            event: self.event(
                id,
                Actor::Human,
                TaskEventKind::Blocked,
                Some(reason.clone()),
                Some(payload),
            ),
            plan_from: None,
            plan_to: None,
            message: None,
            latest_plan: None,
            archive_plans: false,
            block: Some(BlockWrite {
                ask: None,
                options: None,
                question_revision: None,
                question_since: None,
                reason: Some(reason),
                waiting_on: Some(WaitingOn::Human),
                unblock: Some(unblock),
                until: None,
                record_previous: false,
            }),
            unblock: Some(self.unblock_rule()),
            lease_epoch: None,
            version: Some(version),
            sanctioned: None,
            plan_only: None,
        };
        // The progress and re-arm marks are checked in the write's own transaction: a path
        // declaration or a human post that lands after the pass's read makes it miss.
        let guard = crate::store::AutonomyBlock {
            task: id,
            owner,
            owner_agent: agent,
            version,
            since,
        };
        let Some(done) = self.store.block_for_autonomy(&guard, &req).await? else {
            return Ok(None);
        };
        self.after_transition(&done, &req.event, None).await;
        Ok(Some(done.task))
    }

    /// Heartbeat renewal: extends the session's live `claimed` leases to `now + ttl` (per
    /// task TTL, else the server's), but
    /// only while the session made a tool call within `idle_renew_cap`. Returns how many
    /// leases were extended.
    pub async fn renew_by_heartbeat(&self, session: SessionId) -> Result<u64, TaskError> {
        Ok(self.renew_unless_idle(session, false).await?.unwrap_or(0))
    }

    /// Heartbeat renewal when the bridge has recently observed activity in its local worktree.
    pub async fn renew_by_workspace_heartbeat(&self, session: SessionId) -> Result<u64, TaskError> {
        Ok(self.renew_unless_idle(session, true).await?.unwrap_or(0))
    }

    /// `renew_by_heartbeat`, saying when nothing was renewed because of the idle cap (or an
    /// unknown session): `None` then, else how many leases were extended.
    async fn renew_unless_idle(
        &self,
        session: SessionId,
        workspace_live: bool,
    ) -> Result<Option<u64>, TaskError> {
        let Some(s) = self.store.get_session(session).await? else {
            return Ok(None);
        };
        let now = self.clock.now();
        let idle_cap = if workspace_live {
            Duration::hours(6)
        } else {
            self.idle_renew_cap
        };
        if now - s.last_tool_call_at >= idle_cap {
            return Ok(None);
        }
        Ok(Some(
            self.store
                .extend_session_leases(session, now, self.lease_ttl())
                .await?,
        ))
    }

    /// `renew_by_heartbeat` for the request path (tool calls, hook activity, heartbeats), at
    /// most as often as the session's throttle allows: every `RENEW_EVERY`, or a quarter of
    /// its shortest live lease TTL if that is sooner. A session that holds no live lease is
    /// checked with a read and never written. A claim through this service makes the next
    /// renewal due at once (see `changed`), and `renew_for_resume` is never throttled.
    ///
    /// A check the idle cap refused (a heartbeat-only session) does not use the slot: the
    /// session's next request checks again, so activity after a long idle spell renews at
    /// once instead of waiting out the interval with a lease about to lapse. Heartbeats
    /// alone still never renew past the cap.
    pub async fn renew_if_due(
        &self,
        session: SessionId,
        workspace_live: bool,
    ) -> Result<u64, TaskError> {
        let Some(ticket) = self.throttle.renewal_due(session) else {
            return Ok(0);
        };
        let renewed = async {
            let now = self.clock.now();
            let shortest = self
                .store
                .shortest_live_lease(session, now, self.lease_ttl())
                .await?;
            let n = match shortest {
                Some(_) => self.renew_unless_idle(session, workspace_live).await?,
                None => Some(0),
            };
            Ok::<_, TaskError>((n, shortest))
        }
        .await;
        match renewed {
            Ok((Some(n), shortest)) => {
                self.throttle.renewed(session, ticket, shortest);
                Ok(n)
            }
            Ok((None, _)) => {
                self.throttle.leases_changed(session);
                Ok(0)
            }
            Err(e) => {
                self.throttle.leases_changed(session);
                Err(e)
            }
        }
    }

    /// Records the caller's workspace on every task its session holds (automatic capture, on
    /// `task_claim`, `task_post`, `task_complete`, the PreCompact hook and resuming). A value
    /// set with `task_update` for the same owner and a different path is kept. Returns how
    /// many tasks changed.
    pub async fn capture_workspace(
        &self,
        caller: &Resolved,
        ws: &WorkspaceInput,
    ) -> Result<usize, TaskError> {
        let changed = self
            .store
            .record_workspace(&self.workspace_write(caller, ws, None))
            .await?;
        for t in &changed {
            self.changed(t, TaskEventKind::Workspace).await;
        }
        Ok(changed.len())
    }

    /// Records a `git push` the caller's hook saw (`POST /v1/push`) on the tasks the session
    /// holds there (`Store::record_push`). The worktree path and branch are checked like a
    /// workspace's, the head must be a hex commit id. Returns the tasks recorded.
    #[allow(clippy::too_many_arguments)]
    pub async fn record_push(
        &self,
        caller: &Resolved,
        path: &str,
        branch: &str,
        head: &str,
        unpushed: bool,
        watched: bool,
        observed_at: Option<time::OffsetDateTime>,
        sent_at: Option<time::OffsetDateTime>,
    ) -> Result<Vec<TaskId>, TaskError> {
        let ws = WorkspaceInput::new(path, Some(branch))?;
        let now = self.clock.now();
        let Some(branch) = ws.branch else {
            return Err(TaskError::InvalidField {
                field: "branch",
                reason: "is required",
            });
        };
        let head = head.trim();
        if !matches!(head.len(), 40 | 64) || !head.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(TaskError::InvalidField {
                field: "head",
                reason: "must be a full hex commit id",
            });
        }
        Ok(self
            .store
            .record_push(&PushWrite {
                session: caller.session.id,
                path: &ws.path,
                branch: &branch,
                head: &head.to_ascii_lowercase(),
                unpushed,
                watched,
                // The hook's own clock orders its reports (absent: now, for an older hook);
                // shifted by its skew, `now - sent_at` (none without `sent_at`), and capped
                // at now, the same moment is compared with workspace moves in server time.
                observed: observed_at.unwrap_or(now),
                observed_server: observed_at
                    .map_or(now, |o| {
                        o + sent_at.map_or(time::Duration::ZERO, |s| now - s)
                    })
                    .min(now),
            })
            .await?)
    }

    /// Stores the changed hunks a push report carried (`POST /v1/push` `hunks`) on `tasks`,
    /// the ones `record_push` recorded that push on, for `branch` at `head`. The set is
    /// capped (`delivery::hunks::cap`) whatever the hook sent, and timed like the push in
    /// server time. Returns how many tasks took it (a newer set stands).
    pub async fn record_push_hunks(
        &self,
        tasks: &[TaskId],
        branch: &str,
        head: &str,
        set: crate::delivery::hunks::HunkSet,
        observed_at: Option<time::OffsetDateTime>,
        sent_at: Option<time::OffsetDateTime>,
    ) -> Result<usize, TaskError> {
        let now = self.clock.now();
        let set = crate::delivery::hunks::cap(set);
        let head = head.trim().to_ascii_lowercase();
        let observed = observed_at
            .map_or(now, |o| {
                o + sent_at.map_or(time::Duration::ZERO, |s| now - s)
            })
            .min(now);
        let mut took = 0;
        for &task in tasks {
            let before = self.notifier().region_partners(task).await;
            let written = self
                .store
                .record_branch_hunks(&crate::store::BranchHunksWrite {
                    task,
                    branch: branch.trim(),
                    head: &head,
                    source: crate::store::HunkSource::Hook,
                    set: &set,
                    observed,
                    now,
                })
                .await?;
            took += usize::from(written);
            if written {
                self.notifier().region_overlap_notes(task, &before).await;
            }
        }
        Ok(took)
    }

    /// Sets a task's workspace explicitly (`task_update workspace`), for its creator or the
    /// session holding it. It then wins over automatic capture from a different path until
    /// the task's owner changes. Setting the value it already has is a no-op.
    pub async fn set_workspace(
        &self,
        caller: &Resolved,
        id: TaskId,
        ws: &WorkspaceInput,
    ) -> Result<Task, TaskError> {
        let changed = self
            .store
            .record_workspace(&self.workspace_write(caller, ws, Some(id)))
            .await?;
        if let Some(task) = changed.into_iter().next() {
            self.changed(&task, TaskEventKind::Workspace).await;
            return Ok(task);
        }
        let task = self.store.get_task(id).await?.ok_or(TaskError::NotFound)?;
        if matches!(task.status, TaskStatus::Done | TaskStatus::Cancelled) {
            return Err(TaskError::Closed(task.status));
        }
        let creator = task.created_by.ids().0 == Some(caller.agent.id);
        let holder =
            task.owner_session_id == Some(caller.session.id) && HELD.contains(&task.status);
        if creator || holder {
            // Allowed, and the value was already this one.
            return Ok(task);
        }
        Err(
            if self.store.session_held_task(id, caller.session.id).await? {
                TaskError::LeaseLost
            } else {
                TaskError::NotOwner
            },
        )
    }

    /// Replaces the paths task `id` declares it touches (advisory file reservations; see
    /// `store::normalize_paths` for what is accepted), for the session holding it, and returns
    /// the declaration with the other live tasks in its project whose reservations overlap.
    /// Warns, never blocks. A changed set records a `paths_declared` event; the task and each
    /// overlapping task are published so open boards refresh their overlap chips.
    pub async fn declare_paths(
        &self,
        caller: &Resolved,
        id: TaskId,
        paths: &[String],
    ) -> Result<(PathsDeclared, Vec<Overlap>), TaskError> {
        let paths = normalize_paths(paths)?;
        let now = self.clock.now();
        let declared = self
            .store
            .declare_paths(&PathsDeclaration {
                task: id,
                session: caller.session.id,
                actor: actor_of(caller),
                paths: &paths,
                now,
                token: Some(caller.session.token_id),
            })
            .await?;
        let Some(declared) = declared else {
            self.check_declare(caller, id).await?;
            // Held a moment ago but not now: the lease lapsed in between.
            return Err(TaskError::LeaseLost);
        };
        let live = self
            .store
            .live_reservations(Some(declared.task.project_id), now)
            .await?;
        let mut overlaps = overlaps_with(
            declared.task.id,
            declared.task.project_id,
            &declared.paths,
            &live,
        );
        self.add_regions(
            declared.task.project_id,
            &[declared.task.id],
            &mut overlaps,
            true,
        )
        .await?;
        self.add_branches(&mut overlaps).await?;
        if declared.changed() {
            self.changed(&declared.task, TaskEventKind::PathsDeclared)
                .await;
            for o in &overlaps {
                self.changed(&o.task, TaskEventKind::PathsDeclared).await;
            }
        }
        Ok((declared, overlaps))
    }

    /// Whether `caller` may declare paths on `id` now (it holds the task with a live lease),
    /// as the error `declare_paths` would give. Writes nothing.
    pub async fn check_declare(&self, caller: &Resolved, id: TaskId) -> Result<(), TaskError> {
        let task = self.store.get_task(id).await?.ok_or(TaskError::NotFound)?;
        if matches!(task.status, TaskStatus::Done | TaskStatus::Cancelled) {
            return Err(TaskError::Closed(task.status));
        }
        let now = self.clock.now();
        let holds = task.owner_session_id == Some(caller.session.id)
            && HELD.contains(&task.status)
            && task.lease_expires_at.is_none_or(|t| t > now);
        if holds {
            return Ok(());
        }
        Err(
            if self.store.session_held_task(id, caller.session.id).await? {
                TaskError::LeaseLost
            } else {
                TaskError::NotOwner
            },
        )
    }

    /// `task`'s live reservations, by source, and the other live tasks in its project they
    /// overlap (all sources on both sides).
    pub async fn reservations(&self, task: &Task) -> Result<TaskReservations, TaskError> {
        let live = self
            .store
            .live_reservations(Some(task.project_id), self.clock.now())
            .await?;
        let mine = paths_of(task.id, &live);
        let overlaps = overlaps_with(task.id, task.project_id, &mine, &live);
        let (declared, _) = source_paths(task.id, ReservationSource::Declared, &live);
        let (pr_paths, pr) = source_paths(task.id, ReservationSource::Pr, &live);
        Ok(TaskReservations {
            declared,
            pr_paths,
            pr,
            overlaps,
        })
    }

    /// The git guard's check (`POST /v1/reservations/check`): the other live tasks in
    /// `project` whose reservations overlap `files` (repo-relative file names, read as literal
    /// paths like a PR's files). Tasks `session` holds are left out: they are the committer's
    /// own work. Read-only; at most `MAX_CHECK_FILES` files are looked at.
    pub async fn check_files(
        &self,
        project: ProjectId,
        files: &[String],
        session: Option<SessionId>,
    ) -> Result<FilesCheck, TaskError> {
        let over = files.len().saturating_sub(crate::store::MAX_CHECK_FILES);
        let files = &files[..files.len() - over];
        let (mine, skipped) = pr_file_globs(files);
        if mine.is_empty() {
            return Ok(FilesCheck {
                checked: 0,
                skipped: skipped + over,
                overlaps: Vec::new(),
            });
        }
        let live = self
            .store
            .live_reservations(Some(project), self.clock.now())
            .await?;
        let mut overlaps = overlaps_except(project, &mine, &live, |t| {
            session.is_some() && t.owner_session_id == session
        });
        // The committer's work is the tasks its session holds here. Their pushed hunks name
        // shared code, but they are not the staged change, so nothing is dropped.
        if let Some(s) = session
            && !overlaps.is_empty()
        {
            let held: Vec<TaskId> = self
                .held_by_session(project, s)
                .await?
                .iter()
                .map(|t| t.id)
                .collect();
            self.add_regions(project, &held, &mut overlaps, false)
                .await?;
        }
        self.add_branches(&mut overlaps).await?;
        Ok(FilesCheck {
            checked: mine.len(),
            skipped: skipped + over,
            overlaps,
        })
    }

    /// The live tasks in `project` that `session` holds (planning or claimed, lease not yet
    /// expired), oldest first: the git guard's main-branch warning names them. Read-only.
    pub async fn held_by_session(
        &self,
        project: ProjectId,
        session: SessionId,
    ) -> Result<Vec<Task>, TaskError> {
        let now = self.clock.now();
        let mut held = Vec::new();
        for status in [TaskStatus::Planning, TaskStatus::Claimed] {
            let tasks = self
                .store
                .list_tasks(&TaskFilter {
                    project: Some(project),
                    status: Some(status),
                    ..Default::default()
                })
                .await?;
            held.extend(tasks.into_iter().filter(|t| {
                t.owner_session_id == Some(session) && t.lease_expires_at.is_some_and(|e| e > now)
            }));
        }
        held.sort_by_key(|t| (t.created_at, t.id));
        Ok(held)
    }

    /// Refines path overlaps with the region model (`delivery::regions`): when `mine` (the
    /// caller's tasks) and an overlapping task both have pushed hunks in `project`, the
    /// overlap gets `severity` `SameRegion` and its `regions` if they change the same code.
    /// With `may_drop`, it is dropped only when the hunks settle that nothing else is at
    /// stake: neither set was cut short, every set has the same known merge base (line
    /// numbers against different bases do not compare), and each of the caller's overlapping
    /// paths is a file only edited in place (no rename, delete, new file or mode change on
    /// either side), and a file
    /// both branches change, in different code (a newly declared path, a glob, or a file
    /// only one side changes keeps the warning). Every other overlap keeps the path overlap
    /// (`severity` `None`). A branch both sides hold is the same work, not compared.
    async fn add_regions(
        &self,
        project: ProjectId,
        mine: &[TaskId],
        overlaps: &mut Vec<Overlap>,
        may_drop: bool,
    ) -> Result<(), TaskError> {
        use crate::delivery::regions::{RegionOverlap, Severity, compare};
        if overlaps.is_empty() || mine.is_empty() {
            return Ok(());
        }
        let rows = self.store.live_branch_hunks(Some(project)).await?;
        let own: Vec<_> = rows
            .iter()
            .filter(|(_, r)| mine.contains(&r.task))
            .collect();
        if own.is_empty() {
            return Ok(());
        }
        overlaps.retain_mut(|o| {
            let theirs: Vec<_> = rows.iter().filter(|(_, r)| r.task == o.task.id).collect();
            if theirs.is_empty() {
                return true;
            }
            let mut shared = RegionOverlap::default();
            for (_, m) in &own {
                for (_, t) in theirs.iter().filter(|(_, t)| t.branch != m.branch) {
                    shared.absorb(compare(&m.set, &t.set));
                }
            }
            match shared.severity() {
                Some(Severity::SameRegion) => {
                    o.severity = Some(Severity::SameRegion);
                    o.regions = shared.same_region;
                    true
                }
                Some(Severity::SameFile) => {
                    let sets = || own.iter().chain(&theirs).map(|(_, r)| &r.set);
                    let complete = sets().all(|s| !s.truncated);
                    // Line numbers compare only against one known merge base: a PR's set
                    // has none, and a base that moved shifts lines, so either keeps the
                    // warning.
                    let first = sets().next().and_then(|s| s.base.as_ref());
                    let one_base = first.is_some() && sets().all(|s| s.base.as_ref() == first);
                    // A structural change (a rename, delete, new file, mode change: any
                    // file without line ranges, or not plainly modified) is never "other
                    // code" of the file.
                    let edited_only = |g: &str| {
                        sets().all(|s| {
                            s.files
                                .iter()
                                .filter(|f| f.path == g || f.old_path.as_deref() == Some(g))
                                .all(|f| f.status == "modified" && !f.ranges.is_empty())
                        })
                    };
                    // Every overlapping path of the caller's was compared on both sides.
                    let settled = complete
                        && one_base
                        && o.mine
                            .iter()
                            .all(|g| shared.same_file.contains(g) && edited_only(g));
                    !(may_drop && settled)
                }
                None => true,
            }
        });
        // The order each pair's "Same code as task" thread note recommends, from the same
        // pairs and branches the note is written from.
        if overlaps.iter().any(|o| !o.regions.is_empty()) {
            use crate::service::region_overlap::{Side, order, pairs, recorded_order, subject};
            let pairs = pairs(&rows);
            for o in overlaps.iter_mut().filter(|o| !o.regions.is_empty()) {
                let Some((me, mine_branch, theirs_branch)) = pairs.iter().find_map(|p| {
                    let (a, b) = p.branches.as_ref()?;
                    if p.b == o.task.id && mine.contains(&p.a) {
                        Some((p.a, a, b))
                    } else if p.a == o.task.id && mine.contains(&p.b) {
                        Some((p.b, b, a))
                    } else {
                        None
                    }
                }) else {
                    continue;
                };
                // The note already in the caller's thread wins: it is written once, so a PR
                // opened since then does not change the order the pair was told.
                let subject = subject(o.task.id);
                let thread = self.store.task_thread(me).await?;
                let recorded = thread
                    .iter()
                    .filter(|m| m.kind == MessageKind::System)
                    .find(|m| m.subject.as_deref() == Some(subject.as_str()))
                    .and_then(|m| recorded_order(&m.body));
                if let Some((first, why)) = recorded {
                    o.first = [me, o.task.id]
                        .into_iter()
                        .find(|id| short_id(*id) == first)
                        .map(|id| (id, why));
                    continue;
                }
                let Some(me) = self.store.get_task(me).await? else {
                    continue;
                };
                let prs = self.store.task_prs(&[me.id, o.task.id]).await?;
                let me = Side::of(&me, &prs, mine_branch);
                let them = Side::of(&o.task, &prs, theirs_branch);
                let (first, _, why) = order(&me, &them);
                o.first = Some((first.id, why));
            }
        }
        Ok(())
    }

    /// Fills each overlap's `branch` and `open_pr`, for stacking advice: the branch is its open
    /// PR's head branch when Axle has read it, else its recorded workspace branch; only a
    /// `stackable_branch` is kept (never a default branch or an odd name).
    async fn add_branches(&self, overlaps: &mut [Overlap]) -> Result<(), TaskError> {
        if overlaps.is_empty() {
            return Ok(());
        }
        let ids: Vec<TaskId> = overlaps.iter().map(|o| o.task.id).collect();
        let prs = self.store.task_prs(&ids).await?;
        for o in overlaps.iter_mut() {
            // The top of the task's stack: new work stacks on its last open PR.
            let open = prs
                .iter()
                .rfind(|p| p.task_id == o.task.id && p.state == PrState::Open);
            o.open_pr = open.and_then(|p| p.number);
            o.branch = open
                .and_then(|p| p.head_ref.clone())
                .filter(|b| stackable_branch(b));
            if o.branch.is_none() {
                o.branch = self
                    .store
                    .task_workspace(o.task.id)
                    .await?
                    .and_then(|w| w.branch)
                    .filter(|b| stackable_branch(b));
            }
        }
        Ok(())
    }

    /// The task's recorded workspace.
    pub async fn workspace(&self, id: TaskId) -> Result<Option<Workspace>, TaskError> {
        Ok(self.store.task_workspace(id).await?)
    }

    fn workspace_write<'a>(
        &self,
        caller: &'a Resolved,
        ws: &'a WorkspaceInput,
        explicit: Option<TaskId>,
    ) -> WorkspaceWrite<'a> {
        WorkspaceWrite {
            session: caller.session.id,
            actor: actor_of(caller),
            host: &caller.agent.host,
            path: &ws.path,
            branch: ws.branch.as_deref(),
            now: self.clock.now(),
            token: Some(caller.session.token_id),
            explicit: explicit.map(|t| (t, caller.agent.id)),
        }
    }

    /// Resuming after a compaction, a cleared context or a restart: renews the leases of
    /// `held` (tasks the caller's session holds). Live leases are extended like a heartbeat
    /// (whatever the idle cap says: the session is active again). A lease that has already
    /// expired is renewed explicitly, guarded on the session still owning the task, so a task
    /// another agent has claimed since is never taken back; one that cannot be renewed is
    /// reported `Expired`.
    pub async fn renew_for_resume(
        &self,
        caller: &Resolved,
        held: &[Task],
    ) -> Result<Vec<(Task, ResumeLease)>, TaskError> {
        let now = self.clock.now();
        self.throttle.leases_changed(caller.session.id);
        self.store
            .extend_session_leases(caller.session.id, now, self.lease_ttl())
            .await?;
        let mut out = Vec::with_capacity(held.len());
        for t in held {
            let current = self
                .store
                .get_task(t.id)
                .await?
                .unwrap_or_else(|| t.clone());
            let lease = match current.status {
                TaskStatus::Planning if current.plan_state == PlanState::Submitted => {
                    ResumeLease::Waiting
                }
                TaskStatus::Claimed | TaskStatus::Planning
                    if current.owner_session_id == Some(caller.session.id) =>
                {
                    match current.lease_expires_at {
                        Some(until) if until >= now => ResumeLease::Renewed(until),
                        _ => match self.renew(caller, current.id).await {
                            Ok(renewed) => {
                                ResumeLease::Renewed(renewed.lease_expires_at.unwrap_or(now))
                            }
                            Err(_) => ResumeLease::Expired,
                        },
                    }
                }
                TaskStatus::Blocked | TaskStatus::Review => ResumeLease::NotLeased,
                _ => ResumeLease::Expired,
            };
            out.push((current, lease));
        }
        Ok(out)
    }

    pub async fn get(&self, id: TaskId) -> Result<TaskDetail, TaskError> {
        let task = self.store.get_task(id).await?.ok_or(TaskError::NotFound)?;
        let children = self
            .store
            .list_tasks(&TaskFilter {
                parent: Some(id),
                ..TaskFilter::default()
            })
            .await?;
        let events = self.store.task_events(id).await?;
        Ok(TaskDetail {
            task,
            progress: Progress::of(&children),
            children,
            events,
        })
    }

    pub async fn list(&self, filter: TaskFilter) -> Result<Vec<Task>, TaskError> {
        Ok(self.store.list_tasks(&filter).await?)
    }

    /// The human's ack. Publishes `Event::TaskChanged { kind: TaskEventKind::Acked, .. }` once
    /// for each listed id that is in the newly-acked set. Writes no task_events row.
    pub async fn ack_done(&self, ids: &[TaskId]) -> Result<Vec<TaskId>, TaskError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let acked = self.store.ack_done_tasks(ids, self.clock.now()).await?;
        let mut seen = std::collections::HashSet::new();
        // The ack has committed: a failed read only costs that id's event, so log and go on.
        for id in ids {
            if acked.contains(id) && seen.insert(*id) {
                match self.store.get_task(*id).await {
                    Ok(Some(task)) => self.changed(&task, TaskEventKind::Acked).await,
                    Ok(None) => {}
                    Err(e) => eprintln!("axl: failed to read acked task {id}: {e}"),
                }
            }
        }
        Ok(acked)
    }

    // ---------------------------------------------------------------- internals

    /// The human's guarded decision on a work request: `requested -> to` at `version`, with
    /// `note` (when set) posted to the thread in the same transaction. Publishes
    /// `RequestDecided`.
    async fn decide_request(
        &self,
        id: TaskId,
        version: i64,
        to: TaskStatus,
        sanctioned: Option<bool>,
        kind: TaskEventKind,
        note: Option<String>,
    ) -> Result<Task, TaskError> {
        let task = self.store.get_task(id).await?.ok_or(TaskError::NotFound)?;
        let message = note.map(|body| self.request_note(&task, "request declined", body));
        let req = TransitionRequest {
            end_live_run: false,
            task: id,
            from: vec![TaskStatus::Requested],
            to: Some(to),
            owner: None,
            lease: LeaseUpdate::Clear,
            clear_owner: false,
            now: self.clock.now(),
            token: None,
            event: self.event(id, Actor::Human, kind, None, None),
            plan_from: None,
            plan_to: None,
            message: message.clone(),
            latest_plan: None,
            archive_plans: false,
            block: None,
            // Declining the last open child can finish a parent Axle created (or a
            // `delivering` parent) as `done`, which unblocks its waiters.
            unblock: Some(self.unblock_rule()),
            lease_epoch: None,
            version: Some(version),
            sanctioned,
            plan_only: None,
        };
        let Some(done) = self.store.transition_task(&req).await? else {
            return Err(TaskError::RequestChanged);
        };
        self.after_transition(&done, &req.event, None).await;
        if let Some(message) = &message {
            self.message_created(message).await;
        }
        self.emit(Event::RequestDecided {
            request: id,
            project_id: done.task.project_id,
            approved: to == TaskStatus::Open,
        })
        .await;
        Ok(done.task)
    }

    /// A system note from the human in a request's thread.
    fn request_note(&self, task: &Task, subject: &str, body: String) -> Message {
        Message {
            id: MessageId::new(),
            project_id: Some(task.project_id),
            from: Actor::Human,
            to: Address::Task(task.id),
            subject: Some(subject.to_string()),
            body,
            importance: Importance::Normal,
            task_id: Some(task.id),
            reply_to: None,
            created_at: self.clock.now(),
            kind: MessageKind::System,
            options: Vec::new(),
        }
    }

    /// Routes a sanctioned task, as a request state. Without a router, or when routing fails
    /// after the task is written, it stays queued for the ticker or a pull.
    async fn route(
        &self,
        task: &Task,
        trigger: WakeTrigger,
        requester: Option<AgentId>,
    ) -> RequestState {
        let Some(wake) = &self.wake else {
            return RequestState::Queued;
        };
        match wake.route(task, trigger, requester).await {
            Ok(RouteOutcome::Routed { .. }) => RequestState::Routed,
            Ok(
                RouteOutcome::Queued
                | RouteOutcome::Paused
                | RouteOutcome::Quiet
                | RouteOutcome::Parked,
            ) => RequestState::Queued,
            Err(e) => {
                eprintln!("axl: failed to route request {}: {e}", task.id);
                RequestState::Queued
            }
        }
    }

    /// Whether the new `task`, created with `blockers`, has an unsatisfied one (a read
    /// failure counts as gated: the task is announced when its blockers are satisfied).
    async fn gated(&self, task: &Task, blockers: &[TaskId]) -> bool {
        if blockers.is_empty() {
            return false;
        }
        match self.store.unsatisfied_blockers(task.id).await {
            Ok(b) => !b.is_empty(),
            Err(e) => {
                eprintln!("axl: failed to read the blockers of task {}: {e}", task.id);
                true
            }
        }
    }

    /// A new pull-only task (not routed, not a work request) wakes the sessions that may
    /// claim it, except the creator's own (`WakeService::announce_new_task`). Runs after the
    /// commit: a failure is logged, never returned.
    async fn announce(&self, task: &Task, by: Caller<'_>) {
        let creator = match by {
            Caller::Agent(r) => Some(r.session.id),
            Caller::Human => None,
        };
        if let Some(wake) = &self.wake
            && let Err(e) = wake.announce_new_task(task, creator).await
        {
            eprintln!("axl: failed to announce new task {}: {e}", task.id);
        }
    }

    /// A sanctioned task given back (`open` again) is placed again, or queued, never to the
    /// session that created it (until it is unblocked) or released it since, nor to an agent
    /// that asked for it from another project (as `place_queued` does: `WakeService::exclusion`).
    async fn reroute(&self, task: &Task) {
        if task.sanctioned && task.status == TaskStatus::Open {
            self.route_queued(task, WakeTrigger::Queue).await;
        }
    }

    /// [`Self::route`] through `WakeService::route_queued`: its creator exclusion.
    async fn route_queued(&self, task: &Task, trigger: WakeTrigger) -> RequestState {
        let Some(wake) = &self.wake else {
            return RequestState::Queued;
        };
        match wake.route_queued(task, trigger).await {
            Ok(RouteOutcome::Routed { .. }) => RequestState::Routed,
            Ok(
                RouteOutcome::Queued
                | RouteOutcome::Paused
                | RouteOutcome::Quiet
                | RouteOutcome::Parked,
            ) => RequestState::Queued,
            Err(e) => {
                eprintln!("axl: failed to route request {}: {e}", task.id);
                RequestState::Queued
            }
        }
    }

    /// `caller` claimed `task`: clears every wake reservation for it (`claimed` for the
    /// caller, `expired` for any other session). Runs after the commit: a failure is logged,
    /// never returned, and the reservation then lapses on the ticker.
    async fn end_wakes(&self, task: &Task, caller: &Resolved) {
        if let Some(wake) = &self.wake
            && let Err(e) = wake.on_claimed(task.id, caller.session.id).await
        {
            eprintln!(
                "axl: failed to clear wake reservations for task {}: {e}",
                task.id
            );
        }
    }

    /// Wakes the session holding `task` about it. Runs after the commit: a failure is
    /// logged, never returned.
    async fn wake_owner(&self, task: &Task, trigger: WakeTrigger) {
        if let Some(wake) = &self.wake
            && let Err(e) = wake.wake_owner(task, trigger, None).await
        {
            eprintln!("axl: failed to wake the owner of task {}: {e}", task.id);
        }
    }

    /// `harness@host` of the agent the task was last routed to, if any.
    async fn reserved_agent(&self, task: &Task) -> Option<String> {
        let events = self
            .store
            .task_events_page(task.id, Some(TaskEventKind::Routed), None, 1)
            .await
            .ok()?;
        let agent: AgentId = events
            .first()?
            .payload
            .as_ref()?
            .get("agent_id")?
            .as_str()?
            .parse()
            .ok()?;
        let agent = self.store.get_agent(agent).await.ok()??;
        Some(format!("{}@{}", agent.harness, agent.host))
    }

    /// Where an existing request stands: awaiting the human while `requested`, else by its
    /// latest routing note (`routed` or `queued`; queued when it has none).
    async fn request_state(&self, task: &Task) -> Result<RequestState, TaskError> {
        if task.status == TaskStatus::Requested {
            return Ok(RequestState::AwaitingHuman);
        }
        let routed = self
            .store
            .task_events(task.id)
            .await?
            .into_iter()
            .rev()
            .find(|e| matches!(e.kind, TaskEventKind::Routed | TaskEventKind::Queued));
        Ok(match routed {
            Some(e) if e.kind == TaskEventKind::Routed => RequestState::Routed,
            _ => RequestState::Queued,
        })
    }

    /// The task the caller's session holds with the highest `request_depth`, if any.
    async fn origin_of(&self, caller: &Resolved) -> Result<Option<Task>, TaskError> {
        Ok(held_origin(&*self.store, caller.agent.id, caller.session.id).await?)
    }

    async fn emit(&self, event: Event) {
        if let Some(bus) = &self.events {
            bus.emit(event).await;
        }
    }

    async fn changed(&self, task: &Task, kind: TaskEventKind) {
        self.notifier().changed(task, kind).await;
    }

    /// After a committed transition: publishes the change and, for a child, tells the
    /// coordinator (see `Notifier::announce`).
    async fn after_transition(
        &self,
        done: &Transitioned,
        event: &TaskEvent,
        token: Option<TokenId>,
    ) {
        // Wake-up (later) wakes the owner of an unblocked task from these events; a task
        // released from its blockers is announced as new work.
        self.notifier().unblocked(&done.unblocked).await;
        self.notifier()
            .announce(
                &done.task,
                event.kind,
                event.note.as_deref(),
                event.actor,
                token,
                &done.children_complete,
                &done.ancestors,
            )
            .await;
    }

    fn notifier(&self) -> Notifier {
        Notifier::new(
            self.store.clone(),
            self.clock.clone(),
            self.events.clone(),
            self.engine_host.clone(),
        )
        .with_wake(self.wake.clone())
        .with_throttle(Some(self.throttle.clone()))
    }

    fn claim_request(&self, caller: &Resolved) -> ClaimRequest {
        let now = self.clock.now();
        ClaimRequest {
            claimant: Claimant {
                agent: caller.agent.id,
                session: caller.session.id,
                token: caller.session.token_id,
                project: caller.agent.project_id,
                harness: caller.agent.harness.clone(),
                host: caller.agent.host.clone(),
            },
            now,
            live_since: now - self.presence_stale,
            default_ttl: self.lease_ttl(),
            event_id: Uuid::now_v7(),
        }
    }

    /// Recovers a stale session lease through the same guarded path as an explicit claim.
    /// This keeps same-agent takeover eligibility, heartbeat checks and the audit event in
    /// one place; a live sibling session or another agent remains the owner.
    async fn recover_lapsed_owner(
        &self,
        caller: &Resolved,
        id: TaskId,
        statuses: &[TaskStatus],
    ) -> Result<(), TaskError> {
        let Some(task) = self.store.get_task(id).await? else {
            return Ok(());
        };
        if statuses.contains(&task.status)
            && task.owner_agent_id == Some(caller.agent.id)
            && task
                .owner_session_id
                .is_some_and(|s| s != caller.session.id)
        {
            // A miss is deliberately left for the guarded operation below to explain as
            // NotOwner / LeaseLost. Claiming is atomic, so the old session can never be
            // displaced while its heartbeat remains live.
            let _ = self.claim(caller, id).await?;
        }
        Ok(())
    }

    fn event(
        &self,
        task_id: TaskId,
        actor: Actor,
        kind: TaskEventKind,
        note: Option<String>,
        payload: Option<serde_json::Value>,
    ) -> TaskEvent {
        TaskEvent {
            id: Uuid::now_v7(),
            task_id,
            at: self.clock.now(),
            actor,
            kind,
            note,
            payload,
        }
    }

    /// An owner-guarded transition with the plan guard and an optional message written in the
    /// same transaction. A task in `planning` that the transition does not start from is
    /// refused with `PlanNotApproved`.
    async fn guarded(
        &self,
        caller: &Resolved,
        id: TaskId,
        g: Guarded<'_>,
    ) -> Result<Task, TaskError> {
        match self.guarded_with(caller, id, g, None).await? {
            PrChange::Applied { task, .. } => Ok(task),
            PrChange::LinkRefused(_) => unreachable!("no link was asked for"),
        }
    }

    /// `guarded`, with `link` written in the same transaction when given (a refused link
    /// writes nothing and is returned as `LinkRefused`).
    async fn guarded_with(
        &self,
        caller: &Resolved,
        id: TaskId,
        g: Guarded<'_>,
        link: Option<&LinkPrRequest>,
    ) -> Result<PrChange, TaskError> {
        let session = caller.session.id;
        // Read the claim generation once before the guarded retries. A stale session write
        // then cannot silently adopt a newer same-session claim generation on retry.
        let lease_epoch = match g.lease_epoch {
            Some(epoch) => Some(epoch),
            None => self.store.get_task(id).await?.map(|task| task.lease_epoch),
        };
        for _ in 0..MAX_GUARD_RETRIES {
            let req = TransitionRequest {
                end_live_run: false,
                task: id,
                from: g.from.to_vec(),
                to: g.to,
                owner: Some(session),
                lease: g.lease,
                clear_owner: g.clear_owner,
                now: self.clock.now(),
                token: Some(caller.session.token_id),
                event: self.event(
                    id,
                    actor_of(caller),
                    g.kind,
                    g.note.clone(),
                    g.payload.clone(),
                ),
                plan_from: g.plan_from.map(<[PlanState]>::to_vec),
                plan_to: g.plan_to,
                message: g.message.clone(),
                latest_plan: None,
                archive_plans: g.archive_plans,
                block: g.block.clone(),
                // Always: a cancel can finish a `delivering` parent, which unblocks its waiters.
                unblock: Some(self.unblock_rule()),
                lease_epoch,
                version: g.version,
                sanctioned: None,
                plan_only: None,
            };
            let applied = match link {
                None => match &g.effect {
                    None => self.store.transition_task(&req).await?,
                    Some(effect) => self.store.transition_task_with_effect(&req, effect).await?,
                }
                .map(|done| (done, None)),
                Some(link) => {
                    let link = LinkPrRequest {
                        now: req.now,
                        ..link.clone()
                    };
                    match self.store.link_pr_and_transition(&link, &req).await? {
                        LinkedTransition::Applied { link, transitioned } => {
                            Some((transitioned, Some(link)))
                        }
                        LinkedTransition::LinkRefused(outcome) => {
                            return Ok(PrChange::LinkRefused(outcome));
                        }
                        LinkedTransition::Missed => None,
                    }
                }
            };
            if let Some((done, link)) = applied {
                if g.kind != TaskEventKind::Renewed {
                    self.after_transition(&done, &req.event, req.token).await;
                }
                return Ok(PrChange::Applied {
                    task: done.task,
                    link,
                });
            }
            self.explain_miss(id, session, g.from, g.target, g.plan_from)
                .await?;
            // A decision made on an earlier read of the task does not carry over.
            if g.version.is_some() {
                return Err(TaskError::TaskChanged);
            }
            // The task changed between the guarded write and the re-read; try again.
        }
        Err(TaskError::LeaseLost)
    }

    /// Why an owner-guarded write matched nothing, from a re-read. `Ok(())` means the guard
    /// should now pass (the task changed in between), so the caller may retry.
    async fn explain_miss(
        &self,
        id: TaskId,
        session: SessionId,
        from: &[TaskStatus],
        target: TaskStatus,
        plan_from: Option<&[PlanState]>,
    ) -> Result<(), TaskError> {
        let task = self.store.get_task(id).await?.ok_or(TaskError::NotFound)?;
        if !from.contains(&task.status) {
            if task.status == TaskStatus::Planning {
                return Err(TaskError::PlanNotApproved(task.plan_state));
            }
            return Err(off_path(task.status, target));
        }
        if task.owner_session_id != Some(session) {
            return Err(if self.store.session_held_task(id, session).await? {
                TaskError::LeaseLost
            } else {
                TaskError::NotOwner
            });
        }
        if let Some(states) = plan_from
            && !states.contains(&task.plan_state)
        {
            return Err(TaskError::PlanNotApproved(task.plan_state));
        }
        Ok(())
    }

    /// The human's decision on a submitted plan: guarded on `planning` + `submitted` and on the
    /// owner session read beforehand, so the message reaches the session that wrote the plan.
    #[allow(clippy::too_many_arguments)]
    async fn decide_plan(
        &self,
        task: &Task,
        to: TaskStatus,
        plan_to: PlanState,
        lease: LeaseUpdate,
        kind: TaskEventKind,
        note: Option<String>,
        plan: MessageId,
        (subject, body, message_kind): (&str, String, MessageKind),
        payload: Option<serde_json::Value>,
    ) -> Result<Task, TaskError> {
        let id = task.id;
        let mut current = task.clone();
        for _ in 0..MAX_GUARD_RETRIES {
            if current.status != TaskStatus::Planning {
                return Err(off_path(current.status, to));
            }
            let Some(owner) = current.owner_session_id else {
                return Err(TaskError::NoPlanToReview(current.plan_state));
            };
            if current.plan_state != PlanState::Submitted {
                return Err(TaskError::NoPlanToReview(current.plan_state));
            }
            let now = self.clock.now();
            let message = Message {
                id: MessageId::new(),
                project_id: Some(current.project_id),
                from: Actor::Human,
                to: Address::Session(owner),
                subject: Some(subject.to_string()),
                body: body.clone(),
                importance: Importance::High,
                task_id: Some(id),
                reply_to: None,
                created_at: now,
                kind: message_kind,
                options: Vec::new(),
            };
            // Plan approval never moves a plan-only task to `open` or `claimed`: it returns
            // to the backlog, unowned and unsanctioned, keeping the approved plan. Guarded on
            // the version read, and the store refuses `claimed` for a `plan_only` row anyway.
            let back = plan_to == PlanState::Approved && current.plan_only;
            let req = TransitionRequest {
                end_live_run: false,
                task: id,
                from: vec![TaskStatus::Planning],
                to: Some(if back { TaskStatus::Backlog } else { to }),
                owner: Some(owner),
                lease: if back { LeaseUpdate::Clear } else { lease },
                clear_owner: back,
                now,
                token: None,
                event: if back {
                    self.event(
                        id,
                        Actor::Human,
                        TaskEventKind::Backlogged,
                        Some(note.clone().unwrap_or_else(|| {
                            "plan approved; back in the backlog until the human starts it".into()
                        })),
                        Some(serde_json::json!({ "reason": "plan_approved" })),
                    )
                } else {
                    self.event(id, Actor::Human, kind, note.clone(), payload.clone())
                },
                plan_from: Some(vec![PlanState::Submitted]),
                plan_to: Some(plan_to),
                message: Some(message.clone()),
                latest_plan: Some(plan),
                archive_plans: true,
                block: None,
                unblock: None,
                lease_epoch: None,
                version: back.then_some(current.version),
                // Approving the plan is the human saying go: the task's children route. Not
                // for a plan-only task: the approval does not start it.
                sanctioned: if back {
                    Some(false)
                } else {
                    (plan_to == PlanState::Approved).then_some(true)
                },
                plan_only: back.then_some(false),
            };
            if let Some(done) = self.store.transition_task(&req).await? {
                self.after_transition(&done, &req.event, None).await;
                self.message_created(&message).await;
                return Ok(done.task);
            }
            current = self.store.get_task(id).await?.ok_or(TaskError::NotFound)?;
            if current.status == TaskStatus::Planning
                && current.plan_state == PlanState::Submitted
                && self.latest_plan(id).await? != Some(plan)
            {
                return Err(TaskError::PlanChanged);
            }
        }
        Err(TaskError::NoPlanToReview(current.plan_state))
    }

    /// The id of a task's newest `plan` message.
    async fn latest_plan(&self, id: TaskId) -> Result<Option<MessageId>, TaskError> {
        Ok(self
            .store
            .task_thread(id)
            .await?
            .into_iter()
            .rev()
            .find(|m| m.kind == MessageKind::Plan)
            .map(|m| m.id))
    }

    /// The periodic parent sweep (`Store::sweep_closed_parents`): moves on every parent
    /// autonomy blocked whose children all closed before the parent rule lifted such blocks,
    /// and announces each as its last child closing would have. Returns how many moved.
    pub async fn sweep_closed_parents(&self) -> crate::store::StoreResult<usize> {
        let swept = self
            .store
            .sweep_closed_parents(self.clock.now(), Some(self.unblock_rule()))
            .await?;
        for done in &swept {
            self.notifier().parent_swept(done).await;
        }
        Ok(swept.len())
    }

    /// How a finished task unblocks its dependents: like the task's owner reclaiming it while
    /// its session is live, else like a release.
    fn unblock_rule(&self) -> UnblockRule {
        UnblockRule {
            live_since: self.clock.now() - self.presence_stale,
            default_ttl: self.lease_ttl(),
        }
    }

    async fn message_created(&self, message: &Message) {
        self.notifier().message_created(message).await;
    }

    /// A transition with no ownership guard (authorisation is the caller's job). `noted` is
    /// the event's note and a message written in the same transaction.
    #[allow(clippy::too_many_arguments)]
    async fn unowned_transition(
        &self,
        id: TaskId,
        actor: Actor,
        token: Option<TokenId>,
        from: &[TaskStatus],
        to: TaskStatus,
        clear_owner: bool,
        kind: TaskEventKind,
        noted: Option<(String, Message)>,
    ) -> Result<Task, TaskError> {
        let req = self.unowned_request(id, actor, token, from, to, clear_owner, kind, noted);
        let message = req.message.clone();
        match self.store.transition_task(&req).await? {
            Some(done) => {
                self.after_transition(&done, &req.event, req.token).await;
                if let Some(m) = &message {
                    self.message_created(m).await;
                }
                Ok(done.task)
            }
            None => {
                let task = self.store.get_task(id).await?.ok_or(TaskError::NotFound)?;
                Err(off_path(task.status, to))
            }
        }
    }

    /// `unowned_transition` (no message), applied only while the task is still at
    /// `version`: a decision made on that read does not carry over to a changed task
    /// (`TaskChanged`).
    #[allow(clippy::too_many_arguments)]
    async fn unowned_transition_at(
        &self,
        id: TaskId,
        actor: Actor,
        token: Option<TokenId>,
        from: &[TaskStatus],
        to: TaskStatus,
        clear_owner: bool,
        kind: TaskEventKind,
        version: i64,
    ) -> Result<Task, TaskError> {
        let req = TransitionRequest {
            lease_epoch: None,
            version: Some(version),
            ..self.unowned_request(id, actor, token, from, to, clear_owner, kind, None)
        };
        match self.store.transition_task(&req).await? {
            Some(done) => {
                self.after_transition(&done, &req.event, req.token).await;
                Ok(done.task)
            }
            None => {
                let task = self.store.get_task(id).await?.ok_or(TaskError::NotFound)?;
                if from.contains(&task.status) {
                    Err(TaskError::TaskChanged)
                } else {
                    Err(off_path(task.status, to))
                }
            }
        }
    }

    /// The request behind `unowned_transition`.
    #[allow(clippy::too_many_arguments)]
    fn unowned_request(
        &self,
        id: TaskId,
        actor: Actor,
        token: Option<TokenId>,
        from: &[TaskStatus],
        to: TaskStatus,
        clear_owner: bool,
        kind: TaskEventKind,
        noted: Option<(String, Message)>,
    ) -> TransitionRequest {
        let (note, message) = match noted {
            Some((n, m)) => (Some(n), Some(m)),
            None => (None, None),
        };
        TransitionRequest {
            task: id,
            from: from.to_vec(),
            to: Some(to),
            owner: None,
            lease: LeaseUpdate::Clear,
            clear_owner,
            now: self.clock.now(),
            token,
            event: self.event(id, actor, kind, note, None),
            plan_from: None,
            plan_to: (to == TaskStatus::Open).then_some(PlanState::None),
            message,
            latest_plan: None,
            archive_plans: false,
            block: None,
            // A cancel can finish a `delivering` parent, which unblocks its waiters.
            unblock: Some(self.unblock_rule()),
            lease_epoch: None,
            version: None,
            sanctioned: None,
            plan_only: None,
            // The human wins over a fleet run: closing or reopening ends it.
            end_live_run: actor == Actor::Human
                && matches!(
                    to,
                    TaskStatus::Open | TaskStatus::Done | TaskStatus::Cancelled
                ),
        }
    }
}

/// The refusal for a guarded status write whose task, re-read, is at `from`, outside the
/// statuses the write starts from. A `done` or `cancelled` task is `Closed`, the refusal
/// callers treat as normal, also when it closed between the caller's read and the write;
/// any other status is an `InvalidTransition` to `to`.
fn off_path(from: TaskStatus, to: TaskStatus) -> TaskError {
    match from {
        TaskStatus::Done | TaskStatus::Cancelled => TaskError::Closed(from),
        from => TaskError::InvalidTransition { from, to },
    }
}

/// The covering rule: a sanctioned task past its plan gate sanctions (and routes) the
/// children its holder creates under it. Only the session that currently holds the parent
/// (the coordinator) is covered; any other agent's child is pull-only.
fn covers_children(parent: &Task, caller: &Resolved) -> bool {
    parent.sanctioned
        && (!parent.requires_plan || parent.plan_state == PlanState::Approved)
        && parent.owner_session_id == Some(caller.session.id)
        && HELD.contains(&parent.status)
}

/// Eligibility values are shown to models next to peer data, so they follow the same label
/// rules as hosts and harnesses.
fn check_eligibility(e: &Eligibility) -> Result<(), TaskError> {
    let fields = [
        ("eligibility harness", &e.harness),
        ("eligibility host", &e.host),
    ];
    for (field, value) in fields {
        if let Some(v) = value
            && let Err(IdentityError::Invalid { field, reason }) =
                check_label(field, v, NAME_MAX, false)
        {
            return Err(TaskError::InvalidField { field, reason });
        }
    }
    Ok(())
}

/// The options of an owner-guarded transition (see `TaskService::guarded`).
/// A status change made with a PR link (`block_with_pr`, `to_review_with_pr`).
// Outcomes carry whole rows by design (as for `LinkOutcome`).
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum PrChange {
    /// Both applied; `link` is the link's outcome (`None` when none was asked for).
    Applied {
        task: Task,
        link: Option<LinkOutcome>,
    },
    /// The link was refused (`TakenBy`, `AlreadyMerged`, …); nothing was written.
    LinkRefused(LinkOutcome),
}

struct Guarded<'a> {
    from: &'a [TaskStatus],
    /// The destination named in `InvalidTransition` errors.
    target: TaskStatus,
    /// What is written (`None` keeps the status).
    to: Option<TaskStatus>,
    lease: LeaseUpdate,
    clear_owner: bool,
    kind: TaskEventKind,
    note: Option<String>,
    payload: Option<serde_json::Value>,
    plan_from: Option<&'a [PlanState]>,
    plan_to: Option<PlanState>,
    message: Option<Message>,
    archive_plans: bool,
    block: Option<BlockWrite>,
    /// Required version (a decision made on a read of the task); `None` skips it.
    version: Option<i64>,
    /// A queued effect written in the same transaction (a plan's automatic decision).
    effect: Option<crate::store::NewQueuedEffect>,
    /// Required claim generation, for writes based on an observed lease.
    lease_epoch: Option<i64>,
}

impl Guarded<'_> {
    fn new(kind: TaskEventKind) -> Self {
        Self {
            from: &[],
            target: TaskStatus::Claimed,
            to: None,
            lease: LeaseUpdate::Keep,
            clear_owner: false,
            kind,
            note: None,
            payload: None,
            plan_from: None,
            plan_to: None,
            message: None,
            archive_plans: false,
            block: None,
            version: None,
            effect: None,
            lease_epoch: None,
        }
    }
}

/// Whole minutes from `now` until `at`, rounded up and at least 1.
fn minutes_until(at: time::OffsetDateTime, now: time::OffsetDateTime) -> u32 {
    let seconds = u64::try_from((at - now).whole_seconds()).unwrap_or(0);
    u32::try_from(seconds.div_ceil(60))
        .unwrap_or(u32::MAX)
        .max(1)
}

/// `prefix` + `text`, cut to the subject cap.
fn prefixed(prefix: &str, text: &str) -> String {
    format!("{prefix}{text}")
        .chars()
        .take(SUBJECT_MAX)
        .collect()
}

/// The store request that appends `projects` to the top-level `task`, by `who` (the actor,
/// the agent and session the store checks as editor, `None` for no check, and the token).
/// When something is added, a `projects_added` event and a system note in the thread record
/// it. `allow_done`: also on a done task (a late PR link, see `DeliveryService::linked`).
pub(crate) fn add_projects_request<'a>(
    task: &Task,
    projects: &'a [ProjectId],
    who: (Actor, Option<(AgentId, SessionId)>, Option<TokenId>),
    now: time::OffsetDateTime,
    allow_done: bool,
) -> AddProjectsRequest<'a> {
    let (actor, editor, token) = who;
    AddProjectsRequest {
        task: task.id,
        projects,
        editor,
        allow_done,
        token,
        event: TaskEvent {
            id: Uuid::now_v7(),
            task_id: task.id,
            at: now,
            actor,
            kind: TaskEventKind::ProjectsAdded,
            note: None,
            payload: None,
        },
        note: Message {
            id: MessageId::new(),
            project_id: Some(task.project_id),
            from: actor,
            to: Address::Task(task.id),
            subject: Some("projects added".into()),
            body: String::new(),
            importance: Importance::Normal,
            task_id: Some(task.id),
            reply_to: None,
            created_at: now,
            kind: MessageKind::System,
            options: Vec::new(),
        },
    }
}

fn actor_of(r: &Resolved) -> Actor {
    Actor::Agent(r.agent.id, r.session.id)
}
