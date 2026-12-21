//! Standing jobs (`store::standing_jobs` holds the types).

use sqlx::Row;
use sqlx::postgres::PgRow;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::domain::{ProjectId, StandingJobId, TaskId};
use crate::store::{
    StandingJob, StandingJobDraft, StandingJobSource, StandingJobWrite, StoreResult,
    TaskStandingJob,
};

use super::PostgresStore;
use super::common::{begin, live_project};

macro_rules! cols {
    () => {
        "id, project_id, name, instructions, pin_host, pin_harness, enabled, close_issue_on_cancel, created_at, \
         updated_at"
    };
}

fn job_from(r: &PgRow) -> StoreResult<StandingJob> {
    Ok(StandingJob {
        id: r.try_get::<Uuid, _>("id")?.into(),
        project_id: r.try_get::<Uuid, _>("project_id")?.into(),
        name: r.try_get("name")?,
        instructions: r.try_get("instructions")?,
        pin_host: r.try_get("pin_host")?,
        pin_harness: r.try_get("pin_harness")?,
        enabled: r.try_get("enabled")?,
        close_issue_on_cancel: r.try_get("close_issue_on_cancel")?,
        created_at: r.try_get("created_at")?,
        updated_at: r.try_get("updated_at")?,
    })
}

fn name_taken(e: &sqlx::Error) -> bool {
    matches!(e, sqlx::Error::Database(d) if d.is_unique_violation())
}

/// Locks survivor `project`'s row, so job writes under one survivor take turns, then says
/// whether a job other than `except` named `name` lives in it or in a project folded into
/// it: the unique index sees only one `project_id`, so a folded project's jobs are checked
/// here.
async fn name_in_use(
    c: &mut sqlx::PgConnection,
    project: ProjectId,
    name: &str,
    except: Option<StandingJobId>,
) -> StoreResult<bool> {
    sqlx::query("SELECT 1 FROM projects WHERE id = $1 FOR UPDATE")
        .bind(project.as_uuid())
        .execute(&mut *c)
        .await?;
    let taken: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM standing_jobs WHERE name = $2 \
         AND id IS DISTINCT FROM $3 AND (project_id = $1 OR project_id IN \
         (SELECT id FROM projects WHERE merged_into = $1)))",
    )
    .bind(project.as_uuid())
    .bind(name)
    .bind(except.map(|e| e.as_uuid()))
    .fetch_one(&mut *c)
    .await?;
    Ok(taken)
}

/// Makes `sources` of `project` the bindings that route to `job`, inside the caller's write
/// transaction, which holds the job's row: every other binding of the job is cleared.
async fn bind_sources(
    c: &mut sqlx::PgConnection,
    job: StandingJobId,
    project: ProjectId,
    sources: &[(String, String)],
) -> StoreResult<()> {
    sqlx::query(
        "UPDATE project_task_sources SET standing_job_id = NULL WHERE standing_job_id = $1",
    )
    .bind(job.as_uuid())
    .execute(&mut *c)
    .await?;
    for (source, host) in sources {
        sqlx::query(
            "UPDATE project_task_sources SET standing_job_id = $1 \
             WHERE project_id = $2 AND source = $3 AND host = $4",
        )
        .bind(job.as_uuid())
        .bind(project.as_uuid())
        .bind(source)
        .bind(host)
        .execute(&mut *c)
        .await?;
    }
    Ok(())
}

impl PostgresStore {
    pub(super) async fn create_standing_job(
        &self,
        d: &StandingJobDraft<'_>,
    ) -> StoreResult<StandingJobWrite> {
        let mut tx = begin(&self.db).await?;
        let project = live_project(&mut tx, d.project).await?;
        if name_in_use(&mut tx, project, d.name, None).await? {
            return Ok(StandingJobWrite::NameTaken);
        }
        let row = sqlx::query(concat!(
            "INSERT INTO standing_jobs (scope_id, id, project_id, name, instructions, pin_host, \
             pin_harness, enabled, close_issue_on_cancel, created_at, updated_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, true, $8, $9, $9) RETURNING ",
            cols!()
        ))
        .bind(self.db.scope_id().as_uuid())
        .bind(StandingJobId::new().as_uuid())
        .bind(project.as_uuid())
        .bind(d.name)
        .bind(d.instructions)
        .bind(d.pin_host)
        .bind(d.pin_harness)
        .bind(d.close_issue_on_cancel)
        .bind(d.now)
        .fetch_one(&mut *tx)
        .await;
        let job = match row {
            Ok(r) => job_from(&r)?,
            Err(e) if name_taken(&e) => return Ok(StandingJobWrite::NameTaken),
            Err(e) => return Err(e.into()),
        };
        if let Some(sources) = d.sources {
            bind_sources(&mut tx, job.id, project, sources).await?;
        }
        tx.commit().await?;
        Ok(StandingJobWrite::Saved(job))
    }

    pub(super) async fn update_standing_job(
        &self,
        d: &StandingJobDraft<'_>,
    ) -> StoreResult<StandingJobWrite> {
        let mut tx = begin(&self.db).await?;
        let current: Option<Uuid> =
            sqlx::query_scalar("SELECT project_id FROM standing_jobs WHERE id = $1")
                .bind(d.id.as_uuid())
                .fetch_optional(&mut *tx)
                .await?;
        let Some(current) = current else {
            return Ok(StandingJobWrite::NotFound);
        };
        let project = live_project(&mut tx, current.into()).await?;
        if name_in_use(&mut tx, project, d.name, Some(d.id)).await? {
            return Ok(StandingJobWrite::NameTaken);
        }
        let row = sqlx::query(concat!(
            "UPDATE standing_jobs SET name = $2, instructions = $3, pin_host = $4, \
             pin_harness = $5, close_issue_on_cancel = $6, updated_at = $7 WHERE id = $1 RETURNING ",
            cols!()
        ))
        .bind(d.id.as_uuid())
        .bind(d.name)
        .bind(d.instructions)
        .bind(d.pin_host)
        .bind(d.pin_harness)
        .bind(d.close_issue_on_cancel)
        .bind(d.now)
        .fetch_optional(&mut *tx)
        .await;
        let job = match row {
            Ok(Some(r)) => job_from(&r)?,
            Ok(None) => return Ok(StandingJobWrite::NotFound),
            Err(e) if name_taken(&e) => return Ok(StandingJobWrite::NameTaken),
            Err(e) => return Err(e.into()),
        };
        if let Some(sources) = d.sources {
            bind_sources(&mut tx, job.id, project, sources).await?;
        }
        tx.commit().await?;
        Ok(StandingJobWrite::Saved(job))
    }

    pub(super) async fn list_standing_jobs(
        &self,
        project: ProjectId,
    ) -> StoreResult<Vec<StandingJob>> {
        let mut c = self.db.read().await?;
        let project = live_project(&mut c, project).await?;
        let rows = sqlx::query(concat!(
            "SELECT ",
            cols!(),
            " FROM standing_jobs WHERE project_id = $1 OR project_id IN \
             (SELECT id FROM projects WHERE merged_into = $1) ORDER BY name, id"
        ))
        .bind(project.as_uuid())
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
            " FROM standing_jobs WHERE id = $1"
        ))
        .bind(id.as_uuid())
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
        let n = sqlx::query("UPDATE standing_jobs SET enabled = $2, updated_at = $3 WHERE id = $1")
            .bind(id.as_uuid())
            .bind(enabled)
            .bind(now)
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
        let ids: Vec<Uuid> = tasks.iter().map(|id| id.as_uuid()).collect();
        let mut c = self.db.read().await?;
        let rows = sqlx::query(
            "SELECT t.id AS task_id, j.id AS job_id, j.project_id, j.name \
             FROM tasks t JOIN standing_jobs j ON j.id = t.standing_job_id \
             WHERE t.id = ANY($1) AND t.standing_job_id IS NOT NULL",
        )
        .bind(ids)
        .fetch_all(&mut *c)
        .await?;
        rows.iter()
            .map(|r| {
                Ok(TaskStandingJob {
                    task_id: r.try_get::<Uuid, _>("task_id")?.into(),
                    job_id: r.try_get::<Uuid, _>("job_id")?.into(),
                    project_id: r.try_get::<Uuid, _>("project_id")?.into(),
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
             FROM standing_jobs j LEFT JOIN projects p ON p.id = j.project_id \
             WHERE j.enabled AND (j.pin_host IS NOT NULL OR j.pin_harness IS NOT NULL) \
             ORDER BY j.name, j.id",
        )
        .fetch_all(&mut *c)
        .await?;
        rows.iter().map(job_from).collect()
    }

    pub(super) async fn list_standing_job_sources(
        &self,
        project: ProjectId,
    ) -> StoreResult<Vec<StandingJobSource>> {
        let mut c = self.db.read().await?;
        let project = live_project(&mut c, project).await?;
        let rows = sqlx::query(
            "SELECT source, host, standing_job_id FROM project_task_sources \
             WHERE project_id = $1 ORDER BY source, host",
        )
        .bind(project.as_uuid())
        .fetch_all(&mut *c)
        .await?;
        rows.iter()
            .map(|r| {
                Ok(StandingJobSource {
                    source: r.try_get("source")?,
                    host: r.try_get("host")?,
                    standing_job_id: r
                        .try_get::<Option<Uuid>, _>("standing_job_id")?
                        .map(Into::into),
                })
            })
            .collect()
    }

    pub(super) async fn set_standing_job_sources(
        &self,
        job: StandingJobId,
        sources: &[(String, String)],
    ) -> StoreResult<bool> {
        let mut tx = begin(&self.db).await?;
        let project: Option<Uuid> =
            sqlx::query_scalar("SELECT project_id FROM standing_jobs WHERE id = $1 FOR UPDATE")
                .bind(job.as_uuid())
                .fetch_optional(&mut *tx)
                .await?;
        let Some(project) = project else {
            return Ok(false);
        };
        let project = live_project(&mut tx, project.into()).await?;
        bind_sources(&mut tx, job, project, sources).await?;
        tx.commit().await?;
        Ok(true)
    }
}
