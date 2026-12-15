//! Owner grant requests and grants (`store::admin_grants`).

use sqlx::Row;
use sqlx::postgres::PgRow;
use time::OffsetDateTime;
use uuid::Uuid;

use super::PostgresStore;
use crate::store::{AdminGrantPolled, AdminGrantRow, StoreResult};

fn row_from(r: &PgRow) -> StoreResult<AdminGrantRow> {
    Ok(AdminGrantRow {
        id: r.try_get("id")?,
        purpose: r.try_get("purpose")?,
        host: r.try_get("host")?,
        ip: r.try_get("ip")?,
        created_at: r.try_get("created_at")?,
        expires_at: r.try_get("expires_at")?,
    })
}

impl PostgresStore {
    pub(super) async fn create_admin_grant(
        &self,
        row: &AdminGrantRow,
        device_hash: &str,
        user_code_hash: &str,
    ) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        sqlx::query(
            "DELETE FROM admin_grants
              WHERE scope_id = axl_current_scope() AND expires_at <= $1
                AND (grant_expires_at IS NULL OR grant_expires_at <= $1)",
        )
        .bind(row.created_at)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO admin_grants (id, purpose, device_hash, user_code_hash, host, ip, state,
                                       created_at, expires_at)
             VALUES ($1, $2, $3, $4, $5, $6, 'pending', $7, $8)",
        )
        .bind(row.id)
        .bind(&row.purpose)
        .bind(device_hash)
        .bind(user_code_hash)
        .bind(&row.host)
        .bind(&row.ip)
        .bind(row.created_at)
        .bind(row.expires_at)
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
              WHERE scope_id = axl_current_scope() AND user_code_hash = $1
                AND state = 'pending' AND expires_at > $2",
        )
        .bind(user_code_hash)
        .bind(now)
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
        let mut tx = self.db.write().await?;
        let done = sqlx::query(
            "UPDATE admin_grants SET state = $2
              WHERE scope_id = axl_current_scope() AND id = $1 AND state = 'pending'
                AND expires_at > $3",
        )
        .bind(id)
        .bind(if approve { "approved" } else { "denied" })
        .bind(now)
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
        let mut tx = self.db.write().await?;
        let issued: Option<String> = sqlx::query_scalar(
            "UPDATE admin_grants SET state = 'issued', grant_hash = $2, grant_expires_at = $3
              WHERE scope_id = axl_current_scope() AND device_hash = $1 AND state = 'approved'
                AND expires_at > $4
             RETURNING purpose",
        )
        .bind(device_hash)
        .bind(grant_hash)
        .bind(grant_expires_at)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
        let polled = match issued {
            Some(purpose) => AdminGrantPolled::Issued(purpose),
            None => {
                let found: Option<(String, OffsetDateTime)> = sqlx::query_as(
                    "SELECT state, expires_at FROM admin_grants
                      WHERE scope_id = axl_current_scope() AND device_hash = $1",
                )
                .bind(device_hash)
                .fetch_optional(&mut *tx)
                .await?;
                match found {
                    Some((state, at)) if state == "pending" && at > now => {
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
              WHERE scope_id = axl_current_scope() AND grant_hash = $1 AND grant_expires_at > $2",
        )
        .bind(grant_hash)
        .bind(now)
        .fetch_optional(&mut *self.db.read().await?)
        .await?)
    }
}
