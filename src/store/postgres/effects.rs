use super::PostgresStore;
use super::common::begin;
use crate::store::{
    EffectClaim, EffectSettlement, NewQueuedEffect, PROJECT_CONFIG_SYNC, ProjectConfigSyncFinish,
    QueuedEffect, StoreResult,
};
use sqlx::Row;

impl PostgresStore {
    pub(super) async fn queue_project_config_sync(
        &self,
        project: crate::domain::ProjectId,
        commit: &str,
        now: time::OffsetDateTime,
    ) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        // A sync holding the row keeps it; finishing sees the new commit and reads again.
        sqlx::query("INSERT INTO effects_queue(scope_id,id,kind,effect_key,payload_ref,max_attempts,next_attempt_at,created_at,updated_at) VALUES($1,gen_random_uuid(),$2,$3,$4,10,$5,$5,$5) ON CONFLICT(scope_id,kind,effect_key) DO UPDATE SET payload_ref=excluded.payload_ref,state=CASE WHEN effects_queue.state='leased' THEN 'leased' ELSE 'pending' END,attempts=CASE WHEN effects_queue.state='leased' THEN effects_queue.attempts ELSE 0 END,next_attempt_at=CASE WHEN effects_queue.state='leased' THEN effects_queue.next_attempt_at ELSE excluded.next_attempt_at END,last_error_message=CASE WHEN effects_queue.payload_ref<>excluded.payload_ref THEN NULL ELSE effects_queue.last_error_message END,updated_at=excluded.updated_at")
            .bind(self.db.scope_id().as_uuid()).bind(PROJECT_CONFIG_SYNC)
            .bind(project.as_uuid().to_string()).bind(commit).bind(now)
            .execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn claim_project_config_syncs(
        &self,
        projects: &[crate::domain::ProjectId],
        limit: u32,
        stale_before: time::OffsetDateTime,
        until: time::OffsetDateTime,
        now: time::OffsetDateTime,
    ) -> StoreResult<Vec<QueuedEffect>> {
        let scope = self.db.scope_id().as_uuid();
        let keys: Vec<String> = projects.iter().map(|p| p.as_uuid().to_string()).collect();
        let mut tx = self.db.write().await?;
        sqlx::query("INSERT INTO effects_queue(scope_id,id,kind,effect_key,payload_ref,max_attempts,next_attempt_at,created_at,updated_at) SELECT $1,gen_random_uuid(),$2,k,'',10,$4,$4,$4 FROM unnest($3::text[]) AS k ON CONFLICT(scope_id,kind,effect_key) DO NOTHING")
            .bind(scope).bind(PROJECT_CONFIG_SYNC).bind(&keys).bind(now)
            .execute(&mut *tx).await?;
        sqlx::query("UPDATE effects_queue SET state='dead',lease_token=NULL,lease_until=NULL,updated_at=$3 WHERE scope_id=$1 AND kind=$2 AND state='leased' AND lease_until<=$3 AND attempts>=max_attempts")
            .bind(scope).bind(PROJECT_CONFIG_SYNC).bind(now).execute(&mut *tx).await?;
        let rows = sqlx::query("WITH picked AS (SELECT id FROM effects_queue WHERE scope_id=$1 AND kind=$2 AND state IN ('pending','leased') AND (next_attempt_at<=$3 OR (state='pending' AND last_error_class IS NULL AND updated_at<=$6)) AND (lease_until IS NULL OR lease_until<=$3) AND attempts<max_attempts ORDER BY next_attempt_at,id LIMIT $4 FOR UPDATE SKIP LOCKED) UPDATE effects_queue e SET state='leased',attempts=e.attempts+1,lease_token=gen_random_uuid(),lease_until=$5,next_attempt_at=$3,updated_at=$3 FROM picked WHERE e.scope_id=$1 AND e.id=picked.id RETURNING e.id,e.kind,e.effect_key,e.payload_ref,e.state,e.attempts,e.max_attempts,e.next_attempt_at,e.lease_token,e.lease_until,e.last_error_class,e.created_at,e.updated_at")
            .bind(scope).bind(PROJECT_CONFIG_SYNC).bind(now).bind(i64::from(limit)).bind(until).bind(stale_before)
            .fetch_all(&mut *tx).await?;
        let out = rows
            .iter()
            .map(effect_of)
            .collect::<StoreResult<Vec<_>>>()?;
        tx.commit().await?;
        Ok(out)
    }

    pub(super) async fn finish_project_config_sync(
        &self,
        f: &ProjectConfigSyncFinish,
    ) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        // Every right-hand side reads the row as it was, so `payload_ref<>$4` is a newer push.
        let n = sqlx::query("UPDATE effects_queue SET state=CASE WHEN payload_ref<>$4 THEN 'pending' WHEN $5::boolean AND attempts>=max_attempts THEN 'dead' ELSE 'pending' END,attempts=CASE WHEN payload_ref<>$4 OR NOT $5::boolean THEN 0 ELSE attempts END,next_attempt_at=CASE WHEN payload_ref<>$4 THEN $7 ELSE $6 END,payload_ref=CASE WHEN payload_ref=$4 THEN '' ELSE payload_ref END,last_error_class=CASE WHEN $5::boolean THEN $8 END,last_error_message=CASE WHEN payload_ref<>$4 THEN NULL WHEN $5::boolean THEN $9 ELSE NULL END,lease_token=NULL,lease_until=NULL,updated_at=$7 WHERE scope_id=$1 AND id=$2 AND lease_token=$3 AND state='leased'")
            .bind(self.db.scope_id().as_uuid()).bind(f.id).bind(f.token).bind(&f.seen).bind(f.failed)
            .bind(f.next).bind(f.now).bind(PROJECT_CONFIG_SYNC).bind(&f.error_message)
            .execute(&mut *tx).await?.rows_affected();
        tx.commit().await?;
        Ok(n == 1)
    }

    pub(super) async fn project_config_sync_error(
        &self,
        project: crate::domain::ProjectId,
    ) -> StoreResult<Option<String>> {
        Ok(sqlx::query_scalar("SELECT last_error_message FROM effects_queue WHERE scope_id=$1 AND kind=$2 AND effect_key=$3")
            .bind(self.db.scope_id().as_uuid())
            .bind(PROJECT_CONFIG_SYNC)
            .bind(project.as_uuid().to_string())
            .fetch_optional(&mut *self.db.read().await?)
            .await?
            .flatten())
    }

    pub(super) async fn enqueue_effect(&self, effect: &NewQueuedEffect) -> StoreResult<bool> {
        if effect.max_attempts <= 0 {
            return Err(crate::store::StoreError::Conflict(
                "effect max_attempts must be positive".into(),
            ));
        }
        let mut tx = self.db.write().await?;
        let n = sqlx::query("INSERT INTO effects_queue (scope_id,id,kind,effect_key,payload_ref,max_attempts,next_attempt_at,created_at,updated_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$8) ON CONFLICT (scope_id,kind,effect_key) DO NOTHING")
            .bind(self.db.scope_id().as_uuid()).bind(effect.id).bind(&effect.kind).bind(&effect.effect_key)
            .bind(&effect.payload_ref).bind(effect.max_attempts).bind(effect.next_attempt_at)
            .bind(effect.created_at).execute(&mut *tx).await?.rows_affected();
        tx.commit().await?;
        Ok(n == 1)
    }

    pub(super) async fn claim_effects(&self, claim: EffectClaim) -> StoreResult<Vec<QueuedEffect>> {
        self.claim_effects_where(None, claim).await
    }

    pub(super) async fn claim_effects_of_kind(
        &self,
        kind: &str,
        claim: EffectClaim,
    ) -> StoreResult<Vec<QueuedEffect>> {
        self.claim_effects_where(Some(kind), claim).await
    }

    async fn claim_effects_where(
        &self,
        kind: Option<&str>,
        claim: EffectClaim,
    ) -> StoreResult<Vec<QueuedEffect>> {
        if claim.lease <= time::Duration::ZERO || claim.limit == 0 {
            return Err(crate::store::StoreError::Conflict(
                "effect lease and claim limit must be positive".into(),
            ));
        }
        let mut tx = self.db.write().await?;
        sqlx::query("UPDATE effects_queue SET state='dead',lease_token=NULL,lease_until=NULL,updated_at=$2 WHERE scope_id=$1 AND state='leased' AND lease_until<=$2 AND attempts>=max_attempts AND ($3::text IS NULL OR kind=$3)")
            .bind(self.db.scope_id().as_uuid()).bind(claim.now).bind(kind).execute(&mut *tx).await?;
        let rows = sqlx::query("WITH picked AS (SELECT id FROM effects_queue WHERE scope_id=$1 AND state IN ('pending','leased') AND next_attempt_at<=$2 AND (lease_until IS NULL OR lease_until<=$2) AND attempts<max_attempts AND ($5::text IS NULL OR kind=$5) ORDER BY next_attempt_at,id LIMIT $3 FOR UPDATE SKIP LOCKED) UPDATE effects_queue e SET state='leased',attempts=e.attempts+1,lease_token=gen_random_uuid(),lease_until=$2+$4,updated_at=$2 FROM picked WHERE e.scope_id=$1 AND e.id=picked.id RETURNING e.id,e.kind,e.effect_key,e.payload_ref,e.state,e.attempts,e.max_attempts,e.next_attempt_at,e.lease_token,e.lease_until,e.last_error_class,e.created_at,e.updated_at")
            .bind(self.db.scope_id().as_uuid()).bind(claim.now).bind(i64::from(claim.limit)).bind(claim.lease).bind(kind).fetch_all(&mut *tx).await?;
        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            out.push(QueuedEffect {
                id: r.try_get("id")?,
                kind: r.try_get("kind")?,
                effect_key: r.try_get("effect_key")?,
                payload_ref: r.try_get("payload_ref")?,
                state: r.try_get("state")?,
                attempts: r.try_get("attempts")?,
                max_attempts: r.try_get("max_attempts")?,
                next_attempt_at: r.try_get("next_attempt_at")?,
                lease_token: r.try_get("lease_token")?,
                lease_until: r.try_get("lease_until")?,
                last_error_class: r.try_get("last_error_class")?,
                created_at: r.try_get("created_at")?,
                updated_at: r.try_get("updated_at")?,
            });
        }
        tx.commit().await?;
        Ok(out)
    }

    pub(super) async fn settle_effect(&self, s: &EffectSettlement) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let n = sqlx::query("UPDATE effects_queue SET state=CASE WHEN $4::timestamptz IS NULL THEN 'done' WHEN attempts>=max_attempts THEN 'dead' ELSE 'pending' END,next_attempt_at=COALESCE($4,next_attempt_at),lease_token=NULL,lease_until=NULL,last_error_class=$5,updated_at=$6 WHERE scope_id=$1 AND id=$2 AND lease_token=$3 AND state='leased' AND lease_until>$6")
            .bind(self.db.scope_id().as_uuid()).bind(s.id).bind(s.lease_token).bind(s.next_attempt_at).bind(&s.error_class).bind(s.now).execute(&mut *tx).await?.rows_affected();
        tx.commit().await?;
        Ok(n == 1)
    }

    pub(super) async fn hold_effect(&self, s: &EffectSettlement) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let n = sqlx::query("UPDATE effects_queue SET state='pending',attempts=GREATEST(0,attempts-1),next_attempt_at=COALESCE($4,next_attempt_at),lease_token=NULL,lease_until=NULL,updated_at=$5 WHERE scope_id=$1 AND id=$2 AND lease_token=$3 AND state='leased' AND lease_until>$5")
            .bind(self.db.scope_id().as_uuid()).bind(s.id).bind(s.lease_token).bind(s.next_attempt_at).bind(s.now).execute(&mut *tx).await?.rows_affected();
        tx.commit().await?;
        Ok(n == 1)
    }

    pub(super) async fn renew_effect(&self, r: crate::store::EffectRenewal) -> StoreResult<bool> {
        if r.lease_until <= r.now {
            return Err(crate::store::StoreError::Conflict(
                "effect lease must end after now".into(),
            ));
        }
        let mut tx = self.db.write().await?;
        let n = sqlx::query("UPDATE effects_queue SET lease_until=$4,updated_at=$3 WHERE scope_id=$1 AND id=$2 AND lease_token=$5 AND state='leased' AND lease_until>$3")
            .bind(self.db.scope_id().as_uuid()).bind(r.id).bind(r.now).bind(r.lease_until).bind(r.lease_token).execute(&mut *tx).await?.rows_affected();
        tx.commit().await?;
        Ok(n == 1)
    }

    pub(super) async fn retry_dead_effect(
        &self,
        id: uuid::Uuid,
        now: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let n = sqlx::query("UPDATE effects_queue q SET state='pending',attempts=0,next_attempt_at=$3,last_error_class=NULL,lease_token=NULL,lease_until=NULL,updated_at=$3 WHERE q.scope_id=$1 AND q.id=$2 AND q.state='dead' AND q.kind NOT IN ('event_sink','plan_auto') AND NOT (q.kind='engine_send' AND q.effect_key LIKE 'manual:%')")
            .bind(self.db.scope_id().as_uuid()).bind(id).bind(now).execute(&mut *tx).await?.rows_affected();
        tx.commit().await?;
        Ok(n == 1)
    }

    pub(super) async fn retry_dead_effect_audited(
        &self,
        id: uuid::Uuid,
        now: time::OffsetDateTime,
        audit: &crate::store::ExtensionAuditWrite,
    ) -> StoreResult<bool> {
        let mut tx = begin(&self.db).await?;
        let n = sqlx::query("UPDATE effects_queue q SET state='pending',attempts=0,next_attempt_at=$2,last_error_class=NULL,lease_token=NULL,lease_until=NULL,updated_at=$2 WHERE q.scope_id=axl_current_scope() AND q.id=$1 AND q.state='dead' AND q.kind NOT IN ('event_sink','plan_auto') AND NOT (q.kind='engine_send' AND q.effect_key LIKE 'manual:%')")
            .bind(id).bind(now).execute(&mut *tx).await?.rows_affected();
        if n == 1 {
            sqlx::query("INSERT INTO extension_audit(scope_id,id,project_id,registry_id,extension_name,action,outcome,actor,created_at) VALUES(axl_current_scope(),$1,$2,$3,$4,$5,$6,$7,$8)")
                .bind(audit.id).bind(audit.project_id).bind(audit.registry_id).bind(&audit.extension_name).bind(&audit.action).bind(&audit.outcome).bind(&audit.actor).bind(audit.created_at).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(n == 1)
    }

    pub(super) async fn list_stuck_effects(
        &self,
        query: crate::store::StuckEffectsQuery,
    ) -> StoreResult<Vec<QueuedEffect>> {
        let rows = sqlx::query("SELECT id,kind,effect_key,payload_ref,state,attempts,max_attempts,next_attempt_at,lease_token,lease_until,last_error_class,created_at,updated_at FROM effects_queue WHERE scope_id=$1 AND (state='dead' OR (state='pending' AND next_attempt_at<=$2) OR (state='leased' AND lease_until<=$2)) ORDER BY CASE WHEN state='dead' THEN updated_at WHEN state='leased' THEN lease_until ELSE next_attempt_at END,id LIMIT $3")
            .bind(self.db.scope_id().as_uuid()).bind(query.now).bind(i64::from(query.limit))
            .fetch_all(&mut *self.db.read().await?).await?;
        rows.into_iter()
            .map(|r| {
                Ok(QueuedEffect {
                    id: r.try_get("id")?,
                    kind: r.try_get("kind")?,
                    effect_key: r.try_get("effect_key")?,
                    payload_ref: r.try_get("payload_ref")?,
                    state: r.try_get("state")?,
                    attempts: r.try_get("attempts")?,
                    max_attempts: r.try_get("max_attempts")?,
                    next_attempt_at: r.try_get("next_attempt_at")?,
                    lease_token: r.try_get("lease_token")?,
                    lease_until: r.try_get("lease_until")?,
                    last_error_class: r.try_get("last_error_class")?,
                    created_at: r.try_get("created_at")?,
                    updated_at: r.try_get("updated_at")?,
                })
            })
            .collect()
    }
}

pub(super) fn effect_of(r: &sqlx::postgres::PgRow) -> StoreResult<QueuedEffect> {
    Ok(QueuedEffect {
        id: r.try_get("id")?,
        kind: r.try_get("kind")?,
        effect_key: r.try_get("effect_key")?,
        payload_ref: r.try_get("payload_ref")?,
        state: r.try_get("state")?,
        attempts: r.try_get("attempts")?,
        max_attempts: r.try_get("max_attempts")?,
        next_attempt_at: r.try_get("next_attempt_at")?,
        lease_token: r.try_get("lease_token")?,
        lease_until: r.try_get("lease_until")?,
        last_error_class: r.try_get("last_error_class")?,
        created_at: r.try_get("created_at")?,
        updated_at: r.try_get("updated_at")?,
    })
}
