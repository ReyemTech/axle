//! Forge accounts and credentials (see `store::forge`).

use sqlx::Row;
use sqlx::sqlite::SqliteRow;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::store::{
    AccountStatus, CredentialPurpose, ForgeAccount, ForgeAccountWrite, ForgeCredentialInfo,
    ForgeCredentialKind, ForgeCredentialStatus, NewForgeCredential, SealedForgeCredential,
    StoreError, StoreResult,
};

use super::SqliteStore;
use super::common::{opt_ts, parse_text, ts, uuid_of};

macro_rules! credential_cols {
    () => {
        "id, forge, host, kind, purpose, key_id, last4, account_login, permissions, \
         expires_at, last_used_at, status, status_reason, created_by, created_at, updated_at"
    };
}

fn json_opt(r: &SqliteRow, col: &str) -> StoreResult<Option<serde_json::Value>> {
    let text: Option<&str> = r.try_get(col)?;
    text.map(|t| serde_json::from_str(t).map_err(|e| StoreError::Corrupt(format!("{col}: {e}"))))
        .transpose()
}

fn credential_from(r: &SqliteRow) -> StoreResult<ForgeCredentialInfo> {
    Ok(ForgeCredentialInfo {
        id: uuid_of(r.try_get("id")?)?,
        forge: r.try_get("forge")?,
        host: r.try_get("host")?,
        kind: parse_text(r.try_get("kind")?)?,
        purpose: parse_text(r.try_get("purpose")?)?,
        key_id: r.try_get("key_id")?,
        last4: r.try_get("last4")?,
        account_login: r.try_get("account_login")?,
        permissions: json_opt(r, "permissions")?,
        expires_at: opt_ts(r, "expires_at")?,
        last_used_at: opt_ts(r, "last_used_at")?,
        status: parse_text(r.try_get("status")?)?,
        status_reason: r.try_get("status_reason")?,
        created_by: r.try_get("created_by")?,
        created_at: ts::dec(r.try_get("created_at")?)?,
        updated_at: ts::dec(r.try_get("updated_at")?)?,
    })
}

impl SqliteStore {
    pub(super) async fn put_forge_credential(
        &self,
        c: &NewForgeCredential<'_>,
    ) -> StoreResult<ForgeCredentialInfo> {
        let in_scope = self.db.scope();
        // The write lock is held for the whole transaction: revoke and insert see one state.
        let mut tx = self.db.write().await?;
        sqlx::query(
            "UPDATE forge_credentials
                SET status = 'revoked', sealed = '', updated_at = ?6
              WHERE scope_id = ?1 AND forge = ?2 AND host = ?3 AND kind = ?4 AND purpose = ?5
                AND status <> 'revoked'",
        )
        .bind(in_scope)
        .bind(c.forge)
        .bind(c.host)
        .bind(c.kind.as_str())
        .bind(c.purpose.as_str())
        .bind(ts::enc(c.now))
        .execute(&mut *tx)
        .await?;
        let row = sqlx::query(concat!(
            "INSERT INTO forge_credentials
                 (scope_id, id, forge, host, kind, purpose, sealed, key_id, last4,
                  account_login, permissions, expires_at, status, created_by, created_at,
                  updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 'active', ?13, ?14, ?14)
             RETURNING ",
            credential_cols!()
        ))
        .bind(in_scope)
        .bind(Uuid::now_v7().to_string())
        .bind(c.forge)
        .bind(c.host)
        .bind(c.kind.as_str())
        .bind(c.purpose.as_str())
        .bind(c.sealed)
        .bind(c.key_id)
        .bind(c.last4)
        .bind(c.account_login)
        .bind(c.permissions.map(|p| p.to_string()))
        .bind(c.expires_at.map(ts::enc))
        .bind(c.created_by)
        .bind(ts::enc(c.now))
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
        let in_scope = self.db.scope();
        let row = sqlx::query(concat!(
            "SELECT ",
            credential_cols!(),
            ", sealed FROM forge_credentials
              WHERE scope_id = ?1 AND forge = ?2 AND host = ?3 AND kind = ?4 AND purpose = ?5
                AND status <> 'revoked'"
        ))
        .bind(in_scope)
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
        let in_scope = self.db.scope();
        let rows = sqlx::query(concat!(
            "SELECT ",
            credential_cols!(),
            " FROM forge_credentials
              WHERE scope_id = ?1 AND status <> 'revoked'
              ORDER BY forge, host, kind, purpose"
        ))
        .bind(in_scope)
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
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        // One guarded statement: a revoked row never changes again, and revoking wipes the
        // sealed value in the same write.
        let n = sqlx::query(
            "UPDATE forge_credentials
                SET status = ?3, status_reason = ?4, updated_at = ?5,
                    sealed = CASE WHEN ?3 = 'revoked' THEN '' ELSE sealed END
              WHERE scope_id = ?1 AND id = ?2 AND status <> 'revoked'",
        )
        .bind(in_scope)
        .bind(id.to_string())
        .bind(status.as_str())
        .bind(reason)
        .bind(ts::enc(now))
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
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        sqlx::query(
            "UPDATE forge_credentials SET last_used_at = ?3
              WHERE scope_id = ?1 AND id = ?2 AND status <> 'revoked'",
        )
        .bind(in_scope)
        .bind(id.to_string())
        .bind(ts::enc(now))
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

fn json_col<T: serde::de::DeserializeOwned>(r: &SqliteRow, col: &str) -> StoreResult<T> {
    let text: &str = r.try_get(col)?;
    serde_json::from_str(text).map_err(|e| StoreError::Corrupt(format!("{col}: {e}")))
}

fn account_from(r: &SqliteRow) -> StoreResult<ForgeAccount> {
    Ok(ForgeAccount {
        id: uuid_of(r.try_get("id")?)?,
        forge: r.try_get("forge")?,
        host: r.try_get("host")?,
        external_id: r.try_get("external_id")?,
        account_login: r.try_get("account_login")?,
        account_kind: r.try_get("account_kind")?,
        app_id: r.try_get("app_id")?,
        selection: parse_text(r.try_get("repo_selection")?)?,
        repositories: json_col(r, "repositories")?,
        permissions: json_col(r, "permissions")?,
        events: json_col(r, "events")?,
        status: parse_text(r.try_get("status")?)?,
        binding: parse_text(r.try_get("binding")?)?,
        bound_at: ts::dec(r.try_get("bound_at")?)?,
        refreshed_at: ts::dec(r.try_get("refreshed_at")?)?,
        created_at: ts::dec(r.try_get("created_at")?)?,
        updated_at: ts::dec(r.try_get("updated_at")?)?,
    })
}

fn to_json<T: serde::Serialize + ?Sized>(v: &T) -> StoreResult<String> {
    serde_json::to_string(v).map_err(|e| StoreError::Corrupt(format!("json: {e}")))
}

impl SqliteStore {
    pub(super) async fn upsert_forge_account(
        &self,
        a: &ForgeAccountWrite<'_>,
    ) -> StoreResult<ForgeAccount> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        // One upsert: a refresh rewrites what the forge says and keeps how and when the
        // account was bound.
        let row = sqlx::query(concat!(
            "INSERT INTO forge_accounts
                 (scope_id, id, forge, host, external_id, account_login, account_kind, app_id,
                  repo_selection, repositories, permissions, events, status, binding, bound_at,
                  refreshed_at, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?15, ?15,
                     ?15)
             ON CONFLICT (scope_id, forge, host, external_id) DO UPDATE SET
                 account_login = excluded.account_login, account_kind = excluded.account_kind,
                 app_id = excluded.app_id, repo_selection = excluded.repo_selection,
                 repositories = excluded.repositories, permissions = excluded.permissions,
                 events = excluded.events, status = excluded.status,
                 refreshed_at = excluded.refreshed_at, updated_at = excluded.updated_at
             RETURNING ",
            account_cols!()
        ))
        .bind(in_scope)
        .bind(Uuid::now_v7().to_string())
        .bind(a.forge)
        .bind(a.host)
        .bind(a.external_id)
        .bind(a.account_login)
        .bind(a.account_kind)
        .bind(a.app_id)
        .bind(a.selection.as_str())
        .bind(to_json(a.repositories)?)
        .bind(a.permissions.to_string())
        .bind(to_json(a.events)?)
        .bind(a.status.as_str())
        .bind(a.binding.as_str())
        .bind(ts::enc(a.now))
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
        let in_scope = self.db.scope();
        let rows = sqlx::query(concat!(
            "SELECT ",
            account_cols!(),
            " FROM forge_accounts
              WHERE scope_id = ?1 AND forge = ?2 AND host = ?3
              ORDER BY external_id"
        ))
        .bind(in_scope)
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
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let n = sqlx::query(
            "UPDATE forge_accounts SET status = ?5, updated_at = ?6
              WHERE scope_id = ?1 AND forge = ?2 AND host = ?3 AND external_id = ?4",
        )
        .bind(in_scope)
        .bind(forge)
        .bind(host)
        .bind(external_id)
        .bind(status.as_str())
        .bind(ts::enc(now))
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(n == 1)
    }
}
