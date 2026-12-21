//! Standing jobs (`store::standing_jobs` holds the types).

use sqlx::Row;
use sqlx::sqlite::SqliteRow;
use time::OffsetDateTime;

use crate::domain::{ProjectId, StandingJobId, TaskId};
use crate::store::{
    StandingJob, StandingJobDraft, StandingJobSource, StandingJobWrite, StoreResult,
    TaskStandingJob,
};

use super::SqliteStore;
use super::common::{live_project, ts, uuid_of};

macro_rules! cols {
    () => {
        "id, project_id, name, instructions, pin_host, pin_harness, enabled, close_issue_on_cancel, created_at, \
         updated_at"
    };
}

fn job_from(r: &SqliteRow) -> StoreResult<StandingJob> {
    Ok(StandingJob {
        id: uuid_of(r.try_get("id")?)?,
        project_id: uuid_of(r.try_get("project_id")?)?,
        name: r.try_get("name")?,
        instructions: r.try_get("instructions")?,
        pin_host: r.try_get("pin_host")?,
        pin_harness: r.try_get("pin_harness")?,
        enabled: r.try_get("enabled")?,
        close_issue_on_cancel: r.try_get("close_issue_on_cancel")?,
        created_at: ts::dec(r.try_get("created_at")?)?,
        updated_at: ts::dec(r.try_get("updated_at")?)?,
    })
}

fn name_taken(e: &sqlx::Error) -> bool {
    matches!(e, sqlx::Error::Database(d) if d.is_unique_violation())
}

/// Whether a job other than `except` named `name` lives in `project` (a survivor) or in a
/// project folded into it: the unique index sees only one `project_id`, so a folded
/// project's jobs are checked here, inside the caller's write transaction.
async fn name_in_use(
    c: &mut sqlx::SqliteConnection,
    in_scope: &str,
    project: ProjectId,
    name: &str,
    except: Option<StandingJobId>,
) -> StoreResult<bool> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM standing_jobs WHERE scope_id = ?1 AND name = ?3 AND id <> ?4 \
         AND (project_id = ?2 OR project_id IN \
         (SELECT id FROM projects WHERE scope_id = ?1 AND merged_into = ?2))",
    )
    .bind(in_scope)
    .bind(project.to_string())
    .bind(name)
    .bind(except.map(|e| e.to_string()).unwrap_or_default())
    .fetch_one(&mut *c)
    .await?;
    Ok(n > 0)
}

/// Makes `sources` of `project` the bindings that route to `job`, inside the caller's write
/// transaction: every other binding of the job is cleared.
async fn bind_sources(
    c: &mut sqlx::SqliteConnection,
    in_scope: &str,
    job: StandingJobId,
    project: ProjectId,
    sources: &[(String, String)],
) -> StoreResult<()> {
    sqlx::query(
        "UPDATE project_task_sources SET standing_job_id = NULL \
         WHERE scope_id = ?1 AND standing_job_id = ?2",
    )
    .bind(in_scope)
    .bind(job.to_string())
    .execute(&mut *c)
    .await?;
    for (source, host) in sources {
        sqlx::query(
            "UPDATE project_task_sources SET standing_job_id = ?2 \
             WHERE scope_id = ?1 AND project_id = ?3 AND source = ?4 AND host = ?5",
        )
        .bind(in_scope)
        .bind(job.to_string())
        .bind(project.to_string())
        .bind(source)
        .bind(host)
        .execute(&mut *c)
        .await?;
    }
    Ok(())
}

impl SqliteStore {
    pub(super) async fn create_standing_job(
        &self,
        d: &StandingJobDraft<'_>,
    ) -> StoreResult<StandingJobWrite> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let project = live_project(&mut tx, in_scope, d.project).await?;
        if name_in_use(&mut tx, in_scope, project, d.name, None).await? {
            return Ok(StandingJobWrite::NameTaken);
        }
        let row = sqlx::query(concat!(
            "INSERT INTO standing_jobs (scope_id, id, project_id, name, instructions, pin_host, \
             pin_harness, enabled, close_issue_on_cancel, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, ?8, ?9, ?9) RETURNING ",
            cols!()
        ))
        .bind(in_scope)
        .bind(StandingJobId::new().to_string())
        .bind(project.to_string())
        .bind(d.name)
        .bind(d.instructions)
        .bind(d.pin_host)
        .bind(d.pin_harness)
        .bind(d.close_issue_on_cancel)
        .bind(ts::enc(d.now))
        .fetch_one(&mut *tx)
        .await;
        let job = match row {
            Ok(r) => job_from(&r)?,
            Err(e) if name_taken(&e) => return Ok(StandingJobWrite::NameTaken),
            Err(e) => return Err(e.into()),
        };
        if let Some(sources) = d.sources {
            bind_sources(&mut tx, in_scope, job.id, project, sources).await?;
        }
        tx.commit().await?;
        Ok(StandingJobWrite::Saved(job))
    }

    pub(super) async fn update_standing_job(
        &self,
        d: &StandingJobDraft<'_>,
    ) -> StoreResult<StandingJobWrite> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let current: Option<String> = sqlx::query_scalar(
            "SELECT project_id FROM standing_jobs WHERE scope_id = ?1 AND id = ?2",
        )
        .bind(in_scope)
        .bind(d.id.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        let Some(current) = current else {
            return Ok(StandingJobWrite::NotFound);
        };
        let project = live_project(&mut tx, in_scope, uuid_of(&current)?).await?;
        if name_in_use(&mut tx, in_scope, project, d.name, Some(d.id)).await? {
            return Ok(StandingJobWrite::NameTaken);
        }
        let row = sqlx::query(concat!(
            "UPDATE standing_jobs SET name = ?3, instructions = ?4, pin_host = ?5, \
             pin_harness = ?6, close_issue_on_cancel = ?7, updated_at = ?8 WHERE scope_id = ?1 AND id = ?2 RETURNING ",
            cols!()
        ))
        .bind(in_scope)
        .bind(d.id.to_string())
        .bind(d.name)
        .bind(d.instructions)
        .bind(d.pin_host)
        .bind(d.pin_harness)
        .bind(d.close_issue_on_cancel)
        .bind(ts::enc(d.now))
        .fetch_optional(&mut *tx)
        .await;
        let job = match row {
            Ok(Some(r)) => job_from(&r)?,
            Ok(None) => return Ok(StandingJobWrite::NotFound),
            Err(e) if name_taken(&e) => return Ok(StandingJobWrite::NameTaken),
            Err(e) => return Err(e.into()),
        };
        if let Some(sources) = d.sources {
            bind_sources(&mut tx, in_scope, job.id, project, sources).await?;
        }
        tx.commit().await?;
        Ok(StandingJobWrite::Saved(job))
    }

    pub(super) async fn list_standing_jobs(
        &self,
        project: ProjectId,
    ) -> StoreResult<Vec<StandingJob>> {
        let in_scope = self.db.scope();
        let mut c = self.db.read().await?;
        let project = live_project(&mut c, in_scope, project).await?;
        let rows = sqlx::query(concat!(
            "SELECT ",
            cols!(),
            " FROM standing_jobs WHERE scope_id = ?1 AND (project_id = ?2 OR project_id IN \
             (SELECT id FROM projects WHERE scope_id = ?1 AND merged_into = ?2)) \
             ORDER BY name, id"
        ))
        .bind(in_scope)
        .bind(project.to_string())
        .fetch_all(&mut *c)
        .await?;
        rows.iter().map(job_from).collect()
    }

    pub(super) async fn get_standing_job(
        &self,
        id: StandingJobId,
    ) -> StoreResult<Option<StandingJob>> {
        let mut c = self.db.read().await?;
        let row = sqlx::query(concat!(
            "SELECT ",
            cols!(),
            " FROM standing_jobs WHERE scope_id = ?1 AND id = ?2"
        ))
        .bind(self.db.scope())
        .bind(id.to_string())
        .fetch_optional(&mut *c)
        .await?;
        row.as_ref().map(job_from).transpose()
    }

    pub(super) async fn set_standing_job_enabled(
        &self,
        id: StandingJobId,
        enabled: bool,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let n = sqlx::query(
            "UPDATE standing_jobs SET enabled = ?3, updated_at = ?4 \
             WHERE scope_id = ?1 AND id = ?2",
        )
        .bind(self.db.scope())
        .bind(id.to_string())
        .bind(enabled)
        .bind(ts::enc(now))
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(n > 0)
    }

    pub(super) async fn list_task_standing_jobs(
        &self,
        tasks: &[TaskId],
    ) -> StoreResult<Vec<TaskStandingJob>> {
        if tasks.is_empty() {
            return Ok(Vec::new());
        }
        let ids = serde_json::to_string(&tasks.iter().map(ToString::to_string).collect::<Vec<_>>())
            .expect("ids serialize");
        let mut c = self.db.read().await?;
        let rows = sqlx::query(
            "SELECT t.id AS task_id, j.id AS job_id, j.project_id, j.name \
             FROM tasks t JOIN standing_jobs j ON j.scope_id = ?1 AND j.id = t.standing_job_id \
             WHERE t.scope_id = ?1 AND t.id IN (SELECT value FROM json_each(?2)) \
             AND t.standing_job_id IS NOT NULL",
        )
        .bind(self.db.scope())
        .bind(ids)
        .fetch_all(&mut *c)
        .await?;
        rows.iter()
            .map(|r| {
                Ok(TaskStandingJob {
                    task_id: uuid_of(r.try_get("task_id")?)?,
                    job_id: uuid_of(r.try_get("job_id")?)?,
                    project_id: uuid_of(r.try_get("project_id")?)?,
                    name: r.try_get("name")?,
                })
            })
            .collect()
    }

    pub(super) async fn list_pinned_standing_jobs(&self) -> StoreResult<Vec<StandingJob>> {
        let mut c = self.db.read().await?;
        // A folded project's jobs read as its survivor's, as `list_standing_jobs` lists them.
        let rows = sqlx::query(
            "SELECT j.id, COALESCE(p.merged_into, j.project_id) AS project_id, j.name, \
             j.instructions, j.pin_host, j.pin_harness, j.enabled, j.close_issue_on_cancel, j.created_at, j.updated_at \
             FROM standing_jobs j \
             LEFT JOIN projects p ON p.scope_id = ?1 AND p.id = j.project_id \
             WHERE j.scope_id = ?1 AND j.enabled = 1 \
             AND (j.pin_host IS NOT NULL OR j.pin_harness IS NOT NULL) ORDER BY j.name, j.id",
        )
        .bind(self.db.scope())
        .fetch_all(&mut *c)
        .await?;
        rows.iter().map(job_from).collect()
    }

    pub(super) async fn list_standing_job_sources(
        &self,
        project: ProjectId,
    ) -> StoreResult<Vec<StandingJobSource>> {
        let in_scope = self.db.scope();
        let mut c = self.db.read().await?;
        let project = live_project(&mut c, in_scope, project).await?;
        let rows = sqlx::query(
            "SELECT source, host, standing_job_id FROM project_task_sources \
             WHERE scope_id = ?1 AND project_id = ?2 ORDER BY source, host",
        )
        .bind(in_scope)
        .bind(project.to_string())
        .fetch_all(&mut *c)
        .await?;
        rows.iter()
            .map(|r| {
                let job: Option<String> = r.try_get("standing_job_id")?;
                Ok(StandingJobSource {
                    source: r.try_get("source")?,
                    host: r.try_get("host")?,
                    standing_job_id: job.as_deref().map(uuid_of).transpose()?,
                })
            })
            .collect()
    }

    pub(super) async fn set_standing_job_sources(
        &self,
        job: StandingJobId,
        sources: &[(String, String)],
    ) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let project: Option<String> = sqlx::query_scalar(
            "SELECT project_id FROM standing_jobs WHERE scope_id = ?1 AND id = ?2",
        )
        .bind(in_scope)
        .bind(job.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        let Some(project) = project else {
            return Ok(false);
        };
        let project = live_project(&mut tx, in_scope, uuid_of(&project)?).await?;
        bind_sources(&mut tx, in_scope, job, project, sources).await?;
        tx.commit().await?;
        Ok(true)
    }
}
