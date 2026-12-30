//! The Backlog (`/ui/backlog`): tasks parked until the human presses Start, per project (or
//! every project, grouped), ranked by the owner and grouped by epic. Agents never claim, are
//! woken for or are offered a backlog task; only the owner's buttons here and on the task
//! page move one on: **Plan this** (`service::tasks::TaskService::plan_this`), **Start**
//! (`start`) and **Move to backlog** (`move_to_backlog`). Ranking reuses the Queue's rank
//! endpoint and drag script (`/ui/tasks/{id}/rank`, static/queue.js).
//!
//! The page reads in batches, never one store call per row: the backlog and the plan-only
//! tasks (one `list_tasks` each), the started epics above them (`get_tasks`), the epics'
//! children (`children_of`), the blockers (`unsatisfied_blockers_of`) and their state
//! (`get_tasks`).

use std::collections::{HashMap, HashSet};

use askama::Template;
use axum::Extension;
use axum::extract::{Form, Path, Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;
use time::OffsetDateTime;

use super::SessionCtx;
use super::components::{Nav, Shell};
use super::views::{BoardQuery, Labels, ProjectLabel, UiError, UiResult, ago, board_filter, html};
use crate::domain::{PlanState, Priority, ProjectId, Task, TaskId, TaskStatus, short_id};
use crate::http::AppState;
use crate::service::rank;
use crate::service::tasks::{BulkAction, BulkOutcome, TaskError, bulk_ids};
use crate::store::TaskFilter;

/// Top-level rows shown per project before **Show all**.
const PAGE: usize = 200;

/// One task on the Backlog page.
pub struct BacklogRow {
    pub id: String,
    pub short: String,
    pub title: String,
    /// Its status word (`backlog`, or where a started epic or a planned task is now).
    pub status: &'static str,
    /// "High priority" and the like; `None` for normal.
    pub priority: Option<&'static str>,
    /// The plan in words ("No plan", "Plan waiting for you", …).
    pub plan: String,
    /// "Blocked by axl-1a2b3c4d · in backlog", one per unsatisfied blocker.
    pub blockers: Vec<String>,
    /// The doc names it links (names only).
    pub docs: Vec<String>,
    pub by: String,
    pub age: String,
    /// "Epic · 2 of 6 started" for a task with children.
    pub epic: Option<String>,
    /// Axle parked it here: agents kept releasing it with no work.
    pub parked_by_axle: bool,
    pub children: Vec<BacklogRow>,
    /// Plan this applies (in the backlog, no approved plan).
    pub can_plan: bool,
    /// How many tasks Start moves (0: Start does not apply).
    pub starts: usize,
    /// Of those, how many wait on a blocker still in the backlog outside them.
    pub gated: usize,
    /// It may be ranked here (in the backlog).
    pub rankable: bool,
    pub ranked: bool,
    /// Move up's `(after, before)` neighbours (blank: none); `None` at the top.
    pub up: Option<(String, String)>,
    /// Move down's `(after, before)`; `None` at the bottom.
    pub down: Option<(String, String)>,
}

impl BacklogRow {
    /// The Start confirmation's consequence, for a Start that moves more than this task.
    pub fn start_consequence(&self) -> String {
        let mut s = format!(
            "Starts {} tasks: each subtask without subtasks of its own becomes work agents can \
             claim, as the wake queue places it under the usual caps; a task with subtasks \
             waits as their container.",
            self.starts
        );
        if self.gated > 0 {
            s.push_str(&format!(
                " {} {} blocked by tasks still in the backlog and wait for them.",
                self.gated,
                if self.gated == 1 { "is" } else { "are" }
            ));
        }
        s
    }
}

/// One project's backlog.
pub struct ProjectSection {
    pub id: String,
    pub project: ProjectLabel,
    /// The heading shows when every project is listed.
    pub show_head: bool,
    /// Started epics with children still in the backlog, and tasks being planned from it.
    pub active: Vec<BacklogRow>,
    /// The parked top-level items, in backlog order.
    pub rows: Vec<BacklogRow>,
    /// Top-level items left out past `PAGE`.
    pub more: usize,
}

#[derive(Template)]
#[template(path = "backlog.html")]
struct BacklogPage {
    shell: Shell,
    sections: Vec<ProjectSection>,
    /// The project filter's id, blank for every project.
    project: String,
    all: bool,
    status: Option<String>,
}

/// One project's section, re-rendered after a rank change, with the announcement.
#[derive(Template)]
#[template(path = "_backlog_project.html")]
struct SectionFragment {
    csrf: Option<String>,
    section: ProjectSection,
    project: String,
    status: Option<String>,
}

#[derive(Deserialize, Default)]
pub struct BacklogQuery {
    #[serde(default)]
    project: Option<String>,
    /// Non-blank: every top-level item, past the page size.
    #[serde(default)]
    all: Option<String>,
}

fn priority_words(p: Priority) -> Option<&'static str> {
    match p {
        Priority::Urgent => Some("Urgent priority"),
        Priority::High => Some("High priority"),
        Priority::Normal => None,
        Priority::Low => Some("Low priority"),
    }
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

async fn load_tasks(state: &AppState, project: Option<ProjectId>) -> UiResult<Loaded> {
    let store = &*state.store;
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
            .latest_task_events(&parked_ids, crate::domain::TaskEventKind::Backlogged)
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
    now: OffsetDateTime,
    loaded: &'a Loaded,
    in_backlog: HashSet<TaskId>,
    /// Each parked task's parent, for the subtree a Start moves.
    parent_of: HashMap<TaskId, Option<TaskId>>,
}

impl Builder<'_> {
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

    async fn row(&self, labels: &mut Labels<'_>, t: &Task) -> UiResult<BacklogRow> {
        let plan = match (t.plan_only, t.status, t.plan_state) {
            (true, TaskStatus::Planning, PlanState::Submitted) => "Plan waiting for you".into(),
            (true, TaskStatus::Planning, _) => match t.owner_agent_id {
                Some(a) => format!("Plan being written by {}", labels.agent_label(a).await?),
                None => "Plan being written".into(),
            },
            (true, _, _) => "Waiting for an agent to write the plan".into(),
            (_, _, PlanState::Approved) => "Plan approved".into(),
            _ => "No plan".into(),
        };
        let blockers = self
            .loaded
            .blockers
            .get(&t.id)
            .map(|bs| {
                bs.iter()
                    .map(|(b, parked)| {
                        if *parked {
                            format!("Blocked by {} · in backlog", short_id(*b))
                        } else {
                            format!("Blocked by {}", short_id(*b))
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        let kids = self.loaded.children.get(&t.id);
        let epic = kids.filter(|k| !k.is_empty()).map(|k| {
            let started = k.iter().filter(|c| c.status != TaskStatus::Backlog).count();
            format!("Epic · {started} of {} started", k.len())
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
        Ok(BacklogRow {
            id: t.id.to_string(),
            short: short_id(t.id),
            title: t.title.clone(),
            status: t.status.as_str(),
            priority: priority_words(t.priority),
            plan,
            blockers,
            docs: t.docs.clone(),
            by: labels.actor_label(t.created_by).await?,
            age: ago(self.now, t.created_at),
            epic,
            parked_by_axle: self.loaded.fruitless.contains(&t.id),
            children: Vec::new(),
            can_plan: parked && t.plan_state != PlanState::Approved,
            // Nothing starts under a task being planned only.
            starts: if t.plan_only { 0 } else { subtree.len() },
            gated,
            rankable: parked,
            ranked: t.rank.is_some(),
            up: None,
            down: None,
        })
    }

    /// `t`'s row with its children (one level), the parked ones in backlog order and
    /// rankable among themselves.
    async fn epic_row(&self, labels: &mut Labels<'_>, t: &Task) -> UiResult<BacklogRow> {
        let mut row = self.row(labels, t).await?;
        let mut kids: Vec<Task> = self.loaded.children.get(&t.id).cloned().unwrap_or_default();
        rank::backlog_order(&mut kids);
        // Parked children first, in their order; then the others with their status word.
        kids.sort_by_key(|c| c.status != TaskStatus::Backlog);
        let mut rows = Vec::with_capacity(kids.len());
        for c in &kids {
            rows.push(self.row(labels, c).await?);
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

/// Fills in Move up / Move down for the rankable rows of `rows` (a run at the top).
fn neighbours(rows: &mut [BacklogRow]) {
    let ids: Vec<String> = rows
        .iter()
        .filter(|r| r.rankable)
        .map(|r| r.id.clone())
        .collect();
    let id_at = |i: Option<usize>| i.and_then(|i| ids.get(i)).cloned().unwrap_or_default();
    for (i, r) in rows.iter_mut().filter(|r| r.rankable).enumerate() {
        r.up = (i > 0).then(|| (id_at(i.checked_sub(2)), id_at(Some(i - 1))));
        r.down = (i + 1 < ids.len()).then(|| (id_at(Some(i + 1)), id_at(Some(i + 2))));
    }
}

async fn sections(
    state: &AppState,
    project: Option<ProjectId>,
    all: bool,
    home_only: bool,
) -> UiResult<Vec<ProjectSection>> {
    // Home-only (the all-projects page's section): read as that page does, every project,
    // and keep the home project's own rows below.
    let loaded = load_tasks(state, if home_only { None } else { project }).await?;
    let mut labels = Labels::load(&*state.store).await?;
    let in_backlog: HashSet<TaskId> = loaded.parked.iter().map(|t| t.id).collect();
    let builder = Builder {
        now: state.clock.now(),
        loaded: &loaded,
        parent_of: loaded.parked.iter().map(|t| (t.id, t.parent_id)).collect(),
        in_backlog: in_backlog.clone(),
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
    by_project.sort_by_key(|(p, _, _)| labels.project(*p).name.to_lowercase());
    let show_head = project.is_none();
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
            rows.push(builder.epic_row(&mut labels, t).await?);
        }
        neighbours(&mut rows);
        let mut started = Vec::with_capacity(active.len());
        for t in &active {
            started.push(builder.epic_row(&mut labels, t).await?);
        }
        out.push(ProjectSection {
            id: p.to_string(),
            project: labels.project(p),
            show_head,
            active: started,
            rows,
            more,
        });
    }
    Ok(out)
}

/// `GET /ui/backlog`: follows the top bar's project scope, like the board.
pub(super) async fn backlog_page(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Query(q): Query<BacklogQuery>,
) -> UiResult<Response> {
    let mut bq = BoardQuery {
        project: super::nav::scoped_project(&state, &session, q.project).await?,
        expand: None,
        priority: None,
    };
    let project = board_filter(&*state.store, &bq).await?.map(|p| p.id);
    bq.project = project.map(|p| p.to_string());
    let all = q.all.as_deref().is_some_and(|a| !a.trim().is_empty());
    html(&BacklogPage {
        shell: Shell::load(&state, &session, Nav::Backlog).await?,
        sections: sections(&state, project, all, false).await?,
        project: bq.project.unwrap_or_default(),
        all,
        status: None,
    })
}

/// Where a backlog action returns: the page it came from when that is the Backlog, else
/// the task page.
fn back(raw: &str, id: TaskId) -> String {
    if is_backlog_link(raw) {
        raw.to_string()
    } else {
        format!("/ui/tasks/{id}")
    }
}

fn is_backlog_link(raw: &str) -> bool {
    raw.strip_prefix("/ui/backlog")
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(['?', '/']))
        && !raw.contains("//")
        && raw.bytes().all(|b| b.is_ascii_graphic())
}

#[test]
fn a_return_link_stays_on_the_backlog() {
    assert!(is_backlog_link("/ui/backlog?project="));
    assert!(is_backlog_link("/ui/backlog"));
    assert!(!is_backlog_link("/ui/backlogevil"));
    assert!(!is_backlog_link("/ui/backlog//evil.example"));
}

#[derive(Deserialize, Default)]
pub struct BacklogForm {
    /// The page to return to (`/ui/backlog…`); blank: the task page.
    #[serde(default)]
    back: String,
}

fn task_id(raw: &str) -> UiResult<TaskId> {
    raw.parse().map_err(|_| UiError::NotFound("No such task."))
}

fn refused(e: TaskError) -> UiError {
    match e {
        TaskError::NotFound => UiError::NotFound("No such task."),
        TaskError::Store(e) => e.into(),
        e => UiError::Conflict(capitalised(&e.to_string())),
    }
}

/// `POST /ui/tasks/{id}/plan-this`.
pub(super) async fn plan_this(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<BacklogForm>,
) -> UiResult<Response> {
    let id = task_id(&id)?;
    state.tasks.plan_this(id).await.map_err(refused)?;
    Ok(Redirect::to(&back(&form.back, id)).into_response())
}

/// `POST /ui/tasks/{id}/start`.
pub(super) async fn start(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<BacklogForm>,
) -> UiResult<Response> {
    let id = task_id(&id)?;
    state.tasks.start(id).await.map_err(refused)?;
    Ok(Redirect::to(&back(&form.back, id)).into_response())
}

/// `POST /ui/tasks/{id}/backlog`: Move to backlog (from the task page).
pub(super) async fn move_to_backlog(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(form): Form<BacklogForm>,
) -> UiResult<Response> {
    let id = task_id(&id)?;
    state.tasks.move_to_backlog(id).await.map_err(refused)?;
    Ok(Redirect::to(&back(&form.back, id)).into_response())
}

/// The rank change of a backlog task (from `queue::set_rank`): moved among its siblings, or
/// its rank cleared. An htmx request gets its project's section again and the new position
/// for the status region; a plain form goes back to the Backlog.
#[allow(clippy::too_many_arguments)]
pub(super) async fn set_rank(
    state: &AppState,
    session: SessionCtx,
    headers: &HeaderMap,
    id: TaskId,
    after: Option<TaskId>,
    before: Option<TaskId>,
    clear: bool,
    project: &str,
) -> UiResult<Response> {
    let Some(task) = state.store.get_task(id).await? else {
        return Err(UiError::NotFound("No such task."));
    };
    // A row's section is its top-level task's: a subtask lives in its parent's project or one
    // the parent takes part in, and holds no participating projects of its own.
    let mut root = task.clone();
    for _ in 0..64 {
        match root.parent_id {
            Some(p) => match state.store.get_task(p).await? {
                Some(parent) => root = parent,
                None => break,
            },
            None => break,
        }
    }
    // The section the form was rendered in: the page's project filter when it names one the
    // top-level task belongs to (its home or a project it takes part in), else its home.
    let scope = match project.parse::<ProjectId>() {
        Ok(p) if p == root.project_id || state.store.task_projects(root.id).await?.contains(&p) => {
            p
        }
        _ => root.project_id,
    };
    // A top-level row on a page scoped to a project ranks among that section's tasks.
    let page_scope = project.parse::<ProjectId>().ok().filter(|p| *p == scope);
    let result = if clear {
        rank::clear(&*state.store, id).await
    } else {
        rank::move_in_backlog(&*state.store, id, after, before, page_scope).await
    };
    let task = match result {
        Ok(task) => task,
        Err(rank::RankError::NotFound) => return Err(UiError::NotFound("No such task.")),
        Err(rank::RankError::Store(e)) => return Err(e.into()),
        Err(e) if super::transport::is_item_request(headers) => {
            return Ok(super::transport::item_refused(&capitalised(&e.to_string())));
        }
        Err(e) => return Err(UiError::Conflict(capitalised(&e.to_string()))),
    };
    state
        .bus
        .emit(crate::events::Event::QueueRanked { ranked: id })
        .await;
    if !super::transport::is_item_request(headers) {
        let back = if page_scope.is_some() {
            scope.to_string()
        } else {
            String::new()
        };
        return Ok(Redirect::to(&format!("/ui/backlog?project={back}")).into_response());
    }
    // On the all-projects page a section holds its home project's own tasks only.
    let section = sections(state, Some(scope), true, page_scope.is_none())
        .await?
        .into_iter()
        .next()
        .ok_or(UiError::NotFound("No such task."))?;
    let siblings: Vec<&BacklogRow> = match task.parent_id {
        None => section.rows.iter().collect(),
        Some(p) => section
            .rows
            .iter()
            .chain(section.active.iter())
            .find(|r| r.id == p.to_string())
            .map(|r| r.children.iter().filter(|c| c.rankable).collect())
            .unwrap_or_default(),
    };
    let status = siblings
        .iter()
        .position(|r| r.id == id.to_string())
        .map(|i| {
            let what = if clear {
                "Cleared the rank of"
            } else {
                "Moved"
            };
            format!(
                "{what} “{}”: now {} of {} in the backlog.",
                task.title,
                i + 1,
                siblings.len()
            )
        });
    html(&SectionFragment {
        csrf: Some(session.csrf),
        section: ProjectSection {
            show_head: project.is_empty(),
            ..section
        },
        project: project.to_string(),
        status,
    })
}

fn capitalised(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => format!("{}{}.", f.to_uppercase(), c.as_str()),
        None => String::new(),
    }
}

/// One task on the bulk review or result page.
pub struct BulkLine {
    pub id: String,
    pub short: String,
    /// Blank for an id that names no task.
    pub title: String,
    /// What will happen, why it is skipped, or what happened.
    pub note: String,
}

/// `GET /ui/backlog/bulk` (the review) and `POST /ui/backlog/bulk` (the result).
#[derive(Template)]
#[template(path = "backlog_bulk.html")]
struct BulkPage {
    shell: Shell,
    action: &'static str,
    done: bool,
    heading: String,
    wake: &'static str,
    /// Review: the tasks the action applies to; result: every task with its outcome.
    acts: Vec<BulkLine>,
    skipped: Vec<BulkLine>,
    button: String,
    summary: String,
    back: String,
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// The bulk form's fields: the action, the selected ids, and where to return.
fn bulk_fields(
    fields: &[(String, String)],
    back_key: &str,
) -> UiResult<(BulkAction, Vec<TaskId>, String)> {
    let field = |k: &str| fields.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
    let action = field("action")
        .and_then(BulkAction::parse)
        .ok_or(UiError::BadRequest("Choose Start or Plan this."))?;
    let ids = bulk_ids(fields.iter().filter(|(n, _)| n == "id").map(|(_, v)| v))
        .map_err(|e| UiError::Invalid(format!("{e}.")))?;
    let raw = field(back_key).unwrap_or_default();
    let back = if back_key == "project" {
        format!("/ui/backlog?project={}", urlencoding(raw))
    } else if is_backlog_link(raw) {
        raw.to_string()
    } else {
        "/ui/backlog".to_string()
    };
    Ok((action, ids, back))
}

/// A project id or blank: only id characters go into the return link.
fn urlencoding(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect()
}

fn wake_words(action: BulkAction) -> &'static str {
    match action {
        BulkAction::Start => {
            "Started tasks become work agents can claim. Nobody is woken directly: the wake \
             queue places each on the next idle session, under the usual caps."
        }
        BulkAction::Plan => {
            "Each becomes plan-only work: Axle wakes an agent to write its plan, under the usual \
             wake caps, and approving the plan returns the task to the backlog."
        }
    }
}

/// `GET /ui/backlog/bulk?action=start|plan&id=…&project=`: what the action would do to each
/// selected task. Changes nothing.
pub(super) async fn bulk_review(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Query(q): Query<Vec<(String, String)>>,
) -> UiResult<Response> {
    let (action, ids, back) = bulk_fields(&q, "project")?;
    let items = state
        .tasks
        .bulk_preview(action, &ids)
        .await
        .map_err(refused)?;
    let (mut acts, mut skipped) = (Vec::new(), Vec::new());
    for i in items {
        let title = i.task.as_ref().map(|t| t.title.clone()).unwrap_or_default();
        let line = |note: String| BulkLine {
            id: i.id.to_string(),
            short: short_id(i.id),
            title: title.clone(),
            note,
        };
        match i.skip {
            Some(reason) => skipped.push(line(reason.to_string())),
            None => {
                let mut notes = Vec::new();
                if i.starts > 1 {
                    notes.push(format!(
                        "Starts {}, subtasks included",
                        plural(i.starts as usize, "task", "tasks")
                    ));
                }
                if i.gated > 0 {
                    notes.push(format!(
                        "{} blocked by tasks still in the backlog",
                        plural(i.gated as usize, "is", "are")
                    ));
                }
                if i.plan_first {
                    notes.push("It requires a plan: an agent plans it first".into());
                }
                acts.push(line(notes.join(" · ")));
            }
        }
    }
    let n = acts.len();
    let (heading, button) = match action {
        BulkAction::Start => (
            format!("Start {}?", plural(n, "task", "tasks")),
            format!("Start {}", plural(n, "task", "tasks")),
        ),
        BulkAction::Plan => (
            format!("Request {}?", plural(n, "plan", "plans")),
            format!("Request {}", plural(n, "plan", "plans")),
        ),
    };
    html(&BulkPage {
        shell: Shell::load(&state, &session, Nav::Backlog).await?,
        action: action.as_str(),
        done: false,
        heading,
        wake: wake_words(action),
        acts,
        skipped,
        button,
        summary: String::new(),
        back,
    })
}

/// `POST /ui/backlog/bulk`: runs the action on each selected task and says what happened to
/// each (200, not a redirect: the outcomes are the answer).
pub(super) async fn bulk_apply(
    State(state): State<AppState>,
    Extension(session): Extension<SessionCtx>,
    Form(form): Form<Vec<(String, String)>>,
) -> UiResult<Response> {
    let (action, ids, back) = bulk_fields(&form, "back")?;
    let done = state
        .tasks
        .bulk_apply(action, &ids)
        .await
        .map_err(refused)?;
    let summary = bulk_summary(action, done.iter().map(|d| &d.outcome));
    let acts = done
        .into_iter()
        .map(|d| BulkLine {
            id: d.id.to_string(),
            short: short_id(d.id),
            title: d.title.unwrap_or_else(|| d.id.to_string()),
            note: d.outcome.to_string(),
        })
        .collect();
    html(&BulkPage {
        shell: Shell::load(&state, &session, Nav::Backlog).await?,
        action: action.as_str(),
        done: true,
        heading: match action {
            BulkAction::Start => "Started from the backlog".into(),
            BulkAction::Plan => "Plans requested from the backlog".into(),
        },
        wake: wake_words(action),
        acts,
        skipped: Vec::new(),
        button: String::new(),
        summary,
        back,
    })
}

/// "3 started, 2 skipped": the counts that are not zero (the action's own always).
fn bulk_summary<'a>(action: BulkAction, outcomes: impl Iterator<Item = &'a BulkOutcome>) -> String {
    let (mut acted, mut skipped, mut failed) = (0, 0, 0);
    for o in outcomes {
        match o {
            BulkOutcome::Skipped { .. } => skipped += 1,
            BulkOutcome::Failed => failed += 1,
            _ => acted += 1,
        }
    }
    let mut parts = vec![match action {
        BulkAction::Start => format!("{acted} started"),
        BulkAction::Plan => format!("{} requested", plural(acted, "plan", "plans")),
    }];
    if skipped > 0 {
        parts.push(format!("{skipped} skipped"));
    }
    if failed > 0 {
        parts.push(format!("{failed} failed"));
    }
    parts.join(", ")
}
