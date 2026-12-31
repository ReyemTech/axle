//! Review jobs and receipts: the local reviewer fallback (see `store::review_jobs`).

use sqlx::Row;
use sqlx::postgres::PgRow;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use crate::store::{
    NewReviewJob, NewReviewReceipt, ReviewClaimer, ReviewJob, ReviewJobEnd, ReviewReceipt,
    StoreError, StoreResult,
};

use super::PostgresStore;
use super::common::{begin, parse_text};

macro_rules! job_cols {
    () => {
        "id, task_id, repo, number, head_sha, base_sha, base_ref, reviewer, exclude_agent, \
         state, lease_token, lease_holder, lease_until, attempts, created_at, updated_at"
    };
}

macro_rules! receipt_cols {
    () => {
        "id, job_id, task_id, repo, number, head_sha, base_sha, reviewer, reviewer_version, \
         token_id, host, findings::text AS findings, max_severity, clean, created_at"
    };
}

fn job_from(r: &PgRow) -> StoreResult<ReviewJob> {
    Ok(ReviewJob {
        id: r.try_get("id")?,
        task_id: r.try_get::<Uuid, _>("task_id")?.into(),
        repo: r.try_get("repo")?,
        number: r.try_get("number")?,
        head_sha: r.try_get("head_sha")?,
        base_sha: r.try_get("base_sha")?,
        base_ref: r.try_get("base_ref")?,
        reviewer: parse_text(r.try_get("reviewer")?)?,
        exclude_agent: r
            .try_get::<Option<Uuid>, _>("exclude_agent")?
            .map(Into::into),
        state: parse_text(r.try_get("state")?)?,
        lease_token: r.try_get("lease_token")?,
        lease_holder: r
            .try_get::<Option<Uuid>, _>("lease_holder")?
            .map(Into::into),
        lease_until: r.try_get("lease_until")?,
        attempts: r.try_get("attempts")?,
        created_at: r.try_get("created_at")?,
        updated_at: r.try_get("updated_at")?,
    })
}

fn receipt_from(r: &PgRow) -> StoreResult<ReviewReceipt> {
    Ok(ReviewReceipt {
        id: r.try_get("id")?,
        job_id: r.try_get("job_id")?,
        task_id: r.try_get::<Uuid, _>("task_id")?.into(),
        repo: r.try_get("repo")?,
        number: r.try_get("number")?,
        head_sha: r.try_get("head_sha")?,
        base_sha: r.try_get("base_sha")?,
        reviewer: parse_text(r.try_get("reviewer")?)?,
        reviewer_version: r.try_get("reviewer_version")?,
        token_id: r.try_get::<Uuid, _>("token_id")?.into(),
        host: r.try_get("host")?,
        findings: r.try_get("findings")?,
        max_severity: r.try_get("max_severity")?,
        clean: r.try_get("clean")?,
        created_at: r.try_get("created_at")?,
    })
}

impl PostgresStore {
    pub(super) async fn enqueue_review_job(&self, j: &NewReviewJob<'_>) -> StoreResult<ReviewJob> {
        // A concurrent enqueue of the same head waits on the partial unique index, then
        // inserts nothing and reads the winner's row. Should that job finish between the two
        // statements, the next round inserts a fresh one.
        for _ in 0..3 {
            let mut tx = begin(&self.db).await?;
            sqlx::query(
                "INSERT INTO review_jobs
                     (id, task_id, repo, number, head_sha, base_sha, base_ref, reviewer,
                      exclude_agent, state, attempts, created_at, updated_at)
                 SELECT $1, t.id, $3, $4, $5, $6, $7, $8, COALESCE($9::uuid, t.owner_agent_id),
                        'queued', 0, $10, $10
                   FROM tasks t WHERE t.id = $2
                 ON CONFLICT DO NOTHING",
            )
            .bind(j.id)
            .bind(j.task_id.as_uuid())
            .bind(j.repo)
            .bind(j.number)
            .bind(j.head_sha)
            .bind(j.base_sha)
            .bind(j.base_ref)
            .bind(j.reviewer.as_str())
            .bind(j.exclude_agent.map(|a| a.as_uuid()))
            .bind(j.now)
            .execute(&mut *tx)
            .await?;
            let row = sqlx::query(concat!(
                "SELECT ",
                job_cols!(),
                " FROM review_jobs
                  WHERE repo = $1 AND number = $2 AND head_sha = $3
                    AND state IN ('queued', 'leased')"
            ))
            .bind(j.repo)
            .bind(j.number)
            .bind(j.head_sha)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(row) = row {
                let job = job_from(&row)?;
                tx.commit().await?;
                return Ok(job);
            }
            let task: bool =
                sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM tasks WHERE id = $1)")
                    .bind(j.task_id.as_uuid())
                    .fetch_one(&mut *tx)
                    .await?;
            tx.rollback().await?;
            if !task {
                return Err(StoreError::NotFound("task"));
            }
        }
        Err(StoreError::NotFound("review job"))
    }

    pub(super) async fn review_job(&self, id: Uuid) -> StoreResult<Option<ReviewJob>> {
        sqlx::query(concat!(
            "SELECT ",
            job_cols!(),
            " FROM review_jobs WHERE id = $1"
        ))
        .bind(id)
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
        let mut tx = begin(&self.db).await?;
        sqlx::query("UPDATE review_jobs j SET state='failed',lease_until=NULL,updated_at=$1 FROM effects_queue q WHERE q.id=j.id AND q.kind='review_job' AND q.state='leased' AND q.lease_until<=$1 AND q.attempts>=q.max_attempts AND j.state='leased'").bind(now).execute(&mut *tx).await?;
        sqlx::query("UPDATE effects_queue SET state='dead',lease_token=NULL,lease_until=NULL,updated_at=$1 WHERE kind='review_job' AND state='leased' AND lease_until<=$1 AND attempts>=max_attempts").bind(now).execute(&mut *tx).await?;
        // One guarded statement: the subquery locks the oldest claimable job this claimer
        // may review, skipping rows another claimer holds, and the outer `WHERE` re-checks
        // claimability on the row it updates.
        let row = sqlx::query(concat!(
            "UPDATE review_jobs
                SET state = 'leased', lease_token = $1, lease_holder = $2, lease_until = $3,
                    attempts = CASE WHEN state = 'failed' THEN 1 ELSE attempts + 1 END, updated_at = $4
              WHERE (state = 'queued' OR (state = 'leased' AND lease_until < $4) OR (state = 'failed' AND EXISTS (SELECT 1 FROM effects_queue q WHERE q.id=review_jobs.id AND q.kind='review_job' AND q.state='pending' AND q.attempts=0)))
                AND id = (
                    SELECT j.id FROM review_jobs j
                     WHERE (j.state = 'queued' OR (j.state = 'leased' AND j.lease_until < $4) OR (j.state = 'failed' AND EXISTS (SELECT 1 FROM effects_queue q WHERE q.id=j.id AND q.kind='review_job' AND q.state='pending' AND q.attempts=0)))
                       AND EXISTS (SELECT 1 FROM effects_queue q WHERE q.id=j.id AND q.kind='review_job' AND q.state IN ('pending','leased') AND q.next_attempt_at<=$4 AND (q.lease_until IS NULL OR q.lease_until<=$4) AND q.attempts<q.max_attempts)
                       AND ($6::text IS NULL OR j.reviewer = $6)
                       AND NOT (j.id = ANY($7::uuid[]))
                       AND (j.exclude_agent IS NULL OR (
                            ($5::uuid IS NULL OR ($5 <> j.exclude_agent AND $5 <> COALESCE(
                                (SELECT a.merged_into FROM agents a WHERE a.id = j.exclude_agent),
                                j.exclude_agent)))
                            AND NOT EXISTS (
                                SELECT 1 FROM sessions s
                                 WHERE s.token_id = $2
                                   AND (s.agent_id = j.exclude_agent
                                        OR s.agent_id = (
                                            SELECT m.merged_into FROM agents m
                                             WHERE m.id = j.exclude_agent)))))
                     ORDER BY j.created_at, j.id
                     LIMIT 1
                     FOR UPDATE SKIP LOCKED)
             RETURNING ",
            job_cols!()
        ))
        .bind(Uuid::now_v7())
        .bind(claimer.token.as_uuid())
        .bind(now + lease_for)
        .bind(now)
        .bind(claimer.agent.map(|a| a.as_uuid()))
        .bind(claimer.reviewer.map(|r| r.as_str()))
        .bind(claimer.skip)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(row) = row.as_ref() {
            let id: Uuid = row.try_get("id")?;
            let token: Uuid = row.try_get("lease_token")?;
            let attempts: i32 = row.try_get("attempts")?;
            let synced = sqlx::query("UPDATE effects_queue SET state='leased',attempts=$2,lease_token=$3,lease_until=$4,updated_at=$5 WHERE id=$1 AND kind='review_job'").bind(id).bind(attempts).bind(token).bind(now+lease_for).bind(now).execute(&mut *tx).await?.rows_affected();
            if synced != 1 {
                return Err(StoreError::Corrupt(
                    "review job queue row missing during claim".into(),
                ));
            }
        }
        tx.commit().await?;
        row.as_ref().map(job_from).transpose()
    }

    pub(super) async fn renew_review_job(
        &self,
        id: Uuid,
        lease_token: Uuid,
        now: OffsetDateTime,
        lease_for: Duration,
    ) -> StoreResult<bool> {
        let mut tx = begin(&self.db).await?;
        let n = sqlx::query(
            "UPDATE review_jobs SET lease_until = $3, updated_at = $4
              WHERE id = $1 AND state = 'leased' AND lease_token = $2",
        )
        .bind(id)
        .bind(lease_token)
        .bind(now + lease_for)
        .bind(now)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if n == 1 {
            let synced = sqlx::query("UPDATE effects_queue SET lease_until=$3,updated_at=$4 WHERE id=$1 AND kind='review_job' AND state='leased' AND lease_token=$2").bind(id).bind(lease_token).bind(now+lease_for).bind(now).execute(&mut *tx).await?.rows_affected();
            if synced != 1 {
                return Err(StoreError::Corrupt(
                    "review job queue row missing during renewal".into(),
                ));
            }
        }
        tx.commit().await?;
        Ok(n == 1)
    }

    pub(super) async fn release_review_job(
        &self,
        id: Uuid,
        lease_token: Uuid,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        let mut tx = begin(&self.db).await?;
        // The `WHERE` is the rule: a live lease under this token (a lapsed one is lost).
        let n = sqlx::query("UPDATE review_jobs SET state='queued',lease_token=NULL,lease_until=NULL,attempts=GREATEST(attempts-1,0),updated_at=$3 WHERE id=$1 AND state='leased' AND lease_token=$2 AND lease_until>$3")
            .bind(id).bind(lease_token).bind(now).execute(&mut *tx).await?.rows_affected();
        if n == 1 {
            let synced = sqlx::query("UPDATE effects_queue SET state='pending',attempts=GREATEST(attempts-1,0),lease_token=NULL,lease_until=NULL,next_attempt_at=$3,updated_at=$3 WHERE id=$1 AND kind='review_job' AND state='leased' AND lease_token=$2")
                .bind(id).bind(lease_token).bind(now).execute(&mut *tx).await?.rows_affected();
            if synced != 1 {
                return Err(StoreError::Corrupt(
                    "review job queue row missing during release".into(),
                ));
            }
        }
        tx.commit().await?;
        Ok(n == 1)
    }

    pub(super) async fn finish_review_job(
        &self,
        id: Uuid,
        lease_token: Uuid,
        end: ReviewJobEnd,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        let mut tx = begin(&self.db).await?;
        let n = sqlx::query(
            "UPDATE review_jobs SET state = $3, lease_until = NULL, updated_at = $4
              WHERE id = $1 AND state = 'leased' AND lease_token = $2",
        )
        .bind(id)
        .bind(lease_token)
        .bind(end.state().as_str())
        .bind(now)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if n == 1 {
            let synced = sqlx::query("UPDATE effects_queue SET state='done',lease_token=NULL,lease_until=NULL,updated_at=$3 WHERE id=$1 AND kind='review_job' AND state='leased' AND lease_token=$2").bind(id).bind(lease_token).bind(now).execute(&mut *tx).await?.rows_affected();
            if synced != 1 {
                return Err(StoreError::Corrupt(
                    "review job queue row missing during finish".into(),
                ));
            }
        }
        tx.commit().await?;
        Ok(n == 1)
    }

    pub(super) async fn cancel_review_jobs_for_older_heads(
        &self,
        repo: &str,
        number: i64,
        current_head: &str,
        now: OffsetDateTime,
    ) -> StoreResult<u64> {
        let mut tx = begin(&self.db).await?;
        let n = sqlx::query(
            "UPDATE review_jobs SET state = 'cancelled', lease_until = NULL, updated_at = $4
              WHERE repo = $1 AND number = $2 AND head_sha <> $3
                AND state IN ('queued', 'leased', 'failed')",
        )
        .bind(repo)
        .bind(number)
        .bind(current_head)
        .bind(now)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        sqlx::query("UPDATE effects_queue q SET state='cancelled',lease_token=NULL,lease_until=NULL,updated_at=$1 FROM review_jobs j WHERE j.id=q.id AND q.kind='review_job' AND j.repo=$2 AND j.number=$3 AND j.head_sha<>$4 AND j.state='cancelled'").bind(now).bind(repo).bind(number).bind(current_head).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(n)
    }

    pub(super) async fn insert_review_receipt(
        &self,
        r: &NewReviewReceipt<'_>,
    ) -> StoreResult<Option<ReviewReceipt>> {
        let mut tx = begin(&self.db).await?;
        // The job row's lock orders this against a take-over, finish or cancel of the lease.
        let held = sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM review_jobs
              WHERE id = $1 AND state = 'leased' AND lease_token = $2
                AND lease_holder IS NOT NULL
              FOR UPDATE",
        )
        .bind(r.job_id)
        .bind(r.lease_token)
        .fetch_optional(&mut *tx)
        .await?
        .is_some();
        if !held {
            tx.rollback().await?;
            return Ok(None);
        }
        let row = sqlx::query(concat!(
            "INSERT INTO review_receipts
                 (id, job_id, task_id, repo, number, head_sha, base_sha, reviewer,
                  reviewer_version, token_id, host, findings, max_severity, clean, created_at)
             SELECT $1, j.id, j.task_id, j.repo, j.number, j.head_sha, j.base_sha, j.reviewer,
                    $3, j.lease_holder, $4, $5::jsonb, $6, $7, $8
               FROM review_jobs j
              WHERE j.id = $2
             RETURNING ",
            receipt_cols!()
        ))
        .bind(r.id)
        .bind(r.job_id)
        .bind(r.reviewer_version)
        .bind(r.host)
        .bind(r.findings)
        .bind(r.max_severity)
        .bind(r.clean)
        .bind(r.now)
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
        sqlx::query(concat!(
            "SELECT ",
            receipt_cols!(),
            " FROM review_receipts
              WHERE repo = $1 AND number = $2 AND ($3::text IS NULL OR head_sha = $3)
              ORDER BY created_at, id"
        ))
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
