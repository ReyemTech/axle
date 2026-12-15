//! Web UI sessions and the shared request limits' token buckets (`store::ui_sessions`).

use sqlx::Row;
use time::OffsetDateTime;

use super::PostgresStore;
use crate::store::{RateTake, RateTaken, StoreResult, UiSessionRow};

impl PostgresStore {
    pub(super) async fn create_ui_session(&self, s: &UiSessionRow) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        sqlx::query(
            "DELETE FROM ui_sessions
              WHERE scope_id = axl_current_scope() AND expires_at <= $1",
        )
        .bind(s.created_at)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO ui_sessions
                    (id, identity, realm, csrf, created_at, last_seen, expires_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(&s.id)
        .bind(&s.identity)
        .bind(&s.realm)
        .bind(&s.csrf)
        .bind(s.created_at)
        .bind(s.last_seen)
        .bind(s.expires_at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn ui_session(
        &self,
        id: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Option<UiSessionRow>> {
        let row = sqlx::query(
            "SELECT id, identity, realm, csrf, created_at, last_seen, expires_at FROM ui_sessions
              WHERE scope_id = axl_current_scope() AND id = $1 AND expires_at > $2",
        )
        .bind(id)
        .bind(now)
        .fetch_optional(&mut *self.db.read().await?)
        .await?;
        row.map(|r| {
            Ok(UiSessionRow {
                id: r.try_get("id")?,
                identity: r.try_get("identity")?,
                realm: r.try_get("realm")?,
                csrf: r.try_get("csrf")?,
                created_at: r.try_get("created_at")?,
                last_seen: r.try_get("last_seen")?,
                expires_at: r.try_get("expires_at")?,
            })
        })
        .transpose()
    }

    pub(super) async fn touch_ui_session(
        &self,
        id: &str,
        now: OffsetDateTime,
        stale_before: OffsetDateTime,
    ) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let touched = sqlx::query(
            "UPDATE ui_sessions SET last_seen = $2
              WHERE scope_id = axl_current_scope() AND id = $1 AND last_seen < $3",
        )
        .bind(id)
        .bind(now)
        .bind(stale_before)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            > 0;
        tx.commit().await?;
        Ok(touched)
    }

    pub(super) async fn ui_session_realms(
        &self,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<(String, String)>> {
        let rows = sqlx::query(
            "SELECT id, realm FROM ui_sessions
              WHERE scope_id = axl_current_scope() AND expires_at > $1",
        )
        .bind(now)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|r| Ok((r.try_get("id")?, r.try_get("realm")?)))
            .collect()
    }

    pub(super) async fn delete_ui_session(&self, id: &str) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let deleted =
            sqlx::query("DELETE FROM ui_sessions WHERE scope_id = axl_current_scope() AND id = $1")
                .bind(id)
                .execute(&mut *tx)
                .await?
                .rows_affected()
                > 0;
        tx.commit().await?;
        Ok(deleted)
    }

    pub(super) async fn prune_ui_sessions(&self, now: OffsetDateTime) -> StoreResult<u64> {
        let mut tx = self.db.write().await?;
        let n = sqlx::query(
            "DELETE FROM ui_sessions
              WHERE scope_id = axl_current_scope() AND expires_at <= $1",
        )
        .bind(now)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(n)
    }

    pub(super) async fn take_rate_token(&self, take: &RateTake<'_>) -> StoreResult<RateTaken> {
        let now_ms = take.now_ms();
        let mut tx = self.db.write().await?;
        // The guard is the statement: a conflicting insert locks the row and computes the
        // refilled level from the stored values, so concurrent requests each see the one
        // before. `SET` reads the old row in every expression. A level within 1e-9 of a whole
        // token counts as one (refill sums are floating point). A fresh bucket is full, so
        // its first request is granted.
        let row = sqlx::query(
            "INSERT INTO rate_buckets (limiter, key, tokens, at_ms, granted)
             VALUES ($1, $2, $3 - 1.0, $4, true)
             ON CONFLICT (scope_id, limiter, key) DO UPDATE SET
                 tokens = CASE
                     WHEN LEAST($3, rate_buckets.tokens
                          + GREATEST(0, $4 - rate_buckets.at_ms)::double precision
                            / 1000.0 * $5) >= 0.999999999
                     THEN LEAST($3, rate_buckets.tokens
                          + GREATEST(0, $4 - rate_buckets.at_ms)::double precision
                            / 1000.0 * $5) - 1.0
                     ELSE LEAST($3, rate_buckets.tokens
                          + GREATEST(0, $4 - rate_buckets.at_ms)::double precision
                            / 1000.0 * $5)
                 END,
                 granted = LEAST($3, rate_buckets.tokens
                           + GREATEST(0, $4 - rate_buckets.at_ms)::double precision
                             / 1000.0 * $5) >= 0.999999999,
                 at_ms = GREATEST(rate_buckets.at_ms, $4)
             RETURNING tokens, granted",
        )
        .bind(take.limiter)
        .bind(take.key)
        .bind(take.burst)
        .bind(now_ms)
        .bind(take.per_sec)
        .fetch_one(&mut *tx)
        .await?;
        let taken = RateTaken {
            tokens: row.try_get("tokens")?,
            granted: row.try_get("granted")?,
        };
        tx.commit().await?;
        if taken.granted && taken.tokens >= take.burst - 1.000000001 {
            // A full bucket: the limiter's buckets idle for a whole refill are full too, and
            // a fresh one behaves the same, so they go. In a transaction of its own, after
            // the take's row lock is released (two takes pruning each other's rows would
            // otherwise deadlock), and best effort: a failed prune is retried by the next.
            if let Err(e) = self.prune_rate_buckets(take, now_ms).await {
                eprintln!("axl: idle rate buckets not pruned: {e}");
            }
        }
        Ok(taken)
    }

    async fn prune_rate_buckets(&self, take: &RateTake<'_>, now_ms: i64) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        sqlx::query(
            "DELETE FROM rate_buckets
              WHERE scope_id = axl_current_scope() AND limiter = $1 AND at_ms <= $2
                AND key <> $3",
        )
        .bind(take.limiter)
        .bind(now_ms - take.refill_ms())
        .bind(take.key)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }
}
