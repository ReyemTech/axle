//! Forge accounts and credentials (see `store::forge`).

use sqlx::Row;
use sqlx::postgres::PgRow;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::store::{
    AccountStatus, CredentialPurpose, ForgeAccount, ForgeAccountWrite, ForgeCredentialInfo,
    ForgeCredentialKind, ForgeCredentialStatus, NewForgeCredential, SealedForgeCredential,
    StoreError, StoreResult,
};

use super::PostgresStore;
use super::common::{begin, parse_text, scope_lock};

/// Serializes credential writes per scope, so two concurrent stores into one slot cannot both
/// find it empty and collide on the current-row index.
const FORGE_CRED_LOCK: i32 = 0x6178_6c66; // "axlf"

macro_rules! credential_cols {
    () => {
        "id, forge, host, kind, purpose, key_id, last4, account_login, permissions, \
         expires_at, last_used_at, status, status_reason, created_by, created_at, updated_at"
    };
}

fn credential_from(r: &PgRow) -> StoreResult<ForgeCredentialInfo> {
    Ok(ForgeCredentialInfo {
        id: r.try_get("id")?,
        forge: r.try_get("forge")?,
        host: r.try_get("host")?,
        kind: parse_text(r.try_get("kind")?)?,
        purpose: parse_text(r.try_get("purpose")?)?,
        key_id: r.try_get("key_id")?,
        last4: r.try_get("last4")?,
        account_login: r.try_get("account_login")?,
        permissions: r.try_get("permissions")?,
        expires_at: r.try_get("expires_at")?,
        last_used_at: r.try_get("last_used_at")?,
        status: parse_text(r.try_get("status")?)?,
        status_reason: r.try_get("status_reason")?,
        created_by: r.try_get("created_by")?,
        created_at: r.try_get("created_at")?,
        updated_at: r.try_get("updated_at")?,
    })
}

impl PostgresStore {
    pub(super) async fn put_forge_credential(
        &self,
        c: &NewForgeCredential<'_>,
    ) -> StoreResult<ForgeCredentialInfo> {
        let mut tx = begin(&self.db).await?;
        scope_lock(&mut tx, FORGE_CRED_LOCK).await?;
        sqlx::query(
            "UPDATE forge_credentials
                SET status = 'revoked', sealed = '', updated_at = $5
              WHERE forge = $1 AND host = $2 AND kind = $3 AND purpose = $4
                AND status <> 'revoked'",
        )
        .bind(c.forge)
        .bind(c.host)
        .bind(c.kind.as_str())
        .bind(c.purpose.as_str())
        .bind(c.now)
        .execute(&mut *tx)
        .await?;
        let row = sqlx::query(concat!(
            "INSERT INTO forge_credentials
                 (id, forge, host, kind, purpose, sealed, key_id, last4, account_login,
                  permissions, expires_at, status, created_by, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, 'active', $12, $13, $13)
             RETURNING ",
            credential_cols!()
        ))
        .bind(Uuid::now_v7())
        .bind(c.forge)
        .bind(c.host)
        .bind(c.kind.as_str())
        .bind(c.purpose.as_str())
        .bind(c.sealed)
        .bind(c.key_id)
        .bind(c.last4)
        .bind(c.account_login)
        .bind(c.permissions)
        .bind(c.expires_at)
        .bind(c.created_by)
        .bind(c.now)
        .fetch_one(&mut *tx)
        .await?;
        let info = credential_from(&row)?;
        tx.commit().await?;
        Ok(info)
    }

    pub(super) async fn forge_credential_sealed(
        &self,
        forge: &str,
        host: &str,
        kind: ForgeCredentialKind,
        purpose: CredentialPurpose,
    ) -> StoreResult<Option<SealedForgeCredential>> {
        let row = sqlx::query(concat!(
            "SELECT ",
            credential_cols!(),
            ", sealed FROM forge_credentials
              WHERE forge = $1 AND host = $2 AND kind = $3 AND purpose = $4
                AND status <> 'revoked'"
        ))
        .bind(forge)
        .bind(host)
        .bind(kind.as_str())
        .bind(purpose.as_str())
        .fetch_optional(&mut *self.db.read().await?)
        .await?;
        row.map(|r| {
            Ok(SealedForgeCredential {
                info: credential_from(&r)?,
                sealed: r.try_get("sealed")?,
            })
        })
        .transpose()
    }

    pub(super) async fn list_forge_credentials(&self) -> StoreResult<Vec<ForgeCredentialInfo>> {
        let rows = sqlx::query(concat!(
            "SELECT ",
            credential_cols!(),
            " FROM forge_credentials
              WHERE status <> 'revoked'
              ORDER BY forge, host, kind, purpose"
        ))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter().map(credential_from).collect()
    }

    pub(super) async fn set_forge_credential_status(
        &self,
        id: Uuid,
        status: ForgeCredentialStatus,
        reason: Option<&str>,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        let mut tx = begin(&self.db).await?;
        // One guarded statement: a revoked row never changes again, and revoking wipes the
        // sealed value in the same write.
        let n = sqlx::query(
            "UPDATE forge_credentials
                SET status = $2, status_reason = $3, updated_at = $4,
                    sealed = CASE WHEN $2 = 'revoked' THEN '' ELSE sealed END
              WHERE id = $1 AND status <> 'revoked'",
        )
        .bind(id)
        .bind(status.as_str())
        .bind(reason)
        .bind(now)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(n == 1)
    }

    pub(super) async fn touch_forge_credential(
        &self,
        id: Uuid,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        let mut tx = begin(&self.db).await?;
        sqlx::query(
            "UPDATE forge_credentials SET last_used_at = $2
              WHERE id = $1 AND status <> 'revoked'",
        )
        .bind(id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }
}

macro_rules! account_cols {
    () => {
        "id, forge, host, external_id, account_login, account_kind, app_id, repo_selection, \
         repositories, permissions, events, status, binding, bound_at, refreshed_at, \
         created_at, updated_at"
    };
}

fn json_col<T: serde::de::DeserializeOwned>(r: &PgRow, col: &str) -> StoreResult<T> {
    let value: serde_json::Value = r.try_get(col)?;
    serde_json::from_value(value).map_err(|e| StoreError::Corrupt(format!("{col}: {e}")))
}

fn account_from(r: &PgRow) -> StoreResult<ForgeAccount> {
    Ok(ForgeAccount {
        id: r.try_get("id")?,
        forge: r.try_get("forge")?,
        host: r.try_get("host")?,
        external_id: r.try_get("external_id")?,
        account_login: r.try_get("account_login")?,
        account_kind: r.try_get("account_kind")?,
        app_id: r.try_get("app_id")?,
        selection: parse_text(r.try_get("repo_selection")?)?,
        repositories: json_col(r, "repositories")?,
        permissions: r.try_get("permissions")?,
        events: json_col(r, "events")?,
        status: parse_text(r.try_get("status")?)?,
        binding: parse_text(r.try_get("binding")?)?,
        bound_at: r.try_get("bound_at")?,
        refreshed_at: r.try_get("refreshed_at")?,
        created_at: r.try_get("created_at")?,
        updated_at: r.try_get("updated_at")?,
    })
}

impl PostgresStore {
    pub(super) async fn upsert_forge_account(
        &self,
        a: &ForgeAccountWrite<'_>,
    ) -> StoreResult<ForgeAccount> {
        let mut tx = begin(&self.db).await?;
        // One upsert: a refresh rewrites what the forge says and keeps how and when the
        // account was bound.
        let row = sqlx::query(concat!(
            "INSERT INTO forge_accounts
                 (id, forge, host, external_id, account_login, account_kind, app_id,
                  repo_selection, repositories, permissions, events, status, binding, bound_at,
                  refreshed_at, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $14, $14, $14)
             ON CONFLICT (scope_id, forge, host, external_id) DO UPDATE SET
                 account_login = excluded.account_login, account_kind = excluded.account_kind,
                 app_id = excluded.app_id, repo_selection = excluded.repo_selection,
                 repositories = excluded.repositories, permissions = excluded.permissions,
                 events = excluded.events, status = excluded.status,
                 refreshed_at = excluded.refreshed_at, updated_at = excluded.updated_at
             RETURNING ",
            account_cols!()
        ))
        .bind(Uuid::now_v7())
        .bind(a.forge)
        .bind(a.host)
        .bind(a.external_id)
        .bind(a.account_login)
        .bind(a.account_kind)
        .bind(a.app_id)
        .bind(a.selection.as_str())
        .bind(serde_json::json!(a.repositories))
        .bind(a.permissions)
        .bind(serde_json::json!(a.events))
        .bind(a.status.as_str())
        .bind(a.binding.as_str())
        .bind(a.now)
        .fetch_one(&mut *tx)
        .await?;
        let account = account_from(&row)?;
        tx.commit().await?;
        Ok(account)
    }

    pub(super) async fn list_forge_accounts(
        &self,
        forge: &str,
        host: &str,
    ) -> StoreResult<Vec<ForgeAccount>> {
        let rows = sqlx::query(concat!(
            "SELECT ",
            account_cols!(),
            " FROM forge_accounts
              WHERE forge = $1 AND host = $2
              ORDER BY external_id"
        ))
        .bind(forge)
        .bind(host)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter().map(account_from).collect()
    }

    pub(super) async fn set_forge_account_status(
        &self,
        forge: &str,
        host: &str,
        external_id: &str,
        status: AccountStatus,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        let mut tx = begin(&self.db).await?;
        let n = sqlx::query(
            "UPDATE forge_accounts SET status = $4, updated_at = $5
              WHERE forge = $1 AND host = $2 AND external_id = $3",
        )
        .bind(forge)
        .bind(host)
        .bind(external_id)
        .bind(status.as_str())
        .bind(now)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(n == 1)
    }
}
