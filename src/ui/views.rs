//! Page and fragment handlers and the view models they render (askama, auto-escaped: peer
//! strings are never marked safe). Projects are labelled by display name; the key is only
//! ever a `title` (hover) attribute.

use super::components::{Nav, ProjectPicker, Shell};
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

use askama::Template;
use axum::Extension;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use serde::Deserialize;
use time::{Duration, OffsetDateTime};

use super::SessionCtx;
use crate::delivery::stages::column as stage_column;
use crate::domain::{
    Actor, Address, Agent, AgentId, DeliveryStage, Importance, PlanState, PrState, Priority,
    Project, ProjectId, SessionId, Task, TaskEvent, TaskEventKind, TaskId, TaskPr, TaskStatus,
    short_id,
};
use crate::events::Event;
use crate::http::AppState;
use crate::service::delivery::readiness::{Blocker, MergeReason, Readiness};
use crate::service::settings;
use crate::service::tasks::Progress;
use crate::store::{Store, StoreError, StoreResult, TaskFilter, TaskOrder};
use crate::ui::auto_merge::MergeRisk;

/// The Done column shows at most this many cards (`Ack all` acks exactly these).
pub const DONE_COLUMN_LIMIT: u32 = 50;
/// The cookie holding the viewer's card density (`compact` or `detailed`).
pub const DENSITY_COOKIE: &str = "axl_density";
/// Replaced with the requesting session's token after reading or rendering a cached fragment.
pub(super) const CSRF_PLACEHOLDER: &str = "__AXL_BOARD_CSRF_PLACEHOLDER__";
/// The overview shows agents seen within this window.
pub const AGENT_WINDOW: Duration = Duration::hours(24);
/// The deepest parent chain the live stream walks up to find a card.
const MAX_DEPTH: usize = 16;

const COLUMNS: [(TaskStatus, &str); 5] = [
    (TaskStatus::Open, "Open"),
    (TaskStatus::Claimed, "Claimed"),
    (TaskStatus::Blocked, "Blocked"),
    (TaskStatus::Review, "Review"),
    (TaskStatus::Done, "Done"),
];

// ---------------------------------------------------------------- errors

/// A failed UI request: 404 for unknown things, 500 (logged) for store errors.
#[derive(Debug, thiserror::Error)]
pub enum UiError {
    #[error("not found: {0}")]
    NotFound(&'static str),
    /// A form value the action cannot use (422).
    #[error("{0}")]
    Invalid(String),
    /// A form that is missing a field our own pages always send (400).
    #[error("{0}")]
    BadRequest(&'static str),
    /// The action does not fit the current state, like releasing an open task (409).
    #[error("{0}")]
    Conflict(String),
    #[error("{0}")]
    Internal(String),
}

impl From<StoreError> for UiError {
    fn from(e: StoreError) -> Self {
        UiError::Internal(e.to_string())
    }
}

impl From<askama::Error> for UiError {
    fn from(e: askama::Error) -> Self {
        UiError::Internal(format!("template: {e}"))
    }
}

impl IntoResponse for UiError {
    fn into_response(self) -> Response {
        match self {
            UiError::NotFound(what) => error_page(StatusCode::NOT_FOUND, what),
            UiError::Invalid(why) => error_page(StatusCode::UNPROCESSABLE_ENTITY, &why),
            UiError::BadRequest(why) => error_page(StatusCode::BAD_REQUEST, why),
            UiError::Conflict(why) => error_page(StatusCode::CONFLICT, &why),
            UiError::Internal(e) => {
                eprintln!("axl: ui error: {e}");
                error_page(StatusCode::INTERNAL_SERVER_ERROR, "Something went wrong.")
            }
        }
    }
}

pub(super) type UiResult<T> = Result<T, UiError>;

#[derive(Template)]
#[template(path = "error.html")]
struct ErrorPage<'a> {
    shell: Shell,
    message: &'a str,
}

/// A minimal page for errors (`message` is escaped like everything else).
pub fn error_page(status: StatusCode, message: &str) -> Response {
    match (ErrorPage {
        shell: Shell::bare(),
        message,
    })
    .render()
    {
        Ok(html) => (status, Html(html)).into_response(),
        Err(_) => status.into_response(),
    }
}

pub(super) fn html(t: &impl Template) -> UiResult<Response> {
    Ok(Html(t.render()?).into_response())
}

// ---------------------------------------------------------------- login

#[derive(Template)]
#[template(path = "login.html")]
struct LoginPage<'a> {
    shell: Shell,
    error: Option<&'a str>,
    /// Where to return after signing in (only ever `/ui/connect`).
    next: Option<&'static str>,
}

pub fn login_page(status: StatusCode, error: Option<&str>, next: Option<&'static str>) -> Response {
    let page = LoginPage {
        next,
        shell: Shell::bare(),
        error,
    };
    match page.render() {
        Ok(html) => (status, Html(html)).into_response(),
        Err(e) => UiError::from(e).into_response(),
    }
}

// ---------------------------------------------------------------- labels

/// A project as the UI shows it: display name, with the key on hover.
pub struct ProjectLabel {
    pub name: String,
    pub key: String,
    /// The project's line colour, `1..=LINES` (`0`: unknown project).
    pub line: u8,
}

/// How many distinct project line colours the stylesheet defines.
pub const LINES: usize = 6;

/// Each project's line colour: projects in key order take the colours in turn, so a
/// project keeps its colour across renders until projects are added before it.
pub(super) fn line_colours<'p>(
    projects: impl IntoIterator<Item = &'p Project>,
) -> HashMap<ProjectId, u8> {
    let mut keyed: Vec<&Project> = projects.into_iter().collect();
    keyed.sort_by(|a, b| a.key.cmp(&b.key));
    keyed
        .into_iter()
        .enumerate()
        .map(|(i, p)| (p.id, (i % LINES) as u8 + 1))
        .collect()
}

/// Caches project and agent lookups for one render.
pub(super) struct Labels<'a> {
    pub(super) store: &'a dyn Store,
    pub(super) projects: HashMap<ProjectId, Project>,
    lines: HashMap<ProjectId, u8>,
    agents: HashMap<AgentId, Option<Agent>>,
    /// Task titles, fetched once per render.
    task_titles: HashMap<TaskId, Option<String>>,
    /// Sessions' last heartbeats (`None`: no such session), fetched once per render: many
    /// cards share an owner session.
    heartbeats: HashMap<SessionId, Option<OffsetDateTime>>,
    /// `tasks_in`'s reads.
    by_status: HashMap<TaskStatus, Vec<Task>>,
    /// Each prefetched task's children (`prefetch_children`).
    children: HashMap<TaskId, Vec<Task>>,
    /// `task_prs`'s reads: each task's PRs in stack order (empty: none).
    prs: HashMap<TaskId, Vec<crate::domain::TaskPr>>,
    /// Claimed-card spec waits, prefetched for each card group.
    spec_waits: HashMap<TaskId, Option<String>>,
    /// Set by `only`: `tasks_in` reads just these tasks, one at a time (building one Needs
    /// you card, not the whole list).
    only: Option<Vec<TaskId>>,
    /// The `only` tasks, read once.
    only_read: Option<Vec<Task>>,
    /// Every project's live reservations, read once per render: the board's overlap chips
    /// and Needs you's PR overlap cards share them.
    live: Option<Vec<crate::store::LiveReservation>>,
}

impl<'a> Labels<'a> {
    pub(super) async fn load(store: &'a dyn Store) -> StoreResult<Self> {
        let projects: HashMap<ProjectId, Project> = store
            .list_projects()
            .await?
            .into_iter()
            .map(|p| (p.id, p))
            .collect();
        Ok(Self {
            store,
            lines: line_colours(projects.values()),
            projects,
            agents: HashMap::new(),
            task_titles: HashMap::new(),
            heartbeats: HashMap::new(),
            by_status: HashMap::new(),
            prs: HashMap::new(),
            spec_waits: HashMap::new(),
            children: HashMap::new(),
            only: None,
            only_read: None,
            live: None,
        })
    }

    /// Starts this render with `live` (another render's read of the same moment), if any.
    pub(super) fn with_live(mut self, live: Option<Vec<crate::store::LiveReservation>>) -> Self {
        self.live = live;
        self
    }

    /// Hands this render's live reservations read (if it made one) to another render.
    pub(super) fn take_live(&mut self) -> Option<Vec<crate::store::LiveReservation>> {
        self.live.take()
    }

    /// Every project's live reservations, read once per render.
    pub(super) async fn live_reservations(
        &mut self,
        now: OffsetDateTime,
    ) -> StoreResult<&[crate::store::LiveReservation]> {
        if self.live.is_none() {
            self.live = Some(self.store.live_reservations(None, now).await?);
        }
        Ok(self.live.as_deref().unwrap_or_default())
    }

    /// Narrows `tasks_in` to `ids` (each read by id): what checking one Needs you card
    /// needs, instead of every task of a status.
    pub(super) fn only(mut self, ids: Vec<TaskId>) -> Self {
        self.only = Some(ids);
        self
    }

    /// Whether a task belongs in this render: always, unless narrowed by `only`.
    pub(super) fn wants(&self, id: TaskId) -> bool {
        self.only.as_ref().is_none_or(|ids| ids.contains(&id))
    }

    /// Reads the titles of `ids` not read yet, together (`task_title` then answers from
    /// the cache).
    pub(super) async fn prefetch_titles(&mut self, ids: &[TaskId]) -> StoreResult<()> {
        let mut missing: Vec<TaskId> = ids
            .iter()
            .filter(|id| !self.task_titles.contains_key(id))
            .copied()
            .collect();
        missing.sort();
        missing.dedup();
        if missing.is_empty() {
            return Ok(());
        }
        let found: HashMap<TaskId, String> = self
            .store
            .task_titles(&missing)
            .await?
            .into_iter()
            .collect();
        for id in missing {
            self.task_titles.insert(id, found.get(&id).cloned());
        }
        Ok(())
    }

    /// The tasks in `status` (every project), read once per render: Needs you and the top
    /// bar read each status from several places.
    pub(super) async fn tasks_in(&mut self, status: TaskStatus) -> StoreResult<Vec<Task>> {
        if let Some(tasks) = self.by_status.get(&status) {
            return Ok(tasks.clone());
        }
        let tasks = match self.only.clone() {
            Some(ids) => {
                if self.only_read.is_none() {
                    let mut read = Vec::new();
                    for id in ids {
                        read.extend(self.store.get_task(id).await?);
                    }
                    self.only_read = Some(read);
                }
                self.only_read
                    .iter()
                    .flatten()
                    .filter(|t| t.status == status)
                    .cloned()
                    .collect()
            }
            None => {
                self.store
                    .list_tasks(&TaskFilter {
                        status: Some(status),
                        ..TaskFilter::default()
                    })
                    .await?
            }
        };
        self.by_status.insert(status, tasks.clone());
        Ok(tasks)
    }

    /// `Store::task_prs` of `ids`, each task's PRs read once per render: the tasks not read
    /// yet are read together.
    pub(super) async fn task_prs(
        &mut self,
        ids: &[TaskId],
    ) -> StoreResult<Vec<crate::domain::TaskPr>> {
        let mut wanted: Vec<TaskId> = Vec::with_capacity(ids.len());
        for id in ids {
            if !wanted.contains(id) {
                wanted.push(*id);
            }
        }
        let missing: Vec<TaskId> = wanted
            .iter()
            .filter(|id| !self.prs.contains_key(id))
            .copied()
            .collect();
        if !missing.is_empty() {
            let rows = self.store.task_prs(&missing).await?;
            for id in &missing {
                self.prs.insert(*id, Vec::new());
            }
            for p in rows {
                self.prs.entry(p.task_id).or_default().push(p);
            }
        }
        Ok(wanted
            .iter()
            .flat_map(|id| self.prs.get(id).cloned().unwrap_or_default())
            .collect())
    }

    /// Reads the claimed tasks' PRs, then the children of every task in `tasks` not read yet,
    /// and of their parents (a follow-up beside a card's task, `cached_children`), and their
    /// holders' heartbeats, in one read each for the cards about to be built.
    pub(super) async fn prefetch_children(&mut self, tasks: &[Task]) -> StoreResult<()> {
        self.prefetch_children_with_settings(tasks, None).await
    }

    async fn prefetch_children_with_settings(
        &mut self,
        tasks: &[Task],
        settings: Option<&crate::service::settings::AllEffective>,
    ) -> StoreResult<()> {
        self.prefetch_spec_waits(tasks, settings).await?;
        let missing: Vec<TaskId> = tasks
            .iter()
            .flat_map(|t| std::iter::once(t.id).chain(t.parent_id))
            .filter(|id| !self.children.contains_key(id))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        let rows = self.store.children_of(&missing).await?;
        for id in &missing {
            self.children.insert(*id, Vec::new());
        }
        for t in rows {
            if let Some(parent) = t.parent_id {
                self.children.entry(parent).or_default().push(t);
            }
        }
        // The holders' heartbeats (`heartbeat`), for the same cards.
        let sessions: Vec<SessionId> = tasks
            .iter()
            .filter_map(|t| t.owner_session_id)
            .filter(|s| !self.heartbeats.contains_key(s))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        if !sessions.is_empty() {
            let found = self.store.get_sessions(&sessions).await?;
            for s in &sessions {
                self.heartbeats.insert(*s, None);
            }
            for s in found {
                self.heartbeats.insert(s.id, Some(s.last_heartbeat_at));
            }
        }
        Ok(())
    }

    /// Spec waits need the open PR head, approval history and check history. Fetch those in
    /// batches for the claimed cards before `card` renders each one.
    async fn prefetch_spec_waits(
        &mut self,
        tasks: &[Task],
        settings: Option<&crate::service::settings::AllEffective>,
    ) -> StoreResult<()> {
        let missing: Vec<Task> = tasks
            .iter()
            .filter(|task| {
                task.status == TaskStatus::Claimed && !self.spec_waits.contains_key(&task.id)
            })
            .cloned()
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        let loaded_settings;
        let settings = if let Some(settings) = settings {
            settings
        } else {
            loaded_settings = crate::service::settings::all_effective(self.store).await?;
            &loaded_settings
        };
        let ids: Vec<TaskId> = missing.iter().map(|task| task.id).collect();
        let prs = self.task_prs(&ids).await?;
        let waits = super::checks::specs_waits(self.store, &missing, &prs, settings).await?;
        self.spec_waits.extend(waits);
        Ok(())
    }

    /// `task`'s children when already read (`prefetch_children`), else none: a card's
    /// siblings, which must not cost a read per card.
    pub(super) fn cached_children(&self, task: TaskId) -> &[Task] {
        self.children.get(&task).map_or(&[], Vec::as_slice)
    }

    /// `task`'s children, oldest first: prefetched, else read now.
    pub(super) async fn children(&mut self, task: TaskId) -> StoreResult<Vec<Task>> {
        if let Some(c) = self.children.get(&task) {
            return Ok(c.clone());
        }
        self.store
            .list_tasks(&TaskFilter {
                parent: Some(task),
                ..TaskFilter::default()
            })
            .await
    }

    /// Session `id`'s last heartbeat, read once per render.
    pub(super) async fn heartbeat(&mut self, id: SessionId) -> StoreResult<Option<OffsetDateTime>> {
        if let Some(at) = self.heartbeats.get(&id) {
            return Ok(*at);
        }
        let at = self
            .store
            .get_session(id)
            .await?
            .map(|s| s.last_heartbeat_at);
        self.heartbeats.insert(id, at);
        Ok(at)
    }

    /// A task's title (`None` for an unknown task), read once per render.
    pub(super) async fn task_title(&mut self, id: TaskId) -> StoreResult<Option<String>> {
        if !self.task_titles.contains_key(&id) {
            let title = self.store.get_task(id).await?.map(|t| t.title);
            self.task_titles.insert(id, title);
        }
        Ok(self.task_titles[&id].clone())
    }

    pub(super) fn project(&self, id: ProjectId) -> ProjectLabel {
        match self.projects.get(&id) {
            Some(p) => ProjectLabel {
                name: p.display_name.clone(),
                key: p.key.clone(),
                line: self.lines.get(&id).copied().unwrap_or(0),
            },
            None => ProjectLabel {
                name: "unknown project".into(),
                key: id.to_string(),
                line: 0,
            },
        }
    }

    /// Remembers an agent already read (with its session), so its label needs no read.
    pub(super) fn know_agent(&mut self, agent: &Agent) {
        self.agents.insert(agent.id, Some(agent.clone()));
    }

    async fn agent(&mut self, id: AgentId) -> StoreResult<Option<&Agent>> {
        if !self.agents.contains_key(&id) {
            let agent = self.store.get_agent(id).await?;
            self.agents.insert(id, agent);
        }
        Ok(self.agents[&id].as_ref())
    }

    /// An agent's `(harness, host)`, empty when it is gone.
    pub(super) async fn agent_parts(&mut self, id: AgentId) -> StoreResult<(String, String)> {
        Ok(self
            .agent(id)
            .await?
            .map(|a| (a.harness.clone(), a.host.clone()))
            .unwrap_or_default())
    }

    /// Every live agent read in one call into the cache, so a render that labels many
    /// agents (Needs you's cards) does not read them one by one. A merged agent's id is not
    /// among them and is still read on its own (to its survivor).
    pub(super) async fn prefetch_agents(&mut self) -> StoreResult<()> {
        for a in self.store.list_agents(u32::MAX).await? {
            self.agents.entry(a.id).or_insert(Some(a));
        }
        Ok(())
    }

    /// `harness@host`, like `claude-code@mac`.
    pub(super) async fn agent_label(&mut self, id: AgentId) -> StoreResult<String> {
        Ok(match self.agent(id).await? {
            Some(a) => format!("{}@{}", a.harness, a.host),
            None => "unknown agent".into(),
        })
    }

    /// An agent's label, or `you` for the human.
    pub(super) async fn actor_label(&mut self, actor: Actor) -> StoreResult<String> {
        match actor {
            Actor::Agent(a, _) => self.agent_label(a).await,
            Actor::Human => Ok("you".into()),
        }
    }

    /// Sessionless `axl check` events are stored without a session actor. Keep their
    /// machine provenance visible instead of making the human appear to have run them.
    pub(super) async fn task_event_actor_label(
        &mut self,
        event: &TaskEvent,
    ) -> StoreResult<String> {
        if event.kind == TaskEventKind::Checked
            && let Some(payload) = event.payload.as_ref()
            && let (Some(host), Some(token_label)) = (
                payload.get("host").and_then(serde_json::Value::as_str),
                payload
                    .get("token_label")
                    .and_then(serde_json::Value::as_str),
            )
        {
            return Ok(format!("axl check on {host} ({token_label})"));
        }
        self.actor_label(event.actor).await
    }

    /// Who a message is addressed to, for people.
    pub(super) async fn address_label(&mut self, to: Address) -> StoreResult<String> {
        Ok(match to {
            Address::Project(p) => format!("everyone in {}", self.project(p).name),
            Address::Agent(a) => self.agent_label(a).await?,
            Address::Session(s) => match self.store.get_session(s).await? {
                Some(session) => format!(
                    "{} (one session)",
                    self.agent_label(session.agent_id).await?
                ),
                None => "unknown session".into(),
            },
            Address::Task(t) => match self.task_title(t).await? {
                Some(title) => format!("thread: {title}"),
                None => "unknown task".into(),
            },
            Address::Human => "you".into(),
        })
    }
}

// ---------------------------------------------------------------- cards

pub struct CardView {
    pub id: String,
    pub title: String,
    pub source_link: Option<String>,
    /// The name of the standing job the task came through ("Standing job: <name>").
    pub standing_job: Option<String>,
    pub status: &'static str,
    /// The signal aspect and the word beside it (a planning task's plan state shows here).
    pub aspect: &'static str,
    pub label: &'static str,
    pub project: ProjectLabel,
    /// The agent holding the task (or that finished it).
    pub owner: Option<String>,
    /// Whether the holder's session is live, for a task still held (`None` otherwise).
    pub owner_live: Option<bool>,
    /// The parent `(id, title)` of a subtask shown as its own card.
    pub parent: Option<(String, String)>,
    /// The running lease of a claimed task.
    pub lease: Option<LeaseView>,
    pub expected_prs: Option<i64>,
    pub progress: Option<ProgressView>,
    /// A blocked task's reason: its first line, cut short (agent-written text).
    pub blocked_line: Option<String>,
    /// A blocked task waits on the human.
    pub blocked_on_you: bool,
    /// The first approved spec holding auto-complete at the current PR head.
    pub specs_wait: Option<String>,
    /// The viewer chose compact cards: one line of state, title, holder, lease and the
    /// attention chips.
    pub compact: bool,
    /// The task's thread holds unarchived urgent mail for the human (set by the board).
    pub urgent: bool,
    /// Sent from the backlog to be planned only (`Task::plan_only`).
    pub plan_only: bool,
    /// Whether a compact card names its project (not when the board shows one project).
    pub show_project: bool,
    /// `axl-` and the last eight hex digits of the id.
    pub short_id: String,
    /// The linked PR, when it has a number (a link-only PR has none to show).
    pub pr: Option<PrChip>,
    /// The stage word of a delivering task, shown beside its aspect.
    pub stage: Option<&'static str>,
    /// The stage a delivering task has not reached yet, for "waiting for Released".
    pub waiting_for: Option<&'static str>,
    /// What a delivering task waits on, as the Shipping column's tag ("needs your merge").
    /// Shown only inside the Shipping column.
    pub ship: Option<ShipTag>,
    /// `requested` (a work request awaiting the human) or `queued` (approved, waiting for a
    /// free session); shown as a word beside its glyph.
    pub badge: Option<&'static str>,
    /// `v1.4.2`, `deployed production 20m ago` and `deployed staging` (generic signals).
    pub ship_chips: super::signals::ShipChips,
    /// The task's furthest delivery stage and its project, for the PR chip.
    pub delivery_stage: Option<DeliveryStage>,
    pub project_id: ProjectId,
    /// How many other live tasks in the project reserve paths overlapping this task's
    /// declared ones (advisory file reservations); shown as the "overlaps N" chip.
    pub overlaps: usize,
    /// The live tasks whose branches change the same code as this one's (their open PR
    /// "#390", else their short id): the "overlaps #390 (same code)" chip.
    pub same_code: Vec<String>,
    /// Autonomy's resume nudges of the idle holder: `(nudge, of)`, the "nudge 2 of 3" chip.
    pub nudge: Option<(u32, u32)>,
    /// A live fleet run of the task, in words: "Running on macmini (claude-code)" or
    /// "Queued for the fleet".
    pub fleet: Option<String>,
    /// An open follow-up subtask on its PR: "fixing: codex@mini" when another agent holds
    /// one, else "follow-up open" while one is unclaimed (`service::delivery::followup`).
    pub followup: Option<String>,
    /// The task's priority value (`low`, `normal`, `high`, `urgent`).
    pub priority: &'static str,
    /// The priority chip's words (`urgent priority`); `None` for normal, which shows nothing.
    pub priority_label: Option<&'static str>,
    /// An open task's unsatisfied `blocked-by` blockers, `(short id, title)` oldest first:
    /// the "Blocked by axl-… +N" chip, and the board's Blocked lane. Empty otherwise.
    pub blocked_by: Vec<(String, String)>,
    /// A submitted plan's automatic approval: countdown and Stop, or why it stays manual.
    pub plan_auto: Option<super::plan_auto::AutoChip>,
    /// The Stop form's token: a placeholder every render path replaces with the viewer's.
    pub csrf: &'static str,
}

/// What a delivering card in the Shipping column waits on, by the furthest stage its task has
/// reached. `order` is the column's order after the cards that need the human.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShipTag {
    /// In PR, and every open PR of its stack is ready: CI passing, merge state clean, no
    /// change request, not queued (`service::delivery::readiness`). With the risk tier
    /// auto-merge decided for its current PR, when one is known (`with_merge_risk`).
    ReadyToMerge(Option<MergeRisk>),
    /// In PR (or not yet there): waiting for the owner's merge, with what still stands in
    /// the way when GitHub has read the stack (`None`: nothing to judge by).
    NeedsMerge(Option<MergeReason>),
    /// The latest queue removal still stands at an open PR's current head.
    RemovedFromQueue(MergeReason),
    /// Still claimed, with an open linked PR: the agent is working through its review.
    AgentWorking,
    WaitingRelease,
    WaitingDeploy,
    Deployed,
    /// Its project has no delivery stage column (stages off).
    Shipping,
    /// It can never leave its stage on its own (`service::delivery::stuck`): needs you.
    Stuck(StuckWhy),
}

/// Why a delivering task is stuck.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StuckWhy {
    /// Every linked PR closed without merging.
    PrsClosed,
    /// At Merged, in a project with a "No releases" card.
    NoReleases,
}

impl ShipTag {
    /// The tag of a delivering task whose project enables `enabled`, before its PRs are read
    /// (`with_readiness`).
    pub fn of(enabled: &[DeliveryStage], furthest: Option<DeliveryStage>) -> Self {
        if stage_column(enabled, furthest).is_none() {
            return Self::Shipping;
        }
        match furthest {
            None | Some(DeliveryStage::InPr) => Self::NeedsMerge(None),
            Some(DeliveryStage::Merged) => Self::WaitingRelease,
            Some(DeliveryStage::Released) => Self::WaitingDeploy,
            Some(DeliveryStage::Deployed) => Self::Deployed,
        }
    }

    /// A merge tag judged by the task's PR stack (`stack`, its `task_prs` rows) when its
    /// project reads GitHub (`github`); any other tag as it is. Only a `delivering` task is
    /// judged (`status`): it got there through the engine's clean check, review threads
    /// included, and the Reopen rule sends it back to claimed on new unresolved threads (see
    /// `service::delivery::readiness`). A claimed task with an open PR is never Ready.
    pub fn with_readiness(self, stack: &[TaskPr], github: bool, status: TaskStatus) -> Self {
        self.with_snapshot_blockers(stack, &HashMap::new(), github, status)
    }

    /// A merge tag judged by GitHub's rows and the blockers only the PRs' snapshots show
    /// (`readiness::snapshot_blockers`: queue removals still at their current head,
    /// unresolved review threads).
    pub fn with_snapshot_blockers(
        self,
        stack: &[TaskPr],
        removals: &HashMap<String, crate::service::delivery::readiness::Blocker>,
        github: bool,
        status: TaskStatus,
    ) -> Self {
        if !matches!(self, Self::NeedsMerge(_)) || !github || status != TaskStatus::Delivering {
            return self;
        }
        match crate::service::delivery::readiness::merge_readiness_with_blockers(stack, removals) {
            Readiness::Ready => Self::ReadyToMerge(None),
            Readiness::NotReady(r) if matches!(r.blocker, Blocker::RemovedFromQueue(_)) => {
                Self::RemovedFromQueue(r)
            }
            Readiness::NotReady(r) => Self::NeedsMerge(Some(r)),
            Readiness::Unknown => Self::NeedsMerge(None),
        }
    }

    /// A Ready tag with the risk tier auto-merge decided for the stack's current PR
    /// (`store::current_pr`), from `risks` (by PR URL, `auto_merge::merge_risks`); any other
    /// tag, or a PR with no known tier, as it is.
    pub fn with_merge_risk(self, stack: &[TaskPr], risks: &HashMap<String, MergeRisk>) -> Self {
        match self {
            Self::ReadyToMerge(None) => Self::ReadyToMerge(
                crate::store::current_pr(stack).and_then(|p| risks.get(&p.url).copied()),
            ),
            other => other,
        }
    }

    /// A merge tag of a stack whose every PR closed unmerged, or a waiting-for-release tag
    /// in a project that records no releases (`no_releases`), as `Stuck`; any other as it is.
    pub fn with_stuck(self, stack: &[TaskPr], no_releases: bool) -> Self {
        match self {
            Self::ReadyToMerge(_) | Self::NeedsMerge(_) | Self::RemovedFromQueue(_)
                if crate::service::delivery::stuck::closed_since(stack).is_some() =>
            {
                Self::Stuck(StuckWhy::PrsClosed)
            }
            Self::WaitingRelease if no_releases => Self::Stuck(StuckWhy::NoReleases),
            other => other,
        }
    }

    /// Whether the card waits on the human (its merge, or a stuck delivery).
    pub fn needs_you(&self) -> bool {
        matches!(
            self,
            Self::ReadyToMerge(_)
                | Self::NeedsMerge(_)
                | Self::RemovedFromQueue(_)
                | Self::Stuck(_)
        )
    }

    /// The column's order: stuck first, then ready, a merge with a reason, a plain merge,
    /// then by stage.
    pub fn order(&self) -> u8 {
        match self {
            Self::Stuck(_) => 0,
            Self::ReadyToMerge(_) => 1,
            Self::NeedsMerge(Some(_)) => 2,
            Self::RemovedFromQueue(_) => 2,
            Self::NeedsMerge(None) => 3,
            Self::AgentWorking => 4,
            Self::WaitingRelease => 5,
            Self::WaitingDeploy => 6,
            Self::Deployed => 7,
            Self::Shipping => 8,
        }
    }

    pub fn text(&self) -> String {
        match self {
            Self::ReadyToMerge(None) => "Ready to merge".into(),
            Self::ReadyToMerge(Some(risk)) => format!("Ready to merge · {}", risk.word()),
            Self::NeedsMerge(None) => "needs your merge".into(),
            Self::NeedsMerge(Some(r)) => format!("needs your merge · {}", r.text()),
            Self::RemovedFromQueue(r) => {
                let text = r.blocker.text();
                let suffix = text
                    .strip_prefix("removed from queue")
                    .unwrap_or_default()
                    .trim_start_matches([':', ' ', '·']);
                if suffix.is_empty() && r.other_pr.is_none() {
                    "Removed from queue".into()
                } else if let Some(pr) = r.other_pr {
                    if suffix.is_empty() {
                        format!("Removed from queue · PR #{pr}")
                    } else {
                        format!("Removed from queue · PR #{pr}: {suffix}")
                    }
                } else {
                    format!("Removed from queue · {suffix}")
                }
            }
            Self::AgentWorking => "PR open · agent working".into(),
            Self::WaitingRelease => "merged · waiting for release".into(),
            Self::WaitingDeploy => "released · waiting for deploy".into(),
            Self::Deployed => "deployed".into(),
            Self::Shipping => "shipping".into(),
            Self::Stuck(StuckWhy::PrsClosed) => "stuck · PRs closed".into(),
            Self::Stuck(StuckWhy::NoReleases) => "stuck · no releases".into(),
        }
    }

    /// The chip's `data-chip` suffix (`ship-merge`, …).
    pub fn key(&self) -> &'static str {
        match self {
            Self::ReadyToMerge(_) => "ready",
            Self::NeedsMerge(_) => "merge",
            Self::RemovedFromQueue(_) => "removed",
            Self::AgentWorking => "working",
            Self::WaitingRelease => "release",
            Self::WaitingDeploy => "deploy",
            Self::Deployed => "deployed",
            Self::Shipping => "shipping",
            Self::Stuck(_) => "stuck",
        }
    }

    /// The tag's tooltip.
    pub fn tip(&self) -> String {
        match self {
            Self::ReadyToMerge(risk) => {
                let ready = "Ready to merge: every open pull request of its stack has CI \
                             passing, merges cleanly, has no change request and is not in the \
                             merge queue";
                match risk {
                    None => ready.into(),
                    Some(MergeRisk::High) => format!(
                        "{ready}. High risk: auto-merge leaves this merge to you (the task \
                         page names the high-risk paths)"
                    ),
                    Some(MergeRisk::Low) => format!(
                        "{ready}. Low risk: it cleared every auto-merge gate, so auto-merge \
                         takes it"
                    ),
                    Some(MergeRisk::Approved) => {
                        format!("{ready}. High risk; the owner has approved the current changes")
                    }
                    Some(MergeRisk::ApprovalNeededAgain) => format!(
                        "{ready}. High risk; the owner needs to approve the current changes"
                    ),
                }
            }
            Self::NeedsMerge(None) => "In PR: waiting for you to merge the pull request".into(),
            Self::NeedsMerge(Some(_)) => {
                "In PR: waiting for you to merge the pull request, once what the tag names is \
                 resolved"
                    .into()
            }
            Self::RemovedFromQueue(r) => match &r.blocker {
                Blocker::RemovedFromQueue(removed) => {
                    let removed_pr = r
                        .other_pr
                        .map(|pr| format!("PR #{pr} was removed from the merge queue"))
                        .unwrap_or_else(|| "Removed from the merge queue".into());
                    let mut details = vec![format!("{removed_pr} at {}", removed.at)];
                    if let Some(reason) = &removed.reason {
                        details.push(format!("GitHub reason: {reason}"));
                    }
                    if !removed.failed_jobs.is_empty() {
                        details.push(format!("Failed jobs: {}", removed.failed_jobs.join(", ")));
                    }
                    if let Some(test) = &removed.failed_test {
                        details.push(format!("First failed test/panic: {test}"));
                    }
                    if let Some(lower) = removed.failed_lower_pr {
                        details.push(format!("Lower PR #{lower} failed its merge-group checks"));
                    }
                    details.join(". ")
                }
                _ => unreachable!(),
            },
            Self::AgentWorking => {
                "Its pull request is open and the agent still holds the task (review rounds)".into()
            }
            Self::WaitingRelease => "Merged: waiting for a release".into(),
            Self::WaitingDeploy => "Released: waiting for a deploy".into(),
            Self::Deployed => "Deployed: waiting for the rest of its delivery".into(),
            Self::Shipping => "In delivery; its project has no delivery stages".into(),
            Self::Stuck(StuckWhy::PrsClosed) => {
                "Stuck: every pull request of the task was closed without merging, so it \
                 cannot leave In PR on its own. Needs you offers Complete anyway, Back to open \
                 and Cancel"
                    .into()
            }
            Self::Stuck(StuckWhy::NoReleases) => {
                "Stuck: Released is on, but its project records no releases. Needs you offers \
                 Turn off Released"
                    .into()
            }
        }
    }
}

/// Characters of a blocked task's reason in a compact card's tooltip.
const BLOCKED_TIP: usize = 40;

impl CardView {
    /// A compact card's blocked tooltip: "Blocked: " and the reason's first
    /// `BLOCKED_TIP` characters.
    pub fn blocked_tip(&self) -> String {
        let reason = self.blocked_line.as_deref().unwrap_or("");
        let cut = match reason.char_indices().nth(BLOCKED_TIP) {
            Some((cut, _)) => format!("{}…", reason[..cut].trim_end().trim_end_matches('…')),
            None => reason.to_string(),
        };
        let who = if self.blocked_on_you {
            "Blocked on you"
        } else {
            "Blocked"
        };
        if cut.is_empty() {
            who.to_string()
        } else {
            format!("{who}: {cut}")
        }
    }

    /// The queued or requested badge's tip: what the badge waits for.
    pub fn badge_tip(&self) -> &'static str {
        match self.badge {
            Some("queued") => "Approved; waiting for a free session to take it",
            Some(_) => "A request from another agent; waiting for you to approve it",
            None => "",
        }
    }

    /// A compact card's state tip: the blocked tip, unless the "blocked on you" chip beside it
    /// carries it already; blank otherwise.
    pub fn state_tip(&self) -> String {
        if self.status == "blocked" && !self.blocked_on_you {
            self.blocked_tip()
        } else {
            String::new()
        }
    }

    /// The "Blocked by" chip's words: the oldest blocker's short id, and "+N" for the rest.
    pub fn blocked_by_text(&self) -> String {
        match self.blocked_by.split_first() {
            None => String::new(),
            Some(((id, _), [])) => format!("Blocked by {id}"),
            Some(((id, _), rest)) => format!("Blocked by {id} +{}", rest.len()),
        }
    }

    /// The "Blocked by" chip's tooltip: every blocker with its title, and what frees it.
    pub fn blocked_by_tip(&self) -> String {
        let list: Vec<String> = self
            .blocked_by
            .iter()
            .map(|(id, title)| format!("{id} ({title})"))
            .collect();
        format!(
            "Blocked by {}. Nobody can claim it until each is done, cancelled or at the stage \
             its link waits for.",
            list.join(", ")
        )
    }

    /// Subtasks in review, for a compact parent's chip.
    pub fn sub_review(&self) -> usize {
        self.progress.as_ref().map_or(0, |p| {
            p.stations.iter().filter(|s| s.status == "review").count()
        })
    }

    /// The autonomy nudge chip's words ("nudge 2 of 3") and its tooltip.
    pub fn nudge_text(&self) -> String {
        self.nudge
            .map(|(n, of)| format!("nudge {n} of {of}"))
            .unwrap_or_default()
    }
    pub fn nudge_tip(&self) -> String {
        self.nudge.map_or_else(String::new, |(n, of)| {
            format!(
                "Autonomy nudged the idle agent holding this task {n} time{}; after {of} \
                 without progress it hands the task to you",
                if n == 1 { "" } else { "s" }
            )
        })
    }

    /// The overlap chip's words and its tooltip.
    /// The follow-up chip's tooltip.
    pub fn followup_tip(&self) -> &'static str {
        if self
            .followup
            .as_deref()
            .is_some_and(|f| f.starts_with("fixing"))
        {
            "Another agent is fixing this task's PR in a follow-up subtask"
        } else {
            "A follow-up subtask for this task's PR waits for an agent to claim it"
        }
    }

    pub fn overlaps_text(&self) -> String {
        format!("overlaps {}", self.overlaps)
    }
    pub fn overlaps_tip(&self) -> String {
        format!(
            "Its reserved paths (declared, or changed in its open PR) overlap {} other live \
             task{} in this project: open the task to see which files",
            self.overlaps,
            if self.overlaps == 1 { "" } else { "s" }
        )
    }

    /// "overlaps #390 (same code)", or "overlaps #390 +2 (same code)" for more partners.
    pub fn same_code_text(&self) -> String {
        let more = self.same_code.len().saturating_sub(1);
        let first = self.same_code.first().map_or("", String::as_str);
        if more == 0 {
            format!("overlaps {first} (same code)")
        } else {
            format!("overlaps {first} +{more} (same code)")
        }
    }
    pub fn same_code_tip(&self) -> String {
        format!(
            "Its branch changes the same code (the same function or nearby lines) as {}: \
             Axle posted the recommended order in both task threads; open the task to see \
             where",
            self.same_code.join(", ")
        )
    }

    /// A compact parent's "2 review" chip.
    pub fn sub_review_text(&self) -> String {
        format!("{} review", self.sub_review())
    }

    /// A compact parent's subtask chip tooltip ("2 subtasks blocked").
    pub fn sub_tip(&self, status: &str) -> String {
        let (n, what) = match status {
            "blocked" => (
                self.progress.as_ref().map_or(0, |p| p.blocked as usize),
                "blocked",
            ),
            _ => (self.sub_review(), "in review"),
        };
        format!("{n} subtask{} {what}", if n == 1 { "" } else { "s" })
    }

    /// A compact card's lease state: `ok`, `low` (under a fifth left) or `expired`.
    pub fn lease_state(&self) -> &'static str {
        match &self.lease {
            Some(l) if l.left <= 0 => "expired",
            Some(l) if l.left * 5 < l.ttl => "low",
            _ => "ok",
        }
    }
}

/// Characters of a blocked task's reason shown on its card.
const BLOCKED_LINE: usize = 90;

/// The first non-blank line of `reason`, cut to `BLOCKED_LINE` characters.
pub(super) fn first_line(reason: &str) -> Option<String> {
    let line = reason.lines().map(str::trim).find(|l| !l.is_empty())?;
    Some(match line.char_indices().nth(BLOCKED_LINE) {
        Some((cut, _)) => format!("{}…", line[..cut].trim_end()),
        None => line.to_string(),
    })
}

/// A card's PR chip: `PR #123`, linking to the pull request.
pub struct PrChip {
    pub number: i64,
    pub url: String,
    /// CI while the task is in PR or earlier, once GitHub has been read.
    pub ci: Option<super::delivery::CiChip>,
    /// "merged 2h ago" and the merge commit's link.
    pub merged: Option<(String, Option<String>)>,
    /// "PR closed unmerged" or "merged into release/1.4".
    pub stalled: Option<String>,
    /// Another PR of the task's stack that is stuck (`stack_stall`), when the current one
    /// is not.
    pub stack_stalled: Option<StackStall>,
    /// "follows #12": merged into a stack parent's branch, waiting for that parent.
    pub follows: Option<String>,
    /// What stalls the project's GitHub source ("GitHub token rejected").
    pub source: Option<String>,
    /// "Queued #2" while the open PR is in its merge queue, and its state in words.
    pub queued: Option<(String, String)>,
}

/// A stuck PR of a task's stack other than the one its card shows: its number, link, and
/// "PR #30: stack closed at #20".
pub struct StackStall {
    pub number: i64,
    pub url: String,
    pub text: String,
}

/// A running lease: seconds left out of its full length, and the same in words.
/// The page counts `left` down between renders.
pub struct LeaseView {
    pub left: i64,
    pub ttl: i64,
    pub text: String,
}

/// "expired", "42s left", "12m left", "1h 5m left" (shown after the word "lease").
pub(super) fn lease_left_text(left: i64) -> String {
    match left {
        s if s <= 0 => "expired".into(),
        s if s < 60 => format!("{s}s left"),
        s if s < 3600 => format!("{}m left", s / 60),
        s => format!("{}h {}m left", s / 3600, s % 3600 / 60),
    }
}

/// A task's state as a signal aspect and its word: the status, except that a planning task
/// whose plan waits on the human reads "plan awaiting you".
pub fn state_mark(task: &Task) -> (&'static str, &'static str) {
    match (task.status, task.plan_state) {
        (TaskStatus::Planning, PlanState::Submitted) => ("plan-submitted", "plan awaiting you"),
        (TaskStatus::Planning, PlanState::ChangesRequested) => ("planning", "plan in revision"),
        (TaskStatus::Delivering, _) => ("delivering", "delivering"),
        (status, _) => (status.as_str(), status.as_str()),
    }
}

/// The lease of a `claimed` or `planning` task (`None` for any other status, or without an
/// expiry, like a plan awaiting approval).
pub(super) fn lease_view(
    now: OffsetDateTime,
    default_ttl: Duration,
    task: &Task,
) -> Option<LeaseView> {
    if !matches!(task.status, TaskStatus::Claimed | TaskStatus::Planning) {
        return None;
    }
    let until = task.lease_expires_at?;
    let ttl = task.lease_ttl.unwrap_or(default_ttl).whole_seconds().max(1);
    let left = (until - now).whole_seconds().clamp(0, ttl);
    Some(LeaseView {
        left,
        ttl,
        text: lease_left_text(left),
    })
}

/// One child on a parent's line.
pub struct Station {
    pub status: &'static str,
    pub title: String,
}

pub struct ProgressView {
    pub done: u32,
    pub total: u32,
    /// Each child, in order: the parent's line of stations.
    pub stations: Vec<Station>,
    /// Children that are `blocked`, shown as a badge so they are seen without expanding.
    pub blocked: u32,
    pub owners: Vec<OwnerGroup>,
}

/// The agents holding a parent's unfinished children in one project.
pub struct OwnerGroup {
    pub project: ProjectLabel,
    pub agents: Vec<String>,
}

/// What every card on one render shares: the time, and the server's lease and presence
/// settings.
#[derive(Clone, Copy)]
struct CardCtx {
    now: OffsetDateTime,
    lease_ttl: Duration,
    presence_stale: Duration,
}

impl CardCtx {
    fn of(state: &AppState) -> Self {
        Self {
            now: state.clock.now(),
            lease_ttl: state.config.lease_ttl,
            presence_stale: state.config.presence_stale,
        }
    }
}

async fn card(labels: &mut Labels<'_>, ctx: CardCtx, task: &Task) -> StoreResult<CardView> {
    let children = labels.children(task.id).await?;
    // Its open follow-ups (its children, or beside it under the parent put above it): one
    // held by another agent names its holder; else an unclaimed one.
    // Read with its own (`prefetch_children`), never one read per card.
    let siblings = task
        .parent_id
        .map(|p| labels.cached_children(p).to_vec())
        .unwrap_or_default();
    let open_followups = children.iter().chain(&siblings).filter(|c| {
        !matches!(c.status, TaskStatus::Done | TaskStatus::Cancelled)
            && crate::service::delivery::followup::followup_of(c).is_some()
            && crate::service::delivery::followup::fixes(c, task)
    });
    let mut followup = None;
    for c in open_followups {
        match c.owner_agent_id {
            Some(a) if Some(a) != task.owner_agent_id => {
                followup = Some(format!("fixing: {}", labels.agent_label(a).await?));
                break;
            }
            None => followup = Some("follow-up open".to_string()),
            Some(_) => {}
        }
    }
    let progress = if children.is_empty() {
        None
    } else {
        let p = Progress::of(&children);
        let mut owners = Vec::with_capacity(p.owners_by_project.len());
        for (project, agents) in &p.owners_by_project {
            let mut names = Vec::with_capacity(agents.len());
            for a in agents {
                names.push(labels.agent_label(*a).await?);
            }
            owners.push(OwnerGroup {
                project: labels.project(*project),
                agents: names,
            });
        }
        Some(ProgressView {
            done: p.done,
            total: p.total,
            stations: children
                .iter()
                .map(|c| Station {
                    status: c.status.as_str(),
                    title: c.title.clone(),
                })
                .collect(),
            blocked: p.blocked,
            owners,
        })
    };
    let owner = match task.owner_agent_id {
        Some(a) => Some(labels.agent_label(a).await?),
        None => None,
    };
    let held = matches!(
        task.status,
        TaskStatus::Planning | TaskStatus::Claimed | TaskStatus::Blocked | TaskStatus::Review
    );
    let owner_live = match task.owner_session_id {
        Some(s) if held => Some(
            labels
                .heartbeat(s)
                .await?
                .is_some_and(|at| at >= ctx.now - ctx.presence_stale),
        ),
        _ => None,
    };
    let parent = match task.parent_id {
        Some(p) => labels
            .task_title(p)
            .await?
            .map(|title| (p.to_string(), title)),
        None => None,
    };
    let (aspect, label) = state_mark(task);
    let specs_wait = labels.spec_waits.get(&task.id).cloned().flatten();
    Ok(CardView {
        id: task.id.to_string(),
        // A request's words are another agent's: shown defused, on one line, and cut.
        title: if task.status == TaskStatus::Requested {
            super::needs::peer_line(&task.title, 120)
        } else {
            task.title.clone()
        },
        source_link: None,
        standing_job: None,
        status: task.status.as_str(),
        aspect,
        label,
        project: labels.project(task.project_id),
        owner,
        owner_live,
        parent,
        lease: lease_view(ctx.now, ctx.lease_ttl, task),
        expected_prs: task.expected_prs,
        progress,
        blocked_line: task.block.as_ref().and_then(|b| first_line(&b.reason)),
        blocked_on_you: task
            .block
            .as_ref()
            .is_some_and(|b| b.waiting_on == Some(crate::domain::WaitingOn::Human)),
        specs_wait,
        compact: false,
        urgent: false,
        plan_only: task.plan_only,
        priority: task.priority.as_str(),
        priority_label: task.priority.label(),
        show_project: true,
        short_id: short_id(task.id),
        pr: None,
        stage: None,
        waiting_for: None,
        ship: None,
        badge: badge(labels.store, ctx.now, task).await?,
        ship_chips: super::signals::ShipChips::default(),
        delivery_stage: task.delivery_stage,
        project_id: task.project_id,
        // Set by the caller from one `OverlapCounts` snapshot per render.
        overlaps: 0,
        same_code: Vec::new(),
        nudge: None,
        fleet: None,
        followup,
        // Set by the caller: `BlockedBy` for a board, `blocked_by_one` for a single card.
        blocked_by: Vec::new(),
        plan_auto: None,
        csrf: CSRF_PLACEHOLDER,
    })
}

async fn source_links(store: &dyn Store, tasks: &[Task]) -> StoreResult<HashMap<TaskId, String>> {
    let ids: Vec<_> = tasks.iter().map(|task| task.id).collect();
    source_links_for_ids(store, &ids).await
}

async fn source_links_for_ids(
    store: &dyn Store,
    ids: &[TaskId],
) -> StoreResult<HashMap<TaskId, String>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let mut links = HashMap::new();
    for reference in store.list_external_refs_for_tasks(ids).await? {
        if reference.source != "github" {
            continue;
        }
        if let Ok(url) = reqwest::Url::parse(&reference.canonical_url)
            && url.scheme() == "https"
            && url
                .host_str()
                .is_some_and(|host| host.eq_ignore_ascii_case(&reference.host))
        {
            links
                .entry(reference.task_id)
                .or_insert_with(|| url.to_string());
        }
    }
    Ok(links)
}

/// The names of the standing jobs `ids` came through, in one read.
async fn standing_job_names(
    store: &dyn Store,
    ids: &[TaskId],
) -> StoreResult<HashMap<TaskId, String>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    Ok(store
        .list_task_standing_jobs(ids)
        .await?
        .into_iter()
        .map(|j| (j.task_id, j.name))
        .collect())
}

fn apply_standing_jobs(cards: &mut [CardView], names: &HashMap<TaskId, String>) {
    for card in cards {
        if let Ok(id) = card.id.parse::<TaskId>() {
            card.standing_job = names.get(&id).cloned();
        }
    }
}

fn apply_source_links(cards: &mut [CardView], links: &HashMap<TaskId, String>) {
    for card in cards {
        if let Ok(id) = card.id.parse::<TaskId>() {
            card.source_link = links.get(&id).cloned();
        }
    }
}

/// The unsatisfied blockers of many open tasks, read once per render (the cards' "Blocked
/// by" chips and the Open column's Blocked lane).
pub(super) struct BlockedBy(HashMap<TaskId, Vec<(String, String)>>);

impl BlockedBy {
    /// The blockers of every `open` task in `tasks`, in one store read.
    pub(super) async fn load(store: &dyn Store, tasks: &[Task]) -> StoreResult<Self> {
        let open: Vec<TaskId> = tasks
            .iter()
            .filter(|t| t.status == TaskStatus::Open)
            .map(|t| t.id)
            .collect();
        let mut map: HashMap<TaskId, Vec<(String, String)>> = HashMap::new();
        for (task, b) in store.unsatisfied_blockers_of(&open).await? {
            map.entry(task).or_default().push((short_id(b.id), b.title));
        }
        Ok(Self(map))
    }

    pub(super) fn of(&self, id: TaskId) -> Vec<(String, String)> {
        self.0.get(&id).cloned().unwrap_or_default()
    }
}

/// One card's "Blocked by" list: its unsatisfied blockers when it is open (a live refresh
/// of a single card).
async fn blocked_by_one(store: &dyn Store, task: &Task) -> StoreResult<Vec<(String, String)>> {
    if task.status != TaskStatus::Open {
        return Ok(Vec::new());
    }
    Ok(store
        .unsatisfied_blockers(task.id)
        .await?
        .into_iter()
        .map(|b| (short_id(b.id), b.title))
        .collect())
}

/// How many other live tasks each task's reservations overlap (the cards' "overlaps N"
/// chip), from one read of the live reservations per render rather than one per card; with
/// autonomy's nudge counts (the "nudge 2 of 3" chip), read once per render too.
/// With each task's same-code partners (`service::region_overlap`), from one read of the
/// live hunks.
pub(super) struct OverlapCounts(
    HashMap<TaskId, usize>,
    HashMap<TaskId, (u32, u32)>,
    HashMap<TaskId, Vec<String>>,
    /// Each task's live fleet run, in words (`ui::fleet::board_text`).
    HashMap<TaskId, String>,
);

impl OverlapCounts {
    /// The counts for every live task in `project` (or every project).
    pub(super) async fn load(
        store: &dyn Store,
        project: Option<ProjectId>,
        now: OffsetDateTime,
    ) -> StoreResult<Self> {
        let live = store.live_reservations(project, now).await?;
        Self::of_live(store, project, &live).await
    }

    /// The counts from `live`, the live reservations of `project` (or every project); reads
    /// only the live hunks.
    async fn of_live(
        store: &dyn Store,
        project: Option<ProjectId>,
        live: &[crate::store::LiveReservation],
    ) -> StoreResult<Self> {
        // Every glob compiled once, not once per comparison.
        let counts = crate::store::PreparedReservations::new(live).overlap_counts();
        // A partner by its oldest open PR, else its short id.
        let mut prs: HashMap<TaskId, i64> = HashMap::new();
        for r in live {
            if let Some(n) = r.pr {
                let e = prs.entry(r.task.id).or_insert(n);
                *e = (*e).min(n);
            }
        }
        let name = |t: TaskId| prs.get(&t).map_or_else(|| short_id(t), |n| format!("#{n}"));
        let mut same: HashMap<TaskId, Vec<String>> = HashMap::new();
        let hunks = store.live_branch_hunks(project).await?;
        for p in crate::service::region_overlap::pairs(&hunks) {
            if p.overlap.severity() == Some(crate::delivery::regions::Severity::SameRegion) {
                same.entry(p.a).or_default().push(name(p.b));
                same.entry(p.b).or_default().push(name(p.a));
            }
        }
        Ok(Self(counts, HashMap::new(), same, HashMap::new()))
    }

    pub(super) fn same_code(&self, id: TaskId) -> Vec<String> {
        self.2.get(&id).cloned().unwrap_or_default()
    }

    /// `load`, with every resuming task's nudge count (by its home project's settings).
    pub(super) async fn with_nudges(
        state: &AppState,
        project: Option<ProjectId>,
        now: OffsetDateTime,
    ) -> StoreResult<Self> {
        let mut me = Self::load(&*state.store, project, now).await?;
        me.1 = state.autonomy.current_snapshot().await?.nudge_map();
        me.3 = fleet_texts(state).await?;
        Ok(me)
    }

    /// `with_nudges` from the render's one read of every project's live reservations
    /// (`Labels::live_reservations`), narrowed to `project`'s.
    pub(super) async fn with_nudges_from(
        state: &AppState,
        labels: &mut Labels<'_>,
        project: Option<ProjectId>,
        now: OffsetDateTime,
    ) -> StoreResult<Self> {
        let all = labels.live_reservations(now).await?;
        // The store's own filter: the reservation's files' project (`project` is live).
        let narrowed: Vec<_>;
        let live = match project {
            None => all,
            Some(p) => {
                narrowed = all.iter().filter(|r| r.project_id == p).cloned().collect();
                &narrowed
            }
        };
        let mut me = Self::of_live(&*state.store, project, live).await?;
        me.1 = state.autonomy.current_snapshot().await?.nudge_map();
        me.3 = fleet_texts(state).await?;
        Ok(me)
    }

    pub(super) fn of(&self, id: TaskId) -> usize {
        self.0.get(&id).copied().unwrap_or(0)
    }

    pub(super) fn nudge(&self, id: TaskId) -> Option<(u32, u32)> {
        self.1.get(&id).copied()
    }

    pub(super) fn fleet(&self, id: TaskId) -> Option<String> {
        self.3.get(&id).cloned()
    }
}

/// Every live fleet run's board words, by task: one read per render.
async fn fleet_texts(state: &AppState) -> StoreResult<HashMap<TaskId, String>> {
    let runs = state
        .store
        .fleet_runs(&crate::store::RunFilter {
            live_only: true,
            limit: 500,
            ..crate::store::RunFilter::default()
        })
        .await?;
    Ok(runs
        .iter()
        .map(|r| (r.task_id, super::fleet::board_text(r)))
        .collect())
}

/// `requested` for a work request awaiting approval; `queued` for a sanctioned open task
/// that has a `queued` event and no live reservation (waiting for a free session).
async fn badge(
    store: &dyn Store,
    now: OffsetDateTime,
    task: &Task,
) -> StoreResult<Option<&'static str>> {
    match task.status {
        TaskStatus::Requested => Ok(Some("requested")),
        TaskStatus::Open if task.sanctioned => {
            let was_queued = store
                .task_events(task.id)
                .await?
                .iter()
                .any(|e| e.kind == TaskEventKind::Queued);
            if !was_queued {
                return Ok(None);
            }
            let waiting = store.list_queued(now).await?;
            Ok(waiting.iter().any(|t| t.id == task.id).then_some("queued"))
        }
        _ => Ok(None),
    }
}

#[derive(Template)]
#[template(path = "_card.html")]
struct CardFragment {
    card: CardView,
}

/// The density cookie's choice: `Some(true)` for compact cards, `Some(false)` for detailed
/// ones, `None` when the viewer has not picked one.
fn density_cookie(headers: &HeaderMap) -> Option<bool> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(name, _)| *name == DENSITY_COOKIE)
        .map(|(_, value)| value == "compact")
}

/// Whether the viewer sees compact cards: the density cookie when set, else the layout of
/// the owner's `ui.default_view`.
pub(super) async fn compact(state: &AppState, headers: &HeaderMap) -> bool {
    match density_cookie(headers) {
        Some(compact) => compact,
        None => {
            settings::effective_or_defaults(&*state.store, None)
                .await
                .default_view()
                .compact
        }
    }
}

/// `GET /ui/tasks/{id}/card`: one card in the viewer's density. Compact cards re-fetch
/// themselves here on their live event, since the stream's shared render is detailed.
pub async fn card_fragment(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<CardQuery>,
) -> UiResult<Response> {
    let id: TaskId = id.parse().map_err(|_| UiError::NotFound("No such task."))?;
    let task = state
        .store
        .get_task(id)
        .await?
        .ok_or(UiError::NotFound("No such task."))?;
    let mut labels = Labels::load(&*state.store).await?;
    // With its parent's children: a follow-up beside it names who fixes its PR.
    labels
        .prefetch_children(std::slice::from_ref(&task))
        .await?;
    let ctx = CardCtx::of(&state);
    let mut card = card(&mut labels, ctx, &task).await?;
    card.source_link = source_links(&*state.store, std::slice::from_ref(&task))
        .await?
        .get(&task.id)
        .cloned();
    card.standing_job = standing_job_names(&*state.store, std::slice::from_ref(&task.id))
        .await?
        .remove(&task.id);
    card.blocked_by = blocked_by_one(&*state.store, &task).await?;
    let marks = OverlapCounts::with_nudges(&state, Some(task.project_id), ctx.now).await?;
    card.overlaps = marks.of(task.id);
    card.same_code = marks.same_code(task.id);
    card.nudge = marks.nudge(task.id);
    card.fleet = marks.fleet(task.id);
    card.compact = compact(&state, &headers).await;
    // The same delivery decoration as the board and the live frame: PR chips (a stuck
    // stacked PR's too), ship chips, the stage word and the ship tag.
    decorate_one(&state, &mut card, &task).await?;
    if card.compact {
        card.urgent = state.store.urgent_attention_tasks().await?.contains(&id);
        card.show_project = q.filtered.is_none();
    }
    let html = CardFragment { card }.render()?;
    Ok(Html(html.replace(CSRF_PLACEHOLDER, &session.csrf)).into_response())
}

#[derive(Deserialize)]
pub struct CardQuery {
    /// Present when the card sits on a board filtered to its project (no project tag).
    #[serde(default)]
    filtered: Option<String>,
}

#[derive(Deserialize)]
pub struct DensityQuery {
    /// `compact` or `detailed` (anything else reads as detailed).
    #[serde(default)]
    set: String,
    #[serde(default)]
    project: Option<String>,
    #[serde(default)]
    expand: Option<String>,
    #[serde(default)]
    priority: Option<String>,
}

/// `GET /ui/board/density?set=compact|detailed`: stores the viewer's card density in a
/// cookie and returns to the board with its filter and expanded columns. It changes nothing
/// but that cookie, so it needs no CSRF token.
pub async fn set_density(
    State(state): State<AppState>,
    Query(q): Query<DensityQuery>,
) -> UiResult<Response> {
    let value = if q.set == "compact" {
        "compact"
    } else {
        "detailed"
    };
    let query = BoardQuery {
        project: q.project,
        expand: None,
        priority: q.priority,
    };
    let filter = board_filter(&*state.store, &query).await?;
    let scope = Scope {
        project: filter.map(|p| p.id),
        priority: board_priority(&query)?,
        all: super::nav::explicit_all(query.project.as_deref()),
    };
    let expand = Expand::parse(q.expand.as_deref());
    let secure = if state.config.cookie_secure {
        "; Secure"
    } else {
        ""
    };
    let cookie = format!(
        "{DENSITY_COOKIE}={value}; Path=/ui; HttpOnly; SameSite=Strict; Max-Age=31536000{secure}"
    );
    let mut res = (
        StatusCode::SEE_OTHER,
        [(header::LOCATION, board_href(scope, &expand.statuses))],
    )
        .into_response();
    res.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&cookie).expect("a static cookie is a valid header value"),
    );
    Ok(res)
}

// ---------------------------------------------------------------- board

pub struct ColumnView {
    pub status: &'static str,
    /// `Some` for a delivery stage column (`in_pr`, `merged`, ...).
    pub stage: Option<&'static str>,
    /// The single Shipping column (`ui.board_delivery_layout = single`): its cards show
    /// their ship tags.
    pub shipping: bool,
    /// What the column says when it holds no cards.
    pub empty_text: &'static str,
    pub label: &'static str,
    pub cards: Vec<CardView>,
    /// Every task in the column, shown or not (the header's count).
    pub total: usize,
    /// The viewer expanded this column (it renders uncapped, with "Show top N").
    pub expanded: bool,
    /// How many cards the column shows until expanded (`ui.board_column_cap`).
    pub cap: usize,
    /// Cards beyond the cap are hidden: the "Show N more" link.
    pub more: Option<MoreLink>,
    /// For an expanded column with more than the cap: the "Show top N" link back.
    pub fewer: Option<MoreLink>,
    /// Work requests awaiting approval: a lane above the cards of the Open column (empty
    /// elsewhere).
    pub requested: Vec<CardView>,
    /// Open tasks with an unsatisfied `blocked-by` blocker: the Blocked lane below the
    /// claimable cards of the Open column (empty elsewhere), capped like the column.
    pub gated: Vec<CardView>,
    /// Every task in the lane, shown or not (its count).
    pub gated_total: usize,
    /// The lane's "Show N more" and "Show top N" links (`?expand=blocked-by`).
    pub gated_more: Option<MoreLink>,
    pub gated_fewer: Option<MoreLink>,
    /// The viewer expanded the lane (it renders uncapped, with "Show top N").
    pub gated_expanded: bool,
    /// `Some` only for the Done column.
    pub done: Option<DoneHead>,
}

/// A link that changes which columns are expanded: a plain board URL (works without JS)
/// and the columns fragment htmx swaps in.
pub struct MoreLink {
    pub hidden: usize,
    pub href: String,
    pub hx: String,
}

/// Which columns render uncapped: the viewer's expanded columns (`?expand=open,claimed`),
/// and `all` while the filter box searches every card.
#[derive(Default)]
pub(super) struct Expand {
    statuses: Vec<&'static str>,
    all: bool,
}

/// The columns `?expand=` may name, in board order (`delivering` is the Shipping column;
/// `blocked-by` is the Open column's Blocked by other tasks lane).
const EXPANDABLE: [&str; 6] = [
    "open",
    "blocked-by",
    "claimed",
    "blocked",
    "review",
    "delivering",
];

/// The `?expand=` key of the Open column's Blocked by other tasks lane.
const GATED_LANE: &str = "blocked-by";

fn expand_order(status: &str) -> Option<usize> {
    EXPANDABLE.iter().position(|c| *c == status)
}

impl Expand {
    fn parse(raw: Option<&str>) -> Self {
        let mut out = Self::default();
        for part in raw.unwrap_or("").split(',').map(str::trim) {
            if part == "all" {
                out.all = true;
            } else if let Some(s) = EXPANDABLE.iter().find(|s| **s == part)
                && !out.statuses.contains(s)
            {
                out.statuses.push(s);
            }
        }
        // A stable order, so the same set always makes the same URL.
        out.statuses.sort_by_key(|s| expand_order(s));
        out
    }

    fn has(&self, status: &str) -> bool {
        self.statuses.contains(&status)
    }

    fn with(&self, status: &'static str, on: bool) -> Vec<&'static str> {
        let mut v: Vec<&'static str> = self
            .statuses
            .iter()
            .copied()
            .filter(|s| *s != status)
            .collect();
        if on {
            v.push(status);
            v.sort_by_key(|s| expand_order(s));
        }
        v
    }
}

/// The board's filters: one project and one priority, either or both absent.
#[derive(Clone, Copy, Default)]
pub(super) struct Scope {
    pub project: Option<ProjectId>,
    pub priority: Option<Priority>,
    /// The URL chose All projects (`project=` blank): links keep that, so a remembered
    /// scope does not come back on the next click.
    pub all: bool,
}

/// `path` with the board's filters and the expanded columns as its query.
fn with_query(path: &str, scope: Scope, expand: &[&str]) -> String {
    let mut q = Vec::new();
    if let Some(p) = scope.project {
        q.push(format!("project={p}"));
    } else if scope.all {
        q.push("project=".to_string());
    }
    if let Some(p) = scope.priority {
        q.push(format!("priority={p}"));
    }
    if !expand.is_empty() {
        q.push(format!("expand={}", expand.join(",")));
    }
    if q.is_empty() {
        path.to_string()
    } else {
        format!("{path}?{}", q.join("&"))
    }
}

fn board_href(scope: Scope, expand: &[&str]) -> String {
    with_query("/ui/board", scope, expand)
}

/// Activity's finished tasks (only the auto-acked, unseen ones when `auto`) in the board's
/// project scope, keeping an explicit All projects (`project=` blank) so Activity does not
/// fall back to the remembered scope.
fn activity_href(scope: Scope, auto: bool) -> String {
    let project = scope.project.map(|p| p.to_string());
    let mut pairs = vec![("view", "finished")];
    if auto {
        pairs.push(("unseen", "auto"));
    }
    if let Some(p) = project.as_deref() {
        pairs.push(("project", p));
    } else if scope.all {
        pairs.push(("project", ""));
    }
    super::activity::href(&pairs)
}

/// How urgently a card asks for attention (lower first): urgent mail in its thread, a plan
/// awaiting the human, blocked (itself or a subtask), in review (itself or a subtask), a
/// lease expired or under a fifth left, then everything else.
fn attention(task: &Task, card: &CardView, urgent: &HashSet<TaskId>) -> u8 {
    let sub = |status: &str| {
        card.progress
            .as_ref()
            .is_some_and(|p| p.stations.iter().any(|s| s.status == status))
    };
    if urgent.contains(&task.id) {
        0
    } else if task.status == TaskStatus::Planning && task.plan_state == PlanState::Submitted {
        1
    } else if task.status == TaskStatus::Blocked || sub("blocked") {
        2
    } else if task.status == TaskStatus::Review || sub("review") {
        3
    } else if card
        .lease
        .as_ref()
        .is_some_and(|l| l.left <= 0 || l.left * 5 < l.ttl)
    {
        4
    } else {
        5
    }
}

/// The Done column's head: what you have not acked, and the History links.
pub struct DoneHead {
    /// Top-level unseen done tasks (may exceed the cards shown).
    pub unseen: u64,
    /// Auto-acked unseen done tasks, subtasks included (the same set History `?unseen=auto`
    /// lists).
    pub auto_unseen: u64,
    /// The bulk button: "Ack all", or "Ack N shown" when more are unseen than the cards.
    pub ack_all_label: String,
    /// Activity's Finished tasks, plus `&project=<id>` when the board is filtered.
    pub history_href: String,
    /// Activity's auto-acked unseen tasks, plus `&project=<id>` when the board is filtered.
    pub auto_href: String,
}

#[derive(Clone)]
pub struct ProjectOption {
    pub id: String,
    pub name: String,
    pub key: String,
    pub line: u8,
    pub selected: bool,
}

#[derive(Template)]
#[template(path = "board.html")]
struct BoardPage {
    shell: Shell,
    /// Every project remains available when creating a task.
    projects: Vec<ProjectOption>,
    /// New task's lead project.
    new_task_picker: ProjectPicker,
    /// The dialog's picker has its own id because the no-script form is also rendered.
    new_task_dialog_picker: ProjectPicker,
    /// The filtered project's id (for the autonomy chip's re-fetch URL).
    filter: Option<String>,
    /// The board bar's priority choices: Any, Urgent, High, Normal, Low.
    priority_links: Vec<PriorityLink>,
    /// The columns re-fetch URL, with the board's filters.
    columns_href: String,
    columns: Vec<ColumnView>,
    /// The Needs you strip's summary on a full page; `None` on a boosted navigation, where
    /// it loads itself.
    strip: Option<String>,
    /// Where the Done column's Ack forms return to: the board, with its project filter.
    ack_back: String,
    /// The viewer's card density, and the links that switch it.
    compact: bool,
    detailed_href: String,
    compact_href: String,
    /// The board bar's autonomy chip and whether it is held.
    autonomy_chip: Option<AutonomyChip>,
}

/// The board bar's autonomy chip: the filtered project's ("Autonomy: pick up · Claude 5h 62%
/// · week 81%", "Autonomy held · Claude week 81%"), or across projects ("Autonomy on in 2
/// projects · 1 held"); `None` while autonomy is off everywhere it covers. Read from the
/// published status snapshot (`service::autonomy::snapshot`), so it costs no autonomy store
/// call while that is current.
pub(super) struct AutonomyChip {
    pub text: String,
    pub held: bool,
    /// Where it links: that project's Autonomy section, or the Projects list.
    pub href: String,
    /// "as of 10:12:04" (server time) when the snapshot is older than `SHOW_AS_OF`.
    pub as_of: Option<String>,
}

async fn autonomy_chip(
    state: &AppState,
    project: Option<ProjectId>,
) -> UiResult<Option<AutonomyChip>> {
    use crate::service::autonomy::snapshot::SHOW_AS_OF;
    let snap = state.autonomy.current_snapshot().await?;
    let now = state.clock.now();
    let as_of = (snap.age(now) > SHOW_AS_OF).then(|| {
        let at = snap.computed_at;
        at.to_offset(state.clock.local_offset(at))
            .format(time::macros::format_description!(
                "as of [hour]:[minute]:[second]"
            ))
            .unwrap_or_default()
    });
    let chip = match project {
        Some(p) => snap.project(p).map(|c| AutonomyChip {
            text: c.chip.clone(),
            held: c.held,
            href: format!("/ui/projects/{p}#autonomy"),
            as_of: None,
        }),
        None => across_chip(
            snap.projects.len(),
            snap.projects.iter().filter(|c| c.held).count(),
        ),
    };
    Ok(chip.map(|c| AutonomyChip { as_of, ..c }))
}

/// The chip across projects: `on` projects with autonomy on, `held` of them held.
fn across_chip(on: usize, held: usize) -> Option<AutonomyChip> {
    if on == 0 {
        return None;
    }
    let mut text = format!(
        "Autonomy on in {} project{}",
        on,
        if on == 1 { "" } else { "s" }
    );
    if held > 0 {
        text.push_str(&format!(" · {held} held"));
    }
    Some(AutonomyChip {
        text,
        held: held > 0,
        href: "/ui/projects".to_string(),
        as_of: None,
    })
}

#[derive(Template)]
#[template(path = "_autonomy_chip.html")]
struct AutonomyChipFragment {
    autonomy_chip: Option<AutonomyChip>,
}

/// `GET /ui/board/autonomy[?project=<id>]`: the board bar's autonomy chip, re-fetched in
/// place on every overview event and every 30 seconds.
pub async fn board_autonomy(
    State(state): State<AppState>,
    Query(q): Query<BoardQuery>,
) -> UiResult<Response> {
    let filter = board_filter(&*state.store, &q).await?;
    html(&AutonomyChipFragment {
        autonomy_chip: autonomy_chip(&state, filter.map(|p| p.id)).await?,
    })
}

#[derive(Template)]
#[template(path = "board_columns.html")]
struct ColumnsFragment {
    csrf: Option<String>,
    columns: Vec<ColumnView>,
    ack_back: String,
}

#[derive(Deserialize)]
pub struct BoardQuery {
    /// A project key or id.
    #[serde(default)]
    pub project: Option<String>,
    /// Columns shown uncapped: `open,claimed,blocked,review`, or `all`.
    #[serde(default)]
    pub expand: Option<String>,
    /// Only tasks with this priority (`low`, `normal`, `high`, `urgent`); blank is any.
    #[serde(default)]
    pub priority: Option<String>,
}

/// The priority named by `?priority=`; `None` when absent or blank, 400 when unknown.
/// The Done column's "N unseen" for an Ack's out-of-band update: top-level unseen done
/// tasks in the board's scope (`back`: the board URL the Ack form carries, with the
/// project id and priority the board resolved), as the column counts them.
pub(super) async fn done_unseen_oob(state: &AppState, back: &str) -> UiResult<String> {
    let query = back.split_once('?').map_or("", |(_, q)| q);
    let mut project = None;
    let mut priority = None;
    for (k, v) in serde_urlencoded::from_str::<Vec<(String, String)>>(query).unwrap_or_default() {
        match k.as_str() {
            "project" => project = v.parse::<ProjectId>().ok(),
            "priority" => priority = v.parse::<Priority>().ok(),
            _ => {}
        }
    }
    let mut unseen = TaskFilter {
        project,
        priority,
        status: Some(TaskStatus::Done),
        top_level: true,
        ..TaskFilter::default()
    };
    settings::all_effective(&*state.store).await?.done_filter(
        &mut unseen,
        false,
        state.clock.now(),
    );
    let n = state.store.count_tasks(&unseen).await?;
    Ok(format!(
        r#"<span id="done-unseen" class="count" hx-swap-oob="true">{n} unseen</span>"#
    ))
}

pub(super) fn board_priority(q: &BoardQuery) -> UiResult<Option<Priority>> {
    match q
        .priority
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        None => Ok(None),
        Some(raw) => raw
            .parse()
            .map(Some)
            .map_err(|_| UiError::BadRequest("Priority is low, normal, high or urgent.")),
    }
}

/// The board bar's priority filter: Any, then each value from the top.
pub struct PriorityLink {
    pub label: &'static str,
    pub href: String,
    pub current: bool,
}

fn priority_links(scope: Scope) -> Vec<PriorityLink> {
    let any = PriorityLink {
        label: "Any",
        href: board_href(
            Scope {
                priority: None,
                ..scope
            },
            &[],
        ),
        current: scope.priority.is_none(),
    };
    std::iter::once(any)
        .chain(Priority::ALL.iter().rev().map(|p| PriorityLink {
            label: match p {
                Priority::Urgent => "Urgent",
                Priority::High => "High",
                Priority::Normal => "Normal",
                Priority::Low => "Low",
            },
            href: board_href(
                Scope {
                    priority: Some(*p),
                    ..scope
                },
                &[],
            ),
            current: scope.priority == Some(*p),
        }))
        .collect()
}

/// Every listed project as a `<select>` option, by name (`selected`: the chosen one, kept
/// even when it is hidden or no longer visible, so the picker still shows what is chosen).
pub(super) fn project_options(
    labels: &Labels<'_>,
    selected: Option<ProjectId>,
) -> Vec<ProjectOption> {
    let mut projects: Vec<ProjectOption> = labels
        .projects
        .values()
        .filter(|p| p.listed() || selected == Some(p.id))
        .map(|p| ProjectOption {
            id: p.id.to_string(),
            name: p.display_name.clone(),
            key: p.key.clone(),
            line: labels.lines.get(&p.id).copied().unwrap_or(0),
            selected: selected == Some(p.id),
        })
        .collect();
    projects.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.key.cmp(&b.key)));
    projects
}

/// The five most active listed projects among `projects` (the top bar's `project_activity`
/// ranking), most active first: a project picker's Recent group. It reads the ranking the
/// page's top bar already loaded (`shell`), else the shared counts while they are current,
/// and only else (a boosted navigation with no current counts) the one ranking query.
pub(super) async fn recent_projects<'p>(
    state: &AppState,
    shell: &Shell,
    projects: impl IntoIterator<Item = &'p Project>,
) -> UiResult<Vec<ProjectId>> {
    let ids = |pulse: &Pulse| pulse.quick_projects.iter().map(|p| p.id).collect();
    if let Some(pulse) = &shell.pulse {
        return Ok(ids(pulse));
    }
    if let Some(snap) = state.ui.pulse.fresh(state) {
        return Ok(ids(&snap.pulse));
    }
    let activity = state.store.project_activity().await?;
    let mut listed: Vec<ScopeProject> = projects
        .into_iter()
        .map(|p| ScopeProject {
            id: p.id,
            key: p.key.clone(),
            name: p.display_name.clone(),
            listed: p.listed(),
        })
        .collect();
    listed.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.key.cmp(&b.key)));
    Ok(quick_scope_projects(&listed, &activity)
        .iter()
        .map(|p| p.id)
        .collect())
}

/// The shared [`ProjectPicker`] with one option per project in `options`.
pub(super) fn picker_over(picker: ProjectPicker, options: &[ProjectOption]) -> ProjectPicker {
    options.iter().fold(picker, |p, o| {
        p.option(&o.id, Some(&o.key), &o.name, o.selected)
    })
}

/// The project named by `?project=` (its id or its key); `None` when absent or blank.
pub(super) async fn board_filter(store: &dyn Store, q: &BoardQuery) -> UiResult<Option<Project>> {
    let Some(raw) = q
        .project
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };
    let found = match raw.parse::<ProjectId>() {
        Ok(id) => store.get_project(id).await?,
        Err(_) => store.get_project_by_key(raw).await?,
    };
    found.map(Some).ok_or(UiError::NotFound("No such project."))
}

/// Tasks per column. Open, Claimed and Done hold top-level tasks (subtasks show on their
/// parent's card); Blocked and Review also hold subtasks, so everything waiting on someone is
/// in its column. Claimed also holds `planning` tasks (the block is occupied, the work not yet
/// started). Done holds the top-level tasks you have not acked (at most `DONE_COLUMN_LIMIT`),
/// newest first.
///
/// The other columns show at most `ui.board_column_cap` cards (the filtered project's, else
/// the owner's), those asking for attention first (see `attention`), then by priority (ties
/// keep the column's order), unless `expand` names the column or is `all`.
///
/// Delivering tasks sit between Review and Done: in one Shipping column (the default), or
/// with `ui.board_delivery_layout = stages` in one column per delivery stage (see
/// `StageBoard`).
async fn columns(
    state: &AppState,
    labels: &mut Labels<'_>,
    scope: Scope,
    expand: &Expand,
    compact: bool,
) -> StoreResult<Vec<ColumnView>> {
    let (project, priority) = (scope.project, scope.priority);
    let effective = settings::effective_or_defaults(&*state.store, project).await;
    let cap = effective.board_column_cap();
    let stage_columns = effective.board_stage_columns();
    let ctx = CardCtx::of(state);
    // Each done task's auto-ack window is its own project's `done.auto_ack_days`.
    let all_settings = settings::all_effective(&*state.store).await?;
    // Tasks whose thread holds unarchived urgent mail for the human.
    let urgent: HashSet<TaskId> = state
        .store
        .urgent_attention_tasks()
        .await?
        .into_iter()
        .collect();
    // One snapshot of the live reservations for every card on the board (and Needs you).
    let overlaps = OverlapCounts::with_nudges_from(state, labels, project, ctx.now).await?;
    let mut out = Vec::with_capacity(COLUMNS.len());
    let stages = StageBoard::load(state, scope, stage_columns).await?;
    for (status, label) in COLUMNS {
        if status == TaskStatus::Done {
            if stage_columns {
                out.extend(
                    stages
                        .columns(
                            labels,
                            StageColumnsCtx {
                                ctx,
                                compact,
                                urgent: &urgent,
                                overlaps: &overlaps,
                                show_project: project.is_none(),
                                all_settings: &all_settings,
                            },
                        )
                        .await?,
                );
            } else {
                let shipping = ShippingCtx {
                    compact,
                    urgent: &urgent,
                    overlaps: &overlaps,
                    scope,
                    cap,
                    expand,
                };
                out.extend(
                    stages
                        .shipping(labels, ctx, shipping, &all_settings)
                        .await?,
                );
            }
        }
        let mut done = None;
        let mut tasks: Vec<Task> = if status == TaskStatus::Done {
            let mut unseen = TaskFilter {
                project,
                priority,
                status: Some(TaskStatus::Done),
                top_level: true,
                order: TaskOrder::DoneNewest,
                ..TaskFilter::default()
            };
            all_settings.done_filter(&mut unseen, false, ctx.now);
            let mut auto = TaskFilter {
                project,
                priority,
                status: Some(TaskStatus::Done),
                ..TaskFilter::default()
            };
            all_settings.done_filter(&mut auto, true, ctx.now);
            let auto_unseen = state.store.count_tasks(&auto).await?;
            done = Some(DoneHead {
                unseen: state.store.count_tasks(&unseen).await?,
                auto_unseen,
                ack_all_label: String::new(),
                history_href: activity_href(scope, false),
                auto_href: activity_href(scope, true),
            });
            state
                .store
                .list_tasks(&TaskFilter {
                    limit: Some(DONE_COLUMN_LIMIT),
                    ..unseen
                })
                .await?
        } else {
            state
                .store
                .list_tasks(&TaskFilter {
                    project,
                    priority,
                    status: Some(status),
                    ..TaskFilter::default()
                })
                .await?
        };
        if status == TaskStatus::Claimed {
            tasks.extend(
                state
                    .store
                    .list_tasks(&TaskFilter {
                        project,
                        priority,
                        status: Some(TaskStatus::Planning),
                        ..TaskFilter::default()
                    })
                    .await?,
            );
            tasks.sort_by_key(|t| (t.created_at, t.id));
        }
        let mut tasks: Vec<Task> = tasks
            .into_iter()
            .filter(|t| {
                t.parent_id.is_none() || matches!(status, TaskStatus::Blocked | TaskStatus::Review)
            })
            // A claimed task with an open PR shows in Shipping or In PR instead.
            .filter(|t| !stages.in_pr_claimed.contains(&t.id))
            .collect();
        if status == TaskStatus::Review && stage_columns {
            // A delivering task with no stage column to sit in must never be invisible.
            tasks.extend(stages.stranded.iter().cloned());
        }
        // One read of the blockers of every open card in the column.
        let blocked_by = BlockedBy::load(&*state.store, &tasks).await?;
        let mut cards = Vec::with_capacity(tasks.len());
        labels
            .prefetch_children_with_settings(&tasks, Some(&all_settings))
            .await?;
        for t in &tasks {
            let mut c = card(labels, ctx, t).await?;
            c.blocked_by = blocked_by.of(t.id);
            c.compact = compact;
            c.urgent = urgent.contains(&t.id);
            c.overlaps = overlaps.of(t.id);
            c.same_code = overlaps.same_code(t.id);
            c.nudge = overlaps.nudge(t.id);
            c.fleet = overlaps.fleet(t.id);
            c.show_project = project.is_none();
            cards.push(c);
        }
        stages.decorate(&mut cards).await?;
        let total = cards.len();
        let key = status.as_str();
        let (mut more, mut fewer, mut expanded) = (None, None, false);
        let mut gated = Vec::new();
        let (mut gated_total, mut gated_more, mut gated_fewer, mut gated_expanded) =
            (0, None, None, false);
        if let Some(d) = done.as_mut() {
            d.ack_all_label = if d.unseen > cards.len() as u64 {
                format!("Ack {} shown", cards.len())
            } else {
                "Ack all".to_string()
            };
        } else {
            // Attention first, then priority; ties keep the column's order.
            let mut ranked: Vec<((u8, Reverse<i64>), CardView)> = tasks
                .iter()
                .zip(cards)
                .map(|(t, c)| ((attention(t, &c, &urgent), Reverse(t.priority.rank())), c))
                .collect();
            ranked.sort_by_key(|(rank, _)| *rank);
            cards = ranked.into_iter().map(|(_, c)| c).collect();
            // Open work its blockers gate sits apart, below what can be claimed now.
            (gated, cards) = cards.into_iter().partition(|c| !c.blocked_by.is_empty());
            gated_total = gated.len();
            (gated_more, gated_fewer, gated_expanded) =
                cap_cards(&mut gated, GATED_LANE, cap, expand, scope);
            (more, fewer, expanded) = cap_cards(&mut cards, key, cap, expand, scope);
        }
        let mut requested = Vec::new();
        if status == TaskStatus::Open {
            let mut asks = state
                .store
                .list_tasks(&TaskFilter {
                    project,
                    priority,
                    status: Some(TaskStatus::Requested),
                    ..TaskFilter::default()
                })
                .await?;
            asks.retain(|t| t.parent_id.is_none());
            asks.sort_by_key(|t| (Reverse(t.priority.rank()), t.created_at, t.id));
            labels
                .prefetch_children_with_settings(&asks, Some(&all_settings))
                .await?;
            for t in &asks {
                requested.push(card(labels, ctx, t).await?);
            }
        }
        out.push(ColumnView {
            status: key,
            stage: None,
            shipping: false,
            empty_text: match status {
                TaskStatus::Open => "No open work. New tasks land here.",
                TaskStatus::Claimed => {
                    "No block occupied. Claimed tasks show here with their lease."
                }
                TaskStatus::Blocked => "Nothing blocked.",
                TaskStatus::Review => "Nothing awaiting review.",
                _ => "Nothing unseen. Finished work stays here until you ack it or it auto-acks.",
            },
            label,
            cards,
            total,
            expanded,
            cap,
            more,
            fewer,
            requested,
            gated,
            gated_total,
            gated_more,
            gated_fewer,
            gated_expanded,
            done,
        });
    }
    // Resolve links once for the complete board. The status and delivery columns are rendered
    // in separate loops, but source refs are a single batched read for all visible cards.
    let ids: Vec<_> = out
        .iter()
        .flat_map(|column| {
            column
                .cards
                .iter()
                .chain(&column.requested)
                .chain(&column.gated)
        })
        .filter_map(|card| card.id.parse::<TaskId>().ok())
        .collect();
    let links = source_links_for_ids(&*state.store, &ids).await?;
    // The "Standing job" chips: one batched read too.
    let jobs = standing_job_names(&*state.store, &ids).await?;
    for column in &mut out {
        apply_source_links(&mut column.cards, &links);
        apply_source_links(&mut column.requested, &links);
        apply_source_links(&mut column.gated, &links);
        apply_standing_jobs(&mut column.cards, &jobs);
        apply_standing_jobs(&mut column.requested, &jobs);
        apply_standing_jobs(&mut column.gated, &jobs);
    }
    Ok(out)
}

/// Caps `cards` (already in order) at `cap` unless `expand` names `key` or is `all`. Returns
/// the "Show N more" link, the "Show top N" link of an expanded column, and whether it is
/// expanded.
fn cap_cards(
    cards: &mut Vec<CardView>,
    key: &'static str,
    cap: usize,
    expand: &Expand,
    scope: Scope,
) -> (Option<MoreLink>, Option<MoreLink>, bool) {
    let total = cards.len();
    let expanded = expand.has(key);
    let link = |on: bool, hidden: usize| {
        let set = expand.with(key, on);
        MoreLink {
            hidden,
            href: board_href(scope, &set),
            hx: with_query("/ui/board/columns", scope, &set),
        }
    };
    let (mut more, mut fewer) = (None, None);
    if total > cap {
        if expanded {
            fewer = Some(link(false, total - cap));
        } else if !expand.all {
            cards.truncate(cap);
            more = Some(link(true, total - cap));
        }
    }
    (more, fewer, expanded)
}

/// What the Shipping column says when it holds no cards.
const SHIPPING_EMPTY: &str =
    "Nothing shipping. Work with a linked PR waits here until it is merged, released and deployed.";

/// The board-wide inputs of the Shipping column.
struct ShippingCtx<'a> {
    compact: bool,
    urgent: &'a HashSet<TaskId>,
    overlaps: &'a OverlapCounts,
    scope: Scope,
    cap: usize,
    expand: &'a Expand,
}

struct StageColumnsCtx<'a> {
    ctx: CardCtx,
    compact: bool,
    urgent: &'a HashSet<TaskId>,
    overlaps: &'a OverlapCounts,
    show_project: bool,
    all_settings: &'a crate::service::settings::AllEffective,
}

/// The delivery decoration of a single live card, as the board gives it: PR chip, and for a
/// delivering task its stage word and "waiting for".
/// Adds the automatic-approval chip to every card whose plan waits on the owner.
async fn decorate_plan_auto(
    store: &dyn Store,
    cards: &mut [CardView],
    now: OffsetDateTime,
) -> StoreResult<()> {
    let waiting: Vec<TaskId> = cards
        .iter()
        .filter(|c| c.aspect == "plan-submitted")
        .filter_map(|c| c.id.parse().ok())
        .collect();
    if waiting.is_empty() {
        return Ok(());
    }
    let mut chips = super::plan_auto::chips(store, &waiting, now).await?;
    for c in cards {
        if let Ok(id) = c.id.parse::<TaskId>() {
            c.plan_auto = chips.remove(&id);
        }
    }
    Ok(())
}

async fn decorate_one(state: &AppState, card: &mut CardView, task: &Task) -> StoreResult<()> {
    decorate_plan_auto(&*state.store, std::slice::from_mut(card), state.clock.now()).await?;
    // The whole stack, so a stuck stacked PR keeps its chip on a live refresh.
    let stack = state.store.task_prs(&[task.id]).await?;
    if !stack.is_empty() {
        let health = super::delivery::SourceHealth::of(state).await?;
        let known = super::delivery::merged_lineage(&*state.store, &stack).await?;
        let held_main_red = match crate::store::current_pr(&stack) {
            Some(pr) => {
                super::delivery::main_red_hold_active(
                    &*state.store,
                    &card.project.key,
                    pr,
                    state.clock.now(),
                )
                .await?
            }
            None => false,
        };
        card.pr = super::delivery::pr_chip_with_hold(
            &stack,
            task.delivery_stage,
            state.clock.now(),
            health.problem(task.project_id),
            &known,
            held_main_red,
        );
    }
    card.ship_chips = super::signals::ShipChips::of(
        &*state.store,
        task.id,
        task.delivery_stage,
        state.clock.now(),
    )
    .await?;
    super::signals::SubtaskVersions::of(&*state.store, &[task.id])
        .await?
        .apply(task.id, &mut card.ship_chips);
    // One delivery read for the stage word and the tag.
    let claimed = task.status == TaskStatus::Claimed && task.parent_id.is_none();
    let delivery = if task.status == TaskStatus::Delivering || claimed {
        state.store.get_project_delivery(task.project_id).await?
    } else {
        None
    };
    if task.status == TaskStatus::Delivering {
        let enabled = delivery.as_ref().map_or(&[][..], |d| d.stages.as_slice());
        if let Some((stage, waiting)) = stage_column(enabled, task.delivery_stage) {
            card.stage = Some(stage.label());
            card.waiting_for = waiting.then(|| stage.label());
        }
    }
    // The frame does not know the viewer's layout: the tag shows only in Shipping.
    let (removals, risks) = if task.status == TaskStatus::Delivering
        && delivery.as_ref().is_some_and(|d| d.github_enabled)
    {
        let host = crate::delivery::engine::github::github_host(&state.config.github.api_url);
        (
            super::delivery::snapshot_blockers(&*state.store, &host, &stack).await?,
            super::auto_merge::merge_risks(&*state.store, &host, [&stack[..]]).await?,
        )
    } else {
        (HashMap::new(), HashMap::new())
    };
    card.ship = ship_tag_one(task, delivery.as_ref(), &stack).map(|tag| {
        tag.with_snapshot_blockers(
            &stack,
            &removals,
            delivery.as_ref().is_some_and(|d| d.github_enabled),
            task.status,
        )
        .with_merge_risk(&stack, &risks)
    });
    if task.status == TaskStatus::Delivering
        && let Some(tag) = card.ship.take()
    {
        let no_releases = tag == ShipTag::WaitingRelease
            && crate::service::delivery::stuck::no_release_projects(
                &*state.store,
                state.clock.now(),
            )
            .await?
            .iter()
            .any(|p| p.project_id == task.project_id);
        card.ship = Some(tag.with_stuck(&stack, no_releases));
    }
    Ok(())
}

/// The ship tag of a card re-rendered alone, from its project's delivery settings and its
/// PR stack (`stack`): a delivering task's (a merge judged by the stack), or `PR open · agent
/// working` for a top-level claimed task with an open PR in a project with delivery stages
/// (`StageBoard` places the same tasks); `None` for any other.
fn ship_tag_one(
    task: &Task,
    delivery: Option<&crate::domain::ProjectDelivery>,
    stack: &[TaskPr],
) -> Option<ShipTag> {
    let enabled = delivery.map_or(&[][..], |d| d.stages.as_slice());
    if task.status == TaskStatus::Delivering {
        return Some(ShipTag::of(enabled, task.delivery_stage));
    }
    let claimed = task.status == TaskStatus::Claimed && task.parent_id.is_none();
    let open = crate::store::current_pr(stack)
        .is_some_and(|p| p.state == PrState::Open && p.merged_at.is_none());
    (claimed && open && !enabled.is_empty()).then_some(ShipTag::AgentWorking)
}

/// The empty sentence of a stage column: what it is waiting for next.
fn stage_empty_text(stage: DeliveryStage) -> &'static str {
    match stage {
        DeliveryStage::InPr => "Nothing waiting for merge",
        DeliveryStage::Merged => "Nothing waiting for release",
        DeliveryStage::Released | DeliveryStage::Deployed => "Nothing waiting for deploy",
    }
}

/// The delivery side of the board: which stage columns exist, and which `delivering` task
/// sits in which. A task is placed by its own project's stages (`column`). On a board
/// filtered to another project it spans, that column may be missing: the task then sits in
/// the board's nearest stage column below it, keeping its own stage word, or in Review.
struct StageBoard {
    store: std::sync::Arc<dyn Store>,
    now: OffsetDateTime,
    health: super::delivery::SourceHealth,
    /// The stage columns, in stage order: the project's enabled stages, or the union.
    stages: Vec<DeliveryStage>,
    /// Delivering tasks per stage column: the column, the task's own stage column, the task,
    /// and whether it is "waiting for" its own stage.
    placed: Vec<(DeliveryStage, DeliveryStage, Task, bool)>,
    /// Delivering tasks with no stage column on this board: their project has no enabled
    /// stage (should not happen), or the board shows none at or below theirs.
    stranded: Vec<Task>,
    /// Every delivering task shown, in the store's order, with its ship tag (by its own
    /// project's stages), then the claimed tasks with an open PR, for the single Shipping
    /// column.
    tagged: Vec<(Task, ShipTag)>,
    /// Top-level `claimed` tasks with an open linked PR, shown with the delivering work
    /// (Shipping, or the In PR column) instead of in Claimed. Board placement only.
    in_pr_claimed: HashSet<TaskId>,
    /// The projects whose delivery reads GitHub: their merge tags are judged by the PR rows.
    github: HashSet<ProjectId>,
    engine_host: String,
}

impl StageBoard {
    /// `stage_columns`: the board shows one column per stage (else the Shipping column).
    async fn load(state: &AppState, scope: Scope, stage_columns: bool) -> StoreResult<Self> {
        let (project, priority) = (scope.project, scope.priority);
        let deliveries = state.store.list_project_delivery().await?;
        let github: HashSet<ProjectId> = deliveries
            .iter()
            .filter(|d| d.github_enabled)
            .map(|d| d.project_id)
            .collect();
        let enabled: HashMap<ProjectId, Vec<DeliveryStage>> = deliveries
            .into_iter()
            .map(|d| (d.project_id, d.stages))
            .collect();
        let mut stages: Vec<DeliveryStage> = enabled
            .iter()
            .filter(|(id, _)| project.is_none_or(|p| p == **id))
            .flat_map(|(_, s)| s.iter().copied())
            .collect();
        stages.sort();
        stages.dedup();
        let delivering = state
            .store
            .list_tasks(&TaskFilter {
                project,
                priority,
                status: Some(TaskStatus::Delivering),
                ..TaskFilter::default()
            })
            .await?;
        let ids: HashSet<TaskId> = delivering.iter().map(|t| t.id).collect();
        let mut placed = Vec::new();
        let mut stranded = Vec::new();
        let mut tagged = Vec::new();
        for t in delivering {
            // A parent that follows its children shows once.
            if t.parent_id.is_some_and(|p| ids.contains(&p)) {
                continue;
            }
            let own = enabled.get(&t.project_id).map_or(&[][..], Vec::as_slice);
            tagged.push((t.clone(), ShipTag::of(own, t.delivery_stage)));
            let shown = stage_column(own, t.delivery_stage).and_then(|(stage, waiting)| {
                let column = stages.iter().copied().rfind(|s| *s <= stage)?;
                Some((column, stage, waiting))
            });
            match shown {
                Some((column, stage, waiting)) => placed.push((column, stage, t, waiting)),
                None => stranded.push(t),
            }
        }
        // Claimed tasks with an open PR (kept claimed through review rounds) are in PR in
        // all but status: they sit where a delivering task in PR would, when their project
        // has delivery stages and, with stage columns, the board has a column for them.
        let mut claimed = state
            .store
            .list_tasks(&TaskFilter {
                project,
                priority,
                status: Some(TaskStatus::Claimed),
                top_level: true,
                ..TaskFilter::default()
            })
            .await?;
        claimed.retain(|t| enabled.get(&t.project_id).is_some_and(|s| !s.is_empty()));
        let ids: Vec<TaskId> = claimed.iter().map(|t| t.id).collect();
        let open: HashSet<TaskId> = if ids.is_empty() {
            HashSet::new()
        } else {
            state
                .store
                .task_prs(&ids)
                .await?
                .into_iter()
                .filter(|p| p.state == PrState::Open && p.merged_at.is_none())
                .map(|p| p.task_id)
                .collect()
        };
        let mut in_pr_claimed = HashSet::new();
        for t in claimed.into_iter().filter(|t| open.contains(&t.id)) {
            let own = enabled.get(&t.project_id).map_or(&[][..], Vec::as_slice);
            if stage_columns {
                let shown =
                    stage_column(own, Some(DeliveryStage::InPr)).and_then(|(stage, waiting)| {
                        let column = stages.iter().copied().rfind(|s| *s <= stage)?;
                        Some((column, stage, waiting))
                    });
                if let Some((column, stage, waiting)) = shown {
                    in_pr_claimed.insert(t.id);
                    placed.push((column, stage, t, waiting));
                }
            } else {
                in_pr_claimed.insert(t.id);
                tagged.push((t, ShipTag::AgentWorking));
            }
        }
        Ok(Self {
            store: state.store.clone(),
            now: state.clock.now(),
            health: super::delivery::SourceHealth::of(state).await?,
            stages,
            placed,
            stranded,
            tagged,
            in_pr_claimed,
            github,
            engine_host: crate::delivery::engine::github::github_host(&state.config.github.api_url),
        })
    }

    /// The single Shipping column: every delivering task, capped like the status columns.
    /// The cards that need the human (waiting for its merge, or urgent mail in the thread)
    /// come first, then by `ShipTag::order` (ready to merge, a merge with a reason, a plain
    /// merge, then by stage), then by priority; ties keep the store's order. The PR rows are
    /// read once, before the ranking: they judge the merge tags and decorate the cards.
    /// `None` when the board has no stage column to replace and nothing delivering.
    async fn shipping(
        &self,
        labels: &mut Labels<'_>,
        ctx: CardCtx,
        board: ShippingCtx<'_>,
        all_settings: &crate::service::settings::AllEffective,
    ) -> StoreResult<Option<ColumnView>> {
        if self.stages.is_empty() && self.tagged.is_empty() {
            return Ok(None);
        }
        let mut ranked = Vec::with_capacity(self.tagged.len());
        let tasks: Vec<Task> = self.tagged.iter().map(|(t, _)| t.clone()).collect();
        labels
            .prefetch_children_with_settings(&tasks, Some(all_settings))
            .await?;
        let ids: Vec<TaskId> = tasks.iter().map(|t| t.id).collect();
        let rows = if ids.is_empty() {
            Vec::new()
        } else {
            self.store.task_prs(&ids).await?
        };
        let mut stacks: HashMap<TaskId, Vec<TaskPr>> = HashMap::new();
        for p in &rows {
            stacks.entry(p.task_id).or_default().push(p.clone());
        }
        let github_tasks: HashSet<TaskId> = self
            .tagged
            .iter()
            .filter(|(task, _)| self.github.contains(&task.project_id))
            .map(|(task, _)| task.id)
            .collect();
        let removal_rows: Vec<TaskPr> = rows
            .iter()
            .filter(|pr| github_tasks.contains(&pr.task_id))
            .cloned()
            .collect();
        let removals = if removal_rows.is_empty() {
            HashMap::new()
        } else {
            super::delivery::snapshot_blockers(&*self.store, &self.engine_host, &removal_rows)
                .await?
        };
        // The risk tier of each delivering GitHub task's current PR, in one read.
        let risks = super::auto_merge::merge_risks(
            &*self.store,
            &self.engine_host,
            self.tagged
                .iter()
                .filter(|(t, _)| t.status == TaskStatus::Delivering && github_tasks.contains(&t.id))
                .filter_map(|(t, _)| stacks.get(&t.id).map(Vec::as_slice)),
        )
        .await?;
        // The projects whose merged tasks wait on releases they never record: read only
        // when a task here waits for a release.
        let no_releases: HashSet<ProjectId> = if self
            .tagged
            .iter()
            .any(|(_, tag)| *tag == ShipTag::WaitingRelease)
        {
            crate::service::delivery::stuck::no_release_projects(&*self.store, self.now)
                .await?
                .into_iter()
                .map(|p| p.project_id)
                .collect()
        } else {
            HashSet::new()
        };
        for (t, tag) in &self.tagged {
            let mut c = card(labels, ctx, t).await?;
            c.stage = t.delivery_stage.map(|s| s.label());
            let stack = stacks.get(&t.id).map_or(&[][..], Vec::as_slice);
            let tag = tag
                .clone()
                .with_snapshot_blockers(
                    stack,
                    &removals,
                    self.github.contains(&t.project_id),
                    t.status,
                )
                .with_merge_risk(stack, &risks);
            let tag = if t.status == TaskStatus::Delivering {
                tag.with_stuck(stack, no_releases.contains(&t.project_id))
            } else {
                tag
            };
            c.compact = board.compact;
            c.urgent = board.urgent.contains(&t.id);
            c.overlaps = board.overlaps.of(t.id);
            c.same_code = board.overlaps.same_code(t.id);
            c.nudge = board.overlaps.nudge(t.id);
            c.fleet = board.overlaps.fleet(t.id);
            c.show_project = board.scope.project.is_none();
            let rank = (
                !(tag.needs_you() || c.urgent),
                tag.order(),
                Reverse(t.priority.rank()),
            );
            c.ship = Some(tag);
            ranked.push((rank, c));
        }
        // Stable: ties keep the store's order.
        ranked.sort_by_key(|(rank, _)| *rank);
        let mut cards: Vec<CardView> = ranked.into_iter().map(|(_, c)| c).collect();
        let total = cards.len();
        let (more, fewer, expanded) = cap_cards(
            &mut cards,
            "delivering",
            board.cap,
            board.expand,
            board.scope,
        );
        let shown: HashSet<String> = cards.iter().map(|c| c.id.clone()).collect();
        let rows = rows
            .into_iter()
            .filter(|p| shown.contains(&p.task_id.to_string()))
            .collect();
        self.decorate_with(&mut cards, rows).await?;
        Ok(Some(ColumnView {
            status: "delivering",
            stage: None,
            shipping: true,
            empty_text: SHIPPING_EMPTY,
            label: "Shipping",
            cards,
            total,
            expanded,
            cap: board.cap,
            more,
            fewer,
            requested: Vec::new(),
            gated: Vec::new(),
            gated_total: 0,
            gated_more: None,
            gated_fewer: None,
            gated_expanded: false,
            done: None,
        }))
    }

    /// One column per stage, uncapped, highest priority first (`compact`, `urgent` and
    /// `show_project` as on the status columns).
    async fn columns(
        &self,
        labels: &mut Labels<'_>,
        options: StageColumnsCtx<'_>,
    ) -> StoreResult<Vec<ColumnView>> {
        let StageColumnsCtx {
            ctx,
            compact,
            urgent,
            overlaps,
            show_project,
            all_settings,
        } = options;
        let mut out = Vec::with_capacity(self.stages.len());
        let tasks: Vec<Task> = self.placed.iter().map(|p| p.2.clone()).collect();
        labels
            .prefetch_children_with_settings(&tasks, Some(all_settings))
            .await?;
        for stage in &self.stages {
            let mut cards = Vec::new();
            let mut here: Vec<_> = self.placed.iter().filter(|p| p.0 == *stage).collect();
            // Highest priority first; ties keep the store's order.
            here.sort_by_key(|(_, _, t, _)| Reverse(t.priority.rank()));
            for (_, own, t, waiting) in here {
                let mut c = card(labels, ctx, t).await?;
                c.stage = Some(own.label());
                c.waiting_for = waiting.then(|| own.label());
                c.compact = compact;
                c.urgent = urgent.contains(&t.id);
                c.overlaps = overlaps.of(t.id);
                c.same_code = overlaps.same_code(t.id);
                c.nudge = overlaps.nudge(t.id);
                c.fleet = overlaps.fleet(t.id);
                c.show_project = show_project;
                cards.push(c);
            }
            self.decorate(&mut cards).await?;
            out.push(ColumnView {
                status: "delivering",
                stage: Some(stage.as_str()),
                shipping: false,
                empty_text: stage_empty_text(*stage),
                label: stage.label(),
                total: cards.len(),
                cap: cards.len(),
                cards,
                expanded: false,
                more: None,
                fewer: None,
                done: None,
                requested: Vec::new(),
                gated: Vec::new(),
                gated_total: 0,
                gated_more: None,
                gated_fewer: None,
                gated_expanded: false,
            });
        }
        Ok(out)
    }

    /// Adds the PR chip to every card, with one batch lookup.
    async fn decorate(&self, cards: &mut [CardView]) -> StoreResult<()> {
        let ids: Vec<TaskId> = cards.iter().filter_map(|c| c.id.parse().ok()).collect();
        if ids.is_empty() {
            return Ok(());
        }
        let rows = self.store.task_prs(&ids).await?;
        self.decorate_with(cards, rows).await
    }

    /// `decorate` from `rows`, the cards' `task_prs` already read.
    async fn decorate_with(&self, cards: &mut [CardView], rows: Vec<TaskPr>) -> StoreResult<()> {
        let ids: Vec<TaskId> = cards.iter().filter_map(|c| c.id.parse().ok()).collect();
        if ids.is_empty() {
            return Ok(());
        }
        // A card shows its task's current PR (`current_pr`), and a stall reads its whole
        // stack (`stack_stall`).
        let known = super::delivery::merged_lineage(&*self.store, &rows).await?;
        let mut stacks: HashMap<TaskId, Vec<TaskPr>> = HashMap::new();
        for p in rows {
            stacks.entry(p.task_id).or_default().push(p);
        }
        let subtasks = super::signals::SubtaskVersions::of(&*self.store, &ids).await?;
        // The engine marks of every card's current PR that may hold on a red main, in one
        // read (not one per card).
        let mark_keys: Vec<crate::store::PrKey> = cards
            .iter()
            .filter_map(|c| {
                let stack = stacks.get(&c.id.parse::<TaskId>().ok()?)?;
                super::delivery::main_red_key(&c.project.key, crate::store::current_pr(stack)?)
            })
            .collect();
        // Every card's ship chips in at most two reads (not two per card).
        let shipping: Vec<(TaskId, Option<crate::domain::DeliveryStage>)> = cards
            .iter()
            .filter_map(|c| Some((c.id.parse::<TaskId>().ok()?, c.delivery_stage)))
            .collect();
        let mut ships =
            super::signals::ShipChips::of_many(&*self.store, &shipping, self.now).await?;
        let marks = if mark_keys.is_empty() {
            Vec::new()
        } else {
            self.store.engine_marks_of(&mark_keys).await?
        };
        for c in cards.iter_mut() {
            let Ok(id) = c.id.parse::<TaskId>() else {
                continue;
            };
            c.ship_chips = ships.remove(&id).unwrap_or_default();
            subtasks.apply(id, &mut c.ship_chips);
            if let Some(stack) = stacks.get(&id) {
                let held_main_red = crate::store::current_pr(stack)
                    .and_then(|pr| {
                        super::delivery::main_red_key(&c.project.key, pr)
                            .zip(pr.head_sha.as_deref())
                    })
                    .is_some_and(|(key, head)| {
                        let own: Vec<crate::store::EngineMark> =
                            marks.iter().filter(|m| m.key == key).cloned().collect();
                        super::delivery::main_red_hold_in(&own, head, self.now)
                    });
                c.pr = super::delivery::pr_chip_with_hold(
                    stack,
                    c.delivery_stage,
                    self.now,
                    self.health.problem(c.project_id),
                    &known,
                    held_main_red,
                );
            }
        }
        decorate_plan_auto(&*self.store, cards, self.now).await
    }
}

pub async fn board(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    headers: HeaderMap,
    Query(mut q): Query<BoardQuery>,
) -> UiResult<Response> {
    q.project = super::nav::scoped_project(&state, &session, q.project.take()).await?;
    let filter = board_filter(&*state.store, &q).await?;
    let mut labels = Labels::load(&*state.store).await?;
    // Every card names its owner: every live agent in one read, not one per card.
    labels.prefetch_agents().await?;
    let filter_id = filter.as_ref().map(|p| p.id);
    let scope = Scope {
        project: filter_id,
        priority: board_priority(&q)?,
        all: super::nav::explicit_all(q.project.as_deref()),
    };
    let expand = Expand::parse(q.expand.as_deref());
    let compact = compact(&state, &headers).await;
    // Before the columns read the live reservations that Needs you may reuse.
    let stamp = super::transport::stamp(&state);
    let columns = columns(&state, &mut labels, scope, &expand, compact).await?;
    let density_href = |set: &str| {
        let base = with_query("/ui/board/density", scope, &expand.statuses);
        let sep = if base.contains('?') { '&' } else { '?' };
        format!("{base}{sep}set={set}")
    };
    // A boosted navigation shows the page without waiting for Needs you: the strip loads
    // itself next (and the top bar it would count for is kept).
    // A full page takes the top bar and the strip from the shared counts.
    let (shell, strip) = if session.partial {
        (Shell::content_only(&session, Nav::Board), None)
    } else {
        // Needs you reuses the columns' live reservations read.
        let snap =
            super::transport::snapshot_with(&state, labels.take_live().map(|l| (stamp, l))).await?;
        (
            Shell::with_pulse(&session, Nav::Board, snap.pulse.clone()),
            Some(snap.strip.clone()),
        )
    };
    let chip = autonomy_chip(&state, filter_id).await?;
    let projects = project_options(&labels, filter_id);
    let recent = recent_projects(&state, &shell, labels.projects.values()).await?;
    let new_task_picker = picker_over(
        ProjectPicker::new("new-project", "project", "Lead project")
            .required()
            .recent(recent.clone()),
        &projects,
    );
    let new_task_dialog_picker = picker_over(
        ProjectPicker::new("new-project-dialog", "project", "Lead project")
            .required()
            .recent(recent),
        &projects,
    );
    let page = BoardPage {
        shell,
        projects,
        new_task_picker,
        new_task_dialog_picker,
        filter: filter.map(|p| p.id.to_string()),
        priority_links: priority_links(scope),
        columns_href: with_query("/ui/board/columns", scope, &[]),
        columns,
        strip,
        ack_back: board_href(scope, &[]),
        compact,
        detailed_href: density_href("detailed"),
        compact_href: density_href("compact"),
        autonomy_chip: chip,
    }
    .render()?;
    Ok(Html(page.replace(CSRF_PLACEHOLDER, &session.csrf)).into_response())
}

pub async fn board_columns(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    headers: HeaderMap,
    Query(q): Query<BoardQuery>,
) -> UiResult<Response> {
    let scope = Scope {
        project: board_filter(&*state.store, &q).await?.map(|p| p.id),
        priority: board_priority(&q)?,
        all: super::nav::explicit_all(q.project.as_deref()),
    };
    let expand = Expand::parse(q.expand.as_deref());
    let compact = compact(&state, &headers).await;
    let key = super::BoardFragmentKey {
        generation: state.bus.generation(),
        time_bucket: state.clock.now().unix_timestamp() / 30,
        project: scope.project.map(|id| id.to_string()),
        priority: scope.priority.map(|priority| priority.to_string()),
        expanded_all: expand.all,
        expanded: expand.statuses.join(","),
        compact,
        all_projects: scope.all,
    };
    let fragment = state
        .ui
        .board_fragments
        .get_or_render(key, || async {
            let mut labels = Labels::load(&*state.store).await?;
            // Every card names its owner and a follow-up's holder: every live agent in one read.
            labels.prefetch_agents().await?;
            let columns = columns(&state, &mut labels, scope, &expand, compact).await?;
            ColumnsFragment {
                csrf: Some(CSRF_PLACEHOLDER.to_string()),
                columns,
                ack_back: board_href(scope, &[]),
            }
            .render()
            .map_err(UiError::from)
        })
        .await?;
    Ok(Html(fragment.replace(CSRF_PLACEHOLDER, &session.csrf)).into_response())
}

// ---------------------------------------------------------------- children

pub struct ChildView {
    pub status: &'static str,
    pub project: ProjectLabel,
    pub title: String,
    pub owner: Option<String>,
}

#[derive(Template)]
#[template(path = "_children.html")]
struct ChildrenFragment {
    children: Vec<ChildView>,
}

pub async fn children(State(state): State<AppState>, Path(id): Path<String>) -> UiResult<Response> {
    let id: TaskId = id.parse().map_err(|_| UiError::NotFound("No such task."))?;
    if state.store.get_task(id).await?.is_none() {
        return Err(UiError::NotFound("No such task."));
    }
    let tasks = state
        .store
        .list_tasks(&TaskFilter {
            parent: Some(id),
            ..TaskFilter::default()
        })
        .await?;
    let mut labels = Labels::load(&*state.store).await?;
    let mut children = Vec::with_capacity(tasks.len());
    for t in tasks {
        let owner = match t.owner_agent_id {
            Some(a) => Some(labels.agent_label(a).await?),
            None => None,
        };
        children.push(ChildView {
            status: t.status.as_str(),
            project: labels.project(t.project_id),
            title: t.title,
            owner,
        });
    }
    html(&ChildrenFragment { children })
}

/// "12s ago", "5m ago", "3h ago", "2d ago".
pub(super) fn ago(now: OffsetDateTime, t: OffsetDateTime) -> String {
    let secs = (now - t).whole_seconds().max(0);
    match secs {
        s if s < 60 => format!("{s}s ago"),
        s if s < 3600 => format!("{}m ago", s / 60),
        s if s < 86_400 => format!("{}h ago", s / 3600),
        s => format!("{}d ago", s / 86_400),
    }
}

// ---------------------------------------------------------------- pulse

/// The top bar's live state: agents with a live session, blocked tasks (at any depth, the
/// same tasks the board's Blocked column shows) and how many "Needs you" cards there are.
#[derive(Clone)]
pub struct Pulse {
    pub live: usize,
    pub blocked: usize,
    pub need: usize,
    /// Agents' chat messages to the human not read yet (the Chat tab's count).
    pub chat_unread: u64,
    /// Tasks in the backlog, across all projects (the Backlog tab's quiet count).
    pub backlog: u64,
    /// The wake-up kill switch is on.
    pub wake_paused: bool,
    /// Autonomy is on and held in at least one project.
    pub autonomy_held: bool,
    /// Each project with autonomy on: its chip in words ("Autonomy: pick up", "Autonomy
    /// held · quiet hours") and whether it is held (Home's Projects and Stuck read these).
    pub autonomy: Vec<(ProjectId, String, bool)>,
    /// The owner's `ui.theme` (`light`, `dark` or `system`), set on every signed-in page
    /// with the top bar.
    pub theme: &'static str,
    /// Every project, by name, for the top bar's scope picker and the palette.
    pub projects: Vec<ScopeProject>,
    /// The five projects with the newest persisted activity, for the top bar quick switches.
    pub quick_projects: Vec<ScopeProject>,
}

/// One project the scope picker offers.
#[derive(Clone)]
pub struct ScopeProject {
    pub id: ProjectId,
    pub key: String,
    pub name: String,
    /// Not hidden and not a repository no installation can see (`Project::listed`): the
    /// picker and the quick switches offer only these, plus the current scope.
    pub listed: bool,
}

/// Every project in `labels`, by name then key.
pub(super) fn scope_projects(labels: &Labels<'_>) -> Vec<ScopeProject> {
    let mut all: Vec<ScopeProject> = labels
        .projects
        .values()
        .map(|p| ScopeProject {
            id: p.id,
            key: p.key.clone(),
            name: p.display_name.clone(),
            listed: p.listed(),
        })
        .collect();
    all.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.key.cmp(&b.key)));
    all
}

/// The five active projects, newest task/message/PR snapshot first; ties use project name.
fn quick_scope_projects(
    projects: &[ScopeProject],
    activity: &[crate::store::ProjectActivity],
) -> Vec<ScopeProject> {
    let times: HashMap<ProjectId, OffsetDateTime> = activity
        .iter()
        .filter_map(|a| a.latest_at.map(|at| (a.project_id, at)))
        .collect();
    let mut active: Vec<_> = projects
        .iter()
        .filter(|p| p.listed)
        .filter_map(|p| times.get(&p.id).map(|at| (p, at)))
        .collect();
    active.sort_by(|(a, at), (b, bt)| {
        bt.cmp(at)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.key.cmp(&b.key))
    });
    active.into_iter().take(5).map(|(p, _)| p.clone()).collect()
}

/// The top bar's counts: the shared snapshot while it is current, else computed (and kept
/// for the next request, `transport::snapshot`).
pub async fn pulse_counts(state: &AppState) -> UiResult<Pulse> {
    Ok(super::transport::snapshot(state).await?.pulse.clone())
}

/// `pulse_counts` for a page that already loaded Needs you (`need` cards) with `labels`, so
/// the top bar does not build it again.
pub(super) async fn pulse_with(
    state: &AppState,
    labels: &mut Labels<'_>,
    need: usize,
    chat_unread: u64,
) -> StoreResult<Pulse> {
    let live_since = state.clock.now() - state.config.presence_stale;
    let live: HashSet<AgentId> = state
        .store
        .list_live_sessions(live_since)
        .await?
        .iter()
        .map(|(a, _)| a.id)
        .collect();
    let blocked = labels.tasks_in(TaskStatus::Blocked).await?.len();
    // One indexed COUNT per snapshot (`tasks_scope_status`), shared by every tab.
    let backlog = state
        .store
        .count_tasks(&TaskFilter {
            status: Some(TaskStatus::Backlog),
            ..TaskFilter::default()
        })
        .await?;
    let snap = state.autonomy.current_snapshot().await?;
    let autonomy: Vec<(ProjectId, String, bool)> = snap
        .projects
        .iter()
        .map(|c| (c.project, c.chip.clone(), c.held))
        .collect();
    let projects = scope_projects(labels);
    let activity = labels.store.project_activity().await?;
    Ok(Pulse {
        live: live.len(),
        blocked,
        need,
        chat_unread,
        backlog,
        wake_paused: state.store.server_settings().await?.wake_paused,
        autonomy_held: autonomy.iter().any(|(_, _, held)| *held),
        autonomy,
        theme: settings::effective_or_defaults(&*state.store, None)
            .await
            .theme(),
        quick_projects: quick_scope_projects(&projects, &activity),
        projects,
    })
}

/// The top bar's counts for its live re-fetch, with the Needs you tab's count swapped in out
/// of band (`oob`), so the tab follows the same refresh.
#[derive(Template)]
#[template(path = "_pulse_live.html")]
pub(super) struct PulseFragment {
    pub(super) p: Pulse,
    pub(super) oob: bool,
}

/// The top bar's counts alone (`#pulse`'s content), for an item action's out-of-band update.
#[derive(Template)]
#[template(path = "_pulse_counts.html")]
pub(super) struct PulseCounts {
    pub(super) p: Pulse,
}

pub async fn pulse(State(state): State<AppState>) -> UiResult<Response> {
    html(&PulseFragment {
        p: pulse_counts(&state).await?,
        oob: true,
    })
}

// ---------------------------------------------------------------- live frames

/// Data for frames that only trigger a re-fetch. Browsers drop SSE events whose data is
/// empty, so it must not be.
pub(crate) const PING: &str = "1";

/// `(event name, data)` pairs for the UI stream; see `super::live`.
pub type Frames = Vec<(String, String)>;

/// What every page should re-fetch after missed events. (A task page re-fetches on its
/// own `detail-<id>` frames only; after a lag it catches up on the next change.)
pub fn refresh_frames() -> Frames {
    vec![
        ("board".into(), PING.into()),
        ("overview".into(), PING.into()),
        ("inbox".into(), PING.into()),
    ]
}

/// The frames one bus event produces. A lookup failure degrades to a full refresh.
pub async fn live_frames(state: &AppState, event: &Event) -> Frames {
    match task_frames(state, event).await {
        Ok(frames) => frames,
        Err(e) => {
            eprintln!("axl: ui live update failed: {e}");
            refresh_frames()
        }
    }
}

/// Whether message `id` is urgent mail in a task's thread (what the board ranks first).
async fn urgent_in_thread(state: &AppState, id: crate::domain::MessageId) -> UiResult<bool> {
    Ok(state
        .store
        .get_message(id)
        .await?
        .is_some_and(|m| m.task_id.is_some() && m.importance == Importance::Urgent))
}

async fn task_frames(state: &AppState, event: &Event) -> UiResult<Frames> {
    let (id, kind) = match *event {
        Event::TaskChanged { id, kind, .. } => (id, kind),
        Event::HumanArchived { ref archived } => {
            let mut frames = vec![
                ("inbox".to_string(), PING.to_string()),
                ("overview".into(), PING.into()),
            ];
            // Urgent thread mail ranks its card first; once archived the board re-ranks.
            for id in archived {
                if urgent_in_thread(state, *id).await? {
                    frames.push(("board".into(), PING.into()));
                    break;
                }
            }
            return Ok(frames);
        }
        // The tokens page lists pending enrollments next to the tokens they mint.
        Event::EnrollmentChanged { .. } => {
            return Ok(vec![("tokens".to_string(), PING.to_string())]);
        }
        // The needs-you panel (and the pulse) re-fetch on `overview`; a request may also have
        // changed a card's column.
        Event::RequestCreated { .. } | Event::RequestDecided { .. } => {
            return Ok(vec![
                ("overview".to_string(), PING.to_string()),
                ("board".into(), PING.into()),
            ]);
        }
        // A handoff changed: the agent rows and the Needs you cards re-read, and its own
        // page re-renders.
        Event::HandoffChanged { handoff, .. } => {
            return Ok(vec![
                ("overview".to_string(), PING.to_string()),
                (format!("handoff-{handoff}"), PING.to_string()),
            ]);
        }
        Event::EngineCandidates { ref refresh, .. } => {
            return Ok(refresh
                .iter()
                .map(|task| (format!("detail-{task}"), PING.to_string()))
                .collect());
        }
        // A wake reached a session or its turn settled: an open chat re-reads the agent's
        // state.
        Event::WakeResult { .. } | Event::WakeSettled { .. } => {
            return Ok(vec![("chat".to_string(), PING.to_string())]);
        }
        // Wake prompts are for the bridge and the wake log, not a page.
        Event::WakeRequested { .. }
        | Event::AutonomyWakeRequested { .. }
        | Event::WakeCancelled { .. }
        | Event::ResetRequested { .. }
        | Event::EngineNudge { .. }
        | Event::Lagged { .. } => {
            return Ok(Vec::new());
        }
        // A setting changed: the settings page redirects after its own write, and the
        // pages that read a setting pick it up on their next render. Autonomy's mode also
        // shows on every page (the shell's "Autonomy off" banner), so it re-reads at once.
        Event::SettingsChanged { ref key, .. } if key == "work.autonomy" => {
            return Ok(vec![("overview".to_string(), PING.to_string())]);
        }
        Event::SettingsChanged { .. } => return Ok(Vec::new()),
        // The Engine page's Health tab re-reads.
        Event::EngineActivity { .. } => {
            return Ok(vec![("engine".to_string(), PING.to_string())]);
        }
        // Tasks, messages and agents changed project: every view re-reads.
        Event::ProjectMerged { .. } => return Ok(refresh_frames()),
        // Projects were imported, hidden or shown, or stopped (or started again) being
        // visible to an installation: the top bar's scope controls re-fetch theirs
        // (`/ui/scope/controls`, per viewer: the pulse frame carries only counts), and Home
        // and the projects views re-read.
        // Autonomy's status snapshot changed: the board's chip and cards (nudge chips) and
        // Home re-read; the top bar and Needs you follow through the pulse.
        Event::AutonomyStatusChanged { snapshot_at } => {
            // Published by another process: read its row, not the snapshot held here.
            state.autonomy.seen_published(snapshot_at);
            return Ok(vec![
                ("board".to_string(), PING.to_string()),
                ("overview".into(), PING.into()),
            ]);
        }
        // A rank changed: open Queues re-read (they refresh on the board's frame).
        Event::QueueRanked { .. } => return Ok(vec![("board".to_string(), PING.to_string())]),
        // Node hints; the UI's fleet views (phase 2, PR 3) poll while a run is live.
        Event::FleetHint { .. } => return Ok(Vec::new()),
        Event::ProjectsChanged { .. } => {
            return Ok(vec![
                ("scope".to_string(), PING.to_string()),
                ("overview".into(), PING.into()),
                ("projects".into(), PING.into()),
            ]);
        }
        // The banner, the projects page's health line and the cards' stalled chips.
        Event::DeliveryHealthChanged { .. } => {
            return Ok(vec![
                ("delivery-health".to_string(), PING.to_string()),
                ("board".into(), PING.into()),
            ]);
        }
        Event::MessageCreated { id, to, .. } => {
            let mut frames = vec![("inbox".to_string(), PING.to_string())];
            if let Address::Task(t) = to {
                frames.push((format!("detail-{t}"), PING.into()));
                if urgent_in_thread(state, id).await? {
                    frames.push(("board".into(), PING.into()));
                }
            }
            frames.push(("overview".into(), PING.into()));
            return Ok(frames);
        }
    };
    // The card on the board is the task's top-level ancestor; the task page of the task and
    // of every ancestor (their children lists) re-fetch.
    let mut root = state
        .store
        .get_task(id)
        .await?
        .ok_or(UiError::NotFound("task"))?;
    let mut frames = vec![(format!("detail-{id}"), PING.to_string())];
    for _ in 0..MAX_DEPTH {
        let Some(parent) = root.parent_id else { break };
        root = state
            .store
            .get_task(parent)
            .await?
            .ok_or(UiError::NotFound("task"))?;
        frames.push((format!("detail-{parent}"), PING.into()));
    }
    // Subtasks have cards of their own while blocked or in review, so any status change may
    // move a card between columns.
    if kind != crate::domain::TaskEventKind::Edited {
        frames.push(("board".into(), PING.into()));
    }
    let mut labels = Labels::load(&*state.store).await?;
    labels
        .prefetch_children(std::slice::from_ref(&root))
        .await?;
    let ctx = CardCtx::of(state);
    let mut card = card(&mut labels, ctx, &root).await?;
    card.blocked_by = blocked_by_one(&*state.store, &root).await?;
    let marks = OverlapCounts::with_nudges(state, Some(root.project_id), ctx.now).await?;
    card.overlaps = marks.of(root.id);
    card.same_code = marks.same_code(root.id);
    card.nudge = marks.nudge(root.id);
    card.fleet = marks.fleet(root.id);
    decorate_one(state, &mut card, &root).await?;
    // SSE data must be one line per `data:` field; HTML does not care about the newlines.
    let html = CardFragment { card }.render()?.replace(['\r', '\n'], " ");
    frames.push((format!("task-{}", root.id), html));
    frames.push(("overview".into(), PING.into()));
    Ok(frames)
}

#[cfg(test)]
mod tests {
    use super::{ShipTag, ago};
    use crate::service::delivery::readiness::{Blocker, MergeReason, RemovedFromQueue};
    use time::Duration;
    use time::macros::datetime;

    #[test]
    fn ago_picks_the_largest_unit() {
        let now = datetime!(2026-11-27 9:00 UTC);
        assert_eq!(ago(now, now), "0s ago");
        assert_eq!(ago(now, now - Duration::seconds(59)), "59s ago");
        assert_eq!(ago(now, now - Duration::minutes(5)), "5m ago");
        assert_eq!(ago(now, now - Duration::hours(3)), "3h ago");
        assert_eq!(ago(now, now - Duration::days(2)), "2d ago");
        assert_eq!(ago(now, now + Duration::seconds(5)), "0s ago");
    }

    #[test]
    fn a_queue_removal_without_details_has_no_trailing_separator() {
        let tag = ShipTag::RemovedFromQueue(MergeReason {
            blocker: Blocker::RemovedFromQueue(RemovedFromQueue {
                reason: None,
                at: datetime!(2026-11-27 9:00 UTC),
                failed_jobs: Vec::new(),
                failed_test: None,
                failed_lower_pr: None,
            }),
            other_pr: None,
        });
        assert_eq!(tag.text(), "Removed from queue");
    }

    #[test]
    fn a_stacked_queue_removal_names_the_removed_pull_request() {
        let tag = ShipTag::RemovedFromQueue(MergeReason {
            blocker: Blocker::RemovedFromQueue(RemovedFromQueue {
                reason: None,
                at: datetime!(2026-11-27 9:00 UTC),
                failed_jobs: Vec::new(),
                failed_test: None,
                failed_lower_pr: None,
            }),
            other_pr: Some(80),
        });

        assert_eq!(tag.text(), "Removed from queue · PR #80");
        assert!(
            tag.tip()
                .contains("PR #80 was removed from the merge queue")
        );
    }
}
