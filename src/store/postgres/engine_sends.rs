//! The engine's send ledger (see `store::engine::EngineSend`).

use sqlx::Row;
use sqlx::postgres::PgRow;
use uuid::Uuid;

use crate::store::{
    ClaimStep, EngineSend, EngineSendClaim, EngineSendFinish, EngineSendSeed, PrKey, SendClaim,
    SendState, StoreResult, claim_step,
};

use super::PostgresStore;
use super::common::{begin, parse_text};

macro_rules! send_cols {
    () => {
        "send_key, forge, host, repo_path, number, head_sha, rule, action_kind, \
                    task_id, state, attempts, lease_until, next_attempt_at, error_class, reason, \
                    backfilled, claimed_at, finished_at, created_at, updated_at"
    };
}

const INSERT: &str = "INSERT INTO engine_sends
         (send_key, forge, host, repo_path, number, head_sha, rule, action_kind, task_id, state,
          attempts, lease_until, reason, backfilled, claimed_at, finished_at, created_at,
          updated_at)
     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $17)
     ON CONFLICT (scope_id, send_key) DO NOTHING";

fn send_from(r: &PgRow) -> StoreResult<EngineSend> {
    Ok(EngineSend {
        send_key: r.try_get("send_key")?,
        key: PrKey {
            forge: r.try_get("forge")?,
            host: r.try_get("host")?,
            repo_path: r.try_get("repo_path")?,
            number: r.try_get("number")?,
        },
        head_sha: r.try_get("head_sha")?,
        rule: r.try_get("rule")?,
        action_kind: r.try_get("action_kind")?,
        task_id: r.try_get::<Option<Uuid>, _>("task_id")?,
        state: parse_text(r.try_get("state")?)?,
        attempts: r.try_get("attempts")?,
        lease_until: r.try_get("lease_until")?,
        next_attempt_at: r.try_get("next_attempt_at")?,
        error_class: r.try_get("error_class")?,
        reason: r.try_get("reason")?,
        backfilled: r.try_get("backfilled")?,
        claimed_at: r.try_get("claimed_at")?,
        finished_at: r.try_get("finished_at")?,
        created_at: r.try_get("created_at")?,
        updated_at: r.try_get("updated_at")?,
    })
}

impl PostgresStore {
    pub(super) async fn claim_engine_send(
        &self,
        c: &EngineSendClaim<'_>,
    ) -> StoreResult<SendClaim> {
        let mut tx = begin(&self.db).await?;
        let lease = c.now + c.lease;
        // A concurrent first claim may insert between the read and the insert: the second
        // round reads (and locks) that row instead.
        for _ in 0..2 {
            let row = sqlx::query(concat!(
                "SELECT ",
                send_cols!(),
                " FROM engine_sends WHERE send_key = $1 FOR UPDATE"
            ))
            .bind(c.send_key)
            .fetch_optional(&mut *tx)
            .await?
            .map(|r| send_from(&r))
            .transpose()?;
            let out = match claim_step(row.as_ref(), c.max_attempts, c.now) {
                ClaimStep::Report(r) => *r,
                ClaimStep::Insert => {
                    let n = sqlx::query(INSERT)
                        .bind(c.send_key)
                        .bind(&c.key.forge)
                        .bind(&c.key.host)
                        .bind(&c.key.repo_path)
                        .bind(c.key.number)
                        .bind(c.head_sha)
                        .bind(c.rule)
                        .bind(c.action_kind)
                        .bind(c.task_id)
                        .bind(SendState::Sending.as_str())
                        .bind(1_i64)
                        .bind(Some(lease))
                        .bind("")
                        .bind(false)
                        .bind(Some(c.now))
                        .bind(None::<time::OffsetDateTime>)
                        .bind(c.now)
                        .execute(&mut *tx)
                        .await?
                        .rows_affected();
                    if n == 0 {
                        continue;
                    }
                    SendClaim::Claimed {
                        attempt: 1,
                        resumed_from: None,
                    }
                }
                ClaimStep::Take { resumed_from } => {
                    let attempt: i64 = sqlx::query_scalar(
                        "UPDATE engine_sends
                            SET state = 'sending', attempts = attempts + 1, lease_until = $2,
                                next_attempt_at = NULL, claimed_at = $3, updated_at = $3
                          WHERE send_key = $1
                         RETURNING attempts",
                    )
                    .bind(c.send_key)
                    .bind(lease)
                    .bind(c.now)
                    .fetch_one(&mut *tx)
                    .await?;
                    SendClaim::Claimed {
                        attempt,
                        resumed_from,
                    }
                }
            };
            tx.commit().await?;
            return Ok(out);
        }
        Err(crate::store::StoreError::Corrupt(
            "engine send row vanished during its claim".into(),
        ))
    }

    pub(super) async fn finish_engine_send(&self, f: &EngineSendFinish<'_>) -> StoreResult<bool> {
        let mut tx = begin(&self.db).await?;
        let finished = (f.state != SendState::Failed).then_some(f.now);
        let n = sqlx::query(
            "UPDATE engine_sends
                SET state = $3, error_class = $4, reason = $5, next_attempt_at = $6,
                    lease_until = NULL, finished_at = $7, updated_at = $8,
                    attempts = attempts - $9
              WHERE send_key = $1 AND attempts = $2 AND state = 'sending'",
        )
        .bind(f.send_key)
        .bind(f.attempt)
        .bind(f.state.as_str())
        .bind(f.error_class)
        .bind(f.reason)
        .bind(f.next_attempt_at)
        .bind(finished)
        .bind(f.now)
        .bind(i64::from(f.refund))
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(n == 1)
    }

    pub(super) async fn seed_engine_send(&self, s: &EngineSendSeed<'_>) -> StoreResult<bool> {
        let mut tx = begin(&self.db).await?;
        let n = sqlx::query(INSERT)
            .bind(s.send_key)
            .bind(&s.key.forge)
            .bind(&s.key.host)
            .bind(&s.key.repo_path)
            .bind(s.key.number)
            .bind(s.head_sha)
            .bind(s.rule)
            .bind(s.action_kind)
            .bind(s.task_id)
            .bind(SendState::Sent.as_str())
            .bind(0_i64)
            .bind(None::<time::OffsetDateTime>)
            .bind(s.reason)
            .bind(true)
            .bind(None::<time::OffsetDateTime>)
            .bind(Some(s.now))
            .bind(s.now)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        tx.commit().await?;
        Ok(n == 1)
    }

    pub(super) async fn engine_send(&self, send_key: &str) -> StoreResult<Option<EngineSend>> {
        sqlx::query(concat!(
            "SELECT ",
            send_cols!(),
            " FROM engine_sends WHERE send_key = $1"
        ))
        .bind(send_key)
        .fetch_optional(&mut *self.db.read().await?)
        .await?
        .map(|r| send_from(&r))
        .transpose()
    }
}
