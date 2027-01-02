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
    DeliveryStage, PlanState, PrState, Priority, ProjectId, Task, TaskId, TaskPr, TaskStatus,
};
use crate::service::delivery::readiness::{Blocker, MergeReason, Readiness};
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
    sub: impl Fn(TaskStatus) -> bool,
    lease: Option<(i64, i64)>,
) -> u8 {
    if urgent {
        0
    } else if task.status == TaskStatus::Planning && task.plan_state == PlanState::Submitted {
        1
    } else if task.status == TaskStatus::Blocked || sub(TaskStatus::Blocked) {
        2
    } else if task.status == TaskStatus::Review || sub(TaskStatus::Review) {
        3
    } else if lease.is_some_and(|(left, ttl)| left <= 0 || left * 5 < ttl) {
        4
    } else {
        5
    }
}

/// A status column's order (all but Done): attention first, then priority; ties keep the
/// column's order. `has_child(task, status)`: the task has a subtask in `status`.
pub fn order_by_attention(
    tasks: &mut [Task],
    urgent: &HashSet<TaskId>,
    has_child: impl Fn(TaskId, TaskStatus) -> bool,
    now: OffsetDateTime,
    default_ttl: Duration,
) {
    // Stable, so ties keep the column's order.
    tasks.sort_by_cached_key(|t| {
        let at = attention(
            t,
            urgent.contains(&t.id),
            |s| has_child(t.id, s),
            lease(now, default_ttl, t),
        );
        (at, std::cmp::Reverse(t.priority.rank()))
    });
}

/// The stage a delivery card shows and whether it is still "waiting for" it: a delivering
/// task's stage column by its project's `enabled` stages (the board's placement rule); any
/// other task's own stage, reached.
pub fn shown_stage(enabled: &[DeliveryStage], task: &Task) -> Option<(DeliveryStage, bool)> {
    if task.status == TaskStatus::Delivering {
        stage_column(enabled, task.delivery_stage)
    } else {
        task.delivery_stage.map(|s| (s, false))
    }
}

/// The single Shipping column in its order, with the PR rows read to judge it.
#[derive(Debug, Clone)]
pub struct Shipping {
    /// Each card's task and ship tag (without its merge risk, which orders nothing), in
    /// order: those needing you (a merge, a stuck delivery, urgent mail) first, then by
    /// [`ShipTag::order`], then priority; ties keep the store's order.
    pub cards: Vec<(Task, ShipTag)>,
    /// The `task_prs` rows of every card.
    pub rows: Vec<TaskPr>,
}

impl Delivery {
    /// The stage a card of this board shows ([`shown_stage`] by its project's stages).
    pub fn shown_stage(&self, task: &Task) -> Option<(DeliveryStage, bool)> {
        let own = self
            .enabled
            .get(&task.project_id)
            .map_or(&[][..], Vec::as_slice);
        shown_stage(own, task)
    }

    /// The Shipping column's cards, tagged and ordered. The PR rows are read once: they
    /// judge the merge tags (GitHub projects, with the queue removals and review threads
    /// only the snapshots show, read from `engine_host`) and the stuck ones.
    pub async fn shipping_order(
        &self,
        store: &dyn Store,
        engine_host: &str,
        urgent: &HashSet<TaskId>,
        now: OffsetDateTime,
    ) -> StoreResult<Shipping> {
        let ids: Vec<TaskId> = self.shipping.iter().map(|t| t.id).collect();
        let rows = if ids.is_empty() {
            Vec::new()
        } else {
            store.task_prs(&ids).await?
        };
        let mut stacks: HashMap<TaskId, Vec<TaskPr>> = HashMap::new();
        for p in &rows {
            stacks.entry(p.task_id).or_default().push(p.clone());
        }
        let github = |t: &Task| self.github.contains(&t.project_id);
        let github_tasks: HashSet<TaskId> = self
            .shipping
            .iter()
            .filter(|t| github(t))
            .map(|t| t.id)
            .collect();
        let removal_rows: Vec<TaskPr> = rows
            .iter()
            .filter(|pr| github_tasks.contains(&pr.task_id))
            .cloned()
            .collect();
        let removals = if removal_rows.is_empty() {
            HashMap::new()
        } else {
            crate::service::delivery::readiness::snapshot_blockers(
                store,
                engine_host,
                &removal_rows,
            )
            .await?
        };
        let tagged: Vec<(Task, ShipTag)> = self
            .shipping
            .iter()
            .map(|t| {
                let tag = if t.status == TaskStatus::Delivering {
                    let own = self
                        .enabled
                        .get(&t.project_id)
                        .map_or(&[][..], Vec::as_slice);
                    ShipTag::of(own, t.delivery_stage)
                } else {
                    ShipTag::AgentWorking
                };
                (t.clone(), tag)
            })
            .collect();
        // The projects whose merged tasks wait on releases they never record: read only
        // when a task here waits for a release.
        let no_releases: HashSet<ProjectId> = if tagged
            .iter()
            .any(|(_, tag)| *tag == ShipTag::WaitingRelease)
        {
            crate::service::delivery::stuck::no_release_projects(store, now)
                .await?
                .into_iter()
                .map(|p| p.project_id)
                .collect()
        } else {
            HashSet::new()
        };
        let mut cards: Vec<(Task, ShipTag)> = tagged
            .into_iter()
            .map(|(t, tag)| {
                let stack = stacks.get(&t.id).map_or(&[][..], Vec::as_slice);
                let tag = tag.with_snapshot_blockers(stack, &removals, github(&t), t.status);
                let tag = if t.status == TaskStatus::Delivering {
                    tag.with_stuck(stack, no_releases.contains(&t.project_id))
                } else {
                    tag
                };
                (t, tag)
            })
            .collect();
        // Stable: ties keep the store's order.
        cards.sort_by_cached_key(|(t, tag)| {
            (
                !(tag.needs_you() || urgent.contains(&t.id)),
                tag.order(),
                std::cmp::Reverse(t.priority.rank()),
            )
        });
        Ok(Shipping { cards, rows })
    }
}

/// The risk tier auto-merge decided for a PR (`risk_tiers::classify`, its gate 6), as the
/// board's "Ready to merge" tag names it (`ui::auto_merge` words it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeRisk {
    /// A high-risk path: auto-merge leaves the merge to the owner.
    High,
    /// It cleared every gate, risk included: auto-merge takes it.
    Low,
    /// High risk with a current owner approval.
    Approved,
    /// High risk whose approval is absent or has lapsed.
    ApprovalNeededAgain,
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
}
