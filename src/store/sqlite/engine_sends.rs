//! The engine's send ledger (see `store::engine::EngineSend`).

use sqlx::Row;
use sqlx::sqlite::SqliteRow;

use crate::store::{
    ClaimStep, EngineSend, EngineSendClaim, EngineSendFinish, EngineSendSeed, PrKey, SendClaim,
    SendState, StoreResult, claim_step,
};

use super::SqliteStore;
use super::common::{opt_uuid, parse_text, ts};

macro_rules! send_cols {
    () => {
        "send_key, forge, host, repo_path, number, head_sha, rule, action_kind, \
                    task_id, state, attempts, lease_until, next_attempt_at, error_class, reason, \
                    backfilled, claimed_at, finished_at, created_at, updated_at"
    };
}

fn opt_ts(r: &SqliteRow, col: &str) -> StoreResult<Option<time::OffsetDateTime>> {
    let v: Option<&str> = r.try_get(col)?;
    v.map(ts::dec).transpose()
}

fn send_from(r: &SqliteRow) -> StoreResult<EngineSend> {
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
        task_id: opt_uuid(r, "task_id")?,
        state: parse_text(r.try_get("state")?)?,
        attempts: r.try_get("attempts")?,
        lease_until: opt_ts(r, "lease_until")?,
        next_attempt_at: opt_ts(r, "next_attempt_at")?,
        error_class: r.try_get("error_class")?,
        reason: r.try_get("reason")?,
        backfilled: r.try_get::<i64, _>("backfilled")? != 0,
        claimed_at: opt_ts(r, "claimed_at")?,
        finished_at: opt_ts(r, "finished_at")?,
        created_at: ts::dec(r.try_get("created_at")?)?,
        updated_at: ts::dec(r.try_get("updated_at")?)?,
    })
}

const INSERT: &str = "INSERT INTO engine_sends
         (scope_id, send_key, forge, host, repo_path, number, head_sha, rule, action_kind,
          task_id, state, attempts, lease_until, reason, backfilled, claimed_at, finished_at,
          created_at, updated_at)
     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?18)
     ON CONFLICT (scope_id, send_key) DO NOTHING";

impl SqliteStore {
    pub(super) async fn claim_engine_send(
        &self,
        c: &EngineSendClaim<'_>,
    ) -> StoreResult<SendClaim> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let row = sqlx::query(concat!(
            "SELECT ",
            send_cols!(),
            " FROM engine_sends WHERE scope_id = ?1 AND send_key = ?2"
        ))
        .bind(in_scope)
        .bind(c.send_key)
        .fetch_optional(&mut *tx)
        .await?
        .map(|r| send_from(&r))
        .transpose()?;
        let lease = ts::enc(c.now + c.lease);
        let now = ts::enc(c.now);
        let out = match claim_step(row.as_ref(), c.max_attempts, c.now) {
            ClaimStep::Report(r) => *r,
            ClaimStep::Insert => {
                sqlx::query(INSERT)
                    .bind(in_scope)
                    .bind(c.send_key)
                    .bind(&c.key.forge)
                    .bind(&c.key.host)
                    .bind(&c.key.repo_path)
                    .bind(c.key.number)
                    .bind(c.head_sha)
                    .bind(c.rule)
                    .bind(c.action_kind)
                    .bind(c.task_id.map(|t| t.to_string()))
                    .bind(SendState::Sending.as_str())
                    .bind(1_i64)
                    .bind(&lease)
                    .bind("")
                    .bind(0_i64)
                    .bind(&now)
                    .bind(None::<String>)
                    .bind(&now)
                    .execute(&mut *tx)
                    .await?;
                SendClaim::Claimed {
                    attempt: 1,
                    resumed_from: None,
                }
            }
            ClaimStep::Take { resumed_from } => {
                let attempt: i64 = sqlx::query_scalar(
                    "UPDATE engine_sends
                        SET state = 'sending', attempts = attempts + 1, lease_until = ?3,
                            next_attempt_at = NULL, claimed_at = ?4, updated_at = ?4
                      WHERE scope_id = ?1 AND send_key = ?2
                     RETURNING attempts",
                )
                .bind(in_scope)
                .bind(c.send_key)
                .bind(&lease)
                .bind(&now)
                .fetch_one(&mut *tx)
                .await?;
                SendClaim::Claimed {
                    attempt,
                    resumed_from,
                }
            }
        };
        tx.commit().await?;
        Ok(out)
    }

    pub(super) async fn finish_engine_send(&self, f: &EngineSendFinish<'_>) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let finished = (f.state != SendState::Failed).then(|| ts::enc(f.now));
        let n = sqlx::query(
            "UPDATE engine_sends
                SET state = ?4, error_class = ?5, reason = ?6, next_attempt_at = ?7,
                    lease_until = NULL, finished_at = ?8, updated_at = ?9,
                    attempts = attempts - ?10
              WHERE scope_id = ?1 AND send_key = ?2 AND attempts = ?3 AND state = 'sending'",
        )
        .bind(in_scope)
        .bind(f.send_key)
        .bind(f.attempt)
        .bind(f.state.as_str())
        .bind(f.error_class)
        .bind(f.reason)
        .bind(f.next_attempt_at.map(ts::enc))
        .bind(finished)
        .bind(ts::enc(f.now))
        .bind(i64::from(f.refund))
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(n == 1)
    }

    pub(super) async fn seed_engine_send(&self, s: &EngineSendSeed<'_>) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let now = ts::enc(s.now);
        let n = sqlx::query(INSERT)
            .bind(in_scope)
            .bind(s.send_key)
            .bind(&s.key.forge)
            .bind(&s.key.host)
            .bind(&s.key.repo_path)
            .bind(s.key.number)
            .bind(s.head_sha)
            .bind(s.rule)
            .bind(s.action_kind)
            .bind(s.task_id.map(|t| t.to_string()))
            .bind(SendState::Sent.as_str())
            .bind(0_i64)
            .bind(None::<String>)
            .bind(s.reason)
            .bind(1_i64)
            .bind(None::<String>)
            .bind(&now)
            .bind(&now)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        tx.commit().await?;
        Ok(n == 1)
    }

    pub(super) async fn engine_send(&self, send_key: &str) -> StoreResult<Option<EngineSend>> {
        let in_scope = self.db.scope();
        sqlx::query(concat!(
            "SELECT ",
            send_cols!(),
            " FROM engine_sends WHERE scope_id = ?1 AND send_key = ?2"
        ))
        .bind(in_scope)
        .bind(send_key)
        .fetch_optional(&mut *self.db.read().await?)
        .await?
        .map(|r| send_from(&r))
        .transpose()
    }
}
