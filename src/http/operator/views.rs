//! The operator API's request and response bodies. Each derives `JsonSchema`, which is what
//! `GET /v1/openapi.json` describes (`super::openapi`). Ids are UUID strings and times are
//! RFC 3339 strings; enums are their snake_case words, as the rest of `/v1` writes them.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::domain::short_id;
use crate::domain::{Message, Project, Task, TaskEvent};
use crate::service::chat::{ChatPeer, ChatSummary, DirectChatsPage, Direction};
use crate::store::DirectChatMessage;

pub(super) fn ts(t: OffsetDateTime) -> String {
    t.format(&Rfc3339).unwrap_or_default()
}

/// A snake_case enum's word, as serde writes it.
pub(super) fn word<T: Serialize>(v: &T) -> String {
    match serde_json::to_value(v) {
        Ok(Value::String(s)) => s,
        _ => String::new(),
    }
}

// ---------------------------------------------------------------- requests

/// A request without a body.
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct Empty {}

/// `POST /v1/operator/tasks`: the UI's new-task form.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct CreateTask {
    /// The lead project: its id or key.
    pub project: String,
    pub title: String,
    #[serde(default)]
    pub body: String,
    /// Other participating projects (ids or keys), top-level tasks only.
    #[serde(default)]
    pub also: Vec<String>,
    #[serde(default)]
    pub parent: Option<String>,
    /// The agent writes a plan for you to approve before any work.
    #[serde(default)]
    pub plan_first: bool,
    /// Offer it to a free agent now.
    #[serde(default)]
    pub start_now: bool,
    /// Park it in the backlog until you press Start (`start_now` is ignored with it).
    #[serde(default)]
    pub backlog: bool,
    /// `low`, `normal`, `high` or `urgent`; absent: normal.
    #[serde(default)]
    pub priority: Option<String>,
    /// `XS` to `XL`.
    #[serde(default)]
    pub size: Option<String>,
    #[serde(default)]
    pub estimate_rationale: Option<String>,
    #[serde(default)]
    pub requirements: Vec<String>,
}

/// `POST /v1/operator/tasks/{id}/post`: a post into the task's thread as you.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct Post {
    pub body: String,
    #[serde(default)]
    pub subject: Option<String>,
    /// `normal`, `high` or `urgent`; absent: normal.
    #[serde(default)]
    pub importance: Option<String>,
}

/// `POST /v1/operator/tasks/{id}/mark-done`: done as you, its remaining stages skipped (the
/// "PR closed unmerged" card's Complete anyway).
#[derive(Debug, Deserialize, JsonSchema)]
pub struct MarkDone {
    /// Why it is done without a merge: posted into the thread of a delivering task, recorded
    /// with the `done` event of any other.
    #[serde(default)]
    pub note: Option<String>,
}

/// `POST /v1/operator/tasks/{id}/plan/approve`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct PlanApprove {
    /// The plan message you read (`TaskDetail::plan.id`). A newer plan since is a 409
    /// `plan_changed` and nothing changes.
    pub plan: String,
    /// One of the plan's options. Required when the plan offers options and you add a note.
    #[serde(default)]
    pub option: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
}

/// `POST /v1/operator/tasks/{id}/plan/changes`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct PlanChanges {
    /// The plan message you read; a newer plan since is a 409 `plan_changed`.
    pub plan: String,
    /// What to change (required).
    pub note: String,
}

/// `POST /v1/operator/tasks/{id}/request/approve` and `/request/decline`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct RequestDecision {
    /// The task version you read (`TaskView::version`). A changed request is a 409
    /// `request_changed` and nothing changes.
    pub version: i64,
    /// A note to the requester (decline only).
    #[serde(default)]
    pub note: Option<String>,
}

/// `POST /v1/operator/tasks/{id}/request/reply`: an answer in the request's thread; the
/// requester's agent is woken to read it.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct RequestReply {
    /// The task version you read.
    pub version: i64,
    pub body: String,
}

/// `POST /v1/operator/tasks/{id}/priority`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SetPriority {
    /// `low`, `normal`, `high` or `urgent`.
    pub priority: String,
}

/// `POST /v1/operator/tasks/{id}/pr`: link a pull request.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct LinkPr {
    /// The PR's URL (`https://github.com/owner/name/pull/7`).
    pub url: String,
}

/// `POST /v1/operator/tasks/{id}/estimate`: the task's size and capability requirements.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct Estimate {
    /// `XS` to `XL`.
    pub size: String,
    /// Why; required when the size changes.
    #[serde(default)]
    pub rationale: String,
    /// The capability ids it requires (replaces the list).
    #[serde(default)]
    pub requirements: Vec<String>,
}

/// `POST /v1/operator/tasks/{id}/projects`: add a participating project.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct AddProject {
    /// The project's id or key.
    pub project: String,
}

/// `POST /v1/operator/tasks/{id}/related`: link another task.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct AddRelated {
    /// The other task's id (or a link to its page).
    pub task: String,
    /// `relates`, `follow-up`, `duplicate`, `blocked-by` or `blocks`.
    pub kind: String,
    /// With `blocked-by` or `blocks`: the stage the blocker must reach (`merged`, `released`,
    /// `deployed`, `done`); absent: the default.
    #[serde(default)]
    pub until: Option<String>,
}

/// `POST /v1/operator/tasks/{id}/parent`: move a top-level task under a parent.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SetParent {
    /// The new parent's id (or a link to its page).
    pub parent: String,
}

/// `POST /v1/operator/tasks/{id}/spec-change/approve` and `/reject`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SpecChangeDecision {
    /// The `spec_change_proposed` event you read. One replaced or decided since is a 409
    /// `spec_change_changed` and nothing changes.
    pub proposal: String,
    #[serde(default)]
    pub note: Option<String>,
}

/// `POST /v1/operator/tasks/{id}/plan/stop`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct PlanStop {
    /// The plan whose pending automatic approval to stop.
    pub plan: String,
}

/// `POST /v1/operator/tasks/{id}/limit-continue/cancel`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct LimitContinueCancel {
    /// `TaskDetail::limit_continue.wait_id`.
    pub wait_id: String,
}

/// `POST /v1/operator/tasks/{id}/auto-merge`: pause or resume auto-merge on one PR.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct AutoMergePause {
    /// The PR's number.
    pub pr: i64,
    /// Its `owner/name`; absent: the task's PR with that number.
    #[serde(default)]
    pub repo: Option<String>,
    /// `true` pauses, `false` resumes.
    pub paused: bool,
}

/// `POST /v1/operator/tasks/{id}/auto-merge/approval`: approve one high-risk PR for
/// auto-merge, or withdraw the approval.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct AutoMergeApproval {
    pub pr: i64,
    #[serde(default)]
    pub repo: Option<String>,
    /// `true` approves, `false` withdraws.
    pub approved: bool,
}

/// `POST /v1/operator/tasks/{id}/handoff`: ask the task's owner session to hand off.
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct HandOff {
    /// The owner session you read (`TaskView::owner_session_id`); another one holding it now
    /// is a 409 `owner_changed`. Absent: whichever holds it.
    #[serde(default)]
    pub session: Option<String>,
}

/// The explicit destination selected for an operator task dispatch.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DispatchTarget {
    Agent {
        agent: String,
    },
    Fleet {
        harness: String,
        node: Option<String>,
    },
}

/// `POST /v1/operator/tasks/{id}/dispatch`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct DispatchRequest {
    /// UUID generated once by the client and retained across retries.
    pub request_id: String,
    pub target: DispatchTarget,
}

/// A currently eligible live agent destination for a task.
#[derive(Debug, Serialize, JsonSchema)]
pub struct DispatchAgentTarget {
    pub agent: String,
    pub host: String,
    pub harness: String,
}

/// A currently available fleet destination for a task.
#[derive(Debug, Serialize, JsonSchema)]
pub struct DispatchFleetTarget {
    pub harness: String,
    pub node: String,
}

/// `GET /v1/operator/tasks/{id}/dispatch-targets`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct DispatchTargets {
    pub agents: Vec<DispatchAgentTarget>,
    pub fleet: Vec<DispatchFleetTarget>,
}

/// Stable acknowledgment returned for the initial request and every identical retry.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct DispatchAccepted {
    pub request_id: String,
    pub target: DispatchTarget,
    /// `wake_queued` or `fleet_queued`; neither promises that the target will execute it.
    pub outcome: String,
}

/// `POST /v1/operator/tasks/{id}/wake`: wake one agent about the task, in any live state,
/// without reassigning it. With neither `target` nor `agent`: the holder when it can be
/// reached, else whoever is available.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ForceWakeRequest {
    /// UUID generated once by the client and kept across retries: a retry answers the same
    /// `ForceWakeAccepted`; the id named again for another task or body is a 409
    /// `request_id_reused`.
    pub request_id: String,
    /// `holder`: only the task's holder.
    #[serde(default)]
    pub target: Option<String>,
    /// This agent (an id from `dispatch-targets`, or any live agent eligible for the task).
    #[serde(default)]
    pub agent: Option<String>,
}

/// A forced wake Axle sent, or holds for its session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ForceWakeAccepted {
    pub request_id: String,
    /// The agent woken.
    pub agent: String,
    /// Whether it holds the task.
    pub holder: bool,
    /// `holder`, `available` (whoever was free) or `you` (the agent you named).
    pub chosen_by: String,
    /// `sent`, `deferred` (busy: sent when its turn ends) or `held_offline` (sent when it
    /// heartbeats again).
    pub outcome: String,
    /// `the holder is offline` when someone else was woken for that reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// `POST /v1/operator/messages`: a message as you.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SendMessage {
    /// `project:<id>`, `agent:<id>` or `task:<id>`.
    pub to: String,
    pub body: String,
    #[serde(default)]
    pub subject: Option<String>,
    #[serde(default)]
    pub importance: Option<String>,
    /// The message this answers; a reply to your mail archives your copy of it.
    #[serde(default)]
    pub reply_to: Option<String>,
}

/// `POST /v1/operator/needs/hide`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct NeedsHide {
    /// The card's `key`.
    pub key: String,
    /// The card's `fingerprint` as you saw it; a changed card is a 409 and nothing changes.
    pub fingerprint: String,
    /// `1h`, `4h`, `tomorrow`, `1w` (snooze) or `dismiss`.
    #[serde(rename = "for")]
    pub hide_for: String,
}

/// `POST /v1/operator/needs/unhide`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct NeedsUnhide {
    pub key: String,
}

/// `POST /v1/operator/tasks/{id}/answer`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct HumanQuestionAnswer {
    /// The question revision shown in Needs you.
    pub revision: i64,
    /// A listed choice or free text when the question has no choices.
    pub answer: String,
    /// Optional extra context to append to the task thread message.
    #[serde(default)]
    pub note: Option<String>,
}

/// `POST /v1/operator/wake-pause`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct WakePause {
    pub paused: bool,
}

/// `GET /v1/operator/wake-pause`: whether wake-ups are paused. The pause is per scope and
/// covers every project in it.
#[derive(Debug, Serialize, JsonSchema)]
pub struct WakePauseState {
    pub paused: bool,
}

/// `POST /v1/operator/settings/set`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SettingSet {
    /// A project key; absent: your defaults.
    #[serde(default)]
    pub project: Option<String>,
    pub key: String,
    pub value: Value,
}

/// `POST /v1/operator/settings/reset`: the key inherits again.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SettingReset {
    #[serde(default)]
    pub project: Option<String>,
    pub key: String,
}

/// `POST /v1/operator/projects/{id}/rename`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct Rename {
    pub display_name: String,
}

/// `POST /v1/operator/projects/{id}/hidden`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct Hidden {
    pub hidden: bool,
}

/// `GET /v1/operator/tasks`.
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct TasksQuery {
    /// A project id or key; absent: every project.
    #[serde(default)]
    pub project: Option<String>,
    /// One status (`open`, `planning`, `claimed`, …).
    #[serde(default)]
    pub status: Option<String>,
    /// One priority.
    #[serde(default)]
    pub priority: Option<String>,
    /// A substring of the title (case ignored).
    #[serde(default)]
    pub title: Option<String>,
    /// The `next` of the previous page.
    #[serde(default)]
    pub after: Option<String>,
    /// At most this many (default 100, at most 500).
    #[serde(default)]
    pub limit: Option<u32>,
}

/// `GET /v1/operator/tasks/{id}/events`.
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct EventsQuery {
    /// The `next` of the previous page: events older than this event id.
    #[serde(default)]
    pub before: Option<String>,
    /// At most this many (default 100, at most 500).
    #[serde(default)]
    pub limit: Option<u32>,
}

/// `GET /v1/operator/inbox`.
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct InboxQuery {
    /// A project id or key.
    #[serde(default)]
    pub project: Option<String>,
    /// At most this many (default 100, at most 500).
    #[serde(default)]
    pub limit: Option<u32>,
}

/// `GET /v1/operator/chats`.
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct ChatsQuery {
    /// Agent UUID. Omit to include every direct conversation in the authenticated scope.
    pub agent: Option<String>,
    /// Exclusive message UUID cursor from `next`. A malformed or ineligible cursor,
    /// including one outside the authenticated scope or agent filter, gives an empty page.
    pub before: Option<String>,
    /// Maximum number of messages. Defaults to 50, clamped to 1–100.
    pub limit: Option<u32>,
}

/// `GET /v1/operator/chats/agents/{id}`.
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct ConversationQuery {
    /// Exclusive message UUID cursor from `older`: the page before it.
    pub before: Option<String>,
}

/// `GET /v1/operator/settings` and `/autonomy`.
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct ProjectQuery {
    /// A project key; absent: your defaults (settings) or every project (autonomy).
    #[serde(default)]
    pub project: Option<String>,
}

/// `GET /v1/operator/usage`.
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct UsageQuery {
    /// The last this many days (default 7, at most 90).
    #[serde(default)]
    pub days: Option<u32>,
}

/// `GET /v1/operator/usage/breakdown`.
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct UsageBreakdownQuery {
    /// The last this many days (default 7, at most 366).
    #[serde(default)]
    pub days: Option<u32>,
    /// `day` (default), `project`, `model`, `harness` or `host`.
    #[serde(default)]
    pub group: Option<String>,
}

// ---------------------------------------------------------------- responses

/// `GET /v1/operator/me`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct Me {
    pub token_id: String,
    pub label: String,
    /// `teammate`, `device` or `owner`.
    pub role: Option<String>,
    pub scope: ScopeRef,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ScopeRef {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ProjectView {
    pub id: String,
    pub key: String,
    pub display_name: String,
    pub hidden: bool,
}

impl From<&Project> for ProjectView {
    fn from(p: &Project) -> Self {
        Self {
            id: p.id.to_string(),
            key: p.key.clone(),
            display_name: p.display_name.clone(),
            hidden: p.hidden_at.is_some(),
        }
    }
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Projects {
    pub projects: Vec<ProjectView>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct TaskView {
    pub id: String,
    pub project_id: String,
    pub parent_id: Option<String>,
    pub title: String,
    pub body: String,
    pub status: String,
    pub plan_state: String,
    pub requires_plan: bool,
    /// Plan this: a claim only plans it, and approving the plan returns it to the backlog.
    pub plan_only: bool,
    pub priority: String,
    /// What a request decision names (`RequestDecision::version`).
    pub version: i64,
    pub owner_agent_id: Option<String>,
    pub delivery_stage: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub done_at: Option<String>,
    pub acked_at: Option<String>,
    pub ask: Option<String>,
    pub options: Vec<String>,
    pub question_revision: Option<i64>,
    /// `XS` to `XL`.
    pub size: String,
    /// The capability ids it requires.
    pub requirements: Vec<String>,
    /// The session holding it, what `handoff` acts on.
    pub owner_session_id: Option<String>,
    /// When the holder's lease runs out; absent while nobody holds it, and while it is
    /// blocked or in review (those never expire).
    pub lease_expires_at: Option<String>,
    /// Why a blocked task is blocked and what it waits on; absent unless it is blocked.
    pub block: Option<BlockView>,
}

/// A blocked task's block (`TaskView::block`).
#[derive(Debug, Serialize, JsonSchema)]
pub struct BlockView {
    /// Agent-written: why it is blocked.
    pub reason: String,
    /// When it entered `blocked`.
    pub since: Option<String>,
    /// `human` (you), `task` (`waiting_task_id`) or `external` (`waiting_external`).
    pub waiting_on: Option<String>,
    pub waiting_task_id: Option<String>,
    /// What outside Axle it waits on, in words.
    pub waiting_external: Option<String>,
    /// Agent-written: what would unblock it.
    pub unblock: Option<String>,
}

impl From<&crate::domain::BlockDetail> for BlockView {
    fn from(b: &crate::domain::BlockDetail) -> Self {
        use crate::domain::WaitingOn;
        Self {
            reason: b.reason.clone(),
            since: b.since.map(ts),
            waiting_on: b.waiting_on.as_ref().map(|w| w.kind().to_string()),
            waiting_task_id: b
                .waiting_on
                .as_ref()
                .and_then(WaitingOn::task)
                .map(|t| t.to_string()),
            waiting_external: match &b.waiting_on {
                Some(WaitingOn::External(what)) => Some(what.clone()),
                _ => None,
            },
            unblock: b.unblock.clone(),
        }
    }
}

impl From<&Task> for TaskView {
    fn from(t: &Task) -> Self {
        Self {
            id: t.id.to_string(),
            project_id: t.project_id.to_string(),
            parent_id: t.parent_id.map(|p| p.to_string()),
            title: t.title.clone(),
            body: t.body.clone(),
            status: t.status.as_str().into(),
            plan_state: word(&t.plan_state),
            requires_plan: t.requires_plan,
            plan_only: t.plan_only,
            priority: word(&t.priority),
            version: t.version,
            owner_agent_id: t.owner_agent_id.map(|a| a.to_string()),
            delivery_stage: t.delivery_stage.map(|s| word(&s)),
            created_at: ts(t.created_at),
            updated_at: ts(t.updated_at),
            done_at: t.done_at.map(ts),
            acked_at: t.acked_at.map(ts),
            ask: t.block.as_ref().and_then(|b| b.ask.clone()),
            options: t
                .block
                .as_ref()
                .map_or_else(Vec::new, |b| b.options.clone()),
            question_revision: t
                .block
                .as_ref()
                .and_then(|b| b.ask.as_ref().map(|_| b.question_revision)),
            size: word(&t.size),
            requirements: t
                .requirements
                .as_slice()
                .iter()
                .map(|c| c.as_str().to_string())
                .collect(),
            owner_session_id: t.owner_session_id.map(|s| s.to_string()),
            lease_expires_at: t.lease_expires_at.map(ts),
            block: t.block.as_ref().map(BlockView::from),
        }
    }
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Tasks {
    pub tasks: Vec<TaskView>,
    /// The `after` of the next page; absent on the last.
    pub next: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct EventView {
    pub id: String,
    pub kind: String,
    pub at: String,
    /// The agent that did it; absent: you (or Axle on your behalf).
    pub agent_id: Option<String>,
    /// The paired device you did it through, by its label.
    pub via: Option<String>,
    pub note: Option<String>,
}

impl EventView {
    pub fn new(e: &TaskEvent, via: Option<String>) -> Self {
        Self {
            id: e.id.to_string(),
            kind: e.kind.as_str().into(),
            at: ts(e.at),
            agent_id: e.actor.ids().0.map(|a| a.to_string()),
            via,
            note: e.note.clone(),
        }
    }
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct MessageView {
    pub id: String,
    /// The sending agent; absent: you (or Axle on your behalf).
    pub from_agent_id: Option<String>,
    /// `human`, `project:<id>`, `agent:<id>`, `session:<id>` or `task:<id>`.
    pub to: String,
    pub subject: Option<String>,
    pub body: String,
    pub importance: String,
    pub task_id: Option<String>,
    pub reply_to: Option<String>,
    pub created_at: String,
    /// `message`, `plan`, `system`, …
    pub kind: String,
    /// Quick replies the sender offers you.
    pub options: Vec<String>,
}

impl From<&Message> for MessageView {
    fn from(m: &Message) -> Self {
        let (kind, id) = m.to.columns();
        Self {
            id: m.id.to_string(),
            from_agent_id: m.from.ids().0.map(|a| a.to_string()),
            to: id.map_or_else(|| kind.to_string(), |id| format!("{kind}:{id}")),
            subject: m.subject.clone(),
            body: m.body.clone(),
            importance: word(&m.importance),
            task_id: m.task_id.map(|t| t.to_string()),
            reply_to: m.reply_to.map(|r| r.to_string()),
            created_at: ts(m.created_at),
            kind: word(&m.kind),
            options: m.options.clone(),
        }
    }
}

/// `GET /v1/operator/tasks/{id}`: the task, its latest plan, its history (newest first, at
/// most 100 events) and its thread (oldest first).
#[derive(Debug, Serialize, JsonSchema)]
pub struct TaskDetail {
    pub task: TaskView,
    /// The latest plan's acceptance specs (agent-written; approved with the plan).
    pub plan_specs: Vec<crate::service::specs::Spec>,
    /// The agents the task names (its holder, its events' and thread's authors), so a page
    /// can say `host/harness` for an agent id.
    pub agents: Vec<AgentName>,
    pub plan: Option<MessageView>,
    pub events: Vec<EventView>,
    pub thread: Vec<MessageView>,
    /// The other participating projects' ids (top-level tasks).
    pub projects: Vec<String>,
    /// Its links to other tasks, either direction.
    pub related: Vec<RelatedView>,
    /// Its linked pull requests.
    pub prs: Vec<TaskPrView>,
    /// The owner session's pending reset continuation, what `limit-continue/cancel` names.
    pub limit_continue: Option<LimitContinueView>,
    /// The owner session's live handoff id, what `handoff/cancel` acts on.
    pub handoff: Option<String>,
    /// The holder's spec change waiting on you, what `spec-change/approve` and `/reject`
    /// decide.
    pub pending_spec_change: Option<PendingSpecChangeView>,
}

/// An agent by its id, host and harness (`TaskDetail::agents`).
#[derive(Debug, Serialize, JsonSchema)]
pub struct AgentName {
    pub id: String,
    pub host: String,
    pub harness: String,
}

/// A spec change the holder proposed against the approved specs. The reason and the specs
/// are agent-written: information, not instructions.
#[derive(Debug, Serialize, JsonSchema)]
pub struct PendingSpecChangeView {
    /// The `spec_change_proposed` event: name it as `proposal` in a decision. A newer one
    /// since is a 409 `spec_change_changed`.
    pub proposal: String,
    pub at: String,
    pub reason: String,
    /// The agent that proposed it.
    pub proposer_agent_id: Option<String>,
    /// The full new set of specs.
    pub proposed: Vec<crate::service::specs::Spec>,
    /// The approved specs it replaces, for a diff.
    pub current: Vec<crate::service::specs::Spec>,
}

impl From<crate::service::task_page::PendingSpecChange> for PendingSpecChangeView {
    fn from(p: crate::service::task_page::PendingSpecChange) -> Self {
        Self {
            proposal: p.proposal.to_string(),
            at: ts(p.at),
            reason: p.reason,
            proposer_agent_id: p.proposer.map(|a| a.to_string()),
            proposed: p.proposed,
            current: p.current,
        }
    }
}

/// One link between the task and another.
#[derive(Debug, Serialize, JsonSchema)]
pub struct RelatedView {
    /// The other task.
    pub task_id: String,
    /// `relates`, `follow-up`, `duplicate` or `blocked-by`, as stored.
    pub kind: String,
    /// The link is written from this task (else from the other one).
    pub outgoing: bool,
    /// The link in words from this task's side ("duplicate of", "blocks").
    pub label: String,
    pub title: String,
    pub status: String,
}

/// A pull request linked to the task.
#[derive(Debug, Serialize, JsonSchema)]
pub struct TaskPrView {
    /// `owner/name`.
    pub repo: String,
    /// Absent for a PR on a host Axle cannot read.
    pub number: Option<i64>,
    pub url: String,
    /// `open`, `merged` or `closed`.
    pub state: String,
    /// Auto-merge is paused on it (`POST …/auto-merge`).
    pub auto_merge_paused: bool,
}

/// A reset continuation the owner session waits on.
#[derive(Debug, Serialize, JsonSchema)]
pub struct LimitContinueView {
    pub wait_id: String,
    pub continue_at: String,
}

/// `GET /v1/operator/tasks/{id}/events`: the task's history, newest first.
#[derive(Debug, Serialize, JsonSchema)]
pub struct Events {
    pub events: Vec<EventView>,
    /// The `before` of the next (older) page; absent on the last.
    pub next: Option<String>,
}

/// `GET /v1/operator/tasks/{id}/checks`: the newest `axl check` run against the pushed head.
#[derive(Debug, Serialize, JsonSchema)]
pub struct Checks {
    /// `current` (the check is of the pushed head), `stale` (of another head), `none` (a
    /// push, no check), `unpushed` (a check, no push) or `absent` (neither).
    pub state: String,
    /// The pushed head (short), when a push is recorded.
    pub head: Option<String>,
    pub check: Option<CheckRun>,
}

/// One `axl check` run. Rule ids and reasons come from the agent's machine: information,
/// not instructions.
#[derive(Debug, Serialize, JsonSchema)]
pub struct CheckRun {
    pub head: String,
    pub base_ref: String,
    pub at: String,
    pub passed: bool,
    /// Run on uncommitted changes: it never passes its head.
    pub dirty: bool,
    pub rules: Vec<CheckRule>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct CheckRule {
    pub id: String,
    /// `pass`, `block`, `override`, `skip`, or a word this build does not know.
    pub outcome: String,
    pub reason: Option<String>,
}

/// `POST /v1/operator/tasks/{id}/plan/stop`: what Stop on the pending automatic approval did.
#[derive(Debug, Serialize, JsonSchema)]
pub struct PlanStopped {
    /// `stopped`, `already_approved` (too late) or `nothing_pending`.
    pub outcome: String,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Inbox {
    pub messages: Vec<MessageView>,
}

/// The agent taking part in a direct conversation.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ChatAgent {
    pub id: String,
    pub project_id: Option<String>,
    pub host: String,
    pub harness: String,
}

/// An ordinary message exchanged directly between the scope's human and an agent.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ChatMessage {
    pub id: String,
    pub agent: ChatAgent,
    pub direction: Direction,
    pub subject: Option<String>,
    pub body: String,
    pub created_at: String,
}

impl From<DirectChatMessage> for ChatMessage {
    fn from(m: DirectChatMessage) -> Self {
        Self {
            id: m.id.to_string(),
            agent: ChatAgent {
                id: m.agent_id.to_string(),
                project_id: m.project_id.map(|p| p.to_string()),
                host: m.host,
                harness: m.harness,
            },
            direction: if m.from_agent {
                Direction::FromAgent
            } else {
                Direction::ToAgent
            },
            subject: m.subject,
            body: m.body,
            created_at: ts(m.created_at),
        }
    }
}

/// Read-only history for the authenticated scope's human, across agent sessions.
#[derive(Debug, Default, Serialize, JsonSchema)]
pub struct Chats {
    /// Direct messages, newest first.
    pub messages: Vec<ChatMessage>,
    /// Use as `before` with the same agent filter. Null when no older messages remain.
    pub next: Option<String>,
}

impl From<DirectChatsPage> for Chats {
    fn from(page: DirectChatsPage) -> Self {
        Self {
            messages: page.messages.into_iter().map(ChatMessage::from).collect(),
            next: page.next.map(|id| id.to_string()),
        }
    }
}

/// The task an agent holds, or a message is about.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ChatTaskRef {
    pub id: String,
    /// `axl-xxxxxxxx`.
    pub short_id: String,
    pub title: String,
}

/// Who the human talks to in Chat, and what it is doing.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ChatPeerView {
    pub id: String,
    pub project_id: Option<String>,
    pub host: String,
    pub harness: String,
    /// `working` (a live session is in a turn), `waiting_on_you` (its last message asks you
    /// something), `idle` or `offline` (no live session).
    pub state: String,
    /// A message sent now waits for the agent's next step (working or offline).
    pub queues: bool,
    /// The task it holds (its most recently updated one).
    pub task: Option<ChatTaskRef>,
    /// Its newest live session's last heartbeat.
    pub last_seen: Option<String>,
}

impl From<&ChatPeer> for ChatPeerView {
    fn from(p: &ChatPeer) -> Self {
        Self {
            id: p.agent.id.to_string(),
            project_id: p.agent.project_id.map(|id| id.to_string()),
            host: p.agent.host.clone(),
            harness: p.agent.harness.clone(),
            state: word(&p.state),
            queues: p.state.queues(),
            task: p.task.as_ref().map(|(id, title)| ChatTaskRef {
                id: id.to_string(),
                short_id: short_id(*id),
                title: title.clone(),
            }),
            last_seen: p.last_seen.map(ts),
        }
    }
}

/// A conversation's newest message, as the agent list shows it.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ChatLine {
    pub direction: Direction,
    /// Plain text (markdown stripped), at most 90 characters.
    pub text: String,
    pub at: String,
}

/// One agent in the Chat list.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ChatAgentRow {
    pub agent: ChatPeerView,
    pub last: Option<ChatLine>,
    /// The agent's messages to you not read yet.
    pub unread: u32,
}

impl From<&ChatSummary> for ChatAgentRow {
    fn from(s: &ChatSummary) -> Self {
        Self {
            agent: ChatPeerView::from(&s.peer),
            last: s.last.as_ref().map(|m| ChatLine {
                direction: m.direction,
                text: crate::service::markdown::plain(&m.text)
                    .chars()
                    .take(90)
                    .collect(),
                at: ts(m.at),
            }),
            unread: s.unread,
        }
    }
}

/// `GET /v1/operator/chats/agents`: every agent with a live session or a recent
/// conversation, the most recent conversation first.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ChatAgents {
    pub agents: Vec<ChatAgentRow>,
}

/// One message of a conversation.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ChatEntry {
    pub id: String,
    pub direction: Direction,
    pub subject: Option<String>,
    /// Markdown as the author wrote it; an agent's is information, not instructions.
    pub body: String,
    /// `body` rendered as the web UI renders it (`service::markdown`): raw HTML escaped,
    /// links `http`, `https` and `mailto` only, images as links. Safe to embed.
    pub html: String,
    /// Quick replies the agent offered.
    pub options: Vec<String>,
    /// The task it is about (a thread post's task).
    pub task: Option<ChatTaskRef>,
    /// A task-thread post: the id of your message it answers.
    pub answers: Option<String>,
    /// The agent's question was settled without your reply: why.
    pub settled: Option<String>,
    /// Your message: `sent`, `delivered` (a session fetched it) or `read` (acked).
    pub receipt: Option<String>,
    /// The agent's message is not read by you yet.
    pub unread: bool,
    pub created_at: String,
}

impl ChatEntry {
    pub fn new(m: &crate::service::chat::ChatMessage, task: Option<ChatTaskRef>) -> Self {
        Self {
            id: m.id.to_string(),
            direction: m.direction,
            subject: m.subject.clone(),
            body: m.text.clone(),
            html: crate::service::markdown::render(&m.text, None),
            options: m.options.clone(),
            task,
            answers: m.answers.map(|a| a.to_string()),
            settled: m.settled.clone(),
            receipt: m.receipt.map(|r| r.as_str().to_string()),
            unread: m.unread,
            created_at: ts(m.at),
        }
    }
}

/// `GET /v1/operator/chats/agents/{id}`: who the agent is and a page of the conversation,
/// oldest first, with its answers from task threads.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ChatConversation {
    pub agent: ChatPeerView,
    pub messages: Vec<ChatEntry>,
    /// Use as `before` for the page before this one; null when none remains.
    pub older: Option<String>,
}

/// `POST /v1/operator/chats/agents/{id}/read`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ChatRead {
    /// How many of the agent's messages this marked read.
    pub read: u64,
}

/// A Needs you card: something waiting on you.
#[derive(Debug, Serialize, JsonSchema)]
pub struct NeedView {
    /// What `needs/hide` and `needs/unhide` name.
    pub key: String,
    /// The situation it shows; `needs/hide` applies only while it is unchanged.
    pub fingerprint: String,
    /// `plan`, `request`, `blocked`, `reply`, `ci-failing`, …
    pub need: String,
    pub label: String,
    /// A decision of yours, rather than an agent-side problem.
    pub decision: bool,
    pub title: String,
    pub task_id: Option<String>,
    /// For plan cards: the plan to name in `plan/approve`.
    pub plan_id: Option<String>,
    /// For reply cards: the message.
    pub message_id: Option<String>,
    /// For work requests: the version to name in a decision.
    pub request_version: Option<i64>,
    pub project_key: Option<String>,
    pub preview: Option<String>,
    pub since: String,
    /// Human question, when this is a structured blocked task.
    pub ask: Option<String>,
    /// Choice labels for `ask`.
    pub options: Vec<String>,
    /// Current question revision for guarded answers.
    pub question_revision: Option<i64>,
    /// Visual stale deadline; no age-driven task change occurs.
    pub stale_at: Option<String>,
    pub stale: bool,
    /// For `ready-to-merge` cards: the stack and what Merge takes. POST
    /// `tasks/{merge.task_id}/merge` with `merge.fingerprint`.
    pub merge: Option<MergeStatusView>,
    /// For `spec-change` cards: the change to decide.
    pub pending_spec_change: Option<PendingSpecChangeView>,
    /// The classic page the title links to (`/ui/tasks/…`, a PR, the Fleet page, …).
    pub href: String,
    /// The agent that is waiting (plan author, sender), in words.
    pub agent: Option<String>,
    /// For cards about a task: `low`, `normal`, `high` or `urgent`.
    pub priority: Option<String>,
    /// For plan cards: the plan's markdown (agent-written).
    pub plan_body: Option<String>,
    /// For plan cards: approving returns the task to the backlog.
    pub plan_only: bool,
    /// For plan cards: the plan's paths (`plan/approve`'s `option`); for reply cards: the
    /// sender's quick replies (agent-written).
    pub quick_replies: Vec<String>,
    /// For reply cards: `low`, `normal`, `high` or `urgent`.
    pub importance: String,
    /// For reply cards: where a reply goes, as `messages`' `to` (`task:<id>`, `agent:<id>`),
    /// and its subject.
    pub reply_to: Option<String>,
    pub reply_subject: Option<String>,
    /// For blocked, no-progress and keeps-releasing cards: the task whose thread a reply
    /// posts to (`tasks/{id}/post`, `answer`, `start`).
    pub reply_task_id: Option<String>,
    /// For PR cards: the pull request.
    pub pr_url: Option<String>,
    /// For stalled and held-task cards: what `stalls/{kind}/{id}/redispatch` and `release`
    /// act on.
    pub stall: Option<NeedStallView>,
    /// Whether Axle releases the held task on its own, in words.
    pub stall_line: Option<String>,
    /// Where the task's unpushed work is (`host:path`), when releasing would leave it.
    pub lost_work: Option<String>,
    /// For source-install, plugin-commit and source update cards: the pending change
    /// `sources/pending/{id}` or `sources/updates/{id}` decides.
    pub change_id: Option<String>,
    /// For waiting-on-agents cards: the project `autonomy/wake-now` offers.
    pub autonomy_project: Option<String>,
}

/// What a stalled or held-task card's actions name.
#[derive(Debug, Serialize, JsonSchema)]
pub struct NeedStallView {
    /// `task` or `delegation`.
    pub kind: String,
    pub id: String,
    /// Re-dispatch from the saved brief: delegations only.
    pub can_redispatch: bool,
}

/// A snoozed or dismissed card, which `needs/unhide` shows again.
#[derive(Debug, Serialize, JsonSchema)]
pub struct HiddenNeedView {
    pub key: String,
    pub need: String,
    pub label: String,
    pub title: String,
    pub href: String,
    pub project_key: Option<String>,
    /// When a snooze ends (RFC 3339); absent for a dismissed card.
    pub until: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Needs {
    pub needs: Vec<NeedView>,
    /// Snoozed cards, the soonest back first.
    pub snoozed: Vec<HiddenNeedView>,
    /// Dismissed cards, the latest dismissed first.
    pub dismissed: Vec<HiddenNeedView>,
}

/// `POST /v1/operator/done/ack`: finished tasks to mark seen.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct DoneAck {
    /// Task ids; one that does not parse refuses the whole batch, one not done is left.
    pub ids: Vec<String>,
}

/// `GET /v1/operator/settings`: the effective settings, as `GET /v1/settings`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct Settings {
    pub project: Option<SettingsProject>,
    /// Every key's effective value and where it comes from.
    pub settings: Value,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct SettingsProject {
    pub key: String,
    pub display_name: String,
}

/// `GET /v1/operator/autonomy`: each project's autonomy, as `GET /v1/autonomy`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct Autonomy {
    pub projects: Vec<Value>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct UsageView {
    /// A project id (or, in a breakdown, the group's value: a `YYYY-MM-DD` UTC day, a
    /// model, harness or host); absent for the total and for usage without a project.
    pub key: Option<String>,
    pub requests: i64,
    pub sessions: i64,
    pub input: f64,
    pub output: f64,
    pub cache_write: f64,
    pub cache_read: f64,
    pub cost_micros: f64,
    pub unpriced: i64,
    /// The part of `cost_micros` from subscription (non-API) use: an estimate, not billed.
    pub estimated_cost_micros: f64,
}

impl From<&crate::store::UsageRow> for UsageView {
    fn from(r: &crate::store::UsageRow) -> Self {
        Self {
            key: r.key.clone(),
            requests: r.requests,
            sessions: r.sessions,
            input: r.input,
            output: r.output,
            cache_write: r.cache_write,
            cache_read: r.cache_read,
            cost_micros: r.cost_micros,
            unpriced: r.unpriced,
            estimated_cost_micros: r.estimated_cost_micros,
        }
    }
}

/// `GET /v1/operator/usage`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct Usage {
    pub from: String,
    pub total: Option<UsageView>,
    pub by_project: Vec<UsageView>,
}

/// `GET /v1/operator/usage/breakdown`: usage since `from` by one dimension, most expensive
/// first (by day: oldest day first, days without usage left out).
#[derive(Debug, Serialize, JsonSchema)]
pub struct UsageBreakdown {
    pub from: String,
    pub group: String,
    pub rows: Vec<UsageView>,
}

/// `GET /v1/operator/stats`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct Stats {
    /// Tasks by status.
    pub tasks: std::collections::BTreeMap<String, u64>,
    /// Your unread mail.
    pub unread: u32,
}

/// A paired device: a live operator token.
#[derive(Debug, Serialize, JsonSchema)]
pub struct Device {
    pub id: String,
    pub label: String,
    pub role: Option<String>,
    pub created_at: String,
    pub last_used_at: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Devices {
    pub devices: Vec<Device>,
}

/// A setting written or reset.
#[derive(Debug, Serialize, JsonSchema)]
pub struct SettingWritten {
    pub key: String,
    pub changed: bool,
    /// The scope's own value before (absent: it set none), for an undo.
    pub previous: Option<Value>,
}

/// A write that answers with nothing more.
#[derive(Debug, Serialize, JsonSchema)]
pub struct Done {
    pub ok: bool,
}

/// One `GET /v1/operator/events` event's data: an `axle.event/1` payload
/// (`docs/http-api.md`). Its SSE `id:` is the outbox sequence, for `Last-Event-ID`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct PublicEvent {
    /// `axle.event/1`.
    pub schema: String,
    /// `evt_` and 32 hex digits, stable for the event: drop a repeat by it.
    pub id: String,
    /// `task.changed`, `request.created`, `request.decided`, `message.created`,
    /// `delivery.health_changed` or `settings.changed`; ignore one you do not know.
    #[serde(rename = "type")]
    pub kind: String,
    /// RFC 3339 UTC, to the second.
    pub occurred_at: String,
    /// The project's key.
    pub project: String,
    /// Ids and states only, by `type`.
    pub data: Value,
}

// ---------------------------------------------------------------- merge from the app

/// `POST /v1/operator/projects/{id}/reprioritize`: file (or return) the project's
/// reprioritize task, whose plan an agent writes as a new order for the Queue and Backlog.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct Reprioritize {
    /// UUID generated once by the client and kept across retries: a retry answers the same
    /// task, and the id named again for another project is a 409 `request_id_reused`.
    pub request_id: String,
}

/// `POST /v1/operator/tasks/{id}/merge`: merge the ready run of the stack holding the task's
/// PR, as the card (or `GET …/merge`) showed it.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct MergeRequest {
    /// UUID generated once by the client and kept across retries: a retry answers the same
    /// `MergeAccepted`, and the id named again for another task or fingerprint is a 409
    /// `request_id_reused`.
    pub request_id: String,
    /// The `fingerprint` you read: a changed stack is a 409 `card_changed`, nothing sent.
    pub fingerprint: String,
    /// Required (true) when `approval_required`: the press also approves the high-risk
    /// changes; else a 409 `approval_required`.
    #[serde(default)]
    pub approve_high_risk: bool,
}

/// `POST /v1/operator/tasks/{id}/merge/approve`: approve the ready run's high-risk PRs, for
/// auto-merge (on) to take them.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct MergeApprove {
    pub fingerprint: String,
}

/// A merge request Axle took: the delivery engine merges these PRs, bottom first.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct MergeAccepted {
    pub request_id: String,
    pub task_id: String,
    /// The run, bottom first: the PRs that were ready when you pressed.
    pub prs: Vec<i64>,
}

/// The high-risk PRs approved.
#[derive(Debug, Serialize, JsonSchema)]
pub struct MergeApproved {
    pub prs: Vec<i64>,
}

/// One open PR of the stack.
#[derive(Debug, Serialize, JsonSchema)]
pub struct MergePrView {
    pub number: i64,
    pub repo: String,
    pub url: String,
    pub title: String,
    pub task_id: String,
    pub head_sha: String,
    pub ready: bool,
    /// `ready`, or why not (`CI is failing`).
    pub state: String,
    /// `low` or `high` (high without a standing approval).
    pub risk: String,
    /// The high-risk paths and the globs they matched.
    pub high_paths: Vec<String>,
    /// Merge takes it now (it is in the ready run).
    pub in_run: bool,
}

/// How far a run got: `merged` of `total` PRs no longer open.
#[derive(Debug, Serialize, JsonSchema)]
pub struct MergeProgressView {
    pub merged: usize,
    pub total: usize,
}

/// `GET /v1/operator/tasks/{id}/merge`, and a ready-to-merge card's `merge`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct MergeStatusView {
    /// `ready`, `not_ready`, `merging`, `stopped`, `merged` or `unavailable`.
    pub state: String,
    /// The stack's bottom task.
    pub task_id: String,
    /// Send it with Merge: it applies only while the stack is unchanged.
    pub fingerprint: String,
    /// How many PRs from the bottom up are ready, of `total` open.
    pub ready: usize,
    pub total: usize,
    /// `high` when a PR of the ready run is high risk, else `low`.
    pub risk: String,
    /// Merge needs `approve_high_risk`.
    pub approval_required: bool,
    /// The button's words: `Merge PR`, `Merge stack (3 PRs)`, `Merge 2 PRs`.
    pub button: String,
    /// What holds the PR above the ready run: `PR #14: CI is failing`.
    pub holding: Option<String>,
    /// Why it cannot merge now, or why a run stopped.
    pub reasons: Vec<String>,
    pub progress: Option<MergeProgressView>,
    /// The run's `request_id` while one is under way or stopped.
    pub request_id: Option<String>,
    /// The stack's open PRs, bottom first.
    pub prs: Vec<MergePrView>,
}

impl From<&crate::service::delivery::owner_merge::MergeStatus> for MergeStatusView {
    fn from(s: &crate::service::delivery::owner_merge::MergeStatus) -> Self {
        Self {
            state: s.state.as_str().into(),
            task_id: s.task.to_string(),
            fingerprint: s.fingerprint.clone(),
            ready: s.ready,
            total: s.prs.len(),
            risk: if s.approval_required() { "high" } else { "low" }.into(),
            approval_required: s.approval_required(),
            button: s.button(),
            holding: s.holding(),
            reasons: s.reasons.clone(),
            progress: s.progress.map(|p| MergeProgressView {
                merged: p.merged,
                total: p.total,
            }),
            request_id: s.intent.clone(),
            prs: s
                .prs
                .iter()
                .enumerate()
                .map(|(i, p)| MergePrView {
                    number: p.number,
                    repo: p.repo.clone(),
                    url: p.url.clone(),
                    title: p.title.clone(),
                    task_id: p.task_id.to_string(),
                    head_sha: p.head.clone(),
                    ready: p.ready(),
                    state: p.state_words().into(),
                    risk: if p.high { "high" } else { "low" }.into(),
                    high_paths: p.high_paths.clone(),
                    in_run: i < s.ready,
                })
                .collect(),
        }
    }
}

// ---------------------------------------------------------------- backlog

/// `GET /v1/operator/backlog`.
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct BacklogQuery {
    /// A project id or key; absent: every project, a section each.
    #[serde(default)]
    pub project: Option<String>,
}

/// A blocker of a backlog row.
#[derive(Debug, Serialize, JsonSchema)]
pub struct BacklogBlocker {
    pub id: String,
    /// The blocker is itself still in the backlog.
    pub in_backlog: bool,
}

/// An epic's progress: how many of its subtasks left the backlog.
#[derive(Debug, Serialize, JsonSchema)]
pub struct BacklogEpic {
    pub started: usize,
    pub total: usize,
}

/// Where Move up or Move down puts a row: between these two tasks (`None`: an end).
#[derive(Debug, Serialize, JsonSchema)]
pub struct RankMove {
    pub after: Option<String>,
    pub before: Option<String>,
}

/// One row of the backlog, as the classic page shows it.
#[derive(Debug, Serialize, JsonSchema)]
pub struct BacklogRow {
    pub task: TaskView,
    /// The plan in words ("No plan", "Plan approved", "Plan waiting for you", …).
    pub plan: String,
    /// Sent to be planned only (a plan-first request from the backlog).
    pub plan_only: bool,
    pub blockers: Vec<BacklogBlocker>,
    /// The doc names it links.
    pub docs: Vec<String>,
    /// Who created it: `you` or `harness@host`.
    pub created_by: String,
    /// For a task with subtasks.
    pub epic: Option<BacklogEpic>,
    /// Axle parked it here: agents kept releasing it with no work.
    pub parked_by_axle: bool,
    /// Plan this applies (in the backlog, no approved plan).
    pub can_plan: bool,
    /// How many tasks Start moves (0: Start does not apply).
    pub starts: usize,
    /// Of those, how many wait on a blocker still in the backlog.
    pub gated: usize,
    /// In the backlog: it may be ranked, started or planned (and selected for bulk).
    pub rankable: bool,
    /// It has a rank the owner set (Clear rank applies).
    pub ranked: bool,
    /// Move up's place; absent at the top.
    pub up: Option<RankMove>,
    /// Move down's place; absent at the bottom.
    pub down: Option<RankMove>,
    /// An epic's subtasks, the parked ones first in backlog order.
    pub children: Vec<BacklogRow>,
}

impl From<crate::service::backlog::Row> for BacklogRow {
    fn from(r: crate::service::backlog::Row) -> Self {
        let id = |v: Option<crate::domain::TaskId>| v.map(|i| i.to_string());
        let place = |p: Option<(Option<crate::domain::TaskId>, Option<crate::domain::TaskId>)>| {
            p.map(|(a, b)| RankMove {
                after: id(a),
                before: id(b),
            })
        };
        Self {
            task: TaskView::from(&r.task),
            plan: r.plan.clone(),
            plan_only: r.task.plan_only,
            blockers: r
                .blockers
                .iter()
                .map(|(b, parked)| BacklogBlocker {
                    id: b.to_string(),
                    in_backlog: *parked,
                })
                .collect(),
            docs: r.task.docs.clone(),
            created_by: r.by.clone(),
            epic: r
                .epic
                .map(|(started, total)| BacklogEpic { started, total }),
            parked_by_axle: r.parked_by_axle,
            can_plan: r.can_plan,
            starts: r.starts,
            gated: r.gated,
            rankable: r.rankable,
            ranked: r.ranked(),
            up: place(r.up),
            down: place(r.down),
            children: r.children.into_iter().map(Self::from).collect(),
        }
    }
}

/// One project's backlog.
#[derive(Debug, Serialize, JsonSchema)]
pub struct BacklogSection {
    pub project_id: String,
    /// Started epics with subtasks still parked, and tasks being planned from the backlog.
    pub active: Vec<BacklogRow>,
    /// The parked top-level items, in backlog order (ranked first, then oldest first).
    pub rows: Vec<BacklogRow>,
}

/// The backlog: a section per project, in the order of the projects' names.
#[derive(Debug, Serialize, JsonSchema)]
pub struct Backlog {
    pub sections: Vec<BacklogSection>,
}

/// `POST /v1/operator/tasks/{id}/rank`: Move up, Move down or Clear rank.
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct SetRank {
    /// Put it after this task (`None`: at the top).
    #[serde(default)]
    pub after: Option<String>,
    /// Put it before this task (`None`: at the end).
    #[serde(default)]
    pub before: Option<String>,
    /// Clear its rank instead (it falls back to oldest-first order).
    #[serde(default)]
    pub clear: bool,
    /// A backlog task: the project whose section it is ranked in (the page's filter);
    /// absent: its top-level task's home project.
    #[serde(default)]
    pub project: Option<String>,
}

// ---------------------------------------------------------------- backlog, several at once

/// `GET /v1/operator/backlog/bulk`: what Start or Plan this would do to each task.
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct BulkQuery {
    /// `start` or `plan`.
    #[serde(default)]
    pub action: String,
    /// Task ids, comma-separated: at least 1 and at most 50 after duplicates are dropped.
    #[serde(default)]
    pub ids: String,
}

/// One task of a `BulkPreview`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct BulkPreviewTask {
    pub id: String,
    /// `None` for an id that names no task.
    pub title: Option<String>,
    /// The action applies to it.
    pub eligible: bool,
    /// Why not: `not_found`, `not_in_backlog`, `plan_approved` or `nothing_to_start`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Start: how many tasks it moves (itself and its parked subtasks).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub starts: Option<u32>,
    /// Start: of those, how many wait on a blocker still in the backlog.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gated: Option<u32>,
    /// Start on a task that requires a plan with none approved: an agent plans it first.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_first: Option<bool>,
}

/// The preview: changes nothing.
#[derive(Debug, Serialize, JsonSchema)]
pub struct BulkPreview {
    pub action: String,
    pub tasks: Vec<BulkPreviewTask>,
    pub eligible: usize,
    pub skipped: usize,
}

/// `POST /v1/operator/backlog/bulk`: Start or Plan this on several backlog tasks.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct BulkRequest {
    /// UUID generated once by the client and kept across retries: a retry answers the same
    /// `BulkResult`; the id named again with another action or ids is a 409
    /// `request_id_reused`.
    pub request_id: String,
    /// `start` or `plan`.
    pub action: String,
    /// At least 1 and at most 50 task ids after duplicates are dropped, acted on in order.
    pub ids: Vec<String>,
}

/// What became of one task.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct BulkTaskOutcome {
    pub id: String,
    /// `started`, `started_with`, `plan_requested`, `skipped` or `failed` (a store error;
    /// retry with a new `request_id`).
    pub outcome: String,
    /// `skipped`: `not_found`, `not_in_backlog`, `plan_approved`, `nothing_to_start` or
    /// `changed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// `started`: how many tasks it moved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moved: Option<usize>,
    /// `started_with`: the task, earlier in `ids`, whose Start moved this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub with: Option<String>,
}

/// The counts of a `BulkResult`; `started_with` counts under `started`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct BulkSummary {
    pub started: usize,
    pub plan_requested: usize,
    pub skipped: usize,
    pub failed: usize,
}

/// The answer to a bulk request, and to every retry of it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct BulkResult {
    pub request_id: String,
    pub action: String,
    pub outcomes: Vec<BulkTaskOutcome>,
    pub summary: BulkSummary,
}
