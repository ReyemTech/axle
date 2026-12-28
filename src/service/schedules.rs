//! The recurring-task ticker: creates the tasks `work.schedules` asks for.
//!
//! Each fired slot is an external ref (`source` [`SOURCE`], `host` `<project id>/<schedule
//! name>`, `external_id` the slot in local time, `2026-12-14T09:00`), written in the same
//! transaction as its task. Its primary key is the "already fired" ledger: a slot creates
//! at most one task, across restarts and replicas, and the newest ref says which slot fired
//! last (see [`crate::schedule::due_slot`]).

use std::sync::Arc;

use time::{OffsetDateTime, PrimitiveDateTime, format_description::BorrowedFormatItem};

use crate::clock::Clock;
use crate::domain::{Project, Task, TaskStatus};
use crate::http::Shutdown;
use crate::schedule::{Schedule, due_slot};
use crate::service::settings;
use crate::service::task_sources::route_to_job;
use crate::service::tasks::{NewTask, TaskService};
use crate::store::{ExternalRefDraft, Store, StoreError};

/// The `external_refs.source` of a schedule's runs.
pub const SOURCE: &str = "schedule";
/// How often the ticker looks for due slots.
pub const TICK: std::time::Duration = std::time::Duration::from_secs(60);
const SLOT: &[BorrowedFormatItem<'static>] =
    time::macros::format_description!("[year]-[month]-[day]T[hour]:[minute]");

pub struct ScheduleService {
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
    tasks: Arc<TaskService>,
}

impl ScheduleService {
    pub fn new(store: Arc<dyn Store>, clock: Arc<dyn Clock>, tasks: Arc<TaskService>) -> Self {
        Self {
            store,
            clock,
            tasks,
        }
    }

    /// Runs `tick` every [`TICK`] until `shutdown` fires; a failed pass is logged.
    pub(crate) async fn run_ticker(self: Arc<Self>, shutdown: Shutdown) {
        let mut every = tokio::time::interval(TICK);
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = every.tick() => {
                    if let Err(e) = self.tick().await {
                        eprintln!("axl: schedule pass failed: {e}");
                    }
                }
                () = shutdown.wait() => break,
            }
        }
    }

    /// One pass over every listed project's schedules; returns the tasks it created. A
    /// schedule that fails (its task refused) is logged and the others still run.
    pub async fn tick(&self) -> Result<Vec<Task>, StoreError> {
        let all = settings::all_effective(&*self.store).await?;
        let now = self.clock.now();
        let mut created = vec![];
        for project in self.store.list_projects().await? {
            if !project.listed() {
                continue;
            }
            for schedule in all.get(Some(project.id)).schedules() {
                match self.fire(&project, &schedule, now).await {
                    Ok(task) => created.extend(task),
                    Err(e) => eprintln!(
                        "axl: schedule {} of {} failed: {e}",
                        schedule.name, project.key
                    ),
                }
            }
        }
        Ok(created)
    }

    /// Creates the schedule's task for its due slot, if one is due and `if_open` lets it.
    async fn fire(
        &self,
        project: &Project,
        schedule: &Schedule,
        now: OffsetDateTime,
    ) -> Result<Option<Task>, Box<dyn std::error::Error + Send + Sync>> {
        let host = format!("{}/{}", project.id, schedule.name);
        let last = self.store.latest_external_ref(SOURCE, &host).await?;
        let last_slot = last
            .as_ref()
            .and_then(|r| PrimitiveDateTime::parse(&r.external_id, SLOT).ok());
        let Some(slot) = due_slot(&schedule.when, last_slot, self.local(now)) else {
            return Ok(None);
        };
        // `if_open: skip`: wait while the last run is open; once it closes, the latest due
        // slot fires (one catch-up, as after downtime).
        if !schedule.stack
            && let Some(r) = &last
            && let Some(previous) = self.store.get_task(r.task_id).await?
            && !matches!(previous.status, TaskStatus::Done | TaskStatus::Cancelled)
        {
            return Ok(None);
        }
        let external_id = slot.format(SLOT)?;
        let mut new = NewTask {
            project_id: project.id,
            title: schedule.title.clone(),
            body: schedule.body.clone(),
            start_now: schedule.start_now,
            priority: Some(schedule.priority),
            ..NewTask::default()
        };
        let mut source_ref = ExternalRefDraft {
            source: SOURCE.into(),
            host,
            metadata_json: serde_json::json!({"schedule": schedule.name, "slot": external_id})
                .to_string(),
            external_id,
            canonical_url: String::new(),
            created_at: now,
            standing_job_id: None,
            cap: None,
        };
        // The schedule's job routes the task as a task source's does; a disabled or
        // deleted job creates it with none.
        let job = match &schedule.job {
            Some(name) => self
                .store
                .list_standing_jobs(project.id)
                .await?
                .into_iter()
                .find(|j| &j.name == name),
            None => None,
        };
        route_to_job(job.as_ref(), &mut new, &mut source_ref);
        // A ref that is already there (another replica fired the slot) returns its task.
        let task = self.tasks.create_from_source(new, source_ref).await?;
        Ok(Some(task))
    }

    /// `at` as the server's local wall-clock time.
    fn local(&self, at: OffsetDateTime) -> PrimitiveDateTime {
        let t = at.to_offset(self.clock.local_offset(at));
        PrimitiveDateTime::new(t.date(), t.time())
    }
}
