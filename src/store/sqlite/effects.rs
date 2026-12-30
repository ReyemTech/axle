use super::{SqliteStore, common::ts};
use crate::store::{
    EffectClaim, EffectSettlement, NewQueuedEffect, PROJECT_CONFIG_SYNC, ProjectConfigSyncFinish,
    QueuedEffect, StoreResult,
};
use sqlx::Row;

impl SqliteStore {
    pub(super) async fn enqueue_effect(&self, effect: &NewQueuedEffect) -> StoreResult<bool> {
        if effect.max_attempts <= 0 {
            return Err(crate::store::StoreError::Conflict(
                "effect max_attempts must be positive".into(),
            ));
        }
        let mut tx = self.db.write().await?;
        let n = sqlx::query("INSERT OR IGNORE INTO effects_queue (scope_id,id,kind,effect_key,payload_ref,max_attempts,next_attempt_at,created_at,updated_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?8)")
            .bind(self.db.scope()).bind(effect.id.to_string()).bind(&effect.kind).bind(&effect.effect_key)
            .bind(&effect.payload_ref).bind(effect.max_attempts).bind(ts::enc(effect.next_attempt_at))
            .bind(ts::enc(effect.created_at)).execute(&mut *tx).await?.rows_affected();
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
        sqlx::query("UPDATE effects_queue SET state='dead',lease_token=NULL,lease_until=NULL,updated_at=?2 WHERE scope_id = ?1 AND state='leased' AND lease_until<=?2 AND attempts>=max_attempts AND (?3 IS NULL OR kind=?3)")
            .bind(self.db.scope()).bind(ts::enc(claim.now)).bind(kind).execute(&mut *tx).await?;
        let ids: Vec<String> = sqlx::query_scalar("SELECT id FROM effects_queue WHERE scope_id = ?1 AND state IN ('pending','leased') AND next_attempt_at<=?2 AND (lease_until IS NULL OR lease_until<=?2) AND attempts<max_attempts AND (?4 IS NULL OR kind=?4) ORDER BY next_attempt_at,id LIMIT ?3")
            .bind(self.db.scope()).bind(ts::enc(claim.now)).bind(i64::from(claim.limit)).bind(kind).fetch_all(&mut *tx).await?;
        let mut effects = Vec::with_capacity(ids.len());
        for id in ids {
            let token = uuid::Uuid::now_v7();
            if let Some(row) = sqlx::query("UPDATE effects_queue SET state='leased',attempts=attempts+1,lease_token=?3,lease_until=?4,updated_at=?5 WHERE scope_id = ?1 AND id=?2 AND (lease_until IS NULL OR lease_until<=?5) AND attempts<max_attempts RETURNING id,kind,effect_key,payload_ref,state,attempts,max_attempts,next_attempt_at,lease_token,lease_until,last_error_class,created_at,updated_at")
                .bind(self.db.scope()).bind(&id).bind(token.to_string()).bind(ts::enc(claim.now + claim.lease)).bind(ts::enc(claim.now)).fetch_optional(&mut *tx).await? {
                let optional_ts = |name: &str| -> StoreResult<Option<time::OffsetDateTime>> { row.try_get::<Option<String>,_>(name)?.as_deref().map(ts::dec).transpose() };
                let parse_id = |value: String| uuid::Uuid::parse_str(&value).map_err(|e| crate::store::StoreError::Corrupt(e.to_string()));
                effects.push(QueuedEffect {
                    id: parse_id(row.try_get("id")?)?, kind: row.try_get("kind")?, effect_key: row.try_get("effect_key")?, payload_ref: row.try_get("payload_ref")?, state: row.try_get("state")?, attempts: row.try_get("attempts")?, max_attempts: row.try_get("max_attempts")?, next_attempt_at: ts::dec(row.try_get("next_attempt_at")?)?,
                    lease_token: row.try_get::<Option<String>,_>("lease_token")?.map(parse_id).transpose()?, lease_until: optional_ts("lease_until")?, last_error_class: row.try_get("last_error_class")?, created_at: ts::dec(row.try_get("created_at")?)?, updated_at: ts::dec(row.try_get("updated_at")?)?,
                });
            }
        }
        tx.commit().await?;
        Ok(effects)
    }

    pub(super) async fn settle_effect(&self, s: &EffectSettlement) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let next = s.next_attempt_at.map(ts::enc);
        let n = sqlx::query("UPDATE effects_queue SET state=CASE WHEN ?4 IS NULL THEN 'done' WHEN attempts>=max_attempts THEN 'dead' ELSE 'pending' END,next_attempt_at=COALESCE(?4,next_attempt_at),lease_token=NULL,lease_until=NULL,last_error_class=?5,updated_at=?6 WHERE scope_id = ?1 AND id=?2 AND lease_token=?3 AND state='leased' AND lease_until>?6")
            .bind(self.db.scope()).bind(s.id.to_string()).bind(s.lease_token.to_string()).bind(next).bind(&s.error_class).bind(ts::enc(s.now)).execute(&mut *tx).await?.rows_affected();
        tx.commit().await?;
        Ok(n == 1)
    }

    pub(super) async fn hold_effect(&self, s: &EffectSettlement) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let n = sqlx::query("UPDATE effects_queue SET state='pending',attempts=MAX(0,attempts-1),next_attempt_at=COALESCE(?4,next_attempt_at),lease_token=NULL,lease_until=NULL,updated_at=?5 WHERE scope_id = ?1 AND id=?2 AND lease_token=?3 AND state='leased' AND lease_until>?5")
            .bind(self.db.scope()).bind(s.id.to_string()).bind(s.lease_token.to_string()).bind(s.next_attempt_at.map(ts::enc)).bind(ts::enc(s.now)).execute(&mut *tx).await?.rows_affected();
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
        let n = sqlx::query("UPDATE effects_queue SET lease_until=?4,updated_at=?3 WHERE scope_id = ?1 AND id=?2 AND lease_token=?5 AND state='leased' AND lease_until>?3")
            .bind(self.db.scope()).bind(r.id.to_string()).bind(ts::enc(r.now)).bind(ts::enc(r.lease_until)).bind(r.lease_token.to_string()).execute(&mut *tx).await?.rows_affected();
        tx.commit().await?;
        Ok(n == 1)
    }

    pub(super) async fn retry_dead_effect(
        &self,
        id: uuid::Uuid,
        now: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let n = sqlx::query("UPDATE effects_queue SET state='pending',attempts=0,next_attempt_at=?3,last_error_class=NULL,lease_token=NULL,lease_until=NULL,updated_at=?3 WHERE scope_id = ?1 AND id=?2 AND state='dead' AND kind NOT IN ('event_sink','plan_auto') AND NOT (kind='engine_send' AND effect_key GLOB 'manual:*')")
            .bind(self.db.scope()).bind(id.to_string()).bind(ts::enc(now)).execute(&mut *tx).await?.rows_affected();
        tx.commit().await?;
        Ok(n == 1)
    }

    pub(super) async fn retry_dead_effect_audited(
        &self,
        id: uuid::Uuid,
        now: time::OffsetDateTime,
        audit: &crate::store::ExtensionAuditWrite,
    ) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let n = sqlx::query("UPDATE effects_queue SET state='pending',attempts=0,next_attempt_at=?3,last_error_class=NULL,lease_token=NULL,lease_until=NULL,updated_at=?3 WHERE scope_id = ?1 AND id=?2 AND state='dead' AND kind NOT IN ('event_sink','plan_auto') AND NOT (kind='engine_send' AND effect_key GLOB 'manual:*')")
            .bind(self.db.scope()).bind(id.to_string()).bind(ts::enc(now)).execute(&mut *tx).await?.rows_affected();
        if n == 1 {
            sqlx::query("INSERT INTO extension_audit(scope_id,id,project_id,registry_id,extension_name,action,outcome,actor,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)")
                .bind(self.db.scope()).bind(audit.id.to_string()).bind(audit.project_id.map(|v|v.to_string())).bind(audit.registry_id.map(|v|v.to_string())).bind(&audit.extension_name).bind(&audit.action).bind(&audit.outcome).bind(&audit.actor).bind(ts::enc(audit.created_at)).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(n == 1)
    }

    pub(super) async fn list_stuck_effects(
        &self,
        query: crate::store::StuckEffectsQuery,
    ) -> StoreResult<Vec<QueuedEffect>> {
        let rows = sqlx::query("SELECT id,kind,effect_key,payload_ref,state,attempts,max_attempts,next_attempt_at,lease_token,lease_until,last_error_class,created_at,updated_at FROM effects_queue WHERE scope_id = ?1 AND (state='dead' OR (state='pending' AND next_attempt_at<=?2) OR (state='leased' AND lease_until<=?2)) ORDER BY CASE WHEN state='dead' THEN updated_at WHEN state='leased' THEN lease_until ELSE next_attempt_at END,id LIMIT ?3")
            .bind(self.db.scope()).bind(ts::enc(query.now)).bind(i64::from(query.limit))
            .fetch_all(&mut *self.db.read().await?).await?;
        rows.iter().map(effect_of).collect()
    }

    pub(super) async fn queue_project_config_sync(
        &self,
        project: crate::domain::ProjectId,
        commit: &str,
        now: time::OffsetDateTime,
    ) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        // A sync holding the row keeps it; finishing sees the new commit and reads again.
        sqlx::query("INSERT INTO effects_queue(scope_id,id,kind,effect_key,payload_ref,max_attempts,next_attempt_at,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,10,?6,?6,?6) ON CONFLICT(scope_id,kind,effect_key) DO UPDATE SET payload_ref=excluded.payload_ref,state=CASE WHEN effects_queue.state='leased' THEN 'leased' ELSE 'pending' END,attempts=CASE WHEN effects_queue.state='leased' THEN effects_queue.attempts ELSE 0 END,next_attempt_at=CASE WHEN effects_queue.state='leased' THEN effects_queue.next_attempt_at ELSE excluded.next_attempt_at END,last_error_message=CASE WHEN effects_queue.payload_ref<>excluded.payload_ref THEN NULL ELSE effects_queue.last_error_message END,updated_at=excluded.updated_at")
            .bind(self.db.scope()).bind(uuid::Uuid::new_v4().to_string()).bind(PROJECT_CONFIG_SYNC)
            .bind(project.as_uuid().to_string()).bind(commit).bind(ts::enc(now))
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
        let mut tx = self.db.write().await?;
        for p in projects {
            sqlx::query("INSERT OR IGNORE INTO effects_queue(scope_id,id,kind,effect_key,payload_ref,max_attempts,next_attempt_at,created_at,updated_at) VALUES(?1,?2,?3,?4,'',10,?5,?5,?5)")
                .bind(self.db.scope()).bind(uuid::Uuid::new_v4().to_string()).bind(PROJECT_CONFIG_SYNC)
                .bind(p.as_uuid().to_string()).bind(ts::enc(now))
                .execute(&mut *tx).await?;
        }
        sqlx::query("UPDATE effects_queue SET state='dead',lease_token=NULL,lease_until=NULL,updated_at=?3 WHERE scope_id = ?1 AND kind=?2 AND state='leased' AND lease_until<=?3 AND attempts>=max_attempts")
            .bind(self.db.scope()).bind(PROJECT_CONFIG_SYNC).bind(ts::enc(now)).execute(&mut *tx).await?;
        let ids: Vec<String> = sqlx::query_scalar("SELECT id FROM effects_queue WHERE scope_id = ?1 AND kind=?2 AND state IN ('pending','leased') AND (next_attempt_at<=?3 OR (state='pending' AND last_error_class IS NULL AND updated_at<=?5)) AND (lease_until IS NULL OR lease_until<=?3) AND attempts<max_attempts ORDER BY next_attempt_at,id LIMIT ?4")
            .bind(self.db.scope()).bind(PROJECT_CONFIG_SYNC).bind(ts::enc(now)).bind(i64::from(limit)).bind(ts::enc(stale_before))
            .fetch_all(&mut *tx).await?;
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            let row = sqlx::query("UPDATE effects_queue SET state='leased',attempts=attempts+1,lease_token=?3,lease_until=?4,next_attempt_at=?5,updated_at=?5 WHERE scope_id = ?1 AND id=?2 RETURNING id,kind,effect_key,payload_ref,state,attempts,max_attempts,next_attempt_at,lease_token,lease_until,last_error_class,created_at,updated_at")
                .bind(self.db.scope()).bind(&id).bind(uuid::Uuid::new_v4().to_string()).bind(ts::enc(until)).bind(ts::enc(now))
                .fetch_one(&mut *tx).await?;
            out.push(effect_of(&row)?);
        }
        tx.commit().await?;
        Ok(out)
    }

    pub(super) async fn finish_project_config_sync(
        &self,
        f: &ProjectConfigSyncFinish,
    ) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        // Every right-hand side reads the row as it was, so `payload_ref<>?4` is a newer push.
        let n = sqlx::query("UPDATE effects_queue SET state=CASE WHEN payload_ref<>?4 THEN 'pending' WHEN ?5 AND attempts>=max_attempts THEN 'dead' ELSE 'pending' END,attempts=CASE WHEN payload_ref<>?4 OR NOT ?5 THEN 0 ELSE attempts END,next_attempt_at=CASE WHEN payload_ref<>?4 THEN ?7 ELSE ?6 END,payload_ref=CASE WHEN payload_ref=?4 THEN '' ELSE payload_ref END,last_error_class=CASE WHEN ?5 THEN ?8 END,last_error_message=CASE WHEN payload_ref<>?4 THEN NULL WHEN ?5 THEN ?9 ELSE NULL END,lease_token=NULL,lease_until=NULL,updated_at=?7 WHERE scope_id = ?1 AND id=?2 AND lease_token=?3 AND state='leased'")
            .bind(self.db.scope()).bind(f.id.to_string()).bind(f.token.to_string()).bind(&f.seen).bind(f.failed)
            .bind(ts::enc(f.next)).bind(ts::enc(f.now)).bind(PROJECT_CONFIG_SYNC)
            .bind(&f.error_message)
            .execute(&mut *tx).await?.rows_affected();
        tx.commit().await?;
        Ok(n == 1)
    }

    pub(super) async fn project_config_sync_error(
        &self,
        project: crate::domain::ProjectId,
    ) -> StoreResult<Option<String>> {
        Ok(sqlx::query_scalar("SELECT last_error_message FROM effects_queue WHERE scope_id=?1 AND kind=?2 AND effect_key=?3")
            .bind(self.db.scope())
            .bind(PROJECT_CONFIG_SYNC)
            .bind(project.as_uuid().to_string())
            .fetch_optional(&mut *self.db.read().await?)
            .await?
            .flatten())
    }
}

pub(super) fn effect_of(row: &sqlx::sqlite::SqliteRow) -> StoreResult<QueuedEffect> {
    let parse_id = |value: String| {
        uuid::Uuid::parse_str(&value)
            .map_err(|error| crate::store::StoreError::Corrupt(error.to_string()))
    };
    Ok(QueuedEffect {
        id: parse_id(row.try_get("id")?)?,
        kind: row.try_get("kind")?,
        effect_key: row.try_get("effect_key")?,
        payload_ref: row.try_get("payload_ref")?,
        state: row.try_get("state")?,
        attempts: row.try_get("attempts")?,
        max_attempts: row.try_get("max_attempts")?,
        next_attempt_at: ts::dec(row.try_get("next_attempt_at")?)?,
        lease_token: row
            .try_get::<Option<String>, _>("lease_token")?
            .map(parse_id)
            .transpose()?,
        lease_until: row
            .try_get::<Option<String>, _>("lease_until")?
            .as_deref()
            .map(ts::dec)
            .transpose()?,
        last_error_class: row.try_get("last_error_class")?,
        created_at: ts::dec(row.try_get("created_at")?)?,
        updated_at: ts::dec(row.try_get("updated_at")?)?,
    })
}
