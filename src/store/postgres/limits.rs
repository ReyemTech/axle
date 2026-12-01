//! Harness rate-limit readings (`account_limits`).

use sqlx::Row;
use sqlx::postgres::PgRow;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::domain::SessionId;
use crate::store::{AccountKey, AccountLimit, LimitReport, LimitWindow, StoreResult};

use super::PostgresStore;
use super::common::{begin, opt_id, parse_text};

fn limit_from(row: &PgRow) -> StoreResult<AccountLimit> {
    Ok(AccountLimit {
        key: AccountKey {
            host: row.try_get("host")?,
            harness: row.try_get("harness")?,
            account_ref: row.try_get("account_ref")?,
        },
        window: LimitWindow {
            minutes: row.try_get("window_minutes")?,
            used_percent: row.try_get("used_percent")?,
            resets_at: row.try_get("resets_at")?,
        },
        plan: row.try_get("plan")?,
        source: parse_text(row.try_get("source")?)?,
        session: opt_id(row, "session_id")?,
        observed_at: row.try_get("observed_at")?,
        received_at: row.try_get("received_at")?,
    })
}

impl PostgresStore {
    pub(super) async fn record_account_limits(&self, r: &LimitReport) -> StoreResult<u32> {
        let mut tx = begin(&self.db).await?;
        let mut written = 0;
        for w in &r.windows {
            // The guard is the rule: a reading no newer than the stored one changes nothing.
            written += sqlx::query(
                "INSERT INTO account_limits (host, harness, account_ref, window_minutes,
                     used_percent, resets_at, plan, source, session_id, observed_at, received_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
                 ON CONFLICT (host, harness, account_ref, window_minutes) DO UPDATE SET
                     used_percent = excluded.used_percent, resets_at = excluded.resets_at,
                     plan = excluded.plan, source = excluded.source,
                     session_id = excluded.session_id, observed_at = excluded.observed_at,
                     received_at = excluded.received_at
                 WHERE excluded.observed_at > account_limits.observed_at",
            )
            .bind(&r.key.host)
            .bind(&r.key.harness)
            .bind(&r.key.account_ref)
            .bind(w.minutes)
            .bind(w.used_percent)
            .bind(w.resets_at)
            .bind(&r.plan)
            .bind(r.source.as_str())
            .bind(r.session.as_uuid())
            .bind(r.observed_at)
            .bind(r.received_at)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        }
        // The session's own binding, whether or not a window moved.
        sqlx::query(
            "INSERT INTO session_limit_accounts (session_id, host, harness, account_ref,
                 observed_at)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (session_id) DO UPDATE SET
                 host = excluded.host, harness = excluded.harness,
                 account_ref = excluded.account_ref, observed_at = excluded.observed_at
             WHERE excluded.observed_at >= session_limit_accounts.observed_at",
        )
        .bind(r.session.as_uuid())
        .bind(&r.key.host)
        .bind(&r.key.harness)
        .bind(&r.key.account_ref)
        .bind(r.observed_at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(u32::try_from(written).unwrap_or(u32::MAX))
    }

    pub(super) async fn account_limits(
        &self,
        host: Option<&str>,
    ) -> StoreResult<Vec<AccountLimit>> {
        sqlx::query(
            "SELECT host, harness, account_ref, window_minutes, used_percent, resets_at, plan,
                    source, session_id, observed_at, received_at
               FROM account_limits
              WHERE $1::text IS NULL OR host = $1
              ORDER BY host, harness, account_ref, window_minutes",
        )
        .bind(host)
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(limit_from)
        .collect()
    }

    pub(super) async fn session_accounts(
        &self,
        sessions: &[SessionId],
    ) -> StoreResult<Vec<(SessionId, AccountKey)>> {
        let ids: Vec<Uuid> = sessions.iter().map(|s| s.as_uuid()).collect();
        let rows = sqlx::query(
            "SELECT session_id, host, harness, account_ref
               FROM session_limit_accounts
              WHERE session_id = ANY($1)",
        )
        .bind(&ids)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        let mut found = std::collections::HashMap::new();
        for row in &rows {
            let id: Uuid = row.try_get("session_id")?;
            found.insert(
                id,
                AccountKey {
                    host: row.try_get("host")?,
                    harness: row.try_get("harness")?,
                    account_ref: row.try_get("account_ref")?,
                },
            );
        }
        // In the order asked, like the SQLite backend.
        Ok(sessions
            .iter()
            .filter_map(|s| found.get(&s.as_uuid()).map(|k| (*s, k.clone())))
            .collect())
    }

    pub(super) async fn sweep_account_limits(&self, before: OffsetDateTime) -> StoreResult<u64> {
        let mut tx = begin(&self.db).await?;
        let n = sqlx::query("DELETE FROM account_limits WHERE observed_at < $1")
            .bind(before)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        sqlx::query("DELETE FROM session_limit_accounts WHERE observed_at < $1")
            .bind(before)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(n)
    }
}
