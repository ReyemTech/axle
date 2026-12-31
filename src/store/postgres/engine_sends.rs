//! The engine's send ledger (see `store::engine::EngineSend`).

use sqlx::Row;
use sqlx::postgres::PgRow;
use uuid::Uuid;

use crate::store::{
    EngineSend, EngineSendClaim, EngineSendFinish, EngineSendSeed, PrKey, SendClaim, SendState,
    StoreResult,
};

use super::PostgresStore;
use super::common::{begin, parse_text};

// The lease and the next attempt are the effects queue's; the ledger keeps the action's
// state, attempts and history. Callers add `WHERE e.scope_id = $1 AND e.send_key = $2`.
macro_rules! send_select {
    () => {
        "SELECT e.send_key, e.forge, e.host, e.repo_path, e.number, e.head_sha, e.rule, \
         e.action_kind, e.task_id, e.state, e.attempts, q.lease_token, q.lease_until, \
         CASE WHEN q.state = 'pending' THEN q.next_attempt_at END AS next_attempt_at, \
         e.error_class, e.reason, e.backfilled, e.claimed_at, e.finished_at, e.created_at, \
         e.updated_at \
         FROM engine_sends e LEFT JOIN effects_queue q \
         ON q.scope_id = e.scope_id AND q.kind = 'engine_send' AND q.effect_key = e.send_key"
    };
}

const INSERT: &str = "INSERT INTO engine_sends
         (send_key, forge, host, repo_path, number, head_sha, rule, action_kind, task_id, state,
          attempts, reason, backfilled, claimed_at, finished_at, created_at, updated_at)
     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $16)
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
        lease_token: r.try_get("lease_token")?,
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
        let queue_id = Uuid::now_v7();
        sqlx::query("INSERT INTO effects_queue (scope_id,id,kind,effect_key,payload_ref,max_attempts,next_attempt_at,created_at,updated_at) VALUES ($1,$2,'engine_send',$3,$4,$5,$6,$6,$6) ON CONFLICT (scope_id,kind,effect_key) DO NOTHING")
            .bind(self.db.scope_id().as_uuid()).bind(queue_id).bind(c.send_key).bind(format!("engine_send:{}", c.send_key)).bind(c.max_attempts).bind(c.now).execute(&mut *tx).await?;
        let queued = sqlx::query("SELECT state,attempts,max_attempts,next_attempt_at,lease_token,lease_until,last_error_class FROM effects_queue WHERE scope_id=$1 AND kind='engine_send' AND effect_key=$2 FOR UPDATE")
            .bind(self.db.scope_id().as_uuid()).bind(c.send_key).fetch_one(&mut *tx).await?;
        let row = sqlx::query(concat!(
            send_select!(),
            " WHERE e.scope_id=$1 AND e.send_key=$2 FOR UPDATE OF e"
        ))
        .bind(self.db.scope_id().as_uuid())
        .bind(c.send_key)
        .fetch_optional(&mut *tx)
        .await?
        .map(|r| send_from(&r))
        .transpose()?;
        let state: String = queued.try_get("state")?;
        let attempts: i64 = queued.try_get("attempts")?;
        let max_attempts: i64 = queued.try_get("max_attempts")?;
        let next_attempt_at: time::OffsetDateTime = queued.try_get("next_attempt_at")?;
        let lease_until: Option<time::OffsetDateTime> = queued.try_get("lease_until")?;
        // The effect and ledger are locked together. Reuse the normal lease and
        // attempt counter so a concurrent decision observes the winning claim.
        let last_error: Option<String> = queued.try_get("last_error_class")?;
        let recover = state == "done"
            && lease_until.is_none()
            && attempts < max_attempts
            && row.as_ref().is_some_and(|r| {
                r.attempts == attempts && r.error_class == last_error && c.recovers_admission(r)
            });
        let out = if !recover
            && (state == "done"
                || row
                    .as_ref()
                    .is_some_and(|r| matches!(r.state, SendState::Sent | SendState::Skipped)))
        {
            SendClaim::Finished(row.ok_or_else(|| {
                crate::store::StoreError::Corrupt("engine send queue has no ledger row".into())
            })?)
        } else if state == "dead" {
            SendClaim::GaveUp(row.ok_or_else(|| {
                crate::store::StoreError::Corrupt("dead engine send queue has no ledger row".into())
            })?)
        } else if state == "leased" && lease_until.is_some_and(|until| until > c.now) {
            SendClaim::Busy(row.ok_or_else(|| {
                crate::store::StoreError::Corrupt(
                    "leased engine send queue has no ledger row".into(),
                )
            })?)
        } else if state == "pending" && next_attempt_at > c.now {
            SendClaim::Waiting(row.ok_or_else(|| {
                crate::store::StoreError::Corrupt(
                    "pending engine send queue has no ledger row".into(),
                )
            })?)
        } else if attempts >= max_attempts {
            sqlx::query("UPDATE effects_queue SET state='dead',lease_token=NULL,lease_until=NULL,updated_at=$3 WHERE scope_id=$1 AND kind='engine_send' AND effect_key=$2")
                .bind(self.db.scope_id().as_uuid()).bind(c.send_key).bind(c.now).execute(&mut *tx).await?;
            sqlx::query("UPDATE engine_sends SET state='failed',updated_at=$3 WHERE scope_id=$1 AND send_key=$2")
                .bind(self.db.scope_id().as_uuid()).bind(c.send_key).bind(c.now).execute(&mut *tx).await?;
            let row = sqlx::query(concat!(
                send_select!(),
                " WHERE e.scope_id=$1 AND e.send_key=$2"
            ))
            .bind(self.db.scope_id().as_uuid())
            .bind(c.send_key)
            .fetch_one(&mut *tx)
            .await?;
            SendClaim::GaveUp(send_from(&row)?)
        } else {
            let token = Uuid::now_v7();
            let resumed_from = row
                .as_ref()
                .and_then(|r| (state == "leased").then_some(r.claimed_at).flatten());
            let attempt: i64 = sqlx::query_scalar("UPDATE effects_queue SET state='leased',attempts=attempts+1,lease_token=$3,lease_until=$4,updated_at=$5 WHERE scope_id=$1 AND kind='engine_send' AND effect_key=$2 AND (state IN ('pending','leased') OR (state='done' AND $6)) AND (lease_until IS NULL OR lease_until<=$5) AND next_attempt_at<=$5 AND attempts<max_attempts RETURNING attempts")
                .bind(self.db.scope_id().as_uuid()).bind(c.send_key).bind(token).bind(c.now+c.lease).bind(c.now).bind(recover)
                .fetch_optional(&mut *tx).await?.ok_or_else(|| crate::store::StoreError::Conflict("engine send queue claim lost".into()))?;
            if row.is_some() {
                let n = sqlx::query("UPDATE engine_sends SET state='sending',attempts=$3,claimed_at=$4,finished_at=NULL,updated_at=$4 WHERE scope_id=$1 AND send_key=$2")
                    .bind(self.db.scope_id().as_uuid()).bind(c.send_key).bind(attempt).bind(c.now).execute(&mut *tx).await?.rows_affected();
                if n != 1 {
                    return Err(crate::store::StoreError::Corrupt(
                        "engine send queue row has no ledger row".into(),
                    ));
                }
            } else {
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
                    .bind(attempt)
                    .bind("")
                    .bind(false)
                    .bind(Some(c.now))
                    .bind(None::<time::OffsetDateTime>)
                    .bind(c.now)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected();
                if n != 1 {
                    return Err(crate::store::StoreError::Corrupt(
                        "engine send ledger insert conflicted without a row".into(),
                    ));
                }
            }
            SendClaim::Claimed {
                attempt,
                lease_token: token,
                resumed_from,
            }
        };
        tx.commit().await?;
        Ok(out)
    }

    pub(super) async fn finish_engine_send(&self, f: &EngineSendFinish<'_>) -> StoreResult<bool> {
        let mut tx = begin(&self.db).await?;
        let finished = (f.state != SendState::Failed).then_some(f.now);
        let queue_state = if f.refund || f.state == SendState::Failed {
            "pending"
        } else {
            "done"
        };
        let queue = sqlx::query("UPDATE effects_queue SET state=CASE WHEN $5=0 AND $4='pending' AND attempts>=max_attempts THEN 'dead' ELSE $4 END,attempts=attempts-$5,next_attempt_at=COALESCE($6,next_attempt_at),lease_token=NULL,lease_until=NULL,last_error_class=CASE WHEN $5=1 THEN NULL ELSE $7 END,updated_at=$8 WHERE scope_id=$1 AND kind='engine_send' AND effect_key=$2 AND state='leased' AND lease_token=$3 AND lease_until>$8 AND attempts=$9")
            .bind(self.db.scope_id().as_uuid()).bind(f.send_key).bind(f.lease_token).bind(queue_state).bind(i64::from(f.refund))
            .bind(f.next_attempt_at).bind(if f.refund { None } else { f.error_class }).bind(f.now).bind(f.attempt)
            .execute(&mut *tx).await?.rows_affected();
        if queue != 1 {
            tx.rollback().await?;
            return Ok(false);
        }
        // The queue row above fenced the lease; the ledger records the outcome.
        let n = sqlx::query("UPDATE engine_sends SET state=$3,error_class=$4,reason=$5,finished_at=$6,updated_at=$7,attempts=attempts-$8 WHERE scope_id=$1 AND send_key=$2 AND state='sending'")
            .bind(self.db.scope_id().as_uuid()).bind(f.send_key).bind(f.state.as_str()).bind(f.error_class).bind(f.reason)
            .bind(finished).bind(f.now).bind(i64::from(f.refund))
            .execute(&mut *tx).await?.rows_affected();
        if n != 1 {
            tx.rollback().await?;
            return Ok(false);
        }
        tx.commit().await?;
        Ok(true)
    }

    pub(super) async fn seed_engine_send(&self, s: &EngineSendSeed<'_>) -> StoreResult<bool> {
        let mut tx = begin(&self.db).await?;
        sqlx::query("INSERT INTO effects_queue (scope_id,id,kind,effect_key,payload_ref,state,attempts,max_attempts,next_attempt_at,created_at,updated_at) VALUES ($1,$2,'engine_send',$3,$4,'done',0,6,$5,$5,$5) ON CONFLICT (scope_id,kind,effect_key) DO NOTHING")
            .bind(self.db.scope_id().as_uuid()).bind(Uuid::now_v7()).bind(s.send_key).bind(format!("engine_send:{}", s.send_key)).bind(s.now).execute(&mut *tx).await?;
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
            send_select!(),
            " WHERE e.scope_id = $1 AND e.send_key = $2"
        ))
        .bind(self.db.scope_id().as_uuid())
        .bind(send_key)
        .fetch_optional(&mut *self.db.read().await?)
        .await?
        .map(|r| send_from(&r))
        .transpose()
    }
}
