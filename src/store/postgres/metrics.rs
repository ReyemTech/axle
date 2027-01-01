//! The `metrics` area on PostgreSQL: grouped counts for `/metrics` (see `store::metrics`).

use sqlx::Row;
use time::OffsetDateTime;

use crate::store::{
    DbStats, GROWING_TABLES, HANDOFF_TERMINAL_WINDOW, MetricsCounts, QUIET_AFTER, StoreResult,
};

use super::PostgresStore;
use super::common::parse_text;

impl PostgresStore {
    pub(super) async fn metrics_counts(
        &self,
        now: OffsetDateTime,
        live_since: OffsetDateTime,
    ) -> StoreResult<MetricsCounts> {
        let mut c = self.db.read().await?;
        let tasks =
            sqlx::query("SELECT status, COUNT(*) AS n FROM tasks GROUP BY status ORDER BY status")
                .fetch_all(&mut *c)
                .await?
                .iter()
                .map(|row| Ok((parse_text(row.try_get("status")?)?, count(row)?)))
                .collect::<StoreResult<Vec<_>>>()?;
        // `list_queued`'s rule, without its blocker gate.
        let queued_tasks: i64 = sqlx::query_scalar(concat!(
            "SELECT COUNT(*) FROM tasks
              WHERE sanctioned
                AND (status = 'open'
                     OR (status IN ('claimed', 'planning') AND lease_expires_at <= $1))
                AND NOT EXISTS (SELECT 1 FROM sessions s
                                 WHERE s.wake_task_id = tasks.id AND s.wake_until > $1)
                AND ",
            queue_has_work!()
        ))
        .bind(now)
        .fetch_one(&mut *c)
        .await?;
        let pending_wakes: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pending_wakes")
            .fetch_one(&mut *c)
            .await?;
        let live_sessions: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM sessions WHERE last_heartbeat_at >= $1")
                .bind(live_since)
                .fetch_one(&mut *c)
                .await?;
        let handoffs = sqlx::query(
            "SELECT state, COUNT(*) AS n FROM session_handoffs
              WHERE state IN ('requested', 'composing', 'saved', 'resetting', 'awaiting_clear')
                 OR updated_at >= $1
              GROUP BY state ORDER BY state",
        )
        .bind(now - HANDOFF_TERMINAL_WINDOW)
        .fetch_all(&mut *c)
        .await?
        .iter()
        .map(|row| Ok((parse_text(row.try_get("state")?)?, count(row)?)))
        .collect::<StoreResult<Vec<_>>>()?;
        // `delegation_status`: a stored `active` one reads `quiet` after `QUIET_AFTER`.
        let delegations = sqlx::query(
            "SELECT CASE WHEN status = 'active' AND last_activity_at <= $1 THEN 'quiet'
                         ELSE status END AS status,
                    COUNT(*) AS n
               FROM delegations WHERE status IN ('active', 'lost')
              GROUP BY 1 ORDER BY 1",
        )
        .bind(now - QUIET_AFTER)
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

    pub(super) async fn db_stats(&self, table_rows: bool) -> StoreResult<DbStats> {
        // The pool first, before this call checks a connection out itself.
        let (pool_size, pool_idle) = self.db.pool_counts();
        let pool_max = self.db.pool_max();
        let table_rows = if table_rows {
            // The statistics collector's live-row estimate: no scan, every scope (the
            // catalogue has no row-level security), current within about a second.
            let mut c = self.db.read().await?;
            let found: Vec<(String, i64)> = sqlx::query_as(
                "SELECT relname::text, n_live_tup FROM pg_stat_user_tables
                  WHERE schemaname = current_schema() AND relname = ANY($1)",
            )
            .bind(&GROWING_TABLES[..])
            .fetch_all(&mut *c)
            .await?;
            Some(
                GROWING_TABLES
                    .iter()
                    .map(|t| {
                        let n = found.iter().find(|(name, _)| name == t).map_or(0, |f| f.1);
                        (*t, u64::try_from(n).unwrap_or(0))
                    })
                    .collect(),
            )
        } else {
            None
        };
        Ok(DbStats {
            pool_size,
            pool_idle,
            pool_max,
            table_rows,
            sqlite_wal_bytes: None,
        })
    }

    pub(super) fn observe_pool_acquire(&self, observer: crate::store::AcquireObserver) {
        self.db.observe_acquire(observer);
    }
}

fn count(row: &sqlx::postgres::PgRow) -> StoreResult<u64> {
    Ok(row.try_get::<i64, _>("n")? as u64)
}
