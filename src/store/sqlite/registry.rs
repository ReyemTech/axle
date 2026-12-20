use super::SqliteStore;
use super::common::ts;
use crate::store::*;
use uuid::Uuid;

impl SqliteStore {
    pub(super) async fn put_config_snapshot(
        &self,
        x: &ConfigSnapshotWrite,
    ) -> StoreResult<ConfigSnapshot> {
        let mut tx = self.db.write().await?;
        sqlx::query("INSERT INTO config_snapshots(scope_id,id,project_id,source_id,commit_sha,path,blob_sha,parsed_json,errors,state,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)")
            .bind(self.db.scope()).bind(x.id.to_string()).bind(x.project_id.map(|v| v.to_string())).bind(x.source_id.map(|v| v.to_string()))
            .bind(&x.commit_sha).bind(&x.path).bind(&x.blob_sha).bind(x.parsed_json.as_ref().map(serde_json::Value::to_string))
            .bind(x.errors.to_string()).bind(&x.state).bind(ts::enc(x.created_at)).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(ConfigSnapshot {
            id: x.id,
            project_id: x.project_id,
            source_id: x.source_id,
            commit_sha: x.commit_sha.clone(),
            path: x.path.clone(),
            blob_sha: x.blob_sha.clone(),
            parsed_json: x.parsed_json.clone(),
            errors: x.errors.clone(),
            state: x.state.clone(),
            created_at: x.created_at,
        })
    }
    pub(super) async fn put_config_blob(&self, x: &ConfigBlobWrite) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        sqlx::query("INSERT OR IGNORE INTO config_blobs(scope_id,sha,content,size,created_at) VALUES(?1,?2,?3,?4,?5)")
            .bind(self.db.scope()).bind(&x.sha).bind(&x.content).bind(x.content.len() as i64).bind(ts::enc(x.created_at)).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
    pub(super) async fn put_snapshot_file(&self, x: &SnapshotFileWrite) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        sqlx::query("INSERT INTO snapshot_files(scope_id,snapshot_id,path,blob_sha) VALUES(?1,?2,?3,?4) ON CONFLICT(scope_id,snapshot_id,path) DO NOTHING")
            .bind(self.db.scope()).bind(x.snapshot_id.to_string()).bind(&x.path).bind(&x.blob_sha).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
    pub(super) async fn create_pending_change(
        &self,
        x: &PendingChangeWrite,
    ) -> StoreResult<PendingChange> {
        let mut tx = self.db.write().await?;
        sqlx::query("INSERT INTO pending_changes(scope_id,id,kind,subject,from_value,to_value,snapshot_id,state,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7,'open',?8)")
            .bind(self.db.scope()).bind(x.id.to_string()).bind(&x.kind).bind(&x.subject).bind(x.from_value.as_ref().map(serde_json::Value::to_string)).bind(x.to_value.as_ref().map(|v|v.to_string())).bind(x.snapshot_id.map(|v| v.to_string())).bind(ts::enc(x.created_at)).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(PendingChange {
            id: x.id,
            kind: x.kind.clone(),
            subject: x.subject.clone(),
            from_value: x.from_value.clone(),
            to_value: x.to_value.clone(),
            snapshot_id: x.snapshot_id,
            state: "open".into(),
            decided_by: None,
            decided_at: None,
            created_at: x.created_at,
        })
    }
    pub(super) async fn decide_pending_change(
        &self,
        id: Uuid,
        state: &str,
        actor: &str,
        now: time::OffsetDateTime,
    ) -> StoreResult<PendingChange> {
        let mut tx = self.db.write().await?;
        let r = sqlx::query("UPDATE pending_changes SET state=?2,decided_by=?3,decided_at=?4 WHERE scope_id = ?1 AND id=?5 AND state='open' AND ?2 IN ('approved','rejected','superseded') RETURNING kind,subject,from_value,to_value,snapshot_id,state,decided_by,decided_at,created_at")
            .bind(self.db.scope()).bind(state).bind(actor).bind(ts::enc(now)).bind(id.to_string()).fetch_optional(&mut *tx).await?.ok_or(StoreError::NotFound("pending change"))?;
        tx.commit().await?;
        use sqlx::Row;
        Ok(PendingChange {
            id,
            kind: r.try_get("kind")?,
            subject: r.try_get("subject")?,
            from_value: r
                .try_get::<Option<String>, _>("from_value")?
                .map(|s| serde_json::from_str(&s))
                .transpose()
                .map_err(|e| StoreError::Corrupt(e.to_string()))?,
            to_value: r
                .try_get::<Option<String>, _>("to_value")?
                .map(|s| serde_json::from_str(&s))
                .transpose()
                .map_err(|e| StoreError::Corrupt(e.to_string()))?,
            snapshot_id: r
                .try_get::<Option<String>, _>("snapshot_id")?
                .map(|s| Uuid::parse_str(&s).map_err(|e| StoreError::Corrupt(e.to_string())))
                .transpose()?,
            state: r.try_get("state")?,
            decided_by: r.try_get("decided_by")?,
            decided_at: r
                .try_get::<Option<String>, _>("decided_at")?
                .map(|s| ts::dec(&s))
                .transpose()?,
            created_at: ts::dec(r.try_get("created_at")?)?,
        })
    }
    pub(super) async fn put_extension_registry(
        &self,
        x: &ExtensionRegistryWrite,
    ) -> StoreResult<ExtensionRegistry> {
        let mut tx = self.db.write().await?;
        let now = ts::enc(x.now);
        let row = sqlx::query("INSERT INTO extension_registries(scope_id,id,forge,host,repo,commit_sha,state,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9) ON CONFLICT(scope_id,forge,host,repo) DO UPDATE SET commit_sha=excluded.commit_sha,state=excluded.state,updated_at=excluded.updated_at RETURNING id,created_at")
            .bind(self.db.scope()).bind(x.id.to_string()).bind(&x.forge).bind(&x.host).bind(&x.repo).bind(&x.commit_sha).bind(&x.state).bind(&now).bind(&now).fetch_one(&mut *tx).await?;
        tx.commit().await?;
        use sqlx::Row;
        Ok(ExtensionRegistry {
            id: Uuid::parse_str(&row.try_get::<String, _>("id")?)
                .map_err(|e| StoreError::Corrupt(e.to_string()))?,
            forge: x.forge.clone(),
            host: x.host.clone(),
            repo: x.repo.clone(),
            commit_sha: x.commit_sha.clone(),
            state: x.state.clone(),
            created_at: ts::dec(row.try_get("created_at")?)?,
            updated_at: x.now,
        })
    }
    pub(super) async fn put_extension_approval(
        &self,
        x: &ExtensionApprovalWrite,
    ) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        let now = ts::enc(x.now);
        sqlx::query("INSERT INTO extension_approvals(scope_id,project_id,registry_id,name,version,checksum,permissions,mode,state,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11) ON CONFLICT(scope_id,project_id,registry_id,name,version) DO UPDATE SET checksum=excluded.checksum,permissions=excluded.permissions,mode=excluded.mode,state=excluded.state,updated_at=excluded.updated_at")
            .bind(self.db.scope()).bind(x.project_id.to_string()).bind(x.registry_id.to_string()).bind(&x.name).bind(&x.version).bind(&x.checksum).bind(x.permissions.to_string()).bind(&x.mode).bind(&x.state).bind(&now).bind(now).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
    pub(super) async fn append_extension_audit(&self, x: &ExtensionAuditWrite) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        sqlx::query("INSERT INTO extension_audit(scope_id,id,project_id,registry_id,extension_name,action,outcome,actor,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)")
            .bind(self.db.scope()).bind(x.id.to_string()).bind(x.project_id.map(|v|v.to_string())).bind(x.registry_id.map(|v|v.to_string())).bind(&x.extension_name).bind(&x.action).bind(&x.outcome).bind(&x.actor).bind(ts::enc(x.created_at)).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
}
