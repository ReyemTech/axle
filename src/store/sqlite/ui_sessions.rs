//! Web UI sessions and the shared request limits' token buckets (`store::ui_sessions`).

use sqlx::Row;
use time::OffsetDateTime;

use super::SqliteStore;
use super::common::ts;
use crate::store::{RateTake, RateTaken, StoreResult, UiSessionRow};

impl SqliteStore {
    pub(super) async fn create_ui_session(&self, s: &UiSessionRow) -> StoreResult<()> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        sqlx::query("DELETE FROM ui_sessions WHERE scope_id = ?1 AND expires_at <= ?2")
            .bind(in_scope)
            .bind(ts::enc(s.created_at))
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO ui_sessions
                    (scope_id, id, identity, realm, csrf, created_at, last_seen, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )
        .bind(in_scope)
        .bind(&s.id)
        .bind(&s.identity)
        .bind(&s.realm)
        .bind(&s.csrf)
        .bind(ts::enc(s.created_at))
        .bind(ts::enc(s.last_seen))
        .bind(ts::enc(s.expires_at))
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
              WHERE scope_id = ?1 AND id = ?2 AND expires_at > ?3",
        )
        .bind(self.db.scope())
        .bind(id)
        .bind(ts::enc(now))
        .fetch_optional(&mut *self.db.read().await?)
        .await?;
        row.map(|r| {
            Ok(UiSessionRow {
                id: r.try_get("id")?,
                identity: r.try_get("identity")?,
                realm: r.try_get("realm")?,
                csrf: r.try_get("csrf")?,
                created_at: ts::dec(r.try_get("created_at")?)?,
                last_seen: ts::dec(r.try_get("last_seen")?)?,
                expires_at: ts::dec(r.try_get("expires_at")?)?,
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
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let touched = sqlx::query(
            "UPDATE ui_sessions SET last_seen = ?3
              WHERE scope_id = ?1 AND id = ?2 AND last_seen < ?4",
        )
        .bind(in_scope)
        .bind(id)
        .bind(ts::enc(now))
        .bind(ts::enc(stale_before))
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
            "SELECT id, realm FROM ui_sessions WHERE scope_id = ?1 AND expires_at > ?2",
        )
        .bind(self.db.scope())
        .bind(ts::enc(now))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|r| Ok((r.try_get("id")?, r.try_get("realm")?)))
            .collect()
    }

    pub(super) async fn delete_ui_session(&self, id: &str) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let deleted = sqlx::query("DELETE FROM ui_sessions WHERE scope_id = ?1 AND id = ?2")
            .bind(in_scope)
            .bind(id)
            .execute(&mut *tx)
            .await?
            .rows_affected()
            > 0;
        tx.commit().await?;
        Ok(deleted)
    }

    pub(super) async fn prune_ui_sessions(&self, now: OffsetDateTime) -> StoreResult<u64> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let n = sqlx::query("DELETE FROM ui_sessions WHERE scope_id = ?1 AND expires_at <= ?2")
            .bind(in_scope)
            .bind(ts::enc(now))
            .execute(&mut *tx)
            .await?
            .rows_affected();
        tx.commit().await?;
        Ok(n)
    }

    pub(super) async fn take_rate_token(&self, take: &RateTake<'_>) -> StoreResult<RateTaken> {
        let in_scope = self.db.scope();
        let now_ms = take.now_ms();
        let mut tx = self.db.write().await?;
        // The guard is the statement: the refilled level is computed from the stored row, so
        // writes are serialised and each request sees the one before it. `SET` reads the old
        // row in every expression. A level within 1e-9 of a whole token counts as one
        // (refill sums are floating point). A fresh bucket is full, so its first request is granted.
        let row = sqlx::query(
            "INSERT INTO rate_buckets (scope_id, limiter, key, tokens, at_ms, granted)
             VALUES (?1, ?2, ?3, ?4 - 1.0, ?5, 1)
             ON CONFLICT (scope_id, limiter, key) DO UPDATE SET
                 tokens = CASE
                     WHEN MIN(?4, rate_buckets.tokens
                              + MAX(0, ?5 - rate_buckets.at_ms) / 1000.0 * ?6) >= 0.999999999
                     THEN MIN(?4, rate_buckets.tokens
                              + MAX(0, ?5 - rate_buckets.at_ms) / 1000.0 * ?6) - 1.0
                     ELSE MIN(?4, rate_buckets.tokens
                              + MAX(0, ?5 - rate_buckets.at_ms) / 1000.0 * ?6)
                 END,
                 granted = CASE
                     WHEN MIN(?4, rate_buckets.tokens
                              + MAX(0, ?5 - rate_buckets.at_ms) / 1000.0 * ?6) >= 0.999999999
                     THEN 1 ELSE 0
                 END,
                 at_ms = MAX(rate_buckets.at_ms, ?5)
             RETURNING tokens, granted",
        )
        .bind(in_scope)
        .bind(take.limiter)
        .bind(take.key)
        .bind(take.burst)
        .bind(now_ms)
        .bind(take.per_sec)
        .fetch_one(&mut *tx)
        .await?;
        let taken = RateTaken {
            tokens: row.try_get("tokens")?,
            granted: row.try_get::<i64, _>("granted")? != 0,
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
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        sqlx::query(
            "DELETE FROM rate_buckets
              WHERE scope_id = ?1 AND limiter = ?2 AND at_ms <= ?3 AND key <> ?4",
        )
        .bind(in_scope)
        .bind(take.limiter)
        .bind(now_ms - take.refill_ms())
        .bind(take.key)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }
}
