//! Settings: the owner's defaults and per-project overrides.

use sqlx::{PgConnection, Row};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::settings::{SettingEvent, SettingScope, StoredSetting};
use crate::store::{StoreError, StoreResult};

use super::PostgresStore;
use super::common::begin;

/// The `scope` column value for `scope`, a project resolved to its survivor; `None` for an
/// unknown project.
async fn setting_scope(c: &mut PgConnection, scope: SettingScope) -> StoreResult<Option<String>> {
    match scope {
        SettingScope::User => Ok(Some(scope.db_key())),
        SettingScope::Project(p) => {
            let live: Option<Uuid> =
                sqlx::query_scalar("SELECT COALESCE(merged_into, id) FROM projects WHERE id = $1")
                    .bind(p.as_uuid())
                    .fetch_optional(&mut *c)
                    .await?;
            Ok(live.map(|u| u.to_string()))
        }
    }
}

fn json_of(s: &str) -> StoreResult<serde_json::Value> {
    serde_json::from_str(s).map_err(|e| StoreError::Corrupt(format!("setting value: {e}")))
}

/// Serialises settings writes with each other (taken after `MERGE_LOCK` shared), so the
/// previous value each change records is exact even when two first writes of a key race.
const SETTINGS_LOCK: i64 = 0x6178_6c5f_7365_7474; // "axl_sett"

impl PostgresStore {
    pub(super) async fn list_settings(
        &self,
        scope: SettingScope,
    ) -> StoreResult<Vec<StoredSetting>> {
        let mut c = self.pool.acquire().await?;
        let Some(scope) = setting_scope(&mut c, scope).await? else {
            return Ok(vec![]);
        };
        let rows = sqlx::query(
            "SELECT key, value::text AS value, updated_at, updated_by FROM settings
              WHERE scope = $1 ORDER BY key",
        )
        .bind(scope)
        .fetch_all(&mut *c)
        .await?;
        rows.iter()
            .map(|r| {
                Ok(StoredSetting {
                    key: r.try_get("key")?,
                    value: json_of(r.try_get("value")?)?,
                    updated_at: r.try_get("updated_at")?,
                    updated_by: r.try_get("updated_by")?,
                })
            })
            .collect()
    }

    pub(super) async fn all_settings(&self) -> StoreResult<Vec<(SettingScope, StoredSetting)>> {
        let rows = sqlx::query(
            "SELECT scope, key, value::text AS value, updated_at, updated_by FROM settings
              ORDER BY scope, key",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|r| {
                Ok((
                    SettingScope::from_db(r.try_get("scope")?).map_err(StoreError::Corrupt)?,
                    StoredSetting {
                        key: r.try_get("key")?,
                        value: json_of(r.try_get("value")?)?,
                        updated_at: r.try_get("updated_at")?,
                        updated_by: r.try_get("updated_by")?,
                    },
                ))
            })
            .collect()
    }

    pub(super) async fn put_setting(
        &self,
        scope: SettingScope,
        key: &str,
        value: Option<&serde_json::Value>,
        by: &str,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        // `MERGE_LOCK` shared (in `begin`), then the settings lock: the project resolves
        // to its survivor and no fold can land before this commits.
        let mut tx = begin(&self.pool).await?;
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(SETTINGS_LOCK)
            .execute(&mut *tx)
            .await?;
        let scope = setting_scope(&mut tx, scope)
            .await?
            .ok_or(StoreError::NotFound("project"))?;
        let previous: Option<String> =
            sqlx::query_scalar("SELECT value::text FROM settings WHERE scope = $1 AND key = $2")
                .bind(&scope)
                .bind(key)
                .fetch_optional(&mut *tx)
                .await?;
        let before = previous.as_deref().map(json_of).transpose()?;
        if before.as_ref() == value {
            return Ok(false);
        }
        let text = value.map(serde_json::Value::to_string);
        match &text {
            Some(v) => {
                sqlx::query(
                    "INSERT INTO settings (scope, key, value, updated_at, updated_by)
                     VALUES ($1, $2, $3::jsonb, $4, $5)
                     ON CONFLICT (scope, key) DO UPDATE SET
                         value = excluded.value,
                         updated_at = excluded.updated_at,
                         updated_by = excluded.updated_by",
                )
                .bind(&scope)
                .bind(key)
                .bind(v)
                .bind(now)
                .bind(by)
                .execute(&mut *tx)
                .await?;
            }
            None => {
                sqlx::query("DELETE FROM settings WHERE scope = $1 AND key = $2")
                    .bind(&scope)
                    .bind(key)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        sqlx::query(
            "INSERT INTO setting_events (scope, key, value, previous, at, actor)
             VALUES ($1, $2, $3::jsonb, $4::jsonb, $5, $6)",
        )
        .bind(&scope)
        .bind(key)
        .bind(&text)
        .bind(&previous)
        .bind(now)
        .bind(by)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    pub(super) async fn setting_events(
        &self,
        scope: SettingScope,
        limit: u32,
    ) -> StoreResult<Vec<SettingEvent>> {
        let mut c = self.pool.acquire().await?;
        let Some(scope) = setting_scope(&mut c, scope).await? else {
            return Ok(vec![]);
        };
        let rows = sqlx::query(
            "SELECT seq, scope, key, value::text AS value, previous::text AS previous, at, actor
               FROM setting_events
              WHERE scope = $1 ORDER BY seq DESC LIMIT $2",
        )
        .bind(scope)
        .bind(i64::from(limit))
        .fetch_all(&mut *c)
        .await?;
        rows.iter()
            .map(|r| {
                let opt = |col: &str| -> StoreResult<Option<serde_json::Value>> {
                    r.try_get::<Option<&str>, _>(col)?.map(json_of).transpose()
                };
                Ok(SettingEvent {
                    seq: r.try_get("seq")?,
                    scope: SettingScope::from_db(r.try_get("scope")?)
                        .map_err(StoreError::Corrupt)?,
                    key: r.try_get("key")?,
                    value: opt("value")?,
                    previous: opt("previous")?,
                    at: r.try_get("at")?,
                    by: r.try_get("actor")?,
                })
            })
            .collect()
    }
}
