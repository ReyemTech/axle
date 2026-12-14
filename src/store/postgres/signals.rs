//! Generic delivery signals: released versions, the merge-SHA and short-id lookups, the
//! signal log and the webhook hooks.

use sqlx::Row;
use sqlx::postgres::PgRow;
use uuid::Uuid;

use crate::domain::{DeliverySignal, DeliveryVersion, ProjectId, TaskId};
use crate::store::{
    DeliveryHook, ScopeKeyKind, SignalClaim, StoreResult, merge_task_ids, task_ids_from_json,
    task_ids_to_json,
};

use super::PostgresStore;
use super::common::{begin, live_project, parse_text, put_scope_key};

/// The project id a read uses: a project folded by a merge reads the one it moved into.
macro_rules! live {
    () => {
        "COALESCE((SELECT merged_into FROM projects WHERE id = $1), $1)"
    };
}

macro_rules! version_cols {
    () => {
        "project_id, version, commit_sha, url, released_at, task_ids::text AS task_ids"
    };
}

macro_rules! signal_cols {
    () => {
        "id, project_id, kind, source, version, sha, environment, url, delivery_id, outcome, \
         matched, received_at"
    };
}

fn version_from(row: &PgRow) -> StoreResult<DeliveryVersion> {
    let project: Uuid = row.try_get("project_id")?;
    Ok(DeliveryVersion {
        project_id: project.into(),
        version: row.try_get("version")?,
        commit_sha: row.try_get("commit_sha")?,
        url: row.try_get("url")?,
        released_at: row.try_get("released_at")?,
        task_ids: task_ids_from_json(row.try_get("task_ids")?)?,
    })
}

fn signal_from(row: &PgRow) -> StoreResult<DeliverySignal> {
    let matched: i32 = row.try_get("matched")?;
    let project: Uuid = row.try_get("project_id")?;
    Ok(DeliverySignal {
        id: row.try_get("id")?,
        project_id: project.into(),
        kind: parse_text(row.try_get("kind")?)?,
        source: parse_text(row.try_get("source")?)?,
        version: row.try_get("version")?,
        sha: row.try_get("sha")?,
        environment: row.try_get("environment")?,
        url: row.try_get("url")?,
        delivery_id: row.try_get("delivery_id")?,
        outcome: parse_text(row.try_get("outcome")?)?,
        matched: u32::try_from(matched).unwrap_or(0),
        received_at: row.try_get("received_at")?,
    })
}

impl PostgresStore {
    pub(super) async fn record_version(&self, v: &DeliveryVersion) -> StoreResult<bool> {
        let mut tx = begin(&self.db).await?;
        let project = live_project(&mut tx, v.project_id).await?;
        // The row lock orders two recorders of one version; a new version is inserted with
        // `ON CONFLICT DO NOTHING` and read again when another recorder won.
        let inserted = sqlx::query(
            "INSERT INTO delivery_versions
                 (project_id, version, commit_sha, url, released_at, task_ids)
             VALUES ($1, $2, $3, $4, $5, $6::jsonb)
             ON CONFLICT (project_id, version) DO NOTHING",
        )
        .bind(project.as_uuid())
        .bind(&v.version)
        .bind(&v.commit_sha)
        .bind(&v.url)
        .bind(v.released_at)
        .bind(task_ids_to_json(&v.task_ids))
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        if !inserted {
            let text: String = sqlx::query_scalar(
                "SELECT task_ids::text FROM delivery_versions
                  WHERE project_id = $1 AND version = $2 FOR UPDATE",
            )
            .bind(project.as_uuid())
            .bind(&v.version)
            .fetch_one(&mut *tx)
            .await?;
            let had = task_ids_from_json(&text)?;
            let merged = merge_task_ids(&had, &v.task_ids);
            if merged.len() != had.len() {
                sqlx::query(
                    "UPDATE delivery_versions SET task_ids = $3::jsonb
                      WHERE project_id = $1 AND version = $2",
                )
                .bind(project.as_uuid())
                .bind(&v.version)
                .bind(task_ids_to_json(&merged))
                .execute(&mut *tx)
                .await?;
            }
        }
        tx.commit().await?;
        Ok(inserted)
    }

    pub(super) async fn get_version(
        &self,
        project: ProjectId,
        version: &str,
    ) -> StoreResult<Option<DeliveryVersion>> {
        sqlx::query(concat!(
            "SELECT ",
            version_cols!(),
            " FROM delivery_versions WHERE project_id = ",
            live!(),
            " AND version = $2"
        ))
        .bind(project.as_uuid())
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
            " FROM delivery_versions WHERE project_id = ",
            live!(),
            " ORDER BY released_at DESC, version DESC LIMIT $2"
        ))
        .bind(project.as_uuid())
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
        let ids: Vec<Uuid> = sqlx::query_scalar(concat!(
            "SELECT DISTINCT t.id FROM tasks t JOIN task_prs p ON p.task_id = t.id
              WHERE t.project_id = ",
            live!(),
            " AND t.status <> 'cancelled'
                AND (t.status <> 'done'
                     OR (p.state <> 'closed' AND p.linked_at > t.done_at))
                AND p.merge_commit_sha IS NOT NULL
                AND left(lower(p.merge_commit_sha), length($2)) = $2
              ORDER BY t.id"
        ))
        .bind(project.as_uuid())
        .bind(sha_prefix.to_ascii_lowercase())
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        Ok(ids.into_iter().map(TaskId::from).collect())
    }

    pub(super) async fn task_by_short_id(
        &self,
        project: ProjectId,
        short: &str,
    ) -> StoreResult<Option<TaskId>> {
        let lower = short.trim().to_ascii_lowercase();
        let Some(tail) = lower
            .strip_prefix("axl-")
            .filter(|h| h.len() == 8 && h.chars().all(|c| c.is_ascii_hexdigit()))
        else {
            return Ok(None);
        };
        let ids: Vec<Uuid> = sqlx::query_scalar(concat!(
            "SELECT id FROM tasks WHERE project_id = ",
            live!(),
            " AND right(id::text, 8) = $2 LIMIT 2"
        ))
        .bind(project.as_uuid())
        .bind(tail)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        match ids.as_slice() {
            [only] => Ok(Some(TaskId::from(*only))),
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
            " FROM delivery_signals WHERE project_id = ",
            live!(),
            " ORDER BY received_at DESC, id DESC LIMIT $2"
        ))
        .bind(project.as_uuid())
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
            "SELECT EXISTS (SELECT 1 FROM delivery_signals WHERE project_id = ",
            live!(),
            " AND delivery_id = $2 AND claim_expires_at IS NULL)"
        ))
        .bind(project.as_uuid())
        .bind(delivery_id)
        .fetch_one(&mut *self.db.read().await?)
        .await?)
    }
}

fn hook_from(row: &PgRow) -> StoreResult<DeliveryHook> {
    let project: Uuid = row.try_get("project_id")?;
    Ok(DeliveryHook {
        project_id: project.into(),
        hook_id: row.try_get("hook_id")?,
        secret_sealed: row.try_get("secret_sealed")?,
        secret_fingerprint: row.try_get("secret_fingerprint")?,
        created_at: row.try_get("created_at")?,
        rotated_at: row.try_get("rotated_at")?,
    })
}

macro_rules! hook_cols {
    () => {
        "project_id, hook_id, secret_sealed, secret_fingerprint, created_at, rotated_at"
    };
}

impl PostgresStore {
    pub(super) async fn put_hook(&self, h: &DeliveryHook) -> StoreResult<()> {
        let mut tx = begin(&self.db).await?;
        let project = live_project(&mut tx, h.project_id).await?;
        // A rotation replaces the hook id: the old one resolves to nothing.
        sqlx::query(
            "DELETE FROM scope_keys
              WHERE kind = 'hook'
                AND hash IN (SELECT hook_id FROM delivery_hooks WHERE project_id = $1)",
        )
        .bind(project.as_uuid())
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO delivery_hooks
                 (project_id, hook_id, secret_sealed, secret_fingerprint, created_at, rotated_at)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (project_id) DO UPDATE
                SET hook_id = excluded.hook_id, secret_sealed = excluded.secret_sealed,
                    secret_fingerprint = excluded.secret_fingerprint,
                    rotated_at = excluded.rotated_at",
        )
        .bind(project.as_uuid())
        .bind(&h.hook_id)
        .bind(&h.secret_sealed)
        .bind(&h.secret_fingerprint)
        .bind(h.created_at)
        .bind(h.rotated_at)
        .execute(&mut *tx)
        .await?;
        put_scope_key(&mut tx, ScopeKeyKind::Hook, &h.hook_id).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn delete_hook(&self, project: ProjectId) -> StoreResult<bool> {
        let mut tx = begin(&self.db).await?;
        let project = live_project(&mut tx, project).await?;
        sqlx::query(
            "DELETE FROM scope_keys
              WHERE kind = 'hook'
                AND hash IN (SELECT hook_id FROM delivery_hooks WHERE project_id = $1)",
        )
        .bind(project.as_uuid())
        .execute(&mut *tx)
        .await?;
        let done = sqlx::query("DELETE FROM delivery_hooks WHERE project_id = $1")
            .bind(project.as_uuid())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(done.rows_affected() == 1)
    }

    pub(super) async fn hook_by_id(&self, hook_id: &str) -> StoreResult<Option<DeliveryHook>> {
        sqlx::query(concat!(
            "SELECT ",
            hook_cols!(),
            " FROM delivery_hooks WHERE hook_id = $1"
        ))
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
            " FROM delivery_hooks WHERE project_id = ",
            live!()
        ))
        .bind(project.as_uuid())
        .fetch_optional(&mut *self.db.read().await?)
        .await?
        .as_ref()
        .map(hook_from)
        .transpose()
    }
}

impl PostgresStore {
    pub(super) async fn settle_signal(
        &self,
        id: Uuid,
        token: Uuid,
        outcome: crate::domain::SignalOutcome,
        matched: u32,
    ) -> StoreResult<bool> {
        let mut tx = begin(&self.db).await?;
        let done = sqlx::query(
            "UPDATE delivery_signals
                SET outcome = $2, matched = $3, claim_expires_at = NULL, claim_token = NULL
              WHERE id = $1 AND claim_token = $4 AND claim_expires_at IS NOT NULL",
        )
        .bind(id)
        .bind(outcome.as_str())
        .bind(i32::try_from(matched).unwrap_or(i32::MAX))
        .bind(token)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(done == 1)
    }
}

impl PostgresStore {
    pub(super) async fn claim_signal(
        &self,
        s: &DeliverySignal,
        token: Uuid,
        lease_until: time::OffsetDateTime,
        now: time::OffsetDateTime,
    ) -> StoreResult<SignalClaim> {
        let mut tx = begin(&self.db).await?;
        let project = live_project(&mut tx, s.project_id).await?;
        // A concurrent insert of the same id waits on the unique index until the first
        // commits, then inserts nothing.
        let inserted = sqlx::query(
            "INSERT INTO delivery_signals
                 (id, project_id, kind, source, version, sha, environment, url, delivery_id,
                  outcome, matched, received_at, claim_expires_at, claim_token)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
             ON CONFLICT (project_id, delivery_id) WHERE delivery_id IS NOT NULL DO NOTHING",
        )
        .bind(s.id)
        .bind(project.as_uuid())
        .bind(s.kind.as_str())
        .bind(s.source.as_str())
        .bind(&s.version)
        .bind(&s.sha)
        .bind(&s.environment)
        .bind(&s.url)
        .bind(&s.delivery_id)
        .bind(s.outcome.as_str())
        .bind(i32::try_from(s.matched).unwrap_or(i32::MAX))
        .bind(s.received_at)
        .bind(lease_until)
        .bind(token)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        let claim = if inserted {
            SignalClaim::Claimed(s.id)
        } else {
            // The row lock orders two reports taking over the same expired claim.
            let row = sqlx::query(
                "SELECT id, claim_expires_at FROM delivery_signals
                  WHERE project_id = $1 AND delivery_id = $2 FOR UPDATE",
            )
            .bind(project.as_uuid())
            .bind(&s.delivery_id)
            .fetch_one(&mut *tx)
            .await?;
            let id: Uuid = row.try_get("id")?;
            let expires: Option<time::OffsetDateTime> = row.try_get("claim_expires_at")?;
            match expires {
                None => SignalClaim::Settled,
                Some(at) if at <= now => {
                    sqlx::query(
                        "UPDATE delivery_signals SET claim_expires_at = $2, claim_token = $3
                          WHERE id = $1",
                    )
                    .bind(id)
                    .bind(lease_until)
                    .bind(token)
                    .execute(&mut *tx)
                    .await?;
                    SignalClaim::Claimed(id)
                }
                Some(_) => SignalClaim::Busy,
            }
        };
        tx.commit().await?;
        Ok(claim)
    }

    pub(super) async fn abandon_signal(
        &self,
        id: Uuid,
        token: Uuid,
        now: time::OffsetDateTime,
    ) -> StoreResult<()> {
        let mut tx = begin(&self.db).await?;
        sqlx::query(
            "UPDATE delivery_signals SET claim_expires_at = $2
              WHERE id = $1 AND claim_token = $3 AND claim_expires_at IS NOT NULL",
        )
        .bind(id)
        .bind(now)
        .bind(token)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }
}

impl PostgresStore {
    pub(super) async fn tasks_moved_by(&self, signal: Uuid) -> StoreResult<Vec<TaskId>> {
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT DISTINCT task_id FROM task_stages WHERE signal_id = $1 ORDER BY task_id",
        )
        .bind(signal)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        Ok(ids.into_iter().map(TaskId::from).collect())
    }
}

impl PostgresStore {
    pub(super) async fn append_signal_note(
        &self,
        event: &crate::domain::TaskEvent,
        signal: Uuid,
        token: Uuid,
    ) -> StoreResult<bool> {
        let mut tx = begin(&self.db).await?;
        // The signal row's lock orders this against a take-over or settle of the claim.
        let holds = sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM delivery_signals
              WHERE id = $1 AND claim_token = $2 AND claim_expires_at IS NOT NULL
              FOR UPDATE",
        )
        .bind(signal)
        .bind(token)
        .fetch_optional(&mut *tx)
        .await?
        .is_some();
        if !holds {
            tx.rollback().await?;
            return Ok(false);
        }
        let noted: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM task_events
                             WHERE task_id = $1 AND kind = $2 AND payload->>'signal' = $3)",
        )
        .bind(event.task_id.as_uuid())
        .bind(event.kind.as_str())
        .bind(signal.to_string())
        .fetch_one(&mut *tx)
        .await?;
        if !noted {
            super::common::insert_event(&mut tx, event, None).await?;
        }
        tx.commit().await?;
        Ok(true)
    }
}
