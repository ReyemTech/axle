//! `GET /v1/operator/board`, `GET /v1/operator/queue` and `POST /v1/operator/queue/rank`:
//! the board's columns and the Queue, as the classic `/ui/board` and `/ui/board/queue` build
//! them (`service::board`, `service::rank`).

use std::collections::{HashMap, HashSet};

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::views::{TaskView, word};
use crate::domain::{Priority, ProjectId, Task, TaskId, TaskStatus};
use crate::http::{ApiError, AppState};
use crate::service::board::{self, COLUMNS, Delivery, Filter};
use crate::service::rank::{self, Position, RankError};
use crate::service::settings;

type ApiResult<T> = Result<Json<T>, ApiError>;

fn internal(e: crate::store::StoreError) -> ApiError {
    ApiError::internal(e)
}

fn invalid(why: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, why)
}

fn not_found(what: &str) -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, format!("unknown {what}"))
}

/// A project by its id or key; `None` for absent or blank.
async fn project(state: &AppState, raw: Option<&str>) -> Result<Option<ProjectId>, ApiError> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let found = match raw.parse::<ProjectId>() {
        Ok(id) => state.store.get_project(id).await,
        Err(_) => state.store.get_project_by_key(raw).await,
    };
    Ok(Some(
        found
            .map_err(internal)?
            .ok_or_else(|| not_found("project"))?
            .id,
    ))
}

fn task_id(raw: Option<&str>) -> Result<Option<TaskId>, ApiError> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some(s) => s.parse().map(Some).map_err(|_| not_found("task")),
    }
}

// ---------------------------------------------------------------- board

/// `GET /v1/operator/board`.
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct BoardQuery {
    /// A project id or key; absent: every project.
    #[serde(default)]
    pub project: Option<String>,
    /// `low`, `normal`, `high` or `urgent`; absent: any.
    #[serde(default)]
    pub priority: Option<String>,
}

/// The board: its columns in order, each with every card (the client caps them at `cap`).
#[derive(Debug, Serialize, JsonSchema)]
pub struct Board {
    /// One column per delivery stage (`ui.board_delivery_layout = stages`), else one
    /// Shipping column.
    pub stage_columns: bool,
    /// How many cards a column shows until expanded (`ui.board_column_cap`).
    pub cap: usize,
    pub columns: Vec<BoardColumn>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct BoardColumn {
    /// `open`, `claimed`, `blocked`, `review`, `delivering` or `done`.
    pub status: String,
    /// A stage column's stage (`in_pr`, `merged`, `released`, `deployed`).
    pub stage: Option<String>,
    pub label: String,
    /// In board order: attention first (urgent mail, a plan awaiting you, blocked, review,
    /// a lease running out), then priority. Done: newest first, at most 50.
    pub cards: Vec<BoardCard>,
    /// Open only: work requests awaiting approval, above the cards.
    pub requested: Vec<BoardCard>,
    /// Open only: tasks an unsatisfied `blocked-by` blocker gates, below the cards.
    pub gated: Vec<BoardCard>,
    /// Done only: what you have not acked.
    pub done: Option<BoardDone>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct BoardDone {
    /// Top-level unseen done tasks (may exceed the cards).
    pub unseen: u64,
    /// Auto-acked unseen done tasks, subtasks included.
    pub auto_unseen: u64,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct BoardCard {
    pub task: TaskView,
    /// Its thread holds unarchived urgent mail for you.
    pub urgent: bool,
    /// The ids of its unsatisfied blockers (open tasks).
    pub blocked_by: Vec<String>,
    /// A delivering card's own stage column (by its project's stages).
    pub stage: Option<String>,
    /// It has reached no enabled stage yet: waiting for `stage`.
    pub waiting_for: bool,
    /// A claimed task with an open PR, shown with the delivering work.
    pub in_pr: bool,
    /// A claimed or planning task's lease: seconds left and its full length.
    pub lease: Option<BoardLease>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct BoardLease {
    pub left: i64,
    pub ttl: i64,
}

struct Cards<'a> {
    state: &'a AppState,
    urgent: HashSet<TaskId>,
    blocked_by: HashMap<TaskId, Vec<String>>,
    in_pr: &'a HashSet<TaskId>,
}

impl Cards<'_> {
    fn card(&self, t: &Task) -> BoardCard {
        let now = self.state.clock.now();
        BoardCard {
            task: TaskView::from(t),
            urgent: self.urgent.contains(&t.id),
            blocked_by: self.blocked_by.get(&t.id).cloned().unwrap_or_default(),
            stage: None,
            waiting_for: false,
            in_pr: self.in_pr.contains(&t.id),
            lease: board::lease(now, self.state.config.lease_ttl, t)
                .map(|(left, ttl)| BoardLease { left, ttl }),
        }
    }
}

fn column(status: &str, stage: Option<String>, label: &str, cards: Vec<BoardCard>) -> BoardColumn {
    BoardColumn {
        status: status.into(),
        stage,
        label: label.into(),
        cards,
        requested: Vec::new(),
        gated: Vec::new(),
        done: None,
    }
}

pub(super) async fn board(
    State(state): State<AppState>,
    Query(q): Query<BoardQuery>,
) -> ApiResult<Board> {
    let store = &*state.store;
    let priority = match q
        .priority
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        None => None,
        Some(s) => Some(
            s.parse::<Priority>()
                .map_err(|_| invalid(format!("unknown priority {s:?}")))?,
        ),
    };
    let f = Filter {
        project: project(&state, q.project.as_deref()).await?,
        priority,
    };
    let effective = settings::effective_or_defaults(store, f.project).await;
    let stage_columns = effective.board_stage_columns();
    let all_settings = settings::all_effective(store).await.map_err(internal)?;
    let delivery = Delivery::load(store, f, stage_columns)
        .await
        .map_err(internal)?;
    let mut cards = Cards {
        state: &state,
        urgent: store
            .urgent_attention_tasks()
            .await
            .map_err(internal)?
            .into_iter()
            .collect(),
        blocked_by: HashMap::new(),
        in_pr: &delivery.in_pr_claimed,
    };
    let now = state.clock.now();
    let mut out = Vec::new();
    for (status, label) in COLUMNS {
        if status == TaskStatus::Done {
            out.extend(
                delivery_columns(&state, &cards, &delivery, stage_columns)
                    .await
                    .map_err(internal)?,
            );
        }
        let (mut tasks, done) = board::status_tasks(
            store,
            f,
            status,
            &delivery,
            stage_columns,
            &all_settings,
            now,
        )
        .await
        .map_err(internal)?;
        let open: Vec<TaskId> = tasks
            .iter()
            .filter(|t| t.status == TaskStatus::Open)
            .map(|t| t.id)
            .collect();
        cards.blocked_by.clear();
        for (task, b) in store
            .unsatisfied_blockers_of(&open)
            .await
            .map_err(internal)?
        {
            cards
                .blocked_by
                .entry(task)
                .or_default()
                .push(b.id.to_string());
        }
        let mut col = column(status.as_str(), None, label, Vec::new());
        if let Some(d) = done {
            col.done = Some(BoardDone {
                unseen: d.unseen,
                auto_unseen: d.auto_unseen,
            });
        } else {
            // The classic board's order (`service::board`): a subtask's state lifts its parent.
            let ids: Vec<TaskId> = tasks.iter().map(|t| t.id).collect();
            let mut subs: HashSet<(TaskId, TaskStatus)> = HashSet::new();
            if !ids.is_empty() {
                for c in store.children_of(&ids).await.map_err(internal)? {
                    if let Some(p) = c.parent_id {
                        subs.insert((p, c.status));
                    }
                }
            }
            board::order_by_attention(
                &mut tasks,
                &cards.urgent,
                |id, s| subs.contains(&(id, s)),
                now,
                state.config.lease_ttl,
            );
        }
        let mut shown: Vec<BoardCard> = tasks.iter().map(|t| cards.card(t)).collect();
        if done.is_none() {
            (col.gated, shown) = shown.into_iter().partition(|c| !c.blocked_by.is_empty());
        }
        col.cards = shown;
        if status == TaskStatus::Open {
            col.requested = board::requested(store, f)
                .await
                .map_err(internal)?
                .iter()
                .map(|t| cards.card(t))
                .collect();
        }
        out.push(col);
    }
    Ok(Json(Board {
        stage_columns,
        cap: effective.board_column_cap(),
        columns: out,
    }))
}

/// The stage columns, or the one Shipping column (none when nothing delivers and the board
/// has no stage), in the classic board's order and with its stage words (`service::board`).
async fn delivery_columns(
    state: &AppState,
    cards: &Cards<'_>,
    d: &Delivery,
    stage_columns: bool,
) -> crate::store::StoreResult<Vec<BoardColumn>> {
    if stage_columns {
        return Ok(d
            .stages
            .iter()
            .map(|s| {
                let here = d
                    .in_stage(*s)
                    .into_iter()
                    .map(|p| BoardCard {
                        stage: Some(word(&p.own)),
                        waiting_for: p.waiting,
                        ..cards.card(&p.task)
                    })
                    .collect();
                column("delivering", Some(word(s)), s.label(), here)
            })
            .collect());
    }
    if d.stages.is_empty() && d.shipping.is_empty() {
        return Ok(Vec::new());
    }
    let host = crate::delivery::engine::github::github_host(&state.config.github.api_url);
    let shipping = d
        .shipping_order(&*state.store, &host, &cards.urgent, state.clock.now())
        .await?;
    let here = shipping
        .cards
        .iter()
        .map(|(t, _)| {
            let shown = d.shown_stage(t);
            BoardCard {
                stage: shown.map(|(s, _)| word(&s)),
                waiting_for: shown.is_some_and(|(_, w)| w),
                ..cards.card(t)
            }
        })
        .collect();
    Ok(vec![column("delivering", None, "Shipping", here)])
}

// ---------------------------------------------------------------- queue

/// `GET /v1/operator/queue`.
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct QueueQuery {
    /// A project id or key; absent: every project.
    #[serde(default)]
    pub project: Option<String>,
}

/// The Queue: open tasks by priority (urgent first, empty ones left out), each group in the
/// order autonomy offers them.
#[derive(Debug, Serialize, JsonSchema)]
pub struct Queue {
    pub groups: Vec<QueueGroupView>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct QueueGroupView {
    pub priority: String,
    pub items: Vec<QueueItem>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct QueueItem {
    pub task: TaskView,
    /// Why it sits here ("3 tasks wait on it", "ranked by you", …).
    pub reason: String,
    /// You ranked it.
    pub ranked: bool,
    /// How many tasks wait on it.
    pub unblocks: u32,
}

async fn queue_of(state: &AppState, project: Option<ProjectId>) -> Result<Queue, ApiError> {
    let groups = rank::queue(&*state.store, project)
        .await
        .map_err(internal)?;
    Ok(Queue {
        groups: groups
            .iter()
            .map(|g| QueueGroupView {
                priority: g.priority.as_str().into(),
                items: g
                    .picks
                    .iter()
                    .map(|p| QueueItem {
                        task: TaskView::from(&p.task),
                        reason: p.reason(),
                        ranked: p.rank.is_some(),
                        unblocks: p.unblocks,
                    })
                    .collect(),
            })
            .collect(),
    })
}

pub(super) async fn queue(
    State(state): State<AppState>,
    Query(q): Query<QueueQuery>,
) -> ApiResult<Queue> {
    let project = project(&state, q.project.as_deref()).await?;
    Ok(Json(queue_of(&state, project).await?))
}

/// `POST /v1/operator/queue/rank`: move an open task within its priority, by its new
/// neighbours (a drop) or by `position` (Move to…), or clear its rank.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct QueueRank {
    pub task: String,
    /// The task now above it, as your Queue shows it; absent: none.
    #[serde(default)]
    pub after: Option<String>,
    /// The task now below it; absent: none.
    #[serde(default)]
    pub before: Option<String>,
    /// Instead of `after`/`before`: `top`, `up`, `down` or `bottom` within its group as the
    /// Queue (with `project`) shows it.
    #[serde(default)]
    pub position: Option<Position>,
    /// Clear its rank instead: it goes back among the unranked, oldest first.
    #[serde(default)]
    pub clear: bool,
    /// The Queue's project filter, a project id or key: `position` and the answer's place
    /// are within it.
    #[serde(default)]
    pub project: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct QueueRanked {
    pub task: TaskView,
    /// Its place in its group now, from 1 (for "now 2 of 5 in high priority").
    pub position: Option<usize>,
    /// How many tasks its group holds.
    pub of: usize,
}

fn rank_err(e: RankError) -> ApiError {
    match e {
        RankError::NotFound => not_found("task"),
        RankError::NotOpen => ApiError::new(StatusCode::CONFLICT, "not_open"),
        RankError::Stale => ApiError::new(StatusCode::CONFLICT, "queue_changed"),
        RankError::Store(e) => internal(e),
    }
}

pub(super) async fn rank_task(
    State(state): State<AppState>,
    body: Result<Json<QueueRank>, JsonRejection>,
) -> ApiResult<QueueRanked> {
    let Json(r) = body.map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, e.body_text()))?;
    let id: TaskId = r.task.trim().parse().map_err(|_| not_found("task"))?;
    let project = project(&state, r.project.as_deref()).await?;
    let (after, before) = (task_id(r.after.as_deref())?, task_id(r.before.as_deref())?);
    let placed = after.is_some() || before.is_some();
    if (r.position.is_some() && (placed || r.clear)) || (r.clear && placed) {
        return Err(invalid("give one of after/before, position or clear"));
    }
    let store = &*state.store;
    let task = if r.clear {
        rank::clear_open(store, id).await.map_err(rank_err)?
    } else if let Some(to) = r.position {
        let task = store
            .get_task(id)
            .await
            .map_err(internal)?
            .ok_or_else(|| not_found("task"))?;
        if task.status != TaskStatus::Open {
            return Err(rank_err(RankError::NotOpen));
        }
        let group: Vec<TaskId> = rank::queue(store, project)
            .await
            .map_err(internal)?
            .into_iter()
            .find(|g| g.priority == task.priority)
            .map(|g| g.picks.into_iter().map(|p| p.task.id).collect())
            .unwrap_or_default();
        match rank::neighbours(&group, id, to)
            .ok_or_else(|| invalid("the task is not in this project's Queue"))?
        {
            Some((after, before)) => rank::move_task(store, id, after, before)
                .await
                .map_err(rank_err)?,
            None => task,
        }
    } else {
        // A backlog task ranks on the Backlog page, not here. `project` only picks the
        // neighbours: a rank orders its priority across every project, as the web UI's
        // filtered Queue does (docs/operator-api.md, "Board and Queue": "With `project`, the
        // neighbours come from that project's Queue").
        rank::move_task(store, id, after, before)
            .await
            .map_err(rank_err)?
    };
    state
        .bus
        .emit(crate::events::Event::QueueRanked { ranked: id })
        .await;
    let queue = queue_of(&state, project).await?;
    let group = queue
        .groups
        .iter()
        .find(|g| g.priority == task.priority.as_str());
    Ok(Json(QueueRanked {
        position: group
            .and_then(|g| {
                g.items
                    .iter()
                    .position(|i| i.task.id == task.id.to_string())
            })
            .map(|i| i + 1),
        of: group.map_or(0, |g| g.items.len()),
        task: TaskView::from(&task),
    }))
}
