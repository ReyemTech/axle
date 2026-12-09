//! The delivery engine's work queue (see `store::engine`).

use sqlx::Row;
use sqlx::postgres::PgRow;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use crate::store::{EngineWork, NewEngineWork, PrKey, StoreResult, WorkEnd};

use super::PostgresStore;
use super::common::{begin, parse_text};

macro_rules! work_cols {
    () => {
        "id, forge, host, repo_path, number, reason, state, not_before, lease_token, \
         lease_until, attempts, requeue, last_error, last_error_class, created_at, updated_at"
    };
}

fn work_from(r: &PgRow) -> StoreResult<EngineWork> {
    Ok(EngineWork {
        id: r.try_get("id")?,
        key: PrKey {
            forge: r.try_get("forge")?,
            host: r.try_get("host")?,
            repo_path: r.try_get("repo_path")?,
            number: r.try_get("number")?,
        },
        reason: parse_text(r.try_get("reason")?)?,
        state: parse_text(r.try_get("state")?)?,
        not_before: r.try_get("not_before")?,
        lease_token: r.try_get("lease_token")?,
        lease_until: r.try_get("lease_until")?,
        attempts: i64::from(r.try_get::<i32, _>("attempts")?),
        requeue: r.try_get("requeue")?,
        last_error: r.try_get("last_error")?,
        last_error_class: r.try_get("last_error_class")?,
        created_at: r.try_get("created_at")?,
        updated_at: r.try_get("updated_at")?,
    })
}

impl PostgresStore {
    pub(super) async fn enqueue_engine_work(
        &self,
        w: &NewEngineWork<'_>,
    ) -> StoreResult<EngineWork> {
        let mut tx = begin(&self.db).await?;
        // One upsert: the `CASE`s are the dedupe rules. A queued row keeps its backoff unless
        // a nudge lowers it; a leased row only records that it must run again.
        let row = sqlx::query(concat!(
            "INSERT INTO engine_work
                 (id, forge, host, repo_path, number, reason, state, not_before,
                  attempts, requeue, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, 'queued', $7, 0, false, $8, $8)
             ON CONFLICT (scope_id, forge, host, repo_path, number) DO UPDATE SET
                 reason = CASE WHEN engine_work.state = 'queued' AND excluded.reason = 'nudge'
                               THEN 'nudge' ELSE engine_work.reason END,
                 not_before = CASE WHEN excluded.reason = 'nudge'
                                   THEN LEAST(engine_work.not_before, excluded.not_before)
                                   ELSE engine_work.not_before END,
                 requeue = CASE WHEN engine_work.state = 'leased' THEN true
                                ELSE engine_work.requeue END,
                 updated_at = CASE WHEN engine_work.state = 'leased' OR excluded.reason = 'nudge'
                                   THEN excluded.updated_at ELSE engine_work.updated_at END
             RETURNING ",
            work_cols!()
        ))
        .bind(Uuid::now_v7())
        .bind(&w.key.forge)
        .bind(&w.key.host)
        .bind(&w.key.repo_path)
        .bind(w.key.number)
        .bind(w.reason.as_str())
        .bind(w.not_before)
        .bind(w.now)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        work_from(&row)
    }

    pub(super) async fn claim_engine_work(
        &self,
        now: OffsetDateTime,
        lease_for: Duration,
    ) -> StoreResult<Option<EngineWork>> {
        let mut tx = begin(&self.db).await?;
        // One guarded statement: the subquery locks the due row with the smallest
        // `not_before`, skipping rows another worker holds, and the outer `WHERE` re-checks
        // it on the row it updates.
        let row = sqlx::query(concat!(
            "UPDATE engine_work
                SET state = 'leased', lease_token = $1, lease_until = $2, updated_at = $3
              WHERE ((state = 'queued' AND not_before <= $3)
                     OR (state = 'leased' AND lease_until < $3))
                AND id = (
                    SELECT e.id FROM engine_work e
                     WHERE ((e.state = 'queued' AND e.not_before <= $3)
                            OR (e.state = 'leased' AND e.lease_until < $3))
                     ORDER BY e.not_before, e.id
                     LIMIT 1
                     FOR UPDATE SKIP LOCKED)
             RETURNING ",
            work_cols!()
        ))
        .bind(Uuid::now_v7())
        .bind(now + lease_for)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        row.as_ref().map(work_from).transpose()
    }

    pub(super) async fn finish_engine_work(
        &self,
        id: Uuid,
        lease_token: Uuid,
        end: WorkEnd<'_>,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        let mut tx = begin(&self.db).await?;
        let n = match end {
            WorkEnd::Done => {
                // Lock the row first, so a concurrent enqueue cannot set `requeue` between
                // the check and the change.
                let requeue: Option<bool> = sqlx::query_scalar(
                    "SELECT requeue FROM engine_work
                      WHERE id = $1 AND state = 'leased' AND lease_token = $2
                        FOR UPDATE",
                )
                .bind(id)
                .bind(lease_token)
                .fetch_optional(&mut *tx)
                .await?;
                match requeue {
                    None => 0,
                    Some(true) => sqlx::query(
                        "UPDATE engine_work
                            SET state = 'queued', requeue = false, attempts = 0,
                                last_error = NULL, last_error_class = NULL,
                                lease_token = NULL, lease_until = NULL, updated_at = $3
                          WHERE id = $1 AND state = 'leased' AND lease_token = $2",
                    )
                    .bind(id)
                    .bind(lease_token)
                    .bind(now)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected(),
                    Some(false) => sqlx::query(
                        "DELETE FROM engine_work
                          WHERE id = $1 AND state = 'leased' AND lease_token = $2",
                    )
                    .bind(id)
                    .bind(lease_token)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected(),
                }
            }
            WorkEnd::Retry {
                not_before,
                error_class,
                error,
            } => sqlx::query(
                "UPDATE engine_work
                    SET state = 'queued', requeue = false, attempts = attempts + 1,
                        not_before = $3, last_error_class = $4, last_error = $5,
                        lease_token = NULL, lease_until = NULL, updated_at = $6
                  WHERE id = $1 AND state = 'leased' AND lease_token = $2",
            )
            .bind(id)
            .bind(lease_token)
            .bind(not_before)
            .bind(error_class)
            .bind(error)
            .bind(now)
            .execute(&mut *tx)
            .await?
            .rows_affected(),
        };
        tx.commit().await?;
        Ok(n == 1)
    }

    pub(super) async fn engine_work(&self, key: &PrKey) -> StoreResult<Option<EngineWork>> {
        sqlx::query(concat!(
            "SELECT ",
            work_cols!(),
            " FROM engine_work
              WHERE forge = $1 AND host = $2 AND repo_path = $3 AND number = $4"
        ))
        .bind(&key.forge)
        .bind(&key.host)
        .bind(&key.repo_path)
        .bind(key.number)
        .fetch_optional(&mut *self.db.read().await?)
        .await?
        .as_ref()
        .map(work_from)
        .transpose()
    }
}
