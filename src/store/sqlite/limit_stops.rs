//! SQLite storage for normalized limit stops and reset continuations.

use sqlx::Row;
use sqlx::sqlite::SqliteRow;
use time::OffsetDateTime;

use crate::domain::SessionId;
use crate::store::{LimitKind, LimitStop, LimitStopReport, LimitWait, ModelFamily, StoreResult};

use super::SqliteStore;
use super::common::{opt_uuid, ts};

fn parse_kind(s: &str) -> StoreResult<LimitKind> {
    Ok(match s {
        "five_hour" => LimitKind::FiveHour,
        "weekly" => LimitKind::Weekly,
        "model_weekly" => LimitKind::ModelWeekly,
        "credits" => LimitKind::Credits,
        _ => {
            return Err(crate::store::StoreError::Corrupt(format!(
                "unknown limit kind {s:?}"
            )));
        }
    })
}

fn parse_model(s: &str) -> StoreResult<Option<ModelFamily>> {
    Ok(match s {
        "" => None,
        "opus" => Some(ModelFamily::Opus),
        "sonnet" => Some(ModelFamily::Sonnet),
        "haiku" => Some(ModelFamily::Haiku),
        _ => {
            return Err(crate::store::StoreError::Corrupt(format!(
                "unknown limit model {s:?}"
            )));
        }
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

fn wait_from(row: &SqliteRow) -> StoreResult<LimitWait> {
    let opt_ts = |name: &str| -> StoreResult<Option<OffsetDateTime>> {
        row.try_get::<Option<String>, _>(name)?
            .map(|s| ts::dec(&s))
            .transpose()
    };
    let model = parse_model(row.try_get::<String, _>("model_family")?.as_str())?;
    Ok(LimitWait {
        id: row.try_get("id")?,
        session: opt_uuid(row, "session_id")?.ok_or_else(|| {
            crate::store::StoreError::Corrupt("limit stop lost its session".into())
        })?,
        stop: LimitStop {
            kind: parse_kind(row.try_get::<String, _>("window_kind")?.as_str())?,
            model,
            resets_at: opt_ts("resets_at")?,
        },
        stopped_at: ts::dec(row.try_get("stopped_at")?)?,
        cooldown_until: ts::dec(row.try_get("cooldown_until")?)?,
        continue_at: opt_ts("due_at")?,
        chain_id: row
            .try_get::<Option<String>, _>("chain_id")?
            .unwrap_or_default(),
        chain_count: row
            .try_get::<Option<i64>, _>("chain_count")?
            .unwrap_or(0)
            .clamp(0, 5) as u8,
        claimed_at: opt_ts("claimed_at")?,
        cancelled_at: opt_ts("cancelled_at")?,
        sent_at: opt_ts("sent_at")?,
    })
}

impl SqliteStore {
    pub(super) async fn record_limit_stop(&self, r: &LimitStopReport) -> StoreResult<LimitWait> {
        let scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let fresh = sqlx::query(
            "INSERT INTO limit_stops (scope_id, id, host, harness, account_ref, session_id,
                 window_kind, model_family, stopped_at, resets_at, cooldown_until)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(scope)
        .bind(&r.id)
        .bind(&r.key.host)
        .bind(&r.key.harness)
        .bind(&r.key.account_ref)
        .bind(r.session.to_string())
        .bind(kind_text(r.stop.kind))
        .bind(
            r.stop
                .model
                .map_or_else(String::new, |m| format!("{m:?}").to_ascii_lowercase()),
        )
        .bind(ts::enc(r.observed_at))
        .bind(r.stop.resets_at.map(ts::enc))
        .bind(ts::enc(r.cooldown_until))
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        // A new stop is a reading too: it names the session's account, unless a newer window
        // reading already bound the session.
        if fresh {
            sqlx::query(
                "UPDATE sessions SET account_name = ?3
                  WHERE scope_id = ?1 AND id = ?2
                    AND NOT EXISTS (SELECT 1 FROM session_limit_accounts l
                                     WHERE l.scope_id = ?1 AND l.session_id = ?2
                                       AND l.observed_at > ?4)",
            )
            .bind(scope)
            .bind(r.session.to_string())
            .bind(&r.account_name)
            .bind(ts::enc(r.observed_at))
            .execute(&mut *tx)
            .await?;
        }
        if let Some(due_at) = r.continue_at {
            sqlx::query(
                "INSERT INTO limit_continuations (scope_id, stop_id, session_id, due_at, chain_id, chain_count)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT (stop_id) DO NOTHING",
            )
            .bind(scope)
            .bind(&r.id)
            .bind(r.session.to_string())
            .bind(ts::enc(due_at))
            .bind(&r.chain_id)
            .bind(i64::from(r.chain_count))
            .execute(&mut *tx)
            .await?;
        }
        let row = sqlx::query(concat!(
            "SELECT s.id, s.session_id, s.window_kind, s.model_family, s.stopped_at, ",
            "s.resets_at, s.cooldown_until, c.due_at, c.chain_id, c.chain_count, ",
            "c.claimed_at, c.cancelled_at, c.sent_at FROM limit_stops s ",
            "LEFT JOIN limit_continuations c ON c.scope_id = ?1 AND c.scope_id = s.scope_id AND c.stop_id = s.id ",
            "WHERE s.scope_id = ?1 AND s.id = ?2"
        ))
        .bind(scope)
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
        let scope = self.db.scope();
        sqlx::query(concat!(
            "SELECT s.id, s.session_id, s.window_kind, s.model_family, s.stopped_at, ",
            "s.resets_at, s.cooldown_until, c.due_at, c.chain_id, c.chain_count, ",
            "c.claimed_at, c.cancelled_at, c.sent_at FROM limit_stops s ",
            "LEFT JOIN limit_continuations c ON c.scope_id = ?1 AND c.scope_id = s.scope_id AND c.stop_id = s.id ",
            "WHERE s.scope_id = ?1 AND s.session_id = ?2 ORDER BY s.stopped_at DESC"
        ))
        .bind(scope)
        .bind(session.to_string())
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
        let scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let changed = sqlx::query(
            "UPDATE limit_continuations SET cancelled_at = ?2
              WHERE scope_id = ?1 AND stop_id = ?3 AND session_id = ?4
                AND cancelled_at IS NULL AND sent_at IS NULL
                AND (claimed_at IS NULL OR claimed_at <= ?5)",
        )
        .bind(scope)
        .bind(ts::enc(now))
        .bind(id)
        .bind(session.to_string())
        .bind(ts::enc(now - time::Duration::minutes(2)))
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
        let scope = self.db.scope();
        sqlx::query(concat!(
            "SELECT s.id, s.session_id, s.window_kind, s.model_family, s.stopped_at, ",
            "s.resets_at, s.cooldown_until, c.due_at, c.chain_id, c.chain_count, ",
            "c.claimed_at, c.cancelled_at, c.sent_at FROM limit_stops s ",
            "LEFT JOIN limit_continuations c ON c.scope_id = s.scope_id AND c.stop_id = s.id ",
            "WHERE s.scope_id = ?1 AND c.scope_id = ?1 AND c.due_at <= ?2 AND c.cancelled_at IS NULL ",
            "AND c.sent_at IS NULL ORDER BY c.due_at, s.id LIMIT ?3"
        ))
        .bind(scope)
        .bind(ts::enc(now))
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
        let scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let changed = sqlx::query(
            "UPDATE limit_continuations SET sent_at = ?2
              WHERE scope_id = ?1 AND stop_id = ?3 AND cancelled_at IS NULL AND sent_at IS NULL",
        )
        .bind(scope)
        .bind(ts::enc(now))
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
        let scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let changed = sqlx::query(
            "UPDATE limit_continuations SET claimed_at = ?2
              WHERE scope_id = ?1 AND stop_id = ?3 AND cancelled_at IS NULL AND sent_at IS NULL
                AND (claimed_at IS NULL OR claimed_at <= ?4)",
        )
        .bind(scope)
        .bind(ts::enc(now))
        .bind(id)
        .bind(ts::enc(now - time::Duration::minutes(2)))
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        tx.commit().await?;
        Ok(changed)
    }
}
