//! Owner grant requests and grants (`store::admin_grants`).

use sqlx::Row;
use sqlx::sqlite::SqliteRow;
use time::OffsetDateTime;
use uuid::Uuid;

use super::SqliteStore;
use super::common::{ts, uuid_of};
use crate::store::{AdminGrantPolled, AdminGrantRow, StoreResult};

fn row_from(r: &SqliteRow) -> StoreResult<AdminGrantRow> {
    Ok(AdminGrantRow {
        id: uuid_of(r.try_get("id")?)?,
        purpose: r.try_get("purpose")?,
        host: r.try_get("host")?,
        ip: r.try_get("ip")?,
        created_at: ts::dec(r.try_get("created_at")?)?,
        expires_at: ts::dec(r.try_get("expires_at")?)?,
    })
}

impl SqliteStore {
    pub(super) async fn create_admin_grant(
        &self,
        row: &AdminGrantRow,
        device_hash: &str,
        user_code_hash: &str,
    ) -> StoreResult<()> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        sqlx::query(
            "DELETE FROM admin_grants
              WHERE scope_id = ?1 AND expires_at <= ?2
                AND (grant_expires_at IS NULL OR grant_expires_at <= ?2)",
        )
        .bind(in_scope)
        .bind(ts::enc(row.created_at))
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO admin_grants (scope_id, id, purpose, device_hash, user_code_hash, host,
                                       ip, state, created_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'pending', ?8, ?9)",
        )
        .bind(in_scope)
        .bind(row.id.to_string())
        .bind(&row.purpose)
        .bind(device_hash)
        .bind(user_code_hash)
        .bind(&row.host)
        .bind(&row.ip)
        .bind(ts::enc(row.created_at))
        .bind(ts::enc(row.expires_at))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn pending_admin_grant(
        &self,
        user_code_hash: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Option<AdminGrantRow>> {
        sqlx::query(
            "SELECT id, purpose, host, ip, created_at, expires_at FROM admin_grants
              WHERE scope_id = ?1 AND user_code_hash = ?2 AND state = 'pending'
                AND expires_at > ?3",
        )
        .bind(self.db.scope())
        .bind(user_code_hash)
        .bind(ts::enc(now))
        .fetch_optional(&mut *self.db.read().await?)
        .await?
        .as_ref()
        .map(row_from)
        .transpose()
    }

    pub(super) async fn decide_admin_grant(
        &self,
        id: Uuid,
        approve: bool,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let done = sqlx::query(
            "UPDATE admin_grants SET state = ?3
              WHERE scope_id = ?1 AND id = ?2 AND state = 'pending' AND expires_at > ?4",
        )
        .bind(in_scope)
        .bind(id.to_string())
        .bind(if approve { "approved" } else { "denied" })
        .bind(ts::enc(now))
        .execute(&mut *tx)
        .await?
        .rows_affected()
            > 0;
        tx.commit().await?;
        Ok(done)
    }

    pub(super) async fn poll_admin_grant(
        &self,
        device_hash: &str,
        grant_hash: &str,
        grant_expires_at: OffsetDateTime,
        now: OffsetDateTime,
    ) -> StoreResult<AdminGrantPolled> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let issued: Option<String> = sqlx::query_scalar(
            "UPDATE admin_grants SET state = 'issued', grant_hash = ?3, grant_expires_at = ?4
              WHERE scope_id = ?1 AND device_hash = ?2 AND state = 'approved'
                AND expires_at > ?5
             RETURNING purpose",
        )
        .bind(in_scope)
        .bind(device_hash)
        .bind(grant_hash)
        .bind(ts::enc(grant_expires_at))
        .bind(ts::enc(now))
        .fetch_optional(&mut *tx)
        .await?;
        let polled = match issued {
            Some(purpose) => AdminGrantPolled::Issued(purpose),
            None => {
                let found: Option<(String, String)> = sqlx::query_as(
                    "SELECT state, expires_at FROM admin_grants
                      WHERE scope_id = ?1 AND device_hash = ?2",
                )
                .bind(in_scope)
                .bind(device_hash)
                .fetch_optional(&mut *tx)
                .await?;
                match found {
                    Some((state, at)) if state == "pending" && ts::dec(&at)? > now => {
                        AdminGrantPolled::Pending
                    }
                    Some((state, _)) if state == "denied" => AdminGrantPolled::Denied,
                    _ => AdminGrantPolled::Expired,
                }
            }
        };
        tx.commit().await?;
        Ok(polled)
    }

    pub(super) async fn admin_grant_purpose(
        &self,
        grant_hash: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Option<String>> {
        Ok(sqlx::query_scalar(
            "SELECT purpose FROM admin_grants
              WHERE scope_id = ?1 AND grant_hash = ?2 AND grant_expires_at > ?3",
        )
        .bind(self.db.scope())
        .bind(grant_hash)
        .bind(ts::enc(now))
        .fetch_optional(&mut *self.db.read().await?)
        .await?)
    }
}
