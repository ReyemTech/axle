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
        account_name: row.try_get("account_name")?,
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
        // One host and harness at a time: reconciling identities reads, merges and deletes
        // that machine's rows, and a concurrent report must not commit in between (SQLite's
        // single writer already serialises them).
        account_lock(&mut tx, &r.key.host, &r.key.harness).await?;
        let account = reconcile_account(&mut tx, r).await?;
        let mut written = 0;
        for w in &r.windows {
            // The guard is the rule: a reading no newer than the stored one changes nothing.
            written += sqlx::query(
                "INSERT INTO account_limits (host, harness, account_ref, window_minutes,
                     used_percent, resets_at, plan, source, session_id, observed_at, received_at,
                     account_name)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
                 ON CONFLICT (scope_id, host, harness, account_ref, window_minutes) DO UPDATE SET
                     used_percent = excluded.used_percent, resets_at = excluded.resets_at,
                     plan = excluded.plan, source = excluded.source,
                     session_id = excluded.session_id, observed_at = excluded.observed_at,
                     received_at = excluded.received_at,
                     account_name = excluded.account_name
                 WHERE excluded.observed_at > account_limits.observed_at",
            )
            .bind(&r.key.host)
            .bind(&r.key.harness)
            .bind(&account)
            .bind(w.minutes)
            .bind(w.used_percent)
            .bind(w.resets_at)
            .bind(&r.plan)
            .bind(r.source.as_str())
            .bind(r.session.as_uuid())
            .bind(r.observed_at)
            .bind(r.received_at)
            .bind(&r.account_name)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        }
        // The session's own binding, whether or not a window moved.
        let bound = sqlx::query(
            "INSERT INTO session_limit_accounts (session_id, host, harness, account_ref,
                 observed_at)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (session_id) DO UPDATE SET
                 host = excluded.host, harness = excluded.harness,
                 account_ref = excluded.account_ref, observed_at = excluded.observed_at
             WHERE excluded.observed_at >= session_limit_accounts.observed_at
             RETURNING session_id",
        )
        .bind(r.session.as_uuid())
        .bind(&r.key.host)
        .bind(&r.key.harness)
        .bind(&account)
        .bind(r.observed_at)
        .fetch_optional(&mut *tx)
        .await?
        .is_some();
        // The session's account name follows its binding: only a reading the binding took.
        if bound {
            sqlx::query("UPDATE sessions SET account_name = $2 WHERE id = $1")
                .bind(r.session.as_uuid())
                .bind(&r.account_name)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(u32::try_from(written).unwrap_or(u32::MAX))
    }

    pub(super) async fn account_limits(
        &self,
        host: Option<&str>,
    ) -> StoreResult<Vec<AccountLimit>> {
        sqlx::query(
            "SELECT host, harness, account_ref, window_minutes, used_percent, resets_at, plan,
                    source, session_id, observed_at, received_at, account_name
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

/// The account a reading is stored under. A Codex rollout names no account (`default`) while
/// the app-server names it, so one login would split in two: a `default` reading joins the
/// one account already known for its host and harness (and stays `default` when there are
/// none or several), and a named reading that is the host's one named account takes over its
/// `default` readings (the newest per window wins) and the sessions bound to them.
async fn reconcile_account(tx: &mut sqlx::PgConnection, r: &LimitReport) -> StoreResult<String> {
    let named: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT account_ref FROM account_limits
          WHERE host = $1 AND harness = $2 AND account_ref <> 'default'",
    )
    .bind(&r.key.host)
    .bind(&r.key.harness)
    .fetch_all(&mut *tx)
    .await?;
    if r.key.account_ref == "default" {
        return Ok(match named.as_slice() {
            [one] => one.clone(),
            _ => r.key.account_ref.clone(),
        });
    }
    // Only while this is the host's one named account: the `default` readings are then
    // its own. Several named accounts leave them as they are.
    if named.iter().any(|n| *n != r.key.account_ref) {
        return Ok(r.key.account_ref.clone());
    }
    // Each `default` window moves to the named account unless this report has that window
    // at least as recently; a newer stored row wins on conflict.
    let windows: Vec<i64> = r.windows.iter().map(|w| w.minutes).collect();
    sqlx::query(
        "INSERT INTO account_limits (host, harness, account_ref, window_minutes, used_percent,
             resets_at, plan, source, session_id, observed_at, received_at, account_name)
         SELECT host, harness, $3, window_minutes, used_percent, resets_at, plan, source,
                session_id, observed_at, received_at, account_name
           FROM account_limits
          WHERE host = $1 AND harness = $2 AND account_ref = 'default'
            AND NOT (window_minutes = ANY($4) AND observed_at <= $5)
         ON CONFLICT (scope_id, host, harness, account_ref, window_minutes) DO UPDATE SET
             used_percent = excluded.used_percent, resets_at = excluded.resets_at,
             plan = excluded.plan, source = excluded.source,
             session_id = excluded.session_id, observed_at = excluded.observed_at,
             received_at = excluded.received_at, account_name = excluded.account_name
         WHERE excluded.observed_at > account_limits.observed_at",
    )
    .bind(&r.key.host)
    .bind(&r.key.harness)
    .bind(&r.key.account_ref)
    .bind(&windows)
    .bind(r.observed_at)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "DELETE FROM account_limits
          WHERE host = $1 AND harness = $2 AND account_ref = 'default'",
    )
    .bind(&r.key.host)
    .bind(&r.key.harness)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE session_limit_accounts SET account_ref = $1
          WHERE host = $2 AND harness = $3 AND account_ref = 'default'",
    )
    .bind(&r.key.account_ref)
    .bind(&r.key.host)
    .bind(&r.key.harness)
    .execute(&mut *tx)
    .await?;
    Ok(r.key.account_ref.clone())
}

/// Serialises `account_limits` writes for one `(host, harness)` in the scope. Taken after
/// MERGE_LOCK (`begin`); its holder takes no other advisory lock.
async fn account_lock(tx: &mut sqlx::PgConnection, host: &str, harness: &str) -> StoreResult<()> {
    sqlx::query(
        "SELECT pg_advisory_xact_lock($1,
             hashtext(current_setting('axl.scope_id') || ':' || $2 || ':' || $3))",
    )
    .bind(LIMITS_LOCK)
    .bind(host)
    .bind(harness)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// The advisory lock class of [`account_lock`] ("axll").
const LIMITS_LOCK: i32 = 0x6178_6c6c;
