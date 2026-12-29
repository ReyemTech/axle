//! Delivering tasks that can never leave Shipping on their own (`docs/delivery.md`, "Stuck
//! delivery"): every linked PR was closed without merging, or the project has Released on
//! and publishes no releases. Axle only tells: the owner's agent gets one note and wake for
//! closed PRs (`closed_pr_pass`, from the 10-minute `Stalls` job), and Needs you shows a card
//! for each (`ui::needs`). Nothing is completed, cancelled or turned off automatically.

use std::collections::HashMap;

use time::{Duration, OffsetDateTime};

use super::{DeliveryError, DeliveryService};
use crate::domain::{
    DeliveryStage, PrState, ProjectId, ReleaseSource, TaskEventKind, TaskId, TaskPr, TaskStatus,
    WakeTrigger,
};
use crate::store::{
    DeliveryMergeFilter, EngineMarkWrite, PrKey, Store, StoreResult, TaskFilter, current_pr,
};

/// How long every PR of a delivering task must have been closed before its agent is woken
/// and the "PR closed unmerged" card shows: time to link a replacement PR first.
pub const PR_CLOSED_GRACE: Duration = Duration::hours(1);
/// How long the oldest task at Merged waits with no release recorded since its merge before
/// the "No releases" card shows (immediately when the project has no release source).
pub const NO_RELEASE_AFTER: Duration = Duration::days(3);
/// The engine mark that makes the closed-PR note and wake once per PR and head.
pub const PR_CLOSED_RULE: &str = "pr_closed_note";

/// When the last PR of `stack` closed, when every PR in it is closed without merging; `None`
/// when it is empty or any PR is open or merged.
pub fn closed_since(stack: &[TaskPr]) -> Option<OffsetDateTime> {
    if stack.is_empty() || stack.iter().any(|p| p.state != PrState::Closed) {
        return None;
    }
    stack
        .iter()
        .map(|p| p.closed_at.or(p.checked_at).unwrap_or(p.linked_at))
        .max()
}

/// The PR's engine key, from its URL's host (`github.com`).
fn pr_key(pr: &TaskPr) -> Option<PrKey> {
    let host = pr.url.split("://").nth(1)?.split('/').next()?;
    Some(PrKey {
        forge: "github".into(),
        host: host.to_ascii_lowercase(),
        repo_path: pr.repo.to_ascii_lowercase(),
        number: pr.number?,
    })
}

/// A project whose Released stage waits on releases it never records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoReleases {
    pub project_id: ProjectId,
    /// Its delivering tasks at their own Merged stage, oldest merge first.
    pub tasks: Vec<(TaskId, OffsetDateTime)>,
    pub release_source: ReleaseSource,
    pub tag_pattern: Option<String>,
}

impl NoReleases {
    /// The task that has waited longest, and since when.
    pub fn oldest(&self) -> (TaskId, OffsetDateTime) {
        self.tasks[0]
    }
}

/// The projects with Released on and a delivering task at its own Merged stage, where either
/// the release source is `none`, or the oldest such merge is `NO_RELEASE_AFTER` old and no
/// version has been recorded since it.
pub async fn no_release_projects(
    store: &dyn Store,
    now: OffsetDateTime,
) -> StoreResult<Vec<NoReleases>> {
    let on: Vec<_> = store
        .list_project_delivery()
        .await?
        .into_iter()
        .filter(|d| d.stages.contains(&DeliveryStage::Released))
        .collect();
    if on.is_empty() {
        return Ok(Vec::new());
    }
    let merged: Vec<_> = store
        .list_tasks(&TaskFilter {
            status: Some(TaskStatus::Delivering),
            ..TaskFilter::default()
        })
        .await?
        .into_iter()
        .filter(|t| t.delivery_stage == Some(DeliveryStage::Merged))
        .filter(|t| on.iter().any(|d| d.project_id == t.project_id))
        .collect();
    if merged.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<TaskId> = merged.iter().map(|t| t.id).collect();
    // Its own Merged stage: a parent that only follows its children has none.
    let at: HashMap<TaskId, OffsetDateTime> = store
        .task_stages_of(&ids)
        .await?
        .into_iter()
        .filter(|r| r.stage == DeliveryStage::Merged && !r.implied)
        .map(|r| (r.task_id, r.reached_at))
        .collect();
    let mut found = Vec::new();
    for d in on {
        let mut tasks: Vec<(TaskId, OffsetDateTime)> = merged
            .iter()
            .filter(|t| t.project_id == d.project_id)
            .filter_map(|t| at.get(&t.id).map(|a| (t.id, *a)))
            .collect();
        let Some(&(_, oldest)) = tasks.iter().min_by_key(|(id, a)| (*a, *id)) else {
            continue;
        };
        tasks.sort_by_key(|(id, a)| (*a, *id));
        let fires = d.release_source == ReleaseSource::None
            || (now - oldest >= NO_RELEASE_AFTER
                && store
                    .release_cadence(&DeliveryMergeFilter {
                        project: Some(d.project_id),
                        since: oldest,
                        until: now + Duration::seconds(1),
                    })
                    .await?
                    .versions
                    .is_empty());
        if fires {
            found.push(NoReleases {
                project_id: d.project_id,
                tasks,
                release_source: d.release_source,
                tag_pattern: d.tag_pattern,
            });
        }
    }
    Ok(found)
}

impl DeliveryService {
    /// Notes once, and wakes the owner's agent once, for each delivering task whose every PR
    /// has been closed without merging for `PR_CLOSED_GRACE` (`put_engine_mark` per PR and
    /// head guards it, so workers running together post it once). Returns how many it noted.
    pub async fn closed_pr_pass(&self) -> Result<usize, DeliveryError> {
        let now = self.clock.now();
        let delivering = self
            .store
            .list_tasks(&TaskFilter {
                status: Some(TaskStatus::Delivering),
                ..TaskFilter::default()
            })
            .await?;
        if delivering.is_empty() {
            return Ok(0);
        }
        let ids: Vec<TaskId> = delivering.iter().map(|t| t.id).collect();
        let mut stacks: HashMap<TaskId, Vec<TaskPr>> = HashMap::new();
        for p in self.store.task_prs(&ids).await? {
            stacks.entry(p.task_id).or_default().push(p);
        }
        let mut noted = 0;
        for t in delivering {
            let Some(stack) = stacks.get(&t.id) else {
                continue;
            };
            if closed_since(stack).is_none_or(|since| now - since < PR_CLOSED_GRACE) {
                continue;
            }
            let Some(pr) = current_pr(stack) else {
                continue;
            };
            let (Some(number), Some(key)) = (pr.number, pr_key(pr)) else {
                continue;
            };
            let detail = serde_json::json!({ "task": t.id.to_string() });
            let first = self
                .store
                .put_engine_mark(&EngineMarkWrite {
                    key: &key,
                    head_sha: pr.head_sha.as_deref().unwrap_or_default(),
                    rule: PR_CLOSED_RULE,
                    detail: &detail,
                    now,
                })
                .await?;
            if !first {
                continue;
            }
            self.engine_note(
                &t,
                format!("PR #{number} closed without merging"),
                format!(
                    "PR #{number} ({}) was closed without merging, and the task has no other \
                     open or merged PR, so it can never leave In PR on its own. Link a \
                     replacement PR with `task_update {{ pr }}`, or say in this thread why the \
                     task is done without one. The owner sees a \"PR closed unmerged\" card \
                     with Complete anyway, Back to open and Cancel.",
                    pr.url
                ),
                true,
                WakeTrigger::PrClosed,
                TaskEventKind::CiChanged,
                None,
            )
            .await?;
            noted += 1;
        }
        Ok(noted)
    }

    /// Turns the project's Released stage off (`set_stages` without it), so its merged tasks
    /// move on by the stage rules. Already off: nothing changes. Returns the tasks that moved
    /// to `done`.
    pub async fn released_off(
        &self,
        project: &crate::domain::Project,
    ) -> Result<Vec<crate::domain::Task>, DeliveryError> {
        let stages = self.settings(project).await?.stages;
        if !stages.contains(&DeliveryStage::Released) {
            return Ok(Vec::new());
        }
        let kept = stages
            .into_iter()
            .filter(|s| *s != DeliveryStage::Released)
            .collect();
        self.set_stages(project, kept).await
    }
}
