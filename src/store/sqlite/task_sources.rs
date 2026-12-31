//! Scoped persistence for configured task sources and external identities.

use sqlx::Row;
use sqlx::sqlite::SqliteRow;

use crate::domain::{ProjectId, TaskId};
use crate::store::{
    ExternalRef, NewTaskSourceEffect, StoreResult, TaskSourceConfig, TaskSourceEffect,
    TaskSourceEffectClaim, TaskSourceEffectHealth,
};

use super::SqliteStore;
use super::common::{opt_uuid, ts, uuid_of};

fn config_from(r: &SqliteRow) -> StoreResult<TaskSourceConfig> {
    Ok(TaskSourceConfig {
        project_id: uuid_of::<ProjectId>(r.try_get("project_id")?)?,
        source: r.try_get("source")?,
        host: r.try_get("host")?,
        external_project_id: r.try_get("external_project_id")?,
        enabled: r.try_get("enabled")?,
        trigger: r.try_get("trigger")?,
        config_json: r.try_get("config_json")?,
        updated_at: ts::dec(r.try_get("updated_at")?)?,
        standing_job_id: opt_uuid(r, "standing_job_id")?,
    })
}

fn external_ref_from(r: &SqliteRow) -> StoreResult<ExternalRef> {
    Ok(ExternalRef {
        source: r.try_get("source")?,
        host: r.try_get("host")?,
        external_id: r.try_get("external_id")?,
        task_id: uuid_of::<TaskId>(r.try_get("task_id")?)?,
        project_id: uuid_of::<ProjectId>(r.try_get("project_id")?)?,
        canonical_url: r.try_get("canonical_url")?,
        metadata_json: r.try_get("metadata_json")?,
        created_at: ts::dec(r.try_get("created_at")?)?,
        updated_at: ts::dec(r.try_get("updated_at")?)?,
    })
}

fn effect_from(r: &SqliteRow) -> StoreResult<TaskSourceEffect> {
    let optional_ts = |name| -> StoreResult<Option<time::OffsetDateTime>> {
        let value: Option<String> = r.try_get(name)?;
        value.as_deref().map(ts::dec).transpose()
    };
    Ok(TaskSourceEffect {
        id: uuid_of::<uuid::Uuid>(r.try_get("id")?)?,
        lease_token: uuid::Uuid::nil(),
        source: r.try_get("source")?,
        host: r.try_get("host")?,
        external_id: r.try_get("external_id")?,
        effect_key: r.try_get("effect_key")?,
        kind: r.try_get("kind")?,
        payload_json: r.try_get("payload_json")?,
        // Scheduling fields come from the effects queue (see `claim_task_source_effects`).
        attempts: 0,
        available_at: ts::dec(r.try_get("created_at")?)?,
        claimed_at: None,
        lease_until: None,
        completed_at: optional_ts("completed_at")?,
        last_error: r.try_get("last_error")?,
        created_at: ts::dec(r.try_get("created_at")?)?,
    })
}

/// Enqueues a just-inserted task-source effect, so scheduling never depends on the legacy
/// mirror trigger (which still fires during the rollout; `OR IGNORE` makes one a no-op).
pub(super) async fn enqueue_task_source_queue(
    conn: &mut sqlx::SqliteConnection,
    scope: &str,
    id: &str,
    kind: &str,
    effect_key: &str,
    available_at: &str,
    created_at: &str,
) -> StoreResult<()> {
    sqlx::query("INSERT OR IGNORE INTO effects_queue (scope_id,id,kind,effect_key,payload_ref,max_attempts,next_attempt_at,created_at,updated_at) VALUES (?1,?2,'task_source.' || ?3,?4,'task_source_effect:' || ?2,8,?5,?6,?6)")
        .bind(scope).bind(id).bind(kind).bind(effect_key).bind(available_at).bind(created_at)
        .execute(conn).await?;
    Ok(())
}

fn safe_error(s: &str) -> String {
    let s = s.to_ascii_lowercase();
    if s.contains("rate_limit") || s.contains("rate limit") || s.contains("429") {
        "rate_limited"
    } else if s.contains("forbidden") || s.contains("403") {
        "forbidden"
    } else if s.contains("unauthorized") || s.contains("401") {
        "unauthorized"
    } else if s.contains("not found") || s.contains("404") {
        "not_found"
    } else if s.contains("decode") || s.contains("invalid_payload") {
        "decode"
    } else if s.contains("timeout") || s.contains("unreachable") {
        "unreachable"
    } else {
        "unknown"
    }
    .to_string()
}

impl SqliteStore {
    pub(super) async fn set_task_source_config(&self, c: &TaskSourceConfig) -> StoreResult<()> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        sqlx::query("INSERT INTO project_task_sources (scope_id, project_id, source, host, external_project_id, enabled, trigger, config_json, updated_at, standing_job_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10) ON CONFLICT(scope_id, project_id, source, host) DO UPDATE SET external_project_id=excluded.external_project_id, enabled=excluded.enabled, trigger=excluded.trigger, config_json=excluded.config_json, updated_at=excluded.updated_at, standing_job_id=excluded.standing_job_id")
            .bind(in_scope).bind(c.project_id.to_string()).bind(&c.source).bind(&c.host)
            .bind(&c.external_project_id).bind(c.enabled).bind(&c.trigger).bind(&c.config_json)
            .bind(ts::enc(c.updated_at)).bind(c.standing_job_id.map(|j| j.to_string()))
            .execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn get_task_source_config(
        &self,
        project: ProjectId,
        source: &str,
        host: &str,
    ) -> StoreResult<Option<TaskSourceConfig>> {
        let mut conn = self.db.read().await?;
        let row = sqlx::query("SELECT project_id, source, host, external_project_id, enabled, trigger, config_json, updated_at, standing_job_id FROM project_task_sources WHERE scope_id = ?1 AND project_id=?2 AND source=?3 AND host=?4")
            .bind(self.db.scope()).bind(project.to_string()).bind(source).bind(host)
            .fetch_optional(&mut *conn).await?;
        row.as_ref().map(config_from).transpose()
    }

    pub(super) async fn list_task_source_configs(
        &self,
        source: &str,
        host: &str,
    ) -> StoreResult<Vec<TaskSourceConfig>> {
        let mut conn = self.db.read().await?;
        let rows = sqlx::query("SELECT project_id, source, host, external_project_id, enabled, trigger, config_json, updated_at, standing_job_id FROM project_task_sources WHERE scope_id = ?1 AND source=?2 AND host=?3 ORDER BY project_id")
            .bind(self.db.scope()).bind(source).bind(host)
            .fetch_all(&mut *conn).await?;
        rows.iter().map(config_from).collect()
    }

    pub(super) async fn list_all_task_source_configs(&self) -> StoreResult<Vec<TaskSourceConfig>> {
        let mut conn = self.db.read().await?;
        let rows = sqlx::query("SELECT project_id, source, host, external_project_id, enabled, trigger, config_json, updated_at, standing_job_id FROM project_task_sources WHERE scope_id = ?1 ORDER BY project_id, source, host")
            .bind(self.db.scope()).fetch_all(&mut *conn).await?;
        rows.iter().map(config_from).collect()
    }

    pub(super) async fn insert_external_ref(&self, r: &ExternalRef) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let result = sqlx::query("INSERT OR IGNORE INTO external_refs (scope_id, source, host, external_id, task_id, project_id, canonical_url, metadata_json, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)")
            .bind(in_scope).bind(&r.source).bind(&r.host).bind(&r.external_id)
            .bind(r.task_id.to_string()).bind(r.project_id.to_string()).bind(&r.canonical_url)
            .bind(&r.metadata_json).bind(ts::enc(r.created_at)).bind(ts::enc(r.updated_at))
            .execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(result.rows_affected() == 1)
    }

    pub(super) async fn get_external_ref(
        &self,
        source: &str,
        host: &str,
        external_id: &str,
    ) -> StoreResult<Option<ExternalRef>> {
        let mut conn = self.db.read().await?;
        let row = sqlx::query("SELECT source, host, external_id, task_id, project_id, canonical_url, metadata_json, created_at, updated_at FROM external_refs WHERE scope_id = ?1 AND source=?2 AND host=?3 AND external_id=?4")
            .bind(self.db.scope()).bind(source).bind(host).bind(external_id)
            .fetch_optional(&mut *conn).await?;
        row.as_ref().map(external_ref_from).transpose()
    }

    pub(super) async fn latest_external_ref(
        &self,
        source: &str,
        host: &str,
    ) -> StoreResult<Option<ExternalRef>> {
        let mut conn = self.db.read().await?;
        let row = sqlx::query("SELECT source, host, external_id, task_id, project_id, canonical_url, metadata_json, created_at, updated_at FROM external_refs WHERE scope_id = ?1 AND source=?2 AND host=?3 ORDER BY created_at DESC, external_id DESC LIMIT 1")
            .bind(self.db.scope()).bind(source).bind(host)
            .fetch_optional(&mut *conn).await?;
        row.as_ref().map(external_ref_from).transpose()
    }

    pub(super) async fn count_external_refs_since(
        &self,
        source: &str,
        project: ProjectId,
        since: time::OffsetDateTime,
    ) -> StoreResult<u32> {
        let mut conn = self.db.read().await?;
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM external_refs WHERE scope_id = ?1 AND source = ?2 AND project_id = ?3 AND created_at >= ?4")
            .bind(self.db.scope()).bind(source).bind(project.to_string()).bind(ts::enc(since))
            .fetch_one(&mut *conn).await?;
        Ok(u32::try_from(n).unwrap_or(u32::MAX))
    }

    pub(super) async fn list_external_refs_for_task(
        &self,
        task: TaskId,
    ) -> StoreResult<Vec<ExternalRef>> {
        let mut conn = self.db.read().await?;
        let rows = sqlx::query("SELECT source,host,external_id,task_id,project_id,canonical_url,metadata_json,created_at,updated_at FROM external_refs WHERE scope_id = ?1 AND task_id=?2 ORDER BY source,host,external_id")
            .bind(self.db.scope()).bind(task.to_string()).fetch_all(&mut *conn).await?;
        rows.iter().map(external_ref_from).collect()
    }

    pub(super) async fn list_external_refs_for_tasks(
        &self,
        tasks: &[TaskId],
    ) -> StoreResult<Vec<ExternalRef>> {
        if tasks.is_empty() {
            return Ok(Vec::new());
        }
        let ids = serde_json::to_string(&tasks.iter().map(ToString::to_string).collect::<Vec<_>>())
            .expect("ids serialize");
        let mut conn = self.db.read().await?;
        let rows = sqlx::query("SELECT source,host,external_id,task_id,project_id,canonical_url,metadata_json,created_at,updated_at FROM external_refs WHERE scope_id = ?1 AND task_id IN (SELECT value FROM json_each(?2)) ORDER BY task_id,source,host")
            .bind(self.db.scope()).bind(ids).fetch_all(&mut *conn).await?;
        rows.iter().map(external_ref_from).collect()
    }

    pub(super) async fn enqueue_task_source_effect(
        &self,
        e: &NewTaskSourceEffect,
    ) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let (id, available_at, created_at) = (
            e.id.to_string(),
            ts::enc(e.available_at),
            ts::enc(e.created_at),
        );
        let n = sqlx::query("INSERT OR IGNORE INTO task_source_effects (scope_id,id,source,host,external_id,effect_key,kind,payload_json,available_at,created_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)")
            .bind(self.db.scope()).bind(&id).bind(&e.source).bind(&e.host).bind(&e.external_id)
            .bind(&e.effect_key).bind(&e.kind).bind(&e.payload_json).bind(&available_at).bind(&created_at)
            .execute(&mut *tx).await?.rows_affected();
        if n == 1 {
            enqueue_task_source_queue(
                &mut tx,
                self.db.scope(),
                &id,
                &e.kind,
                &e.effect_key,
                &available_at,
                &created_at,
            )
            .await?;
        }
        tx.commit().await?;
        Ok(n == 1)
    }

    pub(super) async fn claim_task_source_effects(
        &self,
        c: TaskSourceEffectClaim,
    ) -> StoreResult<Vec<TaskSourceEffect>> {
        if c.lease <= time::Duration::ZERO || c.limit == 0 {
            return Err(crate::store::StoreError::Conflict(
                "task source effect lease and claim limit must be positive".into(),
            ));
        }
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let now = ts::enc(c.now);
        let until = ts::enc(c.now + c.lease);
        let limit = c.limit.min(100) as i64;
        sqlx::query("UPDATE effects_queue SET state='dead',lease_token=NULL,lease_until=NULL,updated_at=?2 WHERE scope_id=?1 AND kind LIKE 'task_source.%' AND state='leased' AND lease_until<=?2 AND attempts>=max_attempts")
            .bind(in_scope).bind(&now).execute(&mut *tx).await?;
        let ids: Vec<String> = sqlx::query_scalar("SELECT q.id FROM effects_queue q JOIN task_source_effects d ON d.scope_id=?1 AND d.scope_id=q.scope_id AND d.id=q.id WHERE q.scope_id=?1 AND q.kind LIKE 'task_source.%' AND q.state IN ('pending','leased') AND q.next_attempt_at<=?2 AND (q.lease_until IS NULL OR q.lease_until<=?2) AND q.attempts<q.max_attempts AND d.completed_at IS NULL ORDER BY q.next_attempt_at,q.id LIMIT ?3")
            .bind(in_scope).bind(&now).bind(limit).fetch_all(&mut *tx).await?;
        let mut claimed = Vec::with_capacity(ids.len());
        for id in ids {
            let token = uuid::Uuid::now_v7();
            let queue = sqlx::query("UPDATE effects_queue SET state='leased',attempts=attempts+1,lease_token=?3,lease_until=?4,updated_at=?5 WHERE scope_id=?1 AND id=?2 AND kind LIKE 'task_source.%' AND state IN ('pending','leased') AND next_attempt_at<=?5 AND (lease_until IS NULL OR lease_until<=?5) AND attempts<max_attempts RETURNING attempts,lease_token,next_attempt_at,lease_until,updated_at")
                .bind(in_scope).bind(&id).bind(token.to_string()).bind(&until).bind(&now).fetch_optional(&mut *tx).await?;
            let Some(queue) = queue else { continue };
            // The queue alone schedules and fences: the domain row only carries the payload.
            let row = sqlx::query("SELECT id,source,host,external_id,effect_key,kind,payload_json,completed_at,last_error,created_at FROM task_source_effects WHERE scope_id=?1 AND id=?2 AND completed_at IS NULL")
                .bind(in_scope).bind(&id).fetch_optional(&mut *tx).await?;
            if let Some(row) = row {
                let mut effect = effect_from(&row)?;
                effect.lease_token = uuid_of::<uuid::Uuid>(queue.try_get("lease_token")?)?;
                effect.attempts = queue.try_get("attempts")?;
                effect.available_at = ts::dec(queue.try_get("next_attempt_at")?)?;
                effect.claimed_at = Some(ts::dec(queue.try_get("updated_at")?)?);
                effect.lease_until = Some(ts::dec(queue.try_get("lease_until")?)?);
                claimed.push(effect);
            } else {
                sqlx::query("UPDATE effects_queue SET state='cancelled',lease_token=NULL,lease_until=NULL,updated_at=?3 WHERE scope_id=?1 AND id=?2")
                    .bind(in_scope).bind(&id).bind(&now).execute(&mut *tx).await?;
            }
        }
        tx.commit().await?;
        Ok(claimed)
    }

    pub(super) async fn complete_task_source_effect(
        &self,
        id: uuid::Uuid,
        attempt: i64,
        lease_token: uuid::Uuid,
        now: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let n = sqlx::query("UPDATE effects_queue SET state='done',lease_token=NULL,lease_until=NULL,updated_at=?4 WHERE scope_id=?1 AND id=?2 AND lease_token=?3 AND state='leased' AND lease_until>?4 AND attempts=?5")
            .bind(self.db.scope()).bind(id.to_string()).bind(lease_token.to_string()).bind(ts::enc(now)).bind(attempt).execute(&mut *tx).await?.rows_affected();
        if n != 1 {
            tx.rollback().await?;
            return Ok(false);
        }
        let domain_n = sqlx::query("UPDATE task_source_effects SET completed_at=?3 WHERE scope_id=?1 AND id=?2 AND completed_at IS NULL")
            .bind(self.db.scope()).bind(id.to_string()).bind(ts::enc(now)).execute(&mut *tx).await?.rows_affected();
        if domain_n != 1 {
            tx.rollback().await?;
            return Ok(false);
        }
        tx.commit().await?;
        Ok(true)
    }

    pub(super) async fn retry_task_source_effect(
        &self,
        id: uuid::Uuid,
        attempt: i64,
        lease_token: uuid::Uuid,
        available_at: time::OffsetDateTime,
        last_error: &str,
        now: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let error_class = safe_error(last_error);
        let n = sqlx::query("UPDATE effects_queue SET state=CASE WHEN attempts>=max_attempts THEN 'dead' ELSE 'pending' END,next_attempt_at=?4,lease_token=NULL,lease_until=NULL,last_error_class=?5,updated_at=?6 WHERE scope_id=?1 AND id=?2 AND lease_token=?3 AND state='leased' AND lease_until>?6 AND attempts=?7")
            .bind(self.db.scope()).bind(id.to_string()).bind(lease_token.to_string()).bind(ts::enc(available_at)).bind(&error_class).bind(ts::enc(now)).bind(attempt)
            .execute(&mut *tx).await?.rows_affected();
        if n != 1 {
            tx.rollback().await?;
            return Ok(false);
        }
        let domain_n = sqlx::query("UPDATE task_source_effects SET last_error=?3 WHERE scope_id=?1 AND id=?2 AND completed_at IS NULL")
            .bind(self.db.scope()).bind(id.to_string()).bind(error_class)
            .execute(&mut *tx).await?.rows_affected();
        if domain_n != 1 {
            tx.rollback().await?;
            return Ok(false);
        }
        tx.commit().await?;
        Ok(true)
    }

    pub(super) async fn task_source_effect_health(
        &self,
        project: crate::domain::ProjectId,
        source: &str,
        host: &str,
    ) -> StoreResult<TaskSourceEffectHealth> {
        let mut conn = self.db.read().await?;
        let row = sqlx::query("SELECT (SELECT COUNT(*) FROM task_source_effects e JOIN effects_queue q ON q.scope_id=?1 AND q.scope_id=e.scope_id AND q.id=e.id JOIN external_refs r ON r.scope_id=e.scope_id AND r.source=e.source AND r.host=e.host AND r.external_id=e.external_id WHERE e.scope_id=?1 AND r.scope_id=?1 AND r.project_id=?2 AND e.source=?3 AND e.host=?4 AND q.state IN ('pending','leased')) AS pending,(SELECT e.last_error FROM task_source_effects e JOIN effects_queue q ON q.scope_id=?1 AND q.scope_id=e.scope_id AND q.id=e.id JOIN external_refs r ON r.scope_id=e.scope_id AND r.source=e.source AND r.host=e.host AND r.external_id=e.external_id WHERE e.scope_id=?1 AND r.scope_id=?1 AND r.project_id=?2 AND e.source=?3 AND e.host=?4 AND q.state IN ('pending','leased') AND e.last_error IS NOT NULL ORDER BY q.next_attempt_at DESC LIMIT 1) AS last_error,(SELECT q.next_attempt_at FROM task_source_effects e JOIN effects_queue q ON q.scope_id=?1 AND q.scope_id=e.scope_id AND q.id=e.id JOIN external_refs r ON r.scope_id=e.scope_id AND r.source=e.source AND r.host=e.host AND r.external_id=e.external_id WHERE e.scope_id=?1 AND r.scope_id=?1 AND r.project_id=?2 AND e.source=?3 AND e.host=?4 AND q.state IN ('pending','leased') AND e.last_error IS NOT NULL ORDER BY q.next_attempt_at DESC LIMIT 1) AS retry_at")
            .bind(self.db.scope()).bind(project.to_string()).bind(source).bind(host).fetch_one(&mut *conn).await?;
        let retry: Option<String> = row.try_get("retry_at")?;
        Ok(TaskSourceEffectHealth {
            pending: row.try_get("pending")?,
            last_error: row.try_get("last_error")?,
            retry_at: retry.as_deref().map(ts::dec).transpose()?,
        })
    }
}
