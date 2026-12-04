//! The `metrics` area on SQLite: grouped counts for `/metrics` (see `store::metrics`).

use sqlx::Row;
use time::OffsetDateTime;

use crate::store::{HANDOFF_TERMINAL_WINDOW, MetricsCounts, QUIET_AFTER, StoreResult};

use super::SqliteStore;
use super::common::{parse_text, ts};

impl SqliteStore {
    pub(super) async fn metrics_counts(
        &self,
        now: OffsetDateTime,
        live_since: OffsetDateTime,
    ) -> StoreResult<MetricsCounts> {
        let in_scope = self.db.scope();
        let mut c = self.db.read().await?;
        let tasks = sqlx::query(
            "SELECT status, COUNT(*) AS n FROM tasks WHERE scope_id = ?1 GROUP
                         BY status ORDER BY status",
        )
        .bind(in_scope)
        .fetch_all(&mut *c)
        .await?
        .iter()
        .map(|row| Ok((parse_text(row.try_get("status")?)?, count(row)?)))
        .collect::<StoreResult<Vec<_>>>()?;
        let now_text = ts::enc(now);
        // The same rule as `list_queued`.
        let queued_tasks: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM tasks
              WHERE scope_id = ?1 AND sanctioned = 1
                AND (status = 'open'
                     OR (status IN ('claimed', 'planning') AND lease_expires_at <= ?2))
                AND NOT EXISTS (SELECT 1 FROM sessions s
                                 WHERE s.scope_id = ?1 AND s.wake_task_id = tasks.id
                                   AND s.wake_until > ?2)",
        )
        .bind(in_scope)
        .bind(&now_text)
        .fetch_one(&mut *c)
        .await?;
        let pending_wakes: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM pending_wakes WHERE scope_id = ?1")
                .bind(in_scope)
                .fetch_one(&mut *c)
                .await?;
        let live_sessions: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sessions WHERE scope_id = ?1 AND last_heartbeat_at >= ?2",
        )
        .bind(in_scope)
        .bind(ts::enc(live_since))
        .fetch_one(&mut *c)
        .await?;
        let handoffs = sqlx::query(
            "SELECT state, COUNT(*) AS n FROM session_handoffs
              WHERE scope_id = ?1 AND (state IN ('requested', 'composing', 'saved', 'resetting',
                'awaiting_clear')
                 OR updated_at >= ?2)
              GROUP BY state ORDER BY state",
        )
        .bind(in_scope)
        .bind(ts::enc(now - HANDOFF_TERMINAL_WINDOW))
        .fetch_all(&mut *c)
        .await?
        .iter()
        .map(|row| Ok((parse_text(row.try_get("state")?)?, count(row)?)))
        .collect::<StoreResult<Vec<_>>>()?;
        // `delegation_status`: a stored `active` one reads `quiet` after `QUIET_AFTER`.
        let delegations = sqlx::query(
            "SELECT CASE WHEN status = 'active' AND last_activity_at <= ?2 THEN 'quiet'
                         ELSE status END AS status,
                    COUNT(*) AS n
               FROM delegations WHERE scope_id = ?1 AND status IN ('active', 'lost')
              GROUP BY 1 ORDER BY 1",
        )
        .bind(in_scope)
        .bind(ts::enc(now - QUIET_AFTER))
        .fetch_all(&mut *c)
        .await?
        .iter()
        .map(|row| Ok((parse_text(row.try_get("status")?)?, count(row)?)))
        .collect::<StoreResult<Vec<_>>>()?;
        Ok(MetricsCounts {
            tasks,
            queued_tasks: queued_tasks as u64,
            pending_wakes: pending_wakes as u64,
            live_sessions: live_sessions as u64,
            handoffs,
            delegations,
        })
    }
}

fn count(row: &sqlx::sqlite::SqliteRow) -> StoreResult<u64> {
    Ok(row.try_get::<i64, _>("n")? as u64)
}
