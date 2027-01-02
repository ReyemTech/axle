//! The Backlog's read, shared by the classic page (`src/ui/backlog.rs`) and the operator API
//! (`GET /v1/operator/backlog`): tasks parked until the human presses Start, per project,
//! in backlog order, grouped by epic, with what Start and Plan this would do to each.
//!
//! It reads in batches, never one store call per row: the backlog and the plan-only tasks
//! (one `list_tasks` each), the started epics above them (`get_tasks`), the epics' children
//! (`children_of`), the blockers (`unsatisfied_blockers_of`) and their state (`get_tasks`).

use std::collections::{HashMap, HashSet};

use crate::domain::{
    Actor, AgentId, PlanState, ProjectId, Task, TaskEventKind, TaskId, TaskStatus,
};
use crate::service::rank;
use crate::store::{Store, StoreResult, TaskFilter};

/// Top-level rows per project before **Show all**.
pub const PAGE: usize = 200;

/// One backlog row.
pub struct Row {
    pub task: Task,
    /// The plan in words ("No plan", "Plan waiting for you", …).
    pub plan: String,
    /// Each unsatisfied blocker, and whether it is itself still in the backlog.
    pub blockers: Vec<(TaskId, bool)>,
    /// Who created it: `you` or `harness@host`.
    pub by: String,
    /// For a task with children: `(started, total)`.
    pub epic: Option<(usize, usize)>,
    /// Axle parked it here: agents kept releasing it with no work.
    pub parked_by_axle: bool,
    pub children: Vec<Row>,
    /// Plan this applies (in the backlog, no approved plan).
    pub can_plan: bool,
    /// How many tasks Start moves (0: Start does not apply).
    pub starts: usize,
    /// Of those, how many wait on a blocker still in the backlog outside them.
    pub gated: usize,
    /// It may be ranked here (in the backlog).
    pub rankable: bool,
    /// Move up's `(after, before)` neighbours; `None` at the top.
    pub up: Option<(Option<TaskId>, Option<TaskId>)>,
    /// Move down's `(after, before)`; `None` at the bottom.
    pub down: Option<(Option<TaskId>, Option<TaskId>)>,
}

impl Row {
    pub fn ranked(&self) -> bool {
        self.task.rank.is_some()
    }
}

/// One project's backlog.
pub struct Section {
    pub project: ProjectId,
    /// Started epics with children still in the backlog, and tasks being planned from it.
    pub active: Vec<Row>,
    /// The parked top-level items, in backlog order.
    pub rows: Vec<Row>,
    /// Top-level items left out past `PAGE`.
    pub more: usize,
}

/// The batch reads the page is built from.
struct Loaded {
    parked: Vec<Task>,
    planning: Vec<Task>,
    started: HashMap<TaskId, Task>,
    children: HashMap<TaskId, Vec<Task>>,
    blockers: HashMap<TaskId, Vec<(TaskId, bool)>>,
    /// Parked tasks Axle moved here because agents kept releasing them (their newest
    /// `backlogged` event has the reason `fruitless`).
    fruitless: HashSet<TaskId>,
}

async fn load_tasks(store: &dyn Store, project: Option<ProjectId>) -> StoreResult<Loaded> {
    let mut parked = store
        .list_tasks(&TaskFilter {
            project,
            status: Some(TaskStatus::Backlog),
            ..TaskFilter::default()
        })
        .await?;
    let planning: Vec<Task> = store
        .list_tasks(&TaskFilter {
            project,
            plan_only: true,
            ..TaskFilter::default()
        })
        .await?
        .into_iter()
        .filter(|t| matches!(t.status, TaskStatus::Open | TaskStatus::Planning))
        .collect();
    let in_backlog: HashSet<TaskId> = parked.iter().map(|t| t.id).collect();
    let mut above: Vec<TaskId> = parked
        .iter()
        .filter_map(|t| t.parent_id)
        .filter(|p| !in_backlog.contains(p))
        .collect();
    above.sort();
    above.dedup();
    let started: HashMap<TaskId, Task> = if above.is_empty() {
        HashMap::new()
    } else {
        store
            .get_tasks(&above)
            .await?
            .into_iter()
            .map(|t| (t.id, t))
            .collect()
    };
    let mut parents: Vec<TaskId> = parked.iter().map(|t| t.id).collect();
    parents.extend(started.keys().copied());
    parents.extend(planning.iter().map(|t| t.id));
    let mut children: HashMap<TaskId, Vec<Task>> = HashMap::new();
    if !parents.is_empty() {
        for c in store.children_of(&parents).await? {
            if let Some(p) = c.parent_id {
                children.entry(p).or_default().push(c);
            }
        }
    }
    // A shared epic's subtasks may live in another project than the page's: they are parked
    // here all the same (rankable and counted by Start), as the epic is.
    let mut extra: Vec<Task> = children
        .values()
        .flatten()
        .filter(|c| c.status == TaskStatus::Backlog && !in_backlog.contains(&c.id))
        .cloned()
        .collect();
    extra.sort_by_key(|t| t.id);
    extra.dedup_by_key(|t| t.id);
    parked.extend(extra);
    let mut asked: Vec<TaskId> = parked.iter().map(|t| t.id).collect();
    asked.extend(planning.iter().map(|t| t.id));
    let pairs = if asked.is_empty() {
        Vec::new()
    } else {
        store.unsatisfied_blockers_of(&asked).await?
    };
    let ids: Vec<TaskId> = pairs.iter().map(|(_, b)| b.id).collect();
    let parked_blocker: HashSet<TaskId> = if ids.is_empty() {
        HashSet::new()
    } else {
        store
            .get_tasks(&ids)
            .await?
            .into_iter()
            .filter(|b| b.status == TaskStatus::Backlog)
            .map(|b| b.id)
            .collect()
    };
    let mut blockers: HashMap<TaskId, Vec<(TaskId, bool)>> = HashMap::new();
    for (t, b) in pairs {
        blockers
            .entry(t)
            .or_default()
            .push((b.id, parked_blocker.contains(&b.id)));
    }
    let parked_ids: Vec<TaskId> = parked.iter().map(|t| t.id).collect();
    let fruitless = if parked_ids.is_empty() {
        HashSet::new()
    } else {
        store
            .latest_task_events(&parked_ids, TaskEventKind::Backlogged)
            .await?
            .into_iter()
            .filter(|e| {
                e.payload
                    .as_ref()
                    .and_then(|p| p.get("reason"))
                    .and_then(|r| r.as_str())
                    == Some("fruitless")
            })
            .map(|e| e.task_id)
            .collect()
    };
    Ok(Loaded {
        parked,
        planning,
        started,
        children,
        blockers,
        fruitless,
    })
}

/// How a row is built: the loaded reads plus the parked set's parent map.
struct Builder<'a> {
    store: &'a dyn Store,
    loaded: &'a Loaded,
    in_backlog: HashSet<TaskId>,
    /// Each parked task's parent, for the subtree a Start moves.
    parent_of: HashMap<TaskId, Option<TaskId>>,
    agents: HashMap<AgentId, String>,
}

impl Builder<'_> {
    /// `harness@host`, like `claude-code@mac`, read once per agent.
    async fn agent_label(&mut self, id: AgentId) -> StoreResult<String> {
        if let Some(l) = self.agents.get(&id) {
            return Ok(l.clone());
        }
        let label = match self.store.get_agent(id).await? {
            Some(a) => format!("{}@{}", a.harness, a.host),
            None => "unknown agent".into(),
        };
        self.agents.insert(id, label.clone());
        Ok(label)
    }

    /// The parked tasks a Start on `root` moves: those whose chain of parked parents reaches
    /// `root` (`root` itself when parked), or ends at `root` as their nearest started parent.
    fn subtree(&self, root: TaskId) -> Vec<TaskId> {
        self.loaded
            .parked
            .iter()
            .filter(|t| {
                let mut at = Some(t.id);
                for _ in 0..64 {
                    match at {
                        Some(id) if id == root => return true,
                        Some(id) => match self.parent_of.get(&id) {
                            Some(p) => at = *p,
                            None => return false,
                        },
                        None => return false,
                    }
                }
                false
            })
            .map(|t| t.id)
            .collect()
    }

    async fn row(&mut self, t: &Task) -> StoreResult<Row> {
        let plan = match (t.plan_only, t.status, t.plan_state) {
            (true, TaskStatus::Planning, PlanState::Submitted) => "Plan waiting for you".into(),
            (true, TaskStatus::Planning, _) => match t.owner_agent_id {
                Some(a) => format!("Plan being written by {}", self.agent_label(a).await?),
                None => "Plan being written".into(),
            },
            (true, _, _) => "Waiting for an agent to write the plan".into(),
            (_, _, PlanState::Approved) => "Plan approved".into(),
            _ => "No plan".into(),
        };
        let by = match t.created_by {
            Actor::Agent(a, _) => self.agent_label(a).await?,
            Actor::Human => "you".into(),
        };
        let blockers = self.loaded.blockers.get(&t.id).cloned().unwrap_or_default();
        let epic = self
            .loaded
            .children
            .get(&t.id)
            .filter(|k| !k.is_empty())
            .map(|k| {
                let started = k.iter().filter(|c| c.status != TaskStatus::Backlog).count();
                (started, k.len())
            });
        let parked = self.in_backlog.contains(&t.id);
        let subtree = self.subtree(t.id);
        let gated = subtree
            .iter()
            .filter(|id| {
                self.loaded
                    .blockers
                    .get(id)
                    .is_some_and(|bs| bs.iter().any(|(b, parked)| *parked && !subtree.contains(b)))
            })
            .count();
        Ok(Row {
            task: t.clone(),
            plan,
            blockers,
            by,
            epic,
            parked_by_axle: self.loaded.fruitless.contains(&t.id),
            children: Vec::new(),
            can_plan: parked && t.plan_state != PlanState::Approved,
            // Nothing starts under a task being planned only.
            starts: if t.plan_only { 0 } else { subtree.len() },
            gated,
            rankable: parked,
            up: None,
            down: None,
        })
    }

    /// `t`'s row with its children (one level), the parked ones in backlog order and
    /// rankable among themselves.
    async fn epic_row(&mut self, t: &Task) -> StoreResult<Row> {
        let mut row = self.row(t).await?;
        let mut kids: Vec<Task> = self.loaded.children.get(&t.id).cloned().unwrap_or_default();
        rank::backlog_order(&mut kids);
        // Parked children first, in their order; then the others with their status word.
        kids.sort_by_key(|c| c.status != TaskStatus::Backlog);
        let mut rows = Vec::with_capacity(kids.len());
        for c in &kids {
            rows.push(self.row(c).await?);
        }
        neighbours(&mut rows);
        // Under a task being planned only nothing starts: its approval returns it here.
        if t.plan_only {
            for r in &mut rows {
                r.starts = 0;
            }
        }
        row.children = rows;
        Ok(row)
    }
}

/// Fills in Move up / Move down for the rankable rows of `rows` (a run at the top), as the
/// Queue's "Move to…" places them (`rank::neighbours`).
fn neighbours(rows: &mut [Row]) {
    let ids: Vec<TaskId> = rows
        .iter()
        .filter(|r| r.rankable)
        .map(|r| r.task.id)
        .collect();
    for r in rows.iter_mut().filter(|r| r.rankable) {
        r.up = rank::neighbours(&ids, r.task.id, rank::Position::Up).flatten();
        r.down = rank::neighbours(&ids, r.task.id, rank::Position::Down).flatten();
    }
}

/// The backlog of `project` (every project: `None`), one section per project, sections in
/// the order of their projects' names. `all` lists every top-level item, past `PAGE`.
/// `home_only` (one section of the all-projects page) reads as that page does, every
/// project, and keeps the home project's own rows.
pub async fn sections(
    store: &dyn Store,
    project: Option<ProjectId>,
    all: bool,
    home_only: bool,
) -> StoreResult<Vec<Section>> {
    let loaded = load_tasks(store, if home_only { None } else { project }).await?;
    let names: HashMap<ProjectId, String> = store
        .list_projects()
        .await?
        .into_iter()
        .map(|p| (p.id, p.display_name.to_lowercase()))
        .collect();
    let mut builder = Builder {
        store,
        loaded: &loaded,
        parent_of: loaded.parked.iter().map(|t| (t.id, t.parent_id)).collect(),
        in_backlog: loaded.parked.iter().map(|t| t.id).collect(),
        agents: HashMap::new(),
    };
    // Parked roots: no parent, or a parent that is not parked (a started epic, listed above).
    // Scoped to one project, every task the store matched goes in its section, the tasks of
    // other projects that this one takes part in too.
    let home = |t: &Task| project.unwrap_or(t.project_id);
    let shown = |t: &Task| !home_only || project.is_none_or(|p| t.project_id == p);
    let mut by_project: Vec<(ProjectId, Vec<Task>, Vec<Task>)> = Vec::new();
    let slot = |p: ProjectId, v: &mut Vec<(ProjectId, Vec<Task>, Vec<Task>)>| -> usize {
        match v.iter().position(|(id, _, _)| *id == p) {
            Some(i) => i,
            None => {
                v.push((p, Vec::new(), Vec::new()));
                v.len() - 1
            }
        }
    };
    for t in &loaded.parked {
        if t.parent_id.is_none() && shown(t) {
            let i = slot(home(t), &mut by_project);
            by_project[i].1.push(t.clone());
        }
    }
    let mut active: Vec<Task> = loaded.started.values().cloned().collect();
    active.extend(
        loaded
            .planning
            .iter()
            .filter(|t| !loaded.started.contains_key(&t.id))
            .cloned(),
    );
    active.sort_by_key(|t| (t.created_at, t.id));
    for t in active.into_iter().filter(|t| shown(t)) {
        let i = slot(home(&t), &mut by_project);
        by_project[i].2.push(t);
    }
    let unknown = "unknown project".to_string();
    by_project.sort_by_key(|(p, _, _)| names.get(p).unwrap_or(&unknown).clone());
    let mut out = Vec::with_capacity(by_project.len());
    for (p, mut roots, active) in by_project {
        rank::backlog_order(&mut roots);
        let more = if all {
            0
        } else {
            roots.len().saturating_sub(PAGE)
        };
        roots.truncate(roots.len() - more);
        let mut rows = Vec::with_capacity(roots.len());
        for t in &roots {
            rows.push(builder.epic_row(t).await?);
        }
        neighbours(&mut rows);
        let mut started = Vec::with_capacity(active.len());
        for t in &active {
            started.push(builder.epic_row(t).await?);
        }
        out.push(Section {
            project: p,
            active: started,
            rows,
            more,
        });
    }
    Ok(out)
}

/// The section a rank change of `task` happens in, for `rank::move_in_backlog`'s scope: the
/// page's project filter when it names one the task's top-level task belongs to (its home or
/// a project it takes part in), else none (the top-level task's home, the all-projects page).
pub async fn rank_scope(
    store: &dyn Store,
    task: &Task,
    project: Option<ProjectId>,
) -> StoreResult<(ProjectId, Option<ProjectId>)> {
    // A row's section is its top-level task's: a subtask lives in its parent's project or one
    // the parent takes part in, and holds no participating projects of its own.
    let mut root = task.clone();
    for _ in 0..64 {
        match root.parent_id {
            Some(p) => match store.get_task(p).await? {
                Some(parent) => root = parent,
                None => break,
            },
            None => break,
        }
    }
    let scope = match project {
        Some(p) if p == root.project_id || store.task_projects(root.id).await?.contains(&p) => p,
        _ => root.project_id,
    };
    Ok((scope, project.filter(|p| *p == scope)))
}
