//! Postgres storage for normalized limit stops and reset continuations.

use sqlx::Row;
use sqlx::postgres::PgRow;
use time::OffsetDateTime;

use crate::domain::SessionId;
use crate::store::{
    LimitKind, LimitStop, LimitStopReport, LimitWait, ModelFamily, StoreError, StoreResult,
};

use super::PostgresStore;
use super::common::opt_id;

fn parse_kind(s: &str) -> StoreResult<LimitKind> {
    Ok(match s {
        "five_hour" => LimitKind::FiveHour,
        "weekly" => LimitKind::Weekly,
        "model_weekly" => LimitKind::ModelWeekly,
        "credits" => LimitKind::Credits,
        _ => return Err(StoreError::Corrupt(format!("unknown limit kind {s:?}"))),
    })
}

fn parse_model(s: &str) -> StoreResult<Option<ModelFamily>> {
    Ok(match s {
        "" => None,
        "opus" => Some(ModelFamily::Opus),
        "sonnet" => Some(ModelFamily::Sonnet),
        "haiku" => Some(ModelFamily::Haiku),
        _ => return Err(StoreError::Corrupt(format!("unknown limit model {s:?}"))),
    })
}

fn kind_text(kind: LimitKind) -> &'static str {
    match kind {
        LimitKind::FiveHour => "five_hour",
        LimitKind::Weekly => "weekly",
        LimitKind::ModelWeekly => "model_weekly",
        LimitKind::Credits => "credits",
    }
}

fn wait_from(row: &PgRow) -> StoreResult<LimitWait> {
    Ok(LimitWait {
        id: row.try_get("id")?,
        session: opt_id(row, "session_id")?
            .ok_or_else(|| StoreError::Corrupt("limit stop lost its session".into()))?,
        stop: LimitStop {
            kind: parse_kind(row.try_get::<String, _>("window_kind")?.as_str())?,
            model: parse_model(row.try_get::<String, _>("model_family")?.as_str())?,
            resets_at: row.try_get("resets_at")?,
        },
        stopped_at: row.try_get("stopped_at")?,
        cooldown_until: row.try_get("cooldown_until")?,
        continue_at: row.try_get("due_at")?,
        chain_id: row
            .try_get::<Option<String>, _>("chain_id")?
            .unwrap_or_default(),
        chain_count: row
            .try_get::<Option<i32>, _>("chain_count")?
            .unwrap_or(0)
            .clamp(0, 5) as u8,
        claimed_at: row.try_get("claimed_at")?,
        cancelled_at: row.try_get("cancelled_at")?,
        sent_at: row.try_get("sent_at")?,
    })
}

impl PostgresStore {
    pub(super) async fn record_limit_stop(&self, r: &LimitStopReport) -> StoreResult<LimitWait> {
        let mut tx = self.db.write().await?;
        let fresh = sqlx::query(
            "INSERT INTO limit_stops (id, host, harness, account_ref, session_id,
                 window_kind, model_family, stopped_at, resets_at, cooldown_until)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(&r.id)
        .bind(&r.key.host)
        .bind(&r.key.harness)
        .bind(&r.key.account_ref)
        .bind(r.session.as_uuid())
        .bind(kind_text(r.stop.kind))
        .bind(
            r.stop
                .model
                .map_or_else(String::new, |m| format!("{m:?}").to_ascii_lowercase()),
        )
        .bind(r.observed_at)
        .bind(r.stop.resets_at)
        .bind(r.cooldown_until)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        // A new stop is a reading too: it names the session's account, unless a newer window
        // reading already bound the session.
        if fresh {
            sqlx::query(
                "UPDATE sessions SET account_name = $2
                  WHERE id = $1
                    AND NOT EXISTS (SELECT 1 FROM session_limit_accounts l
                                     WHERE l.session_id = $1 AND l.observed_at > $3)",
            )
            .bind(r.session.as_uuid())
            .bind(&r.account_name)
            .bind(r.observed_at)
            .execute(&mut *tx)
            .await?;
        }
        if let Some(due_at) = r.continue_at {
            sqlx::query(
                "INSERT INTO limit_continuations (stop_id, session_id, due_at, chain_id, chain_count)
                 VALUES ($1, $2, $3, $4, $5) ON CONFLICT (stop_id) DO NOTHING",
            )
            .bind(&r.id)
            .bind(r.session.as_uuid())
            .bind(due_at)
            .bind(&r.chain_id)
            .bind(i32::from(r.chain_count))
            .execute(&mut *tx)
            .await?;
        }
        let row = sqlx::query(concat!(
            "SELECT s.id, s.session_id, s.window_kind, s.model_family, s.stopped_at, ",
            "s.resets_at, s.cooldown_until, c.due_at, c.chain_id, c.chain_count, ",
            "c.claimed_at, c.cancelled_at, c.sent_at FROM limit_stops s ",
            "LEFT JOIN limit_continuations c ON c.scope_id = $1 AND c.scope_id = s.scope_id AND c.stop_id = s.id ",
            "WHERE s.scope_id = $1 AND s.id = $2"
        ))
        .bind(self.db.scope_id().as_uuid())
        .bind(&r.id)
        .fetch_one(&mut *tx)
        .await?;
        let wait = wait_from(&row)?;
        tx.commit().await?;
        Ok(wait)
    }

    pub(super) async fn limit_waits_for_session(
        &self,
        session: SessionId,
    ) -> StoreResult<Vec<LimitWait>> {
        sqlx::query(concat!(
            "SELECT s.id, s.session_id, s.window_kind, s.model_family, s.stopped_at, ",
            "s.resets_at, s.cooldown_until, c.due_at, c.chain_id, c.chain_count, ",
            "c.claimed_at, c.cancelled_at, c.sent_at FROM limit_stops s ",
            "LEFT JOIN limit_continuations c ON c.scope_id = $1 AND c.scope_id = s.scope_id AND c.stop_id = s.id ",
            "WHERE s.scope_id = $1 AND s.session_id = $2 ORDER BY s.stopped_at DESC"
        ))
        .bind(self.db.scope_id().as_uuid())
        .bind(session.as_uuid())
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(wait_from)
        .collect()
    }

    pub(super) async fn cancel_limit_continue(
        &self,
        session: SessionId,
        id: &str,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let changed = sqlx::query(
            "UPDATE limit_continuations SET cancelled_at = $1
              WHERE scope_id = $2 AND stop_id = $3 AND session_id = $4
                AND cancelled_at IS NULL AND sent_at IS NULL
                AND (claimed_at IS NULL OR claimed_at <= $5)",
        )
        .bind(now)
        .bind(self.db.scope_id().as_uuid())
        .bind(id)
        .bind(session.as_uuid())
        .bind(now - time::Duration::minutes(2))
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        tx.commit().await?;
        Ok(changed)
    }

    pub(super) async fn due_limit_continues(
        &self,
        now: OffsetDateTime,
        limit: u32,
    ) -> StoreResult<Vec<LimitWait>> {
        sqlx::query(concat!(
            "SELECT s.id, s.session_id, s.window_kind, s.model_family, s.stopped_at, ",
            "s.resets_at, s.cooldown_until, c.due_at, c.chain_id, c.chain_count, ",
            "c.claimed_at, c.cancelled_at, c.sent_at FROM limit_stops s ",
            "LEFT JOIN limit_continuations c ON c.scope_id = s.scope_id AND c.stop_id = s.id ",
            "WHERE s.scope_id = $1 AND c.scope_id = $1 AND c.due_at <= $2 AND c.cancelled_at IS NULL AND c.sent_at IS NULL ",
            "ORDER BY c.due_at, s.id LIMIT $3"
        ))
        .bind(self.db.scope_id().as_uuid())
        .bind(now)
        .bind(i64::from(limit))
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(wait_from)
        .collect()
    }

    pub(super) async fn mark_limit_continue_sent(
        &self,
        id: &str,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let changed = sqlx::query(
            "UPDATE limit_continuations SET sent_at = $1
              WHERE scope_id = $2 AND stop_id = $3 AND cancelled_at IS NULL AND sent_at IS NULL",
        )
        .bind(now)
        .bind(self.db.scope_id().as_uuid())
        .bind(id)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        tx.commit().await?;
        Ok(changed)
    }

    pub(super) async fn claim_limit_continue(
        &self,
        id: &str,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let changed = sqlx::query(
            "UPDATE limit_continuations SET claimed_at = $1
              WHERE scope_id = $2 AND stop_id = $3 AND cancelled_at IS NULL AND sent_at IS NULL
                AND (claimed_at IS NULL OR claimed_at <= $4)",
        )
        .bind(now)
        .bind(self.db.scope_id().as_uuid())
        .bind(id)
        .bind(now - time::Duration::minutes(2))
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        tx.commit().await?;
        Ok(changed)
    }
}
