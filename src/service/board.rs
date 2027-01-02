//! Which tasks the board shows in which column, shared by the classic board (`/ui/board`,
//! which turns them into cards) and `GET /v1/operator/board`.
//!
//! Open, Claimed and Done hold top-level tasks (subtasks show on their parent's card);
//! Blocked and Review also hold subtasks, so everything waiting on someone is in its column.
//! Claimed also holds `planning` tasks. Done holds the top-level tasks you have not acked (at
//! most [`DONE_COLUMN_LIMIT`]), newest first. Delivering tasks sit between Review and Done:
//! in one Shipping column (the default), or with `ui.board_delivery_layout = stages` in one
//! column per delivery stage ([`Delivery`]).

use std::collections::{HashMap, HashSet};

use time::{Duration, OffsetDateTime};

use crate::delivery::stages::column as stage_column;
use crate::domain::{
    DeliveryStage, PlanState, PrState, Priority, ProjectId, Task, TaskId, TaskStatus,
};
use crate::service::settings::AllEffective;
use crate::store::{Store, StoreResult, TaskFilter, TaskOrder};

/// The Done column shows at most this many cards (`Ack all` acks exactly these).
pub const DONE_COLUMN_LIMIT: u32 = 50;

/// The status columns, in board order; the delivery columns go before Done.
pub const COLUMNS: [(TaskStatus, &str); 5] = [
    (TaskStatus::Open, "Open"),
    (TaskStatus::Claimed, "Claimed"),
    (TaskStatus::Blocked, "Blocked"),
    (TaskStatus::Review, "Review"),
    (TaskStatus::Done, "Done"),
];

/// The board's filters: one project and one priority, either or both absent.
#[derive(Debug, Clone, Copy, Default)]
pub struct Filter {
    pub project: Option<ProjectId>,
    pub priority: Option<Priority>,
}

/// One delivering task (or claimed task with an open PR) placed in a stage column.
#[derive(Debug, Clone)]
pub struct Placed {
    /// The stage column it sits in.
    pub column: DeliveryStage,
    /// Its own stage column, by its own project's stages.
    pub own: DeliveryStage,
    pub task: Task,
    /// It has reached no enabled stage: "waiting for" `own`.
    pub waiting: bool,
}

/// The delivery side of the board: which stage columns exist, and which `delivering` task
/// sits in which. A task is placed by its own project's stages. On a board filtered to
/// another project it spans, that column may be missing: the task then sits in the board's
/// nearest stage column below it, keeping its own stage word, or in Review.
#[derive(Debug, Clone)]
pub struct Delivery {
    /// The stage columns, in stage order: the project's enabled stages, or the union.
    pub stages: Vec<DeliveryStage>,
    /// Each project's enabled stages.
    pub enabled: HashMap<ProjectId, Vec<DeliveryStage>>,
    /// The projects whose delivery reads GitHub.
    pub github: HashSet<ProjectId>,
    /// Delivering tasks per stage column (with stage columns, the claimed tasks in PR too).
    pub placed: Vec<Placed>,
    /// Delivering tasks with no stage column on this board: shown in Review.
    pub stranded: Vec<Task>,
    /// The single Shipping column: every delivering task shown, in the store's order, then
    /// the claimed tasks with an open PR.
    pub shipping: Vec<Task>,
    /// Top-level `claimed` tasks with an open linked PR, shown with the delivering work
    /// (Shipping, or the In PR column) instead of in Claimed.
    pub in_pr_claimed: HashSet<TaskId>,
}

impl Delivery {
    /// `stage_columns`: the board shows one column per stage (else the Shipping column).
    pub async fn load(store: &dyn Store, f: Filter, stage_columns: bool) -> StoreResult<Self> {
        let deliveries = store.list_project_delivery().await?;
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
            .filter(|(id, _)| f.project.is_none_or(|p| p == **id))
            .flat_map(|(_, s)| s.iter().copied())
            .collect();
        stages.sort();
        stages.dedup();
        let delivering = store
            .list_tasks(&TaskFilter {
                project: f.project,
                priority: f.priority,
                status: Some(TaskStatus::Delivering),
                ..TaskFilter::default()
            })
            .await?;
        let ids: HashSet<TaskId> = delivering.iter().map(|t| t.id).collect();
        let own = |p: ProjectId| enabled.get(&p).map_or(&[][..], Vec::as_slice);
        let place = |own: &[DeliveryStage], stage: Option<DeliveryStage>| {
            stage_column(own, stage).and_then(|(stage, waiting)| {
                let column = stages.iter().copied().rfind(|s| *s <= stage)?;
                Some((column, stage, waiting))
            })
        };
        let (mut placed, mut stranded, mut shipping) = (Vec::new(), Vec::new(), Vec::new());
        for t in delivering {
            // A parent that follows its children shows once.
            if t.parent_id.is_some_and(|p| ids.contains(&p)) {
                continue;
            }
            shipping.push(t.clone());
            match place(own(t.project_id), t.delivery_stage) {
                Some((column, own, waiting)) => placed.push(Placed {
                    column,
                    own,
                    task: t,
                    waiting,
                }),
                None => stranded.push(t),
            }
        }
        // Claimed tasks with an open PR (kept claimed through review rounds) are in PR in
        // all but status: they sit where a delivering task in PR would, when their project
        // has delivery stages and, with stage columns, the board has a column for them.
        let mut claimed = store
            .list_tasks(&TaskFilter {
                project: f.project,
                priority: f.priority,
                status: Some(TaskStatus::Claimed),
                top_level: true,
                ..TaskFilter::default()
            })
            .await?;
        claimed.retain(|t| !own(t.project_id).is_empty());
        let ids: Vec<TaskId> = claimed.iter().map(|t| t.id).collect();
        let open: HashSet<TaskId> = if ids.is_empty() {
            HashSet::new()
        } else {
            store
                .task_prs(&ids)
                .await?
                .into_iter()
                .filter(|p| p.state == PrState::Open && p.merged_at.is_none())
                .map(|p| p.task_id)
                .collect()
        };
        let mut in_pr_claimed = HashSet::new();
        for t in claimed.into_iter().filter(|t| open.contains(&t.id)) {
            if stage_columns {
                if let Some((column, own, waiting)) =
                    place(own(t.project_id), Some(DeliveryStage::InPr))
                {
                    in_pr_claimed.insert(t.id);
                    placed.push(Placed {
                        column,
                        own,
                        task: t,
                        waiting,
                    });
                }
            } else {
                in_pr_claimed.insert(t.id);
                shipping.push(t);
            }
        }
        Ok(Self {
            stages,
            enabled,
            github,
            placed,
            stranded,
            shipping,
            in_pr_claimed,
        })
    }

    /// The tasks of stage column `stage`, highest priority first (ties keep the store's
    /// order).
    pub fn in_stage(&self, stage: DeliveryStage) -> Vec<&Placed> {
        let mut here: Vec<&Placed> = self.placed.iter().filter(|p| p.column == stage).collect();
        here.sort_by_key(|p| std::cmp::Reverse(p.task.priority.rank()));
        here
    }
}

/// The Done column's counts: what you have not acked.
#[derive(Debug, Clone, Copy)]
pub struct DoneCounts {
    /// Top-level unseen done tasks (may exceed the tasks listed).
    pub unseen: u64,
    /// Auto-acked unseen done tasks, subtasks included.
    pub auto_unseen: u64,
}

/// The tasks of status column `status`, in the column's store order (the board then puts
/// those asking for attention first, see [`attention`]), with the Done column's counts.
/// With stage columns, Review also holds the stranded delivering tasks.
pub async fn status_tasks(
    store: &dyn Store,
    f: Filter,
    status: TaskStatus,
    delivery: &Delivery,
    stage_columns: bool,
    all_settings: &AllEffective,
    now: OffsetDateTime,
) -> StoreResult<(Vec<Task>, Option<DoneCounts>)> {
    let list = |status| TaskFilter {
        project: f.project,
        priority: f.priority,
        status: Some(status),
        ..TaskFilter::default()
    };
    let mut done = None;
    let mut tasks = if status == TaskStatus::Done {
        let mut unseen = TaskFilter {
            top_level: true,
            order: TaskOrder::DoneNewest,
            ..list(TaskStatus::Done)
        };
        all_settings.done_filter(&mut unseen, false, now);
        let mut auto = list(TaskStatus::Done);
        all_settings.done_filter(&mut auto, true, now);
        let auto_unseen = store.count_tasks(&auto).await?;
        done = Some(DoneCounts {
            unseen: store.count_tasks(&unseen).await?,
            auto_unseen,
        });
        store
            .list_tasks(&TaskFilter {
                limit: Some(DONE_COLUMN_LIMIT),
                ..unseen
            })
            .await?
    } else {
        store.list_tasks(&list(status)).await?
    };
    if status == TaskStatus::Claimed {
        tasks.extend(store.list_tasks(&list(TaskStatus::Planning)).await?);
        tasks.sort_by_key(|t| (t.created_at, t.id));
    }
    let mut tasks: Vec<Task> = tasks
        .into_iter()
        .filter(|t| {
            t.parent_id.is_none() || matches!(status, TaskStatus::Blocked | TaskStatus::Review)
        })
        // A claimed task with an open PR shows in Shipping or In PR instead.
        .filter(|t| !delivery.in_pr_claimed.contains(&t.id))
        .collect();
    if status == TaskStatus::Review && stage_columns {
        // A delivering task with no stage column to sit in must never be invisible.
        tasks.extend(delivery.stranded.iter().cloned());
    }
    Ok((tasks, done))
}

/// The work requests awaiting approval: the lane above the Open column's cards, highest
/// priority first, then oldest.
pub async fn requested(store: &dyn Store, f: Filter) -> StoreResult<Vec<Task>> {
    let mut asks = store
        .list_tasks(&TaskFilter {
            project: f.project,
            priority: f.priority,
            status: Some(TaskStatus::Requested),
            ..TaskFilter::default()
        })
        .await?;
    asks.retain(|t| t.parent_id.is_none());
    asks.sort_by_key(|t| (std::cmp::Reverse(t.priority.rank()), t.created_at, t.id));
    Ok(asks)
}

/// A running lease of a `claimed` or `planning` task: `(seconds left, its full length)`.
pub fn lease(now: OffsetDateTime, default_ttl: Duration, task: &Task) -> Option<(i64, i64)> {
    if !matches!(task.status, TaskStatus::Claimed | TaskStatus::Planning) {
        return None;
    }
    let until = task.lease_expires_at?;
    let ttl = task.lease_ttl.unwrap_or(default_ttl).whole_seconds().max(1);
    Some(((until - now).whole_seconds().clamp(0, ttl), ttl))
}

/// How urgently a card asks for attention (lower first): urgent mail in its thread, a plan
/// awaiting the human, blocked (itself or a subtask: `sub`), in review (itself or a
/// subtask), a lease expired or under a fifth left, then everything else.
pub fn attention(
    task: &Task,
    urgent: bool,
    sub: impl Fn(&str) -> bool,
    lease: Option<(i64, i64)>,
) -> u8 {
    if urgent {
        0
    } else if task.status == TaskStatus::Planning && task.plan_state == PlanState::Submitted {
        1
    } else if task.status == TaskStatus::Blocked || sub("blocked") {
        2
    } else if task.status == TaskStatus::Review || sub("review") {
        3
    } else if lease.is_some_and(|(left, ttl)| left <= 0 || left * 5 < ttl) {
        4
    } else {
        5
    }
}
