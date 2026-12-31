//! Review jobs and receipts: the local reviewer fallback (see `store::review_jobs`).

use sqlx::Row;
use sqlx::sqlite::SqliteRow;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use crate::domain::{AgentId, TaskId};
use crate::store::{
    NewReviewJob, NewReviewReceipt, REVIEW_JOB_MAX_AGE, ReviewClaimer, ReviewJob, ReviewJobEnd,
    ReviewReceipt, StoreError, StoreResult,
};

use super::SqliteStore;
use super::common::{opt_uuid, parse_text, ts, uuid_of};

// The lease token, deadline and attempt count are the effects queue's: `review_jobs` keeps
// only the domain state and the holder a receipt names. Callers append `AND …`.
macro_rules! job_select {
    () => {
        "SELECT j.id, j.task_id, j.repo, j.number, j.head_sha, j.base_sha, j.base_ref, \
         j.reviewer, j.exclude_agent, j.state, q.lease_token, j.lease_holder, q.lease_until, \
         COALESCE(q.attempts, 0) AS attempts, j.created_at, j.updated_at \
         FROM review_jobs j LEFT JOIN effects_queue q \
         ON q.scope_id = ?1 AND q.scope_id = j.scope_id AND q.kind = 'review_job' AND q.id = j.id \
         WHERE j.scope_id = ?1"
    };
}

macro_rules! receipt_cols {
    () => {
        "id, job_id, task_id, repo, number, head_sha, base_sha, reviewer, reviewer_version, \
         token_id, host, findings, max_severity, clean, created_at"
    };
}

fn job_from(r: &SqliteRow) -> StoreResult<ReviewJob> {
    let lease_until: Option<&str> = r.try_get("lease_until")?;
    Ok(ReviewJob {
        id: uuid_of(r.try_get("id")?)?,
        task_id: uuid_of::<TaskId>(r.try_get("task_id")?)?,
        repo: r.try_get("repo")?,
        number: r.try_get("number")?,
        head_sha: r.try_get("head_sha")?,
        base_sha: r.try_get("base_sha")?,
        base_ref: r.try_get("base_ref")?,
        reviewer: parse_text(r.try_get("reviewer")?)?,
        exclude_agent: opt_uuid::<AgentId>(r, "exclude_agent")?,
        state: parse_text(r.try_get("state")?)?,
        lease_token: opt_uuid(r, "lease_token")?,
        lease_holder: opt_uuid(r, "lease_holder")?,
        lease_until: lease_until.map(ts::dec).transpose()?,
        attempts: r.try_get("attempts")?,
        created_at: ts::dec(r.try_get("created_at")?)?,
        updated_at: ts::dec(r.try_get("updated_at")?)?,
    })
}

fn receipt_from(r: &SqliteRow) -> StoreResult<ReviewReceipt> {
    Ok(ReviewReceipt {
        id: uuid_of(r.try_get("id")?)?,
        job_id: uuid_of(r.try_get("job_id")?)?,
        task_id: uuid_of(r.try_get("task_id")?)?,
        repo: r.try_get("repo")?,
        number: r.try_get("number")?,
        head_sha: r.try_get("head_sha")?,
        base_sha: r.try_get("base_sha")?,
        reviewer: parse_text(r.try_get("reviewer")?)?,
        reviewer_version: r.try_get("reviewer_version")?,
        token_id: uuid_of(r.try_get("token_id")?)?,
        host: r.try_get("host")?,
        findings: r.try_get("findings")?,
        max_severity: r.try_get("max_severity")?,
        clean: r.try_get("clean")?,
        created_at: ts::dec(r.try_get("created_at")?)?,
    })
}

impl SqliteStore {
    pub(super) async fn enqueue_review_job(&self, j: &NewReviewJob<'_>) -> StoreResult<ReviewJob> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        // The write lock is held, so the check and the insert see one state. The partial
        // unique index on the active head makes a second insert a no-op.
        let inserted = sqlx::query(
            "INSERT INTO review_jobs
                 (scope_id, id, task_id, repo, number, head_sha, base_sha, base_ref, reviewer,
                  exclude_agent, state, created_at, updated_at)
             SELECT ?1, ?2, t.id, ?4, ?5, ?6, ?7, ?8, ?9, COALESCE(?10, t.owner_agent_id),
                    'queued', ?11, ?11
               FROM tasks t WHERE t.scope_id = ?1 AND t.id = ?3
             ON CONFLICT DO NOTHING",
        )
        .bind(in_scope)
        .bind(j.id.to_string())
        .bind(j.task_id.to_string())
        .bind(j.repo)
        .bind(j.number)
        .bind(j.head_sha)
        .bind(j.base_sha)
        .bind(j.base_ref)
        .bind(j.reviewer.as_str())
        .bind(j.exclude_agent.map(|a| a.to_string()))
        .bind(ts::enc(j.now))
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if inserted == 1 {
            // Explicit, so scheduling never depends on the legacy mirror trigger (still
            // there during the rollout; `OR IGNORE` makes one of the two a no-op).
            sqlx::query("INSERT OR IGNORE INTO effects_queue (scope_id,id,kind,effect_key,payload_ref,max_attempts,next_attempt_at,created_at,updated_at) VALUES (?1,?2,'review_job',?2,'review_job:' || ?2,8,?3,?3,?3)")
                .bind(in_scope).bind(j.id.to_string()).bind(ts::enc(j.now)).execute(&mut *tx).await?;
        }
        let row = sqlx::query(concat!(
            job_select!(),
            " AND j.repo = ?2 AND j.number = ?3 AND j.head_sha = ?4
                AND j.state IN ('queued', 'leased')"
        ))
        .bind(in_scope)
        .bind(j.repo)
        .bind(j.number)
        .bind(j.head_sha)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        // No active job after the insert under the write lock: the task does not exist.
        row.as_ref()
            .map(job_from)
            .transpose()?
            .ok_or(StoreError::NotFound("task"))
    }

    pub(super) async fn review_job(&self, id: Uuid) -> StoreResult<Option<ReviewJob>> {
        let in_scope = self.db.scope();
        sqlx::query(concat!(job_select!(), " AND j.id = ?2"))
            .bind(in_scope)
            .bind(id.to_string())
            .fetch_optional(&mut *self.db.read().await?)
            .await?
            .as_ref()
            .map(job_from)
            .transpose()
    }

    pub(super) async fn claim_review_job(
        &self,
        claimer: ReviewClaimer<'_>,
        now: OffsetDateTime,
        lease_for: Duration,
    ) -> StoreResult<Option<ReviewJob>> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        // Expired leases that used their final attempt are terminal in both ledgers.
        sqlx::query("UPDATE review_jobs SET state='failed',updated_at=?2 WHERE scope_id=?1 AND state='leased' AND id IN (SELECT id FROM effects_queue WHERE scope_id=?1 AND kind='review_job' AND state='leased' AND lease_until<=?2 AND attempts>=max_attempts)")
            .bind(in_scope).bind(ts::enc(now)).execute(&mut *tx).await?;
        sqlx::query("UPDATE effects_queue SET state='dead',lease_token=NULL,lease_until=NULL,updated_at=?2 WHERE scope_id=?1 AND kind='review_job' AND state='leased' AND lease_until<=?2 AND attempts>=max_attempts")
            .bind(in_scope).bind(ts::enc(now)).execute(&mut *tx).await?;
        // A queued job no worker took within the age limit fails (queue row first: the job's
        // `queued` state is what picks it).
        let cutoff = ts::enc(now - REVIEW_JOB_MAX_AGE);
        sqlx::query("UPDATE effects_queue SET state='dead',last_error_class='unclaimed',lease_token=NULL,lease_until=NULL,updated_at=?2 WHERE scope_id=?1 AND kind='review_job' AND state='pending' AND id IN (SELECT id FROM review_jobs WHERE scope_id=?1 AND state='queued' AND created_at<=?3)")
            .bind(in_scope).bind(ts::enc(now)).bind(&cutoff).execute(&mut *tx).await?;
        sqlx::query("UPDATE review_jobs SET state='failed',updated_at=?2 WHERE scope_id=?1 AND state='queued' AND created_at<=?3 AND id IN (SELECT id FROM effects_queue WHERE scope_id=?1 AND kind='review_job' AND state='dead' AND last_error_class='unclaimed')")
            .bind(in_scope).bind(ts::enc(now)).bind(&cutoff).execute(&mut *tx).await?;
        // The oldest job this claimer may review whose queue row is due and unleased (or its
        // lease lapsed); the write lock is held, so nothing claims it in between.
        let id: Option<String> = sqlx::query_scalar(
            "SELECT j.id FROM review_jobs j
              WHERE j.scope_id = ?1
                AND EXISTS (SELECT 1 FROM effects_queue q WHERE q.scope_id=?1 AND q.scope_id=j.scope_id AND q.id=j.id AND q.kind='review_job' AND q.state IN ('pending','leased') AND q.next_attempt_at<=?3 AND (q.lease_until IS NULL OR q.lease_until<=?3) AND q.attempts<q.max_attempts)
                AND (?5 IS NULL OR j.reviewer = ?5)
                AND j.id NOT IN (SELECT value FROM json_each(?6))
                AND (?7 IS NULL OR (j.created_at, j.id) > (SELECT c.created_at, c.id FROM review_jobs c WHERE c.scope_id = ?1 AND c.id = ?7))
                AND (j.state IN ('queued', 'leased') OR (j.state = 'failed' AND EXISTS (SELECT 1 FROM effects_queue q WHERE q.scope_id=?1 AND q.scope_id=j.scope_id AND q.id=j.id AND q.kind='review_job' AND q.state='pending' AND q.attempts=0)))
                AND (j.exclude_agent IS NULL OR (
                     (?4 IS NULL OR (?4 <> j.exclude_agent AND ?4 <> COALESCE(
                         (SELECT a.merged_into FROM agents a
                           WHERE a.scope_id = ?1 AND a.id = j.exclude_agent),
                         j.exclude_agent)))
                     AND NOT EXISTS (
                         SELECT 1 FROM sessions s
                          WHERE s.scope_id = ?1 AND s.token_id = ?2
                            AND (s.agent_id = j.exclude_agent
                                 OR s.agent_id = (
                                     SELECT m.merged_into FROM agents m
                                      WHERE m.scope_id = ?1
                                        AND m.id = j.exclude_agent)))))
              ORDER BY j.created_at, j.id
              LIMIT 1",
        )
        .bind(in_scope)
        .bind(claimer.token.to_string())
        .bind(ts::enc(now))
        .bind(claimer.agent.map(|a| a.to_string()))
        .bind(claimer.reviewer.map(|r| r.as_str()))
        .bind(serde_json::to_string(claimer.skip).map_err(|e| StoreError::Corrupt(e.to_string()))?)
        .bind(claimer.after.map(|a| a.to_string()))
        .fetch_optional(&mut *tx)
        .await?;
        let Some(id) = id else {
            tx.commit().await?;
            return Ok(None);
        };
        let leased = sqlx::query("UPDATE effects_queue SET state='leased',attempts=attempts+1,lease_token=?3,lease_until=?4,updated_at=?5 WHERE scope_id=?1 AND id=?2 AND kind='review_job' AND state IN ('pending','leased') AND next_attempt_at<=?5 AND (lease_until IS NULL OR lease_until<=?5) AND attempts<max_attempts")
            .bind(in_scope).bind(&id).bind(Uuid::now_v7().to_string()).bind(ts::enc(now + lease_for)).bind(ts::enc(now))
            .execute(&mut *tx).await?.rows_affected();
        if leased != 1 {
            tx.rollback().await?;
            return Ok(None);
        }
        sqlx::query("UPDATE review_jobs SET state='leased',lease_holder=?3,updated_at=?4 WHERE scope_id=?1 AND id=?2")
            .bind(in_scope).bind(&id).bind(claimer.token.to_string()).bind(ts::enc(now))
            .execute(&mut *tx).await?;
        let row = sqlx::query(concat!(job_select!(), " AND j.id = ?2"))
            .bind(in_scope)
            .bind(&id)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        job_from(&row).map(Some)
    }

    pub(super) async fn renew_review_job(
        &self,
        id: Uuid,
        lease_token: Uuid,
        now: OffsetDateTime,
        lease_for: Duration,
    ) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let n = sqlx::query("UPDATE effects_queue SET lease_until=?4,updated_at=?5 WHERE scope_id=?1 AND id=?2 AND kind='review_job' AND state='leased' AND lease_token=?3")
            .bind(in_scope).bind(id.to_string()).bind(lease_token.to_string()).bind(ts::enc(now + lease_for)).bind(ts::enc(now))
            .execute(&mut *tx).await?.rows_affected();
        if n != 1 || !touch_leased_job(&mut tx, in_scope, id, None, now).await? {
            tx.rollback().await?;
            return Ok(false);
        }
        tx.commit().await?;
        Ok(true)
    }

    pub(super) async fn release_review_job(
        &self,
        id: Uuid,
        lease_token: Uuid,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        // The `WHERE` is the rule: a live lease under this token (a lapsed one is lost).
        let n = sqlx::query("UPDATE effects_queue SET state='pending',attempts=MAX(attempts-1,0),lease_token=NULL,lease_until=NULL,next_attempt_at=?4,updated_at=?4 WHERE scope_id=?1 AND id=?2 AND kind='review_job' AND state='leased' AND lease_token=?3 AND lease_until>?4")
            .bind(in_scope).bind(id.to_string()).bind(lease_token.to_string()).bind(ts::enc(now))
            .execute(&mut *tx).await?.rows_affected();
        if n != 1 || !touch_leased_job(&mut tx, in_scope, id, Some("queued"), now).await? {
            tx.rollback().await?;
            return Ok(false);
        }
        tx.commit().await?;
        Ok(true)
    }

    pub(super) async fn finish_review_job(
        &self,
        id: Uuid,
        lease_token: Uuid,
        end: ReviewJobEnd,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let n = sqlx::query("UPDATE effects_queue SET state='done',lease_token=NULL,lease_until=NULL,updated_at=?4 WHERE scope_id=?1 AND id=?2 AND kind='review_job' AND state='leased' AND lease_token=?3")
            .bind(in_scope).bind(id.to_string()).bind(lease_token.to_string()).bind(ts::enc(now))
            .execute(&mut *tx).await?.rows_affected();
        if n != 1
            || !touch_leased_job(&mut tx, in_scope, id, Some(end.state().as_str()), now).await?
        {
            tx.rollback().await?;
            return Ok(false);
        }
        tx.commit().await?;
        Ok(true)
    }

    pub(super) async fn cancel_review_jobs_for_older_heads(
        &self,
        repo: &str,
        number: i64,
        current_head: &str,
        now: OffsetDateTime,
    ) -> StoreResult<u64> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let n = sqlx::query(
            "UPDATE review_jobs SET state = 'cancelled', updated_at = ?5
              WHERE scope_id = ?1 AND repo = ?2 AND number = ?3 AND head_sha <> ?4
                AND state IN ('queued', 'leased', 'failed')",
        )
        .bind(in_scope)
        .bind(repo)
        .bind(number)
        .bind(current_head)
        .bind(ts::enc(now))
        .execute(&mut *tx)
        .await?
        .rows_affected();
        sqlx::query("UPDATE effects_queue SET state='cancelled',lease_token=NULL,lease_until=NULL,updated_at=?4 WHERE scope_id=?1 AND kind='review_job' AND id IN (SELECT id FROM review_jobs WHERE scope_id=?1 AND repo=?2 AND number=?3 AND head_sha<>?5 AND state='cancelled')")
            .bind(in_scope).bind(repo).bind(number).bind(ts::enc(now)).bind(current_head).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(n)
    }

    pub(super) async fn insert_review_receipt(
        &self,
        r: &NewReviewReceipt<'_>,
    ) -> StoreResult<Option<ReviewReceipt>> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        // Guarded on the job's lease: the insert copies nothing unless the job is leased
        // under this token.
        let row = sqlx::query(concat!(
            "INSERT INTO review_receipts
                 (scope_id, id, job_id, task_id, repo, number, head_sha, base_sha, reviewer,
                  reviewer_version, token_id, host, findings, max_severity, clean, created_at)
             SELECT ?1, ?2, j.id, j.task_id, j.repo, j.number, j.head_sha, j.base_sha,
                    j.reviewer, ?5, j.lease_holder, ?6, ?7, ?8, ?9, ?10
               FROM review_jobs j
              WHERE j.scope_id = ?1 AND j.id = ?3 AND j.state = 'leased'
                AND j.lease_holder IS NOT NULL
                AND EXISTS (SELECT 1 FROM effects_queue q WHERE q.scope_id = ?1
                            AND q.scope_id = j.scope_id AND q.kind = 'review_job'
                            AND q.id = j.id AND q.state = 'leased' AND q.lease_token = ?4)
             RETURNING ",
            receipt_cols!()
        ))
        .bind(in_scope)
        .bind(r.id.to_string())
        .bind(r.job_id.to_string())
        .bind(r.lease_token.to_string())
        .bind(r.reviewer_version)
        .bind(r.host)
        .bind(r.findings)
        .bind(r.max_severity)
        .bind(r.clean)
        .bind(ts::enc(r.now))
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        row.as_ref().map(receipt_from).transpose()
    }

    pub(super) async fn list_review_receipts(
        &self,
        repo: &str,
        number: i64,
        head_sha: Option<&str>,
    ) -> StoreResult<Vec<ReviewReceipt>> {
        let in_scope = self.db.scope();
        sqlx::query(concat!(
            "SELECT ",
            receipt_cols!(),
            " FROM review_receipts
              WHERE scope_id = ?1 AND repo = ?2 AND number = ?3
                AND (?4 IS NULL OR head_sha = ?4)
              ORDER BY created_at, id"
        ))
        .bind(in_scope)
        .bind(repo)
        .bind(number)
        .bind(head_sha)
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(receipt_from)
        .collect()
    }
}

/// Sets a leased job's state (`None` keeps it) and `updated_at`, after its queue row fenced
/// the caller's lease. False when the job is not leased.
async fn touch_leased_job(
    tx: &mut sqlx::SqliteConnection,
    in_scope: &str,
    id: Uuid,
    state: Option<&str>,
    now: OffsetDateTime,
) -> StoreResult<bool> {
    let n = sqlx::query("UPDATE review_jobs SET state=COALESCE(?3,state),updated_at=?4 WHERE scope_id=?1 AND id=?2 AND state='leased'")
        .bind(in_scope).bind(id.to_string()).bind(state).bind(ts::enc(now))
        .execute(tx).await?.rows_affected();
    Ok(n == 1)
}
