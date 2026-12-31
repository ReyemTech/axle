//! Harness rate-limit readings (`account_limits`).

use sqlx::Row;
use sqlx::sqlite::SqliteRow;
use time::OffsetDateTime;

use crate::domain::SessionId;
use crate::store::{AccountKey, AccountLimit, LimitReport, LimitWindow, StoreResult};

use super::SqliteStore;
use super::common::{opt_uuid, parse_text, ts};

fn limit_from(row: &SqliteRow) -> StoreResult<AccountLimit> {
    let opt_ts = |name: &str| -> StoreResult<Option<OffsetDateTime>> {
        row.try_get::<Option<String>, _>(name)?
            .map(|s| ts::dec(&s))
            .transpose()
    };
    Ok(AccountLimit {
        key: AccountKey {
            host: row.try_get("host")?,
            harness: row.try_get("harness")?,
            account_ref: row.try_get("account_ref")?,
        },
        window: LimitWindow {
            minutes: row.try_get("window_minutes")?,
            used_percent: row.try_get("used_percent")?,
            resets_at: opt_ts("resets_at")?,
        },
        account_name: row.try_get("account_name")?,
        plan: row.try_get("plan")?,
        source: parse_text(row.try_get("source")?)?,
        session: opt_uuid(row, "session_id")?,
        observed_at: ts::dec(row.try_get("observed_at")?)?,
        received_at: ts::dec(row.try_get("received_at")?)?,
    })
}

impl SqliteStore {
    pub(super) async fn record_account_limits(&self, r: &LimitReport) -> StoreResult<u32> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let account = reconcile_account(&mut tx, in_scope, r).await?;
        let mut written = 0;
        for w in &r.windows {
            // The guard is the rule: a reading no newer than the stored one changes nothing.
            written += sqlx::query(
                "INSERT INTO account_limits (scope_id, host, harness, account_ref, window_minutes,
                     used_percent, resets_at, plan, source, session_id, observed_at, received_at,
                     account_name)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
                 ON CONFLICT (scope_id, host, harness, account_ref, window_minutes) DO UPDATE SET
                     used_percent = excluded.used_percent, resets_at = excluded.resets_at,
                     plan = excluded.plan, source = excluded.source,
                     session_id = excluded.session_id, observed_at = excluded.observed_at,
                     received_at = excluded.received_at,
                     account_name = excluded.account_name
                 WHERE excluded.observed_at > account_limits.observed_at",
            )
            .bind(in_scope)
            .bind(&r.key.host)
            .bind(&r.key.harness)
            .bind(&account)
            .bind(w.minutes)
            .bind(w.used_percent)
            .bind(w.resets_at.map(ts::enc))
            .bind(&r.plan)
            .bind(r.source.as_str())
            .bind(r.session.to_string())
            .bind(ts::enc(r.observed_at))
            .bind(ts::enc(r.received_at))
            .bind(&r.account_name)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        }
        // The session's own binding, whether or not a window moved.
        let bound = sqlx::query(
            "INSERT INTO session_limit_accounts (scope_id, session_id, host, harness, account_ref,
                 observed_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (session_id) DO UPDATE SET
                 host = excluded.host, harness = excluded.harness,
                 account_ref = excluded.account_ref, observed_at = excluded.observed_at
             WHERE excluded.observed_at >= session_limit_accounts.observed_at
             RETURNING session_id",
        )
        .bind(in_scope)
        .bind(r.session.to_string())
        .bind(&r.key.host)
        .bind(&r.key.harness)
        .bind(&account)
        .bind(ts::enc(r.observed_at))
        .fetch_optional(&mut *tx)
        .await?
        .is_some();
        // The session's account name follows its binding: only a reading the binding took.
        if bound {
            sqlx::query("UPDATE sessions SET account_name = ?3 WHERE scope_id = ?1 AND id = ?2")
                .bind(in_scope)
                .bind(r.session.to_string())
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
        let in_scope = self.db.scope();
        sqlx::query(
            "SELECT host, harness, account_ref, window_minutes, used_percent, resets_at, plan,
                    source, session_id, observed_at, received_at, account_name
               FROM account_limits
              WHERE scope_id = ?1 AND (?2 IS NULL OR host = ?2)
              ORDER BY host, harness, account_ref, window_minutes",
        )
        .bind(in_scope)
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
        let in_scope = self.db.scope();
        let mut c = self.db.read().await?;
        let mut out = Vec::with_capacity(sessions.len());
        for s in sessions {
            let row = sqlx::query(
                "SELECT host, harness, account_ref FROM session_limit_accounts
                  WHERE scope_id = ?1 AND session_id = ?2",
            )
            .bind(in_scope)
            .bind(s.to_string())
            .fetch_optional(&mut *c)
            .await?;
            if let Some(row) = row {
                out.push((
                    *s,
                    AccountKey {
                        host: row.try_get("host")?,
                        harness: row.try_get("harness")?,
                        account_ref: row.try_get("account_ref")?,
                    },
                ));
            }
        }
        Ok(out)
    }

    pub(super) async fn sweep_account_limits(&self, before: OffsetDateTime) -> StoreResult<u64> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let n = sqlx::query("DELETE FROM account_limits WHERE scope_id = ?1 AND observed_at < ?2")
            .bind(in_scope)
            .bind(ts::enc(before))
            .execute(&mut *tx)
            .await?
            .rows_affected();
        sqlx::query("DELETE FROM session_limit_accounts WHERE scope_id = ?1 AND observed_at < ?2")
            .bind(in_scope)
            .bind(ts::enc(before))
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
async fn reconcile_account(
    tx: &mut sqlx::SqliteConnection,
    in_scope: &str,
    r: &LimitReport,
) -> StoreResult<String> {
    let named: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT account_ref FROM account_limits
          WHERE scope_id = ?1 AND host = ?2 AND harness = ?3 AND account_ref <> 'default'",
    )
    .bind(in_scope)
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
    let windows = format!(
        ",{},",
        r.windows
            .iter()
            .map(|w| w.minutes.to_string())
            .collect::<Vec<_>>()
            .join(",")
    );
    sqlx::query(
        "INSERT INTO account_limits (scope_id, host, harness, account_ref, window_minutes,
             used_percent, resets_at, plan, source, session_id, observed_at, received_at,
             account_name)
         SELECT scope_id, host, harness, ?4, window_minutes, used_percent, resets_at, plan, source,
                session_id, observed_at, received_at, account_name
           FROM account_limits
          WHERE scope_id = ?1 AND host = ?2 AND harness = ?3 AND account_ref = 'default'
            AND NOT (instr(?5, ',' || window_minutes || ',') > 0 AND observed_at <= ?6)
         ON CONFLICT (scope_id, host, harness, account_ref, window_minutes) DO UPDATE SET
             used_percent = excluded.used_percent, resets_at = excluded.resets_at,
             plan = excluded.plan, source = excluded.source,
             session_id = excluded.session_id, observed_at = excluded.observed_at,
             received_at = excluded.received_at, account_name = excluded.account_name
         WHERE excluded.observed_at > account_limits.observed_at",
    )
    .bind(in_scope)
    .bind(&r.key.host)
    .bind(&r.key.harness)
    .bind(&r.key.account_ref)
    .bind(&windows)
    .bind(ts::enc(r.observed_at))
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "DELETE FROM account_limits
          WHERE scope_id = ?1 AND host = ?2 AND harness = ?3 AND account_ref = 'default'",
    )
    .bind(in_scope)
    .bind(&r.key.host)
    .bind(&r.key.harness)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE session_limit_accounts SET account_ref = ?2
          WHERE scope_id = ?1 AND host = ?3 AND harness = ?4 AND account_ref = 'default'",
    )
    .bind(in_scope)
    .bind(&r.key.account_ref)
    .bind(&r.key.host)
    .bind(&r.key.harness)
    .execute(&mut *tx)
    .await?;
    Ok(r.key.account_ref.clone())
}
