//! Settings: the owner's defaults and per-project overrides.

use sqlx::{PgConnection, Row};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::domain::ProjectId;
use crate::settings::{
    ConfigFile, Effective, FileLayer, FileLayers, SettingEvent, SettingScope, StoredSetting,
};
use crate::store::{PackSetting, StoreError, StoreResult};

use super::PostgresStore;
use super::common::{begin, scope_lock};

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
/// Keyed per scope (`scope_lock`).
pub(super) const SETTINGS_LOCK: i32 = 0x6178_6c73; // "axls"

impl PostgresStore {
    pub(super) async fn list_settings(
        &self,
        scope: SettingScope,
    ) -> StoreResult<Vec<StoredSetting>> {
        let mut c = self.db.read().await?;
        let Some(scope) = setting_scope(&mut c, scope).await? else {
            return Ok(vec![]);
        };
        Self::settings_rows(&mut c, &scope).await
    }

    async fn settings_rows(c: &mut PgConnection, scope: &str) -> StoreResult<Vec<StoredSetting>> {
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
        .fetch_all(&mut *self.db.read().await?)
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
        Ok(self
            .put_setting_guarded(scope, key, None, value, by, now)
            .await?
            .unwrap_or(false))
    }

    pub(super) async fn put_setting_if(
        &self,
        scope: SettingScope,
        key: &str,
        expected: Option<&serde_json::Value>,
        value: Option<&serde_json::Value>,
        by: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Option<bool>> {
        self.put_setting_guarded(scope, key, Some(expected), value, by, now)
            .await
    }

    /// The write behind both: `guard` is the own value the scope must hold now, if any.
    async fn put_setting_guarded(
        &self,
        scope: SettingScope,
        key: &str,
        guard: Option<Option<&serde_json::Value>>,
        value: Option<&serde_json::Value>,
        by: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Option<bool>> {
        // `MERGE_LOCK` shared (in `begin`), then the settings lock: the project resolves
        // to its survivor and no fold can land before this commits.
        let mut tx = begin(&self.db).await?;
        scope_lock(&mut tx, SETTINGS_LOCK).await?;
        let scope = setting_scope(&mut tx, scope)
            .await?
            .ok_or(StoreError::NotFound("project"))?;
        let result = Self::write_setting(&mut tx, &scope, key, guard, value, by, now).await?;
        tx.commit().await?;
        Ok(result)
    }

    /// The effective settings of `project` (a live one), resolved from the durable rows and
    /// the applied config files read on `c`.
    pub(super) async fn project_effective(
        c: &mut PgConnection,
        project: ProjectId,
    ) -> StoreResult<Effective> {
        let user = Self::settings_rows(c, &SettingScope::User.db_key()).await?;
        let rows = Self::settings_rows(c, &project.to_string()).await?;
        let mut files = FileLayers::default();
        for (id, file, layer) in [
            (None, ConfigFile::Workspace, &mut files.workspace),
            (Some(project.as_uuid()), ConfigFile::Repo, &mut files.repo),
        ] {
            let snapshot: Option<(String, Option<serde_json::Value>)> = sqlx::query_as(
                "SELECT commit_sha, parsed_json FROM config_snapshots
                 WHERE project_id IS NOT DISTINCT FROM $1 AND path = $2 AND state = 'applied'
                 ORDER BY created_at DESC, id DESC LIMIT 1",
            )
            .bind(id)
            .bind(file.path())
            .fetch_optional(&mut *c)
            .await?;
            if let Some((commit, parsed)) = snapshot {
                *layer = Some(FileLayer::from_parsed(commit, parsed.as_ref()));
            }
        }
        Ok(Effective::resolve_layers(&user, Some(&rows), &files))
    }

    pub(super) async fn apply_settings_pack(
        &self,
        project: ProjectId,
        changes: &[PackSetting<'_>],
        by: &str,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        let mut tx = begin(&self.db).await?;
        scope_lock(&mut tx, SETTINGS_LOCK).await?;
        super::common::scope_lock_shared(&mut tx, super::common::CONFIG_LOCK).await?;
        let scope = project.to_string();
        if setting_scope(&mut tx, SettingScope::Project(project))
            .await?
            .as_ref()
            != Some(&scope)
        {
            return Ok(false);
        }
        // Re-resolve from durable rows under the write locks. Another replica may
        // have changed an inherited value since the service checked the review token.
        let effective = Self::project_effective(&mut tx, project).await?;
        for change in changes {
            if !change.matches(&effective)
                || Self::write_setting(
                    &mut tx,
                    &scope,
                    change.key,
                    Some(change.expected),
                    Some(change.value),
                    by,
                    now,
                )
                .await?
                .is_none()
            {
                return Ok(false);
            }
        }
        tx.commit().await?;
        Ok(true)
    }

    /// One guarded row and its history. The caller owns the commit boundary.
    async fn write_setting(
        tx: &mut PgConnection,
        scope: &str,
        key: &str,
        guard: Option<Option<&serde_json::Value>>,
        value: Option<&serde_json::Value>,
        by: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Option<bool>> {
        let previous: Option<String> =
            sqlx::query_scalar("SELECT value::text FROM settings WHERE scope = $1 AND key = $2")
                .bind(scope)
                .bind(key)
                .fetch_optional(&mut *tx)
                .await?;
        let before = previous.as_deref().map(json_of).transpose()?;
        if guard.is_some_and(|want| before.as_ref() != want) {
            return Ok(None);
        }
        if before.as_ref() == value {
            return Ok(Some(false));
        }
        let text = value.map(serde_json::Value::to_string);
        match &text {
            Some(v) => {
                sqlx::query(
                    "INSERT INTO settings (scope, key, value, updated_at, updated_by)
                     VALUES ($1, $2, $3::jsonb, $4, $5)
                     ON CONFLICT (scope_id, scope, key) DO UPDATE SET
                         value = excluded.value,
                         updated_at = excluded.updated_at,
                         updated_by = excluded.updated_by",
                )
                .bind(scope)
                .bind(key)
                .bind(v)
                .bind(now)
                .bind(by)
                .execute(&mut *tx)
                .await?;
            }
            None => {
                sqlx::query("DELETE FROM settings WHERE scope = $1 AND key = $2")
                    .bind(scope)
                    .bind(key)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        sqlx::query(
            "INSERT INTO setting_events (scope, key, value, previous, at, actor)
             VALUES ($1, $2, $3::jsonb, $4::jsonb, $5, $6)",
        )
        .bind(scope)
        .bind(key)
        .bind(&text)
        .bind(&previous)
        .bind(now)
        .bind(by)
        .execute(&mut *tx)
        .await?;
        Ok(Some(true))
    }

    pub(super) async fn setting_events(
        &self,
        scope: SettingScope,
        limit: u32,
    ) -> StoreResult<Vec<SettingEvent>> {
        let mut c = self.db.read().await?;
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
