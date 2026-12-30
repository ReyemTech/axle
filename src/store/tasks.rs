//! Task request and outcome types, and the event builders both backends share.

use time::{Duration, OffsetDateTime};

use crate::domain::{
    Actor, Address, AgentId, BlockDetail, DeliveryStage, DependUntil, Eligibility, Importance,
    Message, MessageId, MessageKind, PlanState, Priority, ProjectId, SessionId, Task, TaskEvent,
    TaskEventKind, TaskId, TaskStatus, TokenId, WaitingOn,
};

use super::completes_into_delivering;
use super::notices::NoticeKind;

pub use crate::domain::{
    CAPABILITY_ID_MAX, CAPABILITY_LIST_MAX, CapabilityId, TaskRequirements, TaskSize,
};

/// The guard of a stale holder's release (`Store::release_stale_holder`), checked in the
/// same transaction as the transition. Quiet time is the owner's agent's, not its session's:
/// a fresh session of the same agent (after `/clear`) keeps the agent's tasks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StaleRelease {
    pub task: TaskId,
    pub owner: SessionId,
    pub version: i64,
    /// A tool call by any session of the owner's agent after this refuses the release.
    pub quiet_before: OffsetDateTime,
}

/// What `Store::task_activity` reads for one task: the inputs of its stall check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskActivity {
    pub task_id: TaskId,
    /// Its owner session's last tool call (`None`: no owner session, or no such session).
    pub owner_tool_call_at: Option<OffsetDateTime>,
    /// The newest tool call of any session of its owner's agent (`None`: no owner agent, or
    /// no session): the quiet time a stale holder's release is guarded on.
    pub agent_tool_call_at: Option<OffsetDateTime>,
    /// Its newest event that is not a Needs you event (`TaskEventKind::is_needs_you`).
    pub last_event_at: Option<OffsetDateTime>,
    /// Its thread's newest message.
    pub last_post_at: Option<OffsetDateTime>,
}

/// A task event with the task and project labels needed by Activity's cross-project feed.
#[derive(Debug, Clone, PartialEq)]
pub struct TaskEventActivity {
    pub event: TaskEvent,
    pub task_title: String,
    pub project_id: ProjectId,
}

/// Whether `claimant` may claim `task`, whose extra participating projects are
/// `extra_projects`: the task's harness and host filters (when set) match exactly, and the
/// claimant's home project is the task's home project or one of the extra ones. A claimant
/// with no home project is never eligible. The claim (both stores) and the wake router use
/// this one rule.
pub fn eligible(task: &Task, extra_projects: &[ProjectId], claimant: &Claimant) -> bool {
    let matches =
        |filter: &Option<String>, value: &str| filter.as_deref().is_none_or(|f| f == value);
    matches(&task.eligibility.harness, &claimant.harness)
        && matches(&task.eligibility.host, &claimant.host)
        && claimant
            .project
            .is_some_and(|p| p == task.project_id || extra_projects.contains(&p))
}

/// What [`Store::claimable_tasks`](super::Store::claimable_tasks) found: the first
/// candidates `claim_next_task` would pick from, and how many there are in all.
#[derive(Debug, Clone, Default)]
pub struct Claimable {
    /// Highest priority first, then oldest, at most the requested limit.
    pub tasks: Vec<Task>,
    /// Every candidate, past the limit too.
    pub total: u64,
}

/// The caller of a claim, with everything the eligibility guard needs.
#[derive(Debug, Clone)]
pub struct Claimant {
    pub agent: AgentId,
    pub session: SessionId,
    pub token: TokenId,
    /// The agent's home project (`None` is never eligible for project-scoped claims).
    pub project: Option<ProjectId>,
    pub harness: String,
    pub host: String,
}

/// The covering rule a new subtask is written under (see `Store::insert_task`): its parent's
/// holder creates it under a sanctioned parent past its plan gate, so it is sanctioned and,
/// unless asked otherwise, needs no plan of its own. The store re-checks the rule under its
/// lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cover {
    /// The session the rule sanctions the subtask for (it must hold the parent).
    pub session: SessionId,
    /// The subtask's `requires_plan` when the rule no longer holds under the lock: what the
    /// caller asked for, else the project's `work.require_plan_default`.
    pub uncovered_requires_plan: bool,
}

/// What [`Store::insert_task`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskInsert {
    /// The task was written, with this `sanctioned` value.
    Inserted { sanctioned: bool },
    /// The parent is `planning`; nothing was written.
    ParentPlanning,
    /// The parent is in the backlog (or open to be planned only) and the task is not parked:
    /// nothing was written, so nothing started ever sits under a backlog task.
    ParentBacklog,
    /// The parent is running and has work of its own (or a parent was already put above it):
    /// nothing was written; the subtask goes beside it instead (`insert_parent_above`).
    ParentRunning,
    /// The subtask's project is neither the parent's nor one it spans, as read under the
    /// lock (the parent may have been moved under a new parent since the caller checked it);
    /// nothing was written.
    ProjectMismatch,
    /// Another importer already committed this external identity; no candidate task was written.
    ExistingSource(TaskId),
    /// The source ref's cap (`ExternalRefDraft::cap`) was reached; nothing was written.
    SourceCapped,
    /// An agent-created child would exceed the project's owner-configured nesting limit.
    TooDeep,
}

#[derive(Debug, Clone)]
pub struct ClaimRequest {
    pub claimant: Claimant,
    pub now: OffsetDateTime,
    /// Sessions whose last heartbeat is at or after this are live. A same-agent takeover
    /// needs the previous owner session to be stale (the `--resume` case); a live sibling
    /// session of the same agent is refused like any other agent.
    pub live_since: OffsetDateTime,
    /// Lease length for tasks without their own TTL.
    pub default_ttl: Duration,
    /// Id for the event appended on success.
    pub event_id: uuid::Uuid,
}

/// The row as it was (under lock) before the claim, and the row after a successful claim.
#[derive(Debug, Clone)]
pub struct ClaimAttempt {
    /// `None`: no such task.
    pub previous: Option<Task>,
    /// Whether the claimant passed the eligibility filter (harness, host, project).
    pub eligible: bool,
    /// `Some` iff the guarded update matched.
    pub claimed: Option<Task>,
    /// When the guarded update missed: the task's unsatisfied blockers (`blocked-by`), read
    /// under the claim's lock. Empty when it has none or the claim matched.
    pub blocked_by: Vec<super::Blocker>,
    /// When the guarded update missed: the live fleet run that reserves the task, and the
    /// node it runs on (`None` before a node claims it).
    pub reserved_by: Option<(crate::domain::FleetRunId, Option<String>)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseUpdate {
    Keep,
    Clear,
    Set(OffsetDateTime),
}

#[derive(Debug, Clone)]
pub struct TransitionRequest {
    pub task: TaskId,
    pub from: Vec<TaskStatus>,
    /// `None` keeps the current status.
    pub to: Option<TaskStatus>,
    /// Required owner session; `None` skips the ownership guard.
    pub owner: Option<SessionId>,
    pub lease: LeaseUpdate,
    pub clear_owner: bool,
    pub now: OffsetDateTime,
    pub token: Option<TokenId>,
    pub event: TaskEvent,
    /// Required plan states; `None` skips the plan guard.
    pub plan_from: Option<Vec<PlanState>>,
    /// `None` keeps the plan state. `Some(PlanState::None)` (a reopen) keeps an approved
    /// plan: the human approved it once, the next claim goes straight to work.
    pub plan_to: Option<PlanState>,
    /// A message written with the transition (a submitted plan, an approval).
    pub message: Option<Message>,
    /// Required latest plan: applies only while this is the task's newest `plan` message.
    pub latest_plan: Option<MessageId>,
    /// Archives (acks for the human) the task's existing plan messages, before `message` is
    /// written: a superseded or decided plan no longer waits on anyone.
    pub archive_plans: bool,
    /// The block detail to write when the task is (or stays) `blocked`; `None` keeps it.
    /// Whenever the resulting status is not `blocked`, the detail is cleared regardless.
    pub block: Option<BlockWrite>,
    /// When the transition makes the task `done`: unblocks, in the same transaction, every
    /// `blocked` task waiting on it (see `UnblockRule`), and likewise for every ancestor the
    /// parent rule finished as `done` (a `delivering` parent, or a parent Axle created), which
    /// any change closing a child can do. `None` leaves them alone, so every transition that
    /// can close a child passes the rule.
    pub unblock: Option<UnblockRule>,
    /// Required version: applies only while the task's `version` equals this.
    pub version: Option<i64>,
    /// Required claim generation: applies only while the task's lease epoch equals this.
    /// This guards delayed writes from a superseded claim, including a reclaim by the same
    /// session. `None` is reserved for lease-free/system transitions.
    pub lease_epoch: Option<i64>,
    /// `None` keeps `sanctioned`.
    pub sanctioned: Option<bool>,
    /// `None` keeps `plan_only`. Whatever this says, a transition never leaves a `plan_only`
    /// task `claimed`: the store refuses it (a plan from the backlog is never built).
    pub plan_only: Option<bool>,
    /// Cancels the task's live fleet run in the same transaction when the transition
    /// applies (the human's force release, Mark done and cancel: the human wins).
    pub end_live_run: bool,
}

/// The human's Start on a backlog task (`Store::start_backlog`).
#[derive(Debug, Clone)]
pub struct StartRequest {
    pub task: TaskId,
    pub now: OffsetDateTime,
    /// The template of each `started` event: its `id`, `task_id` and `payload` are filled
    /// in per task the Start moves.
    pub event: TaskEvent,
}

/// The `started` event payload of `task`, started by a Start on `root`: the epic it was
/// started with (when it is not the root) and whether it was left an unsanctioned container.
pub fn started_payload(task: TaskId, root: TaskId, container: bool) -> serde_json::Value {
    let mut p = serde_json::Map::new();
    if task != root {
        p.insert("epic".into(), root.to_string().into());
    }
    p.insert("container".into(), container.into());
    p.into()
}

/// Block detail written by a transition. Each `None` keeps the stored value (on entering
/// `blocked` the stored values are already empty). `blocked_at` is set on entering `blocked`.
///
/// A `WaitingOn::Task(t)` is guarded in the store: the write applies only while `t` exists,
/// is not `done` / `cancelled`, does not already meet `until` (its own delivery stage at or
/// past it), is not the task itself or one of its ancestors, and does not (through the tasks
/// it waits on) wait on this task. A guard miss writes nothing.
#[derive(Debug, Clone, Default)]
pub struct BlockWrite {
    pub reason: Option<String>,
    pub waiting_on: Option<WaitingOn>,
    pub unblock: Option<String>,
    pub ask: Option<String>,
    pub options: Option<Vec<String>>,
    pub question_revision: Option<i64>,
    pub question_since: Option<OffsetDateTime>,
    /// With `waiting_on: Task`: the stage the awaited task must reach (`None`: `merged`).
    /// Written whenever `waiting_on` is (`waiting_until`), and only then.
    pub until: Option<DependUntil>,
    /// An update of a block: adds the replaced values (`previous_reason`,
    /// `previous_waiting_on`, `previous_unblock`, `previous_until`), read under the write's
    /// lock, to the event's payload.
    pub record_previous: bool,
}

/// `payload` (an object, or nothing) plus the `previous_*` values of `previous`.
pub fn block_previous_payload(
    payload: Option<&serde_json::Value>,
    previous: Option<&BlockDetail>,
) -> serde_json::Value {
    let mut map = payload
        .and_then(|p| p.as_object().cloned())
        .unwrap_or_default();
    let null = serde_json::Value::Null;
    map.insert(
        "previous_reason".into(),
        previous.map_or(null.clone(), |b| b.reason.clone().into()),
    );
    map.insert(
        "previous_waiting_on".into(),
        previous
            .and_then(|b| b.waiting_on.as_ref())
            .map_or(null.clone(), WaitingOn::to_json),
    );
    map.insert(
        "previous_unblock".into(),
        previous
            .and_then(|b| b.unblock.clone())
            .map_or(null.clone(), Into::into),
    );
    map.insert(
        "previous_until".into(),
        previous
            .and_then(|b| b.until)
            .map_or(null.clone(), |u| u.as_str().into()),
    );
    map.insert(
        "previous_ask".into(),
        previous
            .and_then(|b| b.ask.clone())
            .map_or(null.clone(), Into::into),
    );
    map.insert(
        "previous_options".into(),
        previous.map_or(null, |b| serde_json::json!(b.options)),
    );
    map.insert(
        "previous_question_revision".into(),
        previous.map_or(serde_json::Value::Null, |b| b.question_revision.into()),
    );
    map.into()
}

/// How a finished task unblocks the tasks waiting on it: a dependent whose owner session's
/// last heartbeat is at or after `live_since` goes back to `claimed` with a fresh lease
/// (`now` + its own TTL, else `default_ttl`); so does one whose owner session ended while
/// another session of the same agent is live, which becomes the holder (the rule
/// `adopt_orphaned` applies). Otherwise it goes back to `open` with no owner, as a release
/// would, keeping an approved plan. Either way its block detail is cleared, an `unblocked` event is
/// appended and a system note posted in its thread (`unblocked_note`).
#[derive(Debug, Clone, Copy)]
pub struct UnblockRule {
    pub live_since: OffsetDateTime,
    pub default_ttl: Duration,
}

/// A task a finished task (or one that reached a stage) unblocked, with the note posted in
/// its thread; or, with `kind` [`NoticeKind::Fyi`], a task linked to it by `relates` or
/// `follow-up` that got an FYI note (unchanged, never woken).
#[derive(Debug, Clone)]
pub struct Unblocked {
    pub task: Task,
    /// The note. Written to the thread only when `noticed`.
    pub note: Message,
    /// The task that reached the stage (the blocker, or the related task).
    pub blocker: TaskId,
    /// What the blocker reached: the ledger's `stage`.
    pub stage: Reached,
    pub kind: NoticeKind,
    /// The ledger row (`dependency_notices`) was inserted by this write, so the note was
    /// written. `false`: this (task, blocker, stage, kind) was told before; the task's state
    /// change stands, with its event, but there is no second note and no wake.
    pub noticed: bool,
    /// The task was open and gated by `blocked-by` links, and its last blocker was just
    /// satisfied: it is new work again (the services announce it as a new task). `false`:
    /// a blocked task waiting on another (`waiting_on`).
    pub dependencies: bool,
    /// What the blocker reached: its furthest own delivery stage, and that stage's release
    /// detail (capped, see [`ReachedDetail`]).
    pub reached: ReachedDetail,
}

/// How a satisfied task got there, in words for a note: `done`, `cancelled` (written "was
/// cancelled"), or its own delivery stage (`merged`, `released`, `deployed`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reached {
    Done,
    Cancelled,
    Merged,
    Released,
    Deployed,
}

impl Reached {
    pub fn as_str(self) -> &'static str {
        match self {
            Reached::Done => "done",
            Reached::Cancelled => "cancelled",
            Reached::Merged => "merged",
            Reached::Released => "released",
            Reached::Deployed => "deployed",
        }
    }

    fn words(self) -> &'static str {
        match self {
            Reached::Done => "is done",
            Reached::Cancelled => "was cancelled",
            Reached::Merged => "is merged",
            Reached::Released => "is released",
            Reached::Deployed => "is deployed",
        }
    }

    /// How `task` is satisfied: its status, else its own furthest stage (`own`) when that is
    /// `merged` or later, else `None`. Whether a given dependency is satisfied is its
    /// `until`'s rule (`DependUntil::satisfied`), which the store applies in SQL.
    pub fn of(task: &Task, own: Option<DeliveryStage>) -> Option<Reached> {
        match task.status {
            TaskStatus::Done => Some(Reached::Done),
            TaskStatus::Cancelled => Some(Reached::Cancelled),
            _ => match own {
                Some(DeliveryStage::Merged) => Some(Reached::Merged),
                Some(DeliveryStage::Released) => Some(Reached::Released),
                Some(DeliveryStage::Deployed) => Some(Reached::Deployed),
                Some(DeliveryStage::InPr) | None => None,
            },
        }
    }
}

/// The longest release version an unblock note or payload carries.
pub const REACHED_VERSION_MAX: usize = 64;
/// The longest release URL an unblock note or payload carries.
pub const REACHED_URL_MAX: usize = 300;

/// What a satisfied blocker reached, for its dependents' notes and events: its furthest own
/// stage, the version and URL recorded with that stage (`task_stages.detail`), and its
/// project's key. The version and URL come from delivery signals, which a CI job or webhook
/// writes: [`ReachedDetail::new`] caps them and strips control characters and backticks,
/// and the notes quote them as code, so they read as data. The project key is Axle's own.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReachedDetail {
    pub stage: Option<DeliveryStage>,
    pub version: Option<String>,
    pub url: Option<String>,
    pub project: String,
}

impl ReachedDetail {
    /// From the blocker's furthest stage and that stage's stored `detail` JSON. A URL that is
    /// not `http(s)://` is dropped.
    pub fn new(
        stage: Option<DeliveryStage>,
        detail: Option<&serde_json::Value>,
        project: String,
    ) -> Self {
        let field = |k: &str, max: usize| {
            detail
                .and_then(|d| d.get(k))
                .and_then(serde_json::Value::as_str)
                .map(|v| clean_signal_text(v, max))
                .filter(|v| !v.is_empty())
        };
        ReachedDetail {
            stage,
            version: field("version", REACHED_VERSION_MAX),
            url: field("url", REACHED_URL_MAX)
                .filter(|u| u.starts_with("https://") || u.starts_with("http://")),
            project,
        }
    }

    /// The `stage`, `version` and `url` payload fields.
    fn payload_into(&self, p: &mut serde_json::Value) {
        p["stage"] = self.stage.map(|s| s.as_str()).into();
        p["version"] = self.version.clone().into();
        p["url"] = self.url.clone().into();
    }

    /// The release words after the reached words: `` as `v3.32.0` (`<url>`)``, when known.
    fn release_words(&self) -> String {
        let mut out = String::new();
        if let Some(v) = &self.version {
            out.push_str(&format!(" as `{v}`"));
        }
        if let Some(u) = &self.url {
            out.push_str(&format!(" (`{u}`)"));
        }
        out
    }

    /// "is released as `v1` (`url`)", or for a task that is done past `merged`, "is done
    /// (released as `v1` …)".
    fn phrase(&self, reached: Reached) -> String {
        let release = self.release_words();
        match reached {
            Reached::Merged | Reached::Released | Reached::Deployed => {
                format!("{}{release}", reached.words())
            }
            Reached::Done | Reached::Cancelled => match self.stage {
                Some(s) if s >= DeliveryStage::Merged => {
                    format!("{} (its stage: {}{release})", reached.words(), s.as_str())
                }
                _ => reached.words().to_string(),
            },
        }
    }
}

/// Signal-written text as data: control characters and backticks removed, trimmed, at most
/// `max` characters.
fn clean_signal_text(text: &str, max: usize) -> String {
    text.chars()
        .filter(|c| !c.is_control() && *c != '`')
        .take(max)
        .collect::<String>()
        .trim()
        .to_string()
}

/// The system note an unblocked task gets in its thread.
pub fn unblocked_note(
    done: &Task,
    reached: Reached,
    detail: &ReachedDetail,
    reopened: bool,
) -> String {
    let base = format!(
        "unblocked: \"{}\" ({}) {}",
        done.title,
        done.id,
        detail.phrase(reached)
    );
    if reopened {
        format!(
            "{base}. The owner's session has ended, so the task is open again for any \
             eligible agent."
        )
    } else {
        format!("{base}. The task is claimed by its owner again, with a fresh lease.")
    }
}

/// The `unblocked` event and thread note for `dependent`, which waited on `done`. The note is
/// written by the server (no sending agent), so the owner's inbox shows it even when the owner
/// also finished `done`.
pub fn unblocked_records(
    dependent: &Task,
    done: &Task,
    reached: Reached,
    detail: &ReachedDetail,
    reopened: bool,
    actor: Actor,
    now: OffsetDateTime,
) -> (TaskEvent, Message) {
    let text = unblocked_note(done, reached, detail, reopened);
    let mut payload = serde_json::json!({
        "waiting_task_id": done.id.to_string(),
        "reached": reached.as_str(),
        "reopened": reopened,
        "until": dependent
            .block
            .as_ref()
            .and_then(|b| b.until)
            .unwrap_or(DependUntil::Merged)
            .as_str(),
    });
    detail.payload_into(&mut payload);
    let event = TaskEvent {
        id: uuid::Uuid::now_v7(),
        task_id: dependent.id,
        at: now,
        actor,
        kind: TaskEventKind::Unblocked,
        note: Some(text.clone()),
        payload: Some(payload),
    };
    (event, system_note(dependent, text, now))
}

/// The server-written `unblocked` thread note of `dependent`.
fn system_note(dependent: &Task, text: String, now: OffsetDateTime) -> Message {
    thread_note(dependent, "unblocked", text, now)
}

/// The FYI a task linked to `blocker` by `relates` or `follow-up` (either direction) gets
/// when `blocker` reaches a stage. Like [`released_note`], it names the task by short id and
/// project key only (a title is peer-written), and quotes the capped release detail.
pub fn fyi_note(blocker: &Task, reached: Reached, detail: &ReachedDetail) -> String {
    format!(
        "FYI: {} ({}) {}. It is linked to this task; nothing here waits on it.",
        crate::domain::short_id(blocker.id),
        detail.project,
        detail.phrase(reached)
    )
}

/// The server-written FYI thread note of `related` (see [`fyi_note`]).
pub fn fyi_message(
    related: &Task,
    blocker: &Task,
    reached: Reached,
    detail: &ReachedDetail,
    now: OffsetDateTime,
) -> Message {
    thread_note(related, "fyi", fyi_note(blocker, reached, detail), now)
}

/// A server-written system note in `task`'s thread.
fn thread_note(task: &Task, subject: &str, text: String, now: OffsetDateTime) -> Message {
    Message {
        id: MessageId::new(),
        project_id: Some(task.project_id),
        from: Actor::Human,
        to: Address::Task(task.id),
        subject: Some(subject.into()),
        body: text,
        importance: Importance::Normal,
        task_id: Some(task.id),
        reply_to: None,
        created_at: now,
        kind: MessageKind::System,
        options: Vec::new(),
    }
}

/// The note an open task gets when its last unsatisfied blocker (`blocked-by`) is satisfied.
/// It names the blocker by short id and project key only: the note is Axle's own text, and
/// a title is peer-written (`task_get` shows it, framed). The release version and URL are
/// signal-written, capped and quoted (see [`ReachedDetail`]).
pub fn released_note(blocker: &Task, reached: Reached, detail: &ReachedDetail) -> String {
    format!(
        "unblocked: blocker {} ({}) {}; nothing blocks this task any more, so it is open to \
         claim.",
        crate::domain::short_id(blocker.id),
        detail.project,
        detail.phrase(reached)
    )
}

/// The `unblocked` event (payload `blocked_by`, `reached`, `stage`, `version`, `url`; the
/// store adds `gating`, the links the release covers, its dedupe key: see
/// `release_dependents`) and thread note for `dependent`, an open task whose last blocker
/// `blocker` was just satisfied. The note goes to the task's thread, so its creator reads it.
pub fn released_records(
    dependent: &Task,
    blocker: &Task,
    reached: Reached,
    detail: &ReachedDetail,
    actor: Actor,
    now: OffsetDateTime,
) -> (TaskEvent, Message) {
    let text = released_note(blocker, reached, detail);
    let mut payload = serde_json::json!({
        "blocked_by": blocker.id.to_string(),
        "reached": reached.as_str(),
    });
    detail.payload_into(&mut payload);
    let event = TaskEvent {
        id: uuid::Uuid::now_v7(),
        task_id: dependent.id,
        at: now,
        actor,
        kind: TaskEventKind::Unblocked,
        note: Some(text.clone()),
        payload: Some(payload),
    };
    (event, system_note(dependent, text, now))
}

/// A request to append participating projects to a task (see `Store::add_task_projects`).
#[derive(Debug, Clone)]
pub struct AddProjectsRequest<'a> {
    pub task: TaskId,
    pub projects: &'a [ProjectId],
    /// `None`: the human; else the agent (allowed as creator) and its session (as holder).
    pub editor: Option<(AgentId, SessionId)>,
    /// Also on a `done` task (a PR linked late from another project's repository); a
    /// cancelled task never takes projects.
    pub allow_done: bool,
    pub token: Option<TokenId>,
    /// Appended when something was added; its payload is filled in.
    pub event: TaskEvent,
    /// Posted to the thread when something was added; its body is filled in.
    pub note: Message,
}

/// A request to put a new parent above a running task (see `Store::insert_parent_above`).
#[derive(Debug, Clone)]
pub struct InsertParentRequest<'a> {
    /// The running task the new parent goes above.
    pub task: TaskId,
    /// The task's parent as the caller read it (part of the guard); the new parent's parent.
    pub previous_parent: Option<TaskId>,
    /// The new parent (`parent_id` = `previous_parent`). The store makes it `claimed` by the
    /// task's holder (see [`parent_above_rows`]).
    pub parent: &'a Task,
    /// When the new parent's lease runs out.
    pub parent_lease_until: OffsetDateTime,
    /// The new subtask (`parent_id` = the new parent).
    pub child: &'a Task,
    /// The covering rule the subtask is written under, as in `insert_task`.
    pub cover: Option<Cover>,
    pub token: Option<TokenId>,
    /// The new parent's `created` event.
    pub parent_event: &'a TaskEvent,
    /// The new parent's `claimed` event (its actor becomes the task's holder).
    pub parent_claimed: &'a TaskEvent,
    /// The subtask's `created` event (`at` is also its `blocked-by` links' `created_at`).
    pub child_event: &'a TaskEvent,
    /// The subtask's blockers: a `blocked-by` link to each is written with it (validated by
    /// the caller, as for `insert_task`).
    pub child_blocked_by: &'a [(TaskId, DependUntil)],
    /// The running task's `moved_under_new_parent` event (`at` is its new `updated_at`).
    pub moved_event: &'a TaskEvent,
    /// The first message of the new parent's thread.
    pub parent_first: &'a Message,
    /// The first message of the subtask's thread.
    pub child_first: &'a Message,
    /// The system note in the new parent's thread linking both subtasks.
    pub note: &'a Message,
}

/// The new parent, the subtask and the parent's `claimed` event of `insert_parent_above`,
/// completed from the running task `x` as read under the store's lock: the parent is held by
/// `x`'s owner and session and sits where `x` sits in a request chain; so does the subtask,
/// which keeps `sanctioned` only if the covering rule still holds for `req.cover` (else it is
/// written with the cover's `uncovered_requires_plan`). The parent carries `x`'s `sanctioned`,
/// so the holder's later subtasks under it are covered too.
pub(crate) fn parent_above_rows(
    req: &InsertParentRequest<'_>,
    x: &Task,
) -> (Task, Task, TaskEvent) {
    let mut parent = req.parent.clone();
    parent.status = TaskStatus::Claimed;
    parent.owner_agent_id = x.owner_agent_id;
    parent.owner_session_id = x.owner_session_id;
    parent.lease_expires_at = Some(req.parent_lease_until);
    parent.lease_epoch = 1;
    parent.sanctioned = x.sanctioned;
    parent.request_depth = x.request_depth;
    parent.request_chain = x.request_chain.clone();
    let mut child = req.child.clone();
    child.request_depth = x.request_depth;
    child.request_chain = x.request_chain.clone();
    if let Some(cover) = req.cover {
        let covered = x.sanctioned
            && (!x.requires_plan || x.plan_state == PlanState::Approved)
            && x.owner_session_id == Some(cover.session);
        if !covered {
            child.sanctioned = false;
            child.requires_plan = cover.uncovered_requires_plan;
        }
    }
    let mut claimed = req.parent_claimed.clone();
    if let (Some(agent), Some(session)) = (x.owner_agent_id, x.owner_session_id) {
        claimed.actor = Actor::Agent(agent, session);
    }
    (parent, child, claimed)
}

/// What `insert_parent_above` wrote, as stored.
#[derive(Debug, Clone)]
pub struct ParentInserted {
    pub parent: Task,
    /// The running task, now under `parent`.
    pub moved: Task,
    pub child: Task,
    /// The note as stored.
    pub note: Message,
}

/// What `move_task` did. Short-lived, so the large variant is not boxed.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum Moved {
    Moved(Task),
    /// The guard did not match (callers re-read to explain why).
    Refused,
    /// This task (the moved one or a subtask of it) waits on a task that would become its
    /// ancestor.
    WaitOnAncestor(TaskId),
}

/// A request to move a top-level task under a parent (see `Store::move_task`).
#[derive(Debug, Clone)]
pub struct MoveRequest {
    pub task: TaskId,
    pub parent: TaskId,
    /// `None`: the human; else the agent (allowed as creator) and its session (as holder).
    pub editor: Option<(AgentId, SessionId)>,
    pub token: Option<TokenId>,
    /// Appended on success (`at` is also the new `updated_at`).
    pub event: TaskEvent,
}

/// One task's manual rank for `Store::set_task_ranks` (`None`: unranked).
pub type RankWrite = (TaskId, Option<String>);

/// A request to change a task's priority (see `Store::set_task_priority`).
#[derive(Debug, Clone)]
pub struct PriorityRequest {
    pub task: TaskId,
    pub priority: Priority,
    /// `None`: the human; else the agent (allowed as creator) and its session (as holder).
    pub editor: Option<(AgentId, SessionId)>,
    pub token: Option<TokenId>,
    /// Appended on a change (`at` is also the new `updated_at`); payload and note filled in.
    pub event: TaskEvent,
    /// When set, the write also needs the task in exactly this status and not `urgent`
    /// (an approved reorder: the task must still be in its group); else `Refused`.
    pub only: Option<crate::domain::TaskStatus>,
}

/// What `set_task_priority` did.
#[derive(Debug, Clone, PartialEq)]
pub enum PriorityOutcome {
    /// The priority changed; one `priority_changed` event was appended.
    Changed(Task),
    /// The task already had that priority: nothing written.
    Unchanged(Task),
    /// No such task, it is closed, or the editor may not make this change (not the creator
    /// or holder, or an agent touching `urgent`).
    Refused,
}

/// The `priority_changed` event payload: the new value and the one it replaced.
pub fn priority_payload(new: Priority, old: Priority) -> serde_json::Value {
    serde_json::json!({ "priority": new.as_str(), "previous_priority": old.as_str() })
}

/// The `priority_changed` event note.
pub fn priority_note(new: Priority, old: Priority) -> String {
    format!("priority changed from {} to {}", old.as_str(), new.as_str())
}

/// What `add_task_projects` did.
#[derive(Debug, Clone)]
pub struct ProjectsAdded {
    pub task: Task,
    /// The projects that were new, in request order (empty: nothing changed).
    pub added: Vec<ProjectId>,
}

/// The thread note for added projects, from their display names.
pub fn projects_added_note(names: &[String]) -> String {
    match names {
        [one] => format!("Added project {one} to this task."),
        many => format!("Added projects {} to this task.", many.join(", ")),
    }
}

/// The event payload for added projects.
pub fn projects_added_payload(added: &[ProjectId]) -> serde_json::Value {
    serde_json::json!({
        "added_projects": added.iter().map(|p| p.to_string()).collect::<Vec<_>>(),
    })
}

/// A transition that applied.
#[derive(Debug, Clone)]
pub struct Transitioned {
    pub task: Task,
    /// The tasks on which this transition recorded `children_complete` (it closed that
    /// task's last open child), lowest first: the parent, then any ancestor the parent rule
    /// finished its way up to. A `claimed` parent moved to `review` and ends the list; one
    /// Axle created (`auto_parent`) finished on its own and the rule went on up the tree.
    pub children_complete: Vec<TaskId>,
    /// Tasks this transition unblocked (it made the task `done`; see `UnblockRule`).
    pub unblocked: Vec<Unblocked>,
    /// The ancestors the parent rule moved in this transition, as it left them (each once,
    /// in the order of their last move).
    pub ancestors: Vec<Task>,
}

/// The statuses a task is still open in: everything but `done` and `cancelled`.
pub const LIVE_STATUSES: [TaskStatus; 8] = [
    TaskStatus::Requested,
    TaskStatus::Backlog,
    TaskStatus::Open,
    TaskStatus::Planning,
    TaskStatus::Claimed,
    TaskStatus::Blocked,
    TaskStatus::Review,
    TaskStatus::Delivering,
];

/// A task the duplicate check scores (`Store::duplicate_candidates`): only what scoring and
/// the warning need.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateCandidate {
    pub id: TaskId,
    pub title: String,
    pub status: TaskStatus,
    pub parent_id: Option<TaskId>,
}

/// `Store::duplicate_candidates` reads at most this many live tasks of each status, newest
/// first.
pub const DUPLICATE_LIVE_PER_STATUS: i64 = 100;
/// … and the tasks done in this window before now, at most [`DUPLICATE_DONE_CAP`].
pub const DUPLICATE_DONE_WINDOW: Duration = Duration::days(7);
pub const DUPLICATE_DONE_CAP: i64 = 30;

/// A request to mark a task and every open task below it `done` in one transaction (see
/// `Store::mark_done_subtree`).
#[derive(Debug, Clone)]
pub struct SubtreeDoneRequest {
    /// The root's transition (`to` is `done`): its `from` guards the root as read under the
    /// lock. Each open descendant gets a copy with its own task id and event id, `from`
    /// [`LIVE_STATUSES`], and the owner cleared unless it is `delivering` (a delivering task
    /// keeps its owner as the record of who did it, as `mark_delivered` does).
    pub root: TransitionRequest,
}

/// What `Store::mark_done_subtree` changed.
#[derive(Debug, Clone)]
pub struct SubtreeDone {
    /// Every transition that applied, descendants before their parents, the root last
    /// (unless the parent rule already finished it, see `root`).
    pub transitions: Vec<Transitioned>,
    /// The root as the change left it.
    pub root: Task,
}

/// `req`'s transition rewritten for `task`, a descendant now in `status`.
pub fn subtree_step(
    req: &TransitionRequest,
    task: TaskId,
    status: TaskStatus,
) -> TransitionRequest {
    let mut step = req.clone();
    step.task = task;
    step.from = LIVE_STATUSES.to_vec();
    step.clear_owner = status != TaskStatus::Delivering;
    step.event.id = uuid::Uuid::now_v7();
    step.event.task_id = task;
    step.version = None;
    step.lease_epoch = None;
    step
}

#[derive(Debug, Clone, Default)]
pub struct TaskFilter {
    pub project: Option<ProjectId>,
    pub status: Option<TaskStatus>,
    pub owner: Option<AgentId>,
    pub parent: Option<TaskId>,
    /// Page cursor: only tasks after this one in `(created_at, id)` order.
    pub after: Option<TaskId>,
    /// `None`: no limit.
    pub limit: Option<u32>,
    /// Only tasks with no parent.
    pub top_level: bool,
    /// How `done` rows are filtered; rows of any other status always pass.
    pub done: DoneFilter,
    /// Per-project cutoffs that replace `done`'s `since` for the tasks of those projects
    /// (`done.auto_ack_days` set per project). Ignored with `DoneFilter::Any`.
    pub done_since_by_project: Vec<(ProjectId, OffsetDateTime)>,
    /// Substring of the title; `%`, `_` and `\` match literally. The match ignores case for
    /// ASCII letters on both backends (`LIKE` on SQLite); Postgres (`ILIKE`) folds other
    /// letters too.
    pub title: Option<String>,
    /// Only tasks with exactly this priority.
    pub priority: Option<Priority>,
    /// Only tasks at or above this priority (by `Priority::rank`).
    pub min_priority: Option<Priority>,
    /// Row order; also what `after` is a cursor into.
    pub order: TaskOrder,
    /// Leaves `backlog` tasks out (an agent's default `task_list`).
    pub hide_backlog: bool,
    /// Only tasks the human sent to be planned from the backlog (`Task::plan_only`).
    pub plan_only: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DoneFilter {
    #[default]
    Any,
    /// `acked_at IS NULL AND done_at >= since` (since = now - N).
    Unseen { since: OffsetDateTime },
    /// `acked_at IS NULL AND done_at < since`.
    AutoAckedUnseen { since: OffsetDateTime },
}

impl DoneFilter {
    /// The `(mode, since)` the stores bind: mode is `any`, `unseen` or `auto`.
    pub(crate) fn parts(self) -> (&'static str, Option<OffsetDateTime>) {
        match self {
            DoneFilter::Any => ("any", None),
            DoneFilter::Unseen { since } => ("unseen", Some(since)),
            DoneFilter::AutoAckedUnseen { since } => ("auto", Some(since)),
        }
    }
}

impl TaskFilter {
    /// The done mode and the cutoffs the stores bind: `{"*": since, "<project id>": since,
    /// ...}` as JSON with each time written by `enc`, `None` for `DoneFilter::Any`.
    pub(crate) fn done_parts(
        &self,
        enc: impl Fn(OffsetDateTime) -> String,
    ) -> (&'static str, Option<String>) {
        let (mode, since) = self.done.parts();
        let cutoffs = since.map(|since| {
            let mut map = serde_json::Map::new();
            map.insert("*".into(), enc(since).into());
            for (p, t) in &self.done_since_by_project {
                map.insert(p.to_string(), enc(*t).into());
            }
            serde_json::Value::Object(map).to_string()
        });
        (mode, cutoffs)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TaskOrder {
    /// `(created_at, id)` ascending; `after` = rows after the cursor.
    #[default]
    Created,
    /// `(done_at, id)` descending; `after` = rows older than the cursor. Only done rows are
    /// returned, whatever `status` says (the stores add a literal `status = 'done'`, which
    /// also lets them use the `tasks_done` index).
    DoneNewest,
    /// `(COALESCE(done_at, updated_at), id)` descending across done and cancelled rows;
    /// `after` is a cursor into that combined order.
    FinishedNewest,
}

/// `q` as a LIKE pattern with `\` as the escape: `%q%` with `% _ \` escaped.
pub fn like_pattern(q: &str) -> String {
    let mut out = String::with_capacity(q.len() + 2);
    out.push('%');
    for c in q.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('%');
    out
}

#[derive(Debug, Clone)]
pub struct EditRequest<'a> {
    pub task: TaskId,
    pub title: Option<&'a str>,
    pub body: Option<&'a str>,
    /// The doc names the task links (`Task::docs`); `None` keeps them.
    pub docs: Option<&'a [String]>,
    /// Omission keeps the current total. Some(None) explicitly clears it.
    pub expected_prs: Option<Option<i64>>,
    /// Clears both host and harness eligibility pins when true.
    pub clear_eligibility: bool,
    /// The editor: allowed as the task's creator, or as the session holding it.
    pub agent: AgentId,
    pub session: SessionId,
    pub token: Option<TokenId>,
    /// Appended on success (`at` is also the new `updated_at`); its payload is filled in.
    pub event: TaskEvent,
}

/// Atomically changes a task estimate and appends its historical revision event.
#[derive(Debug, Clone)]
pub struct ReviseTaskEstimateRequest {
    pub task: TaskId,
    pub size: TaskSize,
    pub rationale: String,
    pub event: TaskEvent,
    pub token: Option<TokenId>,
}

/// `previous_title` / `previous_body` / `previous_docs` / `previous_eligibility` for fields an edit replaces.
pub fn edit_payload(
    req: &EditRequest<'_>,
    title: String,
    body: String,
    docs: Vec<String>,
    eligibility: Eligibility,
    expected_prs: Option<i64>,
) -> serde_json::Value {
    let mut previous = serde_json::Map::new();
    if req.title.is_some() {
        previous.insert("previous_title".into(), title.into());
    }
    if req.body.is_some() {
        previous.insert("previous_body".into(), body.into());
    }
    if let Some(new) = req.docs {
        previous.insert("previous_docs".into(), docs.into());
        previous.insert("docs".into(), new.to_vec().into());
    }
    if let Some(total) = req.expected_prs {
        previous.insert("previous_expected_prs".into(), expected_prs.into());
        previous.insert("expected_prs".into(), total.into());
    }
    if req.clear_eligibility {
        previous.insert(
            "previous_eligibility".into(),
            serde_json::json!({"host": eligibility.host, "harness": eligibility.harness}),
        );
        previous.insert(
            "eligibility".into(),
            serde_json::json!({"host": null, "harness": null}),
        );
    }
    previous.into()
}

impl ClaimRequest {
    /// When a claim of `task` (as read under the lock) expires.
    pub fn lease_until(&self, task: &Task) -> OffsetDateTime {
        self.now + task.lease_ttl.unwrap_or(self.default_ttl)
    }
}

/// The event a successful claim appends, given the row as it was before the claim.
pub fn claim_event(previous: &Task, req: &ClaimRequest) -> TaskEvent {
    let c = &req.claimant;
    let previous_owner = || {
        serde_json::json!({
            "previous_agent_id": previous.owner_agent_id.map(|a| a.to_string()),
            "previous_session_id": previous.owner_session_id.map(|s| s.to_string()),
        })
    };
    let (kind, note, payload) = match (previous.status, previous.owner_agent_id) {
        (TaskStatus::Open, _) | (_, None) => (TaskEventKind::Claimed, None, None),
        (status, Some(agent)) if agent == c.agent => {
            if previous.owner_session_id == Some(c.session) {
                if matches!(status, TaskStatus::Claimed | TaskStatus::Planning) {
                    (TaskEventKind::Renewed, None, None)
                } else {
                    (
                        TaskEventKind::Claimed,
                        Some(format!("resumed from {status}")),
                        None,
                    )
                }
            } else {
                (
                    TaskEventKind::Claimed,
                    Some(format!(
                        "same-agent takeover from session {}",
                        previous
                            .owner_session_id
                            .map_or_else(|| "-".to_string(), |s| s.to_string())
                    )),
                    Some(previous_owner()),
                )
            }
        }
        (_, Some(agent)) => (
            TaskEventKind::LeaseExpiredTakeover,
            Some(format!("lease expired, previous owner {agent}")),
            Some(previous_owner()),
        ),
    };
    TaskEvent {
        id: req.event_id,
        task_id: previous.id,
        at: req.now,
        actor: Actor::Agent(c.agent, c.session),
        kind,
        note,
        payload,
    }
}

/// The parent-thread event a child's own event bubbles up as (spec §8), if it does.
pub fn child_event(child: &Task, parent: TaskId, source: &TaskEvent) -> Option<TaskEvent> {
    let kind = match source.kind {
        TaskEventKind::Claimed | TaskEventKind::LeaseExpiredTakeover => TaskEventKind::ChildClaimed,
        TaskEventKind::Blocked => TaskEventKind::ChildBlocked,
        // A completion into `delivering` is not done yet: its later `delivered` bubbles once.
        TaskEventKind::Done if completes_into_delivering(source) => return None,
        TaskEventKind::Done | TaskEventKind::Delivered => TaskEventKind::ChildDone,
        TaskEventKind::Cancelled | TaskEventKind::RequestDeclined => TaskEventKind::ChildCancelled,
        _ => return None,
    };
    Some(TaskEvent {
        id: uuid::Uuid::now_v7(),
        task_id: parent,
        at: source.at,
        actor: source.actor,
        kind,
        note: source.note.clone(),
        payload: Some(serde_json::json!({
            "child_id": child.id.to_string(),
            "child_title": child.title,
        })),
    })
}

/// Whether a child event can be the one that finishes the last open child (a `done` event
/// may also have sent the child to `delivering`, which still counts as open).
pub fn closes_child(source: &TaskEvent) -> bool {
    matches!(
        source.kind,
        TaskEventKind::Done
            | TaskEventKind::Cancelled
            | TaskEventKind::Delivered
            | TaskEventKind::RequestDeclined
    )
}

/// The change the periodic parent sweep (`Store::sweep_closed_parents`) runs the parent rule
/// for at `now`: Axle's own, like the autonomy block it lifts. Never appended itself; the
/// events the rule records take its time and actor.
pub fn parent_sweep_source(parent: TaskId, now: OffsetDateTime) -> TaskEvent {
    TaskEvent {
        id: uuid::Uuid::now_v7(),
        task_id: parent,
        at: now,
        actor: Actor::Human,
        kind: TaskEventKind::ChildrenComplete,
        note: Some("parent sweep".to_string()),
        payload: None,
    }
}

/// The event recorded on a parent whose children are all `done` / `cancelled`.
pub fn children_complete_event(parent: TaskId, source: &TaskEvent) -> TaskEvent {
    TaskEvent {
        id: uuid::Uuid::now_v7(),
        task_id: parent,
        at: source.at,
        actor: source.actor,
        kind: TaskEventKind::ChildrenComplete,
        note: Some("all child tasks are done or cancelled".to_string()),
        payload: None,
    }
}
