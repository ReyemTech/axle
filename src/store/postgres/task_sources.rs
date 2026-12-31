//! Scoped persistence for configured task sources and external identities.

use sqlx::Row;
use sqlx::postgres::PgRow;
use uuid::Uuid;

use crate::domain::{ProjectId, TaskId};
use crate::store::{
    ExternalRef, NewTaskSourceEffect, StoreError, StoreResult, TaskSourceConfig, TaskSourceEffect,
    TaskSourceEffectClaim, TaskSourceEffectHealth,
};

use super::PostgresStore;

fn json_text(r: &PgRow, col: &str) -> StoreResult<String> {
    let value: serde_json::Value = r.try_get(col)?;
    Ok(value.to_string())
}

fn config_from(r: &PgRow) -> StoreResult<TaskSourceConfig> {
    Ok(TaskSourceConfig {
        project_id: ProjectId::from(r.try_get::<Uuid, _>("project_id")?),
        source: r.try_get("source")?,
        host: r.try_get("host")?,
        external_project_id: r.try_get("external_project_id")?,
        enabled: r.try_get("enabled")?,
        trigger: r.try_get("trigger")?,
        config_json: json_text(r, "config_json")?,
        updated_at: r.try_get("updated_at")?,
        standing_job_id: r
            .try_get::<Option<Uuid>, _>("standing_job_id")?
            .map(Into::into),
    })
}

fn external_ref_from(r: &PgRow) -> StoreResult<ExternalRef> {
    Ok(ExternalRef {
        source: r.try_get("source")?,
        host: r.try_get("host")?,
        external_id: r.try_get("external_id")?,
        task_id: TaskId::from(r.try_get::<Uuid, _>("task_id")?),
        project_id: ProjectId::from(r.try_get::<Uuid, _>("project_id")?),
        canonical_url: r.try_get("canonical_url")?,
        metadata_json: json_text(r, "metadata_json")?,
        created_at: r.try_get("created_at")?,
        updated_at: r.try_get("updated_at")?,
    })
}

fn json_value(s: &str, name: &str) -> StoreResult<serde_json::Value> {
    serde_json::from_str(s).map_err(|e| StoreError::Corrupt(format!("{name}: {e}")))
}

fn effect_from(r: &PgRow) -> StoreResult<TaskSourceEffect> {
    Ok(TaskSourceEffect {
        id: r.try_get("id")?,
        lease_token: r.try_get("lease_token")?,
        source: r.try_get("source")?,
        host: r.try_get("host")?,
        external_id: r.try_get("external_id")?,
        effect_key: r.try_get("effect_key")?,
        kind: r.try_get("kind")?,
        payload_json: json_text(r, "payload_json")?,
        attempts: r.try_get("attempts")?,
        available_at: r.try_get("available_at")?,
        claimed_at: r.try_get("claimed_at")?,
        lease_until: r.try_get("lease_until")?,
        completed_at: r.try_get("completed_at")?,
        last_error: r.try_get("last_error")?,
        created_at: r.try_get("created_at")?,
    })
}

// The queue alone schedules and fences: the domain row is only read for the payload.
const CLAIM_EFFECTS_SQL: &str = "WITH ready AS (SELECT q.id FROM effects_queue q JOIN task_source_effects d ON d.scope_id=q.scope_id AND d.id=q.id WHERE q.scope_id=$1 AND d.scope_id=$1 AND q.kind LIKE 'task_source.%' AND q.state IN ('pending','leased') AND q.next_attempt_at<=$2 AND (q.lease_until IS NULL OR q.lease_until<=$2) AND q.attempts<q.max_attempts AND d.completed_at IS NULL ORDER BY q.next_attempt_at,q.id LIMIT $3 FOR UPDATE OF q SKIP LOCKED), leased AS (UPDATE effects_queue q SET state='leased',attempts=q.attempts+1,lease_token=gen_random_uuid(),lease_until=$4,updated_at=$2 FROM ready WHERE q.scope_id=$1 AND q.id=ready.id AND q.state IN ('pending','leased') AND (q.lease_until IS NULL OR q.lease_until<=$2) AND q.attempts<q.max_attempts RETURNING q.id,q.attempts,q.lease_token,q.next_attempt_at,q.lease_until,q.updated_at) SELECT e.id,e.source,e.host,e.external_id,e.effect_key,e.kind,e.payload_json,leased.attempts,leased.next_attempt_at AS available_at,leased.updated_at AS claimed_at,leased.lease_until,e.completed_at,e.last_error,e.created_at,leased.lease_token FROM task_source_effects e JOIN leased ON leased.id=e.id WHERE e.scope_id=$1 AND e.completed_at IS NULL ORDER BY leased.next_attempt_at,leased.id";

/// Enqueues a just-inserted task-source effect, so scheduling never depends on the legacy
/// mirror trigger (which still fires during the rollout; `ON CONFLICT` makes one a no-op).
pub(super) async fn enqueue_task_source_queue(
    conn: &mut sqlx::PgConnection,
    id: Uuid,
    kind: &str,
    effect_key: &str,
    available_at: time::OffsetDateTime,
    created_at: time::OffsetDateTime,
) -> StoreResult<()> {
    sqlx::query("INSERT INTO effects_queue (scope_id,id,kind,effect_key,payload_ref,max_attempts,next_attempt_at,created_at,updated_at) VALUES (axl_current_scope(),$1,'task_source.' || $2,$3,'task_source_effect:' || $1::text,8,$4,$5,$5) ON CONFLICT DO NOTHING")
        .bind(id).bind(kind).bind(effect_key).bind(available_at).bind(created_at)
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

impl PostgresStore {
    pub(super) async fn set_task_source_config(&self, c: &TaskSourceConfig) -> StoreResult<()> {
        let scope = self.db.scope_id().as_uuid();
        let mut tx = self.db.write().await?;
        sqlx::query("INSERT INTO project_task_sources (scope_id, project_id, source, host, external_project_id, enabled, trigger, config_json, updated_at, standing_job_id) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10) ON CONFLICT(scope_id,project_id,source,host) DO UPDATE SET external_project_id=excluded.external_project_id, enabled=excluded.enabled, trigger=excluded.trigger, config_json=excluded.config_json, updated_at=excluded.updated_at, standing_job_id=excluded.standing_job_id")
            .bind(scope).bind(c.project_id.as_uuid()).bind(&c.source).bind(&c.host)
            .bind(&c.external_project_id).bind(c.enabled).bind(&c.trigger)
            .bind(json_value(&c.config_json, "config_json")?).bind(c.updated_at)
            .bind(c.standing_job_id.map(|j| j.as_uuid()))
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
        let row = sqlx::query("SELECT project_id,source,host,external_project_id,enabled,trigger,config_json,updated_at,standing_job_id FROM project_task_sources WHERE scope_id=$1 AND project_id=$2 AND source=$3 AND host=$4")
            .bind(self.db.scope_id().as_uuid()).bind(project.as_uuid()).bind(source).bind(host)
            .fetch_optional(&mut *conn).await?;
        row.as_ref().map(config_from).transpose()
    }

    pub(super) async fn list_task_source_configs(
        &self,
        source: &str,
        host: &str,
    ) -> StoreResult<Vec<TaskSourceConfig>> {
        let mut conn = self.db.read().await?;
        let rows = sqlx::query("SELECT project_id,source,host,external_project_id,enabled,trigger,config_json,updated_at,standing_job_id FROM project_task_sources WHERE scope_id=$1 AND source=$2 AND host=$3 ORDER BY project_id")
            .bind(self.db.scope_id().as_uuid()).bind(source).bind(host)
            .fetch_all(&mut *conn).await?;
        rows.iter().map(config_from).collect()
    }

    pub(super) async fn list_all_task_source_configs(&self) -> StoreResult<Vec<TaskSourceConfig>> {
        let mut conn = self.db.read().await?;
        let rows = sqlx::query("SELECT project_id, source, host, external_project_id, enabled, trigger, config_json, updated_at, standing_job_id FROM project_task_sources WHERE scope_id = axl_current_scope() ORDER BY project_id, source, host")
            .fetch_all(&mut *conn).await?;
        rows.iter().map(config_from).collect()
    }

    pub(super) async fn insert_external_ref(&self, r: &ExternalRef) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let result = sqlx::query("INSERT INTO external_refs (scope_id,source,host,external_id,task_id,project_id,canonical_url,metadata_json,created_at,updated_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10) ON CONFLICT(scope_id,source,host,external_id) DO NOTHING")
            .bind(self.db.scope_id().as_uuid()).bind(&r.source).bind(&r.host).bind(&r.external_id)
            .bind(r.task_id.as_uuid()).bind(r.project_id.as_uuid()).bind(&r.canonical_url)
            .bind(json_value(&r.metadata_json, "metadata_json")?).bind(r.created_at).bind(r.updated_at)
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
        let row = sqlx::query("SELECT source,host,external_id,task_id,project_id,canonical_url,metadata_json,created_at,updated_at FROM external_refs WHERE scope_id=$1 AND source=$2 AND host=$3 AND external_id=$4")
            .bind(self.db.scope_id().as_uuid()).bind(source).bind(host).bind(external_id)
            .fetch_optional(&mut *conn).await?;
        row.as_ref().map(external_ref_from).transpose()
    }

    pub(super) async fn latest_external_ref(
        &self,
        source: &str,
        host: &str,
    ) -> StoreResult<Option<ExternalRef>> {
        let mut conn = self.db.read().await?;
        let row = sqlx::query("SELECT source,host,external_id,task_id,project_id,canonical_url,metadata_json,created_at,updated_at FROM external_refs WHERE scope_id=$1 AND source=$2 AND host=$3 ORDER BY created_at DESC, external_id DESC LIMIT 1")
            .bind(self.db.scope_id().as_uuid()).bind(source).bind(host)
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
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM external_refs WHERE scope_id=$1 AND source=$2 AND project_id=$3 AND created_at >= $4")
            .bind(self.db.scope_id().as_uuid()).bind(source).bind(project.as_uuid()).bind(since)
            .fetch_one(&mut *conn).await?;
        Ok(u32::try_from(n).unwrap_or(u32::MAX))
    }

    pub(super) async fn list_external_refs_for_task(
        &self,
        task: TaskId,
    ) -> StoreResult<Vec<ExternalRef>> {
        let mut conn = self.db.read().await?;
        let rows = sqlx::query("SELECT source,host,external_id,task_id,project_id,canonical_url,metadata_json,created_at,updated_at FROM external_refs WHERE task_id=$1 ORDER BY source,host,external_id")
            .bind(task.as_uuid()).fetch_all(&mut *conn).await?;
        rows.iter().map(external_ref_from).collect()
    }

    pub(super) async fn list_external_refs_for_tasks(
        &self,
        tasks: &[TaskId],
    ) -> StoreResult<Vec<ExternalRef>> {
        if tasks.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<Uuid> = tasks.iter().map(|id| id.as_uuid()).collect();
        let mut conn = self.db.read().await?;
        let rows = sqlx::query("SELECT source,host,external_id,task_id,project_id,canonical_url,metadata_json,created_at,updated_at FROM external_refs WHERE task_id=ANY($1) ORDER BY task_id,source,host")
            .bind(ids).fetch_all(&mut *conn).await?;
        rows.iter().map(external_ref_from).collect()
    }

    pub(super) async fn enqueue_task_source_effect(
        &self,
        e: &NewTaskSourceEffect,
    ) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let n = sqlx::query("INSERT INTO task_source_effects (scope_id,id,source,host,external_id,effect_key,kind,payload_json,available_at,created_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10) ON CONFLICT (scope_id,effect_key) DO NOTHING")
            .bind(self.db.scope_id().as_uuid()).bind(e.id).bind(&e.source).bind(&e.host).bind(&e.external_id)
            .bind(&e.effect_key).bind(&e.kind).bind(json_value(&e.payload_json, "payload_json")?)
            .bind(e.available_at).bind(e.created_at).execute(&mut *tx).await?.rows_affected();
        if n == 1 {
            enqueue_task_source_queue(
                &mut tx,
                e.id,
                &e.kind,
                &e.effect_key,
                e.available_at,
                e.created_at,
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
            return Err(StoreError::Conflict(
                "task source effect lease and claim limit must be positive".into(),
            ));
        }
        let mut tx = self.db.write().await?;
        let limit = c.limit.min(100) as i64;
        sqlx::query("UPDATE effects_queue SET state='dead',lease_token=NULL,lease_until=NULL,updated_at=$2 WHERE scope_id=$1 AND kind LIKE 'task_source.%' AND state='leased' AND lease_until<=$2 AND attempts>=max_attempts")
            .bind(self.db.scope_id().as_uuid()).bind(c.now).execute(&mut *tx).await?;
        let rows = sqlx::query(CLAIM_EFFECTS_SQL)
            .bind(self.db.scope_id().as_uuid())
            .bind(c.now)
            .bind(limit)
            .bind(c.now + c.lease)
            .fetch_all(&mut *tx)
            .await?;
        let effects = rows
            .iter()
            .map(effect_from)
            .collect::<StoreResult<Vec<_>>>()?;
        tx.commit().await?;
        Ok(effects)
    }

    pub(super) async fn complete_task_source_effect(
        &self,
        id: Uuid,
        attempt: i64,
        lease_token: Uuid,
        now: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let n = sqlx::query("UPDATE effects_queue SET state='done',lease_token=NULL,lease_until=NULL,updated_at=$4 WHERE scope_id=$1 AND id=$2 AND lease_token=$3 AND state='leased' AND lease_until>$4 AND attempts=$5")
            .bind(self.db.scope_id().as_uuid()).bind(id).bind(lease_token).bind(now).bind(attempt).execute(&mut *tx).await?.rows_affected();
        if n != 1 {
            tx.rollback().await?;
            return Ok(false);
        }
        let domain_n = sqlx::query("UPDATE task_source_effects SET completed_at=$3 WHERE scope_id=$1 AND id=$2 AND completed_at IS NULL")
            .bind(self.db.scope_id().as_uuid()).bind(id).bind(now).execute(&mut *tx).await?.rows_affected();
        if domain_n != 1 {
            tx.rollback().await?;
            return Ok(false);
        }
        tx.commit().await?;
        Ok(true)
    }

    pub(super) async fn retry_task_source_effect(
        &self,
        id: Uuid,
        attempt: i64,
        lease_token: Uuid,
        available_at: time::OffsetDateTime,
        last_error: &str,
        now: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let error_class = safe_error(last_error);
        let n = sqlx::query("UPDATE effects_queue SET state=CASE WHEN attempts>=max_attempts THEN 'dead' ELSE 'pending' END,next_attempt_at=$4,lease_token=NULL,lease_until=NULL,last_error_class=$5,updated_at=$6 WHERE scope_id=$1 AND id=$2 AND lease_token=$3 AND state='leased' AND lease_until>$6 AND attempts=$7")
            .bind(self.db.scope_id().as_uuid()).bind(id).bind(lease_token).bind(available_at).bind(&error_class).bind(now).bind(attempt)
            .execute(&mut *tx).await?.rows_affected();
        if n != 1 {
            tx.rollback().await?;
            return Ok(false);
        }
        let domain_n = sqlx::query("UPDATE task_source_effects SET last_error=$3 WHERE scope_id=$1 AND id=$2 AND completed_at IS NULL")
            .bind(self.db.scope_id().as_uuid()).bind(id).bind(error_class)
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
        project: ProjectId,
        source: &str,
        host: &str,
    ) -> StoreResult<TaskSourceEffectHealth> {
        let mut conn = self.db.read().await?;
        let row = sqlx::query("SELECT (SELECT COUNT(*) FROM task_source_effects e JOIN effects_queue q USING(scope_id,id) JOIN external_refs r USING(scope_id,source,host,external_id) WHERE r.project_id=$1 AND e.source=$2 AND e.host=$3 AND q.state IN ('pending','leased')) AS pending,(SELECT e.last_error FROM task_source_effects e JOIN effects_queue q USING(scope_id,id) JOIN external_refs r USING(scope_id,source,host,external_id) WHERE r.project_id=$1 AND e.source=$2 AND e.host=$3 AND q.state IN ('pending','leased') AND e.last_error IS NOT NULL ORDER BY q.next_attempt_at DESC LIMIT 1) AS last_error,(SELECT q.next_attempt_at FROM task_source_effects e JOIN effects_queue q USING(scope_id,id) JOIN external_refs r USING(scope_id,source,host,external_id) WHERE r.project_id=$1 AND e.source=$2 AND e.host=$3 AND q.state IN ('pending','leased') AND e.last_error IS NOT NULL ORDER BY q.next_attempt_at DESC LIMIT 1) AS retry_at")
            .bind(project.as_uuid()).bind(source).bind(host).fetch_one(&mut *conn).await?;
        Ok(TaskSourceEffectHealth {
            pending: row.try_get("pending")?,
            last_error: row.try_get("last_error")?,
            retry_at: row.try_get("retry_at")?,
        })
    }
}
