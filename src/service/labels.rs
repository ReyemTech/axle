//! Project and agent labels, cached for one read: what the UI's pages and the Needs you
//! cards (`service::needs`) name projects, agents and tasks by.

use std::collections::{HashMap, HashSet};

use serde_json::Value;
use time::OffsetDateTime;

use crate::domain::{
    Actor, Address, Agent, AgentId, Project, ProjectId, SessionId, Task, TaskEvent, TaskEventKind,
    TaskId, TaskPr, TaskStatus,
};
use crate::store::{Store, StoreResult, TaskFilter};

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
pub(crate) fn line_colours<'p>(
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
pub(crate) struct Labels<'a> {
    pub(crate) store: &'a dyn Store,
    pub(crate) projects: HashMap<ProjectId, Project>,
    pub(crate) lines: HashMap<ProjectId, u8>,
    pub(crate) agents: HashMap<AgentId, Option<Agent>>,
    /// Task titles, fetched once per render.
    pub(crate) task_titles: HashMap<TaskId, Option<String>>,
    /// Sessions' last heartbeats (`None`: no such session), fetched once per render: many
    /// cards share an owner session.
    pub(crate) heartbeats: HashMap<SessionId, Option<OffsetDateTime>>,
    /// `tasks_in`'s reads.
    pub(crate) by_status: HashMap<TaskStatus, Vec<Task>>,
    /// Each prefetched task's children (`prefetch_children`).
    pub(crate) children: HashMap<TaskId, Vec<Task>>,
    /// `task_prs`'s reads: each task's PRs in stack order (empty: none).
    pub(crate) prs: HashMap<TaskId, Vec<crate::domain::TaskPr>>,
    /// Claimed-card spec waits, prefetched for each card group.
    pub(crate) spec_waits: HashMap<TaskId, Option<String>>,
    /// Set by `only`: `tasks_in` reads just these tasks, one at a time (building one Needs
    /// you card, not the whole list).
    pub(crate) only: Option<Vec<TaskId>>,
    /// The `only` tasks, read once.
    pub(crate) only_read: Option<Vec<Task>>,
    /// Every project's live reservations, read once per render: the board's overlap chips
    /// and Needs you's PR overlap cards share them.
    pub(crate) live: Option<Vec<crate::store::LiveReservation>>,
}

impl<'a> Labels<'a> {
    pub(crate) async fn load(store: &'a dyn Store) -> StoreResult<Self> {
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
    pub(crate) fn with_live(mut self, live: Option<Vec<crate::store::LiveReservation>>) -> Self {
        self.live = live;
        self
    }

    /// Hands this render's live reservations read (if it made one) to another render.
    pub(crate) fn take_live(&mut self) -> Option<Vec<crate::store::LiveReservation>> {
        self.live.take()
    }

    /// Every project's live reservations, read once per render.
    pub(crate) async fn live_reservations(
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
    pub(crate) fn only(mut self, ids: Vec<TaskId>) -> Self {
        self.only = Some(ids);
        self
    }

    /// Whether a task belongs in this render: always, unless narrowed by `only`.
    pub(crate) fn wants(&self, id: TaskId) -> bool {
        self.only.as_ref().is_none_or(|ids| ids.contains(&id))
    }

    /// Reads the titles of `ids` not read yet, together (`task_title` then answers from
    /// the cache).
    pub(crate) async fn prefetch_titles(&mut self, ids: &[TaskId]) -> StoreResult<()> {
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
    pub(crate) async fn tasks_in(&mut self, status: TaskStatus) -> StoreResult<Vec<Task>> {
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
    pub(crate) async fn task_prs(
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
    pub(crate) async fn prefetch_children(&mut self, tasks: &[Task]) -> StoreResult<()> {
        self.prefetch_children_with_settings(tasks, None).await
    }

    pub(crate) async fn prefetch_children_with_settings(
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
        let waits = specs_waits(self.store, &missing, &prs, settings).await?;
        self.spec_waits.extend(waits);
        Ok(())
    }

    /// `task`'s children when already read (`prefetch_children`), else none: a card's
    /// siblings, which must not cost a read per card.
    pub(crate) fn cached_children(&self, task: TaskId) -> &[Task] {
        self.children.get(&task).map_or(&[], Vec::as_slice)
    }

    /// `task`'s children, oldest first: prefetched, else read now.
    pub(crate) async fn children(&mut self, task: TaskId) -> StoreResult<Vec<Task>> {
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
    pub(crate) async fn heartbeat(&mut self, id: SessionId) -> StoreResult<Option<OffsetDateTime>> {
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
    pub(crate) async fn task_title(&mut self, id: TaskId) -> StoreResult<Option<String>> {
        if !self.task_titles.contains_key(&id) {
            let title = self.store.get_task(id).await?.map(|t| t.title);
            self.task_titles.insert(id, title);
        }
        Ok(self.task_titles[&id].clone())
    }

    pub(crate) fn project(&self, id: ProjectId) -> ProjectLabel {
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
    pub(crate) fn know_agent(&mut self, agent: &Agent) {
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
    pub(crate) async fn agent_parts(&mut self, id: AgentId) -> StoreResult<(String, String)> {
        Ok(self
            .agent(id)
            .await?
            .map(|a| (a.harness.clone(), a.host.clone()))
            .unwrap_or_default())
    }

    /// Every live agent read in one call into the cache, so a render that labels many
    /// agents (Needs you's cards) does not read them one by one. A merged agent's id is not
    /// among them and is still read on its own (to its survivor).
    pub(crate) async fn prefetch_agents(&mut self) -> StoreResult<()> {
        for a in self.store.list_agents(u32::MAX).await? {
            self.agents.entry(a.id).or_insert(Some(a));
        }
        Ok(())
    }

    /// `harness@host`, like `claude-code@mac`.
    pub(crate) async fn agent_label(&mut self, id: AgentId) -> StoreResult<String> {
        Ok(match self.agent(id).await? {
            Some(a) => format!("{}@{}", a.harness, a.host),
            None => "unknown agent".into(),
        })
    }

    /// An agent's label, or `you` for the human.
    pub(crate) async fn actor_label(&mut self, actor: Actor) -> StoreResult<String> {
        match actor {
            Actor::Agent(a, _) => self.agent_label(a).await,
            Actor::Human => Ok("you".into()),
        }
    }

    /// Sessionless `axl check` events are stored without a session actor. Keep their
    /// machine provenance visible instead of making the human appear to have run them.
    pub(crate) async fn task_event_actor_label(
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
    pub(crate) async fn address_label(&mut self, to: Address) -> StoreResult<String> {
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

/// Batch the board's spec waits for claimed cards with open PRs.
async fn specs_waits(
    store: &dyn crate::store::Store,
    tasks: &[Task],
    prs: &[TaskPr],
    settings: &crate::service::settings::AllEffective,
) -> StoreResult<HashMap<TaskId, Option<String>>> {
    let mut result: HashMap<TaskId, Option<String>> = tasks
        .iter()
        .filter(|task| task.status == TaskStatus::Claimed)
        .map(|task| (task.id, None))
        .collect();
    let mut prs_by_task: HashMap<TaskId, Vec<TaskPr>> = HashMap::new();
    for pr in prs {
        prs_by_task.entry(pr.task_id).or_default().push(pr.clone());
    }
    let heads: HashMap<TaskId, String> = tasks
        .iter()
        .filter(|task| {
            task.status == TaskStatus::Claimed
                && settings.get(Some(task.project_id)).auto_complete()
        })
        .filter_map(|task| {
            let pr = crate::store::current_pr(prs_by_task.get(&task.id)?)?;
            (pr.state == crate::domain::PrState::Open)
                .then_some(pr.head_sha.as_deref())
                .flatten()
                .map(|head| (task.id, head.trim().to_ascii_lowercase()))
        })
        .collect();
    if heads.is_empty() {
        return Ok(result);
    }

    let ids: Vec<TaskId> = heads.keys().copied().collect();
    // What `specs::approved` reads: the plans, their approvals and approved spec changes.
    let mut events = Vec::new();
    for kind in [
        TaskEventKind::PlanSubmitted,
        TaskEventKind::PlanApproved,
        TaskEventKind::SpecChangeProposed,
        TaskEventKind::SpecChangeApproved,
    ] {
        events.extend(store.task_events_of_kind(&ids, kind).await?);
    }
    events.sort_by_key(|event| (event.task_id, event.at, event.id));
    let checks = store
        .task_events_of_kind(&ids, TaskEventKind::Checked)
        .await?;

    for (task, head) in heads {
        let task_events: Vec<TaskEvent> = events
            .iter()
            .filter(|event| event.task_id == task)
            .cloned()
            .collect();
        let approved = crate::service::specs::approved(&task_events)
            .map(crate::service::specs::of)
            .unwrap_or_default();
        if approved.is_empty() {
            continue;
        }
        let check = checks
            .iter()
            .filter(|event| {
                event.task_id == task
                    && event
                        .payload
                        .as_ref()
                        .and_then(|payload| payload.get("head"))
                        .and_then(Value::as_str)
                        .is_some_and(|reported_head| reported_head.eq_ignore_ascii_case(&head))
            })
            .max_by_key(|event| (event.at, event.id));
        let statuses =
            crate::service::specs::outcomes(&approved, &crate::domain::short_id(task), check);
        result.insert(
            task,
            crate::service::specs::pending_with_reason(
                &statuses,
                &crate::domain::short_id(task),
                &head,
                check,
            ),
        );
    }
    Ok(result)
}
