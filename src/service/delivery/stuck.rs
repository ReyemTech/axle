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
/// The engine mark set once the closed-PR note is in the thread, so later passes skip the
/// PR at that head without reading the thread again.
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

/// The projects with Released on and a delivering task whose own furthest stage (its
/// `task_stages`, not the `delivery_stage` a parent derives from its children) is Merged,
/// where either the release source is `none`, or the oldest such merge is
/// `NO_RELEASE_AFTER` old and no version has been recorded since it.
pub async fn no_release_projects(
    store: &dyn Store,
    now: OffsetDateTime,
) -> StoreResult<Vec<NoReleases>> {
    scan(store, None, now).await
}

/// `no_release_projects` for `project` alone (one card's tag), reading only its tasks.
pub async fn no_release_project(
    store: &dyn Store,
    project: ProjectId,
    now: OffsetDateTime,
) -> StoreResult<Option<NoReleases>> {
    Ok(scan(store, Some(project), now).await?.pop())
}

async fn scan(
    store: &dyn Store,
    only: Option<ProjectId>,
    now: OffsetDateTime,
) -> StoreResult<Vec<NoReleases>> {
    let on: Vec<_> = store
        .list_project_delivery()
        .await?
        .into_iter()
        .filter(|d| d.stages.contains(&DeliveryStage::Released))
        .filter(|d| only.is_none_or(|p| p == d.project_id))
        .collect();
    if on.is_empty() {
        return Ok(Vec::new());
    }
    let merged: Vec<_> = store
        .list_tasks(&TaskFilter {
            project: only,
            status: Some(TaskStatus::Delivering),
            ..TaskFilter::default()
        })
        .await?
        .into_iter()
        .filter(|t| on.iter().any(|d| d.project_id == t.project_id))
        .collect();
    if merged.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<TaskId> = merged.iter().map(|t| t.id).collect();
    // Each task's own stages: a parent shows the minimum of its children, so its own PR's
    // furthest stage decides (none for a parent that only follows its children).
    let mut own: HashMap<TaskId, (DeliveryStage, Option<OffsetDateTime>)> = HashMap::new();
    for r in store.task_stages_of(&ids).await? {
        let e = own.entry(r.task_id).or_insert((r.stage, None));
        e.0 = e.0.max(r.stage);
        if r.stage == DeliveryStage::Merged {
            e.1 = Some(r.reached_at);
        }
    }
    let at: HashMap<TaskId, OffsetDateTime> = own
        .into_iter()
        .filter_map(|(id, (furthest, merged))| {
            (furthest == DeliveryStage::Merged)
                .then_some(merged)
                .flatten()
                .map(|a| (id, a))
        })
        .collect();
    let mut waiting = Vec::new();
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
        waiting.push((d, tasks, oldest));
    }
    // One versions read for every project that needs it, split up below.
    let checked = |source: &ReleaseSource, oldest: OffsetDateTime| {
        *source != ReleaseSource::None && now - oldest >= NO_RELEASE_AFTER
    };
    let until = now + Duration::seconds(1);
    let versions = match waiting
        .iter()
        .filter(|(d, _, oldest)| checked(&d.release_source, *oldest))
        .map(|(_, _, oldest)| *oldest)
        .min()
    {
        Some(since) => {
            store
                .release_cadence(&DeliveryMergeFilter {
                    project: only,
                    since,
                    until,
                })
                .await?
                .versions
        }
        None => Vec::new(),
    };
    let mut found = Vec::new();
    for (d, tasks, oldest) in waiting {
        let fires = d.release_source == ReleaseSource::None
            || (checked(&d.release_source, oldest)
                && !versions.iter().any(|v| {
                    v.project_id == d.project_id && v.released_at >= oldest && v.released_at < until
                }));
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
    /// has been closed without merging for `PR_CLOSED_GRACE`. The note goes in first, keyed
    /// by its subject (`insert_message_once`, so workers running together post it once and
    /// only the one that posted it wakes); the `PR_CLOSED_RULE` mark is set after, so a pass
    /// that fails or stops before the note is in tries again next time. A failure for one
    /// task is logged and the rest go on. Returns how many it noted.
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
        // The stuck tasks, each with its current PR and that PR's key.
        let mut stuck = Vec::new();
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
            stuck.push((t, pr.clone(), number, key));
        }
        if stuck.is_empty() {
            return Ok(0);
        }
        let keys: Vec<PrKey> = stuck.iter().map(|(.., k)| k.clone()).collect();
        let marks = self.store.engine_marks_of(&keys).await?;
        let mut noted = 0;
        for (t, pr, number, key) in stuck {
            let head = pr.head_sha.as_deref().unwrap_or_default();
            if marks
                .iter()
                .any(|m| m.key == key && m.rule == PR_CLOSED_RULE && m.head_sha == head)
            {
                continue;
            }
            match self.closed_pr_note(&t, &pr, number, &key, head, now).await {
                Ok(true) => noted += 1,
                Ok(false) => {}
                Err(e) => eprintln!("axl: closed-PR note for task {}: {e}", t.id),
            }
        }
        Ok(noted)
    }

    /// The closed-PR note for `task`, its wake when this call posted it, then the mark.
    /// Whether this call posted the note.
    async fn closed_pr_note(
        &self,
        task: &crate::domain::Task,
        pr: &TaskPr,
        number: i64,
        key: &PrKey,
        head: &str,
        now: OffsetDateTime,
    ) -> Result<bool, DeliveryError> {
        let held = super::followup::owner_lines(&*self.store, task, now).await;
        let mut body = format!(
            "PR #{number} ({}) was closed without merging, and the task has no other open or \
             merged PR, so it can never leave In PR on its own. Link a replacement PR with \
             `task_update {{ pr }}`, or say in this thread why the task is done without one. \
             The owner sees a \"PR closed unmerged\" card with Complete anyway, Back to open \
             and Cancel.",
            pr.url
        );
        if !held.is_empty() {
            body = format!("{body}\n{held}");
        }
        let note = self.system_note(
            task,
            // The head in the subject: `insert_message_once` dedupes by subject, so a PR
            // reopened, pushed and closed again is noted again.
            match head.get(..7).unwrap_or(head) {
                "" => format!("PR #{number} closed without merging"),
                short => format!("PR #{number} closed without merging at {short}"),
            },
            body,
            true,
        );
        let posted = self.store.insert_message_once(&note).await?;
        if let Some(note) = &posted {
            self.notifier().message_created(note).await;
            self.notifier()
                .changed(task, TaskEventKind::CiChanged)
                .await;
            self.wake_for_github(task, WakeTrigger::PrClosed).await;
        }
        let detail = serde_json::json!({ "task": task.id.to_string() });
        self.store
            .put_engine_mark(&EngineMarkWrite {
                key,
                head_sha: head,
                rule: PR_CLOSED_RULE,
                detail: &detail,
                now,
            })
            .await?;
        Ok(posted.is_some())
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
