//! Generic delivery signals: released versions, the merge-SHA and short-id lookups, the
//! signal log and the webhook hooks.

use sqlx::Row;
use sqlx::sqlite::SqliteRow;

use crate::domain::{DeliverySignal, DeliveryVersion, ProjectId, TaskId};
use crate::store::{
    DeliveryHook, ScopeKeyKind, SignalClaim, StoreResult, merge_task_ids, task_ids_from_json,
    task_ids_to_json,
};

use super::SqliteStore;
use super::common::{live_project, parse_text, put_scope_key, ts, uuid_of};

/// The project id (`?2`, in scope `?1`) a read uses: a project folded by a merge reads the one
/// it moved into.
macro_rules! live {
    () => {
        "COALESCE((SELECT merged_into FROM projects WHERE scope_id = ?1 AND id = ?2), ?2)"
    };
}

macro_rules! version_cols {
    () => {
        "project_id, version, commit_sha, url, released_at, task_ids"
    };
}

macro_rules! signal_cols {
    () => {
        "id, project_id, kind, source, version, sha, environment, url, delivery_id, outcome, \
         matched, received_at"
    };
}

fn version_from(row: &SqliteRow) -> StoreResult<DeliveryVersion> {
    Ok(DeliveryVersion {
        project_id: uuid_of(row.try_get("project_id")?)?,
        version: row.try_get("version")?,
        commit_sha: row.try_get("commit_sha")?,
        url: row.try_get("url")?,
        released_at: ts::dec(row.try_get("released_at")?)?,
        task_ids: task_ids_from_json(row.try_get("task_ids")?)?,
    })
}

fn signal_from(row: &SqliteRow) -> StoreResult<DeliverySignal> {
    let matched: i64 = row.try_get("matched")?;
    Ok(DeliverySignal {
        id: uuid_of(row.try_get("id")?)?,
        project_id: uuid_of(row.try_get("project_id")?)?,
        kind: parse_text(row.try_get("kind")?)?,
        source: parse_text(row.try_get("source")?)?,
        version: row.try_get("version")?,
        sha: row.try_get("sha")?,
        environment: row.try_get("environment")?,
        url: row.try_get("url")?,
        delivery_id: row.try_get("delivery_id")?,
        outcome: parse_text(row.try_get("outcome")?)?,
        matched: u32::try_from(matched).unwrap_or(0),
        received_at: ts::dec(row.try_get("received_at")?)?,
    })
}

impl SqliteStore {
    pub(super) async fn record_version(&self, v: &DeliveryVersion) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let project = live_project(&mut tx, in_scope, v.project_id).await?;
        let existing: Option<String> = sqlx::query_scalar(
            "SELECT task_ids FROM delivery_versions WHERE scope_id = ?1 AND project_id = ?2
             AND version = ?3",
        )
        .bind(in_scope)
        .bind(project.to_string())
        .bind(&v.version)
        .fetch_optional(&mut *tx)
        .await?;
        let new = match existing {
            None => {
                sqlx::query(
                    "INSERT INTO delivery_versions
                         (scope_id, project_id, version, commit_sha, url, released_at, task_ids)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                )
                .bind(in_scope)
                .bind(project.to_string())
                .bind(&v.version)
                .bind(&v.commit_sha)
                .bind(&v.url)
                .bind(ts::enc(v.released_at))
                .bind(task_ids_to_json(&v.task_ids))
                .execute(&mut *tx)
                .await?;
                true
            }
            Some(text) => {
                let had = task_ids_from_json(&text)?;
                let merged = merge_task_ids(&had, &v.task_ids);
                if merged.len() != had.len() {
                    sqlx::query(
                        "UPDATE delivery_versions SET task_ids = ?4
                          WHERE scope_id = ?1 AND project_id = ?2 AND version = ?3",
                    )
                    .bind(in_scope)
                    .bind(project.to_string())
                    .bind(&v.version)
                    .bind(task_ids_to_json(&merged))
                    .execute(&mut *tx)
                    .await?;
                }
                false
            }
        };
        tx.commit().await?;
        Ok(new)
    }

    pub(super) async fn get_version(
        &self,
        project: ProjectId,
        version: &str,
    ) -> StoreResult<Option<DeliveryVersion>> {
        sqlx::query(concat!(
            "SELECT ",
            version_cols!(),
            " FROM delivery_versions
              WHERE scope_id = ?1 AND project_id = ",
            live!(),
            " AND version = ?3"
        ))
        .bind(self.db.scope())
        .bind(project.to_string())
        .bind(version)
        .fetch_optional(&mut *self.db.read().await?)
        .await?
        .as_ref()
        .map(version_from)
        .transpose()
    }

    pub(super) async fn latest_versions(
        &self,
        project: ProjectId,
        limit: u32,
    ) -> StoreResult<Vec<DeliveryVersion>> {
        sqlx::query(concat!(
            "SELECT ",
            version_cols!(),
            " FROM delivery_versions WHERE scope_id = ?1 AND project_id = ",
            live!(),
            "
              ORDER BY released_at DESC, version DESC LIMIT ?3"
        ))
        .bind(self.db.scope())
        .bind(project.to_string())
        .bind(i64::from(limit))
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(version_from)
        .collect()
    }

    pub(super) async fn tasks_by_merge_sha(
        &self,
        project: ProjectId,
        sha_prefix: &str,
    ) -> StoreResult<Vec<TaskId>> {
        let prefix = sha_prefix.to_ascii_lowercase();
        let ids: Vec<String> = sqlx::query_scalar(concat!(
            "SELECT DISTINCT t.id FROM tasks t JOIN task_prs p ON p.scope_id = ?1
             AND p.task_id = t.id
              WHERE t.scope_id = ?1 AND t.project_id = ",
            live!(),
            " AND t.status <> 'cancelled'
                AND (t.status <> 'done'
                     OR (p.state <> 'closed' AND p.linked_at > t.done_at))
                AND p.merge_commit_sha IS NOT NULL
                AND substr(lower(p.merge_commit_sha), 1, length(?3)) = ?3
              ORDER BY t.id"
        ))
        .bind(self.db.scope())
        .bind(project.to_string())
        .bind(&prefix)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        ids.iter().map(|s| uuid_of(s)).collect()
    }

    pub(super) async fn task_by_short_id(
        &self,
        project: ProjectId,
        short: &str,
    ) -> StoreResult<Option<TaskId>> {
        let Some(tail) = short_tail(short) else {
            return Ok(None);
        };
        let ids: Vec<String> = sqlx::query_scalar(concat!(
            "SELECT id FROM tasks WHERE scope_id = ?1 AND project_id = ",
            live!(),
            " AND lower(substr(id, -8)) = ?3
              LIMIT 2"
        ))
        .bind(self.db.scope())
        .bind(project.to_string())
        .bind(tail)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        match ids.as_slice() {
            [only] => Ok(Some(uuid_of(only)?)),
            _ => Ok(None),
        }
    }

    pub(super) async fn recent_signals(
        &self,
        project: ProjectId,
        limit: u32,
    ) -> StoreResult<Vec<DeliverySignal>> {
        sqlx::query(concat!(
            "SELECT ",
            signal_cols!(),
            " FROM delivery_signals WHERE scope_id = ?1 AND project_id = ",
            live!(),
            "
              ORDER BY received_at DESC, id DESC LIMIT ?3"
        ))
        .bind(self.db.scope())
        .bind(project.to_string())
        .bind(i64::from(limit))
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(signal_from)
        .collect()
    }

    pub(super) async fn signal_seen(
        &self,
        project: ProjectId,
        delivery_id: &str,
    ) -> StoreResult<bool> {
        Ok(sqlx::query_scalar(concat!(
            "SELECT EXISTS (SELECT 1 FROM delivery_signals
                             WHERE scope_id = ?1 AND project_id = ",
            live!(),
            " AND delivery_id = ?3 AND claim_expires_at IS NULL)"
        ))
        .bind(self.db.scope())
        .bind(project.to_string())
        .bind(delivery_id)
        .fetch_one(&mut *self.db.read().await?)
        .await?)
    }
}

/// The 8 lowercase hex digits of an `axl-xxxxxxxx` short id.
fn short_tail(short: &str) -> Option<String> {
    let lower = short.trim().to_ascii_lowercase();
    let hex = lower.strip_prefix("axl-")?;
    (hex.len() == 8 && hex.chars().all(|c| c.is_ascii_hexdigit())).then(|| hex.to_string())
}

fn hook_from(row: &SqliteRow) -> StoreResult<DeliveryHook> {
    let rotated: Option<&str> = row.try_get("rotated_at")?;
    Ok(DeliveryHook {
        project_id: uuid_of(row.try_get("project_id")?)?,
        hook_id: row.try_get("hook_id")?,
        secret_sealed: row.try_get("secret_sealed")?,
        secret_fingerprint: row.try_get("secret_fingerprint")?,
        created_at: ts::dec(row.try_get("created_at")?)?,
        rotated_at: rotated.map(ts::dec).transpose()?,
    })
}

macro_rules! hook_cols {
    () => {
        "project_id, hook_id, secret_sealed, secret_fingerprint, created_at, rotated_at"
    };
}

impl SqliteStore {
    pub(super) async fn put_hook(&self, h: &DeliveryHook) -> StoreResult<()> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let project = live_project(&mut tx, in_scope, h.project_id).await?;
        // A rotation replaces the hook id: the old one resolves to nothing.
        sqlx::query(
            "DELETE FROM scope_keys /* unscoped: pre-scope lookup */
              WHERE kind = 'hook'
                AND hash IN (SELECT hook_id FROM delivery_hooks WHERE project_id = ?1)",
        )
        .bind(project.to_string())
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO delivery_hooks
                 (scope_id, project_id, hook_id, secret_sealed, secret_fingerprint, created_at,
                  rotated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT (project_id) DO UPDATE
                SET hook_id = excluded.hook_id, secret_sealed = excluded.secret_sealed,
                    secret_fingerprint = excluded.secret_fingerprint,
                    rotated_at = excluded.rotated_at",
        )
        .bind(in_scope)
        .bind(project.to_string())
        .bind(&h.hook_id)
        .bind(&h.secret_sealed)
        .bind(&h.secret_fingerprint)
        .bind(ts::enc(h.created_at))
        .bind(h.rotated_at.map(ts::enc))
        .execute(&mut *tx)
        .await?;
        put_scope_key(&mut tx, in_scope, ScopeKeyKind::Hook, &h.hook_id).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn delete_hook(&self, project: ProjectId) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let project = live_project(&mut tx, in_scope, project).await?;
        sqlx::query(
            "DELETE FROM scope_keys /* unscoped: pre-scope lookup */
              WHERE kind = 'hook'
                AND hash IN (SELECT hook_id FROM delivery_hooks WHERE project_id = ?1)",
        )
        .bind(project.to_string())
        .execute(&mut *tx)
        .await?;
        let done =
            sqlx::query("DELETE FROM delivery_hooks WHERE scope_id = ?1 AND project_id = ?2")
                .bind(in_scope)
                .bind(project.to_string())
                .execute(&mut *tx)
                .await?;
        tx.commit().await?;
        Ok(done.rows_affected() == 1)
    }

    pub(super) async fn hook_by_id(&self, hook_id: &str) -> StoreResult<Option<DeliveryHook>> {
        let in_scope = self.db.scope();
        sqlx::query(concat!(
            "SELECT ",
            hook_cols!(),
            " FROM delivery_hooks WHERE scope_id = ?1 AND hook_id = ?2"
        ))
        .bind(in_scope)
        .bind(hook_id)
        .fetch_optional(&mut *self.db.read().await?)
        .await?
        .as_ref()
        .map(hook_from)
        .transpose()
    }

    pub(super) async fn hook_for_project(
        &self,
        project: ProjectId,
    ) -> StoreResult<Option<DeliveryHook>> {
        sqlx::query(concat!(
            "SELECT ",
            hook_cols!(),
            " FROM delivery_hooks WHERE scope_id = ?1 AND project_id = ",
            live!()
        ))
        .bind(self.db.scope())
        .bind(project.to_string())
        .fetch_optional(&mut *self.db.read().await?)
        .await?
        .as_ref()
        .map(hook_from)
        .transpose()
    }
}

impl SqliteStore {
    pub(super) async fn settle_signal(
        &self,
        id: uuid::Uuid,
        token: uuid::Uuid,
        outcome: crate::domain::SignalOutcome,
        matched: u32,
    ) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let done = sqlx::query(
            "UPDATE delivery_signals
                SET outcome = ?3, matched = ?4, claim_expires_at = NULL, claim_token = NULL
              WHERE scope_id = ?1 AND id = ?2 AND claim_token = ?5 AND claim_expires_at IS NOT
                NULL",
        )
        .bind(in_scope)
        .bind(id.to_string())
        .bind(outcome.as_str())
        .bind(i64::from(matched))
        .bind(token.to_string())
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(done == 1)
    }
}

impl SqliteStore {
    pub(super) async fn claim_signal(
        &self,
        s: &DeliverySignal,
        token: uuid::Uuid,
        lease_until: time::OffsetDateTime,
        now: time::OffsetDateTime,
    ) -> StoreResult<SignalClaim> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let project = live_project(&mut tx, in_scope, s.project_id).await?;
        let inserted = sqlx::query(
            "INSERT INTO delivery_signals
                 (scope_id, id, project_id, kind, source, version, sha, environment, url,
                  delivery_id,
                  outcome, matched, received_at, claim_expires_at, claim_token)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
             ON CONFLICT (project_id, delivery_id) WHERE delivery_id IS NOT NULL DO NOTHING",
        )
        .bind(in_scope)
        .bind(s.id.to_string())
        .bind(project.to_string())
        .bind(s.kind.as_str())
        .bind(s.source.as_str())
        .bind(&s.version)
        .bind(&s.sha)
        .bind(&s.environment)
        .bind(&s.url)
        .bind(&s.delivery_id)
        .bind(s.outcome.as_str())
        .bind(i64::from(s.matched))
        .bind(ts::enc(s.received_at))
        .bind(ts::enc(lease_until))
        .bind(token.to_string())
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        let claim = if inserted {
            SignalClaim::Claimed(s.id)
        } else {
            let row = sqlx::query(
                "SELECT id, claim_expires_at FROM delivery_signals
                  WHERE scope_id = ?1 AND project_id = ?2 AND delivery_id = ?3",
            )
            .bind(in_scope)
            .bind(project.to_string())
            .bind(&s.delivery_id)
            .fetch_one(&mut *tx)
            .await?;
            let id: uuid::Uuid = uuid_of(row.try_get("id")?)?;
            let expires: Option<&str> = row.try_get("claim_expires_at")?;
            match expires.map(ts::dec).transpose()? {
                None => SignalClaim::Settled,
                Some(at) if at <= now => {
                    // The write lock is held, so the guarded take-over has one winner.
                    let taken = sqlx::query(
                        "UPDATE delivery_signals SET claim_expires_at = ?3, claim_token = ?5
                          WHERE scope_id = ?1 AND id = ?2 AND claim_expires_at IS NOT NULL
                            AND claim_expires_at <= ?4",
                    )
                    .bind(in_scope)
                    .bind(id.to_string())
                    .bind(ts::enc(lease_until))
                    .bind(ts::enc(now))
                    .bind(token.to_string())
                    .execute(&mut *tx)
                    .await?
                    .rows_affected();
                    if taken == 1 {
                        SignalClaim::Claimed(id)
                    } else {
                        SignalClaim::Busy
                    }
                }
                Some(_) => SignalClaim::Busy,
            }
        };
        tx.commit().await?;
        Ok(claim)
    }

    pub(super) async fn abandon_signal(
        &self,
        id: uuid::Uuid,
        token: uuid::Uuid,
        now: time::OffsetDateTime,
    ) -> StoreResult<()> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        sqlx::query(
            "UPDATE delivery_signals SET claim_expires_at = ?3
              WHERE scope_id = ?1 AND id = ?2 AND claim_token = ?4 AND claim_expires_at IS NOT
                NULL",
        )
        .bind(in_scope)
        .bind(id.to_string())
        .bind(ts::enc(now))
        .bind(token.to_string())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }
}

impl SqliteStore {
    pub(super) async fn tasks_moved_by(&self, signal: uuid::Uuid) -> StoreResult<Vec<TaskId>> {
        let in_scope = self.db.scope();
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT task_id FROM task_stages WHERE scope_id = ?1
             AND signal_id = ?2 ORDER BY task_id",
        )
        .bind(in_scope)
        .bind(signal.to_string())
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        ids.iter().map(|s| uuid_of(s)).collect()
    }
}

impl SqliteStore {
    pub(super) async fn append_signal_note(
        &self,
        event: &crate::domain::TaskEvent,
        signal: uuid::Uuid,
        token: uuid::Uuid,
    ) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        // The write lock is held from the start, so no take-over or settle slips between the
        // check and the insert.
        let mut tx = self.db.write().await?;
        let holds: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM delivery_signals
                             WHERE scope_id = ?1 AND id = ?2 AND claim_token = ?3
                               AND claim_expires_at IS NOT NULL)",
        )
        .bind(in_scope)
        .bind(signal.to_string())
        .bind(token.to_string())
        .fetch_one(&mut *tx)
        .await?;
        if !holds {
            tx.rollback().await?;
            return Ok(false);
        }
        let noted: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM task_events
                             WHERE scope_id = ?1 AND task_id = ?2 AND kind = ?3
                               AND json_extract(payload, '$.signal') = ?4)",
        )
        .bind(in_scope)
        .bind(event.task_id.to_string())
        .bind(event.kind.as_str())
        .bind(signal.to_string())
        .fetch_one(&mut *tx)
        .await?;
        if !noted {
            super::common::insert_event(&mut tx, in_scope, event, None).await?;
        }
        tx.commit().await?;
        Ok(true)
    }
}
